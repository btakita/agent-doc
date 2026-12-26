//! Extracted from `write.rs` (large-module split). See parent module for context.

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fmt::Display;
use std::path::Path;

use crate::queue_consumption_proof::{
    QueueConsumptionProofEffects, QueueConsumptionProofStage,
    record_queue_consumption_proofs as record_queue_consumption_proofs_with_effects,
};
use agent_doc_document::queue_projection::{
    QueueOwnerProjection, owner_projection, strip_priority_markers,
};
use agent_doc_element::element;
use agent_doc_frontmatter::frontmatter;
use agent_doc_queue::{
    document_queue::{QueueEntry, QueuePrompt},
    queue_consume::{
        ApprovedQueueHead, IpcNodeOp, QueueConsumptionPlan, approved_queue_head_matches,
        consume_queue_nodes_by_key, consume_queue_prompts_by_exact_spans,
        first_n_queue_prompt_response_echoes, first_n_queue_prompt_texts,
        head_id_names_open_backlog_item, id_backed_head_node_keys,
        mark_entries_completed_by_done_ids, node_replace_ops_from_diff, normalized_done_id_bag,
        project_committed_heading_replay_free_text_strike_with_dispatch,
        queue_consume_count_for_done_ids, queue_consume_node_ops, queue_mark_done_node_ops,
        queue_prompt_node_keys_for_count, queue_prompt_node_keys_for_done_ids,
        queue_prompt_response_echoes_for_done_ids,
        reported_attempt_projection_node_keys_for_parent_id,
        reported_attempt_projection_node_keys_under_parent_id, strike_all_noise_queue_heads,
    },
    queue_recency::annotate_newly_struck_rows,
    queue_response::{
        embed_consumed_prompt_echoes_in_response, embed_consumed_prompt_in_response,
        first_nonempty_line, queue_head_is_free_text_prompt, queue_prompt_done_id,
        queue_prompt_text_is_free_text,
    },
};

pub trait QueueConsumeWriteEffects {
    fn current_document_content(&self, file: &Path, source: &str) -> Result<String>;

    fn force_disk_document_content(&self, file: &Path, source: &str) -> Result<String> {
        self.current_document_content(file, source)
    }

    fn atomic_write(&self, file: &Path, content: &str) -> Result<()>;

    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> Result<()>;

    /// Completion feedback can be durable in a retained controller target
    /// without being visible in `current_document_content`. Return the keys
    /// for consumed heads so the closeout landing proof also fences those
    /// hidden cells from being delivered after their claims are closed.
    fn retained_completion_feedback_keys_for_heads(
        &self,
        file: &Path,
        consumed_heads: &[String],
    ) -> Result<HashSet<String>> {
        let _ = (file, consumed_heads);
        Ok(HashSet::new())
    }

    /// Converge a batch of CRDT structural ops (`#crdtstructops` Phase D). The
    /// default impl projects the ops onto `source_content` via
    /// [`apply_structural_ops_to_content`] and delegates to
    /// [`converge_document_or_disk`](Self::converge_document_or_disk), which
    /// already handles the detached file-write and the editor-attached relay —
    /// so a site that emits structural ops instead of a flock-serialized
    /// whole-buffer rewrite converges identically. The editor-attached runtime
    /// impl may override this to send an `ApplyStructuralOp` intent directly.
    fn converge_structural_ops(
        &self,
        file: &Path,
        ops: &[agent_doc_queue::queue_consume::IpcNodeOp],
        source_content: &str,
        reason: &str,
    ) -> Result<()> {
        let target_content =
            agent_doc_queue::queue_consume::apply_structural_ops_to_content(source_content, ops)?;
        self.converge_document_or_disk(file, &target_content, source_content, reason)
    }

    /// `#qconsumedeferwedge`: after a write reported a retained delivery
    /// deferral, wait (bounded) for editor delivery to converge and for the
    /// authority to carry `target_content`'s queue. `Ok(true)` only on that
    /// observed proof; anything unproven is `Ok(false)` and the caller keeps
    /// the original error.
    fn await_retained_queue_write_landed(
        &self,
        file: &Path,
        target_content: &str,
        retired_completion_keys: &HashSet<String>,
    ) -> Result<bool> {
        let started = std::time::Instant::now();
        let deadline = started + RETAINED_QUEUE_WRITE_CONVERGENCE_WAIT;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            // `Ok(None)`: no relay hub hosts the document, so no delivery is
            // left to await and the landing check is the whole proof.
            let converged =
                match agent_doc_controller_io::project_controller::await_delivery_convergence_for_file(
                    file,
                    remaining.min(RETAINED_QUEUE_WRITE_CONVERGENCE_SLICE),
                ) {
                    Ok(Some(status)) => status.converged,
                    Ok(None) => true,
                    Err(_) => false,
                };
            if converged {
                match self.current_document_content(file, "queue_write_deferral_landing") {
                    Ok(current)
                        if queue_write_landed(
                            target_content,
                            &current,
                            retired_completion_keys,
                        ) =>
                    {
                        return Ok(true);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        eprintln!(
                            "[queue] warning: could not read the authority while awaiting a \
                             retained queue write for {}: {err:#}",
                            file.display()
                        );
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                return Ok(false);
            }
            if converged {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
}

/// Fold the binary-owned status and Active projections into a terminal queue successor.
///
/// The boolean is significant for callers that would otherwise apply queue-only
/// structural operations: an Active change crosses that component boundary and
/// therefore requires their full-text convergence path.
///
/// `#pipeprompt` ` |>`: a strike of a hand-off row whose later stages are
/// still open is stage 1 finishing, so it becomes the row's `✅` form, and a
/// `✅` row whose last stage just closed is struck
/// ([`agent_doc_queue::hand_off::settle_hand_off_heads`]). That edit is not a
/// plain node strike, so it too requires full-text convergence.
///
/// `#reconcilerowverify`: a strike of a reported item also strikes the
/// generated reconcile child under it.
fn reconcile_terminal_lifecycle_projection(file: &Path, content: String) -> Result<(String, bool)> {
    let (content, closed_children) =
        match agent_doc_queue::follow_up_chain::close_reconciled_children_in_document(&content) {
            Some(closed) => (closed, true),
            None => (content, false),
        };
    let (content, settled) =
        match agent_doc_queue::hand_off::settle_hand_off_heads_with_report(&content) {
            Some((settled, report)) => {
                for row in &report {
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "queue_hand_off_settle file={} row_hash={} transition={} (#pipeprompt)",
                            file.display(),
                            agent_doc_hash::content_hash(row.row.trim()),
                            if row.stage_done {
                                "stage_done"
                            } else {
                                "last_stage_struck"
                            },
                        ),
                    );
                }
                (settled, true)
            }
            None => (content, false),
        };
    let reconciled = crate::active_lifecycle::reconcile_summaries(file, &content)?;
    Ok(match reconciled {
        Some(reconciled) => (reconciled, true),
        None => (content, settled || closed_children),
    })
}

/// `#reconcilerowverify`: the item a strike of `expected_head` closes, when
/// that text names a reported item with a generated reconcile child, or the
/// child itself.
fn fold_reconciled_child(
    file: &Path,
    content: &str,
    expected_head: &str,
    selector: Option<&AckTextSelector>,
) -> Result<Option<agent_doc_queue::follow_up_chain::FoldedReconcile>> {
    if !content.contains(agent_doc_queue::waiting_packet::RECONCILE_REPORTED_SENTENCE) {
        return Ok(None);
    }
    let owner = match selector {
        Some(AckTextSelector::Owner(owner)) => Some(owner),
        // An occurrence number counts visible rows; keep it on those rows.
        Some(_) => return Ok(None),
        None => None,
    };
    let claims = crate::queue_claim::load_ledger(file)?.claims;
    let receipts = crate::claim_release_receipt::load(file)?.receipts;
    Ok(agent_doc_queue::follow_up_chain::fold_reconciled_child(
        content,
        expected_head,
        owner,
        &|identity| {
            claims.iter().any(|claim| {
                claim.identity == *identity
                    && claim.state == agent_doc_queue::queue_claim::QueueClaimState::Reported
            }) || receipts.iter().any(|receipt| {
                receipt.identity == *identity && receipt.generation > 0 && !receipt.attempt_closed()
            })
        },
    ))
}

/// Repair status and Active as terminal-source projections.
///
/// A restarted closeout may observe that its queue head is already struck even
/// though an earlier retained write landed only the queue portion. That is a
/// successful no-op for queue consumption that can still require summary repair.
fn reconcile_terminal_lifecycle_projection_with_effects(
    file: &Path,
    current: &str,
    skip_visible_guard: bool,
    effects: &dyn QueueConsumeWriteEffects,
    reason: &str,
) -> Result<bool> {
    let (target, live_changed) =
        reconcile_terminal_lifecycle_projection(file, current.to_string())?;
    if live_changed {
        if skip_visible_guard {
            effects.atomic_write(file, &target)?;
        } else {
            converge_awaiting_retained_delivery(
                effects,
                file,
                &target,
                &HashSet::new(),
                reason,
                || effects.converge_document_or_disk(file, &target, current, reason),
            )?;
        }
    }

    let mut snapshot_changed = false;
    if let Some(snapshot) = load_snapshot_recovery_only(file, reason) {
        let (target, changed) = reconcile_terminal_lifecycle_projection(file, snapshot)?;
        if changed {
            save_snapshot_recovery_only(file, &target, reason);
            snapshot_changed = true;
        }
    }
    Ok(live_changed || snapshot_changed)
}

const RETAINED_QUEUE_WRITE_CONVERGENCE_WAIT: std::time::Duration =
    std::time::Duration::from_secs(30);
const RETAINED_QUEUE_WRITE_CONVERGENCE_SLICE: std::time::Duration =
    std::time::Duration::from_secs(2);

/// The queue this write produced is what the authority now holds. Compares the
/// `agent:queue` body and the frontmatter queue control, so a concurrent
/// operator edit elsewhere in the document does not void the proof.
fn queue_write_landed(
    target_content: &str,
    current: &str,
    retired_completion_keys: &HashSet<String>,
) -> bool {
    if target_content == current {
        return true;
    }
    let queue_body = |content: &str| -> Option<String> {
        let components = agent_doc_element::element::parse(content).ok()?;
        let queue = components
            .iter()
            .find(|component| component.name == "queue")?;
        Some(queue.content(content).to_string())
    };
    let queue_control = |content: &str| {
        frontmatter::parse(content)
            .ok()
            .map(|(fm, _)| (fm.queue, fm.queue_active))
    };
    let retired_feedback_is_absent =
        agent_doc_document::subagent_completion::completion_evidence(current)
            .into_iter()
            .all(|evidence| !retired_completion_keys.contains(&evidence.key));
    // `#activeterminalprojection`: queue/frontmatter equality alone is not a
    // landing receipt once the same target also owns Active cleanup. Compare
    // only binary-owned Active rows, so an operator note or an operator-authored
    // descendant does not invalidate an otherwise exact landing.
    let active_projection_landed = matches!(
        (
            agent_doc_work_projection::managed_active_projection_signature(target_content),
            agent_doc_work_projection::managed_active_projection_signature(current),
        ),
        (Ok(expected), Ok(observed)) if expected == observed
    );
    let handoff_status_landed = matches!(
        (
            agent_doc_document::status_projection::reported_queue_status_signature(target_content),
            agent_doc_document::status_projection::reported_queue_status_signature(current),
        ),
        (Ok(expected), Ok(observed)) if expected == observed
    );
    matches!((queue_body(target_content), queue_body(current)), (Some(a), Some(b)) if a == b)
        && queue_control(target_content) == queue_control(current)
        && retired_feedback_is_absent
        && active_projection_landed
        && handoff_status_landed
}

/// Run a queue write; a retained delivery deferral is not a failure when the
/// write provably lands (`#qconsumedeferwedge`).
///
/// Live 2026-09-30 on agent-doc-bugs.md `cycle-1790733856564`: the closeout's
/// free-text head consume was deferred (`delivery_converged=false`), the error
/// aborted finalize before the snapshot sync and the `AfterMutation` proof, and
/// delivery converged one second later. Nothing owned the commit, and the
/// orphaned queue edit (struck heads + drained control) was then refused as an
/// unanswered document edit. The closeout is the only owner of this write, so
/// it waits for the landing like the tracked-work closeout does
/// (`#retaineddeferwedge`).
pub(crate) fn converge_awaiting_retained_delivery(
    effects: &dyn QueueConsumeWriteEffects,
    file: &Path,
    target_content: &str,
    retired_completion_keys: &HashSet<String>,
    reason: &str,
    write: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let Err(err) = write() else {
        return Ok(());
    };
    let rendered = format!("{err:#}");
    // `#binaryownedcli`: a CLI write that already spent its bounded convergence
    // wait at the write boundary reports a deferral; waiting a second time here
    // would only double the latency of the same answer.
    if !agent_doc_turn::write_ownership::is_retained_delivery_projection_pending(&rendered)
        || agent_doc_turn::write_ownership::is_retained_cli_write_deferred(&rendered)
    {
        return Err(err);
    }
    let started = std::time::Instant::now();
    let landed =
        effects.await_retained_queue_write_landed(file, target_content, retired_completion_keys)?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_write_retained_delivery_awaited file={} reason={} landed={} waited_ms={}",
            file.display(),
            reason,
            landed,
            started.elapsed().as_millis()
        ),
    );
    if landed { Ok(()) } else { Err(err) }
}

fn log_snapshot_recovery_warning(file: &Path, context: &str, detail: impl Display) {
    eprintln!("[queue] snapshot recovery warning during {context}: {detail}");
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "snapshot_recovery_warning file={} context={} detail={}",
            file.display(),
            context,
            detail
        ),
    );
}

/// `#snapmissingquiet` (GH #68 §4): a missing baseline during a queue-consume
/// snapshot sync is EXPECTED -- callers planning against virtual transaction
/// content pass `None` deliberately, and the document strike still applies. It
/// is recorded in ops.log for forensics but not printed: a console warning on
/// nearly every consume trained readers to ignore real queue warnings.
fn log_snapshot_sync_skipped(file: &Path, context: &str, detail: impl Display) {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "snapshot_recovery_warning file={} context={} detail={} severity=expected_skip",
            file.display(),
            context,
            detail
        ),
    );
}

pub(crate) fn load_snapshot_recovery_only(file: &Path, context: &str) -> Option<String> {
    match agent_doc_snapshot_io::load_document_baseline(file) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            log_snapshot_recovery_warning(file, context, err);
            None
        }
    }
}

pub(crate) fn save_snapshot_recovery_only(file: &Path, content: &str, context: &str) {
    if let Err(err) = agent_doc_snapshot_io::checkpoint_document_baseline(
        file,
        content,
        agent_doc_ops_log_io::log_op,
    ) {
        log_snapshot_recovery_warning(file, context, err);
    }
}

/// Say when the strike text just published and the snapshot projection
/// disagree on the queue lines that strike added or removed.
///
/// A missing snapshot stays an expected skip (`#snapmissingquiet`): the
/// checkpoint returns before this runs. The comparison never changes the bytes
/// either side publishes (`#stricksnapshotdivergence`).
pub fn log_strike_snapshot_target_divergence(
    file: &Path,
    source: &str,
    live_before: &str,
    live_requested: &str,
    live_published: &str,
    snapshot_before: &str,
    snapshot_target: &str,
) {
    let Some(divergence) =
        agent_doc_document_realtime::write_policy::strike_snapshot_queue_divergence(
            live_before,
            live_requested,
            live_published,
            snapshot_before,
            snapshot_target,
        )
    else {
        return;
    };
    eprintln!(
        "[queue] strike snapshot target diverged during {source} for {}: live effect line delta {} snapshot effect line delta {} (#stricksnapshotdivergence)",
        file.display(),
        divergence.live_effect_line_delta,
        divergence.snapshot_effect_line_delta,
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "strike_snapshot_target_diverged file={} source={source} live_before_len={} live_published_len={} snapshot_before_len={} snapshot_target_len={} live_before_hash={} live_published_hash={} snapshot_before_hash={} snapshot_target_hash={} live_effect_line_delta={} snapshot_effect_line_delta={} live_effect_delta_hash={} snapshot_effect_delta_hash={} #stricksnapshotdivergence",
            file.display(),
            divergence.live_before_len,
            divergence.live_published_len,
            divergence.snapshot_before_len,
            divergence.snapshot_target_len,
            divergence.live_before_hash,
            divergence.live_published_hash,
            divergence.snapshot_before_hash,
            divergence.snapshot_target_hash,
            divergence.live_effect_line_delta,
            divergence.snapshot_effect_line_delta,
            divergence.live_effect_delta_hash,
            divergence.snapshot_effect_delta_hash,
        ),
    );
}

fn checkpoint_strike_snapshot(
    file: &Path,
    source: &str,
    live_before: &str,
    live_requested: &str,
    live_published: &str,
    snapshot_targets: Option<&(String, String)>,
) {
    let Some((before, target)) = snapshot_targets else {
        return;
    };
    log_strike_snapshot_target_divergence(
        file,
        source,
        live_before,
        live_requested,
        live_published,
        before,
        target,
    );
    if target != before {
        save_snapshot_recovery_only(file, target, "free-text strike snapshot sync");
    }
}

#[cfg(test)]
use agent_doc_queue::{
    queue_consume::{
        answered_free_text_head_node_keys, cycle_answered_foreign_exchange_prompt,
        queue_consumption_allowed_for_response, should_consume_queue_prompt_for_write,
    },
    queue_response::queue_head_is_bare_do_directive,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueConsumptionOutcome {
    pub consumed_text: String,
    pub consumed_count: usize,
    pub node_ops: Vec<IpcNodeOp>,
    pub remaining: usize,
    pub drained: bool,
    pub auto: bool,
}

#[allow(dead_code)]
pub fn consume_queue_prompt(file: &Path, effects: &dyn QueueConsumeWriteEffects) -> Result<bool> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    Ok(
        consume_queue_prompts_with_options(file, &[], 1, false, None, &[], effects, &apply_guard)?
            .is_some(),
    )
}

pub fn consume_queue_prompt_with_outcome(
    file: &Path,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<Option<QueueConsumptionOutcome>> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    consume_queue_prompts_with_options(file, &[], 1, false, None, &[], effects, &apply_guard)
}

/// Consume up to `count` leading free-text prompts in one revision-pinned
/// read/plan/write transaction. This is deliberately not implemented as a loop
/// of one-head writes: an editor ACK may be asynchronous, and re-resolving
/// authority between iterations can otherwise select the same logical head
/// repeatedly.
pub fn consume_free_text_queue_prompts_with_outcome(
    file: &Path,
    count: usize,
    skip_visible_guard: bool,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<Option<QueueConsumptionOutcome>> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    consume_queue_prompts_with_options(
        file,
        &[],
        count.max(1),
        skip_visible_guard,
        None,
        &[],
        effects,
        &apply_guard,
    )
}

#[doc(hidden)]
pub fn consume_free_text_queue_prompts_under_apply_guard(
    file: &Path,
    count: usize,
    skip_visible_guard: bool,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<Option<QueueConsumptionOutcome>> {
    consume_queue_prompts_with_options(
        file,
        &[],
        count.max(1),
        skip_visible_guard,
        None,
        &[],
        effects,
        apply_guard,
    )
}

/// Free-text budget for a closeout consume driven by `done_ids`.
///
/// `#qftnodoneeat`: **0 once any id is named.** A `do [#id]` head is matched by
/// id; a free-text head carries no id, so a closeout naming ids can never prove
/// one of those ids resolved the free-text head. With a budget of 1 the planner
/// fell through to "consume the leading free-text prompt" and silently deleted
/// an unrelated operator queue line. Observed 2026-08-08 on
/// `agent-doc-bugs2.md`: a `--done qheadnest` — an id that was never in the
/// queue — ate ``tmux pane auto-sync is still extremely slow ...``, which was
/// the last head, so the queue also drained and flipped `queue: stop`.
///
/// An empty `done_ids` is the generic response closeout, whose callers already
/// established free-text proof, so it keeps its budget of 1. Either way a
/// genuinely answered free-text head is still struck by the proof-bearing site
/// (`project_answered_free_text_strike`), which requires the response to quote
/// the head.
fn done_ids_free_text_budget(done_ids: &[String]) -> usize {
    if done_ids.is_empty() { 1 } else { 0 }
}

pub fn consume_queue_prompts_for_done_ids_with_outcome(
    file: &Path,
    done_ids: &[String],
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<Option<QueueConsumptionOutcome>> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let budget = done_ids_free_text_budget(done_ids);
    consume_queue_prompts_with_options(
        file,
        done_ids,
        budget,
        false,
        None,
        &[],
        effects,
        &apply_guard,
    )
}

pub fn consume_queue_prompts_for_done_ids_force_disk_with_outcome(
    file: &Path,
    done_ids: &[String],
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<Option<QueueConsumptionOutcome>> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let budget = done_ids_free_text_budget(done_ids);
    consume_queue_prompts_with_options(
        file,
        done_ids,
        budget,
        true,
        None,
        &[],
        effects,
        &apply_guard,
    )
}

/// A response closeout's consume, fenced to the heads preflight selected for
/// the cycle (`#qselectedheadonly`). An id-naming closeout keeps the id match;
/// an empty `selected_heads` keeps the unfenced behaviour.
///
/// `approved_head` (`#qconsumeapprovedhead`, gh#240) is the head the
/// closeout's consumption decision judged answered, captured from the document
/// that decision read. A free-text consume (no done-ids) takes the leading
/// live head only when it is still that exact head; otherwise it is a
/// monotonic no-op. Ignored for an id-naming closeout, whose id match already
/// binds the consume to a proven head.
///
/// `response_body` (`#atomicstrikeresponse`) is the closeout's captured
/// response; its lookup child rides in the strike's own write.
pub fn consume_queue_prompts_for_done_ids_selected_with_outcome(
    file: &Path,
    done_ids: &[String],
    selected_heads: &[String],
    approved_head: Option<&ApprovedQueueHead>,
    skip_visible_guard: bool,
    response_body: Option<&str>,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<Option<QueueConsumptionOutcome>> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    consume_queue_prompts_for_done_ids_selected_under_apply_guard(
        file,
        done_ids,
        selected_heads,
        approved_head,
        skip_visible_guard,
        response_body,
        effects,
        &apply_guard,
    )
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn consume_queue_prompts_for_done_ids_selected_under_apply_guard(
    file: &Path,
    done_ids: &[String],
    selected_heads: &[String],
    approved_head: Option<&ApprovedQueueHead>,
    skip_visible_guard: bool,
    response_body: Option<&str>,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<Option<QueueConsumptionOutcome>> {
    apply_guard.ensure_protects(file)?;
    let budget = if skip_visible_guard {
        1
    } else {
        done_ids_free_text_budget(done_ids)
    };
    let (selected, approved_head): (&[String], _) = if done_ids.is_empty() {
        (selected_heads, approved_head)
    } else {
        (&[], None)
    };
    consume_queue_prompts_with_options_fenced(
        file,
        done_ids,
        budget,
        skip_visible_guard,
        None,
        selected,
        approved_head,
        response_body,
        effects,
        apply_guard,
    )
}

fn same_queue_head_text(left: &str, right: &str) -> bool {
    strip_priority_markers(left).trim() == strip_priority_markers(right).trim()
}

/// Strike the active queue head, **skipping the visible-write idle guard**, for
/// the repair recovery path (`#repair-strike-consumed-head`). Repair already
/// writes the recovered response straight to disk (bypassing IPC/IDE), so the
/// matching head strike must also bypass the guard — otherwise a live IDE buffer
/// would block the strike and leave the answered free-text head live for
/// preflight to re-present. Callers must scope this to heads the recovered
/// response actually answered.
pub fn consume_queue_prompt_force_disk(
    file: &Path,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<Option<QueueConsumptionOutcome>> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    consume_queue_prompts_with_options(file, &[], 1, true, None, &[], effects, &apply_guard)
}

pub fn consume_queue_prompts_with_outcome(
    file: &Path,
    done_ids: &[String],
    skip_visible_guard: bool,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<Option<QueueConsumptionOutcome>> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    consume_queue_prompts_with_options(
        file,
        done_ids,
        1,
        skip_visible_guard,
        None,
        &[],
        effects,
        &apply_guard,
    )
}

/// Consume exactly the head observed by the caller. If another write already
/// advanced the queue, the stale consume becomes a no-op instead of consuming
/// the next operator intent.
pub fn consume_queue_prompt_if_head_matches_with_outcome(
    file: &Path,
    expected_head: &str,
    done_ids: &[String],
    skip_visible_guard: bool,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<Option<QueueConsumptionOutcome>> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    consume_queue_prompts_with_options(
        file,
        done_ids,
        1,
        skip_visible_guard,
        Some(expected_head),
        &[],
        effects,
        &apply_guard,
    )
}

pub fn consume_queue_prompt_if_head_matches_with_outcome_under_apply_guard(
    file: &Path,
    expected_head: &str,
    done_ids: &[String],
    skip_visible_guard: bool,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<Option<QueueConsumptionOutcome>> {
    apply_guard.ensure_protects(file)?;
    consume_queue_prompts_with_options(
        file,
        done_ids,
        1,
        skip_visible_guard,
        Some(expected_head),
        &[],
        effects,
        apply_guard,
    )
}

#[derive(Debug, Clone)]
struct AddressableExecutableRow {
    display: String,
    lineage: String,
    node_key: String,
    owner: Option<QueueOwnerProjection>,
    auto: bool,
    /// `#orphanreportedrow`: set when the row is not an executable leaf but a
    /// reported context parent whose kept response tree holds no live prompt
    /// ([`agent_doc_queue::document_queue::ReportedResponseOrigin`]). Only the
    /// explicit acknowledgements address it; dispatch never does.
    reported_origin: Option<agent_doc_queue::document_queue::ReportedResponseOrigin>,
}

/// An operator-supplied discriminator for duplicate canonical `--ack-text`
/// lineages. The selector is applied only after the exact lineage/leaf match,
/// so it cannot broaden the acknowledgement surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AckTextSelector {
    /// Select the one-based occurrence among exact matches in document order.
    Occurrence(usize),
    /// Select the exact durable worker-attempt owner and generation.
    Owner(QueueOwnerProjection),
}

/// Executable queue leaves paired with their durable Markdown node keys.
///
/// Dispatch exposes only `(display, lineage)`. Explicit acknowledgements also
/// need the exact node key so a repeated leaf such as `#rebase` can be struck
/// under only the parent named by its nest vector.
fn addressable_executable_rows(content: &str) -> Result<Vec<AddressableExecutableRow>> {
    addressable_rows(content, false, false)
}

/// [`addressable_executable_rows`] plus the reported context parents an
/// explicit acknowledgement may strike (`#orphanreportedrow`). A `☑️` row
/// whose kept response tree made it a group parent is a finished report, not
/// work: striking it never makes anything dispatchable, and the response tree
/// leaves it without any other agent-side close path.
fn acknowledgeable_rows(content: &str) -> Result<Vec<AddressableExecutableRow>> {
    addressable_rows(content, true, false)
}

/// [`acknowledgeable_rows`] for one `--ack-text` strike. With an explicit
/// `--summary`, a live note row is addressable too (`#inerttreestrike`): a
/// row whose only children are list comments (`%% … %%`, `[//]: # (…)`),
/// such as a pull-request or issue URL heading (`#prurlcommentnote`). The
/// queue never claims or dispatches such a row, so without this the operator
/// had no binary path to close it once its pull request merged or closed.
/// The summary is the evidence the struck row carries; automatic closeout
/// paths (no summary) still never strike a note row.
fn acknowledgeable_rows_for(
    content: &str,
    response: AckTextResponse<'_>,
) -> Result<Vec<AddressableExecutableRow>> {
    addressable_rows(
        content,
        true,
        matches!(response, AckTextResponse::Summary(_)),
    )
}

fn addressable_rows(
    content: &str,
    include_reported_origins: bool,
    include_note_rows: bool,
) -> Result<Vec<AddressableExecutableRow>> {
    let components = element::parse(content)?;
    let queue_set = agent_doc_queue::queue_set::QueueSet::parse(content, &components)?;
    let nodes = agent_doc_markdown_ast::mutations::item_nodes_all(content, "queue")
        .context("queue consume --ack-text: failed to derive queue nodes")?;
    let mut used_nodes = vec![false; nodes.len()];
    let mut rows = Vec::new();

    for block in queue_set.blocks() {
        let entries =
            agent_doc_queue::nested_claim_steer::expand_slice_if_installed(&block.entries);
        let executable: HashSet<usize> =
            agent_doc_queue::document_queue::executable_prompt_indexes(entries.as_ref())
                .into_iter()
                .collect();
        let auto = agent_doc_queue::document_queue::has_auto_attr(&block.component.attrs);

        for (index, entry) in entries.iter().enumerate() {
            let QueueEntry::Prompt(prompt) = entry else {
                continue;
            };
            let display = strip_priority_markers(prompt.text.trim())
                .trim()
                .to_string();
            let node_index = nodes.iter().enumerate().find_map(|(node_index, node)| {
                if used_nodes.get(node_index).copied().unwrap_or(false) || node.item.struck {
                    return None;
                }
                let node_text = strip_priority_markers(node.item.text.trim());
                (node_text.trim() == display).then_some(node_index)
            });
            let Some(node_index) = node_index else {
                continue;
            };
            used_nodes[node_index] = true;
            // `#inerttreestrike`: with an explicit summary, a note row (only
            // list-comment children) is addressed like an executable leaf.
            let note_row = include_note_rows
                && agent_doc_queue::document_queue::entry_has_only_comment_children(
                    entries.as_ref(),
                    index,
                );
            let reported_origin = if executable.contains(&index) || note_row {
                None
            } else if include_reported_origins {
                match agent_doc_queue::document_queue::reported_response_origin(
                    entries.as_ref(),
                    index,
                ) {
                    Some(origin) => Some(origin),
                    // `#parentstrike`: a finished parent whose subtree holds
                    // only closed structure (struck rows, response trees).
                    None if agent_doc_queue::document_queue::closed_subtree_parent(
                        entries.as_ref(),
                        index,
                    ) =>
                    {
                        None
                    }
                    None => continue,
                }
            } else {
                continue;
            };
            let Some(lineage) =
                agent_doc_queue::document_queue::lineage_claim_text(entries.as_ref(), index)
            else {
                continue;
            };
            rows.push(AddressableExecutableRow {
                display,
                lineage,
                node_key: nodes[node_index].node_key.clone(),
                owner: owner_projection(nodes[node_index].item.text.trim()),
                auto,
                reported_origin,
            });
        }
    }
    Ok(rows)
}

/// First non-empty line of an ack selector or a row, with lifecycle and
/// priority projection removed, so a checkbox line and its work sentence match.
fn acknowledgement_first_line(text: &str) -> String {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    agent_doc_queue::queue_head_alignment::normalize_queue_head_text(line)
}

fn exact_acknowledgement_rows<'a>(
    rows: &'a [AddressableExecutableRow],
    expected_head: &str,
    selector: Option<&AckTextSelector>,
    attempts: &[agent_doc_queue::queue_claim::QueueClaim],
) -> Result<Option<Vec<&'a AddressableExecutableRow>>> {
    let expected_normalized = strip_priority_markers(expected_head);
    let expected = expected_normalized.trim();
    let lineage_matches: Vec<&AddressableExecutableRow> = rows
        .iter()
        .filter(|row| strip_priority_markers(&row.lineage).trim() == expected)
        .collect();
    if !lineage_matches.is_empty() {
        return select_exact_acknowledgement_rows(&lineage_matches, expected, selector, attempts)
            .map(Some);
    }

    let mut display_matches: Vec<&AddressableExecutableRow> = rows
        .iter()
        .filter(|row| strip_priority_markers(&row.display).trim() == expected)
        .collect();
    if display_matches.is_empty() {
        // `#followupidatcreate`: the trailing `[#q-…]` is binary-owned and can
        // be admitted (at creation or by preflight) after the caller copied
        // the row, so the exact text also matches without it.
        let sans_generated_id = |text: &str| {
            agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(
                strip_priority_markers(text).trim(),
            )
            .trim()
            .to_string()
        };
        let expected_sans = sans_generated_id(expected);
        display_matches = rows
            .iter()
            .filter(|row| {
                sans_generated_id(&row.lineage) == expected_sans
                    || sans_generated_id(&row.display) == expected_sans
            })
            .collect();
    }
    if display_matches.is_empty() {
        // `#lineageack`: `queue report-complete` names a `---` fenced head by
        // the checkbox line's work sentence, not the whole fence body. The
        // first non-empty line, lifecycle included or stripped, is that
        // selector. Several fences with the same first line stay ambiguous
        // until `--ack-owner` or `--ack-occurrence` picks one.
        let expected_line = acknowledgement_first_line(expected);
        if !expected_line.is_empty() {
            let line_matches: Vec<&AddressableExecutableRow> = rows
                .iter()
                .filter(|row| {
                    acknowledgement_first_line(&row.lineage) == expected_line
                        || acknowledgement_first_line(&row.display) == expected_line
                })
                .collect();
            if !line_matches.is_empty() {
                return select_exact_acknowledgement_rows(
                    &line_matches,
                    expected,
                    selector,
                    attempts,
                )
                .map(Some);
            }
        }
        return Ok(None);
    }
    match display_matches.as_slice() {
        [only] => {
            select_exact_acknowledgement_rows(&[*only], expected, selector, attempts).map(Some)
        }
        many @ [_, _, ..] => {
            let lineages = many
                .iter()
                .map(|row| format!("{:?}", row.lineage))
                .collect::<Vec<_>>()
                .join(", ");
            anyhow::bail!(
                "--ack-text short leaf is ambiguous; pass one exact nest-vector lineage. expected={expected:?} matches=[{lineages}]"
            );
        }
        [] => unreachable!("empty display matches returned above"),
    }
}

fn select_exact_acknowledgement_rows<'a>(
    matches: &[&'a AddressableExecutableRow],
    expected: &str,
    selector: Option<&AckTextSelector>,
    attempts: &[agent_doc_queue::queue_claim::QueueClaim],
) -> Result<Vec<&'a AddressableExecutableRow>> {
    match selector {
        None => match matches {
            [only] => Ok(vec![*only]),
            _ => anyhow::bail!(
                "--ack-text matches more than one executable queue lineage; no change was applied. expected={expected:?}; pass --ack-occurrence or --ack-owner"
            ),
        },
        Some(AckTextSelector::Occurrence(0)) => {
            anyhow::bail!("--ack-occurrence is one-based and must be greater than zero")
        }
        Some(AckTextSelector::Occurrence(occurrence)) => matches
            .get(occurrence - 1)
            .copied()
            .map(|row| vec![row])
            .with_context(|| {
                format!(
                    "--ack-occurrence {occurrence} is outside the {} exact --ack-text match(es); no change was applied. expected={expected:?}",
                    matches.len()
                )
            }),
        Some(AckTextSelector::Owner(expected_owner)) => {
            // `#ackownerlineage`: the owner fence names a durable attempt. A
            // row whose visible owner annotation was cleared (a requeued
            // attempt reads `📥` again) still belongs to the attempt the claim
            // ledger records for its exact identity.
            let durable_attempts = |row: &AddressableExecutableRow| {
                let identity = agent_doc_queue::queue_claim::claim_identity(&row.lineage);
                attempts
                    .iter()
                    .filter(move |attempt| attempt.identity == identity)
            };
            let mut owner_matches = matches
                .iter()
                .filter(|row| row.owner.as_ref() == Some(expected_owner))
                .copied()
                .collect::<Vec<_>>();
            if owner_matches.is_empty() {
                // Only an unannotated row can stand for the durable attempt; a
                // row annotated for another attempt is that attempt's.
                owner_matches = matches
                    .iter()
                    .filter(|row| {
                        row.owner.is_none()
                            && durable_attempts(row).any(|attempt| {
                                attempt.owner == expected_owner.owner
                                    && attempt.generation == expected_owner.generation
                            })
                    })
                    .copied()
                    .collect();
                if owner_matches.len() > 1 {
                    anyhow::bail!(
                        "--ack-owner names a durable attempt whose {} exact --ack-text rows carry no owner annotation; no change was applied. expected={expected:?}. Next: rerun the same command with --ack-occurrence <N> instead of --ack-owner",
                        owner_matches.len()
                    );
                }
            }
            if owner_matches.is_empty() {
                let known = matches
                    .iter()
                    .flat_map(|row| {
                        row.owner
                            .iter()
                            .map(|owner| format!("{}#{}", owner.owner, owner.generation))
                            .chain(durable_attempts(row).map(|attempt| {
                                format!("{}#{}", attempt.owner, attempt.generation)
                            }))
                    })
                    .collect::<std::collections::BTreeSet<_>>();
                let next = if known.is_empty() {
                    "no attempt holds this row: rerun the same command without --ack-owner"
                        .to_string()
                } else {
                    format!(
                        "rerun the same command with --ack-owner {}",
                        known.into_iter().collect::<Vec<_>>().join(" or --ack-owner ")
                    )
                };
                anyhow::bail!(
                    "--ack-owner did not match an exact --ack-text lineage; no change was applied. expected={expected:?} owner={:?} generation={}. Next: {next}",
                    expected_owner.owner,
                    expected_owner.generation
                );
            }
            // One durable attempt can have more than one visible projection
            // after coordinator/editor convergence races. The owner+generation
            // fence names that attempt, not one arbitrary Markdown occurrence,
            // so settle all of its exact projections together. Rows belonging
            // to every other attempt remain outside this selection.
            Ok(owner_matches)
        }
    }
}

/// The agent command that unblocks an `--ack-text` refused by a live claim
/// (`#ackrefusalcommand`). Every state names a command an agent can run; none
/// asks the operator to edit or delete the row.
fn live_claim_ack_next_command(
    file: &Path,
    lineage: &str,
    attempt: &agent_doc_queue::queue_claim::QueueClaim,
) -> String {
    use agent_doc_queue::queue_claim::QueueClaimState;
    let doc = crate::queue_claim::shell_single_quote(&file.display().to_string());
    let item = crate::queue_claim::shell_single_quote(
        &agent_doc_queue::queue_claim::claim_item_handle(lineage),
    );
    let generation = attempt.generation;
    let owner = format!("{}#{}", attempt.owner, generation);
    let report = format!(
        "`agent-doc queue report-complete {doc} --item {item} --generation {generation} --response '<the worker hand-back>'`"
    );
    let freeze = format!(
        "`agent-doc queue freeze {doc} --item {item} --generation {generation} --reason '<what the harness reported>'`"
    );
    let fail = format!(
        "`agent-doc queue fail {doc} --item {item} --reason '<why>' --attempted '<what was tried>'`"
    );
    if attempt.state == QueueClaimState::QuotaBlocked
        || attempt.quota_block.is_some()
        || attempt.lost_from == Some(QueueClaimState::QuotaBlocked)
    {
        return format!(
            "the worker stopped on a usage limit and keeps its partial work. Continue it after the limit resets, then run {report}; or end the row with {fail}."
        );
    }
    match attempt.state {
        QueueClaimState::Reported => format!(
            "the worker reported. Rerun the same command with `--ack-owner {}` to settle exactly that attempt.",
            crate::queue_claim::shell_single_quote(&owner)
        ),
        QueueClaimState::Claimed => format!(
            "no worker was bound to this claim. Release it with `agent-doc queue release {doc} --item {item} --generation {generation} --requeue`, then rerun the same command."
        ),
        _ if attempt.interim_end_hand_back().is_some() => format!(
            "the worker's last message defers its result. Continue that same worker until it hands back, then run {report}."
        ),
        QueueClaimState::Running | QueueClaimState::Lost => format!(
            "the worker may still be running. When it hands back, run {report}. If the harness says it stopped, run {freeze}, then rerun the same command."
        ),
        _ => format!("run {report}, or end the row with {fail}."),
    }
}

/// Explicitly acknowledge one free-text queue head or every exact projection
/// of one owner-fenced durable attempt.
///
/// This is the recovery path for a response completed through direct harness
/// steering while `queue_active` remained false, or for completed subagent work
/// whose durable attempt evidence was lost before integration. The exact text
/// is operator proof: a unique leaf may be named directly, while repeated
/// nested leaves require their full nest vector. The mutation preserves queue
/// activation, adds the normal queue-prompt provenance echo to the captured
/// response, and converges through the editor authority.
pub fn acknowledge_paused_free_text_queue_head_with_outcome(
    file: &Path,
    expected_head: &str,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<Option<QueueConsumptionOutcome>> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    acknowledge_paused_free_text_queue_head_under_apply_guard(
        file,
        expected_head,
        None,
        effects,
        &apply_guard,
    )
}

pub fn acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
    file: &Path,
    expected_head: &str,
    selector: Option<&AckTextSelector>,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<Option<QueueConsumptionOutcome>> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    acknowledge_paused_free_text_queue_head_under_apply_guard(
        file,
        expected_head,
        selector,
        effects,
        &apply_guard,
    )
}

#[doc(hidden)]
pub fn acknowledge_paused_free_text_queue_head_under_apply_guard(
    file: &Path,
    expected_head: &str,
    selector: Option<&AckTextSelector>,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<Option<QueueConsumptionOutcome>> {
    acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
        file,
        expected_head,
        selector,
        AckTextResponse::AsAttached,
        effects,
        apply_guard,
    )
}

/// What an exact `--ack-text` strike does about the struck row's response
/// tree (`#ackresponse`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AckTextResponse<'a> {
    /// Keep what the hand-back attach step gives the row (automatic closeout
    /// paths, which strike reported rows whose completion cell supplies it).
    #[default]
    AsAttached,
    /// Refuse a strike that would leave its row without a response tree
    /// (`agent-doc queue consume --ack-text` without `--summary`).
    Required,
    /// When no hand-back gives the row a response tree, attach this summary
    /// as a short one (`--summary`).
    Summary(&'a str),
    /// `#queuefail`: the last-resort terminal state. Strike the row with the
    /// failure glyph (`~~❌ …~~`) and a Response naming `reason` and every
    /// resolution in `attempted` (`agent-doc queue fail`).
    Failed {
        reason: &'a str,
        attempted: &'a [String],
    },
}

impl AckTextResponse<'_> {
    fn is_failure(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }
}

/// Apply `response` to a `--ack-text` strike from `before` to `after`.
fn apply_ack_text_response(
    file: &Path,
    before: &str,
    after: String,
    response: AckTextResponse<'_>,
) -> Result<String> {
    let summary = match response {
        AckTextResponse::AsAttached => return Ok(after),
        AckTextResponse::Required => None,
        AckTextResponse::Summary(summary) => Some(summary),
        AckTextResponse::Failed { reason, attempted } => {
            return agent_doc_queue::queue_consume::mark_failed_rows(
                before,
                &after,
                reason,
                attempted,
                &addressed_at_for_current_cycle(file),
            );
        }
    };
    let attached = agent_doc_queue::queue_consume::attach_ack_summary_response(
        before,
        &after,
        summary,
        &addressed_at_for_current_cycle(file),
    )?;
    if !attached.bare_rows.is_empty() {
        anyhow::bail!(
            "{}: --ack-text would strike {:?} without a response tree; no change was applied. \
             Pass --summary '<one or two sentences: what was done, and where (commit, file, or \
             exchange entry)>' so the struck row carries Summary and State (#ackresponse).",
            file.display(),
            attached.bare_rows[0],
        );
    }
    // `#remainingstrike`: an explicit strike must not close a row whose
    // response is the only place an operator decision is written down. Its
    // `🙋` Remaining entries would sit under a struck (finished-looking) row
    // instead of a live row the operator works from.
    if let Some(buried) =
        agent_doc_queue::response_remaining::struck_responses_burying_operator_items(
            before,
            &attached.document,
        )
        .into_iter()
        .next()
    {
        anyhow::bail!(
            "{}: --ack-text would strike {:?} while its response still owes the operator {} \
             action item(s) that no queue row tracks: {}; no change was applied. Queue each one \
             as a live row first (`agent-doc queue follow-up {} --id <queue id> --after {:?} --item \
             '<item>'`), \
             or leave the row open until the operator answers it (#remainingstrike).",
            file.display(),
            buried.row,
            buried.items.len(),
            buried
                .items
                .iter()
                .map(|item| format!("{item:?}"))
                .collect::<Vec<_>>()
                .join(", "),
            file.display(),
            buried.row,
        );
    }
    Ok(attached.document)
}

/// [`acknowledge_paused_free_text_queue_head_under_apply_guard`] with the
/// struck row's response policy (`#ackresponse`).
#[doc(hidden)]
pub fn acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
    file: &Path,
    expected_head: &str,
    selector: Option<&AckTextSelector>,
    response: AckTextResponse<'_>,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<Option<QueueConsumptionOutcome>> {
    // `#ackonecall`: one coordinator closeout settles the attempt and strikes
    // the row. When the strike write was retained and then superseded before
    // it landed (an editor replica re-registered over it; live 2026-11-24 on
    // agent-doc-bugs.md), the row is still live in the authority, so the
    // acknowledgement is recomposed from the current text in this same call
    // instead of leaving the row for a second identical command.
    let mut attempt = 1;
    loop {
        match acknowledge_free_text_once(
            file,
            expected_head,
            selector,
            response,
            effects,
            apply_guard,
        ) {
            Err(err)
                if attempt < ACK_TEXT_RECOMPOSE_LIMIT
                    && err.downcast_ref::<AckStrikeNotLanded>().is_some() =>
            {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "queue_consume_ack_text_strike_superseded file={} attempt={attempt} next=recompose_from_current_authority (#ackonecall)",
                        file.display(),
                    ),
                );
                attempt += 1;
            }
            Err(err) => {
                return Err(match err.downcast::<AckStrikeNotLanded>() {
                    Ok(not_landed) => not_landed.deferral,
                    Err(err) => err,
                });
            }
            Ok(outcome) => return Ok(outcome),
        }
    }
}

/// How many times one `--ack-text` recomposes a strike whose retained write
/// was superseded before it landed (`#ackonecall`).
const ACK_TEXT_RECOMPOSE_LIMIT: usize = 3;

/// A retained `--ack-text` strike write whose row is still live in the current
/// authority text: it was superseded, not merely slow (`#ackonecall`).
#[derive(Debug)]
struct AckStrikeNotLanded {
    deferral: anyhow::Error,
}

impl std::fmt::Display for AckStrikeNotLanded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.deferral)
    }
}

impl std::error::Error for AckStrikeNotLanded {}

fn acknowledge_free_text_once(
    file: &Path,
    expected_head: &str,
    selector: Option<&AckTextSelector>,
    response: AckTextResponse<'_>,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<Option<QueueConsumptionOutcome>> {
    apply_guard.ensure_protects(file)?;
    // `#parentstrike`: `authority` is the text the write converges against;
    // `content` is the text the acknowledgement is composed on, which lifts
    // a finished parent's open rows out before the strike.
    // It also folds a reported item's generated reconcile child back into the
    // item (`#reconcilerowverify`), so naming either one closes the attempt
    // under the item's own claim and integration proof.
    let authority = effects.current_document_content(file, "queue_consume_ack_text")?;
    let mut content = authority.clone();
    let folded = fold_reconciled_child(file, &content, expected_head, selector)?;
    if let Some(folded) = &folded {
        content = folded.document.clone();
    }
    let expected_head = folded
        .as_ref()
        .map_or(expected_head, |folded| folded.item.as_str());
    let (fm, _) = frontmatter::parse(&content)?;

    // `#acktextlineage`: exact operator proof may repair completed subagent
    // work whose attempt evidence was lost before coordinator writeback. It is
    // valid while a run queue remains active, but must resolve one executable
    // lineage across every queue block. Repeated short leaves require the full
    // nest vector; an owner fence may then settle only the exact projections of
    // that one attempt, preserving the automatic `#subagentinlineveto` contract.
    // `#dupdone`: an operator completion reply (`done`, `✅`, …) typed under
    // an `[operator-verify]` row is the operator's answer, not an executable
    // leaf. `--ack-text 'done'` resolves that one row: the row and the reply
    // are struck and the response quotes the reply. Several such rows refuse.
    // It runs before the exact-leaf match: struck alone, the reply would
    // leave its operator row open.
    if selector.is_none() && !response.is_failure() {
        let in_flight = crate::queue_claim::in_flight_claimed_items_for_content(file, &content);
        let summary = match response {
            AckTextResponse::Summary(summary) => Some(summary),
            _ => None,
        };
        match agent_doc_queue::finished_duplicate::resolve_completion_reply_ack(
            &content,
            expected_head,
            &|text: &str| in_flight.claims(text),
            summary,
        )? {
            agent_doc_queue::finished_duplicate::CompletionReplyAck::None => {}
            agent_doc_queue::finished_duplicate::CompletionReplyAck::Ambiguous(parents) => {
                anyhow::bail!(
                    "{}: --ack-text {:?} is the operator's completion reply under {} operator-verify rows ({}); no change was applied. Acknowledge one row by its full text instead.",
                    file.display(),
                    expected_head,
                    parents.len(),
                    parents
                        .iter()
                        .map(|parent| format!("{parent:?}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
            agent_doc_queue::finished_duplicate::CompletionReplyAck::Resolved {
                document: target,
                parent,
            } => {
                effects
                    .converge_document_or_disk(file, &target, &content, "queue_consume_ack_text")
                    .context("queue consume --ack-text: failed to converge document")?;
                save_snapshot_recovery_only(file, &target, "queue consume --ack-text writeback");
                let remaining = addressable_executable_rows(&target)?.len();
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "queue_consume_operator_completion_reply file={} head_hash={} remaining={} proof=operator_completion_reply (#dupdone)",
                        file.display(),
                        agent_doc_hash::content_hash(parent.trim()),
                        remaining,
                    ),
                );
                return Ok(Some(QueueConsumptionOutcome {
                    consumed_text: parent,
                    consumed_count: 1,
                    node_ops: Vec::new(),
                    remaining,
                    drained: remaining == 0,
                    auto: false,
                }));
            }
        }
    }

    let mut addressable = acknowledgeable_rows_for(&content, response)?;
    let attempts = crate::queue_claim::claim_states_for_content(file, &content)
        .context("queue consume --ack-text: failed to inspect queue attempt state")?;
    // `#parentstrike`: the exact text names a live row that has rows nested
    // under it. Lift its open follow-up and operator-verify rows to its level
    // first, so the strike closes only the parent; any other open row keeps
    // it open, and the refusal names each one.
    let mut lifted_rows: Vec<String> = Vec::new();
    if selector.is_none()
        && !response.is_failure()
        && exact_acknowledgement_rows(&addressable, expected_head, None, &attempts)?.is_none()
        && let Some(row_start) = live_parent_row_start(&content, expected_head)?
    {
        let plan = {
            let sources = crate::self_repair::ReconcileInputSources::load(file, &content);
            agent_doc_queue::followup_lift::plan_parent_close(&content, row_start, &|row: &str| {
                sources.is_claimed(row)
            })
        };
        if let Some(plan) = plan {
            if !plan.open_rows.is_empty() {
                anyhow::bail!(parent_close_refusal(file, &plan));
            }
            content = plan.document;
            lifted_rows = plan.lifted;
            addressable = acknowledgeable_rows_for(&content, response)?;
            if exact_acknowledgement_rows(&addressable, expected_head, None, &attempts)?.is_none() {
                anyhow::bail!(
                    "{}: --ack-text names the parent row {:?}, which is still not closable after \
                     lifting its open rows; no change was applied (#parentstrike).",
                    file.display(),
                    plan.parent,
                );
            }
        }
    }
    if let Some(rows) =
        exact_acknowledgement_rows(&addressable, expected_head, selector, &attempts)?
    {
        let row = rows[0];
        if !queue_prompt_text_is_free_text(&content, &row.lineage) {
            anyhow::bail!(
                "{}: --ack-text matched a non-free-text queue head. Use --ack-id/--id or \
                 the normal id-backed closeout path.",
                file.display()
            );
        }
        // `#adadvprstatedrift`: `Reported` is coordinator integration debt, not
        // worker-owned work still in flight. Once integration has materialized
        // the exact queue echo, an owner selector supplies the remaining
        // generation fence needed to close that attempt's exact projections.
        // Keep every other durable attempt state fail-closed, including `Lost`:
        // a stale visible owner annotation is not authority to close an
        // abandoned attempt.
        let row_identity = agent_doc_queue::queue_claim::claim_identity(&row.lineage);
        // `#attemptlineage`: an attempt whose worker is proven gone and owes no
        // hand-back (a `#promptpressure` requeue, a stopped harness freeze, a
        // lost attempt whose continue failed) protects no running work. The
        // coordinator's exact acknowledgement settles it with the row, so no
        // path ends with "delete the row". A worker that may still return, or
        // one whose finished result is unreported, still refuses.
        let mut settled_absent_attempt = None;
        if let Some(attempt) = attempts
            .iter()
            .find(|attempt| attempt.identity == row_identity)
        {
            let reported_owner_matches = matches!(
                selector,
                Some(AckTextSelector::Owner(expected_owner))
                    if attempt.state == agent_doc_queue::queue_claim::QueueClaimState::Reported
                        && attempt.owner == expected_owner.owner
                        && attempt.generation == expected_owner.generation
            );
            let absent_worker =
                agent_doc_queue::lost_running_recovery::worker_absent_and_settleable(attempt);
            // `#finishedackclose`: a worker that ended with its final
            // hand-back will not run again. The coordinator's exact
            // acknowledgement settles it, after the same integration proof a
            // reported attempt needs.
            let finished_worker =
                agent_doc_queue::lost_running_recovery::worker_finished_and_settleable(attempt);
            if absent_worker || finished_worker {
                settled_absent_attempt = Some((attempt.item_text.clone(), attempt.generation));
            }
            // `#queuefail`: a failure closes a row no worker is still working
            // on: a requeued or lost attempt, a quota-blocked one, or a report
            // the coordinator cannot integrate. A worker that may still be
            // running finishes, reports, or is frozen first.
            if response.is_failure() {
                use agent_doc_queue::queue_claim::QueueClaimState;
                // A recorded freeze (a harness stop, or the abandon a
                // requeue records) proves the worker is not running.
                let may_be_working = match attempt.state {
                    QueueClaimState::Claimed => true,
                    QueueClaimState::Running => attempt.frozen.is_none(),
                    _ => false,
                };
                if may_be_working {
                    anyhow::bail!(
                        "{}: queue fail refuses {:?} while its attempt may still be working \
                         (state={:?} owner={:?} generation={}); no change was applied. Let the \
                         worker report (`agent-doc queue report-complete`), or record that it \
                         stopped (`agent-doc queue freeze`), then fail the row (#queuefail).",
                        file.display(),
                        row.lineage,
                        attempt.state,
                        attempt.owner,
                        attempt.generation,
                    );
                }
            } else if !absent_worker && !finished_worker && !reported_owner_matches {
                anyhow::bail!(
                    "{}: --ack-text refuses queue work with a live claim. Complete or recover the \
                     worker attempt before acknowledging {:?}. state={:?} owner={:?} generation={}. \
                     Next: {}",
                    file.display(),
                    row.lineage,
                    attempt.state,
                    attempt.owner,
                    attempt.generation,
                    live_claim_ack_next_command(file, &row.lineage, attempt),
                );
            }
            // A settled absent attempt never reported, so it owes no
            // integration of its own; the acknowledgement's summary (or the
            // failure record) is the row's result.
            if !response.is_failure() && !absent_worker {
                crate::queue_lineage::require_integrated_claim_repo_work(file, attempt)?;
            }
        }
        let open_todo_ids = agent_doc_element::todo::open_todo_ids(&content);
        // `#parentstrike`: on a follow-up or `[operator-verify]` row the `🙋`
        // glyph is the tag's projection, not a request; only an open Todo
        // named by one of its ids holds it (as for the same row as a leaf).
        let hold_text = if agent_doc_queue::followup_lift::is_standalone_action_row(&row.lineage) {
            agent_doc_element_queue::strip_attempt_projection_prefix(&row.lineage)
        } else {
            row.lineage.as_str()
        };
        if agent_doc_document::queue_projection::operator_action_holds_row(
            hold_text,
            &open_todo_ids,
        ) {
            anyhow::bail!(
                "{}: --ack-text refuses {:?} while its linked operator action is open.",
                file.display(),
                row.lineage
            );
        }
        // `#orphanreportedrow`: a reported row whose kept response tree still
        // waits on an open operator request belongs to the operator. Strike
        // it only after the request is answered and its Todo is closed.
        if let Some(open) = rows
            .iter()
            .filter_map(|row| row.reported_origin.as_ref())
            .map(|origin| origin.open_request_ids(&open_todo_ids))
            .find(|open| !open.is_empty())
        {
            anyhow::bail!(
                "{}: refusing to strike reported row {:?}: its response still waits on the \
                 operator request {} (open in agent:todo). Act on the operator's answer and \
                 close that Todo first; no change was applied (#orphanreportedrow).",
                file.display(),
                row.lineage,
                open.iter()
                    .map(|id| format!("[#{id}]"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let node_keys = rows
            .iter()
            .map(|row| row.node_key.clone())
            .collect::<Vec<_>>();
        let consumed_count = node_keys.len();
        let mut target = consume_queue_nodes_by_key(&content, &node_keys)?;
        if !response.is_failure() {
            target = attach_stopped_row_responses_for_file(file, &content, target)?;
        }
        target = apply_ack_text_response(file, &content, target, response)?;
        let remaining = addressable_executable_rows(&target)?.len();
        if !response.is_failure() {
            let response_first_line = projected_capture_response_body(file)
                .and_then(|body| first_nonempty_line(&body).map(str::to_string));
            target = embed_consumed_prompt_in_response(
                &target,
                std::slice::from_ref(&row.lineage),
                response_first_line.as_deref(),
            );
            require_integrated_reported_repo_work_for_heads(
                file,
                &content,
                std::slice::from_ref(&row.lineage),
            )?;
        }
        target = reconcile_terminal_lifecycle_projection(file, target)?.0;
        let plan = QueueConsumptionPlan {
            consumed_text: row.lineage.clone(),
            consumed_texts: rows.iter().map(|row| row.lineage.clone()).collect(),
            node_ops: queue_consume_node_ops(&node_keys),
            remaining,
            drained: remaining == 0,
            auto: rows.iter().all(|row| row.auto),
            new_document: target.clone(),
            new_snapshot: target.clone(),
            save_snapshot: true,
        };
        record_queue_consumption_proofs_under_apply_guard(
            file,
            &plan,
            QueueConsumptionProofStage::BeforeMutation,
            apply_guard,
        )?;
        if let Err(err) =
            effects.converge_document_or_disk(file, &target, &authority, "queue_consume_ack_text")
        {
            let rendered = format!("{err:#}");
            if !agent_doc_turn::write_ownership::is_retained_cli_write_deferred(&rendered)
                && !agent_doc_turn::write_ownership::is_retained_delivery_projection_pending(
                    &rendered,
                )
            {
                return Err(err.context("queue consume --ack-text: failed to converge document"));
            }
            // `#ackonecall`: a retained write is durable unless something
            // superseded it. The current authority decides: the struck rows
            // gone means the strike landed, so settle and retire in this call.
            let live_before = addressable
                .iter()
                .filter(|candidate| candidate.lineage == row.lineage)
                .count();
            let live_now = effects
                .current_document_content(file, "queue_consume_ack_text_landed")
                .ok()
                .and_then(|current| acknowledgeable_rows_for(&current, response).ok())
                .map(|current| {
                    current
                        .iter()
                        .filter(|candidate| candidate.lineage == row.lineage)
                        .count()
                });
            match live_now {
                Some(live_now) if live_now + consumed_count <= live_before => {
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "queue_consume_ack_text_retained_landed file={} consumed_count={consumed_count} (#ackonecall)",
                            file.display(),
                        ),
                    );
                }
                _ => {
                    return Err(anyhow::Error::new(AckStrikeNotLanded {
                        deferral: err
                            .context("queue consume --ack-text: failed to converge document"),
                    }));
                }
            }
        }
        save_snapshot_recovery_only(file, &target, "queue consume --ack-text writeback");
        record_queue_consumption_proofs_under_apply_guard(
            file,
            &plan,
            QueueConsumptionProofStage::AfterMutation,
            apply_guard,
        )?;
        for lifted in &lifted_rows {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "queue_consume_parent_close_lifted file={} parent_hash={} row_hash={} (#parentstrike)",
                    file.display(),
                    agent_doc_hash::content_hash(row.lineage.trim()),
                    agent_doc_hash::content_hash(lifted.trim()),
                ),
            );
        }
        retire_exact_text_ack_strike(file, &row.lineage, selector, &target, &content);
        if let Some((item_text, generation)) = settled_absent_attempt.as_ref()
            && let Err(err) = crate::queue_claim::settle_absent_worker_attempt(
                file,
                item_text,
                *generation,
                "queue_consume_ack_text",
            )
        {
            eprintln!(
                "[queue] WARNING: could not settle the absent-worker attempt of generation {generation} in {} (queue_consume_ack_text): {err:#}",
                file.display()
            );
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{} file={} head_hash={} consumed_count={} remaining={} \
                 queue_active_preserved={} proof=operator_exact_lineage",
                if response.is_failure() {
                    "queue_fail_terminal"
                } else {
                    "queue_consume_exact_text_ack"
                },
                file.display(),
                agent_doc_hash::content_hash(row.lineage.trim()),
                consumed_count,
                remaining,
                fm.queue_active == Some(true),
            ),
        );
        return Ok(Some(QueueConsumptionOutcome {
            consumed_text: row.lineage.clone(),
            consumed_count,
            node_ops: plan.node_ops,
            remaining,
            drained: remaining == 0,
            auto: plan.auto,
        }));
    }

    if selector.is_some() || response.is_failure() {
        anyhow::bail!(
            "{}: --ack-text selector did not resolve an exact executable queue lineage; no change was applied.",
            file.display()
        );
    }

    if fm.queue_active == Some(true) {
        anyhow::bail!(
            "{}: --ack-text did not exactly match a unique executable queue leaf or nest-vector; \
             no change was applied. Active queues require that exact proof.",
            file.display()
        );
    }

    let components = element::parse(&content)?;
    let Some(queue) = components
        .iter()
        .find(|component| component.name == "queue")
    else {
        return Ok(None);
    };
    let queue_body = queue.content(&content);
    let entries = agent_doc_queue::document_queue::parse(queue_body)
        .context("queue consume --ack-text: failed to parse document queue")?;
    let observed_prompt =
        agent_doc_queue::document_queue::first_prompt(&entries).map(|prompt| prompt.text.clone());
    // A CRDT/editor projection failure can leave an otherwise valid queue head
    // without its Markdown list marker. The tolerant queue parser intentionally
    // classifies that row as inert `Freeform`, so ordinary dispatch and consume
    // must continue to ignore it. `--ack-text` is different: the operator
    // supplies the exact row as an explicit recovery proof. Admit only the first
    // freeform row, only when there is no canonical prompt to address, and retain
    // its exact parser span so the repair cannot drift onto neighboring work.
    let observed_freeform = if observed_prompt.is_none() {
        agent_doc_queue::document_queue::parse_spans(queue_body)?
            .into_iter()
            .find_map(|(entry, range)| match entry {
                QueueEntry::Freeform(text) => Some((text, range)),
                _ => None,
            })
    } else {
        None
    };
    let Some(observed_head) = observed_prompt
        .clone()
        .or_else(|| observed_freeform.as_ref().map(|(text, _)| text.clone()))
    else {
        return Ok(None);
    };

    if !queue_prompt_text_is_free_text(&content, &observed_head) {
        anyhow::bail!(
            "{}: --ack-text matched a non-free-text queue head. Use --ack-id/--id or \
             the normal id-backed closeout path.",
            file.display()
        );
    }

    let exact_freeform_match = observed_freeform.is_some();
    let expected = strip_priority_markers(expected_head);
    let observed = strip_priority_markers(&observed_head);
    if (exact_freeform_match && expected_head != observed_head)
        || (!exact_freeform_match && expected.trim() != observed.trim())
    {
        anyhow::bail!(
            "{}: --ack-text does not exactly match the paused queue head; no change \
             was applied. expected={:?} observed={:?}",
            file.display(),
            expected.trim(),
            observed.trim()
        );
    }

    let (node_ops, remaining, mut target) = if let Some((text, range)) = observed_freeform {
        let mut target = content.clone();
        let completed = agent_doc_queue::document_queue::render(&[QueueEntry::Completed(
            QueuePrompt::new(text),
        )]);
        target.replace_range(
            (queue.open_end + range.start)..(queue.open_end + range.end),
            &completed,
        );
        (Vec::new(), 0, target)
    } else {
        let node_keys = queue_prompt_node_keys_for_count(&content, 1)?;
        if node_keys.keys.len() != 1 {
            anyhow::bail!(
                "{}: refusing --ack-text because the paused queue head is not uniquely \
                 addressable (#qconsumenostrike).",
                file.display()
            );
        }
        let completed_entries =
            agent_doc_queue::document_queue::mark_first_n_prompts_completed(&entries, 1);
        let remaining = agent_doc_queue::document_queue::prompts(&completed_entries).len();
        let target = if node_keys.ast_backed {
            consume_queue_nodes_by_key(&content, &node_keys.keys)?
        } else {
            consume_queue_prompts_by_exact_spans(&content, std::slice::from_ref(&observed_head))?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "{}: refusing --ack-text because the parser could not prove the exact paused queue-head span (#qconsumenostrike).",
                        file.display()
                    )
                })?
        };
        let node_ops = if node_keys.ast_backed {
            queue_consume_node_ops(&node_keys.keys)
        } else {
            Vec::new()
        };
        (node_ops, remaining, target)
    };
    target = attach_stopped_row_responses_for_file(file, &content, target)?;
    target = apply_ack_text_response(file, &content, target, response)?;
    let response_first_line = projected_capture_response_body(file)
        .and_then(|body| first_nonempty_line(&body).map(str::to_string));
    target = embed_consumed_prompt_in_response(
        &target,
        std::slice::from_ref(&observed_head),
        response_first_line.as_deref(),
    );
    require_integrated_reported_repo_work_for_heads(
        file,
        &content,
        std::slice::from_ref(&observed_head),
    )?;
    target = reconcile_terminal_lifecycle_projection(file, target)?.0;

    let plan = QueueConsumptionPlan {
        consumed_text: observed_head.clone(),
        consumed_texts: vec![observed_head.clone()],
        node_ops,
        remaining,
        drained: remaining == 0,
        auto: agent_doc_queue::document_queue::has_auto_attr(&queue.attrs),
        new_document: target.clone(),
        // A paused exact acknowledgement is a recovery projection. Re-baseline
        // the snapshot to the editor-authoritative result instead of allowing a
        // stale pre-steering snapshot to veto the acknowledged head.
        new_snapshot: target.clone(),
        save_snapshot: true,
    };

    record_queue_consumption_proofs_under_apply_guard(
        file,
        &plan,
        QueueConsumptionProofStage::BeforeMutation,
        apply_guard,
    )?;
    effects
        .converge_document_or_disk(file, &target, &content, "queue_consume_ack_text")
        .context("queue consume --ack-text: failed to converge document")?;
    save_snapshot_recovery_only(file, &target, "queue consume --ack-text writeback");
    record_queue_consumption_proofs_under_apply_guard(
        file,
        &plan,
        QueueConsumptionProofStage::AfterMutation,
        apply_guard,
    )?;
    retire_exact_text_ack_strike(file, &observed_head, None, &target, &content);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_consume_exact_text_ack file={} head_hash={} remaining={} \
             queue_active_preserved=false proof=operator_exact_head",
            file.display(),
            agent_doc_hash::content_hash(observed.trim()),
            remaining
        ),
    );

    Ok(Some(QueueConsumptionOutcome {
        consumed_text: observed_head,
        consumed_count: 1,
        node_ops: plan.node_ops,
        remaining,
        drained: remaining == 0,
        auto: plan.auto,
    }))
}

/// `#acktextreceiptclose`: end the finished-work evidence of the row an
/// `--ack-text` strike closed, at the strike's own mutation boundary rather
/// than at a later closeout sweep. Call only after the successor `after`
/// (derived from `before`) was accepted.
///
/// Like every other binary strike, the struck row's `Reported` claim and
/// reported-release receipt end when no row with its identity is live in the
/// successor ([`crate::claim_release_receipt::retire_struck_with_projection_or_warn`]).
/// An `--ack-owner <owner#gen>` selector also names the exact attempt the
/// strike consumed, so that attempt's receipt closes (its response capture is
/// kept) and its `Reported` claim retires even while a duplicate row with the
/// same identity stays live. Without this the receipt stayed open until the
/// next closeout prune (sdk-dev 2026-11-05: struck 03:32Z, closed 17:04Z).
/// Failures are reported, never fatal: the successor is already accepted and
/// the next closeout prune still closes a receipt whose row has no live head.
/// `#parentstrike`: the byte offset of the one live group-parent row whose
/// lineage or text is `expected_head`, matched as an exact `--ack-text` is
/// (priority markers ignored; the binary's trailing `[#q-…]` optional).
/// `None` when no such row exists or several do.
fn live_parent_row_start(content: &str, expected_head: &str) -> Result<Option<usize>> {
    let components = element::parse(content)?;
    let queue_set = agent_doc_queue::queue_set::QueueSet::parse(content, &components)?;
    let nodes = agent_doc_markdown_ast::mutations::item_nodes_all(content, "queue")
        .context("queue consume --ack-text: failed to derive queue nodes")?;
    let mut used_nodes = vec![false; nodes.len()];
    let expected = strip_priority_markers(expected_head).trim().to_string();
    let sans_generated_id = |text: &str| {
        agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(
            strip_priority_markers(text).trim(),
        )
        .trim()
        .to_string()
    };
    let expected_sans = sans_generated_id(&expected);
    let mut exact = Vec::new();
    let mut loose = Vec::new();
    for block in queue_set.blocks() {
        let entries =
            agent_doc_queue::nested_claim_steer::expand_slice_if_installed(&block.entries);
        for (index, entry) in entries.iter().enumerate() {
            let QueueEntry::Prompt(prompt) = entry else {
                continue;
            };
            let display = strip_priority_markers(prompt.text.trim())
                .trim()
                .to_string();
            let node_index = nodes.iter().enumerate().find_map(|(node_index, node)| {
                if used_nodes.get(node_index).copied().unwrap_or(false) || node.item.struck {
                    return None;
                }
                let node_text = strip_priority_markers(node.item.text.trim());
                (node_text.trim() == display).then_some(node_index)
            });
            let Some(node_index) = node_index else {
                continue;
            };
            used_nodes[node_index] = true;
            if !agent_doc_queue::document_queue::entry_is_group_parent(entries.as_ref(), index) {
                continue;
            }
            let lineage =
                agent_doc_queue::document_queue::lineage_claim_text(entries.as_ref(), index)
                    .unwrap_or_else(|| display.clone());
            let start = nodes[node_index].item.start_byte;
            if strip_priority_markers(&lineage).trim() == expected || display == expected {
                exact.push(start);
            } else if sans_generated_id(&lineage) == expected_sans
                || sans_generated_id(&display) == expected_sans
            {
                loose.push(start);
            }
        }
    }
    let matches = if exact.is_empty() { loose } else { exact };
    Ok(match matches.as_slice() {
        [only] => Some(*only),
        _ => None,
    })
}

/// `#parentstrike`: why a finished parent row stays open, naming every open
/// row under it and the agent commands that close them. The agent closes
/// these rows; the message never asks the operator to strike or delete one.
fn parent_close_refusal(file: &Path, plan: &agent_doc_queue::followup_lift::ParentClose) -> String {
    let rows = plan
        .open_rows
        .iter()
        .map(|row| format!("\n  - {row}"))
        .collect::<String>();
    format!(
        "{}: refusing to strike {:?}: {} open row(s) are nested under it, and striking it would \
         close or hide them:{rows}\nNext: finish or close each open row first (let its worker \
         report, or `agent-doc queue consume {} --ack-text '<its nest vector>' --summary '…'` \
         once its work is done), then rerun this command. Open follow-up and operator-verify \
         rows are lifted to the parent's level automatically. No change was applied; closing \
         these rows is agent work, not an operator edit (#parentstrike).",
        file.display(),
        plan.parent,
        plan.open_rows.len(),
        file.display(),
    )
}

fn retire_exact_text_ack_strike(
    file: &Path,
    struck_head: &str,
    selector: Option<&AckTextSelector>,
    after: &str,
    before: &str,
) {
    const SOURCE: &str = "queue_consume_ack_text";
    crate::claim_release_receipt::retire_struck_with_projection_or_warn(
        file,
        &[struck_head.to_string()],
        after,
        before,
        SOURCE,
    );
    let Some(AckTextSelector::Owner(owner)) = selector else {
        return;
    };
    let identity = agent_doc_queue::queue_claim::claim_identity(struck_head);
    if let Err(err) = crate::queue_claim::retire_exact_reported_attempt_for_identity(
        file,
        &identity,
        &owner.owner,
        owner.generation,
        SOURCE,
    ) {
        eprintln!(
            "[queue] WARNING: could not end the claim of {} generation {} in {} ({SOURCE}): {err:#}",
            owner.owner,
            owner.generation,
            file.display()
        );
    }
    if let Err(err) = crate::claim_release_receipt::close_exact_reported_receipt(
        file,
        &owner.owner,
        owner.generation,
        SOURCE,
    ) {
        eprintln!(
            "[queue] WARNING: could not close the release receipt of {} generation {} in {} ({SOURCE}): {err:#}",
            owner.owner,
            owner.generation,
            file.display()
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn consume_queue_prompts_with_options(
    file: &Path,
    done_ids: &[String],
    free_text_count: usize,
    skip_visible_guard: bool,
    expected_head: Option<&str>,
    selected_heads: &[String],
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<Option<QueueConsumptionOutcome>> {
    consume_queue_prompts_with_options_fenced(
        file,
        done_ids,
        free_text_count,
        skip_visible_guard,
        expected_head,
        selected_heads,
        None,
        None,
        effects,
        apply_guard,
    )
}

#[allow(clippy::too_many_arguments)]
fn consume_queue_prompts_with_options_fenced(
    file: &Path,
    done_ids: &[String],
    free_text_count: usize,
    skip_visible_guard: bool,
    expected_head: Option<&str>,
    selected_heads: &[String],
    approved_head: Option<&ApprovedQueueHead>,
    response_body: Option<&str>,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<Option<QueueConsumptionOutcome>> {
    apply_guard.ensure_protects(file)?;
    // `#crdtstructops` Phase D follow-on: no file-TOCTOU flock across the
    // read-parse-write cycle. The detached single-writer consumes directly; the
    // editor-attached path converges via the relay. The consume still computes
    // the full re-rendered `new_document` (it re-renders the queue body), so the
    // write keeps `converge_document_or_disk` / `atomic_write`; the structural
    // `node_ops` ride alongside for the editor-attached relay path.
    let content = if skip_visible_guard {
        effects.force_disk_document_content(file, "queue_consume force_disk")?
    } else {
        effects.current_document_content(file, "queue_consume")?
    };
    let snapshot_content = load_snapshot_recovery_only(file, "queue consume planning");
    let Some(mut plan) = plan_queue_prompt_consumption_with_snapshot_and_count(
        file,
        &content,
        snapshot_content.as_deref(),
        done_ids,
        free_text_count,
    )?
    else {
        reconcile_terminal_lifecycle_projection_with_effects(
            file,
            &content,
            skip_visible_guard,
            effects,
            "queue_consume_terminal_active_repair",
        )?;
        return Ok(None);
    };
    // `#qheadannotation` never-drop backstop: an id consume of a head carrying an
    // unanswered operator annotation re-queues the annotation as its own line,
    // then re-plans the same consume over that document.
    let mut plan_base: Option<String> = None;
    if !done_ids.is_empty()
        && let Some(requeued_content) = requeue_unaddressed_queue_head_annotations(
            file,
            &content,
            &plan.consumed_texts,
            "queue_consume",
        )?
    {
        plan = plan_queue_prompt_consumption_with_snapshot_and_count(
            file,
            &requeued_content,
            snapshot_content.as_deref(),
            done_ids,
            free_text_count,
        )?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "queue consume: re-planning after re-queueing an operator annotation consumed \
                 nothing (#qheadannotation); refusing to drop the annotation"
            )
        })?;
        plan_base = Some(requeued_content);
    }
    let plan_base = plan_base.as_deref().unwrap_or(&content);
    if expected_head.is_some_and(|expected| plan.consumed_text.trim() != expected.trim()) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_consume_stale_head_noop expected_hash={} observed_hash={} recovery=monotonic_noop",
                agent_doc_hash::content_hash(expected_head.unwrap_or_default().trim()),
                agent_doc_hash::content_hash(plan.consumed_text.trim())
            ),
        );
        return Ok(None);
    }
    // `#qconsumeapprovedhead` (gh#240): the consume must take the head the
    // closeout's decision approved, not whatever leads the queue now. A
    // captured-finalize resume's repair pass struck the answered `#upgrade`
    // between the `respond` closeout's decision and this re-read, so the plan
    // landed on the next, unanswered `[#id]: go`, drained the queue, and
    // cleared `queue: go`. Node identity (strike-stable) separates two heads
    // with identical text.
    if let Some(approved) = approved_head {
        let consumed_node_key = plan.node_ops.first().map(|op| op.node_id.as_str());
        if !approved_queue_head_matches(approved, &plan.consumed_text, consumed_node_key) {
            let approved_hash = match approved {
                ApprovedQueueHead::NoHead => "none".to_string(),
                ApprovedQueueHead::Head { text, .. } => agent_doc_hash::content_hash(text),
            };
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "queue_consume_unapproved_head_noop file={} approved_hash={} observed_hash={} \
                     recovery=monotonic_noop #qconsumeapprovedhead",
                    file.display(),
                    approved_hash,
                    agent_doc_hash::content_hash(plan.consumed_text.trim())
                ),
            );
            return Ok(None);
        }
    }
    // `#qselectedheadonly`: a free-text closeout may consume only a head
    // preflight selected for this cycle. When the answered-strike already struck
    // the selected head, the leading head is the NEXT operator prompt, which no
    // response has answered (agent-doc-bugs.md 2026-09-30: an empty-stdin
    // `write --commit` repair struck `commit the uncommitted files` and then
    // consumed `fix .../issues/64`).
    if !selected_heads.is_empty()
        && !selected_heads
            .iter()
            .any(|selected| same_queue_head_text(selected, &plan.consumed_text))
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_consume_unselected_head_noop observed_hash={} selected={} recovery=monotonic_noop #qselectedheadonly",
                agent_doc_hash::content_hash(plan.consumed_text.trim()),
                selected_heads.len()
            ),
        );
        return Ok(None);
    }

    // `#queuesubagents` (GH #308): an unclaimed queue-level subagent head is
    // coordinator dispatch work, not an inline closeout's head to consume. A
    // reported claim, durable release receipt, or binary completion cell is the
    // opposite: the worker handoff is complete and coordinator closeout may
    // consume the response it just integrated.
    // Apply the same derived ownership projection as preflight/session-check so
    // the write seam fails closed even if a stale caller selected the head.
    let out_of_loop = crate::subagent_dispatch::out_of_loop_items_for_content(file, &content);
    let released_reported =
        crate::claim_release_receipt::reported_items_for_content(file, &content);
    let consumed_identity = agent_doc_queue::queue_claim::claim_identity(&plan.consumed_text);
    let actively_reported = crate::queue_claim::claim_states_for_content(file, &content)
        .map(|claims| {
            claims.into_iter().any(|claim| {
                claim.state == agent_doc_queue::queue_claim::QueueClaimState::Reported
                    && claim.identity == consumed_identity
            })
        })
        .unwrap_or(false);
    let completion_reported = crate::queue_claim::completion_evidence_head_texts(&content)
        .iter()
        .any(|head| same_queue_head_text(head, &plan.consumed_text));
    if out_of_loop.claims(&plan.consumed_text)
        && !released_reported.claims(&plan.consumed_text)
        && !actively_reported
        && !completion_reported
    {
        eprintln!(
            "[queue] WARNING: refusing to consume subagent-owned or dispatchable head {:?}; claim and dispatch it, or report worker complete before consuming it (#queuesubagents, GH #308)",
            plan.consumed_text
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_consume_subagent_head_refused head_hash={} #queuesubagents",
                agent_doc_hash::content_hash(plan.consumed_text.trim())
            ),
        );
        return Ok(None);
    }

    require_integrated_reported_repo_work_for_heads(file, &content, &plan.consumed_texts)?;

    // `#atomicstrikeresponse`: a response closeout's strike carries its
    // response lookup child in this same target, so the write below (and any
    // retained delivery of it) lands both or neither.
    plan.new_document = project_closeout_strike_with_response_backlink(
        file,
        plan_base,
        std::mem::take(&mut plan.new_document),
        response_body,
    )?;
    if plan.save_snapshot
        && let Some(snapshot_before) = snapshot_content.as_deref()
    {
        plan.new_snapshot = project_closeout_snapshot_strike_with_response_backlink(
            file,
            snapshot_before,
            std::mem::take(&mut plan.new_snapshot),
            response_body,
        );
    }

    // `#subagentcompletionfeedback`: report-complete's cell is a transient
    // recovery placeholder, not the integrated response. Retire only cells for
    // heads this exact closeout proved and struck; concurrent/unmatched reports
    // remain durable. Keep the snapshot aligned with the same semantic change.
    let (new_document, mut retired_completion_keys) =
        agent_doc_queue::queue_consume::retire_consumed_completion_feedback(
            &plan.new_document,
            &plan.consumed_texts,
        );
    retired_completion_keys.extend(
        effects
            .retained_completion_feedback_keys_for_heads(file, &plan.consumed_texts)
            .context("queue consume: failed to inspect retained completion feedback")?,
    );
    plan.new_document = new_document;
    plan.new_snapshot = agent_doc_queue::queue_consume::retire_consumed_completion_feedback(
        &plan.new_snapshot,
        &plan.consumed_texts,
    )
    .0;

    // `#operatorrequesttodoterminal`: consuming an exact request/decision row
    // terminalizes its same-id operator receipt in the very same document
    // target. This also covers queue policies which clear struck rows, while a
    // still-live duplicate keeps the todo open.
    let todo_reconciliation =
        agent_doc_queue::queue_consume::reconcile_terminal_operator_request_todos(
            &plan.new_document,
            &plan.consumed_texts,
        )?;
    plan.new_document = todo_reconciliation.content;
    plan.new_snapshot = agent_doc_queue::queue_consume::reconcile_terminal_operator_request_todos(
        &plan.new_snapshot,
        &plan.consumed_texts,
    )?
    .content;

    // `#activeterminalprojection`: queue consumption is the durable integration
    // boundary for a reported handoff. Re-derive the informational active index
    // in the same successor so a terminal closeout/background handoff cannot
    // leave `reported` or `running` metadata behind until the next foreground
    // preflight. Work whose source row remains unstruck (including Reported or
    // Lost integration debt) is retained by the projection.
    plan.new_document = reconcile_terminal_lifecycle_projection(file, plan.new_document)?.0;
    plan.new_snapshot = reconcile_terminal_lifecycle_projection(file, plan.new_snapshot)?.0;

    record_queue_consumption_proofs_under_apply_guard(
        file,
        &plan,
        QueueConsumptionProofStage::BeforeMutation,
        apply_guard,
    )?;

    // `#fcc0`: converge the queue-consume write through the editor IPC when a JB
    // listener is active (no `File Cache Conflict` dialog); fall back to the
    // guarded disk write otherwise. The force-disk repair path keeps its raw
    // bypass — it deliberately skips IPC/IDE and the visible-write guard.
    if skip_visible_guard {
        effects
            .atomic_write(file, &plan.new_document)
            .context("queue consume: failed to write document")?;
    } else {
        converge_awaiting_retained_delivery(
            effects,
            file,
            &plan.new_document,
            &retired_completion_keys,
            "queue_consume",
            || {
                effects.converge_document_or_disk(
                    file,
                    &plan.new_document,
                    &content,
                    "queue_consume",
                )
            },
        )
        .context("queue consume: failed to write document")?;
    }
    if plan.save_snapshot {
        save_snapshot_recovery_only(file, &plan.new_snapshot, "queue consume writeback");
    }
    record_queue_consumption_proofs_under_apply_guard(
        file,
        &plan,
        QueueConsumptionProofStage::AfterMutation,
        apply_guard,
    )?;

    // `#claimstrike` / GH #303: id-backed heads reach this consume path rather
    // than the free-text strike path below. End their claims at the same
    // successful mutation boundary so a Reported attempt cannot survive the
    // strike and attach to a later operator re-add of the same `#id`.
    release_claims_on_struck_heads(file, &content, &plan.consumed_texts);

    for id in &todo_reconciliation.completed_ids {
        eprintln!("[todo] auto-done: #{id} (its operator-request queue row is terminal)");
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "todo_auto_done file={} id={} trigger=operator_request_queue_row_terminal",
                file.display(),
                id
            ),
        );
    }

    let outcome = QueueConsumptionOutcome {
        consumed_text: plan.consumed_text.clone(),
        consumed_count: plan.consumed_texts.len(),
        node_ops: plan.node_ops.clone(),
        remaining: plan.remaining,
        drained: plan.drained,
        auto: plan.auto,
    };
    if plan.consumed_texts.len() == 1 {
        eprintln!(
            "[queue] consumed: {:?} (remaining: {})",
            plan.consumed_text, plan.remaining
        );
    } else {
        eprintln!(
            "[queue] consumed {} item(s): {:?} (remaining: {})",
            plan.consumed_texts.len(),
            plan.consumed_texts,
            plan.remaining
        );
    }
    if plan.drained {
        eprintln!("[queue] drained — cleared queue_active");
    } else if plan.auto {
        eprintln!(
            "[queue] auto queue has {} prompt(s) remaining after this closeout",
            plan.remaining
        );
    }

    // #recguard-wedge-escape: a consumed head means the loop advanced, so reset
    // any owner-pane self-invocation wedge counter. Otherwise a future re-add of
    // the same head text could inherit a stale count and halt prematurely.
    if let Err(err) = agent_doc_owner_pane_io::clear(file) {
        eprintln!(
            "[recguard-wedge] WARNING: failed to clear wedge counter for {}: {}",
            file.display(),
            err
        );
    }

    Ok(Some(outcome))
}

/// `#qheadannotation` never-drop backstop for the id consume paths.
///
/// The pre-capture closeout gate refuses an id completion whose live head
/// carries an unanswered operator annotation, but a post-capture consume can
/// still observe an annotation the gate's witness could not (the operator typed
/// it after the response was captured). At that point failing closed would
/// strand a captured response, so the annotation is instead re-queued verbatim
/// as its own free-text line directly after the head: the head is consumed by
/// id as before, and the operator's text survives as the next queue item.
/// Evidence is the cycle's captured response and the document cut being
/// mutated (which holds the materialized response).
fn requeue_unaddressed_queue_head_annotations(
    file: &Path,
    content: &str,
    consumed_heads: &[String],
    source: &str,
) -> Result<Option<String>> {
    if consumed_heads.is_empty() {
        return Ok(None);
    }
    let captured = projected_capture_response_body(file);
    let mut evidence = vec![content];
    if let Some(captured) = captured.as_deref() {
        evidence.push(captured);
    }
    let Some((updated, requeued)) =
        agent_doc_queue::queue_head_annotation::requeue_unaddressed_annotations(
            content,
            consumed_heads,
            &evidence,
        )?
    else {
        return Ok(None);
    };
    for annotation in &requeued {
        eprintln!(
            "[queue] WARNING: #{} was completed without answering its operator annotation {:?}; \
             re-queued the annotation as its own queue item (#qheadannotation)",
            annotation.id, annotation.annotation_verbatim
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_head_annotation_requeued file={} id={} annotation_hash={} source={} #qheadannotation",
                file.display(),
                annotation.id,
                agent_doc_hash::content_hash(&annotation.annotation_verbatim),
                source
            ),
        );
    }
    Ok(Some(updated))
}

struct QueueConsumptionProofRuntimeEffects;

impl QueueConsumptionProofEffects for QueueConsumptionProofRuntimeEffects {
    fn append_state_event(
        &self,
        project_root: &Path,
        event: &agent_doc_state_backbone::StateEvent,
    ) -> Result<bool> {
        publish_reactive_state_event(project_root, event)
    }

    fn log_op(&self, file: &Path, message: &str) {
        agent_doc_ops_log_io::log_op(file, message);
    }

    fn now_millis(&self) -> u64 {
        now_millis()
    }
}

const QUEUE_CONSUMPTION_PROOF_EFFECTS: QueueConsumptionProofRuntimeEffects =
    QueueConsumptionProofRuntimeEffects;

#[cfg(not(test))]
fn publish_reactive_state_event(
    project_root: &Path,
    event: &agent_doc_state_backbone::StateEvent,
) -> Result<bool> {
    agent_doc_controller_io::project_controller::publish_state_event(project_root, event)
}

#[cfg(test)]
fn publish_reactive_state_event(
    project_root: &Path,
    event: &agent_doc_state_backbone::StateEvent,
) -> Result<bool> {
    agent_doc_controller_io::project_controller::append_state_event_for_test(project_root, event)
}

pub fn record_queue_consumption_proofs(
    file: &Path,
    plan: &QueueConsumptionPlan,
    stage: QueueConsumptionProofStage,
) -> Result<()> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    record_queue_consumption_proofs_under_apply_guard(file, plan, stage, &apply_guard)
}

#[doc(hidden)]
pub fn record_queue_consumption_proofs_under_apply_guard(
    file: &Path,
    plan: &QueueConsumptionPlan,
    stage: QueueConsumptionProofStage,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<()> {
    apply_guard.ensure_protects(file)?;
    record_queue_consumption_proofs_with_effects(
        &QUEUE_CONSUMPTION_PROOF_EFFECTS,
        file,
        plan,
        stage,
    )
}

pub fn observe_authoritative_queue_state(file: &Path, content: &str) -> Result<usize> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    observe_authoritative_queue_state_under_apply_guard(file, content, &apply_guard)
}

#[doc(hidden)]
pub fn observe_authoritative_queue_state_under_apply_guard(
    file: &Path,
    content: &str,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<usize> {
    apply_guard.ensure_protects(file)?;
    // GH #96 (second site) / GH #119: a document without an `agent:queue`
    // component has no queue lifecycle to project. The controller projection
    // would fail with "component `queue` was not found" and every commit of
    // such a document printed a spurious authority-projection warning.
    if !has_queue_component(content) {
        return Ok(0);
    }
    let canonical = file.canonicalize().with_context(|| {
        format!(
            "queue authority observation: failed to canonicalize {}",
            file.display()
        )
    })?;
    let project_root = agent_doc_fs::find_project_root(&canonical).with_context(|| {
        format!(
            "queue authority observation: project root not found for {}",
            file.display()
        )
    })?;
    agent_doc_controller_io::project_controller::ensure_controller_running_for_file(&canonical)?;
    retry_queue_authority_awaiting_projection(
        QUEUE_AUTHORITY_PROJECTION_LAG_BUDGET,
        || {
            agent_doc_controller_io::project_controller::observe_queue_authority(
                &project_root,
                &canonical,
                content,
            )
        },
        agent_doc_controller_io::project_controller::controller_commit_refusal_awaits_projection,
        || std::thread::sleep(QUEUE_AUTHORITY_PROJECTION_LAG_BACKOFF),
        |event| agent_doc_ops_log_io::log_op(file, &format!("{event} file={}", file.display())),
    )
}

/// `#respondfalseerror`: how long one queue-authority observation keeps asking
/// while the controller reports that the document's derived state projection
/// has not activated the applied state yet.
///
/// The controller's read-your-writes barrier waits at most 2s per ask and then
/// refuses with `recovery=await_live_projection_then_retry_controller_commit`.
/// On 2026-11-04 (`agent-doc-bugs.md`, cycles 1793834587613, 1793835295040,
/// 1793836980789) closeout's waiting-on-you refresh hit that refusal right after
/// its own retained write landed, `respond` exited non-zero with the dogfood fix
/// prompt, and the retained worker committed the same cycle two seconds later.
/// The refusal names its own recovery, so the observation re-asks inside this
/// budget instead of surfacing the first one.
const QUEUE_AUTHORITY_PROJECTION_LAG_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(10);
/// Pause between two asks. Each ask already blocks on the activation barrier,
/// so this only keeps a controller that refuses immediately from hot-looping.
const QUEUE_AUTHORITY_PROJECTION_LAG_BACKOFF: std::time::Duration =
    std::time::Duration::from_millis(100);

/// The I/O-free core of [`observe_authoritative_queue_state`]'s projection-lag
/// retry. An error `awaits_projection` classifies as a transient projection lag
/// is asked again while the budget allows; any other error, and the last lag
/// refusal once the budget is spent, propagates unchanged.
fn retry_queue_authority_awaiting_projection<T>(
    budget: std::time::Duration,
    mut attempt: impl FnMut() -> Result<T>,
    awaits_projection: impl Fn(&anyhow::Error) -> bool,
    mut pause: impl FnMut(),
    mut log: impl FnMut(String),
) -> Result<T> {
    // `#implementlazilyowned`: Lazily owns the re-ask. Each ask is one claimed
    // attempt; a projection-lag refusal inside the budget is `Retryable` and
    // re-claimed after the pause, the value is the applied receipt, and any
    // other error (or the last lag refusal once the budget is spent) is a
    // rejection returned unchanged.
    let started = std::time::Instant::now();
    let drive = agent_doc_effect_cas::drive_effect_epochs(
        "queue-authority-projection-lag",
        "queue-authority:unobserved",
        u32::MAX,
        &mut |epoch| {
            let asks = epoch.attempt;
            let err = match attempt() {
                Ok(value) => {
                    if asks > 1 {
                        log(format!(
                            "queue_authority_projection_lag_settled asks={asks} waited_ms={}",
                            started.elapsed().as_millis()
                        ));
                    }
                    return Ok(agent_doc_effect_cas::EpochStep::Applied {
                        receipt: value,
                        authority: format!("queue-authority:ask:{asks}"),
                    });
                }
                Err(err) => err,
            };
            if !awaits_projection(&err) {
                return Err(err);
            }
            if started.elapsed() >= budget {
                log(format!(
                    "queue_authority_projection_lag_exhausted asks={asks} waited_ms={} budget_ms={}",
                    started.elapsed().as_millis(),
                    budget.as_millis()
                ));
                return Err(err);
            }
            Ok(agent_doc_effect_cas::EpochStep::Retryable(err))
        },
        &mut |_, _| {
            pause();
            Ok(agent_doc_effect_cas::Pace::Continue)
        },
    )?;
    match drive {
        agent_doc_effect_cas::EpochDrive::Applied(value) => Ok(value),
        agent_doc_effect_cas::EpochDrive::Exhausted { reason, .. }
        | agent_doc_effect_cas::EpochDrive::Stopped { reason, .. } => Err(reason),
    }
}

/// Refresh the closeout-maintained operator-work tree through the same
/// editor-authoritative queue write path as queue consumption.
///
/// The response must already be materialized in the exact authority cut. This
/// keeps a captured-but-undelivered response from publishing follow-up state
/// ahead of its own closeout.
pub fn refresh_waiting_on_you_tree(
    file: &Path,
    response_body: &str,
    force_disk: bool,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<bool> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    refresh_waiting_on_you_tree_under_apply_guard(
        file,
        response_body,
        force_disk,
        effects,
        &apply_guard,
    )
}

#[doc(hidden)]
pub fn refresh_waiting_on_you_tree_under_apply_guard(
    file: &Path,
    response_body: &str,
    force_disk: bool,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<bool> {
    apply_guard.ensure_protects(file)?;
    if response_body.trim().is_empty() {
        return Ok(false);
    }
    let content = if force_disk {
        effects.force_disk_document_content(file, "waiting_on_you_tree force_disk")?
    } else {
        effects.current_document_content(file, "waiting_on_you_tree")?
    };
    if !agent_doc_turn::response_replay::response_materialized_in_content(response_body, &content) {
        return Ok(false);
    }
    let Some(target) =
        agent_doc_queue::queue_consume::project_waiting_on_you_tree(&content, response_body)?
    else {
        return Ok(false);
    };
    if force_disk {
        effects
            .atomic_write(file, &target)
            .context("Waiting on you projection: failed to write document")?;
    } else {
        converge_awaiting_retained_delivery(
            effects,
            file,
            &target,
            &HashSet::new(),
            "waiting_on_you_tree",
            || effects.converge_document_or_disk(file, &target, &content, "waiting_on_you_tree"),
        )
        .context("Waiting on you projection: failed to converge document")?;
    }
    // The retained editor intent may have become visible before its delivery
    // receipt settled. An operator can answer inside that new tree during this
    // interval, including deleting another generated queue/response subtree.
    // Re-read authority after convergence and fold only the owning queue
    // component into the checkpoint candidate: this commits those early queue
    // edits without absorbing unrelated steering elsewhere in the document.
    let checkpoint_target = if force_disk {
        target.clone()
    } else {
        let authoritative =
            effects.current_document_content(file, "waiting_on_you_tree settled")?;
        agent_doc_queue::queue_consume::fold_authoritative_waiting_queue_component(
            &target,
            &authoritative,
        )?
        .unwrap_or_else(|| target.clone())
    };
    agent_doc_snapshot_io::checkpoint_document_baseline(
        file,
        &checkpoint_target,
        agent_doc_ops_log_io::log_op,
    )?;
    observe_authoritative_queue_state_under_apply_guard(file, &checkpoint_target, apply_guard)?;
    Ok(true)
}

fn has_queue_component(content: &str) -> bool {
    agent_doc_element::element::parse(content)
        .map(|components| components.iter().any(|component| component.name == "queue"))
        // An unparseable document still goes to the controller, which reports
        // the real parse error instead of this guard hiding it.
        .unwrap_or(true)
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Persist a searchable response-cell backlink on every managed-list prompt
/// completed by the current response closeout, plus every still-live origin of
/// a blocking operator request in that response. The return value remains the
/// count of completed prompts; projecting a live choice never reports it done.
///
/// `before` is the authoritative cut captured before queue consumption. The
/// pure projection compares it with current authority, so repeated prompt text
/// from an older cycle is never relabeled. Snapshot recovery receives the same
/// projection to preserve the closeout boundary.
pub fn annotate_newly_completed_queue_prompts_with_response_id(
    file: &Path,
    before: &str,
    response_body: &str,
    skip_visible_guard: bool,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<usize> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    annotate_newly_completed_queue_prompts_with_response_id_under_apply_guard(
        file,
        before,
        response_body,
        skip_visible_guard,
        effects,
        &apply_guard,
    )
}

#[doc(hidden)]
pub fn annotate_newly_completed_queue_prompts_with_response_id_under_apply_guard(
    file: &Path,
    before: &str,
    response_body: &str,
    skip_visible_guard: bool,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<usize> {
    apply_guard.ensure_protects(file)?;
    if response_body.trim().is_empty() {
        return Ok(0);
    }
    let current = if skip_visible_guard {
        effects.force_disk_document_content(file, "queue_response_backlink force_disk")?
    } else {
        effects.current_document_content(file, "queue_response_backlink")?
    };
    let addressed_at = addressed_at_for_current_cycle(file);
    let materialized =
        agent_doc_turn::response_replay::response_materialized_in_content(response_body, &current);
    let linked = if materialized {
        agent_doc_queue::queue_consume::annotate_newly_struck_queue_items_with_response_id_at(
            before,
            &current,
            response_body,
            &addressed_at,
        )?
    } else {
        current.clone()
    };
    // An unmaterialized capture is not copied. A stop explanation already in
    // the document (a completion cell, a landed echo) still backs the row.
    let target = agent_doc_queue::queue_consume::attach_stopped_row_responses(
        before,
        &linked,
        "",
        &addressed_at,
    )?;
    if target == current {
        return Ok(0);
    }

    let target_response_ids = projected_queue_response_ids(&target)?;
    let current_response_ids = projected_queue_response_ids(&current)?;
    let mut response_ids = target_response_ids
        .iter()
        .filter(|response_id| {
            target_response_ids
                .iter()
                .filter(|candidate| *candidate == *response_id)
                .count()
                > current_response_ids
                    .iter()
                    .filter(|candidate| *candidate == *response_id)
                    .count()
        })
        .cloned()
        .collect::<Vec<_>>();
    response_ids.sort();
    response_ids.dedup();
    let newly_projected = response_ids
        .iter()
        .map(|response_id| {
            target_response_ids
                .iter()
                .filter(|candidate| *candidate == response_id)
                .count()
                .saturating_sub(
                    current_response_ids
                        .iter()
                        .filter(|candidate| *candidate == response_id)
                        .count(),
                )
        })
        .sum::<usize>();
    let annotated = newly_struck_queue_prompt_count(before, &current).min(newly_projected);

    if skip_visible_guard {
        effects.atomic_write(file, &target)?;
    } else {
        // This projection owns both sides of the lookup: inert queue children
        // and the identity-neutral marker inside the exchange response. A
        // queue-only structural batch would silently drop the exchange edit.
        converge_awaiting_retained_delivery(
            effects,
            file,
            &target,
            &HashSet::new(),
            "queue_response_backlink",
            || {
                effects.converge_document_or_disk(
                    file,
                    &target,
                    &current,
                    "queue_response_backlink",
                )
            },
        )?;
    }

    if let Some(snapshot) = load_snapshot_recovery_only(file, "queue response backlink snapshot") {
        let linked = if agent_doc_turn::response_replay::response_materialized_in_content(
            response_body,
            &snapshot,
        ) {
            match agent_doc_queue::queue_consume::annotate_newly_struck_queue_items_with_response_id_at(
                before,
                &snapshot,
                response_body,
                &addressed_at,
            ) {
                Ok(updated) => updated,
                Err(error) => {
                    log_snapshot_recovery_warning(file, "queue response backlink snapshot", error);
                    snapshot.clone()
                }
            }
        } else {
            snapshot.clone()
        };
        match agent_doc_queue::queue_consume::attach_stopped_row_responses(
            before,
            &linked,
            "",
            &addressed_at,
        ) {
            Ok(updated) if updated != snapshot => {
                save_snapshot_recovery_only(file, &updated, "queue response backlink snapshot")
            }
            Ok(_) => {}
            Err(error) => {
                log_snapshot_recovery_warning(file, "queue response backlink snapshot", error)
            }
        }
    }

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_response_backlink file={} response_ids={} prompts={annotated}",
            file.display(),
            response_ids.join(",")
        ),
    );
    // `#answerack`: operator answers this response consumed are struck with a
    // `**Consumed by:**` child naming it.
    let consumed_answers =
        consumed_answer_rows(&target).saturating_sub(consumed_answer_rows(&current));
    if consumed_answers > 0 {
        eprintln!(
            "[queue] acknowledged {consumed_answers} consumed operator answer(s) in their waiting packets"
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_answer_ack file={} answers={consumed_answers}",
                file.display()
            ),
        );
    }
    Ok(annotated)
}

/// `#atomicstrikeresponse`: fold this closeout's response lookup child into a
/// strike target, so the struck row and its `**Response [#r-…]**` /
/// `**Closed by:**` child are ONE document change on ONE authority path.
///
/// The response backlink used to be a later, separate write
/// ([`annotate_newly_completed_queue_prompts_with_response_id`]). When a
/// closeout failed between the two (2026-11-03 sdk-dev `q-c2010d98af04`), the
/// strike had already landed and the backlink never ran: the replayed
/// closeout's pre-write cut already held the row struck, so nothing was
/// "newly" struck and the row stayed bare forever. Projecting both into the
/// strike's own target means a refused or retained strike carries its child,
/// and a replay replays both or neither.
///
/// `before` is the authority cut the strike was derived from, `struck` the
/// strike target. Without a response, or when the response is not yet
/// materialized in `struck`, the target is returned unchanged; the projection
/// is idempotent, so the later standalone backlink pass converges as a no-op
/// over rows this already linked. A projection refusal (an ambiguous section,
/// unpublished work) is an error: the strike must not land without its child.
pub fn project_closeout_strike_with_response_backlink(
    file: &Path,
    before: &str,
    struck: String,
    response_body: Option<&str>,
) -> Result<String> {
    let Some(response_body) = response_body.filter(|body| !body.trim().is_empty()) else {
        return Ok(struck);
    };
    if struck == before {
        return Ok(struck);
    }
    let addressed_at = addressed_at_for_current_cycle(file);
    let linked = if agent_doc_turn::response_replay::response_materialized_in_content(
        response_body,
        &struck,
    ) {
        agent_doc_queue::queue_consume::annotate_newly_struck_queue_items_with_response_id_at(
            before,
            &struck,
            response_body,
            &addressed_at,
        )
        .context(
            "queue strike: refusing to land a strike without its response backlink (#atomicstrikeresponse)",
        )?
    } else {
        // The capture is not in the document, so it is not copied onto the row.
        struck
    };
    agent_doc_queue::queue_consume::attach_stopped_row_responses(before, &linked, "", &addressed_at)
        .context(
            "queue strike: refusing to land a strike without its response backlink (#atomicstrikeresponse)",
        )
}

/// Snapshot-recovery twin of [`project_closeout_strike_with_response_backlink`]:
/// the snapshot is recovery-only, so a refusal here is logged and the plain
/// strike snapshot is kept.
fn project_closeout_snapshot_strike_with_response_backlink(
    file: &Path,
    before: &str,
    struck_snapshot: String,
    response_body: Option<&str>,
) -> String {
    let Some(response_body) = response_body.filter(|body| !body.trim().is_empty()) else {
        return struck_snapshot;
    };
    let addressed_at = addressed_at_for_current_cycle(file);
    let linked = if agent_doc_turn::response_replay::response_materialized_in_content(
        response_body,
        &struck_snapshot,
    ) {
        match agent_doc_queue::queue_consume::annotate_newly_struck_queue_items_with_response_id_at(
            before,
            &struck_snapshot,
            response_body,
            &addressed_at,
        ) {
            Ok(updated) => updated,
            Err(error) => {
                log_snapshot_recovery_warning(
                    file,
                    "queue strike response backlink snapshot",
                    error,
                );
                struck_snapshot
            }
        }
    } else {
        struck_snapshot
    };
    match agent_doc_queue::queue_consume::attach_stopped_row_responses(
        before,
        &linked,
        "",
        &addressed_at,
    ) {
        Ok(updated) => updated,
        Err(error) => {
            log_snapshot_recovery_warning(
                file,
                "queue strike stopped-row response snapshot",
                error,
            );
            linked
        }
    }
}

fn consumed_answer_rows(content: &str) -> usize {
    content
        .lines()
        .filter(|line| {
            line.trim_start()
                .strip_prefix("- ")
                .is_some_and(agent_doc_queue::answer_ack::is_consumed_by)
        })
        .count()
}

fn projected_queue_response_ids(content: &str) -> Result<Vec<String>> {
    let mut response_ids = Vec::new();
    for queue in element::parse(content)?
        .into_iter()
        .filter(|component| component.name == "queue")
    {
        for line in queue.content(content).lines() {
            let marker = line
                .trim()
                .strip_prefix("- ")
                .unwrap_or_else(|| line.trim());
            let response_id = if let Some(rest) = marker.strip_prefix("**Response ") {
                let Some((response_id, _)) = rest.split_once("**") else {
                    continue;
                };
                response_id.trim_end_matches(':')
            } else if let Some(response_id) = marker.strip_prefix("**Closed by:** ") {
                response_id
            } else {
                continue;
            };
            if agent_doc_markdown_ast::exchange_tree::is_compact_response_id(response_id) {
                response_ids.push(response_id.to_string());
            }
        }
    }
    Ok(response_ids)
}

fn newly_struck_queue_prompt_count(before: &str, after: &str) -> usize {
    let struck_before = agent_doc_markdown_ast::mutations::item_nodes_all(before, "queue")
        .map(|nodes| {
            nodes
                .into_iter()
                .filter(|node| node.item.struck)
                .map(|node| node.node_key)
                .collect::<HashSet<_>>()
        })
        .unwrap_or_default();

    agent_doc_markdown_ast::mutations::item_nodes_all(after, "queue")
        .map(|nodes| {
            nodes
                .into_iter()
                .filter(|node| {
                    node.item.struck
                        && !struck_before.contains(&node.node_key)
                        && node.item.surface
                            != agent_doc_markdown_ast::overlay::ItemSurface::MultilinePrompt
                })
                .count()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod response_projection_id_tests {
    use super::projected_queue_response_ids;

    #[test]
    fn reads_summary_and_lookup_response_children() {
        let content = concat!(
            "<!-- agent:queue -->\n",
            "- ~~summary~~\n",
            "  - **Response [#r-0123456789ab]:** Done.\n",
            "- ~~lookup~~\n",
            "  - **Response [#r-abcdef012345]**\n",
            "- ~~backlink~~\n",
            "  - **Closed by:** [#r-0123456789ab]\n",
            "<!-- /agent:queue -->\n",
        );
        assert_eq!(
            projected_queue_response_ids(content).unwrap(),
            [
                "[#r-0123456789ab]",
                "[#r-abcdef012345]",
                "[#r-0123456789ab]"
            ]
        );
    }
}

fn attach_stopped_row_responses_for_file(
    file: &Path,
    before: &str,
    after: String,
) -> Result<String> {
    let addressed_at = addressed_at_for_current_cycle(file);
    attach_stopped_row_responses_at(before, after, &addressed_at)
}

fn attach_stopped_row_responses_at(
    before: &str,
    after: String,
    addressed_at: &str,
) -> Result<String> {
    agent_doc_queue::queue_consume::attach_stopped_row_responses(before, &after, "", addressed_at)
}

/// The turn start is a stable, durable timestamp source for every recomputation
/// of a queue strike. A wall-clock read inside the reactive projection would
/// produce a different target whenever another source invalidated the graph.
/// The cycle timestamp response projections stamp, stable for one turn.
pub fn response_addressed_at(file: &Path) -> String {
    addressed_at_for_current_cycle(file)
}

fn addressed_at_for_current_cycle(file: &Path) -> String {
    let cycle_secs = agent_doc_cycle_state_io::load(file)
        .ok()
        .flatten()
        .and_then(|state| cycle_started_secs(&state.cycle_id));
    let secs = cycle_secs.unwrap_or_else(addressed_at_wall_clock_secs);
    agent_doc_turn::turn_status::format_rfc3339_utc_secs(secs)
}

// `#strikeonestamp`: tests can replace the wall-clock fallback with a clock
// that advances one second on every read. A write that stamps two projections
// of one strike (the document and its snapshot) must read the stamp once; with
// this clock a second read differs every time instead of only when a real
// second boundary falls between the two reads.
#[cfg(test)]
thread_local! {
    static TEST_TICKING_WALL_CLOCK: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn addressed_at_wall_clock_secs() -> u64 {
    #[cfg(test)]
    if let Some(secs) = TEST_TICKING_WALL_CLOCK.with(|clock| {
        let secs = clock.get()?;
        clock.set(Some(secs + 1));
        Some(secs)
    }) {
        return secs;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Stable, non-executable completion receipt for a drained `agent:run` body.
///
/// Preflight uses the same renderer when it discovers already-drained residue,
/// so direct closeout and admission maintenance converge on one document shape.
pub fn drained_run_receipt_for_current_cycle(file: &Path) -> String {
    agent_doc_queue::document_queue::drained_run_receipt(&addressed_at_for_current_cycle(file))
}

fn cycle_started_secs(cycle_id: &str) -> Option<u64> {
    cycle_id
        .strip_prefix("cycle-")?
        .parse::<u128>()
        .ok()
        .map(|millis| (millis / 1_000).min(u128::from(u64::MAX)) as u64)
}

/// Strike every free-text queue head that the committed `response_body` answers,
/// regardless of position (#ftstrike). The normal leading-head consume only
/// strikes a contiguous leading run and stops at an id-backed head, so a free-text
/// report sitting BEHIND an unfinished `do [#id]` head was never struck even after
/// the response addressed it. This pass closes that gap by matching answered
/// free-text heads to the response's quoted-prompt blockquotes. Strikes the doc
/// and the snapshot in sync; returns the number of heads struck. No-op when the
/// queue is inactive, the response is empty, or nothing matches.
pub fn strike_answered_free_text_queue_heads(
    file: &Path,
    response_body: &str,
    skip_visible_guard: bool,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<usize> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    strike_free_text_queue_heads_with_proof(
        file,
        response_body,
        skip_visible_guard,
        AnswerPresenceProof::Materialized,
        effects,
        &apply_guard,
    )
}

pub fn strike_answered_free_text_queue_heads_under_apply_guard(
    file: &Path,
    response_body: &str,
    skip_visible_guard: bool,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<usize> {
    apply_guard.ensure_protects(file)?;
    strike_free_text_queue_heads_with_proof(
        file,
        response_body,
        skip_visible_guard,
        AnswerPresenceProof::Materialized,
        effects,
        apply_guard,
    )
}

/// `#qresiduewedge`: strike the free-text heads a committed-heading replay
/// answers — a response repair parks instead of replaying because the
/// document already holds an answer under its `### Re:` heading. A head
/// strikes only when that replay answers it AND the exchange already holds an
/// answer titled with the head itself
/// ([`project_committed_heading_replay_free_text_strike_with_dispatch`]).
/// Same write, snapshot sync, baseline gate, and claim release as the
/// `#ftstrike` closeout strike; returns the number of heads struck.
pub fn strike_free_text_heads_answered_by_committed_heading_replay(
    file: &Path,
    replay_body: &str,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<usize> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    strike_free_text_queue_heads_with_proof(
        file,
        replay_body,
        false,
        AnswerPresenceProof::CommittedHeadingReplay,
        effects,
        &apply_guard,
    )
}

pub fn strike_free_text_heads_answered_by_committed_heading_replay_under_apply_guard(
    file: &Path,
    replay_body: &str,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<usize> {
    apply_guard.ensure_protects(file)?;
    strike_free_text_queue_heads_with_proof(
        file,
        replay_body,
        false,
        AnswerPresenceProof::CommittedHeadingReplay,
        effects,
        apply_guard,
    )
}

/// What proves the answer is in the document before a free-text head strikes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnswerPresenceProof {
    /// `#ftstrike`: the response body itself is materialized in the cut.
    Materialized,
    /// `#qresiduewedge`: the response is an unwritable replay; the cut must
    /// already hold an answer titled with each head that strikes.
    CommittedHeadingReplay,
}

fn strike_free_text_queue_heads_with_proof(
    file: &Path,
    response_body: &str,
    skip_visible_guard: bool,
    proof: AnswerPresenceProof,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<usize> {
    apply_guard.ensure_protects(file)?;
    if response_body.trim().is_empty() {
        return Ok(0);
    }
    // Editor-authoritative lookup may cross the controller socket. Never hold
    // the document lock across that bounded RPC: a slow/unavailable controller
    // would otherwise serialize every preflight/commit contender behind the
    // timeout. The convergence write below still compares against this exact
    // source content. Commit-seam cleanup is explicitly disk-owned, so it reads
    // disk only after acquiring the lock and never contacts the controller.
    let resolved_editor_content = if skip_visible_guard {
        None
    } else {
        Some(effects.current_document_content(file, "free_text_queue_strike")?)
    };
    // `#crdtstructops` Phase D follow-on: no file-TOCTOU flock. The detached
    // single-writer strikes directly; the editor-attached path converges via the
    // relay. The strike carries the `#qstrikenote` annotation, so it keeps the
    // full-text `converge_document_or_disk` write (annotation is not a bare
    // node-key op) — the flock retirement comes from single-writer + relay
    // convergence, not node-only structural ops.
    let content = match resolved_editor_content {
        Some(content) => content,
        None => effects.force_disk_document_content(file, "free_text_queue_strike force_disk")?,
    };
    // A captured/console response is only an intent.  Queue completion requires
    // proof that the same response is present in the authoritative document cut
    // we are about to mutate.  Without this fence a retained write can time out,
    // leave the response absent, and still auto-strike its prompt (#ftstrike).
    if proof == AnswerPresenceProof::Materialized
        && !agent_doc_turn::response_replay::response_materialized_in_content(
            response_body,
            &content,
        )
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "free_text_head_strike_deferred file={} reason=response_not_materialized response_hash={} authority_hash={}",
                file.display(),
                agent_doc_hash::content_hash(response_body),
                agent_doc_hash::content_hash(&content),
            ),
        );
        return Ok(0);
    }
    // `#qstrikeexplain` Phase 2: the stable pre-turn baseline gates which heads may
    // be struck — a head absent from it is an in-flight operator edit and must not
    // be struck this cycle. A missing baseline (rare; preflight writes it each
    // cycle) skips the gate so legacy strike behavior is preserved.
    let baseline = agent_doc_snapshot_io::load_document_baseline(file)
        .ok()
        .flatten();
    // `#claimstrike`: an answered head is struck even when a worker claim holds
    // it (the coordinator echoing a head its subagent finished is the normal
    // `#queuesubagents` flow); a deferral next to the echo is what keeps a
    // quoted head queued. `#longrunstrike`: use the durable attempt identity,
    // not only live ownership. A coordinator may close out after the two-hour
    // claim TTL, and the exact materialized echo below remains completion
    // authority for the same row even though the expired attempt no longer
    // blocks redispatch. Read that authority now so the struck rows' attempts
    // are released in this same closeout.
    let mut claimed_heads =
        crate::queue_claim::claim_attempt_head_texts_for_content(file, &content);
    // A reported release removes the live claim by design. Preserve its exact
    // attempt authority for this closeout from the durable receipt, otherwise
    // a row added after the turn baseline races projection timing: 🚧 may
    // strike before release while the same exact answer is refused once the
    // row becomes 📥. Legacy owner-only receipts are intentionally excluded.
    for head in
        crate::claim_release_receipt::attested_reported_head_texts_for_content(file, &content)
    {
        if !claimed_heads.contains(&head) {
            claimed_heads.push(head);
        }
    }
    // Preflight records the free-text heads it selected in cycle state. That
    // durable fact lets an exact current-response echo close a selected head
    // introduced by queue projection after the response baseline, without
    // treating a hand-edited/stale `🚧` marker as authority.
    let selected_heads = agent_doc_cycle_state_io::load(file)
        .ok()
        .flatten()
        .filter(|state| {
            state.queue_selection_authority
                == agent_doc_cycle_state_io::QueueSelectionAuthority::Preflight
        })
        .map(|state| state.selected_free_text_queue_heads)
        .unwrap_or_default();
    // `#subagentinlineveto`: heads the queue's `subagents` attribute owns for
    // dispatch with no worker attempt behind them. An inline answer of one is
    // reported, never struck.
    let dispatch_owned_heads =
        crate::subagent_dispatch::inline_answer_vetoed_heads_for_content(file, &content);
    // `#goalpresetterminal`: project-inherited goal presets gate the strike.
    let _goal_presets = crate::goal_terminal_presets_guard(file, &content);
    // `#ftstrikeclaimedmention`: a claimed head strikes only on an exact
    // agent-authored echo, never on a mention or preset-body quote.
    let addressed_at = addressed_at_for_current_cycle(file);
    let project = |doc: &str| match proof {
        AnswerPresenceProof::Materialized => {
            agent_doc_queue::queue_consume::project_answered_free_text_strike_with_dispatch_at(
                doc,
                response_body,
                baseline.as_deref(),
                &claimed_heads,
                &selected_heads,
                &dispatch_owned_heads,
                &addressed_at,
            )
        }
        AnswerPresenceProof::CommittedHeadingReplay => {
            project_committed_heading_replay_free_text_strike_with_dispatch(
                doc,
                response_body,
                baseline.as_deref(),
                &claimed_heads,
                &dispatch_owned_heads,
            )
        }
    };
    let (projected, inline_vetoed) = project(&content)?;
    report_inline_answered_subagent_heads(file, &inline_vetoed, "free_text_strike");
    let (keys, new_document) = if let Some(projected) = projected {
        (
            projected.node_keys,
            annotate_newly_struck_rows(&content, &projected.target_content, &addressed_at)?,
        )
    } else {
        (Vec::new(), content.clone())
    };
    let (new_document, active_projection_changed) =
        reconcile_terminal_lifecycle_projection(file, new_document)?;
    let live_changed = new_document != content;
    if live_changed {
        require_integrated_reported_repo_work_for_successor(file, &content, &new_document)?;
    }

    // Snapshot sync: match the same answered free-text heads in the snapshot and
    // strike them by the snapshot's own node keys (keys are position/hash derived
    // and need not equal the document's). Required closeouts must prove both sides
    // converge on the struck state. Keep the snapshot target even when it already
    // matches, so a rebased live publish can be compared against it.
    let snapshot_targets = match load_snapshot_recovery_only(file, "free-text strike snapshot sync")
    {
        Some(snap) => match project(&snap) {
            Ok((snapshot, _)) => {
                let target = snapshot
                    .map(|projected| {
                        annotate_newly_struck_rows(&snap, &projected.target_content, &addressed_at)
                    })
                    .transpose()?
                    .unwrap_or_else(|| snap.clone());
                let (target, _) = reconcile_terminal_lifecycle_projection(file, target)?;
                Some((snap, target))
            }
            Err(err) => {
                log_snapshot_recovery_warning(file, "free-text strike snapshot sync", err);
                None
            }
        },
        None => None,
    };

    // A previous retained delivery may have landed the live terminal successor
    // while leaving only the recovery snapshot's Active index stale. Snapshot
    // repair is an independently owned projection edge: do not return merely
    // because the live document is already a fixpoint, and do not manufacture
    // a live write just to make the snapshot repair observable.
    if !live_changed {
        checkpoint_strike_snapshot(
            file,
            "free_text_strike",
            &content,
            &new_document,
            &new_document,
            snapshot_targets.as_ref(),
        );
        return Ok(0);
    }

    // `#crdtstructops` node-only path: derive per-node Replace ops from the
    // struck+annotated diff (each newly-struck free-text head carries its
    // `#qstrikenote` annotation in the replaced raw). When the diff yields ops,
    // converge via structural ops instead of the full-text write; otherwise
    // (force-disk repair, or a shape the node model can't express) keep full-text.
    // `#responserowqueuehead`: node ops carry only item spans. A strike target
    // that also nests its response tree (`#atomicstrikeresponse`) or edits the
    // exchange cannot be expressed by them; landing it node-only loses the
    // tree. Use node ops only when they reproduce the full target exactly.
    let replace_ops =
        node_replace_ops_from_diff(&content, &new_document, "queue").unwrap_or_default();
    let replace_ops = if agent_doc_queue::queue_consume::structural_ops_reproduce_target(
        &content,
        &replace_ops,
        &new_document,
    ) {
        replace_ops
    } else {
        Vec::new()
    };
    let activation_changed = frontmatter::parse(&content)?.0.queue_active
        != frontmatter::parse(&new_document)?.0.queue_active;
    // The convergence write may rebase `new_document` onto a newer editor cut.
    // That published body is not on `CpRelayWrite`. Clear first so a note from
    // another write on this thread cannot be read as this strike's target.
    agent_doc_crdt_relay_io::clear_strike_published_target();
    let write_result = if skip_visible_guard {
        effects.atomic_write(file, &new_document)
    } else if !active_projection_changed && !activation_changed && !replace_ops.is_empty() {
        converge_awaiting_retained_delivery(
            effects,
            file,
            &new_document,
            &HashSet::new(),
            "free_text_strike",
            || effects.converge_structural_ops(file, &replace_ops, &content, "free_text_strike"),
        )
    } else {
        converge_awaiting_retained_delivery(
            effects,
            file,
            &new_document,
            &HashSet::new(),
            "free_text_strike",
            || effects.converge_document_or_disk(file, &new_document, &content, "free_text_strike"),
        )
    };
    let published_live =
        agent_doc_crdt_relay_io::take_strike_published_target(file, "free_text_strike")
            .unwrap_or_else(|| new_document.clone());
    write_result.context("free-text strike: failed to write document")?;
    checkpoint_strike_snapshot(
        file,
        "free_text_strike",
        &content,
        &new_document,
        &published_live,
        snapshot_targets.as_ref(),
    );

    match proof {
        AnswerPresenceProof::Materialized => eprintln!(
            "[queue] struck {} answered free-text head(s) by response match (#ftstrike)",
            keys.len()
        ),
        AnswerPresenceProof::CommittedHeadingReplay => eprintln!(
            "[queue] struck {} free-text head(s) already answered under a committed heading (#qresiduewedge)",
            keys.len()
        ),
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "freetext_head_strike file={} struck={}{}",
            file.display(),
            keys.len(),
            match proof {
                AnswerPresenceProof::Materialized => "",
                AnswerPresenceProof::CommittedHeadingReplay =>
                    " proof=committed_heading_replay #qresiduewedge",
            }
        ),
    );
    // `#qstrikenote` observability: one marker per struck head naming a short text
    // prefix, so a struck line is auditable as an explained auto-strike.
    if let Ok(nodes) = agent_doc_markdown_ast::mutations::item_nodes_all(&content, "queue") {
        let key_set: std::collections::HashSet<&str> = keys.iter().map(String::as_str).collect();
        let claimed =
            agent_doc_queue::queue_claim::ClaimedQueueItems::none().with_heads(&claimed_heads);
        for node in nodes {
            if !key_set.contains(node.node_key.as_str()) {
                continue;
            }
            // `#claimstrike`: the answer completes the claimed work, so the
            // claim ends with the strike instead of outliving it until a later
            // prune. Never fatal: a claim on a closed head is inert anyway.
            if claimed.claims(node.item.text.trim()) {
                release_claim_on_struck_head(file, node.item.text.trim());
            }
            let prefix: String = node.item.text.trim().chars().take(48).collect();
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "free_text_head_struck file={} note=auto_struck_answered head={:?} #qstrikenote",
                    file.display(),
                    prefix
                ),
            );
        }
    }
    Ok(keys.len())
}

/// `#subagentinlineveto`: say loudly that a `subagents` dispatch head was
/// answered inline and therefore stays queued. Never silent: the operator's
/// `subagents` attribute is the contract, and an inline run breaks it.
pub fn report_inline_answered_subagent_heads(file: &Path, heads: &[String], source: &str) {
    for head in heads {
        let preview: String = head
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(80)
            .collect();
        eprintln!(
            "[queue] WARNING: {preview:?} is a `subagents` dispatch item with no worker claim, \
             but this response answered it inline. It stays queued and is offered for \
             dispatch again: claim it, hand it to a subagent, and close it from the worker's \
             report (`queue report-complete`). If this harness cannot spawn a subagent, say so \
             with a `**Deferred:**` line instead of running it inline (#subagentinlineveto)."
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_subagent_inline_answer_refused file={} source={source} head_hash={} #subagentinlineveto",
                file.display(),
                agent_doc_hash::content_hash(head.trim())
            ),
        );
    }
}

/// Release the worker claim on a queue head this closeout struck as answered
/// (`#claimstrike`). Logged either way; a failure is reported, never fatal,
/// because a claim on a closed head is inert and closeout prunes it.
fn release_claim_on_struck_head(file: &Path, head: &str) {
    match crate::queue_claim::release_closed_head(file, head) {
        Ok(Some(claim)) => eprintln!(
            "[queue] released {}'s claim on the answered head it struck (#claimstrike)",
            claim.owner
        ),
        Ok(None) => {}
        Err(err) => eprintln!(
            "[queue] WARNING: could not release the claim on a struck head in {}: {err:#}",
            file.display()
        ),
    }
}

fn release_claims_on_struck_heads(file: &Path, before: &str, struck_heads: &[String]) {
    let claimed = agent_doc_queue::queue_claim::ClaimedQueueItems::none().with_heads(
        &crate::queue_claim::claimed_live_head_texts_for_content(file, before),
    );
    for head in struck_heads {
        if claimed.claims(head) {
            release_claim_on_struck_head(file, head);
        }
    }
}

/// Refuse every queue mutation that would close a reported repository-work
/// attempt before its durable lineage proves the worker result reached the
/// designated sink (`#subagentintegrationproof`). Reported attempts consume no
/// worker capacity, but they remain coordinator-owned closeout debt until this
/// check succeeds. Attempts whose lineage has no repository facts are
/// closable only with an explicit prose-only declaration
/// (`#reportedcloseoutfacts`).
pub fn require_integrated_reported_repo_work_for_heads(
    file: &Path,
    content: &str,
    heads: &[String],
) -> Result<()> {
    if heads.is_empty() {
        return Ok(());
    }
    let identities = heads
        .iter()
        .map(|head| agent_doc_queue::queue_claim::claim_identity(head))
        .collect::<Vec<_>>();
    let mut verified = Vec::new();
    for claim in crate::queue_claim::claim_states_for_content(file, content)? {
        if claim.state != agent_doc_queue::queue_claim::QueueClaimState::Reported
            || !identities.contains(&claim.identity)
        {
            continue;
        }
        crate::queue_lineage::require_integrated_claim_repo_work(file, &claim)?;
        verified.push((claim.identity, claim.generation));
    }

    // `queue release` intentionally removes the live claim after a reported
    // handback. Its exact-attempt receipt still governs the row and therefore
    // carries the same integration obligation. Generation-zero legacy receipts
    // predate lineage and remain prose-only compatibility evidence.
    let reported = crate::claim_release_receipt::reported_items_for_content(file, content);
    if reported.is_empty() {
        return Ok(());
    }
    let receipts = crate::claim_release_receipt::load(file)?.receipts;
    for (head, identity) in heads.iter().zip(&identities) {
        if !reported.claims(head) {
            continue;
        }
        let Some(receipt) = receipts
            .iter()
            .filter(|receipt| receipt.identity == *identity && receipt.generation > 0)
            .max_by_key(|receipt| receipt.generation)
        else {
            continue;
        };
        if verified
            .iter()
            .any(|(seen, generation)| seen == identity && *generation == receipt.generation)
        {
            continue;
        }
        crate::queue_lineage::require_integrated_repo_work_if_recorded(
            file,
            &receipt.item_text,
            receipt.generation,
        )?;
    }
    Ok(())
}

/// Apply the reported-repository-work guard to every row a terminal successor
/// projection closes. Non-retaining queues delete their completed final row
/// instead of keeping a struck tombstone, so this deliberately compares live
/// identities rather than using `heads_struck_by_successor`, whose cancellation
/// semantics exclude deleted rows. Call this only for a projection already
/// classified as a completion/strike target.
pub fn require_integrated_reported_repo_work_for_successor(
    file: &Path,
    before: &str,
    after: &str,
) -> Result<()> {
    // Parse the whole queue graph rather than asking for its selected head.
    // Selection is legitimately absent for both a document with no queue and
    // a queue whose rows are all struck; neither shape closes a live reported
    // attempt. A malformed existing queue still fails here. Reading every
    // block also prevents a blocked/paused first queue from hiding a live row
    // that a tracked-work successor closes in a later component.
    let before_heads = agent_doc_queue::queue_continuation::all_queue_head_texts(before)
        .context("integration closeout guard: failed to parse queue graph")?;
    // Both sides are nest-vector lineage keys. Leaf work identity of
    // `#address [#q-…]` is `queue-id:q-…`, which never matches the parent
    // vector, so a still-visible nested row looked closed and one unresolvable
    // attempt blocked every unrelated `--done` in the same closeout. A
    // projection that then admits `⟦effect:N⟧` or `[#q-…]` changes that same
    // key again (issue 394); the row is still live.
    let after_heads = agent_doc_queue::queue_continuation::all_queue_head_texts(after)
        .context("integration closeout guard: failed to parse queue graph")?;
    let mut seen = HashSet::new();
    let closed = before_heads
        .iter()
        .filter(|head| {
            let identity = agent_doc_queue::queue_claim::claim_identity(head);
            !reported_head_still_live(head, &before_heads, &after_heads) && seen.insert(identity)
        })
        .cloned()
        .collect::<Vec<_>>();
    require_integrated_reported_repo_work_for_heads(file, before, &closed)
}

/// Whether `head` is still a visible occurrence after a projection.
///
/// Exact claim identity wins. An effect-only rewrite of the same text and
/// q-id is the same row. A generated `[#q-…]` that the projection admits onto
/// a row which had none is the same row when that authored text was unique
/// before; two siblings that already carry different q-ids stay distinct, so
/// striking one still demands its own integration proof.
fn reported_head_still_live(head: &str, before_heads: &[String], after_heads: &[String]) -> bool {
    let identity = agent_doc_queue::queue_claim::claim_identity(head);
    if after_heads
        .iter()
        .any(|after| agent_doc_queue::queue_claim::claim_identity(after) == identity)
    {
        return true;
    }
    let qid = generated_occurrence_id(head);
    let family = agent_doc_queue::queue_claim::claim_identity(
        &agent_doc_queue::document_queue::strip_queue_effect_annotation(head),
    );
    if after_heads.iter().any(|after| {
        generated_occurrence_id(after) == qid
            && agent_doc_queue::queue_claim::claim_identity(
                &agent_doc_queue::document_queue::strip_queue_effect_annotation(after),
            ) == family
    }) {
        return true;
    }
    // A unique generated id is one occurrence even when the projection
    // rewrites the authored text. A q-id shared by two parents is not: striking
    // one of those rows still demands that attempt's own proof.
    if let Some(qid) = qid.as_ref() {
        let same = |heads: &[String]| {
            heads
                .iter()
                .filter(|head| generated_occurrence_id(head).as_deref() == Some(qid.as_str()))
                .count()
        };
        if same(before_heads) == 1 && same(after_heads) == 1 {
            return true;
        }
    }
    let authored = authored_occurrence_identity(head);
    let before_same = before_heads
        .iter()
        .filter(|other| authored_occurrence_identity(other) == authored)
        .count();
    before_same == 1
        && after_heads
            .iter()
            .any(|after| authored_occurrence_identity(after) == authored)
}

fn generated_occurrence_id(head: &str) -> Option<String> {
    agent_doc_element_queue::queue_prompt_stable_id(head).filter(|id| id.starts_with("q-"))
}

fn authored_occurrence_identity(head: &str) -> agent_doc_element_queue::QueueItemIdentity {
    let stripped = agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(
        &agent_doc_queue::document_queue::strip_queue_effect_annotation(head),
    );
    agent_doc_queue::queue_claim::claim_identity(&stripped)
}

/// Recover an answered-head projection from the durable captured response.
///
/// This is the explicit recovery counterpart to the controller subscription:
/// it is useful when an older running controller left queue rows present while
/// publishing `queue_active: false`. The projection itself supplies all
/// mutation policy and refuses without materialized response + baseline proof.
pub fn converge_captured_answered_free_text_projection(
    file: &Path,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<usize> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    converge_captured_answered_free_text_projection_under_apply_guard(file, effects, &apply_guard)
}

#[doc(hidden)]
pub fn converge_captured_answered_free_text_projection_under_apply_guard(
    file: &Path,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<usize> {
    apply_guard.ensure_protects(file)?;
    let Some(response_body) = projected_capture_response_body(file) else {
        return Ok(0);
    };
    strike_free_text_queue_heads_with_proof(
        file,
        &response_body,
        false,
        AnswerPresenceProof::Materialized,
        effects,
        apply_guard,
    )
}

fn projected_capture_response_body(file: &Path) -> Option<String> {
    let state = agent_doc_cycle_state_io::load_with_closeout_projection(file)
        .ok()
        .flatten()?;
    let capture_id = state.capture_id.as_deref()?;
    if let Ok(Some(projected)) =
        agent_doc_cycle_state_io::load_projected_captured_response(file, capture_id)
        && state.cycle_id == projected.cycle_id
        && state.response_sha256.as_deref() == Some(projected.response_sha256.as_str())
    {
        return Some(projected.response_body);
    }
    None
}

/// Return an optional response locator unless the owning cycle is known closed.
///
/// An explicit `agent-doc queue consume` may run after the response cycle has
/// already committed.  In that shape the queue mutation is new binary-owned
/// bookkeeping; it must not retroactively splice a queue-prompt quote into the
/// committed exchange response (#gh188). Missing legacy cycle state retains the
/// established last-exchange fallback, represented by `Some(None)`.
fn response_embedding_locator(file: &Path) -> Result<Option<Option<String>>> {
    if file.exists()
        && let Some(state) = agent_doc_cycle_state_io::load_with_closeout_projection(file)?
        && !state.phase.is_open()
    {
        return Ok(None);
    }
    Ok(Some(projected_capture_response_body(file).and_then(
        |body| first_nonempty_line(&body).map(str::to_string),
    )))
}

/// Whether an empty queue projection will be refilled by an explicit
/// `agent-doc queue sync` from currently active tracked work.
///
/// Queue consume and queue sync are separate commands, but clearing the
/// operator's `queue: go` intent in the transient empty state makes the second
/// command refill a stopped queue. Preserve activation when the same document
/// already proves syncable work remains (#gh188).
fn one_shot_queue_refill_pending(
    content: &str,
    post_consume_entries: &[agent_doc_queue::document_queue::QueueEntry],
) -> Result<bool> {
    let components = element::parse(content)?;
    let Some(request) =
        agent_doc_queue::backlog_sync::collect_one_shot_backlog_queue_sync(&components, content)
    else {
        return Ok(false);
    };
    Ok(agent_doc_queue::document_queue::sync_backlog_into_queue(
        post_consume_entries,
        &request.ids,
        request.mode,
    )
    .is_some())
}

/// Strike every active queue head that is non-drainable **noise**, at ANY position
/// (`#goqstall2`). Unlike `queue consume` — which strikes only a contiguous LEADING
/// free-text run and stops at the first id-backed head — this clears noise
/// interleaved behind operator-verify `do [#id]` heads, which `queue consume` and
/// the answered-free-text strike could never reach. Id-backed directives and
/// genuinely drainable free-text heads are preserved. Strikes the document and
/// snapshot in sync via the editor-IPC-converged write path (`#fcc0`); returns the
/// number of heads struck. No-op when the queue is inactive or nothing is noise.
///
/// This is the binary-mediated answer to the `queue_stale_noise_lines=N`
/// session-check diagnostic: noise was previously "never auto-deleted (the live IPC
/// supervisor races on direct queue edits)", leaving the operator no safe way to
/// clear pasted console-evidence lines. Routing the strike through the
/// same converge path the closeout strikes use keeps it supervisor-safe.
///
/// Two head shapes are cleared (#qnoise-multiline-strike):
///   1. **Bulleted** single-line noise (`- <prose>`) — struck via durable node keys
///      (`markdown_ast` `item_nodes`), preserving the strike-through marker so a
///      closeout can prove the struck state.
///   2. **Multiline** `---`/```/~~~-fenced noise Prompt blocks (operator-pasted
///      `:round_pushpin:` console dumps) — these are NOT bulleted list items and
///      contain a fenced region, so `item_nodes` never enumerated them and they
///      accumulated forever. They are excised by exact byte range from the single
///      source of queue-head segmentation (`queue::parse_spans`).
pub fn prune_noise_queue_heads(
    file: &Path,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<usize> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    prune_noise_queue_heads_under_apply_guard(file, effects, &apply_guard)
}

#[doc(hidden)]
pub fn prune_noise_queue_heads_under_apply_guard(
    file: &Path,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<usize> {
    apply_guard.ensure_protects(file)?;
    // `#crdtstructops` Phase D follow-on: no file-TOCTOU flock. The noise prune
    // mixes a node-addressable bulleted strike with a non-addressable
    // multiline/freeform byte-range excise, so it keeps the full-text
    // `converge_document_or_disk` write; the flock retirement comes from the
    // detached single-writer + editor-attached relay convergence.
    let content = effects.current_document_content(file, "queue_noise_prune")?;
    let (fm, _) = frontmatter::parse(&content)?;
    if fm.queue_active != Some(true) {
        return Ok(0);
    }
    let (new_document, struck) = strike_all_noise_queue_heads(&content)?;
    if struck == 0 || new_document == content {
        return Ok(0);
    }
    // `#strikeretires`: a struck orphan id-backed head closes its finished
    // work; its completion cell retires in this successor and its
    // reported-release receipt once the successor is accepted.
    let retirement = agent_doc_queue::queue_consume::retire_struck_rows_completion_feedback(
        &content,
        &new_document,
    );
    let new_document = retirement.content;
    let struck_heads = retirement.struck_heads;
    require_integrated_reported_repo_work_for_heads(file, &content, &struck_heads)?;

    // Snapshot sync: clear the same noise heads in the snapshot (its own node keys /
    // spans, derived independently) so required closeouts prove both sides converge.
    let new_snapshot = match load_snapshot_recovery_only(file, "noise prune snapshot sync") {
        Some(snap) => match (|| -> Result<Option<String>> {
            let (new_snap, _) = strike_all_noise_queue_heads(&snap)?;
            let new_snap = agent_doc_queue::queue_consume::retire_consumed_completion_feedback(
                &new_snap,
                &struck_heads,
            )
            .0;
            if new_snap == snap {
                Ok(None)
            } else {
                Ok(Some(new_snap))
            }
        })() {
            Ok(snapshot) => snapshot,
            Err(err) => {
                log_snapshot_recovery_warning(file, "noise prune snapshot sync", err);
                None
            }
        },
        None => None,
    };

    effects
        .converge_document_or_disk(file, &new_document, &content, "noise_prune")
        .context("noise prune: failed to write document")?;
    crate::claim_release_receipt::retire_struck_or_warn(
        file,
        &struck_heads,
        &new_document,
        "noise_prune",
    );
    // Publish the post-mutation authoritative frontier. The controller's
    // document-scoped queue projection owns terminal lifecycle persistence.
    observe_authoritative_queue_state_under_apply_guard(file, &new_document, apply_guard)?;
    if let Some(snap) = new_snapshot {
        save_snapshot_recovery_only(file, &snap, "noise prune snapshot sync");
    }

    let base_hash = agent_doc_hash::content_hash(&content);
    eprintln!(
        "[queue] pruned {struck} predicate-proven head(s): noise + orphan id-backed (#goqstall2/#orphanqhead)"
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "queue_noise_prune file={} struck={} base_hash={} source_component=queue operation=prune proof=predicate_noise_or_orphan_id",
            file.display(),
            struck,
            base_hash
        ),
    );
    Ok(struck)
}

/// Strike an **orphaned id-backed queue head** by id (#orphanqhead). An id-backed
/// directive head (`do [#id]` / `[#id]` / `#id`) whose backing backlog item was
/// already reaped (`--done` reports "already resolved") or is otherwise gone has
/// no drain path: `queue consume` rejects id-backed heads ("reap via --done") and
/// `--done <id>` is a no-op, so the phantom head sits forever and keeps re-firing
/// the auto-loop. This is the explicit operator escape hatch
/// `agent-doc queue consume --id <id>`, which strikes that specific head in the
/// document and snapshot in sync.
///
/// Guard: refuses to strike a head whose id still names an OPEN (non-done) backlog
/// item — that is live work with a real `--done` / `--pending-gate` drain path, so
/// the operator should use those instead. Returns `true` when a head was struck,
/// `false` when nothing matched (already struck / drained).
pub fn strike_orphan_id_backed_queue_head(
    file: &Path,
    id: &str,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<bool> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    strike_orphan_id_backed_queue_head_under_apply_guard(file, id, effects, &apply_guard)
}

#[doc(hidden)]
pub fn strike_orphan_id_backed_queue_head_under_apply_guard(
    file: &Path,
    id: &str,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<bool> {
    apply_guard.ensure_protects(file)?;
    // `#crdtstructops` Phase D: the strike converges through CRDT structural ops
    // (no flock). The detached single-writer projection writes the file; the
    // editor-attached path converges via the relay. The read-parse cycle below
    // still validates against `content`, but the file-TOCTOU `flock` is retired —
    // the CRDT, not a kernel lock, is the convergence mechanism.
    let content = effects.current_document_content(file, "orphan_queue_head_strike")?;
    let target_id =
        agent_doc_element_backlog::backlog::normalize_pending_id(id).to_ascii_lowercase();
    if target_id.is_empty() {
        anyhow::bail!("orphan strike: empty id");
    }
    // A head whose id still names OPEN backlog work has a real drain path — do not
    // let the escape hatch desync live work; require the normal closeout instead.
    if head_id_names_open_backlog_item(&content, &target_id) {
        anyhow::bail!(
            "{}: [#{target_id}] still names an OPEN backlog item with a real drain path — \
             reap it through `--done {target_id}` / `--pending-gate {target_id}` instead of \
             force-striking the queue head.",
            file.display()
        );
    }
    let keys = id_backed_head_node_keys(&content, &target_id)?;
    if keys.is_empty() {
        if queue_head_is_free_text_prompt(&content)? {
            anyhow::bail!(
                "{}: the active queue head is free-text, not an id-backed [#{target_id}] head. \
                 After answering it, consume it with `agent-doc queue consume {}` (without \
                 `--id`).",
                file.display(),
                file.display()
            );
        }
        anyhow::bail!(
            "{}: no live id-backed queue head matching [#{target_id}] to strike \
             (already struck, drained, or the head is free-text).",
            file.display()
        );
    }
    let guard = id_head_dispatch_guard(file, &content, &target_id, &keys, "--id")?;
    if !converge_id_backed_head_strike(
        file,
        effects,
        &content,
        &target_id,
        &keys,
        guard.reported.as_ref(),
        None,
        None,
        "orphan_id_head_strike",
    )? {
        return Ok(false);
    }
    eprintln!(
        "[queue] struck orphaned id-backed head [#{target_id}] ({} node(s); #orphanqhead)",
        keys.len()
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "orphan_id_head_strike file={} id={} struck={} base_hash={} claim_outcome={} source_component=queue operation=strike_head proof=orphan_id_no_open_backlog",
            file.display(),
            target_id,
            keys.len(),
            agent_doc_hash::content_hash(&content),
            guard.outcome_token(),
        ),
    );
    Ok(true)
}

/// True when a reported attempt belongs to a different harness session that is
/// still live: both sessions are recorded, they differ, and nothing the caller
/// observes says the owner session ended. An unrecorded owner or caller, or an
/// ended owner session, leaves the report to whichever coordinator closes it.
pub fn reported_attempt_owned_by_other_live_session(
    owner_liveness: agent_doc_queue::queue_claim::ClaimOwnerLiveness,
    caller: Option<&agent_doc_queue::queue_claim::ClaimOwnerSession>,
    owner: Option<&agent_doc_queue::queue_claim::ClaimOwnerSession>,
) -> bool {
    matches!(
        owner_liveness,
        agent_doc_queue::queue_claim::ClaimOwnerLiveness::Live
    ) && matches!(
        (
            caller.and_then(|session| session.session_id.as_deref()),
            owner.and_then(|session| session.session_id.as_deref()),
        ),
        (Some(caller), Some(owner)) if caller != owner
    )
}

/// What [`id_head_dispatch_guard`] found about the dispatch attempt of the
/// id-backed rows a guarded strike is about to close (`#nestedechostrike`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdHeadDispatchEvidence {
    /// Owner and generation of the reported attempt the strike ends.
    pub reported: Option<(String, u64)>,
    /// A reported-release receipt (`queue release`) governs the row.
    pub reported_receipt: bool,
}

/// A historical generated Reported child whose live claim/receipt was already
/// pruned, but whose exact worker result remains hash-attested in exchange.
/// This is migration evidence only; it never manufactures a replacement claim.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OrphanReportedCompletionEvidence {
    node_keys: Vec<String>,
    owner: String,
    generation: u64,
    completion_key: String,
}

fn line_indent_at(content: &str, start_byte: usize) -> usize {
    content
        .get(start_byte..)
        .and_then(|tail| tail.lines().next())
        .map(|line| line.len() - line.trim_start_matches([' ', '\t']).len())
        .unwrap_or(0)
}

/// Prove one orphaned waiting-tree projection from the document's own durable
/// binary feedback (`#orphanreportedmigration`). The generated child supplies
/// the exact owner/generation and direct parent edge; a structurally attested
/// completion cell supplies the same owner and exact parent work plus a
/// nonempty hash-verified response. Any ambiguity fails closed.
fn orphan_reported_completion_evidence(
    file: &Path,
    content: &str,
    target_id: &str,
) -> Result<Option<OrphanReportedCompletionEvidence>> {
    let nodes = agent_doc_markdown_ast::mutations::item_nodes_all(content, "queue")
        .map_err(|err| anyhow::anyhow!("orphan reported migration: inspect queue rows: {err}"))?;
    let ledger = crate::queue_claim::load_ledger(file)
        .context("orphan reported migration: read cancellation ledger")?;
    let cancelled_keys = ledger
        .cancellations
        .iter()
        .filter_map(|cancelled| cancelled.completion_key.clone())
        .collect::<HashSet<_>>();
    let completions = agent_doc_document::subagent_completion::completion_evidence(content);
    let expected_child =
        format!("Resolve the open operator action to complete the parent item. [#{target_id}]");
    let mut matches = Vec::new();

    for (index, node) in nodes.iter().enumerate() {
        if node.item.struck
            || agent_doc_document::queue_projection::lifecycle_marker(&node.item.text)
                != Some(agent_doc_document::queue_projection::QueueLifecycleMarker::Reported)
            || node.item.work_text().trim() != expected_child
        {
            continue;
        }
        let Some(projection) = owner_projection(&node.item.text) else {
            continue;
        };
        if projection.generation == 0 || !projection.owner.starts_with("subagent:") {
            continue;
        }
        let child_indent = line_indent_at(content, node.item.start_byte);
        let parent = nodes[..index]
            .iter()
            .rev()
            .find(|candidate| line_indent_at(content, candidate.item.start_byte) < child_indent);
        let Some(parent) = parent else {
            continue;
        };
        let parent_indent = line_indent_at(content, parent.item.start_byte);
        if child_indent != parent_indent + 2
            || parent.item.struck
            || !parent.item.text.contains("<!-- agent-doc:waiting-item -->")
            || !queue_prompt_done_id(&parent.item.text)
                .is_some_and(|id| id.eq_ignore_ascii_case(target_id))
        {
            continue;
        }

        let mut completion_keys = completions
            .iter()
            .filter(|completion| {
                completion.owner == projection.owner
                    && !cancelled_keys.contains(&completion.key)
                    && agent_doc_queue::queue_claim::completion_evidence_matches_row(
                        &completion.item,
                        &parent.item.text,
                    )
                    && agent_doc_document::subagent_completion::completion_response(
                        content,
                        &completion.key,
                    )
                    .is_some()
            })
            .map(|completion| completion.key.clone())
            .collect::<Vec<_>>();
        completion_keys.sort();
        completion_keys.dedup();
        if completion_keys.len() != 1 {
            continue;
        }
        matches.push((
            node.node_key.clone(),
            projection.owner,
            projection.generation,
            completion_keys.remove(0),
        ));
    }

    if matches.is_empty() {
        return Ok(None);
    }
    let (owner, generation, completion_key) = {
        let first = &matches[0];
        (first.1.clone(), first.2, first.3.clone())
    };
    if matches
        .iter()
        .any(|entry| entry.1 != owner || entry.2 != generation || entry.3 != completion_key)
    {
        anyhow::bail!(
            "{}: [#{target_id}] has ambiguous orphan Reported projections; preserve them for explicit repair",
            file.display()
        );
    }
    Ok(Some(OrphanReportedCompletionEvidence {
        node_keys: matches.into_iter().map(|entry| entry.0).collect(),
        owner,
        generation,
        completion_key,
    }))
}

impl IdHeadDispatchEvidence {
    /// True when the row was dispatched and its worker reported back.
    pub fn dispatched(&self) -> bool {
        self.reported.is_some() || self.reported_receipt
    }

    fn outcome_token(&self) -> String {
        match (&self.reported, self.reported_receipt) {
            (Some((owner, generation)), _) => {
                format!("reported_attempt_closed owner={owner} generation={generation}")
            }
            (None, true) => "reported_receipt_closed".to_string(),
            (None, false) => "undispatched".to_string(),
        }
    }
}

/// Refuse a guarded id-backed strike (`queue consume --id` / `--ack-id`) of a
/// row whose dispatch attempt is not finished, or is owned by another live
/// coordinator session (`#nestedechostrike`).
///
/// * a 🟡 claimed or 🚧 running attempt is work in flight: closing the row would
///   orphan its worker, so the refusal names `queue report-complete` and
///   `queue release --requeue`;
/// * a ⚠️ lost attempt has no report: the refusal names `queue claims`, whose
///   `lost_recovery` says how to recover a completed worker's result;
/// * a ☑️ reported attempt whose owner session is another LIVE harness session
///   belongs to that coordinator.
///
/// Returns the reported-attempt evidence the strike will end.
pub fn id_head_dispatch_guard(
    file: &Path,
    content: &str,
    target_id: &str,
    keys: &[String],
    flag: &str,
) -> Result<IdHeadDispatchEvidence> {
    let caller = crate::queue_claim::current_owner_session();
    id_head_dispatch_guard_for_caller(file, content, target_id, keys, flag, caller.as_ref())
}

/// [`id_head_dispatch_guard`] judged for an explicit `caller` session.
pub fn id_head_dispatch_guard_for_caller(
    file: &Path,
    content: &str,
    target_id: &str,
    keys: &[String],
    flag: &str,
    caller: Option<&agent_doc_queue::queue_claim::ClaimOwnerSession>,
) -> Result<IdHeadDispatchEvidence> {
    use agent_doc_queue::queue_claim::QueueClaimState;
    let target = agent_doc_queue::queue_claim::claim_identity(&format!("do [#{target_id}]"));
    let claims = crate::queue_claim::claim_states_for_content(file, content).unwrap_or_default();
    let mut evidence = IdHeadDispatchEvidence {
        reported: None,
        reported_receipt: false,
    };
    let path = file.display();
    for claim in claims.iter().filter(|claim| claim.identity == target) {
        let owner = &claim.owner;
        let generation = claim.generation;
        match claim.state {
            QueueClaimState::Claimed | QueueClaimState::Running => anyhow::bail!(
                "{path}: [#{target_id}] is still dispatched to {owner} (generation \
                 {generation}, state {:?}); `queue consume {flag}` never closes work in \
                 flight. When the worker reports, run `agent-doc queue report-complete \
                 {path} --item '#{target_id}' --generation {generation}` first; if the work \
                 was abandoned, run `agent-doc queue release {path} --item '#{target_id}' \
                 --requeue --generation {generation}`.",
                claim.state,
            ),
            QueueClaimState::Lost => anyhow::bail!(
                "{path}: [#{target_id}]'s attempt by {owner} (generation {generation}) is \
                 lost, not reported; `queue consume {flag}` closes only a reported row. See \
                 `agent-doc queue claims {path}` (`lost_recovery`) to recover the worker's \
                 result or reclaim the row."
            ),
            QueueClaimState::QuotaBlocked => anyhow::bail!(
                "{path}: [#{target_id}] is not reported; `queue consume {flag}` closes only a \
                 reported row, and its {}",
                agent_doc_queue::worker_quota::quota_blocked_next_step(&path.to_string(), claim,),
            ),
            QueueClaimState::Reported => {
                if reported_attempt_owned_by_other_live_session(
                    crate::queue_claim::claim_owner_liveness(file, claim),
                    caller,
                    claim.owner_session.as_ref(),
                ) {
                    anyhow::bail!(
                        "{path}: [#{target_id}]'s reported attempt by {owner} (generation \
                         {generation}) belongs to another live coordinator session; close it \
                         from that session."
                    );
                }
                crate::queue_lineage::require_integrated_claim_repo_work(file, claim)?;
                evidence.reported = Some((owner.clone(), generation));
            }
        }
    }
    if evidence.reported.is_none() {
        let heads: Vec<String> = agent_doc_markdown_ast::mutations::item_nodes(content, "queue")
            .map(|nodes| {
                nodes
                    .into_iter()
                    .filter(|node| keys.contains(&node.node_key))
                    .map(|node| node.item.text.trim().to_string())
                    .collect()
            })
            .unwrap_or_default();
        let attested =
            crate::claim_release_receipt::attested_reported_head_texts_for_content(file, content);
        evidence.reported_receipt = attested.iter().any(|head| {
            agent_doc_queue::queue_claim::claim_identity(
                agent_doc_element_queue::strip_attempt_projection_prefix(head),
            ) == target
                || heads.contains(head)
        });
    }
    Ok(evidence)
}

/// Strike the exact id-backed rows `keys` of `content` and end their finished
/// work (`#strikeretires`): the terminal marker-free tombstone, the retired
/// completion cells, the ended reported claims and their release receipts, in
/// the document and the recovery snapshot. Shared by `queue consume --id` and
/// `--ack-id`. Returns `false` when the strike changes nothing.
#[allow(clippy::too_many_arguments)]
fn converge_id_backed_head_strike(
    file: &Path,
    effects: &dyn QueueConsumeWriteEffects,
    content: &str,
    target_id: &str,
    keys: &[String],
    reported_attempt: Option<&(String, u64)>,
    orphan_completion_key: Option<&str>,
    ack_note: Option<&str>,
    source: &str,
) -> Result<bool> {
    let content = content.to_string();
    let mut new_document = consume_queue_nodes_by_key(&content, keys)?;
    if new_document == content {
        return Ok(false);
    }
    // `#ackstrikeopenbacklog`: an acknowledged head whose tracked item stays
    // open says so on the struck row, so it never reads as done.
    if let Some(note) = ack_note {
        new_document = agent_doc_queue::ack_stays_open::annotate_acknowledged_heads(
            &content,
            &new_document,
            keys,
            note,
        );
    }
    // `#stoppedstruckqueue`: the reported-row strike used to drop the worker's
    // completion cell without copying its stop explanation under the row.
    // `#strikeonestamp`: the document and its snapshot carry ONE stamp. Two
    // wall-clock reads disagreed whenever a second boundary fell between them,
    // so the snapshot no longer matched the document it was written beside.
    let addressed_at = addressed_at_for_current_cycle(file);
    new_document = attach_stopped_row_responses_at(&content, new_document, &addressed_at)?;
    // `#strikeretires`: the orphan strike closes the row's finished work like
    // any other strike. Its completion cell (and, after the write, its
    // reported-release receipt) ends with the strike, so a later operator
    // re-add of the same `[#id]` cannot inherit `🔄` / `☑️` from this attempt.
    let struck_heads =
        agent_doc_queue::queue_consume::heads_struck_by_successor(&content, &new_document);
    require_integrated_reported_repo_work_for_heads(file, &content, &struck_heads)?;
    // Snapshot sync: strike the same id-backed head in the snapshot by its own node
    // keys so required closeouts prove both sides converge on the struck state.
    let new_snapshot = match load_snapshot_recovery_only(file, "orphan id head snapshot sync") {
        Some(snap) => match (|| -> Result<Option<String>> {
            let mut snap_keys = id_backed_head_node_keys(&snap, target_id)?;
            if snap_keys.is_empty()
                && let Some((owner, generation)) = reported_attempt
            {
                snap_keys = reported_attempt_projection_node_keys_under_parent_id(
                    &snap,
                    target_id,
                    owner,
                    *generation,
                )?;
            }
            if snap_keys.is_empty() {
                Ok(None)
            } else {
                let mut consumed = consume_queue_nodes_by_key(&snap, &snap_keys)?;
                if let Some(note) = ack_note {
                    consumed = agent_doc_queue::ack_stays_open::annotate_acknowledged_heads(
                        &snap, &consumed, &snap_keys, note,
                    );
                }
                consumed =
                    match attach_stopped_row_responses_at(&snap, consumed.clone(), &addressed_at) {
                        Ok(linked) => linked,
                        Err(error) => {
                            log_snapshot_recovery_warning(
                                file,
                                "orphan id head stopped-row response",
                                error,
                            );
                            consumed
                        }
                    };
                let mut retired =
                    agent_doc_queue::queue_consume::retire_consumed_completion_feedback(
                        &consumed,
                        &struck_heads,
                    )
                    .0;
                if let Some(completion_key) = orphan_completion_key {
                    retired =
                        agent_doc_document::subagent_completion::strip_completion_cells_matching(
                            &retired,
                            |evidence| evidence.key == completion_key,
                        );
                }
                Ok(Some(retired))
            }
        })() {
            Ok(snapshot) => snapshot,
            Err(err) => {
                log_snapshot_recovery_warning(file, "orphan id head snapshot sync", err);
                None
            }
        },
        None => None,
    }
    .map(|content| reconcile_terminal_lifecycle_projection(file, content).map(|value| value.0))
    .transpose()?;
    // A lifecycle projection is derived, not terminal content. A bare
    // structural `consume` would wrap the visible marker inside the strike
    // (`~~📥 ...~~`) even though the full-text target correctly removes it.
    // Carry the exact terminal node text through a replace op so attached and
    // detached writers converge on the same marker-free tombstone.
    let mut strike_ops = node_replace_ops_from_diff(&content, &new_document, "queue")?;
    if strike_ops.is_empty() {
        strike_ops = queue_consume_node_ops(keys);
    }
    let (mut target, mut retired_completion_keys) =
        agent_doc_queue::queue_consume::retire_consumed_completion_feedback(
            &new_document,
            &struck_heads,
        );
    if let Some(completion_key) = orphan_completion_key {
        target = agent_doc_document::subagent_completion::strip_completion_cells_matching(
            &target,
            |evidence| evidence.key == completion_key,
        );
        retired_completion_keys.insert(completion_key.to_string());
    }
    retired_completion_keys.extend(
        effects
            .retained_completion_feedback_keys_for_heads(file, &struck_heads)
            .context("orphan strike: failed to inspect retained completion feedback")?,
    );
    target = reconcile_terminal_lifecycle_projection(file, target)?.0;
    // `#responserowqueuehead`: node ops are the write only when they reproduce
    // the whole target; a strike that also nests response children outside
    // the item spans converges as the full-text successor.
    if target == new_document
        && retired_completion_keys.is_empty()
        && agent_doc_queue::queue_consume::structural_ops_reproduce_target(
            &content,
            &strike_ops,
            &new_document,
        )
    {
        effects
            .converge_structural_ops(file, &strike_ops, &content, source)
            .context("orphan strike: failed to write document")?;
    } else {
        // The cell lives in `agent:exchange`, outside the queue node ops, so
        // the strike and the retirement converge as one full-text document
        // successor (the marker-free `new_document` plus the retirement); the
        // landing fence also covers a cell held only by a retained target.
        converge_awaiting_retained_delivery(
            effects,
            file,
            &target,
            &retired_completion_keys,
            source,
            || effects.converge_document_or_disk(file, &target, &content, source),
        )
        .context("orphan strike: failed to write document")?;
    }
    if let Some(snap) = new_snapshot {
        save_snapshot_recovery_only(file, &snap, "orphan id head snapshot sync");
    }
    crate::claim_release_receipt::retire_struck_with_projection_or_warn(
        file,
        &struck_heads,
        &target,
        &content,
        source,
    );
    if let Some((owner, generation)) = reported_attempt {
        crate::queue_claim::retire_exact_reported_attempt(
            file,
            target_id,
            owner,
            *generation,
            source,
        )?;
        // `#todoeditrevivesrow`: the strike ended this exact attempt, so its
        // response-bearing receipt stops governing the identity by attempt,
        // not by row liveness. `retire_struck` above closes it only when no
        // row with the identity is live in the successor; an id-backed waiting
        // row a todo edit re-projected under new text is that row, and it
        // revived `☑️ [#subagent:x#1]` (hookcreatedsubmodules, 2026-11-04).
        // Like `retire_struck_or_warn`, a failure here is reported, never
        // fatal: the successor is already accepted, and the next closeout
        // prune closes a receipt whose row has no live head.
        if let Err(err) = crate::claim_release_receipt::close_exact_reported_receipt(
            file,
            owner,
            *generation,
            source,
        ) {
            eprintln!(
                "[queue] WARNING: could not close the release receipt of {owner} generation {generation} in {} ({source}): {err:#}",
                file.display()
            );
        }
    }
    Ok(true)
}

/// `#dupreceiptconsume`: the refusal for unfenced `--ack-id <id>` when more
/// than one reported row for `[#id]` is visible, each from a distinct worker
/// attempt. It names every competing receipt and the exact command that
/// settles each row on its own (fenced to that attempt), and says the refusal
/// gates only this id, so a coordinator neither stalls later independent rows
/// nor ends the turn without a next step.
///
/// `#ackrefusalusestrike`: each command is the attempt's
/// [`reported_row_strike`](agent_doc_queue::reported_closeout::reported_row_strike),
/// the derivation every closeout emitter shares, so this refusal never names a
/// strike the Stop hook or session-check does not. `#ackidattemptfence`: an id
/// strike carries `--ack-owner <owner#gen>` when the attempt is known, so two
/// rows that both strike by id are settled one at a time. Only a legacy
/// generation-0 id strike stays unfenced, and two of those still cannot be
/// separated.
fn competing_reported_receipts_refusal(
    file: &Path,
    content: &str,
    target_id: &str,
    attempts: &[crate::claim_release_receipt::ParentIdReceiptAttempt],
) -> String {
    use agent_doc_queue::reported_closeout::{
        ReportedRowStrike, reported_row_strike_in, shell_command,
    };
    let document = file.display().to_string();
    let strikes = attempts
        .iter()
        .map(|attempt| {
            // This refusal runs only after `[#target_id]` is an open backlog
            // or Todo. A bare `#id` head is free text unless that document
            // says otherwise (`#freetextackid`).
            reported_row_strike_in(
                Some(content),
                &attempt.item_text,
                Some((&attempt.owner, attempt.generation)),
            )
        })
        .collect::<Vec<_>>();
    let unfenced_id_strikes = strikes
        .iter()
        .filter(|strike| matches!(strike, ReportedRowStrike::AckId { owner: None, .. }))
        .count();
    let rows = attempts
        .iter()
        .zip(&strikes)
        .map(|(attempt, strike)| {
            let command = strike.argv(&document).map(|argv| shell_command(&argv));
            let settle = match (strike, command) {
                (ReportedRowStrike::AckId { owner: None, .. }, Some(_))
                    if unfenced_id_strikes > 1 =>
                {
                    "no `queue consume` command strikes this row alone".to_string()
                }
                (ReportedRowStrike::AckId { owner: None, .. }, Some(command))
                    if unfenced_id_strikes == 1 && strikes.len() > 1 =>
                {
                    format!("after the other rows are struck, `{command}`")
                }
                (_, Some(command)) => format!("`{command}`"),
                // Unreachable for an attested attempt, whose generation is
                // positive; the derivation stays total for one that is not.
                _ => format!(
                    "the verbatim echo `> **Queue prompt:** {}` persisted by `agent-doc finalize {document}`",
                    attempt.item_text.trim()
                ),
            };
            format!(
                "\n  - {}#{} reported row {:?}: settle with {settle}",
                attempt.owner,
                attempt.generation,
                attempt.item_text.trim()
            )
        })
        .collect::<String>();
    let order = match unfenced_id_strikes {
        0 => String::new(),
        1 => " Settle the free-text rows first; the id-backed row then resolves by `--ack-id`."
            .to_string(),
        unfenced_id_strikes => format!(
            " {unfenced_id_strikes} of these rows strike only by unfenced `--ack-id`, which cannot name one attempt, so no command settles them apart: surface them to the operator."
        ),
    };
    format!(
        "{document}: [#{target_id}] has {} visible reported rows from distinct worker attempts, so `--ack-id {target_id}` cannot tell which one to strike. Competing reported-release receipts:{rows}\nEach command strikes only its own attempt's row and keeps the tracked item open; pass `--done {target_id}` to `agent-doc finalize {document}` instead only when an answer resolves the tracked item.{order} This refusal gates only [#{target_id}]: drain every later independent queue row now, and quote these commands in the exchange response (#dupreceiptconsume).",
        attempts.len(),
    )
}

/// Open reported-release receipts for `[#target_id]` whose `☑️` row is still
/// visible, oldest claim first (`#dupreceiptconsume`). An attempt with no
/// visible row never competes and cannot be selected by `--ack-owner`.
fn visible_reported_receipt_attempts(
    file: &Path,
    content: &str,
    target_id: &str,
) -> Result<
    Vec<(
        crate::claim_release_receipt::ParentIdReceiptAttempt,
        Vec<String>,
    )>,
> {
    let mut visible = Vec::new();
    for attempt in
        crate::claim_release_receipt::reported_receipt_attempts_for_parent_id(file, target_id)?
    {
        let attempt_keys =
            agent_doc_queue::queue_consume::reported_attempt_projection_node_keys_under_parent_id(
                content,
                target_id,
                &attempt.owner,
                attempt.generation,
            )?;
        if !attempt_keys.is_empty() {
            visible.push((attempt, attempt_keys));
        }
    }
    Ok(visible)
}

/// Acknowledge an exact id-backed queue head whose id still names open tracked
/// work, without marking that item done or gated (#freshqueueauth).
///
/// This is intentionally separate from [`strike_orphan_id_backed_queue_head`]:
/// `--id` proves the head is an orphan, while `--ack-id` accepts only one
/// unique, top-level bare `[#id]` correction head or durable Reported evidence.
/// Strike the unique visible reported row whose generated `[#q-…]` is
/// `target_id` (issue 394).
///
/// The id is not a backlog or Todo item, so this path does not require a
/// stays-open reason and does not consume the active head. A pending,
/// claimed, or running row is left queued. A missing lineage attempt keeps
/// that row live. An already-struck row is a successful no-op.
fn acknowledge_generated_prompt_id(
    file: &Path,
    content: &str,
    target_id: &str,
    attempt: Option<&agent_doc_document::queue_projection::QueueOwnerProjection>,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<bool> {
    apply_guard.ensure_protects(file)?;
    use agent_doc_document::queue_projection::{QueueLifecycleMarker, lifecycle_marker};
    // `#orphanreportedrow`: a reported row kept as the context parent of its
    // response tree is addressable here too; the ack path below refuses it
    // while that response's operator request is still open.
    let rows = acknowledgeable_rows(content)?;
    let nodes =
        agent_doc_markdown_ast::mutations::item_nodes_all(content, "queue").map_err(|err| {
            anyhow::anyhow!("generated prompt ack: failed to derive queue nodes: {err}")
        })?;
    let matches: Vec<&AddressableExecutableRow> = rows
        .iter()
        .filter(|row| {
            let carries = |text: &str| {
                agent_doc_element_queue::queue_prompt_stable_id(text).as_deref() == Some(target_id)
            };
            carries(&row.lineage) || carries(&row.display)
        })
        .collect();
    if matches.is_empty() {
        // `#waititemcloseout`: a live row can carry this generated id behind
        // an authored tracked id (`[#wait-pr533] … [#q-…]`). It keys on that
        // id, so this occurrence-id path cannot strike it, and reporting "no
        // change" left the row live while claiming it was drained. Name the
        // command that closes it.
        if let Some(text) = nodes.iter().find_map(|node| {
            let text = node.item.text.trim();
            let tracked = agent_doc_element_queue::queue_prompt_stable_id(text);
            (!node.item.struck
                && agent_doc_element_queue::generated_queue_prompt_id(text).as_deref()
                    == Some(target_id)
                && tracked
                    .as_deref()
                    .is_some_and(|tracked| tracked != target_id))
            .then_some(text)
        }) {
            let owner = agent_doc_document::queue_projection::owner_projection(text);
            let strike = agent_doc_queue::reported_closeout::reported_row_strike_in(
                Some(content),
                text,
                attempt
                    .or(owner.as_ref())
                    .map(|owner| (owner.owner.as_str(), owner.generation)),
            );
            let tracked = agent_doc_element_queue::queue_prompt_stable_id(text)
                .unwrap_or_else(|| target_id.to_string());
            let close = strike
                .argv(&file.display().to_string())
                .map(|argv| agent_doc_queue::reported_closeout::shell_command(&argv))
                .unwrap_or_else(|| {
                    format!("agent-doc finalize {} --done {tracked}", file.display())
                });
            let reported = matches!(
                lifecycle_marker(text),
                Some(QueueLifecycleMarker::Reported | QueueLifecycleMarker::LostReported)
            );
            let next = if reported {
                format!("Close it with `{close}`")
            } else {
                format!("Leave it queued until its worker reports, then close it with `{close}`")
            };
            anyhow::bail!(
                "{}: [#{target_id}] is the generated id of a live queue row that is tracked by \
                 [#{tracked}], so `--ack-id {target_id}` cannot strike it; no change was applied. \
                 {next} (#waititemcloseout).",
                file.display()
            );
        }
        let struck = nodes.iter().any(|node| {
            node.item.struck
                && agent_doc_element_queue::queue_prompt_stable_id(node.item.text.trim()).as_deref()
                    == Some(target_id)
        });
        if struck {
            return Ok(false);
        }
        anyhow::bail!(
            "{}: [#{target_id}] does not name a visible queue row. `--ack-id` strikes the unique \
             reported row carrying that generated id; it does not consume the active head.",
            file.display()
        );
    }
    let claims = crate::queue_claim::claim_states_for_content(file, content)
        .context("generated prompt ack: failed to inspect queue attempt state")?;
    let receipts = crate::claim_release_receipt::load(file)?.receipts;
    let reported_marker = |row: &AddressableExecutableRow| {
        nodes.iter().any(|node| {
            node.node_key == row.node_key
                && matches!(
                    lifecycle_marker(node.item.text.trim()),
                    Some(QueueLifecycleMarker::Reported | QueueLifecycleMarker::LostReported)
                )
        })
    };
    let is_reported = |row: &AddressableExecutableRow| {
        if reported_marker(row) {
            return true;
        }
        let identity = agent_doc_queue::queue_claim::claim_identity(&row.lineage);
        claims.iter().any(|claim| {
            claim.identity == identity
                && claim.state == agent_doc_queue::queue_claim::QueueClaimState::Reported
        }) || receipts.iter().any(|receipt| {
            receipt.identity == identity && receipt.generation > 0 && !receipt.attempt_closed()
        })
    };
    let mut reported: Vec<&AddressableExecutableRow> = matches
        .iter()
        .copied()
        .filter(|row| is_reported(row))
        .collect();
    if let Some(selected) = attempt {
        reported.retain(|row| {
            row.owner.as_ref().is_some_and(|owner| {
                owner.owner == selected.owner && owner.generation == selected.generation
            })
        });
        if reported.is_empty() {
            anyhow::bail!(
                "{}: --ack-owner {}#{} did not match a visible reported row for [#{target_id}]; \
                 no change was applied.",
                file.display(),
                selected.owner,
                selected.generation
            );
        }
    }
    if reported.is_empty() {
        anyhow::bail!(
            "{}: [#{target_id}] names a queue row that is not a reported attempt. Leave it queued \
             until its worker reports; `--ack-id` does not strike an undispatched or running row.",
            file.display()
        );
    }
    if reported.len() > 1 {
        anyhow::bail!(
            "{}: [#{target_id}] matches {} reported rows. Pass --ack-owner OWNER#GENERATION for \
             the one to strike; no change was applied.",
            file.display(),
            reported.len()
        );
    }
    let row = reported[0];
    let selector = row.owner.clone().map(AckTextSelector::Owner);
    let outcome = acknowledge_paused_free_text_queue_head_under_apply_guard(
        file,
        &row.lineage,
        selector.as_ref(),
        effects,
        apply_guard,
    )?;
    Ok(outcome.is_some())
}

/// Supplying the flag is not evidence. The command refuses runnable, mirrored,
/// nested, and dispatch-owned rows without a Reported attempt/release receipt,
/// and refuses prose that merely mentions `#id`; prose stays on the normal
/// free-text answer + consume path.
///
/// `#nestedechostrike`: it is also how a coordinator closes a ☑️ reported
/// dispatch row (`do [#id]`) whose worker finished while the tracked item stays
/// open, for example a Todo that waits on an operator check, where `--done`
/// would resolve the Todo. The open item may be a backlog item or an
/// `agent:todo` item. Every non-correction row must carry dispatch evidence (a
/// reported attempt, reported-release receipt, or an exact hash-attested
/// orphan completion left by the historical waiting-tree projection):
/// `--ack-id` never strikes an undispatched runnable row merely because its id
/// is still open. Every row is refused while its attempt is claimed,
/// running or lost, or when another live coordinator session owns its report
/// ([`id_head_dispatch_guard`]). The strike ends the reported attempt and
/// retires its completion cell and release receipt (`#strikeretires`).
///
/// `#ackidattemptfence`: `attempt`, when set, is `--ack-owner OWNER#GENERATION`.
/// It strikes only that attempt's visible reported row, including while another
/// reported row for the same id is still visible. Omitting it keeps the
/// unfenced rule: one visible reported row is struck, and two or more are refused.
pub fn acknowledge_open_id_backed_queue_head(
    file: &Path,
    id: &str,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<bool> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    acknowledge_open_id_backed_queue_head_under_apply_guard(file, id, None, effects, &apply_guard)
}

/// [`acknowledge_open_id_backed_queue_head`] fenced to one worker attempt.
pub fn acknowledge_open_id_backed_queue_head_for_attempt(
    file: &Path,
    id: &str,
    attempt: Option<&agent_doc_document::queue_projection::QueueOwnerProjection>,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<bool> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    acknowledge_open_id_backed_queue_head_under_apply_guard(
        file,
        id,
        attempt,
        effects,
        &apply_guard,
    )
}

#[doc(hidden)]
pub fn acknowledge_open_id_backed_queue_head_under_apply_guard(
    file: &Path,
    id: &str,
    attempt: Option<&agent_doc_document::queue_projection::QueueOwnerProjection>,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<bool> {
    apply_guard.ensure_protects(file)?;
    // `#crdtstructops` Phase D: the ack strike converges through CRDT structural
    // ops (no flock) — same detached-single-writer / editor-relay split as the
    // orphan strike above.
    let content = effects.current_document_content(file, "open_id_head_ack")?;
    let target_id =
        agent_doc_element_backlog::backlog::normalize_pending_id(id).to_ascii_lowercase();
    if target_id.is_empty() {
        anyhow::bail!("open-id ack: empty id");
    }
    let open_backlog = head_id_names_open_backlog_item(&content, &target_id);
    let open_todo = agent_doc_element::todo::open_todo_ids(&content).contains(&target_id);
    // Issue 394: a generated `[#q-…]` is not an open backlog or Todo id. Strike
    // the unique visible reported row that carries it, including a nested
    // child that is not the active head. Do not fall through to the
    // free-text active-head bail, which told the operator to consume the
    // wrong row.
    if !open_backlog && !open_todo && target_id.starts_with("q-") {
        return acknowledge_generated_prompt_id(
            file,
            &content,
            &target_id,
            attempt,
            effects,
            apply_guard,
        );
    }
    if !open_backlog && !open_todo {
        if queue_head_is_free_text_prompt(&content)? {
            anyhow::bail!(
                "{}: the active queue head is free-text, not an open id-backed [#{target_id}] \
                 head. After answering it, consume it with `agent-doc queue consume {}` \
                 (without `--ack-id`).",
                file.display(),
                file.display()
            );
        }
        anyhow::bail!(
            "{}: [#{target_id}] does not name an OPEN backlog or Todo item. Use \
            `agent-doc queue consume {} --id {target_id}` for orphan id-backed heads, \
            or leave the head queued.",
            file.display(),
            file.display()
        );
    }
    let mut evidence = None;
    let mut orphan_completion = None;
    let mut receipt_attempt = None;
    let mut keys = Vec::new();
    if let Some(selected) = attempt {
        let mut visible = visible_reported_receipt_attempts(file, &content, &target_id)?;
        let matched = visible.iter().position(|(candidate, _)| {
            candidate.owner == selected.owner && candidate.generation == selected.generation
        });
        let Some(index) = matched else {
            let visible_attempts = visible
                .iter()
                .map(|(candidate, _)| format!("{}#{}", candidate.owner, candidate.generation))
                .collect::<Vec<_>>();
            let visible_attempts = if visible_attempts.is_empty() {
                "none".to_string()
            } else {
                visible_attempts.join(", ")
            };
            anyhow::bail!(
                "{}: --ack-owner {}#{} did not match a visible reported row for [#{target_id}]; \
                 no change was applied. Visible reported attempts: {visible_attempts}.",
                file.display(),
                selected.owner,
                selected.generation,
            );
        };
        let (_, attempt_keys) = visible.swap_remove(index);
        keys = attempt_keys;
        let mut candidate = id_head_dispatch_guard(file, &content, &target_id, &keys, "--ack-id")?;
        if candidate
            .reported
            .as_ref()
            .is_some_and(|(owner, generation)| {
                owner != &selected.owner || *generation != selected.generation
            })
        {
            // Another attempt's live claim is not the row this fence strikes.
            candidate.reported = None;
        }
        if candidate.reported.is_none() {
            candidate.reported_receipt = true;
        }
        receipt_attempt = Some((selected.owner.clone(), selected.generation));
        evidence = Some(candidate);
    }
    if attempt.is_none() {
        keys = id_backed_head_node_keys(&content, &target_id)?;
    }
    if attempt.is_none() && keys.is_empty() {
        let mut candidate = id_head_dispatch_guard(file, &content, &target_id, &keys, "--ack-id")?;
        if let Some((owner, generation)) = candidate.reported.as_ref() {
            keys = reported_attempt_projection_node_keys_for_parent_id(
                &content,
                &target_id,
                owner,
                *generation,
            )?;
        }
        // `#nestedreceiptack`: the worker reported and its claim was released,
        // so no live `Reported` claim names the nested `☑️` projection. Its
        // exact attempt is still proven by the reported-release receipt
        // recorded for the waiting parent row. Without this, `--ack-id <parent>`
        // (the closeout the Stop hook prescribes) refused every receipt-backed
        // nested row as "free-text prose" because the queue head is the
        // `### Waiting on you` group row (agent-doc-bugs.md, 2026-11-03).
        //
        // `#dupreceiptconsume`: several open receipts may resolve to one
        // tracked id (haiven-dev sdk-dev.md, 2026-11-05: a Todo dispatched as
        // a waiting row, then answered by an operator queue row; both workers
        // reported). Only an attempt whose reported row is still visible in
        // the document can be the one this ack strikes, so resolve the
        // receipts against the document instead of refusing every id with
        // more than one.
        if keys.is_empty() && candidate.reported.is_none() {
            let mut visible = visible_reported_receipt_attempts(file, &content, &target_id)?;
            if visible.len() > 1 {
                let attempts = visible
                    .into_iter()
                    .map(|(attempt, _)| attempt)
                    .collect::<Vec<_>>();
                anyhow::bail!(competing_reported_receipts_refusal(
                    file, &content, &target_id, &attempts
                ));
            }
            if let Some((attempt, attempt_keys)) = visible.pop() {
                keys = attempt_keys;
                candidate.reported_receipt = true;
                receipt_attempt = Some((attempt.owner, attempt.generation));
            }
        }
        if keys.is_empty() && candidate.reported.is_none() {
            orphan_completion = orphan_reported_completion_evidence(file, &content, &target_id)?;
            if let Some(orphan) = orphan_completion.as_ref() {
                keys = orphan.node_keys.clone();
            }
        }
        evidence = Some(candidate);
    }
    if keys.is_empty() {
        if id_backed_head_was_already_struck(&content, &target_id)? {
            // A retry after the exact strike is a successful no-op. In
            // particular, do not let the missing live row fall through to a
            // weaker prose/id heuristic that could target another occurrence.
            return Ok(false);
        }
        if queue_head_is_free_text_prompt(&content)? {
            anyhow::bail!(
                "{}: the active queue head is free-text prose that merely mentions the id, \
                 not an exact id-backed [#{target_id}] head. After answering it, consume it \
                 with `agent-doc queue consume {}` (without `--ack-id`).",
                file.display(),
                file.display()
            );
        }
        anyhow::bail!(
            "{}: no exact id-backed queue head matching [#{target_id}] to acknowledge \
            (already struck/drained, or the head is prose that merely mentions the id; \
            answer prose heads and use `agent-doc queue consume {} --count 1`).",
            file.display(),
            file.display()
        );
    }
    let evidence = match evidence {
        Some(evidence) => evidence,
        None => id_head_dispatch_guard(file, &content, &target_id, &keys, "--ack-id")?,
    };
    let correction_head = exact_top_level_correction_head(&content, &target_id, &keys)?;
    let proof = orphan_completion
        .as_ref()
        .map(|orphan| OpenIdAckProof::OrphanReportedCompletion {
            owner: orphan.owner.clone(),
            generation: orphan.generation,
        })
        .or_else(|| OpenIdAckProof::from_evidence(&evidence, correction_head))
        .ok_or_else(|| {
            let tracked = if open_backlog { "backlog" } else { "Todo" };
            anyhow::anyhow!(
                "{}: [#{target_id}] names an open {tracked} item, but its queue row has no \
                 acknowledgement proof. `--ack-id` accepts only (a) one top-level bare \
                 `[#{}]` correction head outside a `subagents`/`fan-out` queue, or (b) a \
                 runnable row backed by a Reported attempt, reported-release receipt, or \
                 exact hash-attested orphan completion. Leave runnable work queued until \
                 its worker reports, or resolve/gate the tracked item through the normal \
                 closeout path.",
                file.display(),
                target_id,
            )
        })?;
    let orphan_attempt = orphan_completion
        .as_ref()
        .map(|orphan| (orphan.owner.clone(), orphan.generation));
    let reported_attempt = evidence
        .reported
        .as_ref()
        .or(orphan_attempt.as_ref())
        .or(receipt_attempt.as_ref());
    let open_item = agent_doc_queue::ack_stays_open::open_tracked_item(&content, &target_id);
    // `#acknoreason`: a strike with no stays-open reason reads as done beside
    // an open item and retires the worker response. Refuse before any write.
    // An already-struck row returned above and is left untouched.
    if !open_item.as_ref().is_some_and(|item| item.reason.is_some()) {
        anyhow::bail!(
            "{}: {}",
            file.display(),
            agent_doc_queue::ack_stays_open::missing_stays_open_reason_refusal(
                &file.display().to_string(),
                &target_id,
                open_item.as_ref(),
            )
        );
    }
    let ack_note = open_item.as_ref().map(|item| item.note());
    if !converge_id_backed_head_strike(
        file,
        effects,
        &content,
        &target_id,
        &keys,
        reported_attempt,
        orphan_completion
            .as_ref()
            .map(|orphan| orphan.completion_key.as_str()),
        ack_note.as_deref(),
        "open_id_head_ack",
    )? {
        return Ok(false);
    }
    if let Some((owner, generation)) = receipt_attempt.as_ref() {
        crate::claim_release_receipt::retire_exact_reported_receipt(
            file,
            owner,
            *generation,
            "open_id_head_ack",
        )?;
    }
    let preserved = if open_backlog { "backlog" } else { "todo" };
    // `#ackkeepsopen`: acknowledging a reported row whose backlog item stays
    // open IS the statement `backlog keep-unqueued` records. Without that
    // proof the session-check removal guard (`#queue-clear-unrun-items`) read
    // the acknowledged strike as a lost head and offered `backlog requeue`,
    // which restored the row; the `subagents` queue then dispatched the same
    // blocked work again and it came back `☑️` (haiven-dev game-sessions.md,
    // 2026-10-28: four session rows, acknowledged at 06:01, restored at 06:02,
    // reported again at 06:10).
    if open_backlog
        && let Err(err) = agent_doc_cycle_state_io::record_pending_kept_open_ids(
            file,
            std::slice::from_ref(&target_id),
        )
    {
        eprintln!(
            "[queue] warning: acknowledged [#{target_id}] but could not record it as kept open \
             ({err:#}); if session-check reports it lost, run `agent-doc backlog {} keep-unqueued \
             {target_id}`, not `requeue`.",
            file.display()
        );
    }
    eprintln!(
        "[queue] acknowledged id-backed head [#{target_id}] ({} node(s); {preserved} item left open; {}; #freshqueueauth)",
        keys.len(),
        proof.outcome_token(),
    );
    if let Some(item) = open_item.as_ref() {
        eprintln!(
            "[queue] {}",
            agent_doc_queue::ack_stays_open::ack_stays_open_guidance(
                &file.display().to_string(),
                item,
            )
        );
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "open_id_head_ack file={} id={} struck={} base_hash={} preserved={preserved} claim_outcome={} source_component=queue operation=strike_head proof={} stays_open_note={}",
            file.display(),
            target_id,
            keys.len(),
            agent_doc_hash::content_hash(&content),
            proof.outcome_token(),
            proof.audit_token(),
            if open_item.as_ref().is_some_and(|item| item.reason.is_some()) {
                "recorded"
            } else {
                "missing"
            },
        ),
    );
    Ok(true)
}

/// The two and only two authority classes accepted by `queue consume
/// --ack-id`: a structurally unambiguous correction head, or durable proof that
/// a dispatched worker reported. Supplying the CLI flag is never itself proof.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OpenIdAckProof {
    CorrectionHead,
    ReportedAttempt { owner: String, generation: u64 },
    ReportedReceipt,
    OrphanReportedCompletion { owner: String, generation: u64 },
}

impl OpenIdAckProof {
    fn from_evidence(evidence: &IdHeadDispatchEvidence, correction_head: bool) -> Option<Self> {
        if let Some((owner, generation)) = &evidence.reported {
            return Some(Self::ReportedAttempt {
                owner: owner.clone(),
                generation: *generation,
            });
        }
        if evidence.reported_receipt {
            return Some(Self::ReportedReceipt);
        }
        correction_head.then_some(Self::CorrectionHead)
    }

    fn outcome_token(&self) -> String {
        match self {
            Self::CorrectionHead => "correction_head_acknowledged".to_string(),
            Self::ReportedAttempt { owner, generation } => {
                format!("reported_attempt_closed owner={owner} generation={generation}")
            }
            Self::ReportedReceipt => "reported_receipt_closed".to_string(),
            Self::OrphanReportedCompletion { owner, generation } => {
                format!("orphan_reported_completion_closed owner={owner} generation={generation}")
            }
        }
    }

    fn audit_token(&self) -> &'static str {
        match self {
            Self::CorrectionHead => "explicit_bare_correction_head",
            Self::ReportedAttempt { .. } => "reported_attempt_closeout",
            Self::ReportedReceipt => "reported_release_closeout",
            Self::OrphanReportedCompletion { .. } => "orphan_reported_completion_closeout",
        }
    }
}

/// A correction head is intentionally much narrower than an arbitrary
/// id-backed row. It is one unique, column-zero `- [#id]` row, carries no
/// runnable/nested prose, and belongs to a queue that is not dispatch-owned.
fn exact_top_level_correction_head(
    content: &str,
    target_id: &str,
    keys: &[String],
) -> Result<bool> {
    if keys.len() != 1 {
        return Ok(false);
    }
    let nodes = agent_doc_markdown_ast::mutations::item_nodes_all(content, "queue")
        .map_err(|err| anyhow::anyhow!("open-id ack: failed to inspect queue rows: {err}"))?;
    let Some(node) = nodes.iter().find(|node| node.node_key == keys[0]) else {
        return Ok(false);
    };
    let expected = format!("[#{target_id}]");
    if node.item.struck || !node.item.work_text().trim().eq_ignore_ascii_case(&expected) {
        return Ok(false);
    }
    let line = content
        .get(node.item.start_byte..node.item.end_byte)
        .unwrap_or_default();
    if !line.starts_with("- ") {
        return Ok(false);
    }
    let components = element::parse(content)?;
    let Some(component) = components.iter().find(|component| {
        component.name == "queue"
            && component.open_end <= node.item.start_byte
            && node.item.start_byte < component.close_start
    }) else {
        return Ok(false);
    };
    Ok(!component.attrs.contains_key("subagents") && !component.attrs.contains_key("fan-out"))
}

fn id_backed_head_was_already_struck(content: &str, target_id: &str) -> Result<bool> {
    let nodes = agent_doc_markdown_ast::mutations::item_nodes_all(content, "queue")
        .map_err(|err| anyhow::anyhow!("open-id ack: failed to inspect queue rows: {err}"))?;
    Ok(nodes.iter().any(|node| {
        let text = node.item.text.trim();
        node.item.struck
            && !queue_prompt_text_is_free_text(content, text)
            && queue_prompt_done_id(text).as_deref() == Some(target_id)
    }))
}

pub fn mark_completed_queue_prompts_for_done_ids(
    file: &Path,
    done_ids: &[String],
    skip_visible_guard: bool,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<usize> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    mark_completed_queue_prompts_for_done_ids_under_apply_guard(
        file,
        done_ids,
        skip_visible_guard,
        None,
        effects,
        &apply_guard,
    )
}

/// [`mark_completed_queue_prompts_for_done_ids`] for a response closeout:
/// `response_body` (`#atomicstrikeresponse`) projects each marked row's
/// response lookup child into the mark's own write.
pub fn mark_completed_queue_prompts_for_done_ids_with_response(
    file: &Path,
    done_ids: &[String],
    skip_visible_guard: bool,
    response_body: Option<&str>,
    effects: &dyn QueueConsumeWriteEffects,
) -> Result<usize> {
    let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(file)?;
    mark_completed_queue_prompts_for_done_ids_under_apply_guard(
        file,
        done_ids,
        skip_visible_guard,
        response_body,
        effects,
        &apply_guard,
    )
}

#[doc(hidden)]
pub fn mark_completed_queue_prompts_for_done_ids_under_apply_guard(
    file: &Path,
    done_ids: &[String],
    skip_visible_guard: bool,
    response_body: Option<&str>,
    effects: &dyn QueueConsumeWriteEffects,
    apply_guard: &crate::queue_edit_owner::QueueEditGuard,
) -> Result<usize> {
    apply_guard.ensure_protects(file)?;
    if done_ids.is_empty() {
        return Ok(0);
    }

    // `#crdtstructops` Phase D follow-on: the done-id mark converges without the
    // file-TOCTOU flock. The detached single-writer projects the mark directly;
    // the editor-attached path converges via the relay. The mark uses full-text
    // `render` (whole-body normalization + done-id key fallback) so it keeps the
    // existing `converge_document_or_disk` write rather than node-only ops.
    let authority_content = effects.current_document_content(file, "queue_done_id_mark")?;
    let revision_baseline = load_snapshot_recovery_only(file, "queue done-id revision proof");
    let eligible_done_ids =
        agent_doc_queue::queue_closeout_guard::done_ids_for_unchanged_queue_revisions(
            revision_baseline.as_deref(),
            &authority_content,
            done_ids,
        );
    let done_ids = eligible_done_ids.as_slice();
    let matching_live_head_texts = |content: &str| -> Result<Vec<String>> {
        if !element::parse(content)?
            .iter()
            .any(|component| component.name == "queue")
        {
            return Ok(Vec::new());
        }
        let wanted = done_ids
            .iter()
            .map(|id| agent_doc_queue::queue_response::normalize_done_id(id))
            .collect::<HashSet<_>>();
        Ok(
            agent_doc_markdown_ast::mutations::item_nodes_all(content, "queue")?
                .into_iter()
                .filter(|node| !node.item.struck)
                .filter(|node| {
                    queue_prompt_done_id(&node.item.text).is_some_and(|id| wanted.contains(&id))
                })
                .map(|node| node.item.text)
                .collect(),
        )
    };
    // `#qheadannotation` never-drop backstop (see the consume path): the heads
    // this mark completes are exactly the live prompts naming a done id.
    let heads_to_mark = matching_live_head_texts(&authority_content)?;
    let requeued_content = requeue_unaddressed_queue_head_annotations(
        file,
        &authority_content,
        &heads_to_mark,
        "queue_done_id_mark",
    )?;
    let requeued = requeued_content.is_some();
    let content = requeued_content.unwrap_or_else(|| authority_content.clone());
    let marked_texts = matching_live_head_texts(&content)?;
    if marked_texts.is_empty() {
        return Ok(0);
    }
    require_integrated_reported_repo_work_for_heads(file, &content, &marked_texts)?;
    let (new_document, marked_count) =
        agent_doc_queue::queue_consume::mark_queue_prompts_completed_by_done_ids_in_content(
            &content, done_ids,
        )?;
    debug_assert_eq!(marked_count, marked_texts.len());
    // `#atomicstrikeresponse`: the struck rows and their response lookup
    // children are one mutation. A projected child is a line insertion, which
    // the node-only `mark_done` ops below cannot express, so a linked mark
    // converges as the full-text target instead.
    let strike_only_document = new_document.clone();
    let new_document = project_closeout_strike_with_response_backlink(
        file,
        &content,
        new_document,
        response_body,
    )?;
    let response_backlink_projected = new_document != strike_only_document;
    let (new_document, active_projection_changed) =
        reconcile_terminal_lifecycle_projection(file, new_document)?;

    let new_snapshot =
        if let Some(snapshot_content) = load_snapshot_recovery_only(file, "queue done-id mark") {
            match (|| -> Result<Option<String>> {
                let (snapshot_document, snapshot_marked_count) =
                agent_doc_queue::queue_consume::mark_queue_prompts_completed_by_done_ids_in_content(
                    &snapshot_content,
                    done_ids,
                )?;
                if snapshot_marked_count != marked_texts.len() {
                    log_snapshot_recovery_warning(
                        file,
                        "queue done-id mark",
                        format!(
                            "snapshot matched {} queue item(s) but document matched {}",
                            snapshot_marked_count,
                            marked_texts.len()
                        ),
                    );
                }
                let snapshot_document = project_closeout_snapshot_strike_with_response_backlink(
                    file,
                    &snapshot_content,
                    snapshot_document,
                    response_body,
                );
                Ok(Some(
                    reconcile_terminal_lifecycle_projection(file, snapshot_document)?.0,
                ))
            })() {
                Ok(snapshot) => snapshot,
                Err(err) => {
                    log_snapshot_recovery_warning(file, "queue done-id mark", err);
                    None
                }
            }
        } else {
            None
        };

    // `#crdtstructops` node-only path: when the done-id heads are AST-addressable,
    // converge via structural mark_done ops (the per-node strike-through is
    // byte-identical to the whole-body `render` for those entries) instead of the
    // full-text write. The force-disk repair path and the non-AST fallback
    // (multiline `---`-fenced prompts that the node enumerator can't see) keep the
    // full-text `render` write.
    let done_node_keys = queue_prompt_node_keys_for_done_ids(&content, done_ids, &marked_texts);
    if skip_visible_guard {
        effects
            .atomic_write(file, &new_document)
            .context("queue done-id mark: failed to write document")?;
    } else if done_node_keys.ast_backed
        && !requeued
        && !active_projection_changed
        && !response_backlink_projected
    {
        let ops = queue_mark_done_node_ops(&done_node_keys.keys);
        converge_awaiting_retained_delivery(
            effects,
            file,
            &new_document,
            &HashSet::new(),
            "queue_done_id_mark",
            || {
                effects.converge_structural_ops(
                    file,
                    &ops,
                    &authority_content,
                    "queue_done_id_mark",
                )
            },
        )
        .context("queue done-id mark: failed to write document")?;
    } else {
        // A re-queued annotation inserts a line, which structural mark_done ops
        // cannot express, so it converges as a full-text write against the
        // authority cut it was derived from.
        converge_awaiting_retained_delivery(
            effects,
            file,
            &new_document,
            &HashSet::new(),
            "queue_done_id_mark",
            || {
                effects.converge_document_or_disk(
                    file,
                    &new_document,
                    &authority_content,
                    "queue_done_id_mark",
                )
            },
        )
        .context("queue done-id mark: failed to write document")?;
    }
    if let Some(new_snapshot) = new_snapshot {
        save_snapshot_recovery_only(file, &new_snapshot, "queue done-id mark");
    }
    // `#claimstrike` / GH #303: the done-id renderer is the primary id-backed
    // strike path. Close its attempt now, while the pre-strike authority still
    // identifies the exact claimed head.
    release_claims_on_struck_heads(file, &authority_content, &marked_texts);

    eprintln!(
        "[queue] marked {} completed item(s) by done id: {:?}",
        marked_texts.len(),
        marked_texts
    );
    Ok(marked_texts.len())
}

pub fn plan_queue_prompt_consumption(
    file: &Path,
    content: &str,
    done_ids: &[String],
) -> Result<Option<QueueConsumptionPlan>> {
    let snapshot_content = load_snapshot_recovery_only(file, "queue consume planning");
    plan_queue_prompt_consumption_with_snapshot(
        file,
        content,
        snapshot_content.as_deref(),
        done_ids,
    )
}

pub fn plan_queue_prompt_consumption_with_snapshot(
    file: &Path,
    content: &str,
    snapshot_content: Option<&str>,
    done_ids: &[String],
) -> Result<Option<QueueConsumptionPlan>> {
    plan_queue_prompt_consumption_with_snapshot_and_count(
        file,
        content,
        snapshot_content,
        done_ids,
        1,
    )
}

/// True when every queue block is drained (no live prompt and no actionable
/// free text) and at least one block carries a struck (`Completed`) head: the
/// normal end state of a successful drain, as opposed to an active queue that
/// never held a prompt.
fn queue_set_is_drained_by_struck_heads(
    queue_set: &agent_doc_queue::queue_set::QueueSet<'_>,
) -> bool {
    let blocks = queue_set.blocks();
    !blocks.is_empty()
        && blocks.iter().all(|block| block.is_drained())
        && blocks.iter().any(|block| {
            block.entries.iter().any(|entry| {
                matches!(
                    entry,
                    agent_doc_queue::document_queue::QueueEntry::Completed(_)
                )
            })
        })
}

pub fn plan_queue_prompt_consumption_with_snapshot_and_count(
    file: &Path,
    content: &str,
    snapshot_content: Option<&str>,
    done_ids: &[String],
    requested_free_text_count: usize,
) -> Result<Option<QueueConsumptionPlan>> {
    plan_queue_prompt_consumption_inner(
        file,
        content,
        snapshot_content,
        done_ids,
        requested_free_text_count,
        ConsumedPromptEcho::EmbedInResponse,
    )
}

/// Whether a consumption plan embeds the `#queue-prompt-echo-in-response`
/// blockquote into this cycle's response block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConsumedPromptEcho {
    /// The cycle's own prompt consumption: the echo records what the response
    /// answered, in the document and (when one is supplied) the snapshot.
    EmbedInResponse,
    /// A tracked-work strike: the queue lines are struck, the response cell is
    /// left untouched.
    StrikeOnly,
}

/// `#donequeuestrike` strike projection for a terminal tracked-work transition
/// (`--done`, `--pending-gate`, `--review-resolve`): strike the matching
/// `agent:queue` heads and nothing else (`#closeoutduplicatedcommit`).
///
/// A tracked-work transition is not the consumption of this cycle's prompt, so
/// it never writes a `> **Queue prompt:**` echo into the response cell. The
/// projection runs with no snapshot (the transaction checkpoints its target
/// afterwards), so an echo it embedded reached the document only whenever that
/// checkpoint did not run. On agent-doc-bugs.md (2026-10-15 19:51,
/// cycle-1792108257994) the transaction deferred behind the retained delivery
/// projection, the captured-finalize resume re-baselined without the echo, and
/// the live response carried nine `do [#id]` echo lines its committed copy did
/// not; commit-time live-prompt-drift recovery then re-appended the response.
///
/// `#trackedworkftbudget`: the projection has **no free-text budget**. A
/// tracked-work id proves nothing about a free-text head (`#qftnodoneeat`), so
/// when none of `done_ids` heads the queue the plan is `None` instead of
/// falling through to the leading free-text row. With a budget of 1 a
/// `--review-resolve` closeout whose id was not in the queue consumed the
/// leading `release + publish` head even though the response quoted it with a
/// `**Deferred:**` paragraph (`#deferstrike`; agent-doc-bugs.md
/// cycle-1793042953867, 2026-10-26). Answered free-text heads are struck by
/// the proof-bearing `#ftstrike` projection, which honours deferrals.
pub fn plan_queue_completion_strike_projection(
    file: &Path,
    content: &str,
    done_ids: &[String],
) -> Result<Option<QueueConsumptionPlan>> {
    plan_queue_prompt_consumption_inner(
        file,
        content,
        None,
        done_ids,
        0,
        ConsumedPromptEcho::StrikeOnly,
    )
}

fn plan_queue_prompt_consumption_inner(
    file: &Path,
    content: &str,
    snapshot_content: Option<&str>,
    done_ids: &[String],
    requested_free_text_count: usize,
    echo: ConsumedPromptEcho,
) -> Result<Option<QueueConsumptionPlan>> {
    let _goal_presets = crate::goal_terminal_presets_guard(file, content);
    let caller_named_done_ids = !done_ids.is_empty();
    let eligible_done_ids =
        agent_doc_queue::queue_closeout_guard::done_ids_for_unchanged_queue_revisions(
            snapshot_content,
            content,
            done_ids,
        );
    let done_ids = eligible_done_ids.as_slice();
    let (fm, _) = frontmatter::parse(content)?;
    if fm.queue_active != Some(true) {
        return Ok(None);
    }

    let components = element::parse(content)?;
    let queue_set = agent_doc_queue::queue_set::QueueSet::parse(content, &components)?;
    // `#respondfinalizehard` (cycle-1791675315432): a queue set whose every
    // head is already struck has no selectable block, so `selected()` is `None`
    // and this used to fail `no prompt to consume` BEFORE the
    // `#queuedrainednoop` classification below could run. `respond --done <id>`
    // landed its response and wedged at `write_applied`, and the
    // `write --commit --done <id>` recovery failed in the tracked-work composer
    // with the same error. Consuming an already-consumed head is idempotent:
    // record it as already satisfied and let the closeout commit. A queue that
    // never held a prompt (no struck heads) still fails closed below.
    if queue_set.selected().is_none() && queue_set_is_drained_by_struck_heads(&queue_set) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_consume_drained_noop file={} reason=all_heads_struck_no_selectable_queue done_ids={:?} outcome=already_satisfied (#respondfinalizehard)",
                file.display(),
                done_ids
            ),
        );
        return Ok(None);
    }
    let selected_queue = queue_set.selected().ok_or_else(|| {
        if queue_set.blocks().is_empty() {
            anyhow::anyhow!(
                "queue consume: queue_active is true but document has no agent:queue component"
            )
        } else {
            anyhow::anyhow!("queue consume: no prompt to consume")
        }
    })?;
    let selected_queue_id = selected_queue.id.clone();
    let total_live_prompts = queue_set.live_prompt_count();
    let comp = selected_queue.component;

    let body = &content[comp.open_end..comp.close_start];
    let entries = agent_doc_queue::document_queue::parse(body)
        .context("queue consume: failed to parse document queue")?;

    let leading_done_consume_count = queue_consume_count_for_done_ids(&entries, done_ids);
    if leading_done_consume_count > 0 {
        let (completed_entries, consumed_texts) =
            mark_entries_completed_by_done_ids(&entries, done_ids);
        if !consumed_texts.is_empty() {
            let consumed_response_echoes =
                queue_prompt_response_echoes_for_done_ids(&entries, done_ids);
            debug_assert_eq!(
                consumed_response_echoes
                    .iter()
                    .map(|echo| echo.identity.as_str())
                    .collect::<Vec<_>>(),
                consumed_texts
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                "done-id response echoes must select the same concrete rows as queue completion"
            );
            let consumed_text = consumed_texts.first().cloned().ok_or_else(|| {
                anyhow::anyhow!(
                    "queue consume: done-id consumption matched no queue prompt to consume"
                )
            })?;
            let consumed_node_keys =
                queue_prompt_node_keys_for_done_ids(content, done_ids, &consumed_texts);
            let node_ops = if consumed_node_keys.ast_backed {
                queue_consume_node_ops(&consumed_node_keys.keys)
            } else {
                Vec::new()
            };

            let has_auto = agent_doc_queue::document_queue::has_auto_attr(&comp.attrs);
            // Retaining queues keep struck rows as history. A `loop` queue
            // additionally uses them as restoration evidence.
            let retain_struck =
                agent_doc_queue::queue_schedule::queue_retains_struck_heads(&comp.attrs);
            let remaining = agent_doc_queue::document_queue::prompts(&completed_entries).len();
            let queue_empty = remaining == 0;
            let refill_pending =
                queue_empty && one_shot_queue_refill_pending(content, &completed_entries)?;
            let drained = queue_empty && !refill_pending;
            let all_queues_drained = total_live_prompts == consumed_texts.len() && !refill_pending;
            let new_entries = if queue_empty && !retain_struck {
                Vec::new()
            } else {
                completed_entries
            };
            let public_run = agent_doc_queue::document_queue::is_public_run_opening_tag(
                &content[comp.open_start..comp.open_end],
            );
            let new_body = if queue_empty && !retain_struck && public_run {
                drained_run_receipt_for_current_cycle(file)
            } else {
                agent_doc_queue::document_queue::render(&new_entries)
            };
            let mut current = if drained && !retain_struck {
                comp.replace_content(content, &new_body)
            } else if consumed_node_keys.ast_backed {
                consume_queue_nodes_by_key(content, &consumed_node_keys.keys)?
            } else {
                consume_queue_prompts_by_exact_spans(content, &consumed_texts)?.ok_or_else(
                    || {
                        anyhow::anyhow!(
                            "queue consume: refusing to strike — neither a markdown node nor an \
                             exact parser span proves the target head (#qconsumenostrike)"
                        )
                    },
                )?
            };

            if drained {
                let comps = element::parse(&current)?;
                if let Some(q) = agent_doc_queue::queue_set::component_for_id(
                    &current,
                    &comps,
                    &selected_queue_id,
                )? {
                    let raw = &current[q.open_start..q.open_end];
                    let new_tag = agent_doc_queue::document_queue::strip_auto_from_tag(
                        &agent_doc_queue::document_queue::strip_control_from_tag(raw),
                    );
                    if new_tag != raw {
                        let mut rebuilt = String::with_capacity(current.len());
                        rebuilt.push_str(&current[..q.open_start]);
                        rebuilt.push_str(&new_tag);
                        rebuilt.push_str(&current[q.open_end..]);
                        current = rebuilt;
                    }
                }
                if all_queues_drained {
                    current = frontmatter::merge_queue_state(&current, false)?;
                }
            }

            let response_locator = match echo {
                ConsumedPromptEcho::EmbedInResponse => response_embedding_locator(file)?,
                ConsumedPromptEcho::StrikeOnly => None,
            };
            if let Some(response_first_line) = response_locator.as_ref() {
                current = embed_consumed_prompt_echoes_in_response(
                    &current,
                    &consumed_response_echoes,
                    response_first_line.as_deref(),
                );
            }
            let mut new_snap = snapshot_content.unwrap_or(content).to_string();
            let mut save_snapshot = false;
            if let Some(snap) = snapshot_content {
                match (|| -> Result<Option<String>> {
                    let snap_comps = element::parse(snap)?;
                    let Some(snap_queue) = agent_doc_queue::queue_set::component_for_id(
                        snap,
                        &snap_comps,
                        &selected_queue_id,
                    )?
                    else {
                        return Ok(None);
                    };
                    let snap_body = &snap[snap_queue.open_end..snap_queue.close_start];
                    let snap_entries = agent_doc_queue::document_queue::parse(snap_body)
                        .context("queue consume: failed to parse snapshot queue")?;
                    let (snap_completed_entries, snapshot_consumed_texts) =
                        mark_entries_completed_by_done_ids(&snap_entries, done_ids);
                    if normalized_done_id_bag(&snapshot_consumed_texts)
                        != normalized_done_id_bag(&consumed_texts)
                    {
                        log_snapshot_recovery_warning(
                            file,
                            "queue consume done-id snapshot sync",
                            format!(
                                "snapshot done-id prompts {:?} do not match document done-id prompts {:?}",
                                snapshot_consumed_texts, consumed_texts
                            ),
                        );
                        return Ok(None);
                    }
                    let snapshot_node_keys = queue_prompt_node_keys_for_done_ids(
                        snap,
                        done_ids,
                        &snapshot_consumed_texts,
                    );
                    let snap_remaining =
                        agent_doc_queue::document_queue::prompts(&snap_completed_entries).len();
                    let snap_new_entries = if snap_remaining == 0 && !retain_struck {
                        Vec::new()
                    } else {
                        snap_completed_entries
                    };
                    if snap_new_entries != new_entries {
                        let snap_remaining_prompts =
                            agent_doc_queue::document_queue::prompts(&snap_new_entries).len();
                        let doc_remaining_prompts =
                            agent_doc_queue::document_queue::prompts(&new_entries).len();
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "queue_done_id_consume_divergence_reconciled file={} cause=done_id_authoritative consumed={} snap_remaining={} doc_remaining={}",
                                file.display(),
                                consumed_texts.len(),
                                snap_remaining_prompts,
                                doc_remaining_prompts
                            ),
                        );
                    }

                    let mut new_snap =
                        if (drained && !retain_struck) || snap_new_entries != new_entries {
                            snap_queue.replace_content(snap, &new_body)
                        } else if snapshot_node_keys.ast_backed {
                            consume_queue_nodes_by_key(snap, &snapshot_node_keys.keys)?
                        } else {
                            consume_queue_prompts_by_exact_spans(snap, &snapshot_consumed_texts)?
                                .ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "queue consume: snapshot parser could not prove the exact \
                                     done-id head span (#qconsumenostrike)"
                                    )
                                })?
                        };
                    if drained {
                        if let Ok(sc2) = element::parse(&new_snap)
                            && let Ok(Some(sq2)) = agent_doc_queue::queue_set::component_for_id(
                                &new_snap,
                                &sc2,
                                &selected_queue_id,
                            )
                        {
                            let raw = &new_snap[sq2.open_start..sq2.open_end];
                            let new_tag = agent_doc_queue::document_queue::strip_auto_from_tag(
                                &agent_doc_queue::document_queue::strip_control_from_tag(raw),
                            );
                            if new_tag != raw {
                                let mut rebuilt = String::with_capacity(new_snap.len());
                                rebuilt.push_str(&new_snap[..sq2.open_start]);
                                rebuilt.push_str(&new_tag);
                                rebuilt.push_str(&new_snap[sq2.open_end..]);
                                new_snap = rebuilt;
                            }
                        }
                        if all_queues_drained {
                            new_snap = frontmatter::merge_queue_state(&new_snap, false)?;
                        }
                    }
                    Ok(Some(
                        if let Some(response_first_line) = response_locator.as_ref() {
                            embed_consumed_prompt_echoes_in_response(
                                &new_snap,
                                &consumed_response_echoes,
                                response_first_line.as_deref(),
                            )
                        } else {
                            new_snap
                        },
                    ))
                })() {
                    Ok(Some(snapshot)) => {
                        save_snapshot = snapshot != snap;
                        new_snap = snapshot;
                    }
                    Ok(None) => log_snapshot_recovery_warning(
                        file,
                        "queue consume done-id snapshot sync",
                        "snapshot cannot be synchronized to the document queue",
                    ),
                    Err(err) => log_snapshot_recovery_warning(
                        file,
                        "queue consume done-id snapshot sync",
                        err,
                    ),
                }
            } else {
                // `#donequeuestrike`: name what this does and does NOT mean. The
                // document strike above is already computed and returned in the
                // plan; only the baseline sync is skipped. Callers that plan
                // against virtual transaction content pass `None` deliberately,
                // and this line previously read as "the strike was skipped",
                // which sent a live defect hunt down the wrong path.
                log_snapshot_sync_skipped(
                    file,
                    "queue consume done-id snapshot sync",
                    "snapshot is missing; the document queue strike still applies and only the baseline sync is skipped",
                );
            }

            return Ok(Some(QueueConsumptionPlan {
                consumed_text,
                consumed_texts,
                node_ops,
                remaining: total_live_prompts.saturating_sub(leading_done_consume_count),
                drained: all_queues_drained,
                auto: has_auto,
                new_document: current,
                new_snapshot: new_snap,
                save_snapshot,
            }));
        }
    }

    let requested_texts = first_n_queue_prompt_texts(&entries, requested_free_text_count);
    let free_text_prefix_count = requested_texts
        .iter()
        .take_while(|text| queue_prompt_text_is_free_text(content, text))
        .count();
    // `#qftnodoneeat`: a caller that asked for no free-text budget (the done-id
    // closeout) proved nothing about a free-text head. Consuming one anyway
    // deletes operator work that was never addressed, so stop here instead of
    // falling through to the `.max(1)` floor below.
    if requested_free_text_count == 0
        && leading_done_consume_count == 0
        && entries.iter().any(|entry| {
            matches!(
                entry,
                agent_doc_queue::document_queue::QueueEntry::Prompt(_)
            )
        })
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_consume_refused_unproven_free_text_head file={} done_ids={:?} reason=done_ids_prove_nothing_about_free_text_head (#qftnodoneeat)",
                file.display(),
                done_ids
            ),
        );
        return Ok(None);
    }
    // Preserve the fail-closed active-queue guard: an active component with no
    // prompt is malformed, while a first id-backed prompt is classified below
    // and left untouched without an explicit done/ack signal.
    let mut consume_count = leading_done_consume_count
        .max(free_text_prefix_count)
        .max(1);
    let mut consumed_texts = first_n_queue_prompt_texts(&entries, consume_count);
    // `#queuedrainednoop`: distinguish a DRAINED queue from a malformed one.
    //
    // The fail-closed guard below is right for an active component that never had
    // a prompt. But a queue whose heads are all already `Completed` (struck) is
    // the normal END STATE of a successful drain, not corruption — and with
    // `queue: go` still in frontmatter it kept reaching this error, so
    // `agent-doc write --commit` refused with "queue_active is true but document
    // queue has no prompt to consume" while `agent-doc commit` silently no-opped.
    // That left ordinary bookkeeping (a queue-head strike) impossible to commit
    // through the binary at all: frontmatter is not a patchable component, so the
    // only escape was writing `queue: go` off under a live editor — the exact
    // disk-vs-authority divergence the write path exists to prevent.
    //
    // A drained queue consumes nothing and succeeds, so the cycle can commit
    // whatever else it carries.
    if consumed_texts.is_empty()
        && entries.iter().any(|entry| {
            matches!(
                entry,
                agent_doc_queue::document_queue::QueueEntry::Completed(_)
            )
        })
        && !entries.iter().any(|entry| {
            matches!(
                entry,
                agent_doc_queue::document_queue::QueueEntry::Prompt(_)
            )
        })
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_consume_drained_noop file={} reason=all_heads_struck (#queuedrainednoop)",
                file.display()
            ),
        );
        return Ok(None);
    }

    let consumed_text = consumed_texts.first().cloned().ok_or_else(|| {
        anyhow::anyhow!(
            "queue consume: queue_active is true but document queue has no prompt to consume"
        )
    })?;

    if leading_done_consume_count == 0 && !queue_head_is_free_text_prompt(content)? {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_consume_refused_id_backed_head_without_explicit_signal file={} head={:?}",
                file.display(),
                consumed_text
            ),
        );
        return Ok(None);
    }
    // `#fpecapturedresponse`: a caller that named done-ids none of which is a live
    // head is replaying a closeout whose own heads were already struck. The count
    // then lands on whatever operator heads are current NOW, which the captured
    // response never answered (fpe.md 2026-09-30 consumed two later operator
    // items). In that shape the consume must be proven by the cycle's own response,
    // like the `#ftstrike` quote rule: consume only the answered prefix. An ordinary
    // free-text closeout (no done-ids) keeps its existing semantics.
    if caller_named_done_ids
        && leading_done_consume_count == 0
        && let Some(response_body) =
            projected_capture_response_body(file).filter(|body| !body.trim().is_empty())
    {
        // `#deferstrike`: a quoted head followed by a deferral is not proven.
        let proven = consumed_texts
            .iter()
            .take_while(|text| {
                // Nest-vector proof stays on the free-text predicate. Preset
                // expansions are a different head and must not widen this
                // captured-response consume (`#fpecapturedresponse`).
                agent_doc_queue::queue_response::free_text_head_answered_in_document(
                    content,
                    &response_body,
                    text,
                ) && !agent_doc_queue::queue_response::response_defers_queue_head(
                    content,
                    &response_body,
                    text,
                )
            })
            .count();
        if proven < consume_count {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "queue_consume_refused_unanswered_free_text_head file={} requested={} proven={} head={:?} (#fpecapturedresponse)",
                    file.display(),
                    consume_count,
                    proven,
                    consumed_texts.get(proven).map(String::as_str).unwrap_or(""),
                ),
            );
            if proven == 0 {
                return Ok(None);
            }
            consume_count = proven;
            consumed_texts.truncate(proven);
        }
    }
    // `#ftstrikeclaimedmention` (agent-doc-bugs.md 2026-10-09): the leading
    // free-text consume must never take a CLAIMED head on the strength of the
    // closeout alone. It struck the coordinator-claimed `#gh-fix .../218` head
    // and then synthesized a `> **Queue prompt:**` echo for it into a status
    // response that never answered it. A claimed head is consumed only when
    // the agent's own captured response carries an exact echo of it (the
    // `#claimstrike` proof); the binary's embedded echo is written AFTER this
    // decision and never counts. A closed head's claim is pruned at closeout
    // reconciliation.
    if leading_done_consume_count == 0 {
        let claimed_heads = crate::queue_claim::claimed_live_head_texts_for_content(file, content);
        if !claimed_heads.is_empty() {
            let claimed =
                agent_doc_queue::queue_claim::ClaimedQueueItems::none().with_heads(&claimed_heads);
            let response_body = projected_capture_response_body(file);
            let proven = consumed_texts
                .iter()
                .take_while(|text| {
                    !claimed.claims(text)
                        || response_body.as_deref().is_some_and(|body| {
                            (agent_doc_queue::queue_response::free_text_head_has_explicit_answer_evidence(
                                body, text,
                            ) || agent_doc_queue::queue_response::response_explicitly_echoes_nest_vector(
                                content, body, text,
                            )) && !agent_doc_queue::queue_response::response_defers_queue_head(
                                content, body, text,
                            )
                        })
                })
                .count();
            if proven < consumed_texts.len() {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "queue_consume_refused_claimed_head file={} requested={} proven={} head_hash={} reason=claimed_head_without_exact_agent_echo (#ftstrikeclaimedmention)",
                        file.display(),
                        consumed_texts.len(),
                        proven,
                        agent_doc_hash::content_hash(
                            consumed_texts
                                .get(proven)
                                .map(String::as_str)
                                .unwrap_or("")
                                .trim()
                        ),
                    ),
                );
                if proven == 0 {
                    return Ok(None);
                }
                consume_count = proven;
                consumed_texts.truncate(proven);
            }
        }
    }
    let consumed_response_echoes = first_n_queue_prompt_response_echoes(&entries, consume_count);
    debug_assert_eq!(
        consumed_response_echoes
            .iter()
            .map(|echo| echo.identity.as_str())
            .collect::<Vec<_>>(),
        consumed_texts
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        "free-text response echoes must select the same concrete rows as queue consumption"
    );
    let consumed_node_keys = queue_prompt_node_keys_for_count(content, consume_count)?;
    let completed_entries =
        agent_doc_queue::document_queue::mark_first_n_prompts_completed(&entries, consume_count);
    let node_ops = if consumed_node_keys.ast_backed {
        queue_consume_node_ops(&consumed_node_keys.keys)
    } else {
        Vec::new()
    };

    let has_auto = agent_doc_queue::document_queue::has_auto_attr(&comp.attrs);
    // Retaining queues keep struck rows as history. A `loop` queue additionally
    // uses them as restoration evidence.
    let retain_struck = agent_doc_queue::queue_schedule::queue_retains_struck_heads(&comp.attrs);
    let remaining = agent_doc_queue::document_queue::prompts(&completed_entries).len();
    let queue_empty = remaining == 0;
    let refill_pending = queue_empty && one_shot_queue_refill_pending(content, &completed_entries)?;
    let drained = queue_empty && !refill_pending;
    let all_queues_drained = total_live_prompts == consume_count && !refill_pending;
    let new_entries = if queue_empty && !retain_struck {
        Vec::new()
    } else {
        completed_entries
    };
    let public_run = agent_doc_queue::document_queue::is_public_run_opening_tag(
        &content[comp.open_start..comp.open_end],
    );
    let new_body = if queue_empty && !retain_struck && public_run {
        drained_run_receipt_for_current_cycle(file)
    } else {
        agent_doc_queue::document_queue::render(&new_entries)
    };
    let mut current = if drained && !retain_struck {
        comp.replace_content(content, &new_body)
    } else if consumed_node_keys.ast_backed {
        consume_queue_nodes_by_key(content, &consumed_node_keys.keys)?
    } else {
        consume_queue_prompts_by_exact_spans(content, &consumed_texts)?.ok_or_else(|| {
            anyhow::anyhow!(
                "queue consume: refusing to strike — neither a markdown node nor an exact parser \
                 span proves the target head (#qconsumenostrike)"
            )
        })?
    };

    if drained {
        if has_auto {
            let comps = element::parse(&current)?;
            if let Some(q) =
                agent_doc_queue::queue_set::component_for_id(&current, &comps, &selected_queue_id)?
            {
                let raw = &current[q.open_start..q.open_end];
                let new_tag = agent_doc_queue::document_queue::strip_auto_from_tag(raw);
                if new_tag != raw {
                    let mut rebuilt = String::with_capacity(current.len());
                    rebuilt.push_str(&current[..q.open_start]);
                    rebuilt.push_str(&new_tag);
                    rebuilt.push_str(&current[q.open_end..]);
                    current = rebuilt;
                }
            }
        }
        if all_queues_drained {
            current = frontmatter::merge_queue_state(&current, false)?;
        }
    }
    // #queue-prompt-echo-in-response: an auto/synthetic queue head is never typed
    // into `agent:exchange`, so a consumed queue turn would otherwise record only
    // the `### Re:` answer with no trace of the originating prompt. Embed the
    // consumed prompt text into this cycle's response block (in BOTH the document
    // and the snapshot, so the selective-commit boundary stays consistent) when
    // the prompt is not already present in the exchange. Fail-safe: any locator
    // miss leaves the content unchanged rather than risk corrupting the exchange.
    let response_locator = match echo {
        ConsumedPromptEcho::EmbedInResponse => response_embedding_locator(file)?,
        ConsumedPromptEcho::StrikeOnly => None,
    };
    if let Some(response_first_line) = response_locator.as_ref() {
        current = embed_consumed_prompt_echoes_in_response(
            &current,
            &consumed_response_echoes,
            response_first_line.as_deref(),
        );
    }
    let mut new_snap = snapshot_content.unwrap_or(content).to_string();
    let mut save_snapshot = false;
    if let Some(snap) = snapshot_content {
        match (|| -> Result<Option<String>> {
            let snap_comps = element::parse(snap)?;
            let Some(snap_queue) = agent_doc_queue::queue_set::component_for_id(
                snap,
                &snap_comps,
                &selected_queue_id,
            )?
            else {
                return Ok(None);
            };
            let snap_body = &snap[snap_queue.open_end..snap_queue.close_start];
            let snap_entries = agent_doc_queue::document_queue::parse(snap_body)
                .context("queue consume: failed to parse snapshot queue")?;
            let snap_has_auto = agent_doc_queue::document_queue::has_auto_attr(&snap_queue.attrs);
            let snapshot_consumed_texts = first_n_queue_prompt_texts(&snap_entries, consume_count);
            let norm = |texts: &[String]| {
                texts
                    .iter()
                    .map(|text| strip_priority_markers(text))
                    .collect::<Vec<_>>()
            };
            let snapshot_heads_match = snapshot_consumed_texts.len() == consumed_texts.len()
                && norm(&snapshot_consumed_texts) == norm(&consumed_texts);
            if !snapshot_heads_match {
                log_snapshot_recovery_warning(
                    file,
                    "queue consume snapshot sync",
                    format!(
                        "snapshot head prompts {:?} do not match editor-authoritative document head prompts {:?}; rebasing snapshot queue projection onto the document result",
                        snapshot_consumed_texts, consumed_texts
                    ),
                );
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "queue_consume_snapshot_rebased file={} authority=editor_document consumed={} recovery=replace_snapshot_queue_projection",
                        file.display(),
                        consume_count,
                    ),
                );
            }
            let (snap_new_entries, snapshot_node_keys) = if snapshot_heads_match {
                let snap_completed_entries =
                    agent_doc_queue::document_queue::mark_first_n_prompts_completed(
                        &snap_entries,
                        consume_count,
                    );
                let snap_remaining =
                    agent_doc_queue::document_queue::prompts(&snap_completed_entries).len();
                let snap_new_entries = if snap_remaining == 0 && !retain_struck {
                    Vec::new()
                } else {
                    snap_completed_entries
                };
                (
                    snap_new_entries,
                    Some(queue_prompt_node_keys_for_count(snap, consume_count)?),
                )
            } else {
                // The document/editor cut is authoritative. The snapshot is a
                // recovery projection, so a stale snapshot head is rebased to
                // the exact post-consume document queue rather than vetoing the
                // mutation or preserving a second head authority.
                (new_entries.clone(), None)
            };
            if snap_new_entries != new_entries {
                let snap_remaining_prompts =
                    agent_doc_queue::document_queue::prompts(&snap_new_entries).len();
                let doc_remaining_prompts =
                    agent_doc_queue::document_queue::prompts(&new_entries).len();
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "queue_consume_divergence_reconciled file={} reason=document_authoritative consumed={} snap_remaining={} doc_remaining={}",
                        file.display(),
                        consume_count,
                        snap_remaining_prompts,
                        doc_remaining_prompts
                    ),
                );
            }

            let mut new_snap = if (drained && !retain_struck) || snap_new_entries != new_entries {
                snap_queue.replace_content(snap, &new_body)
            } else {
                match snapshot_node_keys.as_ref() {
                    None => snap_queue.replace_content(snap, &new_body),
                    Some(keys) if keys.ast_backed => consume_queue_nodes_by_key(snap, &keys.keys)?,
                    Some(_) => consume_queue_prompts_by_exact_spans(
                        snap,
                        &snapshot_consumed_texts,
                    )?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "queue consume: snapshot parser could not prove the exact free-text \
                             head span (#qconsumenostrike)"
                        )
                    })?,
                }
            };
            if drained {
                if snap_has_auto
                    && let Ok(sc2) = element::parse(&new_snap)
                    && let Ok(Some(sq2)) = agent_doc_queue::queue_set::component_for_id(
                        &new_snap,
                        &sc2,
                        &selected_queue_id,
                    )
                {
                    let raw = &new_snap[sq2.open_start..sq2.open_end];
                    let new_tag = agent_doc_queue::document_queue::strip_auto_from_tag(raw);
                    if new_tag != raw {
                        let mut rebuilt = String::with_capacity(new_snap.len());
                        rebuilt.push_str(&new_snap[..sq2.open_start]);
                        rebuilt.push_str(&new_tag);
                        rebuilt.push_str(&new_snap[sq2.open_end..]);
                        new_snap = rebuilt;
                    }
                }
                if all_queues_drained {
                    new_snap = frontmatter::merge_queue_state(&new_snap, false)?;
                }
            }
            Ok(Some(
                if let Some(response_first_line) = response_locator.as_ref() {
                    embed_consumed_prompt_echoes_in_response(
                        &new_snap,
                        &consumed_response_echoes,
                        response_first_line.as_deref(),
                    )
                } else {
                    new_snap
                },
            ))
        })() {
            Ok(Some(snapshot)) => {
                save_snapshot = snapshot != snap;
                new_snap = snapshot;
            }
            Ok(None) => log_snapshot_recovery_warning(
                file,
                "queue consume snapshot sync",
                "snapshot cannot be synchronized to the document queue",
            ),
            Err(err) => log_snapshot_recovery_warning(file, "queue consume snapshot sync", err),
        }
    } else {
        log_snapshot_sync_skipped(file, "queue consume snapshot sync", "snapshot is missing");
    }

    let addressed_at = addressed_at_for_current_cycle(file);
    current = annotate_newly_struck_rows(content, &current, &addressed_at)?;
    if let Some(snap) = snapshot_content {
        new_snap = annotate_newly_struck_rows(snap, &new_snap, &addressed_at)?;
        save_snapshot |= new_snap != snap;
    }

    Ok(Some(QueueConsumptionPlan {
        consumed_text,
        consumed_texts,
        node_ops,
        remaining: total_live_prompts.saturating_sub(consume_count),
        drained: all_queues_drained,
        auto: has_auto,
        new_document: current,
        new_snapshot: new_snap,
        save_snapshot,
    }))
}

#[cfg(test)]
mod core_tests {
    #![allow(unused_imports)]
    use super::*;
    use fs2::FileExt;
    use std::fs;
    use std::fs::OpenOptions;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    struct TestQueueConsumeEffects;

    static TEST_EFFECTS: TestQueueConsumeEffects = TestQueueConsumeEffects;

    impl QueueConsumeWriteEffects for TestQueueConsumeEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            std::fs::read_to_string(file)
                .with_context(|| format!("failed to read test document {}", file.display()))
        }

        fn atomic_write(&self, file: &Path, content: &str) -> Result<()> {
            agent_doc_fs::write_atomic(file, content.as_bytes())
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            _source_content: &str,
            reason: &str,
        ) -> Result<()> {
            agent_doc_fs::write_atomic(file, target_content.as_bytes()).with_context(|| {
                format!(
                    "{reason}: failed detached disk write for {}",
                    file.display()
                )
            })?;
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{reason}_writeback file={} transport=disk_detached reason={} len={} hash={}",
                    file.display(),
                    reason,
                    target_content.len(),
                    agent_doc_hash::content_hash(target_content)
                ),
            );
            Ok(())
        }
    }

    #[test]
    fn public_queue_consume_mutators_defer_under_apply_contention() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        fs::write(
            &doc,
            "<!-- agent:queue -->\n- prompt\n<!-- /agent:queue -->\n",
        )
        .unwrap();
        let guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();

        let errors = [
            super::consume_queue_prompt_with_outcome(&doc, &TEST_EFFECTS).unwrap_err(),
            super::refresh_waiting_on_you_tree(&doc, "response", false, &TEST_EFFECTS).unwrap_err(),
            super::annotate_newly_completed_queue_prompts_with_response_id(
                &doc,
                "before",
                "response",
                false,
                &TEST_EFFECTS,
            )
            .unwrap_err(),
            super::strike_answered_free_text_queue_heads(&doc, "response", false, &TEST_EFFECTS)
                .unwrap_err(),
            super::prune_noise_queue_heads(&doc, &TEST_EFFECTS).unwrap_err(),
            super::strike_orphan_id_backed_queue_head(&doc, "missing", &TEST_EFFECTS).unwrap_err(),
            super::acknowledge_open_id_backed_queue_head(&doc, "missing", &TEST_EFFECTS)
                .unwrap_err(),
            super::mark_completed_queue_prompts_for_done_ids(
                &doc,
                &["missing".to_string()],
                false,
                &TEST_EFFECTS,
            )
            .unwrap_err(),
        ];
        assert!(
            errors
                .iter()
                .all(|error| error.to_string().contains("queue mutation deferred")),
            "all public queue-consume mutators must fail closed: {errors:#?}"
        );
        drop(guard);
    }

    #[test]
    fn completed_prompt_backlink_updates_document_and_snapshot() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let response = concat!(
            "### Re: searchable backlink — test\n\n",
            "> **Queue prompt:**\n>\n> do [#searchable]\n\n",
            "Completed `/work/tasks/searchable.md`.\n",
            "%% response published on the worker branch %%\n",
        );
        let before = concat!(
            "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- do [#searchable]\n",
            "- do [#later]\n",
            "<!-- /agent:queue -->\n",
        );
        let current = format!(
            concat!(
                "<!-- agent:exchange -->\n{}<!-- /agent:exchange -->\n",
                "<!-- agent:queue -->\n",
                "- ~~do [#searchable]~~ — auto-struck: addressed this cycle ⟦addressed-at:2026-10-30T20:00:00Z⟧\n",
                "- do [#later]\n",
                "<!-- /agent:queue -->\n",
            ),
            response
        );
        fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &current,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let response_id =
            agent_doc_markdown_ast::exchange_tree::ResponseTurnCellPolicy::from_response(Some(
                response,
            ))
            .response_id()
            .to_string();
        let effects = RetainedDeliveryEffects {
            lands: true,
            awaited: AtomicUsize::new(0),
        };

        let count = annotate_newly_completed_queue_prompts_with_response_id(
            &doc, before, response, false, &effects,
        )
        .unwrap();

        assert_eq!(count, 1);
        assert_eq!(
            effects.awaited.load(Ordering::SeqCst),
            1,
            "response backlink closeout waits for the retained editor delivery"
        );
        let updated = fs::read_to_string(&doc).unwrap();
        let snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .expect("snapshot");
        for content in [&updated, &snapshot] {
            assert!(
                !content.contains(&format!("response: {response_id}")),
                "{content}"
            );
            assert!(
                content.contains(&format!("**Response {response_id}**")),
                "{content}"
            );
            assert!(content.contains("    - **Timestamp:** "), "{content}");
            assert!(
                content.contains("    - **Summary:** Completed `/work/tasks/searchable.md`."),
                "{content}"
            );
            assert!(
                content.contains("Completed `/work/tasks/searchable.md`."),
                "{content}"
            );
            assert!(
                !content.contains("  - %% /work/tasks/searchable.md %%"),
                "{content}"
            );
            assert!(
                !content.contains("  - %% response published on the worker branch %%"),
                "{content}"
            );
            assert!(content.contains("- do [#later]\n"), "{content}");
        }
    }

    #[test]
    fn blocking_request_backlink_persists_choices_while_origin_remains_live() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let queue_item = "🚧 [#subagent:publisher#1] publish release [#release]";
        let request_id = "subagent-operator-request-release-target";
        let response = format!(
            "### Re: release target — test\n\n\
**Current state:** Publication needs an operator choice.\n\n\
[#{request_id}] subagent operator request\n\
- *queue_item:*\n  - {queue_item}\n\
- *kind:* question\n\
- *blocking:* true\n\
- *request:*\n  - Which release target should be used?\n\
- *choices:*\n  - **staging**: Publish to staging.\n  - **production**: Publish to production.\n"
        );
        let before = format!(
            "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\
<!-- agent:queue -->\n- {queue_item}\n<!-- /agent:queue -->\n"
        );
        let current = format!(
            "<!-- agent:exchange -->\n{response}<!-- /agent:exchange -->\n\
<!-- agent:queue -->\n- 🙋 [#{request_id}] {queue_item}\n<!-- /agent:queue -->\n"
        );
        fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &current,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let count = annotate_newly_completed_queue_prompts_with_response_id(
            &doc,
            &before,
            &response,
            false,
            &TEST_EFFECTS,
        )
        .unwrap();

        assert_eq!(count, 0, "the operator-gated origin is not completed");
        let updated = fs::read_to_string(&doc).unwrap();
        let snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .expect("snapshot");
        for content in [&updated, &snapshot] {
            assert!(
                content.contains(&format!("- 🙋 [#{request_id}] {queue_item}")),
                "{content}"
            );
            assert!(
                content.contains("**Response [#r-"),
                "the live origin receives a searchable response child: {content}"
            );
            assert!(
                content.contains("Which release target should be used?"),
                "{content}"
            );
            assert!(
                content.contains("- **production**: Publish to production."),
                "{content}"
            );
            assert!(
                !content.contains("; response: [#r-"),
                "a live origin must not receive a terminal annotation: {content}"
            );
        }

        annotate_newly_completed_queue_prompts_with_response_id(
            &doc,
            &before,
            &response,
            false,
            &TEST_EFFECTS,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            updated,
            "durable request replay must not duplicate the choice subtree"
        );
    }

    #[test]
    fn aggregate_closeout_counts_and_persists_each_per_section_backlink() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let response = concat!(
            "### Re: alpha — test\n\n",
            "> **Queue prompt:** alpha task [#q-alpha]\n\n",
            "Alpha completed.\n\n",
            "### Re: beta — test\n\n",
            "> **Queue prompt:** beta task [#q-beta]\n\n",
            "Beta completed.\n",
        );
        let before = concat!(
            "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- alpha task [#q-alpha]\n",
            "- beta task [#q-beta]\n",
            "<!-- /agent:queue -->\n",
        );
        let current = format!(
            concat!(
                "<!-- agent:exchange -->\n{}<!-- /agent:exchange -->\n",
                "<!-- agent:queue -->\n",
                "- ~~alpha task [#q-alpha]~~\n",
                "- ~~beta task [#q-beta]~~\n",
                "<!-- /agent:queue -->\n",
            ),
            response
        );
        fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &current,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let count = annotate_newly_completed_queue_prompts_with_response_id(
            &doc,
            before,
            response,
            false,
            &TEST_EFFECTS,
        )
        .unwrap();

        assert_eq!(count, 2);
        let updated = fs::read_to_string(&doc).unwrap();
        let response_ids = projected_queue_response_ids(&updated).unwrap();
        assert_eq!(response_ids.len(), 2, "{updated}");
        assert_ne!(response_ids[0], response_ids[1]);
        for (topic, response_id) in ["alpha", "beta"].into_iter().zip(response_ids) {
            assert!(updated.contains(&format!("### Re: {topic} — test {response_id}")));
            assert!(
                updated.contains(&format!("**Response {response_id}**")),
                "{updated}"
            );
        }
        assert_eq!(
            updated.matches("    - **Timestamp:** ").count(),
            2,
            "{updated}"
        );
        assert!(!updated.contains("auto-struck: response:"), "{updated}");
    }

    #[test]
    fn waiting_tree_refresh_converges_and_checkpoints_the_projected_queue() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("waiting.md");
        let response = "### Re: approval — test\n\nWaiting for approval.";
        let content = format!(
            "<!-- agent:exchange -->\n{response}\n<!-- /agent:exchange -->\n\n\
             <!-- agent:queue id=\"main\" -->\n<!-- /agent:queue -->\n\n\
             <!-- agent:todo -->\n- [ ] [#approve-pr] Approve and merge PR #42.\n<!-- /agent:todo -->\n"
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        assert!(refresh_waiting_on_you_tree(&doc, response, false, &TEST_EFFECTS).unwrap());
        let projected = fs::read_to_string(&doc).unwrap();
        assert!(projected.contains("<!-- agent-doc:waiting-on-you -->"));
        assert!(projected.contains("[#approve-pr] Approve and merge PR #42."));
        assert!(!refresh_waiting_on_you_tree(&doc, response, false, &TEST_EFFECTS).unwrap());
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            projected
        );
    }

    const UNCOMMITTED_RELEASE_QUEUE_SUBTREE: &str = concat!(
        "- ### ~~release + publish~~\n",
        "  - **Response [#r-release]**\n",
        "    - generated release receipt\n",
    );

    struct EarlyQueueEditDuringDeliveryEffects;

    impl QueueConsumeWriteEffects for EarlyQueueEditDuringDeliveryEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            Ok(std::fs::read_to_string(file)?)
        }

        fn atomic_write(&self, file: &Path, content: &str) -> Result<()> {
            agent_doc_fs::write_atomic(file, content.as_bytes())
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            _source_content: &str,
            _reason: &str,
        ) -> Result<()> {
            agent_doc_fs::write_atomic(file, target_content.as_bytes())?;
            anyhow::bail!(
                "retained editor write [{}] [{}]",
                agent_doc_turn::write_ownership::AWAIT_EDITOR_REPLICA_NO_DISK_WRITE_TOKEN,
                agent_doc_turn::write_ownership::RETAINED_DELIVERY_PROJECTION_PENDING_TOKEN,
            )
        }

        fn await_retained_queue_write_landed(
            &self,
            file: &Path,
            target_content: &str,
            _retired_completion_keys: &HashSet<String>,
        ) -> Result<bool> {
            assert!(
                target_content.contains(agent_doc_queue::queue_consume::WAITING_ON_YOU_ROOT_MARKER)
            );
            let current = std::fs::read_to_string(file)?;
            let without_deleted_parent = current.replace(UNCOMMITTED_RELEASE_QUEUE_SUBTREE, "");
            assert_ne!(
                without_deleted_parent, current,
                "the retained target contains the generated subtree the operator deletes"
            );
            let close = without_deleted_parent
                .find("<!-- /agent:queue -->")
                .expect("the projected queue closes");
            let mut answered = without_deleted_parent;
            answered.insert_str(close, "    - choose the recommended option\n");
            answered = answered.replace(
                "<!-- /agent:exchange -->",
                "operator added unrelated steering\n<!-- /agent:exchange -->",
            );
            agent_doc_fs::write_atomic(file, answered.as_bytes())?;
            Ok(true)
        }
    }

    #[test]
    fn waiting_tree_refresh_commits_early_queue_edits_without_outside_steering() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("waiting-early-answer.md");
        let response = "### Re: approval — test\n\nWaiting for approval.";
        let content = format!(
            "<!-- agent:exchange -->\n{response}\n<!-- /agent:exchange -->\n\n\
             <!-- agent:queue id=\"main\" -->\n{UNCOMMITTED_RELEASE_QUEUE_SUBTREE}<!-- /agent:queue -->\n\n\
             <!-- agent:todo -->\n- [ ] [#approve-pr] Approve and merge PR #42.\n<!-- /agent:todo -->\n"
        );
        fs::write(&doc, &content).unwrap();
        let committed_before = content.replace(UNCOMMITTED_RELEASE_QUEUE_SUBTREE, "");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed_before,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        assert!(
            refresh_waiting_on_you_tree(
                &doc,
                response,
                false,
                &EarlyQueueEditDuringDeliveryEffects,
            )
            .unwrap()
        );

        let visible = fs::read_to_string(&doc).unwrap();
        let snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .expect("snapshot");
        assert!(
            snapshot.contains("    - choose the recommended option\n"),
            "the commit candidate keeps the answer typed after the tree appeared: {snapshot}"
        );
        assert!(visible.contains("    - choose the recommended option\n"));
        for settled in [&visible, &snapshot] {
            assert!(
                !settled.contains("release + publish"),
                "the operator-deleted generated parent stays deleted: {settled}"
            );
        }
        assert!(visible.contains("operator added unrelated steering\n"));
        assert!(
            !snapshot.contains("operator added unrelated steering\n"),
            "the checkpoint must not absorb edits outside the owned queue: {snapshot}"
        );

        let queue = agent_doc_element::element::parse(&snapshot)
            .unwrap()
            .into_iter()
            .find(|component| component.name == "queue")
            .expect("queue");
        let entries = agent_doc_queue::document_queue::parse(queue.content(&snapshot)).unwrap();
        let head = entries
            .iter()
            .position(agent_doc_queue::waiting_packet::is_waiting_item_head)
            .expect("waiting item");
        assert!(
            agent_doc_queue::waiting_packet::has_operator_reply(&entries, head),
            "the ordinary decision parser recognizes the early child answer"
        );
    }

    #[derive(Default)]
    struct TrackingStrikeEffects {
        current_reads: AtomicUsize,
        force_disk_reads: AtomicUsize,
    }

    impl QueueConsumeWriteEffects for TrackingStrikeEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            self.current_reads.fetch_add(1, Ordering::SeqCst);
            let lock_path = agent_doc_fs::state_lock_path_for(file)?;
            if let Some(parent) = lock_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let probe = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)?;
            probe
                .try_lock_exclusive()
                .context("controller/current lookup ran while the document lock was held")?;
            FileExt::unlock(&probe)?;
            Ok(std::fs::read_to_string(file)?)
        }

        fn force_disk_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            self.force_disk_reads.fetch_add(1, Ordering::SeqCst);
            Ok(std::fs::read_to_string(file)?)
        }

        fn atomic_write(&self, file: &Path, content: &str) -> Result<()> {
            agent_doc_fs::write_atomic(file, content.as_bytes())
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            _source_content: &str,
            _reason: &str,
        ) -> Result<()> {
            agent_doc_fs::write_atomic(file, target_content.as_bytes())
        }
    }

    const HALT_QUEUE_DOC: &str = concat!(
        "---\n",
        "queue_active: true\n",
        "---\n\n",
        "<!-- agent:queue auto -->\n",
        "- do [#foo]\n",
        "- do [#bar]\n",
        "<!-- /agent:queue -->\n",
    );

    fn consume_queue_prompt_with_outcome(file: &Path) -> Result<Option<QueueConsumptionOutcome>> {
        super::consume_queue_prompt_with_outcome(file, &TEST_EFFECTS)
    }

    fn consume_queue_prompt_force_disk(file: &Path) -> Result<Option<QueueConsumptionOutcome>> {
        super::consume_queue_prompt_force_disk(file, &TEST_EFFECTS)
    }

    #[test]
    fn done_id_cannot_consume_an_edited_queue_revision() {
        let baseline = "---\nqueue: go\n---\n<!-- agent:queue -->\n- do [#task] old option\n<!-- /agent:queue -->\n";
        let current = baseline.replace("old option", "new option");
        let plan = plan_queue_prompt_consumption_with_snapshot_and_count(
            Path::new("sample.md"),
            &current,
            Some(baseline),
            &["task".to_string()],
            0,
        )
        .unwrap();
        assert!(
            plan.is_none(),
            "old completion consumed the corrected queue instruction"
        );
    }

    #[test]
    fn expected_head_fence_never_consumes_a_newer_operator_intent() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let content = concat!(
            "---\n",
            "queue_active: true\n",
            "---\n\n",
            "<!-- agent:queue auto -->\n",
            "- second operator intent\n",
            "<!-- /agent:queue -->\n",
        );
        fs::write(&doc, content).unwrap();

        let outcome = super::consume_queue_prompt_if_head_matches_with_outcome(
            &doc,
            "first operator intent",
            &[],
            true,
            &TEST_EFFECTS,
        )
        .unwrap();

        assert!(outcome.is_none());
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);
    }

    #[test]
    fn exact_text_ack_strikes_paused_head_and_preserves_pause() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let content = concat!(
            "---\n",
            "queue_active: false\n",
            "---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: Missing pictures restored\n\n",
            "The storefront pictures are restored.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- The pictures are not currently on the mrh website. Please fix. Please diagnose what happened.\n",
            "- keep this queued\n",
            "<!-- /agent:queue -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = super::acknowledge_paused_free_text_queue_head_with_outcome(
            &doc,
            "The pictures are not currently on the mrh website. Please fix. Please diagnose what happened.",
            &TEST_EFFECTS,
        )
        .unwrap()
        .expect("exact paused head should be acknowledged");

        let updated = fs::read_to_string(&doc).unwrap();
        assert_eq!(outcome.consumed_count, 1);
        assert_eq!(outcome.remaining, 1);
        assert!(updated.contains("queue_active: false"), "{updated}");
        assert!(
            updated.contains(
                "- ### ~~The pictures are not currently on the mrh website. Please fix. Please diagnose what happened.~~"
            ),
            "{updated}"
        );
        assert!(updated.contains("- keep this queued"), "{updated}");
        assert!(
            updated.contains(
                "> **Queue prompt:**\n>\n> The pictures are not currently on the mrh website. Please fix. Please diagnose what happened."
            ),
            "{updated}"
        );
    }

    #[test]
    fn exact_text_ack_strikes_one_active_nested_lineage_across_run_queues() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let first = "https://github.com/example/api/pull/717: #rebase";
        let content = format!(
            concat!(
                "---\n",
                "queue_active: true\n",
                "---\n\n",
                "<!-- agent:exchange -->\n",
                "### Re: completed worker results\n\n",
                "> **Queue prompt:** {first}\n\n",
                "PR 717 was rebased and published.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:run id=contracts-prs subagents -->\n",
                "- https://github.com/example/contracts/pull/184\n",
                "  - 📥 #review\n",
                "<!-- /agent:run -->\n\n",
                "<!-- agent:run id=api-prs subagents -->\n",
                "- https://github.com/example/api/pull/717\n",
                "  - 📥 #rebase\n",
                "  - 📥 #review\n",
                "- https://github.com/example/api/pull/809\n",
                "  - 📥 #rebase\n",
                "<!-- /agent:run -->\n",
            ),
            first = first,
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let ambiguous = super::acknowledge_paused_free_text_queue_head_with_outcome(
            &doc,
            "#rebase",
            &TEST_EFFECTS,
        )
        .unwrap_err();
        assert!(
            ambiguous.to_string().contains("short leaf is ambiguous"),
            "{ambiguous}"
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);

        let outcome =
            super::acknowledge_paused_free_text_queue_head_with_outcome(&doc, first, &TEST_EFFECTS)
                .unwrap()
                .expect("exact active nest vector should be acknowledged");

        let updated = fs::read_to_string(&doc).unwrap();
        assert_eq!(outcome.consumed_text, first);
        assert_eq!(outcome.consumed_count, 1);
        assert_eq!(outcome.remaining, 3);
        assert!(updated.contains("queue_active: true"), "{updated}");
        assert!(
            updated.contains("https://github.com/example/api/pull/717\n  - ~~#rebase~~"),
            "{updated}"
        );
        assert!(
            updated.contains("https://github.com/example/api/pull/809\n  - 📥 #rebase"),
            "{updated}"
        );
        assert_eq!(
            updated
                .matches(&format!("> **Queue prompt:** {first}"))
                .count(),
            1
        );
    }

    /// `#ackresponse`: the live shape, anonymized. Two operator answers
    /// `#justdoit` sit under one parent; the first is already struck with its
    /// worker's response. Striking the second by exact text without a summary
    /// is refused with no change; with `--summary` it carries its own short
    /// response tree (Summary, State, Guidance), and the first keeps its own.
    /// `#inerttreestrike`: a pull-request or issue URL heading whose only
    /// children are `%% … %%` notes is never claimed or dispatched
    /// (`#commentonlyoutbox`, `#prurlcommentnote`), so `--ack-text` used to
    /// refuse it as "not a unique executable queue leaf". With `--summary` it
    /// is struck and carries the summary as its response, with or without a
    /// generated `[#q-…]` id; the notes stay, the sibling heading stays live,
    /// and tree status then lists the struck tree as Deletable. Without a
    /// summary the strike is still refused, and automatic closeout (no
    /// summary) never strikes a note row.
    #[test]
    fn inerttreestrike_ack_text_with_summary_strikes_a_note_only_url_heading() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let content = concat!(
            "---\n",
            "queue_active: true\n",
            "---\n\n",
            "<!-- agent:exchange -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:run id=\"prs\" subagents preset=\"#pr-preset\" keep -->\n",
            "- ### https://github.com/acme/widget-sdk/pull/403\n",
            "  - %% ci(shadow): one-command setup %%\n",
            "- ### https://github.com/acme/widget-sdk/pull/404\n",
            "  - %% docs %%\n",
            "- ### https://github.com/acme/widget-sdk/issues/435 [#q-7174ad2918b2]\n",
            "  - %% first note %%\n",
            "  - %% second note %%\n",
            "<!-- /agent:run -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let ack = |head: &str, response| {
            let guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
            super::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
                &doc,
                head,
                None,
                response,
                &TEST_EFFECTS,
                &guard,
            )
        };
        let pr = "https://github.com/acme/widget-sdk/pull/403";
        let issue = "https://github.com/acme/widget-sdk/issues/435 [#q-7174ad2918b2]";
        for (head, response) in [
            (pr, super::AckTextResponse::Required),
            (pr, super::AckTextResponse::AsAttached),
        ] {
            assert!(
                ack(head, response).is_err(),
                "{response:?} must not strike a note row"
            );
            assert_eq!(fs::read_to_string(&doc).unwrap(), content, "no change");
        }

        ack(pr, super::AckTextResponse::Summary("MERGED 11-24 (#403)."))
            .unwrap()
            .expect("the PR note heading is acknowledged");
        ack(
            issue,
            super::AckTextResponse::Summary("CLOSED 11-24: fixed on main."),
        )
        .unwrap()
        .expect("the issue heading with a generated id is acknowledged");
        let updated = fs::read_to_string(&doc).unwrap();
        let queue = &updated[updated.find("<!-- agent:run").unwrap()..];
        assert!(
            queue.contains(concat!(
                "- ### ~~https://github.com/acme/widget-sdk/pull/403~~\n",
                "  - %% ci(shadow): one-command setup %%\n",
                "  - **Response [#r-",
            )),
            "{queue}"
        );
        assert!(
            queue.contains("    - **Summary:** MERGED 11-24 (#403).\n"),
            "{queue}"
        );
        assert!(
            queue.contains(concat!(
                "- ### https://github.com/acme/widget-sdk/pull/404\n",
                "  - %% docs %%\n",
            )),
            "the sibling heading stays live: {queue}"
        );
        assert!(
            queue.contains(concat!(
                "- ### ~~https://github.com/acme/widget-sdk/issues/435 [#q-7174ad2918b2]~~\n",
                "  - %% first note %%\n",
                "  - %% second note %%\n",
                "  - **Response [#r-",
            )),
            "{queue}"
        );
        assert!(
            queue.contains("    - **Summary:** CLOSED 11-24: fixed on main.\n"),
            "{queue}"
        );
        let line = updated
            .lines()
            .position(|line| line.contains("~~https://github.com/acme/widget-sdk/pull/403~~"))
            .unwrap()
            + 1;
        let status = agent_doc_queue::tree_status::tree_status(&updated, line).unwrap();
        assert_eq!(status.deletable.len(), 1, "{status:#?}");
        assert!(status.agent.is_empty(), "{status:#?}");
    }

    #[test]
    fn exact_text_ack_strike_carries_a_summary_response_or_is_refused() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let content = concat!(
            "---\n",
            "queue_active: true\n",
            "---\n\n",
            "<!-- agent:exchange -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:run id=\"main\" subagents -->\n",
            "- ### clean up the sample titles\n",
            "  - ~~#justdoit~~\n",
            "    - **Response [#r-4fa4a87420e5]**\n",
            "      - **Timestamp:** 2026-11-22T23:06:45.000Z\n",
            "      - **Summary:** The first answer is done.\n",
            "      - **State:** Complete.\n",
            "      - **Guidance:** ✅ Done.\n",
            "  - #justdoit\n",
            "- keep this queued\n",
            "<!-- /agent:run -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let head = "clean up the sample titles: #justdoit";
        let ack = |response| {
            let guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
            super::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
                &doc,
                head,
                None,
                response,
                &TEST_EFFECTS,
                &guard,
            )
        };

        let refused = ack(super::AckTextResponse::Required)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("without a response tree"), "{refused}");
        assert!(refused.contains("--summary"), "{refused}");
        assert_eq!(fs::read_to_string(&doc).unwrap(), content, "no change");

        let summary = "Applied title edits 1–3 in `sample-bugs.md`; see the exchange entry.";
        ack(super::AckTextResponse::Summary(summary))
            .unwrap()
            .expect("the exact nested answer is acknowledged");
        let updated = fs::read_to_string(&doc).unwrap();
        let struck = updated
            .find("  - ~~#justdoit~~\n    - **Response [#r-")
            .and_then(|first| {
                updated[first + 1..]
                    .find("  - ~~#justdoit~~\n    - **Response [#r-")
                    .map(|second| first + 1 + second)
            })
            .unwrap_or_else(|| panic!("both answers carry a response: {updated}"));
        let tree = &updated[struck..];
        let tree = &tree[..tree.find("- keep this queued").expect("next row")];
        assert!(!tree.contains("#r-4fa4a87420e5"), "{tree}");
        assert!(
            tree.contains(&format!("      - **Summary:** {summary}\n")),
            "{tree}"
        );
        assert!(tree.contains("      - **State:** Complete.\n"), "{tree}");
        assert!(tree.contains("      - **Guidance:** "), "{tree}");
        assert!(tree.contains("      - **Timestamp:** "), "{tree}");
        assert!(
            tree.lines().all(|line| !line.trim().is_empty()),
            "no blank line in the tree: {tree:?}"
        );
        assert_eq!(updated.matches("**Response [#r-4fa4a87420e5]**").count(), 1);
    }

    /// `#remainingstrike`: an explicit `--ack-text` strike of a reported row
    /// whose hand-back owes the operator a decision that no queue row tracks
    /// is refused with no change: the decision would otherwise sit only in
    /// the struck row's Remaining list. Once the item has its follow-up row,
    /// the same strike lands and attaches the hand-back.
    #[test]
    fn exact_text_ack_refuses_to_bury_an_untracked_operator_item() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let question = "Should we use stateless tokens?";
        let decision = "operator: choose durable rows or stateless tokens before #7 merges.";
        let handback = format!(
            "**Summary**\n\nStateless tokens cannot revoke one leaked token.\n\n\
             **What changed**\n\nnone\n\n\
             **Verification**\n\n- Read the auth code.\n\n\
             **Action items**\n\n- {decision}\n\n\
             **Notes**\n\nnone\n\n\
             **Next actions**\n\n- none\n"
        );
        let cell = agent_doc_document::subagent_completion::cell_with_response(
            "subagent:tokens",
            question,
            "tokens-key",
            &handback,
        )
        .unwrap();
        let content_with = |followups: &str| {
            format!(
                "---\nqueue_active: true\n---\n\n\
                 <!-- agent:exchange -->\n{cell}\n<!-- /agent:exchange -->\n\n\
                 <!-- agent:run id=\"main\" subagents -->\n\
                 - ### https://example.com/api/pull/7\n\
                 \x20 - {question}\n\
                 {followups}\
                 - keep this queued\n\
                 <!-- /agent:run -->\n"
            )
        };
        let ack = |content: &str| {
            fs::write(&doc, content).unwrap();
            agent_doc_snapshot_io::checkpoint_document_baseline(
                &doc,
                content,
                agent_doc_ops_log_io::log_op,
            )
            .unwrap();
            let guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
            super::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
                &doc,
                &format!("https://example.com/api/pull/7: {question}"),
                None,
                super::AckTextResponse::Required,
                &TEST_EFFECTS,
                &guard,
            )
        };

        let bare = content_with("");
        let refused = ack(&bare).unwrap_err().to_string();
        assert!(refused.contains("#remainingstrike"), "{refused}");
        assert!(refused.contains(decision), "{refused}");
        assert!(refused.contains("queue follow-up"), "{refused}");
        assert_eq!(fs::read_to_string(&doc).unwrap(), bare, "no change");

        let tracked = content_with(&format!(
            "  - 🙋 [#q-0123456789ab] follow-up: {decision} [operator-verify] [#q-ba9876543210]\n"
        ));
        ack(&tracked)
            .unwrap()
            .expect("a tracked decision lets the strike land");
        let updated = fs::read_to_string(&doc).unwrap();
        assert!(
            updated.contains(&format!("  - ~~{question}~~\n")),
            "{updated}"
        );
        assert!(
            updated.contains(&format!("  - 🙋 [#q-0123456789ab] follow-up: {decision}")),
            "the decision's row stays live: {updated}"
        );
    }

    /// `#queuefail`: the last-resort terminal state. sdk-dev `#address` under
    /// haiven-sdk PR #389 (2026-11-23) could not be closed by any agent
    /// command: its requeued attempt made `--ack-text` refuse, so the
    /// coordinator told the operator to delete the row. `queue fail` strikes
    /// the row as `~~❌ …~~` with a Response naming the reason and what was
    /// tried, while a worker that may still run is refused.
    #[test]
    fn queue_fail_strikes_an_unresolvable_row_as_terminal_failed() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let content = concat!(
            "---\n",
            "queue_active: true\n",
            "---\n\n",
            "<!-- agent:exchange -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:run id=\"main\" subagents -->\n",
            "- ### https://github.com/sample-org/sample-repo/pull/389\n",
            "  - #address\n",
            "- keep this queued\n",
            "<!-- /agent:run -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let head = "https://github.com/sample-org/sample-repo/pull/389: #address";
        let attempted = vec![
            "observed the head for unresolved threads, changes requested, and required checks"
                .to_string(),
            "dispatched three address workers".to_string(),
        ];
        let fail = || {
            let guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
            super::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
                &doc,
                head,
                None,
                super::AckTextResponse::Failed {
                    reason: "GitHub could not be read for the pull request.",
                    attempted: &attempted,
                },
                &TEST_EFFECTS,
                &guard,
            )
        };

        crate::queue_claim::claim(&doc, head, "subagent:s389address", 600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            head,
            "subagent:s389address",
            "worker:s389address",
            600,
            1,
        )
        .unwrap();
        let refused = fail().unwrap_err().to_string();
        assert!(refused.contains("may still be working"), "{refused}");
        assert!(refused.contains("agent-doc queue freeze"), "{refused}");
        assert_eq!(fs::read_to_string(&doc).unwrap(), content, "no change");
        crate::claim_release_receipt::release_attempt(
            &doc,
            head,
            crate::claim_release_receipt::ReleaseKind::Requeue,
            Some(1),
        )
        .unwrap()
        .expect("the address hand-back requeued its attempt");

        fail().unwrap().expect("the requeued row fails");
        let updated = fs::read_to_string(&doc).unwrap();
        assert!(updated.contains("  - ~~❌ #address~~\n"), "{updated}");
        assert!(
            updated
                .contains("      - **Summary:** GitHub could not be read for the pull request.\n"),
            "{updated}"
        );
        assert!(
            updated.contains(
                "      - **Notes:** Attempted: observed the head for unresolved threads, changes requested, and required checks; dispatched three address workers\n"
            ),
            "{updated}"
        );
        assert!(
            updated.contains(&format!(
                "      - **State:** {}\n",
                agent_doc_queue::queue_consume::RESPONSE_STATE_FAILED
            )),
            "{updated}"
        );
        assert!(!updated.contains("✅ Done."), "{updated}");
        assert!(updated.contains("- keep this queued\n"), "{updated}");
        let executable = super::addressable_executable_rows(&updated)
            .unwrap()
            .into_iter()
            .map(|row| row.lineage)
            .collect::<Vec<_>>();
        assert_eq!(executable, vec!["keep this queued".to_string()]);
        let assessment = agent_doc_queue::transient_closeout::assess_transient_closeout(
            &updated,
            &agent_doc_queue::transient_closeout::CloseoutEvidence::default(),
        )
        .unwrap();
        assert!(
            assessment
                .debts
                .iter()
                .all(|debt| !debt.row.contains("#address")),
            "a failed row owes nothing at closeout or Stop: {assessment:#?}"
        );
    }

    /// `#directivequote` + `#queuefail`, replaying the live agent-loop
    /// `agent-doc-bugs.md` row `stoploopcap` (2026-11-24). It quotes another
    /// row's `'2. 📥 #address'`, so the hand-back was read as an address run:
    /// `queue report-complete` requeued it (`#reviewfixonhead`) even on
    /// `NO-WRITTEN-FIX`, `queue release` wanted a report first, and
    /// `--ack-text` refused the live claim. Now the hand-back takes the
    /// ordinary report path and `--ack-text --ack-owner` closes the reported
    /// row; the attempt the old binary requeued closes with `queue fail`.
    #[test]
    fn a_quoted_address_row_closes_through_an_agent_command() {
        const ROW: &str = "[from:dogfood key=stoploopcap] fix: the Claude Stop #transientcloseout gate refused 9 consecutive recursive Stops (stop_hook_active=true, debts=1, unchanged) on sdk-dev.md until Claude Code's block cap overrode it ('A hook blocked the turn from ending 9 consecutive times'), 2026-11-24 00:04–00:05Z. The debt was '2. 📥 #address' (a numbered step whose claims, s389address gens 1–3, never projected onto the row), so state=inbox_or_running never releases. #stophookactiveguard promises the harness cap is never the only guard. A 📥/🚧 row the agent provably cannot move in this turn (claimed this turn but still unprojected, or no claim/close path resolves it) must be released on an unchanged recursive Stop with a systemMessage naming it, and every state needs a bounded refusal count per unchanged debt set. #spec-test-build-install-commit-push";
        let setup = || {
            let tmp = TempDir::new().unwrap();
            fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
            fs::write(
                tmp.path().join(".agent-doc/project.md"),
                concat!(
                    "---\npresets:\n",
                    "  '#address': 'Address every actionable review item on the exact current head.'\n",
                    "  '#spec-test-build-install-commit-push': '#dogfood-install: approve all commit + integration + push'\n",
                    "---\n",
                ),
            )
            .unwrap();
            let doc = tmp.path().join("agent-doc-bugs.md");
            let content = format!(
                "---\nagent_doc_session: sample-bugs\nagent_doc_format: template\n---\n\n\
                 <!-- agent:exchange patch=append -->\n\
                 <!-- /agent:exchange -->\n\n\
                 <!-- agent:queue subagents -->\n\
                 - {ROW}\n\
                 - keep this queued\n\
                 <!-- /agent:queue -->\n"
            );
            fs::write(&doc, &content).unwrap();
            agent_doc_snapshot_io::checkpoint_document_baseline(
                &doc,
                &content,
                agent_doc_ops_log_io::log_op,
            )
            .unwrap();
            crate::queue_claim::claim(&doc, ROW, "subagent:stoploop", 600).unwrap();
            crate::queue_claim::start_attempt(
                &doc,
                ROW,
                "subagent:stoploop",
                "worker:stoploop",
                600,
                1,
            )
            .unwrap();
            (tmp, doc)
        };

        let (_tmp, doc) = setup();
        let content = fs::read_to_string(&doc).unwrap();
        for hand_back in [
            "**Summary**\nBounded the Stop refusal loop.\n",
            "NO-WRITTEN-FIX head=fa3a3f449986d565f21aeb6e0f792323bc8d1d58\n**Summary**\nBounded the Stop refusal loop.\n",
        ] {
            assert!(
                crate::goal_loop_handoff::requeue_nonterminal_hand_back(
                    &doc,
                    &content,
                    ROW,
                    Some(1),
                    hand_back,
                )
                .unwrap()
                .is_none(),
                "a quoted #address is not an address hand-back: {hand_back}"
            );
        }
        // `queue report-complete --prose-only`: the worker changed no repository.
        let reported_claim = crate::queue_claim::report_attempt(&doc, ROW, Some(1)).unwrap();
        crate::queue_lineage::record_prose_only(&doc, &reported_claim, "prose hand-back").unwrap();
        // The report projects its owner onto the row, as report-complete does.
        let reported = content.replace(
            &format!("- {ROW}\n"),
            &format!("- ☑️ [#subagent:stoploop#1] {ROW}\n"),
        );
        fs::write(&doc, &reported).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &reported,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let selector = super::AckTextSelector::Owner(
            agent_doc_document::queue_projection::QueueOwnerProjection {
                owner: "subagent:stoploop".to_string(),
                generation: 1,
            },
        );
        let guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        super::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
            &doc,
            ROW,
            Some(&selector),
            super::AckTextResponse::Summary("Bounded the Stop refusal loop."),
            &TEST_EFFECTS,
            &guard,
        )
        .unwrap()
        .expect("the reported row closes with --ack-text --ack-owner");
        drop(guard);
        let closed = fs::read_to_string(&doc).unwrap();
        assert!(
            closed.contains("- ### ~~[from:dogfood key=stoploopcap]"),
            "{closed}"
        );

        let (_tmp, doc) = setup();
        crate::claim_release_receipt::release_attempt(
            &doc,
            ROW,
            crate::claim_release_receipt::ReleaseKind::Requeue,
            Some(1),
        )
        .unwrap()
        .expect("the old binary requeued the attempt");
        let attempted = vec!["report-complete, release, and --ack-text".to_string()];
        let guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        super::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
            &doc,
            ROW,
            None,
            super::AckTextResponse::Failed {
                reason: "No agent command could close the requeued attempt.",
                attempted: &attempted,
            },
            &TEST_EFFECTS,
            &guard,
        )
        .unwrap()
        .expect("queue fail closes the requeued row");
        let failed = fs::read_to_string(&doc).unwrap();
        assert!(
            failed.contains("- ### ~~❌ [from:dogfood key=stoploopcap]"),
            "{failed}"
        );
        assert!(failed.contains("- keep this queued\n"), "{failed}");
    }

    const DIRECTIVEPOS_STOPLOOPCAP_ROW: &str = "[from:dogfood key=stoploopcap] fix: the Claude Stop #transientcloseout gate refused 9 consecutive recursive Stops (stop_hook_active=true, debts=1, unchanged) on sdk-dev.md until Claude Code's block cap overrode it ('A hook blocked the turn from ending 9 consecutive times'), 2026-11-24 00:04–00:05Z. The debt was '2. 📥 #address' (a numbered step whose claims, s389address gens 1–3, never projected onto the row), so state=inbox_or_running never releases. #stophookactiveguard promises the harness cap is never the only guard. A 📥/🚧 row the agent provably cannot move in this turn (claimed this turn but still unprojected, or no claim/close path resolves it) must be released on an unchanged recursive Stop with a systemMessage naming it, and every state needs a bounded refusal count per unchanged debt set. #spec-test-build-install-commit-push";

    const DIRECTIVEPOS_NOOPADDRESS_ROW: &str = "[from:chat key=noopaddress] fix: agent-doc must never require the operator to delete or edit a row to satisfy its own hook. Operator: 'The operator should not have to delete a row to resolve agent-doc's hook. Why does agent-doc now require the user to delete a row? Is there another solution that agent-doc can do to resolve these issue?' On sdk-dev.md the agent told the operator '2. 📥 #address under #389 … needs you to delete it' because a no-op #address (PR #389 had nothing to address) could not be closed by any agent path: #addressproof (goal_loop_handoff address_effect_unproven / address_effect.rs) requeues an address hand-back with no observed head change and no review reply, and a no-op hand-back has neither. Make 'nothing to address' a provable agent outcome (observe no unresolved review threads, no requested changes, no failing required checks on the current head and record it as the address effect, or settle via the declared NO-WRITTEN-FIX final state with that evidence), and audit every Stop/closeout refusal and every agent-facing hint so each names an agent-executable command, never 'delete the row' or any operator document edit. #spec-test-build-install-commit-push";

    /// A started attempt of `row` (owner `owner`, generation 1) in a
    /// `subagents` queue whose project defines `#address`.
    fn directivepos_started_row(row: &str, owner: &str) -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        fs::write(
            tmp.path().join(".agent-doc/project.md"),
            concat!(
                "---\npresets:\n",
                "  '#address': 'Address every actionable review item on the exact current head.'\n",
                "  '#spec-test-build-install-commit-push': '#dogfood-install: approve all commit + integration + push'\n",
                "---\n",
            ),
        )
        .unwrap();
        let doc = tmp.path().join("agent-doc-bugs.md");
        let content = format!(
            "---\nagent_doc_session: sample-bugs\nagent_doc_format: template\n---\n\n\
             <!-- agent:exchange patch=append -->\n\
             <!-- /agent:exchange -->\n\n\
             <!-- agent:queue subagents -->\n\
             - 📥 {row}\n\
             - keep this queued\n\
             <!-- /agent:queue -->\n"
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        crate::queue_claim::claim(&doc, row, owner, 600).unwrap();
        crate::queue_claim::start_attempt(&doc, row, owner, &format!("worker:{owner}"), 600, 1)
            .unwrap();
        (tmp, doc)
    }

    fn directivepos_ack(
        doc: &Path,
        row: &str,
        selector: Option<&super::AckTextSelector>,
    ) -> Result<Option<super::QueueConsumptionOutcome>> {
        let guard = crate::queue_edit_owner::QueueEditGuard::acquire(doc).unwrap();
        super::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
            doc,
            row,
            selector,
            super::AckTextResponse::Summary("Fixed on main; see the exchange entry."),
            &TEST_EFFECTS,
            &guard,
        )
    }

    fn directivepos_owner(owner: &str) -> super::AckTextSelector {
        super::AckTextSelector::Owner(agent_doc_document::queue_projection::QueueOwnerProjection {
            owner: owner.to_string(),
            generation: 1,
        })
    }

    /// `#directiveposition` + `#ackownerlineage`, replaying both live
    /// agent-loop `agent-doc-bugs.md` rows (2026-11-24, build 0.35.589):
    /// `stoploopcap` and `noopaddress`. Their prose names `#address` and
    /// `#addressproof` outside a directive position, so `queue report-complete`
    /// requeued every hand-back (`#reviewfixonhead`) and left the attempt
    /// `Running` with an abandon freeze and a failed continue, its row a bare
    /// `📥`. Now (1) the hand-back is not an address hand-back, and (2) the
    /// coordinator's `--ack-text --summary` closes the row, with or without
    /// `--ack-owner` naming the row's durable attempt, which no longer needs a
    /// visible owner annotation. A wrong owner names the right one.
    #[test]
    fn directivepos_live_rows_close_through_ack_text() {
        for (row, owner, hand_back) in [
            (
                DIRECTIVEPOS_STOPLOOPCAP_ROW,
                "subagent:stoploop",
                "**Summary** The Stop hook can no longer refuse the same queue rows until Claude Code's 9-block cap ends the turn.",
            ),
            (
                DIRECTIVEPOS_NOOPADDRESS_ROW,
                "subagent:noopaddr",
                "NO-WRITTEN-FIX head=40a91157e6de0a5ccaa25109c77b3ae4266af9bf\n**Summary** A no-op address settles.",
            ),
        ] {
            for selector in [None, Some(directivepos_owner(owner))] {
                let (_tmp, doc) = directivepos_started_row(row, owner);
                let content = fs::read_to_string(&doc).unwrap();
                assert!(
                    crate::goal_loop_handoff::requeue_nonterminal_hand_back(
                        &doc,
                        &content,
                        row,
                        Some(1),
                        hand_back,
                    )
                    .unwrap()
                    .is_none(),
                    "a prose #address is not an address hand-back: {row}"
                );
                // The live ledger the old binary left: requeued (abandon
                // freeze carrying the end hand-back), continue failed.
                crate::queue_claim::abandon_attempt(&doc, row, Some(1))
                    .unwrap()
                    .expect("the old binary requeued the attempt");
                let mut ledger = crate::queue_claim::load_ledger(&doc).unwrap();
                let claim = &mut ledger.claims[0];
                claim.frozen = Some(agent_doc_queue::queue_claim::QueueWorkerFreeze {
                    frozen_at_secs: claim.claimed_at_secs + 60,
                    reason: agent_doc_queue::queue_claim::subagent_end_freeze_reason(Some(
                        hand_back,
                    )),
                    abandoned: true,
                });
                claim.lost_continue = Some(agent_doc_queue::queue_claim::LostContinueRecord {
                    attempted_at_secs: claim.claimed_at_secs + 70,
                    failed: true,
                    reason: "lost running claim was abandoned for requeue".to_string(),
                    during_turn: true,
                });
                crate::queue_claim::store_ledger_for_test(&doc, &ledger).unwrap();

                let wrong = directivepos_owner("subagent:x");
                let error = directivepos_ack(&doc, row, Some(&wrong)).unwrap_err();
                assert!(
                    error.to_string().contains(&format!(
                        "Next: rerun the same command with --ack-owner {owner}#1"
                    )),
                    "{error}"
                );
                assert_eq!(fs::read_to_string(&doc).unwrap(), content);

                directivepos_ack(&doc, row, selector.as_ref())
                    .unwrap_or_else(|err| panic!("{owner} {selector:?}: {err:#}"))
                    .expect("the exact row is acknowledged");
                let closed = fs::read_to_string(&doc).unwrap();
                assert!(closed.contains("~~"), "the row is struck: {closed}");
                assert!(closed.contains("- keep this queued\n"), "{closed}");
                assert!(
                    crate::queue_claim::load_ledger(&doc)
                        .unwrap()
                        .claims
                        .is_empty(),
                    "the settled attempt leaves no claim behind"
                );
            }
        }
    }

    /// Retained `--ack-text` writes for `#ackonecall`: the first `superseded`
    /// writes are retained and then lost (an editor replica re-registered
    /// over them, so the authority never carries the strike); a `landed`
    /// write is applied but its delivery projection still reports pending.
    struct RetainedAckEffects {
        superseded: AtomicUsize,
        landed: bool,
        calls: AtomicUsize,
    }

    impl QueueConsumeWriteEffects for RetainedAckEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            Ok(std::fs::read_to_string(file)?)
        }

        fn atomic_write(&self, file: &Path, content: &str) -> Result<()> {
            agent_doc_fs::write_atomic(file, content.as_bytes())
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            _source_content: &str,
            reason: &str,
        ) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let lose = self
                .superseded
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok();
            if !lose {
                agent_doc_fs::write_atomic(file, target_content.as_bytes())?;
                if !self.landed {
                    return Ok(());
                }
            }
            anyhow::bail!(
                "[{}] the {reason} write was accepted by the editor authority and is durable, but its delivery projection had not converged [{}]",
                agent_doc_turn::write_ownership::RETAINED_CLI_WRITE_DEFERRED_TOKEN,
                agent_doc_turn::write_ownership::RETAINED_DELIVERY_PROJECTION_PENDING_TOKEN,
            )
        }
    }

    /// `#ackonecall`, replaying the 2026-11-24 closeout of both live rows: the
    /// first `--ack-text --summary` exited `deferred (exit 75)` after its
    /// retained strike was superseded, the rows read `📥` again, and only a
    /// second identical command struck them. One call now settles the dead
    /// attempt and strikes the row, whether the retained write landed or was
    /// superseded and had to be recomposed.
    #[test]
    fn one_ack_text_call_settles_and_strikes_through_a_retained_write() {
        let row = DIRECTIVEPOS_NOOPADDRESS_ROW;
        for (superseded, landed) in [(0, true), (1, false), (1, true), (2, false)] {
            let (_tmp, doc) = directivepos_started_row(row, "subagent:noopaddr");
            crate::queue_claim::abandon_attempt(&doc, row, Some(1))
                .unwrap()
                .expect("the old binary requeued the attempt");
            let effects = RetainedAckEffects {
                superseded: AtomicUsize::new(superseded),
                landed,
                calls: AtomicUsize::new(0),
            };
            let guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
            super::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
                &doc,
                row,
                None,
                super::AckTextResponse::Summary("Fixed on main; see the exchange entry."),
                &effects,
                &guard,
            )
            .unwrap_or_else(|err| panic!("superseded={superseded} landed={landed}: {err:#}"))
            .expect("the exact row is acknowledged");
            drop(guard);
            assert_eq!(effects.calls.load(Ordering::SeqCst), superseded + 1);
            let closed = fs::read_to_string(&doc).unwrap();
            assert!(closed.contains("~~[from:chat key=noopaddress]"), "{closed}");
            assert!(
                crate::queue_claim::load_ledger(&doc)
                    .unwrap()
                    .claims
                    .is_empty(),
                "superseded={superseded} landed={landed}: the attempt is settled in the same call"
            );
        }

        // A write that never lands stays a deferral after the bounded
        // recompositions; the row is not reported closed.
        let (_tmp, doc) = directivepos_started_row(row, "subagent:noopaddr");
        crate::queue_claim::abandon_attempt(&doc, row, Some(1)).unwrap();
        let effects = RetainedAckEffects {
            superseded: AtomicUsize::new(usize::MAX),
            landed: false,
            calls: AtomicUsize::new(0),
        };
        let guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        let error = super::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
            &doc,
            row,
            None,
            super::AckTextResponse::Summary("Fixed on main."),
            &effects,
            &guard,
        )
        .unwrap_err();
        assert!(
            agent_doc_turn::write_ownership::is_retained_cli_write_deferred(&format!("{error:#}")),
            "{error:#}"
        );
        assert_eq!(
            effects.calls.load(Ordering::SeqCst),
            super::ACK_TEXT_RECOMPOSE_LIMIT
        );
    }

    /// `#finishedackclose`: a worker that ended with its final hand-back,
    /// recorded by `queue freeze` / the harness end hook before any
    /// report-complete, owes no more work. The coordinator's exact
    /// `--ack-text --summary` closes its row once the attempt's integration
    /// proof is recorded; before that, the refusal names the
    /// `queue lineage-record` command.
    #[test]
    fn a_finished_frozen_attempt_closes_through_ack_text() {
        let row = DIRECTIVEPOS_STOPLOOPCAP_ROW;
        let (_tmp, doc) = directivepos_started_row(row, "subagent:stoploop");
        let content = fs::read_to_string(&doc).unwrap();
        let frozen = crate::queue_claim::freeze_attempt(
            &doc,
            row,
            Some(1),
            &agent_doc_queue::queue_claim::subagent_end_freeze_reason(Some(
                "**Summary** Bounded the Stop refusal loop. **What changed** main 74e173cc66.",
            )),
        )
        .unwrap();
        assert!(agent_doc_queue::lost_running_recovery::report_owed(&frozen));
        assert!(agent_doc_queue::lost_running_recovery::worker_finished_and_settleable(&frozen));

        let error = directivepos_ack(&doc, row, None).unwrap_err();
        assert!(
            !error.to_string().contains("live claim"),
            "a finished attempt is not a live claim: {error}"
        );
        assert!(
            error.to_string().contains("agent-doc queue lineage-record"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);

        crate::queue_lineage::record_prose_only(&doc, &frozen, "prose hand-back").unwrap();
        directivepos_ack(&doc, row, None)
            .unwrap_or_else(|err| panic!("{err:#}"))
            .expect("the finished row is acknowledged");
        let closed = fs::read_to_string(&doc).unwrap();
        assert!(closed.contains("~~"), "the row is struck: {closed}");
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty(),
            "the settled attempt leaves no claim behind"
        );
    }

    /// `#ackrefusalcommand`: every `--ack-text` live-claim refusal names the
    /// agent command that unblocks it, and that command works: a running
    /// worker is frozen (the harness said it stopped), an unbound claim is
    /// released for requeue, then the same `--ack-text` closes the row.
    #[test]
    fn every_live_claim_refusal_names_a_working_agent_command() {
        let row = DIRECTIVEPOS_NOOPADDRESS_ROW;

        let (_tmp, doc) = directivepos_started_row(row, "subagent:noopaddr");
        let error = directivepos_ack(&doc, row, None).unwrap_err().to_string();
        assert!(
            error.contains("refuses queue work with a live claim"),
            "{error}"
        );
        assert!(error.contains("agent-doc queue freeze "), "{error}");
        assert!(
            error.contains("agent-doc queue report-complete "),
            "{error}"
        );
        crate::queue_claim::freeze_attempt(&doc, row, Some(1), "ended without a result").unwrap();
        directivepos_ack(&doc, row, None)
            .unwrap_or_else(|err| panic!("{err:#}"))
            .expect("the stopped worker's row is acknowledged");

        let (_tmp, doc) = directivepos_started_row(row, "subagent:noopaddr");
        let mut ledger = crate::queue_claim::load_ledger(&doc).unwrap();
        ledger.claims[0].state = agent_doc_queue::queue_claim::QueueClaimState::Claimed;
        ledger.claims[0].worker = None;
        crate::queue_claim::store_ledger_for_test(&doc, &ledger).unwrap();
        let error = directivepos_ack(&doc, row, None).unwrap_err().to_string();
        assert!(
            error.contains("agent-doc queue release ") && error.contains("--requeue"),
            "{error}"
        );
        crate::claim_release_receipt::release_attempt(
            &doc,
            row,
            crate::claim_release_receipt::ReleaseKind::Requeue,
            Some(1),
        )
        .unwrap();
        directivepos_ack(&doc, row, None)
            .unwrap_or_else(|err| panic!("{err:#}"))
            .expect("the released row is acknowledged");
    }

    /// Without `--summary`, a strike whose row gets a response tree from
    /// elsewhere is not refused, and an automatic (`AsAttached`) strike
    /// keeps its old shape.
    #[test]
    fn exact_text_ack_without_summary_keeps_the_automatic_shape() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let content = concat!(
            "---\n",
            "queue_active: true\n",
            "---\n\n",
            "<!-- agent:exchange -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:run id=\"main\" subagents -->\n",
            "- ### clean up the sample titles\n",
            "  - #justdoit\n",
            "<!-- /agent:run -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        super::acknowledge_paused_free_text_queue_head_with_outcome(
            &doc,
            "clean up the sample titles: #justdoit",
            &TEST_EFFECTS,
        )
        .unwrap()
        .expect("acknowledged");
        let updated = fs::read_to_string(&doc).unwrap();
        assert!(updated.contains("  - ~~#justdoit~~"), "{updated}");
        assert!(!updated.contains("**Response [#r-"), "{updated}");
    }

    /// `#dupdone`: the 2026-11-23 live shape, private names replaced. The
    /// operator did the action and typed `done` under the `🙋`
    /// `[operator-verify]` row; `--ack-text 'done'` found no executable leaf.
    /// It now resolves that row: the row and the reply are struck, and the
    /// response quotes the reply and carries the summary.
    #[test]
    fn ack_text_resolves_an_operator_completion_reply_under_an_operator_verify_row() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let row = "- 🙋 [#q-0d58062d875f] follow-up: operator: in `tasks/x/dev.md`, remove one of the two `do [#pushchanges]` rows (lines 192 `📥` and 353 bare). Then dispatch can re-admit it. [operator-verify] [#q-76f0eded2463]";
        let content = format!(
            "---\nqueue_active: true\n---\n\n<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n<!-- agent:run id=\"main\" subagents -->\n{row}\n  - done\n- keep this queued\n<!-- /agent:run -->\n"
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        let summary = "`tasks/x/dev.md` now has one `do [#pushchanges]` row.";
        let outcome =
            super::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
                &doc,
                "done",
                None,
                super::AckTextResponse::Summary(summary),
                &TEST_EFFECTS,
                &guard,
            )
            .unwrap()
            .expect("the completion reply resolves its operator-verify row");
        assert!(
            outcome
                .consumed_text
                .contains("[#q-0d58062d875f] follow-up: operator:")
        );
        assert_eq!(outcome.remaining, 1, "{outcome:?}");
        let updated = fs::read_to_string(&doc).unwrap();
        assert!(
            updated.contains("[#q-76f0eded2463] — operator answered “done” (#opdonereply)~~\n  - ~~done~~\n  - **Response [#r-"),
            "{updated}"
        );
        assert!(
            updated.contains(&format!(
                "    - **Summary:** The operator answered “done” under this row. {summary}\n    - **State:** Complete.\n- keep this queued\n"
            )),
            "{updated}"
        );
    }

    #[test]
    fn exact_text_ack_strikes_unique_sdk_operator_request_lineage() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let target = concat!(
            "#subagent-operator-request-deploy-schedule-prereqs: ",
            "Complete the in-progress work for the parent item."
        );
        let content = format!(
            concat!(
                "---\n",
                "agent_doc_format: template\n",
                "queue_active: true\n",
                "---\n\n",
                "<!-- agent:exchange -->\n",
                "### Re: completed SDK worker result\n\n",
                "> **Queue prompt:** {target}\n\n",
                "The remaining deployment prerequisites were supplied.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:run id=main subagents -->\n",
                "- [#subagent-operator-request-deploy-schedule-prereqs]\n",
                "  - ☑️ [#subagent:deploy-parent-complete#1] Complete the in-progress work for the parent item. [#subagent-operator-request-deploy-parent-remaining]\n",
                "- ☑️ [#subagent:adr-acceptance#1] Keep ADR 0041 acceptance separate from the SDK deployment work.\n",
                "<!-- /agent:run -->\n\n",
                "<!-- agent:run id=haiven-sdk-prs subagents -->\n",
                "- https://github.com/haiven-dev/haiven-sdk/pull/172\n",
                "  - ☑️ [#subagent:pr172-address-current#1] #address\n",
                "<!-- /agent:run -->\n",
            ),
            target = target,
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = super::acknowledge_paused_free_text_queue_head_with_outcome(
            &doc,
            target,
            &TEST_EFFECTS,
        )
        .unwrap()
        .expect("unique SDK operator-request lineage should be acknowledged");

        let updated = fs::read_to_string(&doc).unwrap();
        assert_eq!(outcome.consumed_text, target);
        assert_eq!(outcome.consumed_count, 1);
        assert_eq!(outcome.remaining, 2);
        assert!(updated.contains("queue_active: true"), "{updated}");
        assert!(
            updated.contains(
                "~~Complete the in-progress work for the parent item. [#subagent-operator-request-deploy-parent-remaining]~~"
            ),
            "{updated}"
        );
        assert!(
            updated.contains("Keep ADR 0041 acceptance separate from the SDK deployment work."),
            "{updated}"
        );
        assert!(
            updated.contains("https://github.com/haiven-dev/haiven-sdk/pull/172\n  - ☑️ [#subagent:pr172-address-current#1] #address"),
            "{updated}"
        );
    }

    #[test]
    fn exact_text_ack_rejects_duplicate_sdk_nested_and_vector_lineage() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let target = "https://github.com/haiven-dev/haiven-sdk/pull/172: #address";
        let content = concat!(
            "---\n",
            "agent_doc_format: template\n",
            "queue_active: true\n",
            "---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: completed SDK PR reviews\n\n",
            "> **Queue prompt:** https://github.com/haiven-dev/haiven-sdk/pull/172: #address\n\n",
            "All requested PR feedback was addressed.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:run id=haiven-sdk-prs subagents -->\n",
            "- https://github.com/haiven-dev/haiven-sdk/pull/172\n",
            "  - ☑️ [#subagent:pr172-address-current#1] #address\n",
            "  - ☑️ [#subagent:pr172-address-current#2] #address\n",
            "- ☑️ [#subagent:pr172-address-current#3] https://github.com/haiven-dev/haiven-sdk/pull/172: #address\n",
            "<!-- /agent:run -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let ambiguous = super::acknowledge_paused_free_text_queue_head_with_outcome(
            &doc,
            target,
            &TEST_EFFECTS,
        )
        .unwrap_err();

        assert!(
            ambiguous
                .to_string()
                .contains("matches more than one executable queue lineage"),
            "{ambiguous}"
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);
    }

    #[test]
    fn exact_text_ack_occurrence_selects_one_duplicate_sdk_lineage() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let target = "https://github.com/haiven-dev/haiven-sdk/pull/172: #address";
        let content = duplicate_sdk_ack_document();
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let selector = super::AckTextSelector::Occurrence(2);
        let outcome = super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
            &doc,
            target,
            Some(&selector),
            &TEST_EFFECTS,
        )
        .unwrap()
        .expect("the second exact lineage should be acknowledged");

        let updated = fs::read_to_string(&doc).unwrap();
        assert_eq!(outcome.consumed_count, 1);
        assert_eq!(outcome.remaining, 2);
        assert!(
            updated.contains("☑️ [#subagent:pr172-address-current#1] #address"),
            "{updated}"
        );
        assert!(updated.contains("  - ~~#address~~"), "{updated}");
        assert!(
            updated.contains("☑️ [#subagent:pr172-address-current#3] https://github.com/haiven-dev/haiven-sdk/pull/172: #address"),
            "{updated}"
        );
    }

    /// `#ackrespdup` (agent-doc-bugs.md `3c3d9775c7`, 08:15:26Z): two live
    /// rows shared their text with a struck sibling that held the worker's
    /// response tree. Striking each live copy with `--ack-text <vector>
    /// --ack-occurrence 1` must leave that tree exactly once, under the row
    /// that held it.
    #[test]
    fn exact_text_ack_occurrence_strikes_never_copy_a_sibling_response_tree() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let parent = "Decide on the effect type";
        let work = "amend core-v1";
        let target = format!("{parent}: {work}");
        let cell = agent_doc_document::subagent_completion::cell_with_response(
            "subagent:lzeffectvoid",
            &target,
            "lzeffectvoid-key",
            "**Summary**\n\nAmended core-v1.\n\n**What changed**\n\n- Commit `35983d8`.\n\n\
             **Verification**\n\n- `make check` passed.\n\n**Action items**\n\nnone\n\n\
             **Notes**\n\nnone\n\n**Next actions**\n\nnone\n",
        )
        .unwrap();
        let render = |rows: [&str; 3]| {
            format!(
                "---\nagent_doc_format: template\nqueue_active: true\n---\n\n\
                 <!-- agent:exchange -->\n{cell}\n<!-- /agent:exchange -->\n\n\
                 <!-- agent:run id=\"main\" subagents -->\n\
                 - {parent}\n  - {}\n  - {}\n  - {}\n\
                 - do [#install]\n\
                 <!-- /agent:run -->\n",
                rows[0], rows[1], rows[2]
            )
        };
        let struck = format!("~~{work}~~");
        let content = agent_doc_queue::queue_consume::attach_stopped_row_responses(
            &render([work, work, work]),
            &render([work, work, &struck]),
            "",
            "2026-11-21T08:05:59.000Z",
        )
        .unwrap();
        let responses = |text: &str| text.matches("**Response [#r-").count();
        assert_eq!(responses(&content), 1, "{content}");
        let held_at = content.rfind(&format!("  - {struck}\n")).unwrap();
        // `#guidancescope`: the held tree's Guidance follows the open siblings
        // as they are struck, so it is compared apart from the tree.
        let without_guidance = |text: &str| {
            text.split_inclusive('\n')
                .filter(|line| !line.trim_start().starts_with("- **Guidance:** "))
                .collect::<String>()
        };
        let held_tree = without_guidance(&content[held_at..]);
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let selector = super::AckTextSelector::Occurrence(1);
        for remaining_live in [1usize, 0] {
            super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
                &doc,
                &target,
                Some(&selector),
                &TEST_EFFECTS,
            )
            .unwrap()
            .expect("one identical live copy should be acknowledged");
            let updated = fs::read_to_string(&doc).unwrap();
            assert_eq!(
                updated.matches(&format!("  - {work}\n")).count(),
                remaining_live,
                "{updated}"
            );
            assert_eq!(responses(&updated), 1, "{updated}");
            assert!(
                without_guidance(&updated).ends_with(&held_tree),
                "{updated}"
            );
        }
        let updated = fs::read_to_string(&doc).unwrap();
        assert_eq!(
            updated.matches(&format!("  - {struck}\n")).count(),
            3,
            "{updated}"
        );
        assert!(
            updated.contains("**Guidance:** ✅ Done. 🗑️ Safe to delete this tree.\n"),
            "every sibling is struck, so the held tree's guidance says so:\n{updated}"
        );
    }

    #[test]
    fn exact_text_ack_owner_selects_one_duplicate_sdk_lineage() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let target = "https://github.com/haiven-dev/haiven-sdk/pull/172: #address";
        let content = duplicate_sdk_ack_document();
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let selector = super::AckTextSelector::Owner(
            agent_doc_document::queue_projection::QueueOwnerProjection {
                owner: "subagent:pr172-address-current".to_string(),
                generation: 3,
            },
        );
        let outcome = super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
            &doc,
            target,
            Some(&selector),
            &TEST_EFFECTS,
        )
        .unwrap()
        .expect("the exact owner generation should be acknowledged");

        let updated = fs::read_to_string(&doc).unwrap();
        assert_eq!(outcome.consumed_count, 1);
        assert_eq!(outcome.remaining, 2);
        assert!(
            updated.contains("☑️ [#subagent:pr172-address-current#1] #address"),
            "{updated}"
        );
        assert!(
            updated.contains("☑️ [#subagent:pr172-address-current#2] #address"),
            "{updated}"
        );
        assert!(
            updated
                .contains("- ### ~~https://github.com/haiven-dev/haiven-sdk/pull/172: #address~~"),
            "{updated}"
        );
    }

    /// `#acksameattemptprojection`: an owner/generation is one durable attempt
    /// even when a convergence race projected it onto more than one exact row.
    /// Its attempt fence settles all of those projections atomically, without
    /// consuming an otherwise identical row owned by another attempt.
    #[test]
    fn exact_text_ack_owner_settles_all_same_attempt_projections_only() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let target = "https://github.com/btakita/agent-doc/pull/402: #fix-ci";
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n",
                "### Re: integrated CI repair\n\n",
                "> **Queue prompt:** {target}\n\n",
                "The CI repair is integrated.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:run id=main subagents -->\n",
                "- ☑️ [#subagent:pr402fixci3#2] {target}\n",
                "- ☑️ [#subagent:pr402fixci3#2] {target}\n",
                "- ☑️ [#subagent:pr402retry#1] {target}\n",
                "<!-- /agent:run -->\n",
            ),
            target = target,
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let selected_owner = agent_doc_document::queue_projection::QueueOwnerProjection {
            owner: "subagent:pr402fixci3".to_string(),
            generation: 2,
        };
        let selector = super::AckTextSelector::Owner(selected_owner.clone());
        let outcome = super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
            &doc,
            target,
            Some(&selector),
            &TEST_EFFECTS,
        )
        .unwrap()
        .expect("the exact attempt should settle every duplicate projection");

        assert_eq!(outcome.consumed_count, 2);
        assert_eq!(outcome.node_ops.len(), 2);
        assert_eq!(outcome.remaining, 1);
        let updated = fs::read_to_string(&doc).unwrap();
        let addressable = super::addressable_executable_rows(&updated).unwrap();
        assert_eq!(addressable.len(), 1, "{updated}");
        assert_eq!(addressable[0].lineage, target);
        assert_eq!(
            addressable[0].owner,
            Some(agent_doc_document::queue_projection::QueueOwnerProjection {
                owner: "subagent:pr402retry".to_string(),
                generation: 1,
            }),
            "a foreign attempt must remain live: {updated}"
        );
        assert!(
            !addressable
                .iter()
                .any(|row| row.owner.as_ref() == Some(&selected_owner)),
            "the named attempt must leave no live duplicate projection: {updated}"
        );
    }

    #[test]
    fn exact_text_ack_owner_closes_only_its_reported_effect_occurrence() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let target =
            "Complete the remaining work for the parent item. ⟦effect:1⟧ [#q-4b3281fc7d33]";
        let sibling =
            "Complete the remaining work for the parent item. ⟦effect:2⟧ [#q-c9c9744ad24e]";
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n",
                "### Re: integrated worker result\n\n",
                "> **Queue prompt:** {target}\n\n",
                "The first effect is integrated.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:run id=main subagents -->\n",
                "- ☑️ [#subagent:typing_effect1#1] {target}\n",
                "- ☑️ [#subagent:typing_effect2#1] {sibling}\n",
                "<!-- /agent:run -->\n",
            ),
            target = target,
            sibling = sibling,
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let (_, claim) =
            crate::queue_claim::claim(&doc, target, "subagent:typing_effect1", 3600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            target,
            "subagent:typing_effect1",
            "worker:typing_effect1",
            3600,
            claim.generation,
        )
        .unwrap();
        let reported_prose =
            crate::queue_claim::report_attempt(&doc, target, Some(claim.generation)).unwrap();
        // `#reportedcloseoutfacts`: the worker declared a prose-only result.
        crate::queue_lineage::record_prose_only(&doc, &reported_prose, "test prose result")
            .unwrap();

        let unfenced = super::acknowledge_paused_free_text_queue_head_with_outcome(
            &doc,
            target,
            &TEST_EFFECTS,
        )
        .unwrap_err();
        assert!(
            unfenced
                .to_string()
                .contains("refuses queue work with a live claim"),
            "{unfenced}"
        );

        let selector = super::AckTextSelector::Owner(
            agent_doc_document::queue_projection::QueueOwnerProjection {
                owner: "subagent:typing_effect1".to_string(),
                generation: claim.generation,
            },
        );
        let outcome = super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
            &doc,
            target,
            Some(&selector),
            &TEST_EFFECTS,
        )
        .unwrap()
        .expect("the exact reported owner generation should close its occurrence");

        let updated = fs::read_to_string(&doc).unwrap();
        assert_eq!(outcome.consumed_count, 1);
        assert_eq!(outcome.remaining, 1);
        assert!(
            updated.contains(&format!("- ### ~~{target}~~")),
            "{updated}"
        );
        assert!(
            updated.contains(&format!("- ☑️ [#subagent:typing_effect2#1] {sibling}")),
            "{updated}"
        );
    }

    /// `#acktextreceiptclose`: the exact-attempt `--ack-text --ack-owner`
    /// strike ends its own attempt's evidence: the reported-release receipt
    /// closes (response capture kept) and the `Reported` claim retires at the
    /// strike, not at a later closeout sweep (sdk-dev 2026-11-05: struck at
    /// 03:32Z, receipt closed only by a 17:04Z sweep).
    #[test]
    fn exact_text_ack_owner_closes_its_reported_receipt_at_the_strike() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let target = "Integrate the reported SDK fix. [#q-5a17c0ffee01]";
        let sibling = "Integrate the second SDK fix. [#q-5a17c0ffee02]";
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n",
                "### Re: integrated worker result\n\n",
                "> **Queue prompt:** {target}\n\n",
                "The fix is integrated.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:run id=main subagents -->\n",
                "- ☑️ [#subagent:sdkfix#1] {target}\n",
                "- {sibling}\n",
                "<!-- /agent:run -->\n",
            ),
            target = target,
            sibling = sibling,
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let (_, claim) = crate::queue_claim::claim(&doc, target, "subagent:sdkfix", 3600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            target,
            "subagent:sdkfix",
            "worker:sdkfix",
            3600,
            claim.generation,
        )
        .unwrap();
        let reported =
            crate::queue_claim::report_attempt(&doc, target, Some(claim.generation)).unwrap();
        crate::queue_lineage::record_prose_only(&doc, &reported, "test prose result").unwrap();
        crate::claim_release_receipt::capture_response_for_attempt(
            &doc,
            target,
            claim.generation,
            "The fix is integrated.",
        )
        .unwrap();
        let open_receipt = |doc: &Path| {
            crate::claim_release_receipt::load(doc)
                .unwrap()
                .receipts
                .into_iter()
                .find(|receipt| {
                    receipt.owner == "subagent:sdkfix" && receipt.generation == claim.generation
                })
                .expect("the exact attempt's receipt is kept as response evidence")
        };
        assert!(!open_receipt(&doc).attempt_closed());

        let selector = super::AckTextSelector::Owner(
            agent_doc_document::queue_projection::QueueOwnerProjection {
                owner: "subagent:sdkfix".to_string(),
                generation: claim.generation,
            },
        );
        super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
            &doc,
            target,
            Some(&selector),
            &TEST_EFFECTS,
        )
        .unwrap()
        .expect("the exact reported attempt should be acknowledged");

        let updated = fs::read_to_string(&doc).unwrap();
        assert!(
            updated.contains(&format!("- ### ~~{target}~~")),
            "{updated}"
        );
        let receipt = open_receipt(&doc);
        assert!(
            receipt.attempt_closed(),
            "the strike must close its own receipt immediately: {receipt:?}"
        );
        assert!(
            receipt.response.is_some(),
            "closing keeps the response capture"
        );
        let identity = agent_doc_queue::queue_claim::claim_identity(target);
        assert!(
            !crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .iter()
                .any(|claim| claim.identity == identity),
            "the consumed Reported claim retires at the strike"
        );
    }

    /// `#acktextreceiptclose`: with a duplicate row of the same identity still
    /// live, only the attempt named by `--ack-owner` ends. Row liveness cannot
    /// decide it, so the generic struck-row retirement leaves the evidence
    /// open; the exact owner selector is the proof, for an attempt still held
    /// as a `Reported` claim and for one already released to its receipt.
    #[test]
    fn exact_text_ack_owner_ends_its_attempt_beside_live_duplicate() {
        for released in [false, true] {
            let tmp = TempDir::new().unwrap();
            fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
            let doc = tmp.path().join("session.md");
            let target = "Address the SDK review. [#q-5a17c0ffee03]";
            let owner = "subagent:sdkreview";
            let initial = format!(
                concat!(
                    "---\nqueue_active: true\n---\n\n",
                    "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n",
                    "<!-- agent:run id=main subagents -->\n",
                    "- {target}\n",
                    "<!-- /agent:run -->\n",
                ),
                target = target,
            );
            fs::write(&doc, &initial).unwrap();
            let (_, claim) = crate::queue_claim::claim(&doc, target, owner, 3600).unwrap();
            let generation = claim.generation;
            crate::queue_claim::start_attempt(
                &doc,
                target,
                owner,
                "worker:sdkreview",
                3600,
                generation,
            )
            .unwrap();
            let reported =
                crate::queue_claim::report_attempt(&doc, target, Some(generation)).unwrap();
            crate::queue_lineage::record_prose_only(&doc, &reported, "test prose result").unwrap();
            crate::claim_release_receipt::capture_response_for_attempt(
                &doc,
                target,
                generation,
                "Review addressed.",
            )
            .unwrap();
            if released {
                crate::claim_release_receipt::release(
                    &doc,
                    target,
                    crate::claim_release_receipt::ReleaseKind::Reported,
                )
                .unwrap();
            }
            let content = format!(
                concat!(
                    "---\nqueue_active: true\n---\n\n",
                    "<!-- agent:exchange -->\n",
                    "### Re: integrated worker result\n\n",
                    "> **Queue prompt:** {target}\n\n",
                    "Review addressed.\n",
                    "<!-- /agent:exchange -->\n\n",
                    "<!-- agent:run id=main subagents -->\n",
                    "- ☑️ [#{owner}#{generation}] {target}\n",
                    "- {target}\n",
                    "<!-- /agent:run -->\n",
                ),
                target = target,
                owner = owner,
                generation = generation,
            );
            fs::write(&doc, &content).unwrap();
            agent_doc_snapshot_io::checkpoint_document_baseline(
                &doc,
                &content,
                agent_doc_ops_log_io::log_op,
            )
            .unwrap();
            let receipt_for = |doc: &Path| {
                crate::claim_release_receipt::load(doc)
                    .unwrap()
                    .receipts
                    .into_iter()
                    .find(|receipt| receipt.owner == owner && receipt.generation == generation)
                    .expect("the attempt keeps its receipt")
            };
            assert!(!receipt_for(&doc).attempt_closed(), "released={released}");

            let selector = super::AckTextSelector::Owner(
                agent_doc_document::queue_projection::QueueOwnerProjection {
                    owner: owner.to_string(),
                    generation,
                },
            );
            let outcome = super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
                &doc,
                target,
                Some(&selector),
                &TEST_EFFECTS,
            )
            .unwrap()
            .expect("the exact attempt should be acknowledged");

            let updated = fs::read_to_string(&doc).unwrap();
            assert_eq!(outcome.remaining, 1, "released={released}: {updated}");
            assert!(
                updated.contains(&format!("- ### ~~{target}~~")),
                "released={released}: {updated}"
            );
            assert!(
                updated.contains(&format!("\n- {target}\n")),
                "released={released}: the duplicate row stays live: {updated}"
            );
            let receipt = receipt_for(&doc);
            assert!(
                receipt.attempt_closed(),
                "released={released}: the strike must close the exact attempt's receipt: {receipt:?}"
            );
            assert!(receipt.response.is_some(), "released={released}");
            assert!(
                !crate::queue_claim::load_ledger(&doc)
                    .unwrap()
                    .claims
                    .iter()
                    .any(|claim| claim.owner == owner && claim.generation == generation),
                "released={released}: the consumed Reported claim retires at the strike"
            );
        }
    }

    /// `#acktextreceiptclose`: a projection-damaged bare head has no owner
    /// selector and leaves through the paused-head branch; that strike ends
    /// the row's receipt too.
    #[test]
    fn exact_text_ack_bare_head_strike_closes_its_receipt() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let head = "Promote the SDK release once CI settles.";
        let owner = "subagent:sdkpromote";
        let queue = |row: &str| {
            format!(
                concat!(
                    "---\nagent_doc_format: template\n---\n\n",
                    "<!-- agent:exchange -->\n",
                    "### Re: Response\n\nPromoted.\n",
                    "<!-- /agent:exchange -->\n\n",
                    "<!-- agent:queue subagents -->\n",
                    "{row}\n",
                    "<!-- /agent:queue -->\n",
                ),
                row = row,
            )
        };
        fs::write(&doc, queue(&format!("- {head}"))).unwrap();
        let (_, claim) = crate::queue_claim::claim(&doc, head, owner, 3600).unwrap();
        let generation = claim.generation;
        crate::queue_claim::start_attempt(&doc, head, owner, "worker:sdkpromote", 3600, generation)
            .unwrap();
        let reported = crate::queue_claim::report_attempt(&doc, head, Some(generation)).unwrap();
        crate::queue_lineage::record_prose_only(&doc, &reported, "test prose result").unwrap();
        crate::claim_release_receipt::capture_response_for_attempt(
            &doc,
            head,
            generation,
            "Promoted.",
        )
        .unwrap();
        crate::claim_release_receipt::release(
            &doc,
            head,
            crate::claim_release_receipt::ReleaseKind::Reported,
        )
        .unwrap();
        let content = queue(head);
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        super::acknowledge_paused_free_text_queue_head_with_outcome(&doc, head, &TEST_EFFECTS)
            .unwrap()
            .expect("the exact bare head should be acknowledged");

        let updated = fs::read_to_string(&doc).unwrap();
        assert!(updated.contains(&format!("- ### ~~{head}~~")), "{updated}");
        let receipt = crate::claim_release_receipt::load(&doc)
            .unwrap()
            .receipts
            .into_iter()
            .find(|receipt| receipt.owner == owner && receipt.generation == generation)
            .expect("the full response capture is kept");
        assert!(
            receipt.attempt_closed(),
            "the strike must close the row's receipt: {receipt:?}"
        );
    }

    /// `#attemptlineage`: the `stgsdkmod` state. Every report of the finished
    /// row was requeued by `#promptpressure`, which retains the started attempt
    /// `Running` with the abandon freeze (`worker_liveness=Absent`). The
    /// coordinator's exact `--ack-text` used to refuse it as a live claim, so
    /// the agent asked the operator to delete the row. The absent attempt is
    /// settled with the strike instead; nothing is left live for it.
    #[test]
    fn attemptlineage_ack_text_settles_an_absent_worker_attempt_instead_of_refusing() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let target =
            "open a PR to `sdk-dev` that handles `chat.message.moderated` [#q-fbf061cf35e4]";
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n",
                "<!-- agent:run id=main subagents -->\n",
                "- 📥 [#subagent:stgsdkmod#4] {target}\n",
                "<!-- /agent:run -->\n",
            ),
            target = target,
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let (_, claim) =
            crate::queue_claim::claim(&doc, target, "subagent:stgsdkmod", 3600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            target,
            "subagent:stgsdkmod",
            "worker:ae465212a5b46b9c1",
            3600,
            claim.generation,
        )
        .unwrap();
        crate::queue_claim::abandon_attempt(&doc, target, Some(claim.generation))
            .unwrap()
            .expect("the prompt-pressure requeue retains the started attempt");
        let retained = crate::queue_claim::load_ledger(&doc).unwrap().claims;
        assert_eq!(retained.len(), 1);
        assert!(
            agent_doc_queue::lost_running_recovery::worker_absent_and_settleable(&retained[0]),
            "{retained:#?}"
        );

        super::acknowledge_paused_free_text_queue_head_with_outcome(&doc, target, &TEST_EFFECTS)
            .expect("an absent-worker attempt does not hold the row against the coordinator")
            .expect("the exact row is acknowledged");

        let after = fs::read_to_string(&doc).unwrap();
        assert!(after.contains("~~"), "the row is struck: {after}");
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty(),
            "the settled attempt leaves no claim behind"
        );
    }

    #[test]
    fn exact_text_ack_owner_refuses_non_reported_attempt_states() {
        use agent_doc_queue::queue_claim::QueueClaimState;

        for (index, state) in [
            QueueClaimState::Claimed,
            QueueClaimState::Running,
            QueueClaimState::Lost,
        ]
        .into_iter()
        .enumerate()
        {
            let tmp = TempDir::new().unwrap();
            fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
            let doc = tmp.path().join("session.md");
            let target = format!("finish guarded work [#q-{:012x}]", index + 1);
            let content = format!(
                concat!(
                    "---\nqueue_active: true\n---\n\n",
                    "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n",
                    "<!-- agent:run id=main subagents -->\n",
                    "- [#subagent:guarded#1] {target}\n",
                    "<!-- /agent:run -->\n",
                ),
                target = target,
            );
            fs::write(&doc, &content).unwrap();
            agent_doc_snapshot_io::checkpoint_document_baseline(
                &doc,
                &content,
                agent_doc_ops_log_io::log_op,
            )
            .unwrap();
            let (_, claim) =
                crate::queue_claim::claim(&doc, &target, "subagent:guarded", 3600).unwrap();
            if matches!(state, QueueClaimState::Running | QueueClaimState::Lost) {
                crate::queue_claim::start_attempt(
                    &doc,
                    &target,
                    "subagent:guarded",
                    "worker:guarded",
                    3600,
                    claim.generation,
                )
                .unwrap();
            }
            if state == QueueClaimState::Lost {
                crate::queue_claim::abandon_attempt(&doc, &target, Some(claim.generation))
                    .unwrap()
                    .expect("running attempt is requeued");
                // An authorized requeue stays Running. This iteration is the
                // loss that is not that requeue.
                let mut ledger = crate::queue_claim::load_ledger(&doc).unwrap();
                for claim in &mut ledger.claims {
                    claim.mark_lost();
                }
                crate::queue_claim::store_ledger_for_test(&doc, &ledger).unwrap();
            }

            let selector = super::AckTextSelector::Owner(
                agent_doc_document::queue_projection::QueueOwnerProjection {
                    owner: "subagent:guarded".to_string(),
                    generation: claim.generation,
                },
            );
            let error = super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
                &doc,
                &target,
                Some(&selector),
                &TEST_EFFECTS,
            )
            .unwrap_err();

            assert!(
                error
                    .to_string()
                    .contains("refuses queue work with a live claim"),
                "state={state:?}: {error}"
            );
            assert_eq!(fs::read_to_string(&doc).unwrap(), content);
        }
    }

    #[test]
    fn exact_text_ack_selector_out_of_range_preserves_duplicate_sdk_lineages() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let target = "https://github.com/haiven-dev/haiven-sdk/pull/172: #address";
        let content = duplicate_sdk_ack_document();
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let selector = super::AckTextSelector::Occurrence(4);
        let error = super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
            &doc,
            target,
            Some(&selector),
            &TEST_EFFECTS,
        )
        .unwrap_err();

        assert!(error.to_string().contains("outside the 3 exact"), "{error}");
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);
    }

    #[test]
    fn exact_text_ack_selector_does_not_bypass_short_leaf_lineage_guard() {
        let rows = [
            super::AddressableExecutableRow {
                display: "#address".to_string(),
                lineage: "PR 171: #address".to_string(),
                node_key: "first".to_string(),
                owner: None,
                auto: false,
                reported_origin: None,
            },
            super::AddressableExecutableRow {
                display: "#address".to_string(),
                lineage: "PR 172: #address".to_string(),
                node_key: "second".to_string(),
                owner: None,
                auto: false,
                reported_origin: None,
            },
        ];
        let selector = super::AckTextSelector::Occurrence(1);

        let error =
            super::exact_acknowledgement_rows(&rows, "#address", Some(&selector), &[]).unwrap_err();

        assert!(
            error.to_string().contains("short leaf is ambiguous"),
            "{error}"
        );
    }

    fn duplicate_sdk_ack_document() -> String {
        concat!(
            "---\n",
            "agent_doc_format: template\n",
            "queue_active: true\n",
            "---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: completed SDK PR reviews\n\n",
            "> **Queue prompt:** https://github.com/haiven-dev/haiven-sdk/pull/172: #address\n\n",
            "All requested PR feedback was addressed.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:run id=haiven-sdk-prs subagents -->\n",
            "- https://github.com/haiven-dev/haiven-sdk/pull/172\n",
            "  - ☑️ [#subagent:pr172-address-current#1] #address\n",
            "  - ☑️ [#subagent:pr172-address-current#2] #address\n",
            "- ☑️ [#subagent:pr172-address-current#3] https://github.com/haiven-dev/haiven-sdk/pull/172: #address\n",
            "<!-- /agent:run -->\n",
        )
        .to_string()
    }

    #[test]
    fn exact_text_ack_repairs_inactive_subagents_queue_with_bare_head() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let head =
            "Make another PR to merge #666 into `dev`.Make another PR to merge #666 into `dev`.";
        let content = format!(
            concat!(
                "---\n",
                "agent_doc_format: template\n",
                "---\n\n",
                "<!-- agent:exchange -->\n",
                "### Re: Response\n\n",
                "Promoted PR #666 through replacement PR #669.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue subagents priority -->\n",
                "{}\n",
                "<!-- /agent:queue -->\n",
            ),
            head
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let mismatch = super::acknowledge_paused_free_text_queue_head_with_outcome(
            &doc,
            "Make another PR to merge #666 into `dev`.",
            &TEST_EFFECTS,
        )
        .unwrap_err();
        assert!(
            mismatch.to_string().contains("does not exactly match"),
            "{mismatch}"
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);

        let outcome =
            super::acknowledge_paused_free_text_queue_head_with_outcome(&doc, head, &TEST_EFFECTS)
                .unwrap()
                .expect("exact bare subagent head should be acknowledged");

        let updated = fs::read_to_string(&doc).unwrap();
        assert_eq!(outcome.consumed_count, 1);
        assert_eq!(outcome.remaining, 0);
        assert!(
            updated.contains("<!-- agent:queue subagents priority -->"),
            "{updated}"
        );
        assert!(updated.contains(&format!("- ### ~~{head}~~")), "{updated}");
        assert!(!updated.contains("queue_active: true"), "{updated}");
        assert!(
            updated.contains(&format!("> **Queue prompt:**\n>\n> {head}")),
            "{updated}"
        );
    }

    #[test]
    fn exact_text_ack_mismatch_preserves_paused_queue() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let content = concat!(
            "---\n",
            "queue_active: false\n",
            "---\n\n",
            "<!-- agent:queue -->\n",
            "- original operator intent\n",
            "<!-- /agent:queue -->\n",
        );
        fs::write(&doc, content).unwrap();

        let error = super::acknowledge_paused_free_text_queue_head_with_outcome(
            &doc,
            "different operator intent",
            &TEST_EFFECTS,
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("does not exactly match"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);
    }

    fn mark_completed_queue_prompts_for_done_ids(
        file: &Path,
        done_ids: &[String],
        skip_visible_guard: bool,
    ) -> Result<usize> {
        super::mark_completed_queue_prompts_for_done_ids(
            file,
            done_ids,
            skip_visible_guard,
            &TEST_EFFECTS,
        )
    }

    fn strike_answered_free_text_queue_heads(
        file: &Path,
        response_body: &str,
        skip_visible_guard: bool,
    ) -> Result<usize> {
        super::strike_answered_free_text_queue_heads(
            file,
            response_body,
            skip_visible_guard,
            &TEST_EFFECTS,
        )
    }

    fn prune_noise_queue_heads(file: &Path) -> Result<usize> {
        super::prune_noise_queue_heads(file, &TEST_EFFECTS)
    }

    fn strike_orphan_id_backed_queue_head(file: &Path, id: &str) -> Result<bool> {
        super::strike_orphan_id_backed_queue_head(file, id, &TEST_EFFECTS)
    }

    fn acknowledge_open_id_backed_queue_head(file: &Path, id: &str) -> Result<bool> {
        super::acknowledge_open_id_backed_queue_head(file, id, &TEST_EFFECTS)
    }

    #[test]
    fn consume_queue_nodes_by_key_strips_in_progress_marker_before_strike_text() {
        let content = concat!(
            "<!-- agent:queue -->\n",
            "- 🚧 do [#head]\n",
            "- do [#tail]\n",
            "<!-- /agent:queue -->\n",
        );
        let mut keys = queue_prompt_node_keys_for_count(content, 1).unwrap().keys;
        let key = keys.remove(0);

        let updated = consume_queue_nodes_by_key(content, &[key]).unwrap();

        assert!(updated.contains("- ### ~~do [#head]~~\n"), "{updated}");
        assert!(!updated.contains("~~🚧"), "{updated}");
        assert!(updated.contains("- do [#tail]\n"), "{updated}");
    }

    #[test]
    fn free_text_head_struck_despite_prompt_prefix_flip_on_answered_prompt() {
        // #free-text-head-consume-genuine-not-struck: the consume decision diffs
        // the normalized snapshot baseline against the LIVE editor buffer. The
        // buffer preserves `❯` prefixes on already-answered prompts that the
        // snapshot normalized to the bare form. A pure `do x` → `❯ do x`
        // prefix flip then surfaces as an added `+❯ …` diff line. It must
        // NOT be read as a new foreign prompt — that wrongly blocked the
        // free-text head strike and stalled the auto-loop.
        let head = "Evaluate axocoatl thing";
        let baseline = concat!(
            "<!-- agent:exchange -->\n",
            "do earlier task\n",
            "### Re: earlier\n",
            "answered.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue go -->\n",
            "- Evaluate axocoatl thing\n",
            "<!-- /agent:queue -->\n",
        );
        // Live buffer: the prior prompt regained its `❯` prefix; this cycle
        // only added the `### Re: axocoatl` answer.
        let prefix_flip = concat!(
            "<!-- agent:exchange -->\n",
            "❯ do earlier task\n",
            "### Re: earlier\n",
            "answered.\n",
            "### Re: axocoatl\n",
            "plan written.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue go -->\n",
            "- Evaluate axocoatl thing\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(
            !cycle_answered_foreign_exchange_prompt(Some(baseline), prefix_flip, head),
            "a `❯` prefix flip on an already-answered baseline prompt is not new foreign work"
        );

        // A genuinely new `❯` prompt whose text never appeared at baseline still
        // counts as foreign work, keeping the free-text head queued.
        let genuine_foreign = concat!(
            "<!-- agent:exchange -->\n",
            "do earlier task\n",
            "### Re: earlier\n",
            "answered.\n",
            "❯ a brand new unrelated prompt\n",
            "### Re: axocoatl\n",
            "plan.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue go -->\n",
            "- Evaluate axocoatl thing\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(
            cycle_answered_foreign_exchange_prompt(Some(baseline), genuine_foreign, head),
            "a genuinely new unrelated `❯` prompt absent from baseline is foreign work"
        );
    }
    #[test]
    fn consumed_prompt_echo_skips_stale_blockquoted_echo_variant() {
        let prompt = ":pushpin: Fix the root cause of this issue that occurred in this document.";
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: root fix\n\n",
                "> **Queue prompt:**\n>\n",
                "> Fix the root cause of this issue that occurred in this document.\n\n",
                "Handled once.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue priority go -->\n",
                "- {prompt}\n",
                "<!-- /agent:queue -->\n",
            ),
            prompt = prompt
        );

        let updated = embed_consumed_prompt_in_response(
            &content,
            &[prompt.to_string()],
            Some("### Re: root fix"),
        );

        assert_eq!(
            updated, content,
            "a stale blockquoted queue-prompt echo with the priority marker stripped must not be reinserted"
        );
        assert_eq!(updated.matches("> **Queue prompt:**").count(), 1);

        let one_line_echo = content.replace(
            "> **Queue prompt:**\n>\n> Fix the root cause of this issue that occurred in this document.",
            "> **Queue prompt:** Fix the root cause of this issue that occurred in this document.",
        );
        let updated = embed_consumed_prompt_in_response(
            &one_line_echo,
            &[prompt.to_string()],
            Some("### Re: root fix"),
        );
        assert_eq!(
            updated, one_line_echo,
            "legacy one-line queue-prompt echoes must also count as already present"
        );
        assert_eq!(updated.matches("> **Queue prompt:**").count(), 1);
    }
    /// Editor-attached effects that reproduce the live deferral: the write is
    /// accepted into the authority (or not, when `lands` is false) but the
    /// call reports `[retained=delivery_projection_pending]`.
    struct RetainedDeliveryEffects {
        lands: bool,
        awaited: AtomicUsize,
    }

    impl QueueConsumeWriteEffects for RetainedDeliveryEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            Ok(fs::read_to_string(file)?)
        }

        fn atomic_write(&self, file: &Path, content: &str) -> Result<()> {
            agent_doc_fs::write_atomic(file, content.as_bytes())
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            _source_content: &str,
            _reason: &str,
        ) -> Result<()> {
            if self.lands {
                agent_doc_fs::write_atomic(file, target_content.as_bytes())?;
            }
            anyhow::bail!(
                "visible document write retained [{}] [recovery={}]",
                agent_doc_turn::write_ownership::RETAINED_DELIVERY_PROJECTION_PENDING_TOKEN,
                "await_editor_replica_no_disk_write"
            )
        }

        fn await_retained_queue_write_landed(
            &self,
            file: &Path,
            target_content: &str,
            retired_completion_keys: &HashSet<String>,
        ) -> Result<bool> {
            self.awaited.fetch_add(1, Ordering::SeqCst);
            Ok(queue_write_landed(
                target_content,
                &fs::read_to_string(file)?,
                retired_completion_keys,
            ))
        }
    }

    fn retained_consume_fixture() -> (TempDir, std::path::PathBuf, String) {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        let content = concat!(
            "---\nqueue: go\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: answered\n\n",
            "> **Queue prompt:** Make the queue go by default.\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- Make the queue go by default.\n",
            "<!-- /agent:queue -->\n",
        )
        .to_string();
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        (dir, doc, content)
    }

    #[test]
    fn retained_delivery_deferral_that_lands_completes_the_consume() {
        // #qconsumedeferwedge: the deferral used to abort the closeout before the
        // snapshot sync and AfterMutation proof, although the write had landed.
        let (_dir, doc, content) = retained_consume_fixture();
        let effects = RetainedDeliveryEffects {
            lands: true,
            awaited: AtomicUsize::new(0),
        };

        let outcome = consume_queue_prompts_with_outcome(&doc, &[], false, &effects)
            .expect("a landed retained write is not a closeout failure")
            .expect("the answered free-text head is consumed");

        assert_eq!(outcome.consumed_text, "Make the queue go by default.");
        assert_eq!(effects.awaited.load(Ordering::SeqCst), 1);
        assert_ne!(fs::read_to_string(&doc).unwrap(), content);
    }

    #[test]
    fn retained_delivery_deferral_that_never_lands_still_fails() {
        let (_dir, doc, content) = retained_consume_fixture();
        let effects = RetainedDeliveryEffects {
            lands: false,
            awaited: AtomicUsize::new(0),
        };

        let err = consume_queue_prompts_with_outcome(&doc, &[], false, &effects)
            .expect_err("an unproven landing must keep the closeout failing");

        assert!(
            agent_doc_turn::write_ownership::is_retained_delivery_projection_pending(&format!(
                "{err:#}"
            )),
            "the original deferral stays visible: {err:#}"
        );
        assert_eq!(effects.awaited.load(Ordering::SeqCst), 1);
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);
    }

    #[test]
    fn terminal_queue_noop_repairs_stale_lifecycle_in_document_and_snapshot() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "## Status <!-- agent:status -->\n",
            "📤 Queue handoff: 1 reported item awaiting coordinator integration.\n",
            "Operator status.\n",
            "<!-- /agent:status -->\n\n",
            "## Active <!-- agent:active priority -->\n",
            "- **Queue** (1)\n",
            "  - `queue-free:stale` — already done\n",
            "    - **Status:** reported\n",
            "<!-- /agent:active -->\n\n",
            "<!-- agent:queue -->\n",
            "- ~~already done~~\n",
            "<!-- /agent:queue -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        assert!(
            consume_queue_prompts_with_outcome(&doc, &[], false, &TEST_EFFECTS)
                .unwrap()
                .is_none(),
            "the queue head is already terminal, so consumption remains a no-op"
        );

        let live = fs::read_to_string(&doc).unwrap();
        let snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        for (label, content) in [("document", live), ("snapshot", snapshot)] {
            assert!(!content.contains("queue-free:stale"), "{label}: {content}");
            assert!(!content.contains("📤 Queue handoff:"), "{label}: {content}");
            assert!(content.contains("Operator status."), "{label}: {content}");
            assert!(content.contains("- ~~already done~~"), "{label}: {content}");
            assert!(
                agent_doc_work_projection::reconcile_managed_active_items(&content)
                    .unwrap()
                    .is_none(),
                "{label} must be an Active projection fixpoint: {content}"
            );
        }
    }

    #[test]
    fn answered_free_text_live_fixpoint_repairs_only_the_stale_snapshot_active() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        let response = concat!(
            "### Re: already done — test\n\n",
            "> **Queue prompt:** already done\n\n",
            "Completed and integrated.\n",
        );
        let live = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n{}<!-- /agent:exchange -->\n\n",
                "## Active <!-- agent:active priority -->\n",
                "\n",
                "<!-- /agent:active -->\n\n",
                "<!-- agent:queue -->\n",
                "- ~~already done~~ — auto-struck: answered this cycle (#ftstrike)\n",
                "<!-- /agent:queue -->\n",
            ),
            response,
        );
        let stale_snapshot = live.replace(
            "<!-- /agent:active -->",
            concat!(
                "- **Queue** (1)\n",
                "  - `queue-free:stale-snapshot` — already done\n",
                "    - **Status:** reported\n",
                "<!-- /agent:active -->",
            ),
        );
        fs::write(&doc, &live).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &stale_snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        assert_eq!(
            strike_answered_free_text_queue_heads(&doc, response, true).unwrap(),
            0,
            "the live queue has no newly strikeable head"
        );
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            live,
            "snapshot-only repair must not force a live document write"
        );
        let snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !snapshot.contains("queue-free:stale-snapshot")
                && agent_doc_work_projection::reconcile_managed_active_items(&snapshot)
                    .unwrap()
                    .is_none(),
            "the independently stale snapshot Active index must self-heal: {snapshot}"
        );
        let ops =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            !ops.contains("strike_snapshot_target_diverged"),
            "an Active-index repair is not a queue-target disagreement:\n{ops}"
        );
    }

    /// `#stricksnapshotdivergence`: an operator row the snapshot never held is
    /// not the strike's effect. Striking the same heads on both sides stays quiet.
    #[test]
    fn an_untouched_operator_row_does_not_diverge_the_strike_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("s.md");
        let response = FTSTRIKE_RESPONSE;
        let snapshot = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n{}\n<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue go -->\n",
                "- do [#fullboundary]\n",
                "- :pushpin: JB `Run Agent Doc` is stalled on this document when I tried to start the queue run. No notification.\n",
                "- :pushpin: My free-text queue items are not immediately struck as if they are addressed.\n",
                "<!-- /agent:queue -->\n",
            ),
            response,
        );
        let live = snapshot.replace(
            "- do [#fullboundary]\n",
            "- do [#fullboundary]\n- operator typed this while the strike was in flight\n",
        );
        std::fs::write(&doc, &live).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let struck = strike_answered_free_text_queue_heads(&doc, response, true).unwrap();
        assert_eq!(struck, 2, "both answered heads strike");
        let ops =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            !ops.contains("strike_snapshot_target_diverged"),
            "the operator row is outside the strike effect:\n{ops}"
        );
    }

    /// The convergence write can accept different bytes than the projection the
    /// snapshot checkpoints. Detection logs that and leaves both publishes alone.
    #[test]
    fn a_rebased_strike_publish_that_drops_the_snapshot_effect_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("s.md");
        let response = FTSTRIKE_RESPONSE;
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n{}\n<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue go -->\n",
                "- do [#fullboundary]\n",
                "- :pushpin: JB `Run Agent Doc` is stalled on this document when I tried to start the queue run. No notification.\n",
                "- :pushpin: My free-text queue items are not immediately struck as if they are addressed.\n",
                "<!-- /agent:queue -->\n",
            ),
            response,
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        struct LossyPublishEffects;
        impl QueueConsumeWriteEffects for LossyPublishEffects {
            fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
                Ok(std::fs::read_to_string(file)?)
            }

            fn atomic_write(&self, file: &Path, content: &str) -> Result<()> {
                agent_doc_fs::write_atomic(file, content.as_bytes())
            }

            fn converge_document_or_disk(
                &self,
                file: &Path,
                target_content: &str,
                source_content: &str,
                reason: &str,
            ) -> Result<()> {
                agent_doc_crdt_relay_io::note_strike_published_target(
                    file,
                    reason,
                    target_content,
                    source_content,
                );
                agent_doc_fs::write_atomic(file, source_content.as_bytes())
            }
        }

        let struck = super::strike_answered_free_text_queue_heads(
            &doc,
            response,
            false,
            &LossyPublishEffects,
        )
        .unwrap();
        assert_eq!(struck, 2, "the projection still strikes both heads");
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            content,
            "detection must not replace the bytes the strike write published"
        );
        let snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snapshot.contains("— auto-struck: answered this cycle (#ftstrike)"),
            "the snapshot keeps the strike the live publish dropped:\n{snapshot}"
        );
        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("strike_snapshot_target_diverged")
                && ops.contains("source=free_text_strike")
                && ops.contains("#stricksnapshotdivergence"),
            "the disagreement is logged:\n{ops}"
        );
    }

    #[test]
    fn consuming_operator_request_row_closes_same_id_todo_in_one_write() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        let request_id = "subagent-operator-request-consolidate-choice-receipt";
        let content = format!(
            concat!(
                "---\nqueue: go\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: consolidate choice — test\n\n",
                "> **Queue prompt:** [#{request_id}]\n\n",
                "The decision and integration receipt are complete.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:todo -->\n",
                "- [ ] [#{request_id}] Decide whether the committed response may close the attempt\n",
                "- [ ] [#unrelated] Keep this open\n",
                "<!-- /agent:todo -->\n\n",
                "<!-- agent:queue -->\n",
                "- [#{request_id}]\n",
                "<!-- /agent:queue -->\n",
            ),
            request_id = request_id,
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // Exercise the post-selection write seam directly: request todos are a
        // pre-selection hold, while this regression is specifically about the
        // atomic mutation after closeout has already selected the row.
        let apply_guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        let outcome = consume_queue_prompts_with_options_fenced(
            &doc,
            &[request_id.to_string()],
            0,
            false,
            None,
            &[],
            None,
            None,
            &TEST_EFFECTS,
            &apply_guard,
        )
        .unwrap()
        .expect("the selected request row is consumed");
        assert_eq!(outcome.consumed_text, format!("[#{request_id}]"));

        let updated = fs::read_to_string(&doc).unwrap();
        assert!(
            updated.contains(&format!("- [x] [#{request_id}]")),
            "{updated}"
        );
        assert!(
            updated.contains("- [ ] [#unrelated] Keep this open"),
            "{updated}"
        );
    }

    #[test]
    fn queue_write_landing_ignores_concurrent_edits_outside_the_queue() {
        let target = concat!(
            "---\nqueue: stop\n---\n\n",
            "## Active <!-- agent:active priority -->\n",
            "<!-- /agent:active -->\n\n",
            "<!-- agent:queue -->\n- ~~a~~\n<!-- /agent:queue -->\n",
        );
        let with_edit = target.replace("---\n\n", "---\n\nOperator note.\n\n");
        let retired = HashSet::new();
        assert!(queue_write_landed(target, target, &retired));
        assert!(queue_write_landed(target, &with_edit, &retired));
        assert!(!queue_write_landed(
            target,
            &target.replace("~~a~~", "a"),
            &retired
        ));
        assert!(!queue_write_landed(
            target,
            &target.replace("stop", "go"),
            &retired
        ));
        let partial_landing = target.replace(
            "<!-- /agent:active -->",
            concat!(
                "- **Queue** (1)\n",
                "  - `queue-free:stale` — a\n",
                "    - **Status:** reported\n",
                "<!-- /agent:active -->",
            ),
        );
        assert!(
            !queue_write_landed(target, &partial_landing, &retired),
            "queue landing without its managed Active cleanup is only a partial landing"
        );

        let cell = agent_doc_document::subagent_completion::cell("subagent:a", "a", "retired-key");
        let stale_feedback = target.replace(
            "<!-- agent:queue -->",
            &format!("{cell}\n\n<!-- agent:queue -->"),
        );
        let retired = HashSet::from(["retired-key".to_string()]);
        assert!(!queue_write_landed(target, &stale_feedback, &retired));
    }

    #[test]
    fn consuming_reported_head_retires_only_its_completion_feedback() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        let sdk =
            agent_doc_document::subagent_completion::cell("subagent:sdk", "finish sdk", "sdk-key");
        let dev =
            agent_doc_document::subagent_completion::cell("subagent:dev", "finish dev", "dev-key");
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "{sdk}\n\n{dev}\n\n",
                "> **Queue prompt:** finish sdk\n\n",
                "### Re: integrated sdk — gpt-5\n\nDone.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue subagents -->\n",
                "- finish sdk\n",
                "- finish dev\n",
                "<!-- /agent:queue -->\n",
            ),
            sdk = sdk,
            dev = dev,
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = consume_queue_prompts_with_outcome(&doc, &[], false, &TEST_EFFECTS)
            .unwrap()
            .expect("the reported sdk head is consumed");
        assert_eq!(outcome.consumed_text, "finish sdk");

        let updated = fs::read_to_string(&doc).unwrap();
        assert!(!updated.contains("sdk-key"), "{updated}");
        assert!(updated.contains("dev-key"), "{updated}");
        assert!(updated.contains("- ### ~~finish sdk~~"), "{updated}");
        assert!(updated.contains("- finish dev"), "{updated}");
        assert!(updated.contains("### Re: integrated sdk — gpt-5"));
    }

    #[test]
    fn free_text_consume_preserves_following_id_backed_head() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        let prompt = ":pushpin: Fix the root cause of this issue that occurred in this document.";
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: root fix\n\n",
                "Handled.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue priority go -->\n",
                "- {prompt}\n",
                "- [#fccd]\n",
                "<!-- /agent:queue -->\n\n",
                "<!-- agent:backlog -->\n",
                "- [ ] [#fccd] Restore the accidentally consumed Clear Session Cache queue head.\n",
                "<!-- /agent:backlog -->\n",
            ),
            prompt = prompt
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let plan = plan_queue_prompt_consumption(&doc, &content, &[])
            .unwrap()
            .expect("free-text head should be consumable");

        assert_eq!(plan.consumed_texts, vec![prompt.to_string()]);
        assert_eq!(plan.remaining, 1);
        assert!(
            plan.new_document.contains("- [#fccd]\n"),
            "open id-backed heads behind the consumed free-text prompt must remain queued:\n{}",
            plan.new_document
        );
        assert!(
            !plan.new_document.contains("~~[#fccd]"),
            "the open id-backed head must not be struck by a free-text consume"
        );
        assert_eq!(
            plan.new_document.matches("⟦addressed-at:").count(),
            1,
            "the newly struck row gets one durable recency annotation: {}",
            plan.new_document
        );
        assert_eq!(plan.new_document.matches("> **Queue prompt:**").count(), 1);
    }

    #[test]
    fn gh188_post_commit_consume_preserves_go_for_pending_one_shot_refill() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        let content = concat!(
            "---\nqueue: go\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: actionable-review applied\n\n",
            "Review triage applied.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue subagents preset=\"#auth\" priority go -->\n",
            "- #actionable-review\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog queue -->\n",
            "- [ ] [#follow-up-a] First follow-up.\n",
            "- [ ] [#follow-up-b] Second follow-up.\n",
            "<!-- /agent:backlog -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(content),
            Some(content),
        )
        .unwrap();

        let original_exchange = element::parse(content)
            .unwrap()
            .into_iter()
            .find(|component| component.name == "exchange")
            .unwrap()
            .content(content)
            .to_string();
        let plan = plan_queue_prompt_consumption(&doc, content, &[])
            .unwrap()
            .expect("the free-text head should be consumable");

        assert_eq!(plan.remaining, 0);
        assert!(
            !plan.drained,
            "syncable tracked work means the queue is only transiently empty"
        );
        assert!(
            plan.new_document.contains("queue: go"),
            "the operator's active queue intent must survive the consume"
        );
        assert!(
            !plan.new_document.contains("> **Queue prompt:**"),
            "post-commit consume must not splice provenance into the closed response"
        );
        let projected_exchange = element::parse(&plan.new_document)
            .unwrap()
            .into_iter()
            .find(|component| component.name == "exchange")
            .unwrap()
            .content(&plan.new_document)
            .to_string();
        assert_eq!(projected_exchange, original_exchange);

        crate::one_shot_sync::sync_one_shot_backlog_queue_with_snapshot(
            &doc,
            &plan.new_document,
            |path, _current, target| {
                fs::write(path, target)?;
                Ok(())
            },
            |_path, _target| Ok(()),
        )
        .expect("the immediate one-shot sync should refill the queue");
        let refilled = fs::read_to_string(&doc).unwrap();
        assert!(refilled.contains("queue: go"));
        assert!(refilled.contains("- ### do [#follow-up-a]"));
        assert!(refilled.contains("- ### do [#follow-up-b]"));
        assert!(!refilled.contains("> **Queue prompt:**"));
    }

    #[test]
    fn done_head_consumes_despite_bundled_pending_add() {
        // #pending-add-suppresses-queue-consume: a finalize that completes the
        // queue head with --done must still consume it even when --pending-add
        // added a new backlog item in the same diff. The bundled add makes the
        // diff-based "active prompt" check return false, but the explicit --done
        // short-circuit authorizes consumption regardless.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let baseline = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#foo] head work\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:queue auto -->\n",
            "- do [#foo]\n- do [#bar]\n",
            "<!-- /agent:queue -->\n",
        );
        // Current = baseline + a bundled --pending-add backlog item (the diff
        // shape that used to suppress consumption).
        let current = baseline.replace(
            "- [ ] [#foo] head work\n",
            "- [ ] [#newitem] bundled follow-up\n- [ ] [#foo] head work\n",
        );
        std::fs::write(&doc, &current).unwrap();
        assert!(
            should_consume_queue_prompt_for_write(
                &doc,
                Some(baseline),
                &current,
                &["foo".to_string()],
            )
            .unwrap(),
            "--done naming the head must consume despite a bundled --pending-add"
        );
        // Without an explicit completion flag, the bare do[#id] head is NOT
        // consumed by the diff alone (#queue-strike-on-halt).
        assert!(
            !should_consume_queue_prompt_for_write(&doc, Some(baseline), &current, &[]).unwrap(),
            "bare do[#id] head needs an explicit completion flag"
        );
    }
    #[test]
    fn replayed_closeout_never_consumes_an_annotated_do_directive() {
        // `#annotateddirective` (agent-doc-bugs.md, 2026-09-29): the operator
        // amended `do [#editorauth2]` with a note. The `#editorauth1` closeout
        // replayed after its own head was already struck, asked for a free-text
        // budget, and positional consumption struck `#editorauth2` because the
        // note made it read as free text. Its backlog item stayed open.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue -->\n",
            "- ~~do [#editorauth1]~~\n",
            "- do [#editorauth2]: ensure plugin parity\n",
            "- do [#editorauth3]\n",
            "<!-- /agent:queue -->\n",
        );
        for budget in [0, 1] {
            assert!(
                plan_queue_prompt_consumption_with_snapshot_and_count(
                    &doc,
                    content,
                    None,
                    &["editorauth1".to_string()],
                    budget,
                )
                .unwrap()
                .is_none(),
                "budget {budget}: an annotated directive is consumed only by its own done id"
            );
        }
        let planned = plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            content,
            None,
            &["editorauth2".to_string()],
            0,
        )
        .unwrap()
        .expect("`--done editorauth2` consumes the annotated directive");
        assert_eq!(
            planned.consumed_text,
            "do [#editorauth2]: ensure plugin parity"
        );
        assert!(planned.new_document.contains("- do [#editorauth3]\n"));
    }

    #[test]
    fn done_id_closeout_never_eats_an_unrelated_free_text_head() {
        // #qftnodoneeat: `--done <id>` proves nothing about a free-text head --
        // a free-text head carries no id, so it can never be the head that id
        // resolved. Consuming it anyway silently deleted operator work; when it
        // was the last head the queue also drained and flipped `queue: stop`.
        assert_eq!(done_ids_free_text_budget(&["qheadnest".to_string()]), 0);
        assert_eq!(done_ids_free_text_budget(&[]), 1);
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue -->\n",
            "- tmux pane auto-sync is still extremely slow when switching documents. Fix it.\n",
            "<!-- /agent:queue -->\n",
        );

        assert!(
            plan_queue_prompt_consumption_with_snapshot_and_count(
                &doc,
                content,
                None,
                &["qheadnest".to_string()],
                0,
            )
            .unwrap()
            .is_none(),
            "a done-id closeout must leave an unrelated free-text head queued"
        );

        // A caller that DOES carry free-text proof (the response path) still
        // consumes it — the budget, not the head shape, is what changed.
        let planned =
            plan_queue_prompt_consumption_with_snapshot_and_count(&doc, content, None, &[], 1)
                .unwrap()
                .expect("a proof-bearing free-text budget still consumes the head");
        assert!(planned.consumed_text.starts_with("tmux pane auto-sync"));

        // And the id-backed head a `--done` really did resolve is still consumed,
        // without touching the free-text head behind it.
        let mixed = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#foo] head work\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:queue -->\n",
            "- do [#foo]\n",
            "- tmux pane auto-sync is still extremely slow when switching documents. Fix it.\n",
            "<!-- /agent:queue -->\n",
        );
        let planned = plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            mixed,
            None,
            &["foo".to_string()],
            0,
        )
        .unwrap()
        .expect("the matching id-backed head is still consumed");
        assert_eq!(planned.consumed_texts, vec!["do [#foo]".to_string()]);
        assert_eq!(planned.remaining, 1, "the free-text head must survive");
    }

    #[test]
    /// GH #327 pass 3: the consume that empties a `loop` queue strikes the head
    /// in place instead of rewriting the body to nothing, in the document and
    /// the snapshot, so the scheduler sees completion evidence and the loop
    /// restore puts the item back byte-for-byte.
    fn draining_a_loop_queue_keeps_the_struck_head_for_the_restore() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let queues = |issues_body: &str| {
            format!(
                concat!(
                    "---\nqueue_active: true\n---\n\n",
                    "<!-- agent:queue subagents id=main -->\n",
                    "- ~~ship it~~\n",
                    "<!-- /agent:queue -->\n\n",
                    "<!-- agent:queue loop interval=\"1h\" id=issues -->\n",
                    "{}",
                    "<!-- /agent:queue -->\n",
                ),
                issues_body
            )
        };
        let content = queues("- poll issues\n");

        let planned = plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            &content,
            Some(&content),
            &[],
            1,
        )
        .unwrap()
        .expect("the loop head is consumed");
        assert_eq!(planned.consumed_text, "poll issues");
        assert!(planned.drained);
        for (label, text) in [
            ("document", &planned.new_document),
            ("snapshot", &planned.new_snapshot),
        ] {
            assert!(
                agent_doc_queue::queue_schedule::live_heads_for_queue(text, "issues")
                    .unwrap()
                    .is_empty(),
                "{label}: the head is consumed"
            );
            assert_eq!(
                agent_doc_queue::queue_schedule::completed_heads_for_queue(text, "issues").unwrap(),
                vec!["poll issues".to_string()],
                "{label}: the drain left the struck row behind"
            );
            let restored = agent_doc_queue::queue_schedule::plan_loop_restore_for_queue(
                text,
                "issues",
                &["poll issues".to_string()],
            )
            .unwrap()
            .expect("the restore re-appends the item");
            assert!(
                restored.contains(
                    "<!-- agent:queue loop interval=\"1h\" id=issues -->\n- poll issues\n<!-- /agent:queue -->"
                ),
                "{label}: restore round-trips: {restored}"
            );
        }
        assert!(
            planned
                .new_document
                .contains("<!-- agent:queue subagents id=main -->\n- ~~ship it~~\n"),
            "the sibling queue is untouched"
        );
    }

    #[test]
    fn draining_agent_run_leaves_one_inert_timestamped_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:run id=main go -->\n",
            "- finish release\n",
            "<!-- /agent:run -->\n",
        );

        let first = plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            content,
            Some(content),
            &[],
            1,
        )
        .unwrap()
        .expect("the final run head is consumed");
        assert!(first.drained);
        for (label, text) in [
            ("document", &first.new_document),
            ("snapshot", &first.new_snapshot),
        ] {
            assert_eq!(
                text.matches("- %% Queue completed and cleared at ").count(),
                1,
                "{label}: {text}"
            );
            let components = agent_doc_element::element::parse(text).unwrap();
            let run = agent_doc_queue::queue_set::component_for_id(text, &components, "main")
                .unwrap()
                .expect("run component");
            let entries = agent_doc_queue::document_queue::parse(run.content(text)).unwrap();
            assert!(
                agent_doc_queue::document_queue::prompts(&entries).is_empty(),
                "{label}: receipt must never become executable: {entries:#?}"
            );
        }

        let resumed = first
            .new_document
            .replacen("---\n", "---\nqueue: go\n", 1)
            .replace(
                "<!-- agent:run id=main -->",
                "<!-- agent:run id=main go -->",
            )
            .replace(
                "<!-- /agent:run -->",
                "- verify publication\n<!-- /agent:run -->",
            );
        let second = plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            &resumed,
            Some(&resumed),
            &[],
            1,
        )
        .unwrap()
        .expect("new work after the receipt remains executable");
        assert_eq!(second.consumed_text, "verify publication");
        assert_eq!(
            second
                .new_document
                .matches("- %% Queue completed and cleared at ")
                .count(),
            1,
            "the next drain replaces, rather than appends, the receipt: {}",
            second.new_document
        );
    }

    #[test]
    fn canonical_loop_strikes_each_item_then_resets_the_complete_pass() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:loop id=issues interval=\"1h\" -->\n",
            "- poll alpha\n",
            "- poll beta\n",
            "<!-- /agent:loop -->\n",
        );

        let first = plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            content,
            Some(content),
            &[],
            1,
        )
        .unwrap()
        .expect("the first loop item is consumed");
        assert_eq!(first.consumed_text, "poll alpha");
        assert_eq!(first.remaining, 1);
        assert!(!first.drained);
        for (label, text) in [
            ("document", &first.new_document),
            ("snapshot", &first.new_snapshot),
        ] {
            assert_eq!(
                agent_doc_queue::queue_schedule::completed_heads_for_queue(text, "issues").unwrap(),
                vec!["poll alpha".to_string()],
                "{label}: the completed item stays visibly struck for this pass"
            );
            assert_eq!(
                agent_doc_queue::queue_schedule::live_heads_for_queue(text, "issues").unwrap(),
                vec!["poll beta".to_string()],
                "{label}: the next item remains live until it completes"
            );
        }

        let second = plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            &first.new_document,
            Some(&first.new_snapshot),
            &[],
            1,
        )
        .unwrap()
        .expect("the final loop item is consumed");
        assert_eq!(second.consumed_text, "poll beta");
        assert_eq!(second.remaining, 0);
        assert!(second.drained);
        let roster = vec!["poll alpha".to_string(), "poll beta".to_string()];
        for (label, text) in [
            ("document", &second.new_document),
            ("snapshot", &second.new_snapshot),
        ] {
            assert_eq!(
                agent_doc_queue::queue_schedule::completed_heads_for_queue(text, "issues").unwrap(),
                roster,
                "{label}: the complete pass remains struck until the reset"
            );
            assert!(
                agent_doc_queue::queue_schedule::live_heads_for_queue(text, "issues")
                    .unwrap()
                    .is_empty(),
                "{label}: no item resets early"
            );

            let restored = agent_doc_queue::queue_schedule::plan_loop_restore_for_queue(
                text, "issues", &roster,
            )
            .unwrap()
            .expect("the complete pass resets atomically");
            assert_eq!(
                agent_doc_queue::queue_schedule::live_heads_for_queue(&restored, "issues").unwrap(),
                roster,
                "{label}: every item is live for the next interval"
            );
            assert!(
                agent_doc_queue::queue_schedule::completed_heads_for_queue(&restored, "issues")
                    .unwrap()
                    .is_empty(),
                "{label}: the reset removes every struck pass row"
            );
        }
    }

    #[test]
    fn keep_queue_retains_a_completed_prompt_tree_without_rerunning_it() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:run keep id=pull-request -->\n",
            "- Track pull request\n",
            "  - Open the pull request\n",
            "  - Merge after review\n",
            "<!-- /agent:run -->\n",
        );

        let mut current_document = content.to_string();
        let mut current_snapshot = content.to_string();
        let mut drained = false;
        for _ in 0..2 {
            let planned = plan_queue_prompt_consumption_with_snapshot_and_count(
                &doc,
                &current_document,
                Some(&current_snapshot),
                &[],
                1,
            )
            .unwrap()
            .expect("the next prompt-tree leaf is consumed");
            current_document = planned.new_document;
            current_snapshot = planned.new_snapshot;
            drained = planned.drained;
            if drained {
                break;
            }
        }
        assert!(drained, "{current_document}");
        for (label, text) in [
            ("document", &current_document),
            ("snapshot", &current_snapshot),
        ] {
            assert!(
                text.contains("- Track pull request\n"),
                "{label}: the parent remains visible and unstruck: {text}"
            );
            assert!(
                !text.contains("~~Track pull request~~"),
                "{label}: the parent must remain unstruck: {text}"
            );
            assert!(
                text.contains("~~Open the pull request~~"),
                "{label}: {text}"
            );
            assert!(text.contains("~~Merge after review~~"), "{label}: {text}");
            assert!(
                agent_doc_queue::queue_schedule::live_heads_for_queue(text, "pull-request")
                    .unwrap()
                    .is_empty(),
                "{label}: retained rows must not become live again: {text}"
            );
        }
    }

    #[test]
    /// The done-id consume path honors explicit `keep` on both runnable marker
    /// spellings and the retention implied by `agent:loop`; an ordinary run
    /// replaces its drained work with the inert completion receipt.
    fn done_id_drain_keeps_struck_rows_for_every_public_keep_queue() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        for (marker, attrs, keeps) in [
            ("run", "keep id=issues", true),
            ("queue", "keep id=issues", true),
            ("loop", "id=issues", true),
            ("run", "id=issues", false),
        ] {
            let content = format!(
                "---\nqueue_active: true\n---\n\n<!-- agent:{marker} {attrs} -->\n- do [#ping]\n<!-- /agent:{marker} -->\n"
            );
            let planned = plan_queue_prompt_consumption_with_snapshot_and_count(
                &doc,
                &content,
                Some(&content),
                &["ping".to_string()],
                1,
            )
            .unwrap()
            .expect("the done id consumes its head");
            assert!(planned.drained, "{marker} {attrs}");
            for text in [&planned.new_document, &planned.new_snapshot] {
                let completed =
                    agent_doc_queue::queue_schedule::completed_heads_for_queue(text, "issues")
                        .unwrap();
                assert_eq!(!completed.is_empty(), keeps, "{marker} {attrs}: {text}");
                assert!(
                    agent_doc_queue::queue_schedule::live_heads_for_queue(text, "issues")
                        .unwrap()
                        .is_empty(),
                    "{marker} {attrs}"
                );
                if marker == "run" && !keeps {
                    assert!(
                        text.contains("- %% Queue completed and cleared at "),
                        "ordinary run drain must stay visible: {text}"
                    );
                }
            }
        }
    }

    #[test]
    fn dependent_second_queue_consumes_without_mutating_drained_predecessor() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue id=release-a subagents -->\n",
            "~~- publish A~~\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:queue id=release-b after=release-a -->\n",
            "- organize B\n",
            "<!-- /agent:queue -->\n",
        );

        let planned =
            plan_queue_prompt_consumption_with_snapshot_and_count(&doc, content, None, &[], 1)
                .unwrap()
                .expect("release-b is runnable once release-a is drained");

        assert_eq!(planned.consumed_text, "organize B");
        assert_eq!(planned.remaining, 0);
        assert!(planned.drained);
        assert!(
            planned.node_ops.is_empty(),
            "later queue uses exact-span fallback"
        );
        assert!(planned.new_document.contains(
            "<!-- agent:queue id=release-a subagents -->\n~~- publish A~~\n<!-- /agent:queue -->"
        ));
        assert!(
            planned.new_document.contains(
                "<!-- agent:queue id=release-b after=release-a -->\n<!-- /agent:queue -->"
            )
        );
        let (frontmatter, _) = frontmatter::parse(&planned.new_document).unwrap();
        assert_ne!(frontmatter.queue_active, Some(true));
    }

    /// `#closeoutduplicatedcommit`: the tracked-work `--done` strike projection
    /// strikes the queue heads and leaves the response cell byte-identical. The
    /// cycle's own consumption planner still echoes the same heads, so only the
    /// tracked-work transition changed.
    #[test]
    fn tracked_work_strike_projection_strikes_heads_without_a_response_echo() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("bugs.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let exchange = "### Re: batch integrated\n\n**Done.** Merged.\n";
        let content = format!(
            "---\nqueue_active: true\n---\n\n<!-- agent:exchange -->\n{exchange}<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n- do [#alpha]\n- do [#beta]\n- do [#gamma]\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, &content).unwrap();
        let done = ["alpha".to_string(), "beta".to_string()];

        let strike = plan_queue_completion_strike_projection(&doc, &content, &done)
            .unwrap()
            .expect("the done-id heads are struck");
        assert_eq!(
            strike.consumed_texts.len(),
            2,
            "{:?}",
            strike.consumed_texts
        );
        assert!(
            !strike.new_document.contains("- do [#alpha]"),
            "{}",
            strike.new_document
        );
        assert!(
            !strike.new_document.contains("- do [#beta]"),
            "{}",
            strike.new_document
        );
        assert!(
            strike.new_document.contains("- do [#gamma]"),
            "{}",
            strike.new_document
        );
        assert!(
            !strike.new_document.contains("> **Queue prompt:**"),
            "a tracked-work strike must not write into the response cell:\n{}",
            strike.new_document
        );
        assert!(strike.new_document.contains(&format!(
            "<!-- agent:exchange -->\n{exchange}<!-- /agent:exchange -->"
        )));

        let consumed =
            plan_queue_prompt_consumption_with_snapshot_and_count(&doc, &content, None, &done, 1)
                .unwrap()
                .expect("the cycle's own consumption plan");
        assert!(
            consumed
                .new_document
                .contains("> **Queue prompt:**\n>\n> do [#alpha]"),
            "the cycle's own consumption keeps #queue-prompt-echo-in-response:\n{}",
            consumed.new_document
        );
    }

    /// `#trackedworkftbudget` live shape (agent-doc-bugs.md
    /// cycle-1793042953867, 2026-10-26): the leading `🔄 release + publish`
    /// head, a later `📥 release + publish: …` row sharing its prefix, and a
    /// `--review-resolve` id that is not in the queue at all.
    const DEFERRED_RELEASE_DOC: &str = concat!(
        "---\nqueue_active: true\n---\n\n",
        "<!-- agent:exchange patch=append -->\n",
        "### Re: integration batch — opus\n\n",
        "> **Queue prompt:** release + publish\n\n",
        "**Deferred:** this release waits until the dispatched fixes land.\n\n",
        "> **Queue prompt:** release + publish: Include fixes for Issue 378-379 and the current 📥 items.\n\n",
        "**Deferred:** this waits for the dispatched fixes below.\n",
        "<!-- /agent:exchange -->\n\n",
        "<!-- agent:queue go -->\n",
        "- 🔄 release + publish\n",
        "- ☑️ [#subagent:onboarding#1] We need to work on making agent-doc easy to onboard.\n",
        "- 📥 release + publish: Include fixes for Issue 378-379 and the current 📥 items.\n",
        "<!-- /agent:queue -->\n",
    );

    const DEFERRED_RELEASE_RESPONSE: &str = concat!(
        "### Re: integration batch — opus\n\n",
        "> **Queue prompt:** release + publish\n\n",
        "**Deferred:** this release waits until the dispatched fixes land.\n\n",
        "> **Queue prompt:** release + publish: Include fixes for Issue 378-379 and the current 📥 items.\n\n",
        "**Deferred:** this waits for the dispatched fixes below.\n",
    );

    fn record_captured_response(doc: &Path, content: &str, response: &str) {
        agent_doc_cycle_state_io::start_preflight(doc, Some(content), Some(content)).unwrap();
        let state = agent_doc_cycle_state_io::load_with_closeout_projection(doc)
            .unwrap()
            .unwrap();
        let sha = agent_doc_hash::content_hash(response);
        agent_doc_cycle_state_io::append_response_captured_body(
            doc,
            agent_doc_cycle_state_io::CapturedResponseFactInput {
                cycle_id: &state.cycle_id,
                capture_id: &state.cycle_id,
                response_sha256: &sha,
                response_body: response,
                intent_body: None,
                mutation_plan_json: None,
                file_hash: None,
                snapshot_hash: None,
                baseline_content: None,
            },
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            doc,
            "test_capture",
            Some(content),
            Some(content),
            &sha,
            Some(&state.cycle_id),
        )
        .unwrap();
    }

    /// A tracked-work strike whose id is not in the queue proves nothing about
    /// the leading free-text head, and must never consume one the response
    /// quoted with a `**Deferred:**` paragraph (`#deferstrike`).
    #[test]
    fn tracked_work_strike_never_consumes_a_deferred_leading_free_text_head() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("bugs.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        std::fs::write(&doc, DEFERRED_RELEASE_DOC).unwrap();
        let review = ["layoutunprovenliveverify".to_string()];

        // Without a captured response nothing proves the head either.
        let plan =
            plan_queue_completion_strike_projection(&doc, DEFERRED_RELEASE_DOC, &review).unwrap();
        assert!(
            plan.is_none(),
            "an id outside the queue consumed a free-text head: {:?}",
            plan.as_ref().map(|plan| &plan.consumed_texts)
        );

        record_captured_response(&doc, DEFERRED_RELEASE_DOC, DEFERRED_RELEASE_RESPONSE);
        let plan =
            plan_queue_completion_strike_projection(&doc, DEFERRED_RELEASE_DOC, &review).unwrap();
        assert!(
            plan.is_none(),
            "the deferred leading head was consumed: {:?}",
            plan.as_ref().map(|plan| &plan.consumed_texts)
        );
    }

    /// `#fpecapturedresponse` + `#deferstrike`: a done-id closeout with a
    /// free-text budget (the skip-visible-guard closeout) may consume only
    /// heads its captured response answered, and a quote followed by a
    /// deferral is not an answer.
    #[test]
    fn count_consume_fence_keeps_a_quoted_and_deferred_head() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("bugs.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        std::fs::write(&doc, DEFERRED_RELEASE_DOC).unwrap();
        record_captured_response(&doc, DEFERRED_RELEASE_DOC, DEFERRED_RELEASE_RESPONSE);
        let plan = plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            DEFERRED_RELEASE_DOC,
            None,
            &["layoutunprovenliveverify".to_string()],
            1,
        )
        .unwrap();
        assert!(
            plan.is_none(),
            "the deferred leading head was consumed: {:?}",
            plan.as_ref().map(|plan| &plan.consumed_texts)
        );

        // The same head quoted and answered is still consumable.
        let answered = DEFERRED_RELEASE_RESPONSE.replace(
            "**Deferred:** this release waits until the dispatched fixes land.",
            "Released as v1.2.3 and published.",
        );
        record_captured_response(&doc, DEFERRED_RELEASE_DOC, &answered);
        let plan = plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            DEFERRED_RELEASE_DOC,
            None,
            &["layoutunprovenliveverify".to_string()],
            1,
        )
        .unwrap()
        .expect("an answered quote still proves the head");
        assert_eq!(plan.consumed_texts.len(), 1, "{:?}", plan.consumed_texts);
        assert!(
            plan.new_document.contains("~~release + publish~~")
                && plan
                    .new_document
                    .contains("- 📥 release + publish: Include fixes"),
            "only the answered head strikes, never its prefix-sharing sibling:\n{}",
            plan.new_document
        );
    }

    fn annotated_head_doc(exchange: &str) -> String {
        format!(
            "---\nqueue_active: true\n---\n\n<!-- agent:exchange -->\n{exchange}<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n- do [#sdkrestemitnative]: can the *.h files be generated from the contract as well?\n- do [#next]\n<!-- /agent:queue -->\n\n<!-- agent:backlog queue -->\n- [ ] [#next] next\n<!-- /agent:backlog -->\n"
        )
    }

    /// `#qheadannotation` backstop (sdk.md, 2026-10-02, no snapshot baseline so
    /// the revision fence could not see the mid-turn edit): consuming the id head
    /// keeps the unanswered operator annotation as its own queue line.
    #[test]
    fn done_id_consume_requeues_an_unanswered_head_annotation() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("sdk.md");
        let content = annotated_head_doc(
            "### Re: do #sdkrestemitnative\n\n> **Queue prompt:**\n>\n> do [#sdkrestemitnative]: can the *.h files be generated from the contract as well?\n\nDone as draft PR #50.\n",
        );
        std::fs::write(&doc, &content).unwrap();
        let outcome = super::consume_queue_prompts_with_outcome(
            &doc,
            &["sdkrestemitnative".to_string()],
            true,
            &TEST_EFFECTS,
        )
        .unwrap()
        .expect("the id head is still consumed");
        assert_eq!(outcome.consumed_count, 1);
        assert!(!outcome.drained);
        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(
            updated.contains(
                "- can the *.h files be generated from the contract as well?\n- do [#next]\n"
            ),
            "the operator annotation must survive as its own queue item: {updated}"
        );
        assert!(
            !updated.contains("- do [#sdkrestemitnative]: can"),
            "the id head itself is consumed: {updated}"
        );
    }

    #[test]
    fn done_id_consume_drops_nothing_extra_when_the_annotation_is_answered() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("sdk.md");
        let content = annotated_head_doc(
            "### Re: do #sdkrestemitnative\n\n> **Operator note:** can the *.h files be generated from the contract as well?\n\nYes, the headers are generated now.\n",
        );
        std::fs::write(&doc, &content).unwrap();
        super::consume_queue_prompts_with_outcome(
            &doc,
            &["sdkrestemitnative".to_string()],
            true,
            &TEST_EFFECTS,
        )
        .unwrap()
        .expect("the id head is consumed");
        let updated = std::fs::read_to_string(&doc).unwrap();
        let queue = updated
            .split("<!-- agent:queue -->")
            .nth(1)
            .and_then(|rest| rest.split("<!-- /agent:queue -->").next())
            .unwrap();
        assert!(
            !queue.contains("\n- can the *.h files"),
            "an answered annotation is not re-queued: {queue}"
        );
        assert!(queue.contains("- do [#next]"), "{queue}");
    }

    #[test]
    fn done_id_mark_requeues_an_unanswered_head_annotation() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("sdk.md");
        let content = annotated_head_doc("");
        std::fs::write(&doc, &content).unwrap();
        let marked = mark_completed_queue_prompts_for_done_ids(
            &doc,
            &["sdkrestemitnative".to_string()],
            true,
        )
        .unwrap();
        assert_eq!(marked, 1);
        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(
            updated.contains("- can the *.h files be generated from the contract as well?\n"),
            "{updated}"
        );
        assert!(updated.contains("~~do [#sdkrestemitnative]"), "{updated}");
    }

    #[test]
    fn done_id_marks_later_queue_prompt_completed_without_consuming_head() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- do [#head]\n",
            "- do [#opportunistic]\n",
            "- do [#tail]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let marked =
            mark_completed_queue_prompts_for_done_ids(&doc, &["opportunistic".to_string()], true)
                .unwrap();
        assert_eq!(marked, 1);

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(updated.contains("- do [#head]\n"), "{updated}");
        assert!(
            updated.contains("- ### ~~do [#opportunistic]~~\n"),
            "{updated}"
        );
        assert!(updated.contains("- do [#tail]\n"), "{updated}");
        let snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snapshot.contains("- ### ~~do [#opportunistic]~~\n"),
            "{snapshot}"
        );
    }

    #[test]
    fn done_id_syncs_snapshot_overlap_when_document_has_newer_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- do [#head]\n",
            "- do first copy [#duplicate]\n",
            "- do newer copy [#duplicate]\n",
            "<!-- /agent:queue -->\n",
        );
        let snapshot = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- do [#head]\n",
            "- do first copy [#duplicate]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let marked =
            mark_completed_queue_prompts_for_done_ids(&doc, &["duplicate".to_string()], true)
                .unwrap();
        assert_eq!(marked, 2);
        let updated = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(updated.matches("~~").count(), 4, "{updated}");
        let updated_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            updated_snapshot.contains("- ### ~~do first copy [#duplicate]~~\n"),
            "the independently matching snapshot item must still be synchronized: {updated_snapshot}"
        );
    }
    #[test]
    fn free_text_queue_head_detection() {
        // #free-text-queue-head-consume: a plain question typed into the queue
        // has no #id and is not a do-directive/preset/trigger → free text.
        let doc = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- Is tsift properly integrated into multi-crate architecture?\n",
            "- do [#foo]\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(
            queue_head_is_free_text_prompt(doc).unwrap(),
            "a no-#id queue head is free text and consumable by being answered"
        );
        // A bare do[#id] head is NOT free text (needs an explicit completion flag).
        assert!(!queue_head_is_free_text_prompt(HALT_QUEUE_DOC).unwrap());
        let pinned_do = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- :pushpin: do [#foo]\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(
            !queue_head_is_free_text_prompt(pinned_do).unwrap(),
            "a pinned do[#id] head is still id-backed, not free text"
        );
        // #qmisstrike: a bare `[#id]` head (no `do ` prefix) and a pin-prefixed
        // `:pushpin: [#id]` head are still id-backed. The repair free-text strike
        // guard delegates here, so these MUST classify as not-free-text or the
        // repair wrongly strikes the next open id-backed head by position.
        for head in [
            "- [#foo]\n",
            "- :pushpin: [#foo]\n",
            "- :round_pushpin: [#foo]\n",
        ] {
            let bracketed = format!(
                concat!(
                    "---\nqueue_active: true\n---\n\n",
                    "<!-- agent:queue auto -->\n",
                    "{}",
                    "<!-- /agent:queue -->\n",
                ),
                head
            );
            assert!(
                !queue_head_is_free_text_prompt(&bracketed).unwrap(),
                "a bare/pinned [#id] head {head:?} is id-backed, not free text"
            );
        }
        // GH #150: a #-token head that is NOT a registered preset and has no
        // open tracked-work owner is free text, so response evidence can strike
        // it instead of serving it forever.
        let preset = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- #spec-test-build-install-commit-push\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(queue_head_is_free_text_prompt(preset).unwrap());
        // Inactive queue → no head → not free text.
        let inactive = doc.replace("queue_active: true", "queue_active: false");
        assert!(!queue_head_is_free_text_prompt(&inactive).unwrap());

        // #free-text-queue-owner-consume: a free-text head that MENTIONS ids in
        // prose (but is not a pure id directive) is still free text — it has no
        // single id to `--done`, so it must complete on being answered. This is
        // the live repro head from src/sample-app/tasks/sampleorders.md.
        let id_mentioning = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- Approve [#shoptiers]. What are #next-steps?\n",
            "- do [#foo]\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(
            queue_head_is_free_text_prompt(id_mentioning).unwrap(),
            "a free-text head that merely mentions #ids must stay free text (consumable by being answered)"
        );

        // A leading action verb + bracketed id alone (`re [#id]`) is NOT a pure
        // `#id`/`[#id]`/`do [#id]` directive, so it is treated as free text and
        // completes on answer (it still has a single mentioned id, but the verb
        // makes it prose, not a bare directive).
        let verb_prefixed = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- Summarize the findings for #report and ship it\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(
            queue_head_is_free_text_prompt(verb_prefixed).unwrap(),
            "a prose head mentioning a single #id is still free text"
        );
    }
    /// `#qconsumenostrike` — a multiline `---`-fenced head renders without a
    /// `- ` bullet, so `markdown_ast::item_nodes` cannot address it while
    /// `parse_spans` can. Consuming it used to fall back to a positional
    /// whole-component re-render, which struck a NEIGHBOUR and silently marked
    /// unrun work complete (observed against `#c8tb` and `#orphandrain`).
    /// It must now fail closed, and must leave every other head untouched.
    #[test]
    fn multiline_head_is_addressable_and_strikes_without_touching_a_neighbour() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.md");
        let content = concat!(
            "---\nagent_doc_format: template\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: answered — opus\n\n",
            "> **Queue prompt:** I ran JB `Compact Exchange` but it did not compact.\n\n",
            "Handled.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue priority go -->\n",
            "---\n",
            "I ran JB `Compact Exchange` but it did not compact.\n",
            "```\nsome fenced error output\n```\n",
            "---\n",
            "- do [#neighbour]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&file, content).unwrap();

        let result =
            consume_free_text_queue_prompts_with_outcome(&file, 1, true, &TestQueueConsumeEffects);

        let outcome = result.expect("the multiline head must be AST-addressable");
        assert!(outcome.is_some(), "the multiline head should be consumed");

        // The critical property: the selected multiline head, and only that head,
        // crossed to the completed fence shape.
        let after = std::fs::read_to_string(&file).unwrap();
        assert!(
            after.contains(
                "~~~done\nI ran JB `Compact Exchange` but it did not compact.\n```\nsome fenced error output\n```\n~~~\n"
            ),
            "the multiline head must be struck: {after}"
        );
        assert!(
            after.contains("- do [#neighbour]"),
            "the neighbour head must remain unstruck: {after}"
        );
        assert!(
            !after.contains("- ~~do [#neighbour]~~"),
            "the neighbour must not be struck: {after}"
        );
    }

    /// `#qconsumespan`: recovered operator prose can be a real queue head even
    /// though it is not a standalone Markdown list/fence node. The queue parser
    /// already owns an exact span for that head; closeout must use that proof
    /// rather than wedging after the response has committed.
    #[test]
    fn recovered_unwrapped_fenced_head_consumes_by_exact_span_only() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.md");
        let prompt = concat!(
            "The document closeout is deferred, not lost. agent-doc respond reports ",
            "editor_projection_pending — the editor remains authoritative.\n",
            "```text\n",
            "queue consume: refusing to strike — target is not addressable\n",
            "```\n",
            "Please diagnose and fix the queue-consumption wedge."
        );
        let content = format!(
            concat!(
                "---\nagent_doc_format: template\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: queue recovery — opus\n\n",
                "> **Queue prompt:** {}\n\n",
                "Diagnosed and fixed.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue priority go -->\n",
                "{}\n",
                "---\n",
                "- do [#neighbour]\n",
                "<!-- /agent:queue -->\n",
            ),
            prompt, prompt
        );
        std::fs::write(&file, &content).unwrap();

        let result =
            consume_free_text_queue_prompts_with_outcome(&file, 1, true, &TestQueueConsumeEffects);
        let outcome = result.expect("the recovered head must be span-addressable");
        let outcome = outcome.expect("the recovered head should be consumed");
        assert_eq!(outcome.consumed_count, 1);
        assert!(
            outcome.node_ops.is_empty(),
            "an exact-span projection must not invent an AST node operation"
        );

        let after = std::fs::read_to_string(&file).unwrap();
        assert!(
            after.contains(&format!("~~~done\n{prompt}\n~~~\n- do [#neighbour]\n")),
            "the exact recovered head span must become one completed fence: {after}"
        );
        assert!(
            after.contains("- do [#neighbour]"),
            "the later queue head must remain active: {after}"
        );
        assert!(
            !after.contains("- ~~do [#neighbour]~~"),
            "the later queue head must not be consumed: {after}"
        );
    }

    #[test]
    fn prefixed_fenced_head_after_completed_row_consumes_as_single_head_and_drains() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.md");
        let prompt = concat!(
            "Please fix the backend closeout failure.\n",
            "```text\n",
            "- / 0 FAIL, diagnostic only\n",
            "2. #stale diagnostic only\n",
            "```"
        );
        let content = format!(
            concat!(
                "---\nagent_doc_format: template\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: queue recovery — opus\n\n",
                "> **Queue prompt:** {}\n\n",
                "Diagnosed and fixed.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue priority go -->\n",
                "- ~~do [#fixed]~~\n",
                "{}\n",
                "- \n",
                "<!-- /agent:queue -->\n",
            ),
            prompt, prompt
        );
        std::fs::write(&file, &content).unwrap();

        let outcome =
            consume_free_text_queue_prompts_with_outcome(&file, 1, true, &TestQueueConsumeEffects)
                .expect("the recovered head must be span-addressable")
                .expect("the recovered head should be consumed");
        assert_eq!(outcome.consumed_count, 1);
        assert_eq!(outcome.consumed_text, prompt);
        assert!(outcome.drained);

        let after = std::fs::read_to_string(&file).unwrap();
        assert!(
            !after.contains("queue:"),
            "a drain clears the control: {after}"
        );
    }

    #[test]
    fn registered_preset_head_is_strikeable_like_free_text() {
        // #qpresetstrike: a bare queue head that is a registered `prompt_presets`
        // token has no backlog row, so `--done <id>` fails and `queue consume`
        // used to route it there and wedge the head. With the preset registered in
        // frontmatter, it is a synthetic prompt completed by being answered →
        // free text, strikeable by `queue consume` and the finalize heuristic.
        let registered = concat!(
            "---\nqueue_active: true\n",
            "prompt_presets:\n",
            "  '#advance-review': Go through the review items.\n",
            "---\n\n",
            "<!-- agent:queue auto -->\n",
            "- #advance-review\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(
            queue_head_is_free_text_prompt(registered).unwrap(),
            "a registered preset-token head completes on being answered (free text)"
        );
        assert!(
            agent_doc_queue::queue_response::head_id_is_registered_preset(
                registered,
                "advance-review"
            )
        );

        // A registered preset token that ALSO names a tracked backlog id stays
        // id-backed (the tracked-item reap path wins).
        let preset_and_tracked = concat!(
            "---\nqueue_active: true\n",
            "prompt_presets:\n",
            "  '#advance-review': Go through the review items.\n",
            "---\n\n",
            "<!-- agent:queue auto -->\n",
            "- #advance-review\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#advance-review] tracked directive that shadows the preset name\n",
            "<!-- /agent:backlog -->\n",
        );
        assert!(
            !queue_head_is_free_text_prompt(preset_and_tracked).unwrap(),
            "a preset token that is also a tracked backlog id stays id-backed"
        );
        assert!(
            !agent_doc_queue::queue_response::head_id_is_registered_preset(
                preset_and_tracked,
                "advance-review"
            )
        );

        // An unregistered #-token is not a preset, but without an open
        // tracked-work owner it is a free-text head.
        let unregistered = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- #advance-review\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(queue_head_is_free_text_prompt(unregistered).unwrap());
        assert!(
            !agent_doc_queue::queue_response::head_id_is_registered_preset(
                unregistered,
                "advance-review"
            )
        );
    }

    #[test]
    fn qmisstrike_regression_refuses_reordered_id_backed_head_without_explicit_signal() {
        // #qmisstrike-regression: a stale free-text/head-reconciliation decision may
        // arrive after the live queue has been reordered onto an id-backed head. The
        // planner itself must refuse to strike that new head unless an explicit
        // --done/--pending-gate/--pending-edit id matched it.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: old free-text head\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto -->\n",
            "- do [#staleheaddupcontent]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#staleheaddupcontent] still-open tracked work\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = consume_queue_prompt_with_outcome(&doc).unwrap();
        assert!(
            outcome.is_none(),
            "planner must not consume an id-backed head without explicit id proof"
        );
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- do [#staleheaddupcontent]")
                && !result.contains("~do [#staleheaddupcontent]~"),
            "id-backed head must remain runnable:\n{result}"
        );
    }

    #[test]
    fn multi_head_plan_is_atomic_and_rebases_stale_snapshot_to_editor_queue() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: batch\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- editor head one\n",
            "- editor head two\n",
            "- do [#keep]\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:backlog -->\n- [ ] [#keep] still open\n<!-- /agent:backlog -->\n",
        );
        let stale_snapshot = content.replace("editor head one", "stale snapshot head");
        std::fs::write(&doc, content).unwrap();

        let plan = plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            content,
            Some(&stale_snapshot),
            &[],
            8,
        )
        .unwrap()
        .expect("leading free-text prefix should plan");

        assert_eq!(
            plan.consumed_texts,
            vec!["editor head one".to_string(), "editor head two".to_string()]
        );
        assert!(plan.new_document.contains("~editor head one~"));
        assert!(plan.new_document.contains("~editor head two~"));
        assert!(plan.new_document.contains("- do [#keep]"));
        assert!(
            !plan.new_snapshot.contains("stale snapshot head"),
            "snapshot is a projection and must rebase to the editor-authoritative queue"
        );
        assert!(plan.new_snapshot.contains("~editor head one~"));
        assert!(plan.save_snapshot);
    }

    #[test]
    fn queue_consume_records_proof_ledger_before_and_after_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let doc = root.join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: Run queued thing\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Active <!-- agent:active priority -->\n",
            "- **Queue** (1)\n",
            "  - `queue-free:stale` — Run queued thing\n",
            "    - **Status:** reported\n",
            "<!-- /agent:active -->\n\n",
            "<!-- agent:queue auto -->\n",
            "- ☑️ Run queued thing\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = consume_queue_prompt_force_disk(&doc)
            .unwrap()
            .expect("free-text head should be consumed");

        assert_eq!(outcome.consumed_text, "Run queued thing");
        assert_eq!(outcome.consumed_count, 1);
        assert!(outcome.drained);
        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(
            !updated.contains("- Run queued thing"),
            "drained queue head should be removed:\n{updated}"
        );
        assert!(
            !updated.contains("queue-free:stale") && !updated.contains("- **Status:** reported"),
            "the terminal consume successor must retire its stale active row: {updated}"
        );

        let canonical = doc.canonicalize().unwrap();
        let ledger_path = agent_doc_workflow_io::proof_ledger::proof_ledger_path(root, &canonical);
        let records =
            agent_doc_workflow_io::proof_ledger::read_operation_proofs(&ledger_path).unwrap();
        assert_eq!(records.len(), 2, "ledger records: {records:#?}");
        assert_eq!(
            records[0].operation_kind,
            agent_doc_workflow_io::proof_ledger::ProofOperationKind::QueueHead
        );
        assert_eq!(
            records[0].outcome,
            agent_doc_workflow_io::proof_ledger::ProofOutcome::Recorded
        );
        assert_eq!(
            records[0].proof_kind,
            agent_doc_workflow_io::proof_ledger::ProofEvidenceKind::QueueHeadIdentity
        );
        assert!(records[0].proof.contains("phase=before_mutation"));
        assert!(records[0].proof.contains("Run queued thing"));
        assert_eq!(
            records[0].content_hash,
            agent_doc_hash::content_hash("Run queued thing")
        );
        assert_eq!(
            records[1].operation_kind,
            agent_doc_workflow_io::proof_ledger::ProofOperationKind::QueueHead
        );
        assert_eq!(
            records[1].outcome,
            agent_doc_workflow_io::proof_ledger::ProofOutcome::Consumed
        );
        assert_eq!(
            records[1].proof_kind,
            agent_doc_workflow_io::proof_ledger::ProofEvidenceKind::WriteResult
        );
        assert_eq!(records[0].operation_id, records[1].operation_id);
        assert!(records[1].proof.contains("phase=after_mutation"));
        assert!(records[1].proof.contains("drained=true"));

        let node_id = outcome
            .node_ops
            .first()
            .expect("consumed queue head should carry a node op")
            .node_id
            .clone();
        let state_ledger =
            agent_doc_controller_io::project_controller::load_state_event_ledger(root)
                .expect("queue state events should reload from sqlite");
        let queue_events = state_ledger
            .events()
            .iter()
            .filter(|event| {
                matches!(
                    &event.fact,
                    agent_doc_state_backbone::StateFact::QueueHeadSelected { .. }
                        | agent_doc_state_backbone::StateFact::QueueHeadCompleted { .. }
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(queue_events.len(), 2, "queue events: {queue_events:#?}");
        assert!(
            matches!(
                &queue_events[0].fact,
                agent_doc_state_backbone::StateFact::QueueHeadSelected { node_key, .. }
                    if node_key == &node_id
            ),
            "first queue state event should select the consumed head: {queue_events:#?}"
        );
        assert!(
            matches!(
                &queue_events[1].fact,
                agent_doc_state_backbone::StateFact::QueueHeadCompleted { node_key, .. }
                    if node_key == &node_id
            ),
            "second queue state event should complete the consumed head: {queue_events:#?}"
        );

        let document_hash = crate::queue_consumption_proof::queue_state_document_hash(&canonical);
        let projection = state_ledger
            .project_document(&document_hash)
            .expect("queue state events should project for document");
        assert_eq!(projection.queue.active_head, None);
        assert!(
            projection.queue.completed_heads.contains(&node_id),
            "completed head should be tracked in typed queue projection: {projection:#?}"
        );
        let head = projection
            .queue
            .heads
            .get(&node_id)
            .expect("completed head should be present in typed queue heads");
        assert_eq!(
            head.phase,
            agent_doc_state_backbone::QueueHeadPhase::Completed
        );
        assert_eq!(head.backlog_id, None);
        assert_eq!(head.prompt_text.as_deref(), Some("Run queued thing"));
    }

    #[test]
    fn queue_consume_selects_next_remaining_head_in_typed_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let doc = root.join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: First queued thing\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto go -->\n",
            "- First queued thing\n",
            "- do [#nextitem]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#nextitem] next item\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = consume_queue_prompt_force_disk(&doc)
            .unwrap()
            .expect("first free-text head should be consumed");

        assert_eq!(outcome.consumed_text, "First queued thing");
        assert_eq!(outcome.remaining, 1);
        let old_node = outcome.node_ops[0].node_id.clone();
        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(
            !updated.contains("- First queued thing") && updated.contains("- do [#nextitem]"),
            "only the first head should be consumed:\n{updated}"
        );

        let next_node = queue_prompt_node_keys_for_count(&updated, 1)
            .unwrap()
            .keys
            .into_iter()
            .next()
            .expect("remaining head should have a node key");
        let document_hash =
            crate::queue_consumption_proof::queue_state_document_hash(&doc.canonicalize().unwrap());
        let state_ledger =
            agent_doc_controller_io::project_controller::load_state_event_ledger(root)
                .expect("queue state events should reload from sqlite");
        let projection = state_ledger
            .project_document(&document_hash)
            .expect("queue state events should project for document");
        assert!(
            projection.queue.completed_heads.contains(&old_node),
            "consumed head should be completed in typed projection: {projection:#?}"
        );
        assert_eq!(
            projection.queue.active_head.as_deref(),
            Some(next_node.as_str())
        );
        let next = projection
            .queue
            .heads
            .get(&next_node)
            .expect("remaining head should be selected in typed projection");
        assert_eq!(
            next.phase,
            agent_doc_state_backbone::QueueHeadPhase::Selected
        );
        assert_eq!(next.backlog_id.as_deref(), Some("nextitem"));
        assert_eq!(next.prompt_text.as_deref(), Some("do [#nextitem]"));
        assert!(next.drainable);
    }

    #[test]
    fn queue_consume_records_stop_fence_next_head_as_deferred_in_typed_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let doc = root.join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: First queued thing\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto -->\n",
            "- First queued thing\n",
            "--- stop\n",
            "- do [#nextitem]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#nextitem] next item\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = consume_queue_prompt_force_disk(&doc)
            .unwrap()
            .expect("first head should be consumed");

        assert_eq!(outcome.consumed_text, "First queued thing");
        assert_eq!(outcome.remaining, 1);
        let updated = std::fs::read_to_string(&doc).unwrap();
        let next_node = queue_prompt_node_keys_for_count(&updated, 1)
            .unwrap()
            .keys
            .into_iter()
            .next()
            .expect("remaining head should have a node key");
        let document_hash =
            crate::queue_consumption_proof::queue_state_document_hash(&doc.canonicalize().unwrap());
        let state_ledger =
            agent_doc_controller_io::project_controller::load_state_event_ledger(root)
                .expect("queue state events should reload from sqlite");
        let projection = state_ledger
            .project_document(&document_hash)
            .expect("queue state events should project for document");
        assert_eq!(projection.queue.active_head, None);
        let next = projection
            .queue
            .heads
            .get(&next_node)
            .expect("remaining head should be tracked in typed projection");
        assert_eq!(
            next.phase,
            agent_doc_state_backbone::QueueHeadPhase::Deferred
        );
        assert_eq!(next.defer_reason.as_deref(), Some("stop_fence"));
        assert_eq!(next.prompt_text.as_deref(), Some("do [#nextitem]"));
        assert!(!next.drainable);
    }

    #[test]
    fn queue_consume_reconciles_diverged_snapshot_instead_of_bailing() {
        // #finalize-divergence-orphans-committed-head / IPC-CRDT resilience: when
        // the post-merge document queue diverges from the snapshot queue (a
        // concurrent user/editor edit the CRDT merge already reconciled), consume
        // must RECONCILE (the merged document wins) and strike the head — not
        // hard-bail and orphan the unstruck head. Regression for the divergence
        // error hit repeatedly under live editor races.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: do the thing\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- do the thing\n",
            "- user added later\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        // Snapshot diverges: same head, but missing the concurrently-added item.
        let snap = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: do the thing\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- do the thing\n",
            "<!-- /agent:queue -->\n",
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snap,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = consume_queue_prompt_force_disk(&doc)
            .expect("consume must not bail on a reconcilable divergence");
        assert!(outcome.is_some(), "the answered head should be consumed");
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- ### ~~do the thing~~"),
            "head must be struck after reconcile:\n{result}"
        );
        assert!(
            result.contains("- user added later"),
            "the concurrently-added item must be preserved (document wins):\n{result}"
        );
        let snap_result = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap_result.contains("- ### user added later"),
            "snapshot must adopt the reconciled document queue:\n{snap_result}"
        );
    }
    #[test]
    fn queue_consume_head_divergence_consumes_document_head_despite_dropped_queue_evidence() {
        // Snapshot sidecars are recovery-only. If the document head diverges from
        // the snapshot head, the visible document remains authoritative even when
        // older dropped-queue evidence exists.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: handle the new live-buffer request\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- handle the new live-buffer request\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        // Snapshot carries the OLD head (the live user addition was not absorbed).
        let snap = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: handle the old request\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- handle the old request\n",
            "<!-- /agent:queue -->\n",
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snap,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // Record the live-buffer drift evidence for the document head.
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snap), Some(content)).unwrap();
        agent_doc_cycle_state_io::record_dropped_queue_prompts(
            &doc,
            &["handle the new live-buffer request".to_string()],
        )
        .unwrap();

        let outcome = consume_queue_prompt_force_disk(&doc)
            .expect("snapshot divergence must not hard-bail")
            .expect("document head should be consumed");
        assert_eq!(outcome.consumed_text, "handle the new live-buffer request");
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            !result.contains("- handle the new live-buffer request"),
            "the document queue head must be consumed:\n{result}"
        );
        let snap_result = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !snap_result.contains("- handle the old request")
                && snap_result.contains("handle the new live-buffer request"),
            "the stale snapshot queue must rebase to the editor-authoritative consume result:\n{snap_result}"
        );
        let ops_log =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            ops_log.contains("snapshot_recovery_warning")
                && ops_log.contains("snapshot head prompts"),
            "the snapshot rebase must be logged for forensics:\n{ops_log}"
        );
    }

    /// `#fpecapturedresponse`: a replayed write whose done-id head is already
    /// struck falls through to the count path. It may consume only the free-text
    /// heads the cycle's captured response actually quotes, never the operator
    /// items that became current after the turn.
    #[test]
    fn count_consume_requires_the_captured_response_to_answer_each_free_text_head() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("fpe.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: what an admin can do\n\nAnswer.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- ~~do [#awsapproval]~~\n",
            "- Configure the SBX + STG to have 16 vCPUs.\n",
            "- I can't login.\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        let record = |response: &str| {
            agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
            let state = agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .unwrap();
            let sha = agent_doc_hash::content_hash(response);
            agent_doc_cycle_state_io::append_response_captured_body(
                &doc,
                agent_doc_cycle_state_io::CapturedResponseFactInput {
                    cycle_id: &state.cycle_id,
                    capture_id: &state.cycle_id,
                    response_sha256: &sha,
                    response_body: response,
                    intent_body: None,
                    mutation_plan_json: None,
                    file_hash: None,
                    snapshot_hash: None,
                    baseline_content: None,
                },
            )
            .unwrap();
            agent_doc_cycle_state_io::mark_response_captured(
                &doc,
                "test_capture",
                Some(content),
                Some(content),
                &sha,
                Some(&state.cycle_id),
            )
            .unwrap();
        };

        // The replayed response answered a different, already-struck prompt.
        record(concat!(
            "### Re: what an admin can do\n\n",
            "> **Queue prompt:**\n>\n> Is this something an admin can solve?\n\n",
            "Answer.\n",
        ));
        let plan = plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            content,
            None,
            &["awsapproval".to_string()],
            2,
        )
        .unwrap();
        assert!(
            plan.is_none(),
            "unanswered operator heads were consumed: {:?}",
            plan.as_ref().map(|plan| &plan.consumed_texts)
        );

        // A response that quotes only the first head consumes only that head.
        record(concat!(
            "### Re: vCPUs\n\n",
            "> **Queue prompt:**\n>\n> Configure the SBX + STG to have 16 vCPUs.\n\n",
            "Configured.\n",
        ));
        let plan = plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            content,
            None,
            &["awsapproval".to_string()],
            2,
        )
        .unwrap()
        .expect("the answered head is consumed");
        assert_eq!(plan.consumed_texts.len(), 1, "{:?}", plan.consumed_texts);
        assert!(
            plan.new_document.contains("- I can't login.\n"),
            "{}",
            plan.new_document
        );
    }

    /// `#ftstrikeclaimedmention` (agent-doc-bugs.md 2026-10-09 ~19:27): the
    /// leading free-text consume struck the coordinator-claimed
    /// `#gh-fix .../218` head of a status response that never answered it, and
    /// synthesized a `> **Queue prompt:**` echo for it. A claimed head is
    /// consumed (and echoed) only when the agent's own captured response
    /// carries an exact, undeferred echo of it.
    #[test]
    fn leading_consume_never_takes_or_echoes_a_claimed_head_without_exact_agent_echo() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("bugs.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let head = "#gh-fix https://github.com/btakita/agent-doc/issues/218";
        let content = concat!(
            "---\nqueue_active: true\nprompt_presets:\n  '#gh-fix': fix then close\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: GH #227 and #228 dispatched\n\nStatus.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- #gh-fix https://github.com/btakita/agent-doc/issues/218\n",
            "- #gh-fix https://github.com/btakita/agent-doc/issues/221\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        crate::queue_claim::claim(&doc, head, "coordinator:pr222-integration", 3600).unwrap();
        let record = |response: &str| {
            agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
            let state = agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .unwrap();
            let sha = agent_doc_hash::content_hash(response);
            agent_doc_cycle_state_io::append_response_captured_body(
                &doc,
                agent_doc_cycle_state_io::CapturedResponseFactInput {
                    cycle_id: &state.cycle_id,
                    capture_id: &state.cycle_id,
                    response_sha256: &sha,
                    response_body: response,
                    intent_body: None,
                    mutation_plan_json: None,
                    file_hash: None,
                    snapshot_hash: None,
                    baseline_content: None,
                },
            )
            .unwrap();
            agent_doc_cycle_state_io::mark_response_captured(
                &doc,
                "test_capture",
                Some(content),
                Some(content),
                &sha,
                Some(&state.cycle_id),
            )
            .unwrap();
        };

        // A status response that only mentions the claimed head (and quotes the
        // shared preset body) consumes nothing and embeds no echo.
        record(concat!(
            "### Re: GH #227 and #228 dispatched\n\n",
            "Both new `#gh-fix` heads (\"fix then close\") are claimed. ",
            "GH #218 and GH #221 wait on PR #222.\n",
        ));
        let plan =
            plan_queue_prompt_consumption_with_snapshot_and_count(&doc, content, None, &[], 1)
                .unwrap();
        assert!(
            plan.is_none(),
            "a claimed head was consumed by a mention: {:?}",
            plan.as_ref().map(|plan| &plan.consumed_texts)
        );

        // An exact echo followed by a deferral is not an answer either.
        record(concat!(
            "### Re: GH 218\n\n",
            "> **Queue prompt:** #gh-fix https://github.com/btakita/agent-doc/issues/218\n\n",
            "**Deferred:** waits on the Remote Dev proof for PR 222.\n",
        ));
        assert!(
            plan_queue_prompt_consumption_with_snapshot_and_count(&doc, content, None, &[], 1)
                .unwrap()
                .is_none(),
            "a deferred echo keeps the claimed head queued"
        );

        // The agent's own exact echo of the claimed head still consumes it.
        record(concat!(
            "### Re: GH 218\n\n",
            "> **Queue prompt:** #gh-fix https://github.com/btakita/agent-doc/issues/218\n\n",
            "PR 222 merged with the Remote Dev proof; GH 218 closed.\n",
        ));
        let plan =
            plan_queue_prompt_consumption_with_snapshot_and_count(&doc, content, None, &[], 1)
                .unwrap()
                .expect("an exact agent echo consumes the claimed head");
        assert_eq!(plan.consumed_texts, vec![head.to_string()]);
        assert!(
            plan.new_document
                .contains("- #gh-fix https://github.com/btakita/agent-doc/issues/221\n"),
            "{}",
            plan.new_document
        );

        // A released claim returns the head to ordinary closeout semantics.
        crate::queue_claim::release(&doc, head).unwrap();
        record("### Re: GH #227 and #228 dispatched\n\nStatus.\n");
        assert!(
            plan_queue_prompt_consumption_with_snapshot_and_count(&doc, content, None, &[], 1)
                .unwrap()
                .is_some(),
            "an unclaimed head keeps the generic closeout consume"
        );
    }

    #[test]
    fn queue_consume_uses_document_head_when_snapshot_diverges() {
        // The visible document head is the turn target. A stale snapshot may warn
        // and skip sidecar sync, but it must not retarget consumption.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: handle the old request\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- test\n",
            "- handle the old request\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        let snap = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: handle the old request\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- handle the old request\n",
            "<!-- /agent:queue -->\n",
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snap,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_cycle_state_io::start_preflight(&doc, Some(snap), Some(content)).unwrap();
        agent_doc_cycle_state_io::record_dropped_queue_prompts(&doc, &["test".to_string()])
            .unwrap();

        let outcome = consume_queue_prompt_force_disk(&doc)
            .expect("consume must not hard-bail on snapshot divergence")
            .expect("document head should be consumed");
        assert_eq!(outcome.consumed_text, "test");

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- ### ~~test~~"),
            "document head must be consumed in place:\n{result}"
        );
        assert!(
            result.contains("- handle the old request"),
            "following document queue item must stay live:\n{result}"
        );
        let snap_result = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap_result.contains("- ### handle the old request")
                && !snap_result.contains("- ### test"),
            "diverged recovery snapshot must not retarget the hot path:\n{snap_result}"
        );
    }

    #[test]
    fn queue_consume_head_divergence_without_evidence_warns_and_consumes_document_head() {
        // Snapshot sidecars are not a hot-path source of truth. Even without
        // dropped-queue evidence, a stale snapshot mismatch warns and the document
        // head is consumed.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: handle the new live-buffer request\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- handle the new live-buffer request\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        let snap = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: handle the old request\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- handle the old request\n",
            "<!-- /agent:queue -->\n",
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snap,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        // No cycle_state dropped-queue evidence recorded.

        let outcome = consume_queue_prompt_force_disk(&doc)
            .expect("snapshot divergence must not hard-bail")
            .expect("document head should be consumed");
        assert_eq!(outcome.consumed_text, "handle the new live-buffer request");
        let ops_log =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            ops_log.contains("snapshot_recovery_warning")
                && ops_log.contains("snapshot head prompts"),
            "snapshot mismatch must be logged for recovery diagnostics:\n{ops_log}"
        );
    }

    #[test]
    fn strike_orphan_id_backed_queue_head_writes_detached_disk_without_listener() {
        // #orphanqhead: an id-backed head whose backing backlog item was reaped
        // (absent from agent:backlog) is undrainable — `queue consume` rejects it
        // and `--done` is a no-op. With no editor listener or live sidecar, the
        // escape hatch writes the guarded detached disk replica.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: prior\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto -->\n",
            "- do [#orphangone]\n",
            "- do [#liveone]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#liveone] still open and drainable\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let keys = id_backed_head_node_keys(content, "orphangone").unwrap();
        assert_eq!(keys.len(), 1, "the orphaned head must be targetable");
        assert!(strike_orphan_id_backed_queue_head(&doc, "orphangone").unwrap());
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("~~do [#orphangone]~~"),
            "detached disk strike should mark the orphaned head:\n{result}"
        );
        assert!(
            result.contains("- do [#liveone]\n"),
            "drainable open id head must remain queued:\n{result}"
        );
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(snap, result, "detached disk strike must update snapshot");
    }

    /// `#strikeretires`: the orphan `queue consume --id` strike closes the
    /// row's visible completion cell in the document and snapshot. The full
    /// response receipt intentionally survives: editor convergence alone is
    /// not the commit/archive proof required to authorize response GC.
    #[test]
    fn orphan_id_strike_retires_cell_but_retains_full_response_receipt() {
        // `#strikeonestamp`: every wall-clock read advances one second, so the
        // snapshot assertion below fails on every run if the strike stamps the
        // document and the snapshot separately, not only when a real second
        // boundary falls between the two reads.
        super::TEST_TICKING_WALL_CLOCK.with(|clock| clock.set(Some(1_800_000_000)));
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("s.md");
        let item = "do [#orphangone]";
        let owner = "subagent:orphangone";
        let shell = |exchange: &str, queue: &str| {
            format!(
                concat!(
                    "---\nqueue_active: true\n---\n\n",
                    "<!-- agent:exchange patch=append -->\n{exchange}<!-- /agent:exchange -->\n\n",
                    "<!-- agent:queue go -->\n{queue}<!-- /agent:queue -->\n\n",
                    "<!-- agent:backlog -->\n- [ ] [#liveone] still open\n<!-- /agent:backlog -->\n",
                ),
                exchange = exchange,
                queue = queue,
            )
        };
        std::fs::write(&doc, shell("", &format!("- {item}\n- do [#liveone]\n"))).unwrap();
        let (_, claimed) = crate::queue_claim::claim(&doc, item, owner, 600).unwrap();
        let running = crate::queue_claim::start_attempt(
            &doc,
            item,
            owner,
            "/root/orphangone",
            600,
            claimed.generation,
        )
        .unwrap();
        let cell = agent_doc_document::subagent_completion::cell_with_response(
            &running.owner,
            &running.item_text,
            &crate::queue_claim::completion_feedback_key(&running).unwrap(),
            "Done; the backlog item was reaped.",
        )
        .unwrap();
        let reported_prose =
            crate::queue_claim::report_attempt(&doc, item, Some(running.generation)).unwrap();
        // `#reportedcloseoutfacts`: the worker declared a prose-only result.
        crate::queue_lineage::record_prose_only(&doc, &reported_prose, "test prose result")
            .unwrap();
        crate::claim_release_receipt::capture_response_for_attempt(
            &doc,
            item,
            running.generation,
            "Done; the backlog item was reaped.",
        )
        .unwrap();
        crate::claim_release_receipt::release(
            &doc,
            item,
            crate::claim_release_receipt::ReleaseKind::Reported,
        )
        .unwrap();
        let content = shell(
            &format!("{cell}\n\n### Re: prior — opus\n\nDone.\n"),
            &format!("- ☑️ [#{owner}#1] {item}\n- do [#liveone]\n"),
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        assert_eq!(
            crate::claim_release_receipt::load(&doc)
                .unwrap()
                .receipts
                .len(),
            1
        );

        assert!(strike_orphan_id_backed_queue_head(&doc, "orphangone").unwrap());

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains(&format!("~~{item}~~")), "{result}");
        assert!(
            !result.contains(&cell),
            "the struck row's cell retires:\n{result}"
        );
        assert!(
            result.contains("### Re: prior — opus\n\nDone.\n"),
            "{result}"
        );
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(snap, result, "the snapshot retires the same cell");
        assert_eq!(
            crate::claim_release_receipt::load(&doc)
                .unwrap()
                .receipts
                .len(),
            1,
            "a strike cannot GC the full response without commit/archive proof"
        );

        let readded = result.replace("- do [#liveone]\n", &format!("- {item}\n- do [#liveone]\n"));
        assert!(crate::queue_claim::completion_evidence_head_texts(&readded).is_empty());
        let payload = agent_doc_queue::queue_sync_payload::project_document_queue_sync(
            doc.display().to_string(),
            agent_doc_queue::queue_sync_payload::QueueSyncDocumentScope::Current,
            &readded,
            None,
            &[],
        )
        .unwrap();
        assert!(payload.pending.iter().any(|row| row.item.contains(item)));
        assert!(payload.reported_checkmark.is_empty());
    }

    /// `#strikeretires`: the controller's answered-head projection
    /// (`answered_free_text_projection`) retires the struck row's completion
    /// cell in its target. The accepted editor target does not retire the
    /// full-response receipt until a future commit/archive receipt proves its
    /// indexed path and checksum.
    #[test]
    fn controller_answered_strike_retires_cell_but_retains_full_response_receipt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("s.md");
        let item = "release + publish";
        let owner = "subagent:release_publish_patch";
        let shell = |exchange: &str, queue: &str| {
            format!(
                concat!(
                    "---\nqueue_active: true\n---\n\n",
                    "<!-- agent:exchange patch=append -->\n{exchange}<!-- /agent:exchange -->\n\n",
                    "<!-- agent:queue go -->\n{queue}<!-- /agent:queue -->\n",
                ),
                exchange = exchange,
                queue = queue,
            )
        };
        std::fs::write(&doc, shell("", &format!("- {item}\n- later work\n"))).unwrap();
        let (_, claimed) = crate::queue_claim::claim(&doc, item, owner, 600).unwrap();
        let running = crate::queue_claim::start_attempt(
            &doc,
            item,
            owner,
            "/root/release",
            600,
            claimed.generation,
        )
        .unwrap();
        let cell = agent_doc_document::subagent_completion::cell_with_response(
            &running.owner,
            &running.item_text,
            &crate::queue_claim::completion_feedback_key(&running).unwrap(),
            "Released 0.35.500.",
        )
        .unwrap();
        crate::queue_claim::report_attempt(&doc, item, Some(running.generation)).unwrap();
        crate::claim_release_receipt::capture_response_for_attempt(
            &doc,
            item,
            running.generation,
            "Released 0.35.500.",
        )
        .unwrap();
        crate::claim_release_receipt::release(
            &doc,
            item,
            crate::claim_release_receipt::ReleaseKind::Reported,
        )
        .unwrap();
        let content = shell(&format!("{cell}\n"), &format!("- {item}\n- later work\n"));
        std::fs::write(&doc, &content).unwrap();
        let response = format!(
            "### Re: release — opus\n\n> **Queue prompt:** {item}\n\nReleased and verified.\n"
        );

        let projected = agent_doc_queue::queue_consume::project_answered_free_text_strike(
            &content,
            &response,
            Some(&content),
        )
        .unwrap()
        .expect("the answered row projects a strike target");
        assert!(
            !projected.target_content.contains(&cell),
            "{}",
            projected.target_content
        );
        std::fs::write(&doc, &projected.target_content).unwrap();
        crate::claim_release_receipt::retire_struck_by_successor_or_warn(
            &doc,
            &content,
            &projected.target_content,
            "answered_free_text_projection",
        );
        assert_eq!(
            crate::claim_release_receipt::load(&doc)
                .unwrap()
                .receipts
                .len(),
            1,
            "accepted editor projection cannot substitute for a commit/archive GC receipt"
        );

        let readded = projected
            .target_content
            .replace("- later work\n", &format!("- later work\n- {item}\n"));
        std::fs::write(&doc, &readded).unwrap();
        assert!(crate::queue_claim::completion_evidence_head_texts(&readded).is_empty());
        let payload = agent_doc_queue::queue_sync_payload::project_document_queue_sync(
            doc.display().to_string(),
            agent_doc_queue::queue_sync_payload::QueueSyncDocumentScope::Current,
            &readded,
            None,
            &[],
        )
        .unwrap();
        assert!(payload.pending.iter().any(|row| row.item.contains(item)));
        assert!(payload.reported_checkmark.is_empty());
    }

    /// Claim `item` for `owner`, bind a worker, and report it without
    /// releasing: the `report-complete` state, where the `Reported` attempt
    /// stays in the claim ledger for integration (no release receipt).
    fn reported_claim_kept_for_integration(doc: &Path, item: &str, owner: &str) {
        let (_, claimed) = crate::queue_claim::claim(doc, item, owner, 600).unwrap();
        let running =
            crate::queue_claim::start_attempt(doc, item, owner, "/root/w", 600, claimed.generation)
                .unwrap();
        let reported_prose =
            crate::queue_claim::report_attempt(doc, item, Some(running.generation)).unwrap();
        // `#reportedcloseoutfacts`: the worker declared a prose-only result.
        crate::queue_lineage::record_prose_only(doc, &reported_prose, "test prose result").unwrap();
        let ledger = crate::queue_claim::load_ledger(doc).unwrap();
        assert_eq!(ledger.claims.len(), 1);
        assert_eq!(
            ledger.claims[0].state,
            agent_doc_queue::queue_claim::QueueClaimState::Reported
        );
        assert!(
            crate::claim_release_receipt::load(doc)
                .unwrap()
                .receipts
                .is_empty()
        );
    }

    /// `readded` projects `item` as pending `📥`, never `☑️` or `🔄`.
    fn assert_readded_row_projects_pending(doc: &Path, readded: &str, item: &str) {
        std::fs::write(doc, readded).unwrap();
        let payload = agent_doc_queue::queue_sync_payload::project_document_queue_sync(
            doc.display().to_string(),
            agent_doc_queue::queue_sync_payload::QueueSyncDocumentScope::Current,
            readded,
            None,
            &[],
        )
        .unwrap();
        assert!(payload.pending.iter().any(|row| row.item.contains(item)));
        assert!(payload.reported_checkmark.is_empty());
    }

    /// `#strikeretires` (found by the completion-cell retirement fix,
    /// 2026-10-26): a `Reported` attempt kept in the claim ledger for
    /// integration outlived the orphan `queue consume --id` strike until the
    /// next closeout prune, so an operator re-add of the same `[#id]` before
    /// then projected `☑️` from the claim. The strike now ends the attempt.
    #[test]
    fn orphan_id_strike_ends_a_reported_claim_so_a_readded_row_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("s.md");
        let item = "do [#orphanreported]";
        let owner = "subagent:orphanreported";
        let shell = |queue: &str| {
            format!(
                concat!(
                    "---\nqueue_active: true\n---\n\n",
                    "<!-- agent:exchange patch=append -->\n### Re: prior — opus\n\nDone.\n<!-- /agent:exchange -->\n\n",
                    "<!-- agent:queue go -->\n{queue}<!-- /agent:queue -->\n\n",
                    "<!-- agent:backlog -->\n- [ ] [#liveone] still open\n<!-- /agent:backlog -->\n",
                ),
                queue = queue,
            )
        };
        std::fs::write(&doc, shell(&format!("- {item}\n- do [#liveone]\n"))).unwrap();
        reported_claim_kept_for_integration(&doc, item, owner);
        let content = shell(&format!("- ☑️ [#{owner}#1] {item}\n- do [#liveone]\n"));
        std::fs::write(&doc, &content).unwrap();

        assert!(strike_orphan_id_backed_queue_head(&doc, "orphanreported").unwrap());

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains(&format!("~~{item}~~")), "{result}");
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty(),
            "the strike ends the reported claim"
        );
        let readded = result.replace("- do [#liveone]\n", &format!("- {item}\n- do [#liveone]\n"));
        assert_readded_row_projects_pending(&doc, &readded, item);
    }

    /// `#strikeretires`: the controller's answered-head projection ends the
    /// struck row's `Reported` attempt once its target is accepted, so a
    /// later row with the same text projects `📥`, not `☑️`. A running attempt
    /// on another row is untouched.
    #[test]
    fn controller_answered_strike_ends_a_reported_claim_so_a_readded_row_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("s.md");
        let item = "release + publish";
        let owner = "subagent:release_publish_patch";
        let shell = |queue: &str| {
            format!(
                concat!(
                    "---\nqueue_active: true\n---\n\n",
                    "<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n\n",
                    "<!-- agent:queue go -->\n{queue}<!-- /agent:queue -->\n",
                ),
                queue = queue,
            )
        };
        std::fs::write(&doc, shell(&format!("- {item}\n- later work\n"))).unwrap();
        reported_claim_kept_for_integration(&doc, item, owner);
        let (_, later) =
            crate::queue_claim::claim(&doc, "later work", "subagent:later", 600).unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            "later work",
            "subagent:later",
            "/root/later",
            600,
            later.generation,
        )
        .unwrap();
        let content = shell(&format!("- ☑️ [#{owner}#1] {item}\n- later work\n"));
        std::fs::write(&doc, &content).unwrap();
        let response = format!(
            "### Re: release — opus\n\n> **Queue prompt:** {item}\n\nReleased and verified.\n"
        );

        let projected = agent_doc_queue::queue_consume::project_answered_free_text_strike(
            &content,
            &response,
            Some(&content),
        )
        .unwrap()
        .expect("the answered row projects a strike target");
        std::fs::write(&doc, &projected.target_content).unwrap();
        crate::claim_release_receipt::retire_struck_by_successor_or_warn(
            &doc,
            &content,
            &projected.target_content,
            "answered_free_text_projection",
        );
        let claims = crate::queue_claim::load_ledger(&doc).unwrap().claims;
        assert_eq!(
            claims
                .iter()
                .map(|claim| claim.item_text.as_str())
                .collect::<Vec<_>>(),
            vec!["later work"],
            "only the struck row's reported claim ends"
        );
        assert_eq!(
            claims[0].state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );

        let readded = projected
            .target_content
            .replace("- later work\n", &format!("- later work\n- {item}\n"));
        assert_readded_row_projects_pending(&doc, &readded, item);
    }

    /// The orphan `queue consume --id` strike of a claimed row with no
    /// completion cell to retire strikes only the work text: the lifecycle
    /// marker and exact-attempt owner annotation never land inside the strike.
    #[test]
    fn orphan_id_strike_of_claimed_row_strikes_only_the_work_text() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: prior\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:run id=\"main\" priority go -->\n",
            "- ☑️ [#subagent:owner#1] do [#orphanclaimed]\n",
            "- do [#tail]\n",
            "<!-- /agent:run -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        assert!(strike_orphan_id_backed_queue_head(&doc, "orphanclaimed").unwrap());
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- ### ~~do [#orphanclaimed]~~\n- do [#tail]\n"),
            "the strike wraps only the work text:\n{result}"
        );
        assert!(
            !result.contains("~~☑️") && !result.contains("subagent:owner"),
            "no lifecycle marker or owner annotation survives the strike:\n{result}"
        );
    }
    #[test]
    fn strike_orphan_id_backed_queue_head_refuses_open_backlog_item() {
        // The escape hatch must NOT desync live work: an id still naming an OPEN
        // backlog item has a real `--done` drain path and must be refused.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- do [#stillopen]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#stillopen] genuine open work\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let err = strike_orphan_id_backed_queue_head(&doc, "stillopen").unwrap_err();
        assert!(
            err.to_string().contains("OPEN backlog item"),
            "must refuse to strike an open backlog id: {err}"
        );
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- do [#stillopen]") && !result.contains("~~do [#stillopen]~~"),
            "open backlog head must remain runnable:\n{result}"
        );
    }

    #[test]
    fn id_consume_modes_route_bare_bracketed_colon_note_to_bare_consume() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- [#todo-a]: note\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:todo -->\n",
            "- [ ] [#todo-a] tracked only as a todo\n",
            "<!-- /agent:todo -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let expected_command = format!("agent-doc queue consume {}", doc.display());

        let orphan_err = strike_orphan_id_backed_queue_head(&doc, "todo-a")
            .expect_err("--id must refuse a free-text colon note");
        assert!(orphan_err.to_string().contains("free-text"), "{orphan_err}");
        assert!(
            orphan_err.to_string().contains(&expected_command),
            "--id refusal must name the bare consume command: {orphan_err}"
        );

        let ack_err = acknowledge_open_id_backed_queue_head(&doc, "todo-a")
            .expect_err("--ack-id must refuse a free-text colon note");
        assert!(ack_err.to_string().contains("free-text"), "{ack_err}");
        assert!(
            ack_err.to_string().contains(&expected_command),
            "--ack-id refusal must name the bare consume command: {ack_err}"
        );
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            content,
            "both refused id modes must leave the free-text head untouched"
        );
    }

    #[test]
    fn queue_consume_uses_node_keys_to_preserve_duplicate_prompt_identity() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: duplicate prose\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- duplicate prose\n",
            "- duplicate prose\n",
            "- keep\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = consume_queue_prompt_force_disk(&doc)
            .expect("node-keyed queue consume should handle duplicates")
            .expect("the answered duplicate head should be consumed");

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains(
                "- ### ~~duplicate prose~~ — auto-struck: addressed this cycle ⟦addressed-at:"
            ) && result.contains("Z⟧\n- duplicate prose\n- keep\n"),
            "only the first duplicate prompt should be struck:\n{result}"
        );
        assert_eq!(outcome.consumed_count, 1);
        assert_eq!(outcome.node_ops.len(), 1);
        assert_eq!(outcome.node_ops[0].component, "queue");
        assert_eq!(outcome.node_ops[0].op, "consume");
        assert!(
            outcome.node_ops[0].node_id.starts_with("queue:")
                && outcome.node_ops[0].node_id.contains(":ft-"),
            "node op should carry the queue node key, got {:?}",
            outcome.node_ops[0]
        );
        assert_eq!(
            outcome.node_ops[0].to_json()["op"].as_str(),
            Some("consume")
        );
    }

    fn nested_duplicate_plan(queue_body: &str) -> QueueConsumptionPlan {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("nested-duplicate.md");
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n",
                "### Re: nested duplicate\n\nDone.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue go -->\n",
                "{}",
                "<!-- /agent:queue -->\n",
            ),
            queue_body
        );
        plan_queue_prompt_consumption_with_snapshot_and_count(
            &doc,
            &content,
            Some(&content),
            &[],
            1,
        )
        .unwrap()
        .expect("one nested duplicate should be consumed")
    }

    #[test]
    fn consuming_same_leaf_under_parent_a_echoes_a_and_preserves_parent_b() {
        let plan = nested_duplicate_plan(concat!(
            "- Parent A\n",
            "  - same leaf\n",
            "- Parent B\n",
            "  - same leaf\n",
        ));

        assert!(
            plan.new_document.contains("> Parent A: same leaf"),
            "the response must retain the consumed occurrence's full vector:\n{}",
            plan.new_document
        );
        assert!(
            plan.new_document.contains("- Parent B\n  - same leaf\n"),
            "consuming A must leave the identical B occurrence live:\n{}",
            plan.new_document
        );
        assert_eq!(plan.new_document.matches("  - same leaf\n").count(), 1);
    }

    #[test]
    fn consuming_same_leaf_under_parent_b_echoes_b_and_preserves_parent_a() {
        let plan = nested_duplicate_plan(concat!(
            "- Parent B\n",
            "  - same leaf\n",
            "- Parent A\n",
            "  - same leaf\n",
        ));

        assert!(
            plan.new_document.contains("> Parent B: same leaf"),
            "the response must retain the second occurrence's full vector:\n{}",
            plan.new_document
        );
        assert!(
            plan.new_document.contains("- Parent A\n  - same leaf\n"),
            "consuming B must leave the identical A occurrence live:\n{}",
            plan.new_document
        );
    }

    #[test]
    fn drained_nested_leaf_echo_uses_preconsume_three_level_vector() {
        let plan =
            nested_duplicate_plan(concat!("- Grandparent\n", "  - Parent\n", "    - leaf\n",));

        assert!(
            plan.new_document.contains("> Grandparent: Parent: leaf"),
            "removing the drained queue tree must not erase response ancestry:\n{}",
            plan.new_document
        );
    }

    #[test]
    fn consume_decision_strikes_answered_free_text_head() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let head =
            "JB `Run Agent Doc` on a `queue: stop` + `agent:queue go` doc should start the queue.";
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: JB Run Agent Doc should start the queue\n\nFixed in route.rs.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- JB `Run Agent Doc` on a `queue: stop` + `agent:queue go` doc should start the queue.\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        let response = format!(
            "### Re: JB Run Agent Doc should start the queue\n\n> **Queue prompt:** {head}\n\nFixed."
        );
        // baseline == current (no new exchange prompt this cycle), and the
        // response quotes this exact free-text head, so it may be consumed.
        assert!(
            queue_consumption_allowed_for_response(&doc, Some(content), content, &response, &[],)
                .unwrap(),
            "an answered free-text head must be consumed on successful closeout"
        );
    }

    #[test]
    fn consume_decision_keeps_deferred_free_text_head_despite_completion_signals() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: older\n\nOld response.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- #upgrade\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        let response = concat!(
            "### Re: #upgrade to 0.35.471\n\n",
            "> **Queue prompt:** #upgrade\n\n",
            "**Deferred:** claimed as `subagent:upgrade471`. It starts after this response commits.",
        );

        assert!(
            !queue_consumption_allowed_for_response(
                &doc,
                Some(content),
                content,
                response,
                &["upgrade".to_string()],
            )
            .unwrap(),
            "a documented deferral must veto echo- and completion-id-based consumption"
        );
    }

    #[test]
    fn consume_decision_keeps_free_text_head_without_exact_response_proof() {
        // #qstrikework: a generic repair/recovery response must not consume the
        // current free-text queue head merely because the response body is non-empty.
        // The response has to quote/target this exact head in the same way the
        // free-text strike pass proves answered heads.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: earlier repair prompt\n\nNarrowed the repair path.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- Queue items are being struck without being worked on.\n",
            "- do [#operatorverify]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();

        assert!(
            !queue_consumption_allowed_for_response(
                &doc,
                Some(content),
                content,
                "### Re: earlier repair prompt\n\nRepaired the interrupted closeout state.",
                &[],
            )
            .unwrap(),
            "a free-text head must stay queued when this response never quotes it"
        );
    }
    // ---- #ftstrike: position-independent answered free-text head strike ----

    const FTSTRIKE_RESPONSE: &str = concat!(
        "### Re: two reports — opus\n\n",
        "> **Queue prompts:**\n",
        "> - JB `Run Agent Doc` is stalled on this document when I tried to start the queue run. No notification.\n",
        "> - My free-text queue items are not immediately struck as if they are addressed.\n\n",
        "Triaged both.\n",
    );

    #[test]
    fn answered_free_text_heads_selected_behind_id_backed_head() {
        // The exact regression: two free-text reports sit BEHIND an unfinished
        // `do [#fullboundary]` id head. The response answers both. The selector must
        // return the two free-text node keys and NOT the id-backed head.
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- do [#fullboundary]\n",
            "- :pushpin: JB `Run Agent Doc` is stalled on this document when I tried to start the queue run. No notification.\n",
            "- :pushpin: My free-text queue items are not immediately struck as if they are addressed.\n",
            "<!-- /agent:queue -->\n",
        );
        let keys = answered_free_text_head_node_keys(content, FTSTRIKE_RESPONSE, None).unwrap();
        assert_eq!(
            keys.len(),
            2,
            "both answered free-text heads behind the id head must be selected: {keys:?}"
        );
        // The id-backed `do [#fullboundary]` head must never be selected by this pass.
        assert!(
            !keys.iter().any(|k| k.contains("fullboundary")),
            "id-backed head must not be struck by the free-text pass: {keys:?}"
        );
    }

    #[test]
    fn answered_free_text_head_not_struck_when_response_calls_it_untouched() {
        // `#ftstrikedefer`, from the real 2026-08-03 loss on haiven-dev.md: the
        // response quoted the operator's head AND said it was untouched, and the
        // echo alone still struck it — silently marking unrun work complete.
        let head = "fpe-embedding.md was exploratory. Please make a new md file to explain the case why we don't want to embed.";
        let content = format!(
            "---\nqueue_active: true\n---\n\n<!-- agent:queue go -->\n- {head}\n<!-- /agent:queue -->\n"
        );
        let deferring_response = format!(
            "### Re: two things — opus\n\n\
             > **Queue prompt:**\n> {head}\n\n\
             Your new queue head is queued and untouched — it needs a `> **Queue prompt:**` echo \
             to be consumed, which the next cycle will do.\n"
        );
        let keys = answered_free_text_head_node_keys(&content, &deferring_response, None).unwrap();
        assert!(
            keys.is_empty(),
            "a head the response itself calls untouched must not be struck: {keys:?}"
        );

        // Control: the same quoted head, actually answered, still strikes.
        let answering_response = format!(
            "### Re: two things — opus\n\n\
             > **Queue prompt:**\n> {head}\n\n\
             Wrote `docs/case-against-embedding.md` and `docs/fpe-deployment-tradeoffs.md`, \
             and recorded the thread-pool sweep results.\n"
        );
        let struck =
            answered_free_text_head_node_keys(&content, &answering_response, None).unwrap();
        assert_eq!(
            struck.len(),
            1,
            "a genuinely answered head must still be struck: {struck:?}"
        );
    }

    #[test]
    fn answered_free_text_head_not_struck_when_absent_from_baseline() {
        // #qstrikeexplain Phase 2: the operator is TYPING a new queue line this turn.
        // It is answered by the response (it fuzzy-matches a quoted prompt) but is
        // NOT present in the stable pre-turn baseline, so it must NOT be struck —
        // it defers to the cycle that actually answers it.
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- :pushpin: My free-text queue items are not immediately struck as if they are addressed.\n",
            "<!-- /agent:queue -->\n",
        );
        // Baseline (pre-turn) does NOT contain that head — it first appeared this turn.
        let baseline = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- some entirely different earlier queue line about another topic\n",
            "<!-- /agent:queue -->\n",
        );
        // Without the gate the head IS selected (answered).
        let ungated = answered_free_text_head_node_keys(content, FTSTRIKE_RESPONSE, None).unwrap();
        assert_eq!(ungated.len(), 1, "answered head selected without the gate");
        // With the baseline gate the in-flight head is deferred (not struck).
        let gated =
            answered_free_text_head_node_keys(content, FTSTRIKE_RESPONSE, Some(baseline)).unwrap();
        assert!(
            gated.is_empty(),
            "a head absent from the pre-turn baseline must not be struck: {gated:?}"
        );
    }

    #[test]
    fn answered_free_text_head_struck_when_present_in_baseline() {
        // #qstrikeexplain Phase 2: a stable head the operator authored in a PRIOR
        // turn (present in the baseline) and answered this turn is still struck —
        // the gate only defers brand-new in-flight heads, never legitimate ones.
        let head = "- :pushpin: My free-text queue items are not immediately struck as if they are addressed.\n";
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
        );
        let content = format!("{content}{head}<!-- /agent:queue -->\n");
        // Baseline contains the SAME head (cosmetic differences must not matter).
        let baseline = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- My free-text queue items are not immediately struck as if they are addressed.\n",
            "<!-- /agent:queue -->\n",
        );
        let gated =
            answered_free_text_head_node_keys(&content, FTSTRIKE_RESPONSE, Some(baseline)).unwrap();
        assert_eq!(
            gated.len(),
            1,
            "a baseline-present answered head must still be struck: {gated:?}"
        );
    }

    #[test]
    fn marker_head_requires_exact_response_evidence_bugautostruck() {
        // #bugautostruck: `🚧` records selection, not completion. The reported
        // security-client and FPE-research heads were selected but ignored in
        // their responses, then incorrectly struck as "answered this cycle."
        // Even when the head existed before the turn, unrelated response prose
        // must leave it active.
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- 🚧 My free-text queue items are not immediately struck as if they are addressed.\n",
            "<!-- /agent:queue -->\n",
        );
        let baseline = content;
        let prose_only = "### Re: fixed it — opus\n\nI addressed the queue-strike behavior and shipped the fix.\n";
        assert!(
            !agent_doc_queue::queue_response::free_text_head_answered_by_response(
                prose_only,
                "🚧 My free-text queue items are not immediately struck as if they are addressed."
            ),
            "precondition: a plain-prose response must NOT prose-match the head"
        );
        let keys = answered_free_text_head_node_keys(content, prose_only, Some(baseline)).unwrap();
        assert!(
            keys.is_empty(),
            "a selected-but-unanswered 🚧 head must remain active: {keys:?}"
        );
    }

    #[test]
    fn answered_attested_worker_head_struck_when_absent_from_baseline() {
        // Exact worker-attempt authority plus exact current-response evidence
        // may consume a head atomically even when it arrived after the pre-turn
        // baseline. The 🚧 projection alone is not authority.
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- 🚧 My free-text queue items are not immediately struck as if they are addressed.\n",
            "<!-- /agent:queue -->\n",
        );
        let baseline = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- some entirely different earlier queue line about another topic\n",
            "<!-- /agent:queue -->\n",
        );
        let head = "My free-text queue items are not immediately struck as if they are addressed.";
        let gated = agent_doc_queue::queue_consume::answered_free_text_head_node_keys_with_claims(
            content,
            FTSTRIKE_RESPONSE,
            Some(baseline),
            &[head.to_string()],
        )
        .unwrap();
        assert_eq!(
            gated.len(),
            1,
            "an exactly answered, attested worker head may close despite a late baseline: {gated:?}"
        );
        assert!(
            answered_free_text_head_node_keys(content, FTSTRIKE_RESPONSE, Some(baseline))
                .unwrap()
                .is_empty(),
            "the same cosmetic marker without durable attempt authority must fail closed"
        );
    }

    #[test]
    fn id_backed_marker_head_not_struck_by_free_text_pass_qheadstrikeauto() {
        // P4: an id-backed head carrying the 🚧 marker is reaped via `--done`, never
        // by the free-text auto-strike — even though it is the drain target. The
        // marker path only ever strikes FREE-TEXT marker heads.
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- 🚧 do [#fullboundary]\n",
            "<!-- /agent:queue -->\n",
        );
        let prose_only = "### Re: did the work — opus\n\nImplemented #fullboundary.\n";
        let keys = answered_free_text_head_node_keys(content, prose_only, None).unwrap();
        assert!(
            keys.is_empty(),
            "an id-backed 🚧 marker head must not be struck by the free-text pass: {keys:?}"
        );
    }

    #[test]
    fn unowned_bare_hash_head_is_struck_by_exact_response_echo_gh150() {
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- #advance-review\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#different-work] still open\n",
            "<!-- /agent:backlog -->\n",
        );
        let response = concat!(
            "### Re: advance review — opus\n\n",
            "> **Queue prompt:** #advance-review\n\n",
            "Reviewed the available work.\n",
        );

        let keys = answered_free_text_head_node_keys(content, response, Some(content)).unwrap();
        assert_eq!(
            keys.len(),
            1,
            "an exact queue-prompt echo must close the unowned bare #id once: {keys:?}"
        );
    }

    #[test]
    fn queue_prompt_text_is_free_text_classification() {
        let content =
            "---\nqueue_active: true\n---\n<!-- agent:queue -->\n- x\n<!-- /agent:queue -->\n";
        assert!(!queue_prompt_text_is_free_text(
            content,
            "do [#fullboundary]"
        ));
        assert!(queue_prompt_text_is_free_text(content, "#orphanqhead"));
        assert!(queue_prompt_text_is_free_text(
            content,
            "My free-text queue items are not immediately struck as if they are addressed."
        ));
    }

    #[test]
    fn free_text_strike_resolves_editor_content_before_document_lock() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        std::fs::write(&doc, "---\nqueue_active: false\n---\n").unwrap();
        let effects = TrackingStrikeEffects::default();

        let struck = super::strike_answered_free_text_queue_heads(
            &doc,
            "### Re: answer\n\nDone.\n",
            false,
            &effects,
        )
        .unwrap();

        assert_eq!(struck, 0);
        assert_eq!(effects.current_reads.load(Ordering::SeqCst), 1);
        assert_eq!(effects.force_disk_reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn commit_seam_free_text_strike_never_reads_controller_content() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        std::fs::write(&doc, "---\nqueue_active: false\n---\n").unwrap();
        let effects = TrackingStrikeEffects::default();

        let struck = super::strike_answered_free_text_queue_heads(
            &doc,
            "### Re: answer\n\nDone.\n",
            true,
            &effects,
        )
        .unwrap();

        assert_eq!(struck, 0);
        assert_eq!(effects.current_reads.load(Ordering::SeqCst), 0);
        assert_eq!(effects.force_disk_reads.load(Ordering::SeqCst), 1);
    }

    /// `#subagentinlineveto` (live, haiven-dev sdk-demo.md 2026-10-28T03:22Z):
    /// under `<!-- agent:run priority subagents go -->` preflight listed the
    /// PR #74 leaf for dispatch, the coordinator fixed it inline and echoed it,
    /// and the closeout struck it as done. The row must stay queued (and be
    /// reported) until a worker claim backs it.
    #[test]
    fn subagentinlineveto_closeout_keeps_an_inline_answered_dispatch_row_queued() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("sdk-demo.md");
        let response = concat!(
            "### Re: PR 74 links — opus\n\n",
            "> **Queue prompt:** https://github.com/example/docs/pull/74/changes\n",
            ">   - The ADR links are malformed.\n\n",
            "Fixed and pushed: every link is inline now.\n",
        );
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n{}\n<!-- /agent:exchange -->\n\n",
                "## Run <!-- agent:run priority subagents go -->\n",
                "- 📥 https://github.com/example/docs/pull/74/changes\n",
                "  - The ADR links are malformed.\n",
                "<!-- /agent:run -->\n",
            ),
            response,
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        assert_eq!(
            crate::subagent_dispatch::inline_answer_vetoed_heads_for_content(&doc, &content),
            vec![
                "https://github.com/example/docs/pull/74/changes: The ADR links are malformed."
                    .to_string(),
                "The ADR links are malformed.".to_string(),
            ],
            "the unclaimed leaf is owned by the subagents dispatch"
        );

        let struck = strike_answered_free_text_queue_heads(&doc, response, true).unwrap();
        assert_eq!(struck, 0, "an inline answer must not close a subagents row");
        let updated = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(updated, content, "the row stays queued for dispatch");
        let ops =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            ops.contains("queue_subagent_inline_answer_refused")
                && ops.contains("#subagentinlineveto"),
            "the refusal must be loud in ops.log:\n{ops}"
        );

        // Once a worker claim backs the row, the coordinator's echo of the
        // worker's result closes it as before (`#claimstrike`).
        crate::queue_claim::claim(
            &doc,
            "The ADR links are malformed.",
            "subagent:pr74-links",
            3600,
        )
        .unwrap();
        assert!(
            crate::subagent_dispatch::inline_answer_vetoed_heads_for_content(&doc, &content)
                .is_empty(),
            "a claimed row is worker-backed"
        );
        let struck = strike_answered_free_text_queue_heads(&doc, response, true).unwrap();
        assert_eq!(struck, 1, "a worker-backed row strikes on its echo");
    }

    #[test]
    fn committed_heading_replay_preserves_unclaimed_subagent_work() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("session.md");
        let head = "Audit the release checklist";
        let content = format!(
            "<!-- agent:exchange -->\n### Re: {head}\n\nThe checklist passed.\n<!-- /agent:exchange -->\n\n\
             <!-- agent:run subagents go -->\n- {head}\n<!-- /agent:run -->\n"
        );
        let replay = format!("### Re: {head}\n\n> **Queue prompt:** {head}\n\nDone.\n");
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let struck = strike_free_text_heads_answered_by_committed_heading_replay(
            &doc,
            &replay,
            &TEST_EFFECTS,
        )
        .unwrap();
        assert_eq!(struck, 0);
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops.contains("queue_subagent_inline_answer_refused"));

        crate::queue_claim::claim(&doc, head, "subagent:checklist", 3600).unwrap();
        let struck = strike_free_text_heads_answered_by_committed_heading_replay(
            &doc,
            &replay,
            &TEST_EFFECTS,
        )
        .unwrap();
        assert_eq!(
            struck, 1,
            "a worker-backed row still strikes on both proofs"
        );
    }

    #[test]
    fn strike_answered_free_text_heads_strikes_behind_id_head_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n{}\n<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue go -->\n",
                "- do [#fullboundary]\n",
                "- :pushpin: JB `Run Agent Doc` is stalled on this document when I tried to start the queue run. No notification.\n",
                "- :pushpin: My free-text queue items are not immediately struck as if they are addressed.\n",
                "<!-- /agent:queue -->\n",
            ),
            FTSTRIKE_RESPONSE,
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let struck = strike_answered_free_text_queue_heads(&doc, FTSTRIKE_RESPONSE, true).unwrap();
        assert_eq!(struck, 2, "both answered free-text heads must be struck");

        let updated = std::fs::read_to_string(&doc).unwrap();
        // The id head stays runnable (not struck); the two free-text heads are struck.
        assert!(
            updated.contains("- do [#fullboundary]\n"),
            "id-backed head must remain unstruck:\n{updated}"
        );
        assert!(
            updated.matches("~~").count() >= 4,
            "two heads struck => four ~~ markers:\n{updated}"
        );
        // `#qstrikenote`: each struck free-text head carries the deterministic
        // auto-struck explanation, on the queue line itself — NOT in exchange.
        assert_eq!(
            updated
                .matches("— auto-struck: answered this cycle (#ftstrike)")
                .count(),
            2,
            "both struck heads must carry exactly one auto-struck note:\n{updated}"
        );
        // The note lives outside the strike wrapper, after the closing `~~`.
        assert!(
            updated.contains("~~ — auto-struck: answered this cycle (#ftstrike)"),
            "note must sit outside the ~~…~~ wrapper:\n{updated}"
        );
        assert_eq!(
            updated.matches("⟦addressed-at:").count(),
            2,
            "both newly struck rows retain a durable addressed-at annotation:\n{updated}"
        );
        // Idempotent: a second pass strikes nothing more and adds no second note.
        let again = strike_answered_free_text_queue_heads(&doc, FTSTRIKE_RESPONSE, true).unwrap();
        assert_eq!(again, 0, "already-struck heads must not be re-struck");
        let after_again = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(
            after_again
                .matches("— auto-struck: answered this cycle (#ftstrike)")
                .count(),
            2,
            "the note must not be duplicated on re-strike:\n{after_again}"
        );
        assert_eq!(
            after_again.matches("⟦addressed-at:").count(),
            2,
            "the addressed-at annotation must not be duplicated on re-strike:\n{after_again}"
        );
        // Zero-drift: nothing was written into an exchange component.
        let exchange = element::parse(&after_again)
            .unwrap()
            .into_iter()
            .find(|component| component.name == "exchange")
            .unwrap();
        assert!(
            !exchange.content(&after_again).contains("auto-struck"),
            "the auto-strike note must never target exchange:\n{after_again}"
        );
    }

    #[test]
    fn exact_echo_strikes_bare_bracketed_colon_note_after_done_head() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let response = concat!(
            "### Re: todo note -- codex\n\n",
            "> **Queue prompt:** [#todo-a]: note\n\n",
            "Handled the note.\n",
        );
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n{}\n<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue go -->\n",
                "- do [#work]\n",
                "- [#todo-a]: note\n",
                "- do [#later]\n",
                "<!-- /agent:queue -->\n\n",
                "<!-- agent:backlog -->\n",
                "- [ ] [#work] tracked work\n",
                "- [ ] [#later] later tracked work\n",
                "<!-- /agent:backlog -->\n\n",
                "<!-- agent:todo -->\n",
                "- [ ] [#todo-a] tracked only as a todo\n",
                "<!-- /agent:todo -->\n",
            ),
            response,
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let completed =
            mark_completed_queue_prompts_for_done_ids(&doc, &["work".to_string()], true).unwrap();
        assert_eq!(completed, 1, "the tracked head should close first");
        let struck = strike_answered_free_text_queue_heads(&doc, response, true).unwrap();
        assert_eq!(struck, 1, "the exact echo should close the colon note");

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(updated.contains("~~do [#work]~~"), "{updated}");
        assert!(
            updated.contains("~~[#todo-a]: note~~ — auto-struck: answered this cycle (#ftstrike)"),
            "the colon note must be struck through the free-text path: {updated}"
        );
        assert!(updated.contains("- do [#later]"), "{updated}");
    }

    /// `#claimstrike` fixture (live, 2026-10-05): the coordinator claimed a
    /// free-text head for a subagent (`agent-doc queue claim --owner
    /// subagent:altshiftmenu`), the subagent finished, and the coordinator's
    /// response echoed the head as its `> **Queue prompt:**`.
    const CLAIMSTRIKE_HEAD: &str =
        "Alt+Shift+Menu does not open the agent-doc action menu in the JB plugin";

    fn claimstrike_doc(dir: &Path, response: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(dir.join(".agent-doc")).unwrap();
        let doc = dir.join("claimstrike.md");
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n{}\n<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue go -->\n",
                "- {}\n",
                "- do [#laterwork]\n",
                "<!-- /agent:queue -->\n",
            ),
            response, CLAIMSTRIKE_HEAD,
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let (_, claim) =
            crate::queue_claim::claim(&doc, CLAIMSTRIKE_HEAD, "subagent:altshiftmenu", 3600)
                .unwrap();
        assert_eq!(claim.owner, "subagent:altshiftmenu");
        doc
    }

    fn claimstrike_completed_residue(content: &str, response: &str) -> Vec<String> {
        agent_doc_queue::queue_closeout_guard::free_text_queue_head_provenance_decision(
            &[CLAIMSTRIKE_HEAD.to_string()],
            content,
            Some(response),
        )
        .map(|decision| decision.completed_residue)
        .unwrap_or_default()
    }

    #[test]
    fn claimstrike_claimed_free_text_head_answered_by_echo_is_struck_and_released() {
        let dir = tempfile::tempdir().unwrap();
        let response = format!(
            "### Re: altshiftmenu — opus\n\n> **Queue prompt:** {CLAIMSTRIKE_HEAD}\n\n\
             Integrated the subagent's fix: the menu action is bound again and covered by a test.\n"
        );
        let doc = claimstrike_doc(dir.path(), &response);
        let before = std::fs::read_to_string(&doc).unwrap();
        // Pre-fix shape: the session-check residue guard already judges the
        // echoed, claimed head completed.
        assert_eq!(
            claimstrike_completed_residue(&before, &response),
            vec![CLAIMSTRIKE_HEAD.to_string()]
        );

        let struck = strike_answered_free_text_queue_heads(&doc, &response, true).unwrap();
        assert_eq!(
            struck, 1,
            "the claimed, answered head is struck in finalize"
        );
        let after = std::fs::read_to_string(&doc).unwrap();
        assert!(
            after.contains(&format!(
                "- ### ~~{CLAIMSTRIKE_HEAD}~~ — auto-struck: answered this cycle (#ftstrike)"
            )),
            "{after}"
        );
        assert!(after.contains("- do [#laterwork]\n"), "{after}");
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty(),
            "the same finalize releases the struck head's claim"
        );
        assert!(
            claimstrike_completed_residue(&after, &response).is_empty(),
            "session-check sees no completed residue after the strike"
        );
    }

    #[test]
    fn long_running_closeout_strikes_post_baseline_head_after_claim_ttl() {
        const STARTED_AT: u64 = 1_000;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("longrun-strike.md");
        let baseline = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- do [#laterwork]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let response = format!(
            "### Re: completed subagent — codex\n\n> **Queue prompt:** {CLAIMSTRIKE_HEAD}\n\n\
             Integrated and verified the completed worker change.\n"
        );
        let current = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n{}\n<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue go -->\n",
                "- {}\n",
                "- do [#laterwork]\n",
                "<!-- /agent:queue -->\n",
            ),
            response, CLAIMSTRIKE_HEAD,
        );
        std::fs::write(&doc, &current).unwrap();
        {
            let _clock = crate::queue_claim::pin_claim_clock_for_current_thread(STARTED_AT);
            crate::queue_claim::claim(
                &doc,
                CLAIMSTRIKE_HEAD,
                "subagent:longrun-strike",
                agent_doc_queue::queue_claim::DEFAULT_QUEUE_CLAIM_TTL_SECS,
            )
            .unwrap();
        }

        let _clock =
            crate::queue_claim::pin_claim_clock_for_current_thread(STARTED_AT + 3 * 60 * 60 + 1);
        assert_eq!(
            crate::queue_claim::prune_closed_claims(&doc, &current).unwrap(),
            1
        );
        assert!(
            crate::queue_claim::claimed_live_head_texts_for_content(&doc, &current).is_empty(),
            "the expired attempt must not retain dispatch ownership"
        );
        assert_eq!(
            crate::queue_claim::claim_attempt_head_texts_for_content(&doc, &current),
            vec![CLAIMSTRIKE_HEAD.to_string()],
            "the retained Lost attempt still identifies its exact open row"
        );

        let struck = strike_answered_free_text_queue_heads(&doc, &response, true).unwrap();
        assert_eq!(struck, 1, "the exact completion echo should still strike");
        let after = std::fs::read_to_string(&doc).unwrap();
        assert!(
            after.contains(&format!(
                "- ### ~~{CLAIMSTRIKE_HEAD}~~ — auto-struck: answered this cycle (#ftstrike)"
            )),
            "{after}"
        );
        assert!(after.contains("- do [#laterwork]\n"), "{after}");
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty(),
            "closing the row should retire the retained Lost attempt"
        );
    }

    #[test]
    fn claimstrike_claimed_free_text_head_with_deferred_echo_stays_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let response = format!(
            "### Re: dispatch — opus\n\n> **Queue prompt:** {CLAIMSTRIKE_HEAD}\n\n\
             **Deferred:** dispatched to subagent:altshiftmenu in its own worktree; \
             the fix has not landed.\n"
        );
        let doc = claimstrike_doc(dir.path(), &response);
        let before = std::fs::read_to_string(&doc).unwrap();

        let struck = strike_answered_free_text_queue_heads(&doc, &response, true).unwrap();
        assert_eq!(struck, 0, "a deferred echo keeps the head queued");
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), before);
        let ledger = crate::queue_claim::load_ledger(&doc).unwrap();
        assert_eq!(ledger.claims.len(), 1, "the claim stays");
        assert_eq!(ledger.claims[0].owner, "subagent:altshiftmenu");
        assert!(
            claimstrike_completed_residue(&before, &response).is_empty(),
            "a deferred echo is not completed residue"
        );
    }

    /// `#claimstrike` / GH #303: the id-backed path (`do [#id]` + `--done`)
    /// must release the exact attempt in the same consume operation. A reported
    /// claim otherwise never expires and can attach to a later re-add of the id.
    #[test]
    fn claimstrike_reported_id_backed_head_releases_before_same_id_is_readded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- do [#altshiftmenu]\n",
            "- do [#tail]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let (_, claimed) =
            crate::queue_claim::claim(&doc, "#altshiftmenu", "subagent:altshiftmenu", 3600)
                .unwrap();
        crate::queue_claim::start_attempt(
            &doc,
            "#altshiftmenu",
            "subagent:altshiftmenu",
            "worker:altshiftmenu",
            3600,
            claimed.generation,
        )
        .unwrap();
        let reported =
            crate::queue_claim::report_attempt(&doc, "#altshiftmenu", Some(claimed.generation))
                .unwrap();
        // `#reportedcloseoutfacts`: the worker declared a prose-only result.
        crate::queue_lineage::record_prose_only(&doc, &reported, "test prose result").unwrap();
        assert_eq!(
            reported.state,
            agent_doc_queue::queue_claim::QueueClaimState::Reported
        );

        let marked =
            mark_completed_queue_prompts_for_done_ids(&doc, &["altshiftmenu".to_string()], true)
                .unwrap();
        assert_eq!(marked, 1);
        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(
            updated.contains("- ### ~~do [#altshiftmenu]~~\n"),
            "{updated}"
        );
        assert!(updated.contains("- do [#tail]\n"), "{updated}");
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty(),
            "the consume itself must release the reported claim"
        );

        let readded = updated.replace(
            "- ### ~~do [#altshiftmenu]~~\n",
            "- ### ~~do [#altshiftmenu]~~\n- do [#altshiftmenu]\n",
        );
        std::fs::write(&doc, &readded).unwrap();
        let (_, fresh) =
            crate::queue_claim::claim(&doc, "#altshiftmenu", "subagent:fresh", 3600).unwrap();
        assert_eq!(fresh.owner, "subagent:fresh");
        assert_eq!(
            fresh.state,
            agent_doc_queue::queue_claim::QueueClaimState::Claimed
        );
    }

    #[test]
    fn answered_free_text_head_waits_until_response_is_materialized() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "The response was printed to the console but never landed here.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- 🚧 My free-text queue items are not immediately struck as if they are addressed.\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();

        let struck = strike_answered_free_text_queue_heads(&doc, FTSTRIKE_RESPONSE, true).unwrap();

        assert_eq!(struck, 0);
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
    }

    #[test]
    fn consume_decision_strikes_synthetic_preset_head_on_heading_match() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- #spec-test-build-install-commit-push\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        assert!(
            queue_consumption_allowed_for_response(
                &doc,
                Some(content),
                content,
                "### Re: #spec-test-build-install-commit-push\n\nDone.",
                &[],
            )
            .unwrap(),
            "a preset head answered by a matching heading id must be consumed"
        );
    }
    #[test]
    fn consume_decision_keeps_bare_do_id_head_without_explicit_flag() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- do [#foo]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        // A bare do[#id] head is halt-safe: a response that does not record an
        // explicit --done/--gate/--edit outcome must NOT strike it.
        assert!(
            !queue_consumption_allowed_for_response(
                &doc,
                Some(content),
                content,
                "### Re: not doing this, here is why",
                &[],
            )
            .unwrap(),
            "a bare do[#id] head must stay queued without an explicit completion flag"
        );
        // The same head WITH --done foo is consumed.
        assert!(
            queue_consumption_allowed_for_response(
                &doc,
                Some(content),
                content,
                "### Re: do [#foo]\n\nDone.",
                &["foo".to_string()],
            )
            .unwrap(),
            "--done naming the head id must consume it"
        );
        // Resolving a tracked review item is also explicit proof for an id-backed
        // queue head that names the same id.
        assert!(
            queue_consumption_allowed_for_response(
                &doc,
                Some(content),
                content,
                "### Re: do [#foo]\n\nResolved the review item.",
                &["foo".to_string()],
            )
            .unwrap(),
            "--review-resolve naming the head id must consume it"
        );
    }
    #[test]
    fn consume_decision_keeps_operator_pinned_tracked_backlog_head_without_explicit_flag() {
        // #zwn5: an operator-pinned bare id head (`:round_pushpin: [#ktw8]`) whose
        // id names a tracked agent:backlog item is an id-backed directive — e.g. an
        // operator-drive live-verify item the agent answers with a log-check but can
        // never close itself. A `### Re: #ktw8` log-check heading must NOT strike it
        // (the old synthetic/preset heading-id path wrongly consumed it, then
        // session-check dropped the struck head and locked the snapshot).
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#ktw8] operator live-verify: destructive /clear path, operator drives.\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:queue auto -->\n",
            "- :round_pushpin: [#ktw8]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        assert!(
            !queue_consumption_allowed_for_response(
                &doc,
                Some(content),
                content,
                "### Re: #ktw8 — destructive /clear live-verify (operator-drive log check)\n\nops.log shows 0 markers; stays open.",
                &[],
            )
            .unwrap(),
            "an operator-pinned head naming a tracked backlog item must stay queued without an explicit completion flag"
        );
        // The same head WITH --pending-gate naming its id is a real completion signal.
        assert!(
            queue_consumption_allowed_for_response(
                &doc,
                Some(content),
                content,
                "### Re: #ktw8\n\nGated pending live verification.",
                &["ktw8".to_string()],
            )
            .unwrap(),
            "--pending-gate naming the head id must consume it"
        );
    }
    #[test]
    fn free_text_head_kept_only_when_cycle_answered_foreign_prompt() {
        // #queue-head-struck-on-foreign-exchange-answer: the predicate that gates
        // free-text head consumption. A drain cycle (only this turn's `### Re:`
        // response added, no new user prompt) is NOT foreign → head drains. A
        // cycle that added a NEW unrelated `❯` exchange prompt IS foreign → the
        // free-text head stays queued so its work is not silently struck.
        let head = "lazily-rs plan-update";
        let baseline = "\
---
agent_doc_format: template
queue_active: true
---

<!-- agent:exchange -->
### Re: older
Old.
<!-- agent:boundary:x -->
<!-- /agent:exchange -->

<!-- agent:queue auto -->
- lazily-rs plan-update
<!-- /agent:queue -->
";
        let drain = baseline.replace(
            "<!-- agent:boundary:x -->",
            "### Re: updated the plan\nDone.\n<!-- agent:boundary:x -->",
        );
        assert!(
            !cycle_answered_foreign_exchange_prompt(Some(baseline), &drain, head),
            "a drain cycle (only a new response, no new prompt) is not foreign work"
        );

        let foreign = baseline.replace(
            "<!-- agent:boundary:x -->",
            "❯ Fix the JB cache conflict instead\n### Re: fix jb\nDone.\n<!-- agent:boundary:x -->",
        );
        assert!(
            cycle_answered_foreign_exchange_prompt(Some(baseline), &foreign, head),
            "a cycle that added a new unrelated exchange prompt answered foreign work"
        );
    }
    #[test]
    fn bare_do_directive_detection() {
        // Queue parser strips the `- ` bullet, so heads arrive as `do [#id]`.
        assert!(queue_head_is_bare_do_directive("do [#foo]"));
        assert!(queue_head_is_bare_do_directive("do #foo"));
        assert!(queue_head_is_bare_do_directive(":pushpin: do [#foo]"));
        assert!(queue_head_is_bare_do_directive(":round_pushpin: do #foo"));
        // A synthetic/preset prompt carrying a trailing `#preset` id is NOT a
        // bare directive.
        assert!(!queue_head_is_bare_do_directive(
            "JB Run Agent Doc on tsift.md add the prompt into agent:queue.\n#spec-test-build-install-commit-push"
        ));
        // A bare preset id on its own line is also not a `do` directive.
        assert!(!queue_head_is_bare_do_directive(
            "#spec-test-build-install-commit-push"
        ));
    }
    #[test]
    fn multi_id_directive_head_is_id_backed_not_free_text() {
        // End-to-end through both public classifiers. No `prompt_presets`
        // frontmatter, so these ids have a `--done` reap path (not presets).
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue auto -->\n",
            "- do [#syncbarrier] [#crdtsvdom]\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(
            !queue_head_is_free_text_prompt(content).unwrap(),
            "multi-id `do [#a] [#b]` head must be id-backed (not strikeable by position)"
        );
        assert!(!queue_prompt_text_is_free_text(
            content,
            "do [#syncbarrier] [#crdtsvdom]"
        ));
        // Single-id head stays id-backed (unchanged behavior).
        assert!(!queue_prompt_text_is_free_text(content, "do [#qeditdup]"));
        // A head mixing an id with free-text prose stays free text.
        assert!(queue_prompt_text_is_free_text(
            content,
            "Approve [#shoptiers] then ship it"
        ));
    }

    #[test]
    fn prune_noise_plans_interleaved_noise_and_writes_detached_disk_without_listener() {
        // #goqstall2: `queue prune-noise` strikes non-drainable NOISE at ANY
        // position — including noise interleaved BEHIND id-backed `do [#id]` heads,
        // which the leading-run `queue consume` stops at and can never reach — while
        // preserving id-backed directives and genuinely drainable free-text/prose heads.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- [route] target tmux session: 0\n", // artifact noise
            "- do [#keepme]\n",                   // id-backed -> preserved
            "- [error] dispatch blocked by stale pane\n", // noise BEHIND an id head
            "- fix the tokenizer now\n",          // `fix` verb -> drainable
            "- Queue items are being struck without being worked on.\n", // prose -> preserved
            "- do [#keepme2]\n",                  // id-backed -> preserved
            "- [warning] stale queue marker\n",   // noise (tail)
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let (planned, struck) = strike_all_noise_queue_heads(content).unwrap();
        assert_eq!(
            struck, 3,
            "exactly the 3 artifact noise heads must be struck"
        );

        // id-backed directives preserved (incl. the one with noise behind it).
        assert!(
            planned.contains("- do [#keepme]\n") && !planned.contains("~~do [#keepme]~~"),
            "id-backed head must be preserved:\n{planned}"
        );
        assert!(
            planned.contains("- do [#keepme2]\n"),
            "interleaved id-backed head must be preserved:\n{planned}"
        );
        // Drainable free-text directive preserved.
        assert!(
            planned.contains("fix the tokenizer now") && !planned.contains("~~fix the tokenizer"),
            "drainable directive head must be preserved:\n{planned}"
        );
        assert!(
            planned.contains("Queue items are being struck without being worked on.")
                && !planned.contains("~~Queue items are being struck"),
            "operator prose report must be preserved:\n{planned}"
        );
        // All three artifact noise heads struck — including the one BEHIND `do [#keepme]`,
        // which a leading-run consume could never reach.
        assert!(
            planned.contains("~~[route] target tmux session: 0~~"),
            "leading noise struck:\n{planned}"
        );
        assert!(
            planned.contains("~~[error] dispatch blocked by stale pane~~"),
            "noise interleaved behind an id head struck:\n{planned}"
        );
        assert!(
            planned.contains("~~[warning] stale queue marker~~"),
            "tail noise struck:\n{planned}"
        );

        assert_eq!(prune_noise_queue_heads(&doc).unwrap(), 3);
        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result, planned, "detached disk prune should apply plan");
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(snap, planned, "detached disk prune should update snapshot");
    }

    #[test]
    fn prune_noise_plans_orphan_id_heads_and_writes_detached_disk_without_listener() {
        // #orphanqhead / #qchurn: `queue prune-noise` strikes an orphan id-backed
        // head (id absent from the open backlog) — which `queue consume` rejects and
        // `--done` cannot reap — so it stops blocking the leading-run consume and
        // stops churning the go-mode loop. Open backlog ids, including deferred
        // `[operator-verify]` / `[focused-cycle]` items, are preserved.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- :pushpin: [#kcb5]\n",    // ORPHAN (no backlog item) → struck
            "- :pushpin: do [#6b5h]\n", // deferred [focused-cycle] but OPEN → preserved
            "- do [#keepme]\n",         // open backlog → preserved
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#keepme] real open work\n",
            "- [ ] [#6b5h] [focused-cycle] dedicated cycle work\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let (planned, struck) = strike_all_noise_queue_heads(content).unwrap();
        assert_eq!(struck, 1, "only the orphan #kcb5 head must be struck");

        assert!(
            planned.contains("~~:pushpin: [#kcb5]~~") || planned.contains("~~[#kcb5]~~"),
            "orphan id head must be struck:\n{planned}"
        );
        assert!(
            planned.contains("- :pushpin: do [#6b5h]\n"),
            "deferred-but-open backlog id head must be preserved:\n{planned}"
        );
        assert!(
            planned.contains("- do [#keepme]\n"),
            "open backlog id head must be preserved:\n{planned}"
        );

        assert_eq!(prune_noise_queue_heads(&doc).unwrap(), 1);
        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result, planned, "detached disk prune should apply plan");
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(snap, planned, "detached disk prune should update snapshot");
        let document_hash = agent_doc_hash::document_id_for_path(&doc);
        // Queue authority is reactive ingress. Terminal lifecycle persistence
        // is deliberately performed by the controller's out-of-scope document
        // effect worker, so await its typed durable receipt instead of assuming
        // the RPC caller's scheduler slice also completed that worker command.
        let deadline = Instant::now() + Duration::from_secs(10);
        let completed = loop {
            let ledger =
                agent_doc_controller_io::project_controller::load_state_event_ledger(dir.path())
                    .unwrap();
            if let Some(completed) =
                ledger
                    .project_document(&document_hash)
                    .and_then(|projection| {
                        projection
                            .queue
                            .heads
                            .values()
                            .find(|head| head.backlog_id.as_deref() == Some("kcb5"))
                            .cloned()
                    })
            {
                break completed;
            }
            assert!(
                Instant::now() < deadline,
                "pruned queue head should have durable terminal state"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            completed.phase,
            agent_doc_state_backbone::QueueHeadPhase::Completed
        );
    }

    #[test]
    fn acknowledge_open_id_head_writes_detached_disk_without_listener() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- [#freshqueueauth]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#freshqueueauth] preserve fresh operator queue heads (stays open: the operator kept this head)\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let keys = id_backed_head_node_keys(content, "freshqueueauth").unwrap();
        assert_eq!(
            keys.len(),
            1,
            "exact id-backed correction head should be targetable"
        );
        assert!(acknowledge_open_id_backed_queue_head(&doc, "freshqueueauth").unwrap());

        let result = std::fs::read_to_string(&doc).unwrap();
        assert_ne!(
            result, content,
            "detached disk ack must mutate the queue head"
        );
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .expect("snapshot saved");
        assert_ne!(snap, content, "detached disk ack must mutate snapshot");
        assert!(
            result.contains("- [ ] [#freshqueueauth] preserve fresh operator queue heads"),
            "underlying backlog item must remain open:\n{result}"
        );
        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("open_id_head_ack_writeback")
                && ops_log.contains("transport=disk_detached"),
            "detached acknowledgement writeback must be auditable:\n{ops_log}"
        );

        let after_first_ack = std::fs::read_to_string(&doc).unwrap();
        assert!(
            !acknowledge_open_id_backed_queue_head(&doc, "freshqueueauth").unwrap(),
            "retrying the exact acknowledged correction must be an idempotent no-op"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), after_first_ack);
    }

    /// `#orphanreportedrow` live shape (sdk-dev.md 2026-11-14): a heading
    /// `☑️` row in `agent:run id=admin` whose kept response tree waits on an
    /// operator request. The tree makes the row a context parent, so before
    /// the fix neither `--ack-id <q-…>` nor `--ack-text` could resolve it, and
    /// no claim, receipt, or lineage record backs it.
    const ORPHAN_ROW_LINEAGE: &str = "In haiven-sdk, bump `BOSS_ROOM_TAG` in `assemble.py` from `v2.5.0` to `v3.0.0`. [#q-5afca7ba8417] [#subagent-operator-request-bossroom-tag-obsolete]";

    fn orphan_reported_row_doc(root: &Path, todo_open: bool) -> std::path::PathBuf {
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let doc = root.join("sdk-dev.md");
        let content = r##"---
queue_active: true
---

## Admin <!-- agent:run id="admin" subagents preset="#ip" priority -->
- ### ☑️ [#subagent:bossroom-tag#1] LINEAGE
  - **Response [#r-5d0ca16f4d91]**
    - **Timestamp:** 2026-11-14T07:45:39.000Z
    - **Summary:** **BOSS_ROOM_TAG [#q-5afca7ba8417]: no change made. The row is obsolete.** Close this row as obsolete, or change what it asks for?
    - **State:** Waiting on operator input.
    - **Guidance:** More work remains. Keep this tree and answer the operator request below.
    - **Recommendation:** **close-obsolete** — both halves are settled by merged work.
    - **Choices:**
      - **Request**: [#subagent-operator-request-bossroom-tag-obsolete]
      - **close-obsolete**: no change. Delete or close the row. — **Recommended**
      - **comment-pr**: a small PR into `sdk-dev` adding one comment line.
- ### keep this later row
<!-- /agent:run -->

## Todo <!-- agent:todo priority -->
- [BOX] [#subagent-operator-request-bossroom-tag-obsolete] Answer the blocking subagent question: Close this row as obsolete? (choices: close-obsolete, comment-pr)
<!-- /agent:todo -->

<!-- agent:exchange -->
[#subagent-operator-request-bossroom-tag-obsolete] subagent operator request
- *kind:* question
<!-- /agent:exchange -->
"##
        .replace("LINEAGE", ORPHAN_ROW_LINEAGE)
        .replace("BOX", if todo_open { " " } else { "x" });
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    /// Once the operator request is answered, `--ack-id <q-…>` strikes the
    /// evidence-less reported row, leaves later rows alone, and a retry is a
    /// no-op. Nothing becomes dispatchable: the row is struck, not unmarked.
    #[test]
    fn orphanreportedrow_ack_id_strikes_answered_response_origin() {
        let dir = tempfile::tempdir().unwrap();
        let doc = orphan_reported_row_doc(dir.path(), false);
        let before = std::fs::read_to_string(&doc).unwrap();
        assert!(
            addressable_executable_rows(&before)
                .unwrap()
                .iter()
                .all(|row| !row.lineage.contains("q-5afca7ba8417")),
            "the response tree keeps the row out of the executable leaves"
        );

        assert!(acknowledge_open_id_backed_queue_head(&doc, "q-5afca7ba8417").unwrap());

        let after = std::fs::read_to_string(&doc).unwrap();
        assert!(
            after.contains(&format!("- ### ~~{ORPHAN_ROW_LINEAGE}~~")),
            "{after}"
        );
        assert!(!after.contains("☑️ [#subagent:bossroom-tag#1]"), "{after}");
        assert!(after.contains("- ### keep this later row\n"), "{after}");
        assert!(
            agent_doc_queue::transient_closeout::normal_closeout_failure(&after)
                .unwrap()
                .is_none(),
            "the struck row no longer refuses closeout"
        );
        assert!(
            !acknowledge_open_id_backed_queue_head(&doc, "q-5afca7ba8417").unwrap(),
            "retrying the strike is a no-op"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), after);
    }

    /// While the response's operator request is still open in Todo, the row
    /// belongs to the operator and the strike is refused without a change.
    #[test]
    fn orphanreportedrow_ack_id_refuses_while_operator_request_open() {
        let dir = tempfile::tempdir().unwrap();
        let doc = orphan_reported_row_doc(dir.path(), true);
        let before = std::fs::read_to_string(&doc).unwrap();

        let err = acknowledge_open_id_backed_queue_head(&doc, "q-5afca7ba8417")
            .expect_err("an open operator request keeps the row");
        let message = format!("{err:#}");
        assert!(message.contains("#orphanreportedrow"), "{message}");
        assert!(
            message.contains("[#subagent-operator-request-bossroom-tag-obsolete]"),
            "{message}"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), before);
    }

    /// The `--ack-text` form the sdk-dev session tried, fenced to the row's
    /// visible attempt, resolves the same row.
    #[test]
    fn orphanreportedrow_ack_text_with_owner_strikes_answered_response_origin() {
        let dir = tempfile::tempdir().unwrap();
        let doc = orphan_reported_row_doc(dir.path(), false);
        let selector = AckTextSelector::Owner(QueueOwnerProjection {
            owner: "subagent:bossroom-tag".to_string(),
            generation: 1,
        });

        let outcome = super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
            &doc,
            ORPHAN_ROW_LINEAGE,
            Some(&selector),
            &TEST_EFFECTS,
        )
        .unwrap()
        .expect("the exact lineage resolves");
        assert_eq!(outcome.consumed_count, 1);

        let after = std::fs::read_to_string(&doc).unwrap();
        assert!(
            after.contains(&format!("- ### ~~{ORPHAN_ROW_LINEAGE}~~")),
            "{after}"
        );
        assert!(after.contains("- ### keep this later row\n"), "{after}");
    }

    /// `#parentstrike` live shape (sdk-dev.md 2026-11-24, anonymized): the
    /// operator-verify sign-in row is done, but follow-up rows of other
    /// origins are nested under it, so before the fix `--ack-text` found no
    /// executable leaf and the agent asked the operator to strike the row.
    const PARENTSTRIKE_SIGN_IN: &str = "🙋 [#q-bbbb00000001] follow-up: operator: sign in to the admin console. [operator-verify] [#q-bbbb00000002]";

    fn parentstrike_doc(root: &Path, extra_child: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let doc = root.join("sdk-dev.md");
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "## Run <!-- agent:run id=\"main\" subagents priority -->\n",
                "- ### [#q-aaaa00000001] follow-up: agent: find why the chat message was delivered. [#q-aaaa00000002]\n",
                "  - **Response [#r-0123456789ab]**\n",
                "    - **Summary:** Not classified yet.\n",
                "    - **State:** Waiting on operator input.\n",
                "    - {sign_in}\n",
                "      - ~~#justdoit~~\n",
                "        - **Response [#r-1123456789ab]**\n",
                "          - **Summary:** Ran it with the signed-in session.\n",
                "          - **State:** Complete.\n",
                "      - 🙋 [#justdoit] follow-up: human (product owner): decide whether swearing is moderated. [operator-verify] [#q-cccc00000001]\n",
                "      - 📥 [#justdoit] follow-up: agent: open the config PR once that is decided. [#q-cccc00000002]\n",
                "{extra}",
                "      - 🙋 [#q-cccc00000002] follow-up: human (reviewer): approve the config PR. [operator-verify] [#q-cccc00000004]\n",
                "- keep this later row\n",
                "<!-- /agent:run -->\n",
            ),
            sign_in = PARENTSTRIKE_SIGN_IN,
            extra = extra_child,
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    fn parentstrike_ack(doc: &Path) -> Result<Option<super::QueueConsumptionOutcome>> {
        let guard = crate::queue_edit_owner::QueueEditGuard::acquire(doc).unwrap();
        super::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
            doc,
            PARENTSTRIKE_SIGN_IN,
            None,
            super::AckTextResponse::Summary("The operator signed in; a worker used the session."),
            &TEST_EFFECTS,
            &guard,
        )
    }

    /// An agent closes the finished parent row with `--ack-text --summary`.
    /// Its open follow-up rows are lifted to its level first, so only the
    /// parent is struck and every open row stays open, in order.
    #[test]
    fn parentstrike_ack_text_strikes_only_the_parent_and_lifts_open_rows() {
        let dir = tempfile::tempdir().unwrap();
        let doc = parentstrike_doc(dir.path(), "");

        let outcome = parentstrike_ack(&doc)
            .unwrap()
            .expect("the finished parent row is acknowledged");
        assert_eq!(outcome.consumed_count, 1);

        let after = std::fs::read_to_string(&doc).unwrap();
        let open_rows = [
            "    - 🙋 [#justdoit] follow-up: human (product owner): decide whether swearing is moderated. [operator-verify] [#q-cccc00000001]\n",
            "    - 📥 [#justdoit] follow-up: agent: open the config PR once that is decided. [#q-cccc00000002]\n",
            "    - 🙋 [#q-cccc00000002] follow-up: human (reviewer): approve the config PR. [operator-verify] [#q-cccc00000004]\n",
        ];
        let mut cursor = after
            .find("    - ~~[#q-bbbb00000001] follow-up: operator: sign in to the admin console.")
            .unwrap_or_else(|| panic!("the parent row is struck: {after}"));
        for row in open_rows {
            let at = after[cursor..].find(row).unwrap_or_else(|| {
                panic!("open row {row:?} stays open, after the parent: {after}")
            });
            cursor += at;
        }
        assert!(after.contains("      - ~~#justdoit~~\n"), "{after}");
        assert!(
            after.contains("      - **Response [#r-")
                && after.contains(
                    "        - **Summary:** The operator signed in; a worker used the session.\n"
                ),
            "the struck parent carries its own response: {after}"
        );
        assert!(after.contains("- keep this later row\n"), "{after}");
    }

    /// Running work under the parent keeps it open. The refusal names every
    /// open row under it and the agent command; it never asks the operator to
    /// strike or delete a row, and nothing changes.
    #[test]
    fn parentstrike_ack_text_refuses_while_open_rows_stay_under_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        let doc = parentstrike_doc(
            dir.path(),
            "      - 🚧 [#subagent:cfg#1] [#justdoit] follow-up: agent: measure the wait. [#q-cccc00000003]\n",
        );
        let before = std::fs::read_to_string(&doc).unwrap();

        let err = parentstrike_ack(&doc).expect_err("running work keeps the parent open");
        let message = format!("{err:#}");
        assert!(message.contains("#parentstrike"), "{message}");
        assert!(
            message.contains("[#subagent:cfg#1] [#justdoit] follow-up: agent: measure the wait."),
            "the refusal names the open row: {message}"
        );
        assert!(message.contains("agent-doc queue"), "{message}");
        let lower = message.to_ascii_lowercase();
        assert!(
            !lower.contains("operator strike")
                && !lower.contains("ask the operator to strike")
                && !lower.contains("please strike"),
            "{message}"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), before);
    }

    /// GH #529 (`#operatorverifystrike`), anonymized live shape: a kept
    /// `🙋 🔒` operator follow-up whose environment sync the operator has
    /// since run. The operator said so in chat, so no reply sits under the
    /// row for `#gatereplyclose`; the agent closes it with the same
    /// `--ack-text --summary` strike as any row. The 🗑️ subtree stays under
    /// the struck row, an unrelated open descendant is lifted and kept open,
    /// and the struck row carries a response quoting the confirmation.
    #[test]
    fn ack_text_strikes_a_completed_kept_operator_verify_followup() {
        const ROW: &str = "follow up on an action item from queue item “Implement the plan”: **operator:** the checkout has package build A, but the branch pins build B. Run the environment sync when safe; agents may not run it. [operator-verify] [#q-529000000001]";
        const OPEN_CHILD: &str =
            "📥 [#q-529000000001] follow-up: agent: rerun the integration tests. [#q-529000000003]";
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc/logs")).unwrap();
        let doc = tmp.path().join("session.md");
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n",
                "## Run <!-- agent:run id=\"main\" subagents -->\n",
                "- ### 🙋 🔒 {row}\n",
                "  - ~~🗑️ Which build does the lockfile pin?~~\n",
                "    - **Response [#r-529000000002]**\n",
                "      - **Summary:** The lockfile pins build B.\n",
                "      - **State:** Complete.\n",
                "  - {open_child}\n",
                "- keep this later row\n",
                "<!-- /agent:run -->\n",
            ),
            row = ROW,
            open_child = OPEN_CHILD,
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let guard = crate::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        let summary = "The operator confirmed in chat that the environment sync ran; the checkout now has build B.";
        // The agent copies the row as the editor shows it, markers included.
        let outcome =
            super::acknowledge_paused_free_text_queue_head_with_response_under_apply_guard(
                &doc,
                &format!("🙋 🔒 {ROW}"),
                None,
                super::AckTextResponse::Summary(summary),
                &TEST_EFFECTS,
                &guard,
            )
            .unwrap()
            .expect("the agent strikes the completed operator-verify row");
        assert_eq!(outcome.consumed_count, 1, "{outcome:?}");

        let after = fs::read_to_string(&doc).unwrap();
        let struck = after
            .find(&format!("- ### ~~{ROW}~~\n"))
            .unwrap_or_else(|| panic!("the row is struck, without 🙋 or 🔒: {after}"));
        let run = &after[after.find("## Run").expect("the run component")..];
        assert!(!run.contains('🙋') && !run.contains('🔒'), "{after}");
        let subtree = after[struck..]
            .find("  - ~~🗑️ Which build does the lockfile pin?~~\n")
            .unwrap_or_else(|| panic!("the finished subtree stays under the row: {after}"));
        assert!(
            after[struck + subtree..].contains(&format!("      - **Summary:** {summary}\n"))
                || after[struck..].contains(&format!("    - **Summary:** {summary}\n")),
            "the struck row carries the confirmation as its response: {after}"
        );
        let lifted = after
            .find(&format!("\n- {OPEN_CHILD}\n"))
            .unwrap_or_else(|| panic!("the open descendant is lifted and stays open: {after}"));
        assert!(lifted > struck, "{after}");
        assert!(after.contains("- keep this later row\n"), "{after}");
    }

    /// `#nestedechostrike` live shape (agent-doc-bugs.md 2026-10-27): a
    /// `do [#ahfe]` run row dispatched to a subagent that reported back, while
    /// `#ahfe` is an open Todo waiting on an operator check.
    fn reported_todo_row_doc(root: &Path) -> std::path::PathBuf {
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let doc = root.join("bugs.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "## Run <!-- agent:run subagents priority go -->\n",
            "- do [#ahfe]\n",
            "- later operator work\n",
            "<!-- /agent:run -->\n\n",
            "## Todo <!-- agent:todo priority -->\n",
            "- [ ] [#ahfe] Live-check GH #267 on the 263 IDE (stays open: the IDE check is still open)\n",
            "<!-- /agent:todo -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    /// Claim a waiting parent the way dispatch does: while it is answered
    /// and carries no attempt row (`#waitingpacketowner`: one attempt per
    /// item at a time). The document then takes the shape under test, with the
    /// attempt projected beneath the parent.
    fn running_waiting_parent_claim(
        doc: &Path,
        content: &str,
        parent: &str,
        owner: &str,
        attempt: impl FnOnce(u64),
    ) -> u64 {
        let selectable = content
            .lines()
            .filter(|line| !line.contains(&format!("[#{owner}#")))
            .map(|line| {
                if line.ends_with(parent) {
                    format!("{line}\n    - use the staging workspace")
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(doc, &selectable).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            doc,
            &selectable,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let generation = running_claim(doc, parent, owner);
        attempt(generation);
        std::fs::write(doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        generation
    }

    fn running_claim(doc: &Path, item: &str, owner: &str) -> u64 {
        let (_, claimed) = crate::queue_claim::claim(doc, item, owner, 600).unwrap();
        crate::queue_claim::start_attempt(
            doc,
            item,
            owner,
            &format!("worker:{owner}"),
            600,
            claimed.generation,
        )
        .unwrap();
        claimed.generation
    }

    fn reported_committed_repo_work(
        root: &Path,
        doc: &Path,
        item: &str,
        owner: &str,
    ) -> (u64, String, String) {
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "queue-test@example.com"]);
        git(&["config", "user.name", "Queue Test"]);
        std::fs::write(root.join("base.txt"), "base\n").unwrap();
        git(&["add", "base.txt"]);
        git(&["commit", "-qm", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        let branch = git(&["branch", "--show-current"]);
        let generation = running_claim(doc, item, owner);
        crate::queue_lineage::record(
            doc,
            item,
            generation,
            crate::queue_lineage::RecordRequest {
                kind: crate::queue_lineage::QueueLineageEventKind::Attached,
                worker_id: Some(format!("worker:{owner}")),
                repo_path: Some(root.to_path_buf()),
                worktree_path: Some(root.to_path_buf()),
                branch: Some(branch.clone()),
                base_sha: Some(base),
                ..crate::queue_lineage::RecordRequest::default()
            },
        )
        .unwrap();
        std::fs::write(root.join("work.txt"), format!("{item}\n")).unwrap();
        git(&["add", "work.txt"]);
        git(&["commit", "-qm", "worker work"]);
        let source = git(&["rev-parse", "HEAD"]);
        crate::queue_lineage::record(
            doc,
            item,
            generation,
            crate::queue_lineage::RecordRequest {
                kind: crate::queue_lineage::QueueLineageEventKind::Committed,
                source_sha: Some(source.clone()),
                ..crate::queue_lineage::RecordRequest::default()
            },
        )
        .unwrap();
        crate::queue_claim::report_attempt(doc, item, Some(generation)).unwrap();
        (generation, source, branch)
    }

    fn record_integrated_repo_work(
        doc: &Path,
        item: &str,
        generation: u64,
        source: &str,
        sink_ref: &str,
    ) {
        crate::queue_lineage::record(
            doc,
            item,
            generation,
            crate::queue_lineage::RecordRequest {
                kind: crate::queue_lineage::QueueLineageEventKind::Integrated,
                source_sha: Some(source.to_string()),
                integration_sha: Some(source.to_string()),
                sink_ref: Some(sink_ref.to_string()),
                integration_method: Some(crate::queue_lineage::IntegrationMethod::FastForward),
                ..crate::queue_lineage::RecordRequest::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn done_id_keeps_reported_repository_work_live_until_sink_proof() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("done.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue subagents priority go -->\n",
            "- do [#repo-done]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let (generation, source, sink_ref) =
            reported_committed_repo_work(dir.path(), &doc, "#repo-done", "subagent:repo-done");

        let refusal =
            mark_completed_queue_prompts_for_done_ids(&doc, &["repo-done".to_string()], false)
                .unwrap_err()
                .to_string();
        assert!(refusal.contains("is not integrated"), "{refusal}");
        assert!(
            std::fs::read_to_string(&doc)
                .unwrap()
                .contains("- do [#repo-done]")
        );

        record_integrated_repo_work(&doc, "#repo-done", generation, &source, &sink_ref);
        assert_eq!(
            mark_completed_queue_prompts_for_done_ids(&doc, &["repo-done".to_string()], false,)
                .unwrap(),
            1
        );
        assert!(
            std::fs::read_to_string(&doc)
                .unwrap()
                .contains("~~do [#repo-done]~~")
        );
    }

    #[test]
    fn automatic_answered_strike_keeps_reported_repository_work_live_until_sink_proof() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("auto.md");
        let item = "integrate the completed repository patch";
        let response = format!(
            "### Re: integration\n\n> **Queue prompt:** {item}\n\nIntegrated and verified.\n"
        );
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n{}<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue subagents priority go -->\n",
                "- {}\n",
                "<!-- /agent:queue -->\n",
            ),
            response, item,
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let (generation, source, sink_ref) =
            reported_committed_repo_work(dir.path(), &doc, item, "subagent:auto-repo");

        let refusal = strike_answered_free_text_queue_heads(&doc, &response, true)
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("is not integrated"), "{refusal}");
        assert!(
            std::fs::read_to_string(&doc)
                .unwrap()
                .contains(&format!("- {item}\n"))
        );

        record_integrated_repo_work(&doc, item, generation, &source, &sink_ref);
        assert_eq!(
            strike_answered_free_text_queue_heads(&doc, &response, true).unwrap(),
            1
        );
        let closed = std::fs::read_to_string(&doc).unwrap();
        assert!(!closed.contains(&format!("- {item}\n")), "{closed}");
        assert!(!closed.contains("queue_active: true"), "{closed}");
    }

    #[test]
    fn nestedechostrike_ack_id_closes_reported_todo_row_and_keeps_todo_open() {
        let dir = tempfile::tempdir().unwrap();
        let doc = reported_todo_row_doc(dir.path());
        let generation = running_claim(&doc, "#ahfe", "subagent:ahfe");
        let reported_prose =
            crate::queue_claim::report_attempt(&doc, "#ahfe", Some(generation)).unwrap();
        // `#reportedcloseoutfacts`: the worker declared a prose-only result.
        crate::queue_lineage::record_prose_only(&doc, &reported_prose, "test prose result")
            .unwrap();

        assert!(acknowledge_open_id_backed_queue_head(&doc, "ahfe").unwrap());

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("- ### ~~do [#ahfe]~~"), "{result}");
        assert!(
            !result.contains("☑️"),
            "the struck row carries no lifecycle marker:\n{result}"
        );
        assert!(
            result.contains("- [ ] [#ahfe] Live-check GH #267 on the 263 IDE"),
            "the Todo stays open:\n{result}"
        );
        assert!(result.contains("- later operator work\n"), "{result}");
        let ledger = crate::queue_claim::load_ledger(&doc).unwrap();
        assert!(
            ledger
                .claims
                .iter()
                .all(|claim| claim.owner != "subagent:ahfe"),
            "the reported attempt ended: {ledger:?}"
        );
        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("open_id_head_ack")
                && ops_log.contains("preserved=todo")
                && ops_log.contains(
                    "claim_outcome=reported_attempt_closed owner=subagent:ahfe generation=1"
                ),
            "{ops_log}"
        );
    }

    #[test]
    fn nestedechostrike_ack_id_reaps_nested_reported_attempt_and_keeps_waiting_parent_open() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("bugs.md");
        let parent = concat!(
            "[#vscodecodersmoke] Run the remote smoke on a real Coder workspace ",
            "<!-- agent-doc:waiting-item -->"
        );
        let content = format!(
            concat!(
                "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n### Re: worker report\n\n",
                "The worker is gated on a real Coder workspace.\n",
                "<!-- /agent:exchange -->\n\n",
                "## Run <!-- agent:run subagents priority go -->\n",
                "- ### Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n",
                "  - {parent}\n",
                "    - **Response:** Provide the missing workspace. <!-- agent-doc:waiting-metadata -->\n",
                "    - 🙋☑️ [#subagent:vscode_smoke#1] Resolve the open operator action to complete the parent item. [#vscodecodersmoke]\n",
                "  - [#later] keep later work live\n",
                "<!-- /agent:run -->\n\n",
                "## Todo <!-- agent:todo priority -->\n",
                "- [ ] {parent} (stays open: gated on a real Coder workspace)\n",
                "<!-- /agent:todo -->\n",
            ),
            parent = parent,
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let generation = running_waiting_parent_claim(
            &doc,
            &content,
            parent,
            "subagent:vscode_smoke",
            |generation| {
                let reported_prose =
                    crate::queue_claim::report_attempt(&doc, parent, Some(generation)).unwrap();
                // `#reportedcloseoutfacts`: the worker declared a prose-only result.
                crate::queue_lineage::record_prose_only(&doc, &reported_prose, "test prose result")
                    .unwrap();
            },
        );

        assert!(
            id_backed_head_node_keys(&content, "vscodecodersmoke")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            reported_attempt_projection_node_keys_for_parent_id(
                &content,
                "vscodecodersmoke",
                "subagent:vscode_smoke",
                generation,
            )
            .unwrap()
            .len(),
            1
        );

        assert!(acknowledge_open_id_backed_queue_head(&doc, "vscodecodersmoke").unwrap());

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains(&format!("  - {parent}\n")), "{result}");
        assert!(
            result.contains(&format!(
                "- [ ] {parent} (stays open: gated on a real Coder workspace)\n"
            )),
            "the Todo stays open:\n{result}"
        );
        assert!(
            !result.contains("[#subagent:vscode_smoke#1]"),
            "the completed nested attempt is reaped:\n{result}"
        );
        assert!(
            result.contains("  - [#later] keep later work live\n"),
            "{result}"
        );
        let ledger = crate::queue_claim::load_ledger(&doc).unwrap();
        assert!(
            ledger
                .claims
                .iter()
                .all(|claim| claim.owner != "subagent:vscode_smoke"),
            "the reported attempt ended: {ledger:?}"
        );
    }

    /// `#todoeditrevivesrow` (agent-doc-bugs.md, 2026-11-04,
    /// `hookcreatedsubmodules`): a Todo-backed waiting parent's worker captured
    /// its full response and reported; `queue consume --ack-id` reaped the
    /// `☑️` child and ended the claim while the waiting parent (same `[#id]`
    /// identity) stayed live. The strike kept the response-bearing receipt
    /// open because a row with its identity was still live, so it governed the
    /// parent; the `--todo-edit` that rewrote the Todo text re-projected the
    /// parent under the new text and the runtime projection painted a fresh
    /// `☑️ [#subagent:hookcreated#1]` row, which the reported-writeback Stop
    /// hook demanded be consumed a second time.
    #[test]
    fn todoeditrevivesrow_ack_closes_the_exact_receipt_so_an_edited_parent_stays_bare() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("bugs.md");
        let owner = "subagent:hookcreated";
        let parent = concat!(
            "[#hookcreatedsubmodules] Keep or remove the hook-created settings files ",
            "<!-- agent-doc:waiting-item -->"
        );
        let edited = concat!(
            "[#hookcreatedsubmodules] Approve removing the hook-created settings files ",
            "<!-- agent-doc:waiting-item -->"
        );
        let document = |parent: &str, attempt: &str| {
            format!(
                concat!(
                    "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
                    "<!-- agent:exchange -->\n### Re: worker report\n\nKeep 4, remove 14.\n",
                    "<!-- /agent:exchange -->\n\n",
                    "## Run <!-- agent:run subagents priority go -->\n",
                    "- ### Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n",
                    "  - {parent}\n",
                    "    - **Response:** Decide which files stay. <!-- agent-doc:waiting-metadata -->\n",
                    "{attempt}",
                    "  - [#later] keep later work live\n",
                    "<!-- /agent:run -->\n\n",
                    "## Todo <!-- agent:todo priority -->\n",
                    "- [ ] {parent} (stays open: the operator has not chosen which files stay)\n",
                    "<!-- /agent:todo -->\n",
                ),
                parent = parent,
                attempt = attempt,
            )
        };
        let content = document(
            parent,
            "    - 🙋☑️ [#subagent:hookcreated#1] Resolve the open operator action to complete the parent item. [#hookcreatedsubmodules]\n",
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let generation =
            running_waiting_parent_claim(&doc, &content, parent, owner, |generation| {
                crate::claim_release_receipt::capture_response_for_attempt(
                    &doc,
                    parent,
                    generation,
                    "Keep 4 files, remove 14.",
                )
                .unwrap();
                let reported =
                    crate::queue_claim::report_attempt(&doc, parent, Some(generation)).unwrap();
                crate::queue_lineage::record_prose_only(&doc, &reported, "test prose result")
                    .unwrap();
            });

        assert!(acknowledge_open_id_backed_queue_head(&doc, "hookcreatedsubmodules").unwrap());

        let struck = std::fs::read_to_string(&doc).unwrap();
        assert!(!struck.contains("[#subagent:hookcreated#1]"), "{struck}");
        assert!(struck.contains(&format!("  - {parent}\n")), "{struck}");
        let receipts = crate::claim_release_receipt::load(&doc).unwrap().receipts;
        assert_eq!(receipts.len(), 1, "the full response capture is retained");
        assert_eq!(
            (receipts[0].owner.as_str(), receipts[0].generation),
            (owner, generation)
        );
        assert!(receipts[0].response.is_some(), "{receipts:?}");
        assert!(
            receipts[0].attempt_closed(),
            "the strike closed its exact attempt although the parent stays live: {receipts:?}"
        );

        // The operator's `--todo-edit` rewrites the Todo text and the waiting
        // parent is re-projected under it, with no attempt row.
        let edited_content = document(edited, "");
        std::fs::write(&doc, &edited_content).unwrap();
        for (label, current) in [
            ("struck", struck.as_str()),
            ("edited", edited_content.as_str()),
        ] {
            let projected =
                crate::queue_cmd::derive_claim_runtime_projection(&doc, current, None).unwrap();
            assert!(
                !projected.target_content.contains("☑️"),
                "{label}: the consumed attempt never re-projects:\n{}",
                projected.target_content
            );
            assert!(
                crate::claim_release_receipt::reported_head_texts_for_content(&doc, current)
                    .is_empty(),
                "{label}: no reported-writeback debt for consumed work"
            );
            let (_, row) = current
                .lines()
                .find_map(|line| line.split_once("  - [#hookcreatedsubmodules]"))
                .unwrap();
            let row = format!("[#hookcreatedsubmodules]{row}");
            assert!(
                crate::claim_release_receipt::governing_receipt(&doc, current, &row).is_none(),
                "{label}"
            );
        }
        assert_eq!(
            crate::claim_release_receipt::reported_receipt_attempt_for_parent_id(
                &doc,
                "hookcreatedsubmodules"
            )
            .unwrap(),
            None
        );
        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains(&format!(
                "queue_claim_release_receipt_exact_closed owner={owner} generation={generation}"
            )),
            "{ops_log}"
        );
    }

    const NESTED_ATTEMPT_PARENT: &str = concat!(
        "[#vscodecodersmoke] Run the remote smoke on a real Coder workspace ",
        "<!-- agent-doc:waiting-item -->"
    );

    /// `#nestedreceiptack`: the 2026-11-03 agent-doc-bugs.md shape. The worker
    /// reported AND its claim was released, so only a reported-release receipt
    /// proves the attempt, and the queue head is the `### Waiting on you` group
    /// row. `--ack-id <parent>` refused it as "free-text prose" and the Stop
    /// hook prescribed that same command forever. The direct child cites the
    /// parent id; the deep one sits inside the parent's `**Response:**` tree
    /// and does not.
    fn released_nested_attempt_doc(root: &Path, deep: bool) -> (PathBuf, String, String) {
        released_nested_attempt_doc_under(root, deep, NESTED_ATTEMPT_PARENT)
    }

    fn released_nested_attempt_doc_under(
        root: &Path,
        deep: bool,
        parent: &str,
    ) -> (PathBuf, String, String) {
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let doc = root.join("bugs.md");
        let owner = "subagent:vscode_smoke";
        let projection = if deep {
            concat!(
                "    - **Response:** Provide the missing workspace. <!-- agent-doc:waiting-metadata -->\n",
                "      - **Question:** Which workspace? <!-- agent-doc:waiting-metadata -->\n",
                "      - ☑️ [#subagent:vscode_smoke#1] Reconcile the reported work, then complete the parent item.\n",
            )
        } else {
            concat!(
                "    - **Response:** Provide the missing workspace. <!-- agent-doc:waiting-metadata -->\n",
                "    - ☑️ [#subagent:vscode_smoke#1] Resolve the open operator action to complete the parent item. [#vscodecodersmoke] ⟦effect:1⟧\n",
            )
        };
        let content = format!(
            concat!(
                "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n### Re: worker report\n\n",
                "The worker is gated on a real Coder workspace.\n",
                "<!-- /agent:exchange -->\n\n",
                "## Run <!-- agent:run subagents priority go -->\n",
                "- ### Waiting on you — answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n",
                "  - {parent}\n",
                "{projection}",
                "  - [#later] keep later work live\n",
                "<!-- /agent:run -->\n\n",
                "## Todo <!-- agent:todo priority -->\n",
                "- [ ] {todo} (stays open: gated on a real Coder workspace)\n",
                "<!-- /agent:todo -->\n",
            ),
            parent = parent,
            projection = projection,
            todo = NESTED_ATTEMPT_PARENT,
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        running_waiting_parent_claim(&doc, &content, parent, owner, |generation| {
            crate::queue_claim::report_attempt(&doc, parent, Some(generation)).unwrap();
            crate::claim_release_receipt::capture_response_for_attempt(
                &doc,
                parent,
                generation,
                "Gated on a real Coder workspace.",
            )
            .unwrap();
            crate::claim_release_receipt::release(
                &doc,
                parent,
                crate::claim_release_receipt::ReleaseKind::Reported,
            )
            .unwrap();
        });
        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty()
        );
        std::fs::write(&doc, &content).unwrap();
        (doc, content, parent.to_string())
    }

    fn assert_released_nested_attempt_acknowledged(deep: bool) {
        let dir = tempfile::tempdir().unwrap();
        let (doc, content, parent) = released_nested_attempt_doc(dir.path(), deep);
        assert_eq!(
            crate::claim_release_receipt::load(&doc)
                .unwrap()
                .receipts
                .len(),
            1
        );
        assert!(queue_head_is_free_text_prompt(&content).unwrap());

        assert!(acknowledge_open_id_backed_queue_head(&doc, "vscodecodersmoke").unwrap());

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            !result.contains("[#subagent:vscode_smoke#1]"),
            "the reported nested attempt is struck:\n{result}"
        );
        assert!(result.contains(&format!("  - {parent}\n")), "{result}");
        assert!(
            result.contains(&format!(
                "- [ ] {parent} (stays open: gated on a real Coder workspace)\n"
            )),
            "the Todo stays open:\n{result}"
        );
        assert!(
            result.contains("  - [#later] keep later work live\n"),
            "{result}"
        );
        assert!(
            crate::claim_release_receipt::load(&doc)
                .unwrap()
                .receipts
                .is_empty(),
            "the exact reported-release receipt ends with the strike"
        );
        assert!(
            !acknowledge_open_id_backed_queue_head(&doc, "vscodecodersmoke").unwrap_or(false),
            "a retry after the strike changes nothing"
        );
    }

    #[test]
    fn nestedreceiptack_ack_id_strikes_released_reported_child_of_waiting_parent() {
        assert_released_nested_attempt_acknowledged(false);
    }
    /// `#dupreceiptconsume`: the 2026-11-05 haiven-dev sdk-dev.md shape. The
    /// Todo `[#tdclireleasedownloads]` was dispatched earlier as a waiting row
    /// (`subagent:c960cli#45`); that row closed, but its reported-release
    /// receipt stayed open. The operator then answered the Todo with a queue
    /// row `[#tdclireleasedownloads]: haiven-cli will be public`, which
    /// `subagent:c690cli#1` worked and reported. The completion feedback
    /// prescribed `--ack-id tdclireleasedownloads`, and it refused: "has 2
    /// reported-release receipts from distinct attempts; preserve them for
    /// explicit repair", with no next step. Only one of those attempts still
    /// has a reported row in the document.
    const DUP_TODO: &str = concat!(
        "[#tdclireleasedownloads] Decide how private haiven-cli serves release ",
        "downloads"
    );
    const DUP_ANSWER: &str = "[#tdclireleasedownloads]: haiven-cli will be public";

    fn dup_receipt_doc(root: &Path, answer_rows: &[(&str, &str, u64)]) -> (PathBuf, String) {
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let doc = root.join("sdk-dev.md");
        let page = |run: &str| {
            format!(
                concat!(
                    "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
                    "<!-- agent:exchange -->\n### Re: worker report\n\nreported.\n",
                    "<!-- /agent:exchange -->\n\n",
                    "## Run <!-- agent:run subagents priority go -->\n",
                    "{run}",
                    "- [#later] keep later work live\n",
                    "<!-- /agent:run -->\n\n",
                    "## Todo <!-- agent:todo priority -->\n",
                    "- [ ] [#tdclireleasedownloads] Decide how private haiven-cli serves release downloads (stays open: the operator has not chosen how downloads are served)\n",
                    "<!-- /agent:todo -->\n",
                ),
                run = run,
            )
        };
        // Every row is live while its worker reports, as on 2026-11-05 when the
        // open Todo kept the earlier attempt's receipt open.
        let selectable_rows = std::iter::once(DUP_TODO)
            .chain(answer_rows.iter().map(|(text, _, _)| *text))
            .map(|text| format!("- {text}\n"))
            .collect::<String>();
        let report = |item: &str, owner: &str, body: &str| {
            let selectable = page(&selectable_rows);
            std::fs::write(&doc, &selectable).unwrap();
            agent_doc_snapshot_io::checkpoint_document_baseline(
                &doc,
                &selectable,
                agent_doc_ops_log_io::log_op,
            )
            .unwrap();
            let generation = running_claim(&doc, item, owner);
            let reported =
                crate::queue_claim::report_attempt(&doc, item, Some(generation)).unwrap();
            crate::queue_lineage::record_prose_only(&doc, &reported, "prose result").unwrap();
            crate::claim_release_receipt::capture_response_for_attempt(
                &doc, item, generation, body,
            )
            .unwrap();
            crate::claim_release_receipt::release(
                &doc,
                item,
                crate::claim_release_receipt::ReleaseKind::Reported,
            )
            .unwrap();
            generation
        };
        // The earlier Todo dispatch: reported, then its row closed while the
        // receipt stayed open.
        report(DUP_TODO, "subagent:c960cli", "Decision still pending.");
        let mut run = format!("- ~~{DUP_TODO}~~\n");
        for (text, owner, generation) in answer_rows {
            let reported = report(text, owner, &format!("{owner} answer result"));
            assert_eq!(reported, *generation);
            run.push_str(&format!("- ☑️ [#{owner}#{reported}] {text}\n"));
        }
        let content = page(&run);
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        (doc, content)
    }

    #[test]
    fn dupreceiptconsume_ack_id_picks_the_receipt_whose_reported_row_is_visible() {
        let dir = tempfile::tempdir().unwrap();
        let (doc, _) = dup_receipt_doc(dir.path(), &[(DUP_ANSWER, "subagent:c690cli", 1)]);
        let open = crate::claim_release_receipt::load(&doc)
            .unwrap()
            .receipts
            .into_iter()
            .filter(|receipt| !receipt.attempt_closed())
            .count();
        assert_eq!(open, 2, "two open receipts resolve to the same Todo id");

        assert!(acknowledge_open_id_backed_queue_head(&doc, "tdclireleasedownloads").unwrap());

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            !result.contains("- ☑️ [#subagent:c690cli#1]"),
            "the visible reported answer row is struck:\n{result}"
        );
        assert!(
            result.contains("- [ ] [#tdclireleasedownloads] Decide how private"),
            "the Todo stays open:\n{result}"
        );
        assert!(
            result.contains("- [#later] keep later work live\n"),
            "{result}"
        );
        let receipts = crate::claim_release_receipt::load(&doc).unwrap().receipts;
        assert!(
            receipts
                .iter()
                .filter(|receipt| receipt.owner == "subagent:c690cli")
                .all(|receipt| receipt.attempt_closed()),
            "the struck attempt's receipt is closed: {receipts:?}"
        );
    }

    #[test]
    fn dupreceiptconsume_ack_id_names_competing_visible_receipts_and_settle_commands() {
        let dir = tempfile::tempdir().unwrap();
        let second = "[#tdclireleasedownloads]: also add token support";
        let (doc, before) = dup_receipt_doc(
            dir.path(),
            &[
                (DUP_ANSWER, "subagent:c690cli", 1),
                (second, "subagent:c691cli", 1),
            ],
        );

        let err = acknowledge_open_id_backed_queue_head(&doc, "tdclireleasedownloads")
            .unwrap_err()
            .to_string();
        assert!(err.contains("subagent:c690cli#1"), "{err}");
        assert!(err.contains("subagent:c691cli#1"), "{err}");
        assert!(
            err.contains(&format!(
                "agent-doc queue consume {} --ack-text '{DUP_ANSWER}' --ack-owner 'subagent:c690cli#1'",
                doc.display()
            )),
            "{err}"
        );
        assert!(
            err.contains(&format!(
                "--ack-text '{second}' --ack-owner 'subagent:c691cli#1'"
            )),
            "{err}"
        );
        assert!(
            !err.contains("subagent:c960cli"),
            "an attempt with no visible reported row does not compete: {err}"
        );
        assert!(err.contains("independent"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            before,
            "a refused ack changes nothing"
        );

        // The named settle command works: it strikes only its own attempt's
        // row, after which `--ack-id` resolves the one remaining row.
        let selector = super::AckTextSelector::Owner(
            agent_doc_document::queue_projection::QueueOwnerProjection {
                owner: "subagent:c691cli".to_string(),
                generation: 1,
            },
        );
        super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
            &doc,
            second,
            Some(&selector),
            &TEST_EFFECTS,
        )
        .unwrap()
        .expect("the named --ack-text/--ack-owner command settles its row");
        let settled = std::fs::read_to_string(&doc).unwrap();
        assert!(!settled.contains("- ☑️ [#subagent:c691cli#1]"), "{settled}");
        assert!(settled.contains("- ☑️ [#subagent:c690cli#1]"), "{settled}");

        assert!(acknowledge_open_id_backed_queue_head(&doc, "tdclireleasedownloads").unwrap());
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(!result.contains("- ☑️ [#subagent:c690cli#1]"), "{result}");
        assert!(
            result.contains("- [ ] [#tdclireleasedownloads] Decide how private"),
            "the Todo stays open:\n{result}"
        );
        assert!(
            result.contains("- [#later] keep later work live\n"),
            "{result}"
        );
    }

    /// Adds a competing operator answer row beside the released nested attempt
    /// of [`released_nested_attempt_doc_under`]: a waiting-tree parent's attempt
    /// and a free-text `[#id]: answer` attempt, both reported, both visible.
    fn waiting_parent_and_answer_doc(root: &Path, deep: bool, parent: &str) -> (PathBuf, String) {
        let (doc, content, _) = released_nested_attempt_doc_under(root, deep, parent);
        let answer = "[#vscodecodersmoke]: use the staging workspace";
        let owner = "subagent:vscode_answer";
        let with_row = |row: String| {
            content.replace(
                "<!-- /agent:run -->",
                &format!("{row}\n<!-- /agent:run -->"),
            )
        };
        let selectable = with_row(format!("- {answer}"));
        std::fs::write(&doc, &selectable).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &selectable,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let generation = running_claim(&doc, answer, owner);
        let reported = crate::queue_claim::report_attempt(&doc, answer, Some(generation)).unwrap();
        crate::queue_lineage::record_prose_only(&doc, &reported, "prose result").unwrap();
        crate::claim_release_receipt::capture_response_for_attempt(
            &doc,
            answer,
            generation,
            "Answered on staging.",
        )
        .unwrap();
        crate::claim_release_receipt::release(
            &doc,
            answer,
            crate::claim_release_receipt::ReleaseKind::Reported,
        )
        .unwrap();
        let competing = with_row(format!("- ☑️ [#{owner}#{generation}] {answer}"));
        std::fs::write(&doc, &competing).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &competing,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        (doc, answer.to_string())
    }

    /// `#ackrefusalusestrike`: the refusal settles each competing row with the
    /// strike every other closeout emitter names. A waiting-tree parent keyed
    /// as free text (`[#id]: ...`) is the row the receipt's identity got wrong:
    /// it told the coordinator `--ack-text <parent> --ack-owner <attempt>`,
    /// which cannot address the attempt's nested `☑️` row, while the Stop hook
    /// named `--ack-id <parent>` for that same attempt. The bare `[#id] ...`
    /// parent is keyed by id on both paths and pins that they stay agreed.
    #[test]
    fn ackrefusalusestrike_waiting_parent_attempt_settles_by_ack_id_after_free_text_rows() {
        use agent_doc_queue::reported_closeout::{ReportedRowStrike, reported_row_strike};
        for (parent, free_text_identity) in [
            (
                "[#vscodecodersmoke]: confirm the Coder workspace <!-- agent-doc:waiting-item -->",
                true,
            ),
            (NESTED_ATTEMPT_PARENT, false),
        ] {
            assert_eq!(
                !agent_doc_queue::queue_claim::claim_identity(parent).is_id_backed(),
                free_text_identity,
                "{parent}"
            );
            for deep in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (doc, answer) = waiting_parent_and_answer_doc(dir.path(), deep, parent);
                let before = std::fs::read_to_string(&doc).unwrap();

                let err = acknowledge_open_id_backed_queue_head(&doc, "vscodecodersmoke")
                    .unwrap_err()
                    .to_string();
                assert_eq!(
                    reported_row_strike(parent, Some(("subagent:vscode_smoke", 1))),
                    ReportedRowStrike::AckId {
                        id: "vscodecodersmoke".to_string(),
                        owner: Some("subagent:vscode_smoke#1".to_string()),
                    },
                    "the derivation every emitter shares"
                );
                assert!(
                    err.contains(&format!(
                        "subagent:vscode_smoke#1 reported row {parent:?}: settle with `agent-doc queue consume {} --ack-id vscodecodersmoke --ack-owner 'subagent:vscode_smoke#1'`",
                        doc.display()
                    )),
                    "{err}"
                );
                assert!(
                    !err.contains(&format!("--ack-text '{parent}'")),
                    "`--ack-text <parent>` cannot address the nested attempt: {err}"
                );
                assert!(
                    err.contains(&format!(
                        "--ack-text '{answer}' --ack-owner 'subagent:vscode_answer#1'"
                    )),
                    "{err}"
                );
                assert!(!err.contains("after the other rows are struck"), "{err}");
                assert!(!err.contains("Settle the free-text rows first"), "{err}");
                assert_eq!(
                    std::fs::read_to_string(&doc).unwrap(),
                    before,
                    "a refused ack changes nothing"
                );

                // The fenced id command strikes only the waiting parent while
                // the free-text answer row is still visible (#ackidattemptfence).
                let parent_owner = agent_doc_document::queue_projection::QueueOwnerProjection {
                    owner: "subagent:vscode_smoke".to_string(),
                    generation: 1,
                };
                assert!(
                    acknowledge_open_id_backed_queue_head_for_attempt(
                        &doc,
                        "vscodecodersmoke",
                        Some(&parent_owner),
                        &TEST_EFFECTS,
                    )
                    .unwrap()
                );
                let parent_struck = std::fs::read_to_string(&doc).unwrap();
                assert!(
                    !parent_struck.contains("[#subagent:vscode_smoke#1]"),
                    "{parent_struck}"
                );
                assert!(
                    parent_struck.contains("[#subagent:vscode_answer#1]"),
                    "the free-text row stays live:\n{parent_struck}"
                );
                let selector = super::AckTextSelector::Owner(
                    agent_doc_document::queue_projection::QueueOwnerProjection {
                        owner: "subagent:vscode_answer".to_string(),
                        generation: 1,
                    },
                );
                super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
                    &doc,
                    &answer,
                    Some(&selector),
                    &TEST_EFFECTS,
                )
                .unwrap()
                .expect("the named --ack-text/--ack-owner command settles its row");
                let result = std::fs::read_to_string(&doc).unwrap();
                assert!(!result.contains("[#subagent:vscode_smoke#1]"), "{result}");
                assert!(!result.contains("[#subagent:vscode_answer#1]"), "{result}");
                assert!(
                    result.contains("[#later] keep later work live\n"),
                    "{result}"
                );
            }
        }
    }

    /// `#ackidattemptfence`: two rows that both strike by id are settled one at
    /// a time. Unfenced `--ack-id` still refuses, and each named command is
    /// `--ack-id <id> --ack-owner <owner#gen>` for that attempt alone.
    #[test]
    fn ackrefusalusestrike_two_id_strikes_name_no_circular_order() {
        for deep in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (doc, content, _) = released_nested_attempt_doc(dir.path(), deep);
            let second =
                "[#vscodecodersmoke]: confirm the workspace <!-- agent-doc:waiting-item -->";
            let owner = "subagent:vscode_two";
            let later = "  - [#later] keep later work live\n";
            let competing = content.replace(
                later,
                &format!(
                    "  - {second}\n    - ☑️ [#{owner}#1] Reconcile the reported work, then complete the parent item.\n{later}"
                ),
            );
            running_waiting_parent_claim(&doc, &competing, second, owner, |generation| {
                crate::queue_claim::report_attempt(&doc, second, Some(generation)).unwrap();
                crate::claim_release_receipt::capture_response_for_attempt(
                    &doc,
                    second,
                    generation,
                    "Confirmed.",
                )
                .unwrap();
                crate::claim_release_receipt::release(
                    &doc,
                    second,
                    crate::claim_release_receipt::ReleaseKind::Reported,
                )
                .unwrap();
            });

            let err = acknowledge_open_id_backed_queue_head(&doc, "vscodecodersmoke")
                .unwrap_err()
                .to_string();
            assert!(err.contains("subagent:vscode_smoke#1"), "{err}");
            assert!(err.contains("subagent:vscode_two#1"), "{err}");
            assert!(
                err.contains("--ack-id vscodecodersmoke --ack-owner 'subagent:vscode_smoke#1'"),
                "{err}"
            );
            assert!(
                err.contains("--ack-id vscodecodersmoke --ack-owner 'subagent:vscode_two#1'"),
                "{err}"
            );
            assert!(
                !err.contains("no `queue consume` command strikes this row alone"),
                "{err}"
            );
            assert!(!err.contains("surface them to the operator"), "{err}");
            assert!(!err.contains("after the other rows are struck"), "{err}");
            assert!(!err.contains("Settle the free-text rows first"), "{err}");
            assert!(err.contains("independent"), "{err}");
            assert_eq!(
                std::fs::read_to_string(&doc).unwrap(),
                competing,
                "a refused ack changes nothing"
            );

            let wrong = agent_doc_document::queue_projection::QueueOwnerProjection {
                owner: "subagent:missing".to_string(),
                generation: 1,
            };
            let mismatch = acknowledge_open_id_backed_queue_head_for_attempt(
                &doc,
                "vscodecodersmoke",
                Some(&wrong),
                &TEST_EFFECTS,
            )
            .unwrap_err()
            .to_string();
            assert!(
                mismatch.contains("did not match a visible reported row"),
                "{mismatch}"
            );
            assert_eq!(
                std::fs::read_to_string(&doc).unwrap(),
                competing,
                "a mismatched --ack-owner changes nothing"
            );

            let second_owner = agent_doc_document::queue_projection::QueueOwnerProjection {
                owner: "subagent:vscode_two".to_string(),
                generation: 1,
            };
            assert!(
                acknowledge_open_id_backed_queue_head_for_attempt(
                    &doc,
                    "vscodecodersmoke",
                    Some(&second_owner),
                    &TEST_EFFECTS,
                )
                .unwrap()
            );
            let settled = std::fs::read_to_string(&doc).unwrap();
            assert!(!settled.contains("[#subagent:vscode_two#1]"), "{settled}");
            assert!(
                settled.contains("[#subagent:vscode_smoke#1]"),
                "the other id-striking row stays live:\n{settled}"
            );
            let first_owner = agent_doc_document::queue_projection::QueueOwnerProjection {
                owner: "subagent:vscode_smoke".to_string(),
                generation: 1,
            };
            assert!(
                acknowledge_open_id_backed_queue_head_for_attempt(
                    &doc,
                    "vscodecodersmoke",
                    Some(&first_owner),
                    &TEST_EFFECTS,
                )
                .unwrap()
            );
            let result = std::fs::read_to_string(&doc).unwrap();
            assert!(!result.contains("[#subagent:vscode_smoke#1]"), "{result}");
            assert!(!result.contains("[#subagent:vscode_two#1]"), "{result}");
            assert!(
                result.contains("[#later] keep later work live\n"),
                "{result}"
            );
        }
    }

    /// `#ackidattemptfence`: the closeout command carries `--ack-owner` even
    /// when only one reported row is visible, and that command strikes it.
    #[test]
    fn ackidattemptfence_fenced_ack_id_strikes_the_only_visible_row() {
        let dir = tempfile::tempdir().unwrap();
        let (doc, _, _) = released_nested_attempt_doc(dir.path(), false);
        let owner = agent_doc_document::queue_projection::QueueOwnerProjection {
            owner: "subagent:vscode_smoke".to_string(),
            generation: 1,
        };
        assert!(
            acknowledge_open_id_backed_queue_head_for_attempt(
                &doc,
                "vscodecodersmoke",
                Some(&owner),
                &TEST_EFFECTS,
            )
            .unwrap()
        );
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(!result.contains("[#subagent:vscode_smoke#1]"), "{result}");
        assert!(
            result.contains("- [ ] [#vscodecodersmoke]"),
            "the Todo stays open:\n{result}"
        );
        assert!(
            crate::claim_release_receipt::load(&doc)
                .unwrap()
                .receipts
                .is_empty(),
            "the fenced strike closes that attempt's receipt"
        );
    }

    /// `#closeoutguidanceagree`: guidance is only right if the command lands.
    /// Derive the strike from exactly what the Stop hook reads (the governed
    /// head text plus the governing receipt's owner and generation), not from
    /// a hand-written row, and run it. A generated `[#q-…]` strikes by
    /// `--ack-id` (issue 394). Prose without that id stays on `--ack-text`.
    #[test]
    fn closeoutguidanceagree_derived_strike_lands_on_released_free_text_rows() {
        use agent_doc_queue::reported_closeout::{ReportedRowStrike, reported_row_strike};
        for row in [
            "Rebuild the SDK docs [#q-7f3a]",
            DUP_ANSWER,
            "What are the values?",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (doc, content) = dup_receipt_doc(dir.path(), &[(row, "subagent:agree", 1)]);
            let heads =
                crate::claim_release_receipt::reported_head_texts_for_content(&doc, &content);
            let head = heads
                .iter()
                .find(|head| head.contains(row))
                .unwrap_or_else(|| panic!("{row} is a governed head: {heads:?}"));
            let owners = crate::claim_release_receipt::reported_owners_for_content(&doc, &content);
            let identity = agent_doc_queue::queue_claim::claim_identity(head);
            let (owner, generation) = owners.get(&identity).expect("a governing receipt");
            assert_eq!((owner.as_str(), *generation), ("subagent:agree", 1));

            let strike = reported_row_strike(head, Some((owner, *generation)));
            let owner_projection = agent_doc_document::queue_projection::QueueOwnerProjection {
                owner: owner.clone(),
                generation: *generation,
            };
            match strike {
                ReportedRowStrike::AckId { id, .. } => {
                    assert!(row.contains("[#q-"), "{row} prescribed --ack-id {id}");
                    assert!(
                        acknowledge_open_id_backed_queue_head_for_attempt(
                            &doc,
                            &id,
                            Some(&owner_projection),
                            &TEST_EFFECTS,
                        )
                        .unwrap(),
                        "{row} --ack-id {id} strikes the reported row"
                    );
                }
                ReportedRowStrike::AckText { handle, .. } => {
                    assert!(!row.contains("[#q-"), "{row} should prescribe --ack-id");
                    super::acknowledge_paused_free_text_queue_head_with_selector_and_outcome(
                        &doc,
                        &handle,
                        Some(&super::AckTextSelector::Owner(owner_projection)),
                        &TEST_EFFECTS,
                    )
                    .unwrap()
                    .expect("the derived command strikes its row");
                }
                ReportedRowStrike::CompleteTrackedWork { id } => {
                    panic!("{row} names no wait item, yet prescribed backlog done {id}")
                }
                ReportedRowStrike::Echo => panic!("{row} has an attempt and must not echo"),
            }
            let result = std::fs::read_to_string(&doc).unwrap();
            assert!(!result.contains("- ☑️ [#subagent:agree#1]"), "{result}");
            assert!(
                result.contains("- [#later] keep later work live\n"),
                "{result}"
            );
        }
    }

    /// `#waititemcloseout`: a live parked row carries its generated id behind
    /// the `[#wait-…]` id it keys on. `--ack-id <q-…>` cannot strike it, and
    /// it used to report "already acknowledged or drained" while the row
    /// stayed live. It now refuses, changes nothing, and names the command
    /// that closes the row.
    #[test]
    fn generated_id_of_a_parked_wait_row_refuses_with_its_real_closeout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("bugs.md");
        let row = "[#wait-pr533] [#q-7b41162ea698] follow-up: agent: after #533 merges, merge #535. until=pr:merged:https://github.com/btakita/agent-doc/pull/533 [#q-4c2064e1df94]";
        let content = format!(
            concat!(
                "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n### Re: worker report\n\nreported.\n",
                "<!-- /agent:exchange -->\n\n",
                "## Run <!-- agent:run subagents priority go -->\n",
                "- ☑️ [#subagent:install535#1] {row}\n",
                "<!-- /agent:run -->\n\n",
                "## Backlog <!-- agent:backlog queue priority -->\n",
                "- [ ] [#wait-pr533] Run queue row once its outside dependency resolves. (stays open: until pr:merged:https://github.com/btakita/agent-doc/pull/533)\n",
                "<!-- /agent:backlog -->\n",
            ),
            row = row,
        );
        std::fs::write(&doc, &content).unwrap();
        let owner = agent_doc_document::queue_projection::QueueOwnerProjection {
            owner: "subagent:install535".to_string(),
            generation: 1,
        };
        let err = acknowledge_open_id_backed_queue_head_for_attempt(
            &doc,
            "q-4c2064e1df94",
            Some(&owner),
            &TEST_EFFECTS,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("tracked by [#wait-pr533]"), "{err}");
        assert!(
            err.contains(&format!(
                "`agent-doc backlog {} done wait-pr533`",
                doc.display()
            )),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
    }

    /// Issue 394: a reported free-text child under a parent is not the active
    /// head. `--ack-id` of its generated id strikes that child and leaves the
    /// active sibling queued. A pending row with a q-id is not struck.
    #[test]
    fn generated_prompt_ack_strikes_nested_reported_child_not_the_active_head() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("bugs.md");
        let parent_a = "https://example.test/merge/1";
        let parent_b = "https://example.test/merge/2";
        let active = "Confirm the schedule [#q-aaaaaaaaaaaa]";
        let reported = "Address the comment [#q-bbbbbbbbbbbb]";
        let other = "Answer the question [#q-cccccccccccc]";
        let pending = "Investigate the cause [#q-dddddddddddd]";
        let page = |run: &str| {
            format!(
                concat!(
                    "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
                    "<!-- agent:exchange -->\n### Re: worker report\n\nreported.\n",
                    "<!-- /agent:exchange -->\n\n",
                    "## Run <!-- agent:run subagents priority go -->\n",
                    "{run}",
                    "<!-- /agent:run -->\n",
                ),
                run = run,
            )
        };
        let selectable = page(&format!(
            "- {parent_a}\n  - {active}\n  - {reported}\n  - {pending}\n- {parent_b}\n  - {other}\n"
        ));
        std::fs::write(&doc, &selectable).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &selectable,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        for (item, owner) in [
            (&format!("{parent_a}: {reported}"), "subagent:w1"),
            (&format!("{parent_b}: {other}"), "subagent:w3"),
        ] {
            let generation = running_claim(&doc, item, owner);
            let reported_claim =
                crate::queue_claim::report_attempt(&doc, item, Some(generation)).unwrap();
            crate::queue_lineage::record_prose_only(&doc, &reported_claim, "prose result").unwrap();
            crate::claim_release_receipt::capture_response_for_attempt(
                &doc, item, generation, "done",
            )
            .unwrap();
            crate::claim_release_receipt::release(
                &doc,
                item,
                crate::claim_release_receipt::ReleaseKind::Reported,
            )
            .unwrap();
        }
        let shown = page(&format!(
            concat!(
                "- {parent_a}\n",
                "  - {active}\n",
                "  - ☑️ [#subagent:w1#1] {reported}\n",
                "  - {pending}\n",
                "- {parent_b}\n",
                "  - ☑️ [#subagent:w3#1] {other}\n",
            ),
            parent_a = parent_a,
            parent_b = parent_b,
            active = active,
            reported = reported,
            pending = pending,
            other = other,
        ));
        std::fs::write(&doc, &shown).unwrap();
        let pending_err = acknowledge_open_id_backed_queue_head_for_attempt(
            &doc,
            "q-dddddddddddd",
            None,
            &TEST_EFFECTS,
        )
        .unwrap_err()
        .to_string();
        assert!(
            pending_err.contains("not a reported attempt"),
            "{pending_err}"
        );
        assert!(!pending_err.contains("without `--ack-id`"), "{pending_err}");
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), shown);

        assert!(
            acknowledge_open_id_backed_queue_head_for_attempt(
                &doc,
                "q-bbbbbbbbbbbb",
                None,
                &TEST_EFFECTS,
            )
            .unwrap()
        );
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("~~Address the comment [#q-bbbbbbbbbbbb]~~"),
            "the nested reported child is struck:\n{result}"
        );
        assert!(
            !result.contains("[#subagent:w1#1]"),
            "the reported attempt marker is gone:\n{result}"
        );
        assert!(
            result.contains("q-aaaaaaaaaaaa"),
            "the active sibling stays queued:\n{result}"
        );
        assert!(
            result.contains("q-cccccccccccc"),
            "the other parent's reported row stays until its own id is acked:\n{result}"
        );
        assert!(result.contains("q-dddddddddddd"), "{result}");
    }

    #[test]
    fn nestedreceiptack_ack_id_strikes_released_reported_row_inside_response_tree() {
        assert_released_nested_attempt_acknowledged(true);
    }

    fn orphan_waiting_attempt_document(
        root: &Path,
        completion_owner: Option<&str>,
    ) -> (PathBuf, String) {
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let doc = root.join("bugs.md");
        let parent = concat!(
            "[#vscodecodersmoke] Run the remote smoke on a real Coder workspace ",
            "<!-- agent-doc:waiting-item -->"
        );
        let completion = completion_owner
            .map(|owner| {
                agent_doc_document::subagent_completion::cell_with_response(
                    owner,
                    parent,
                    "orphan-completion-key",
                    "Blocked on a real Coder workspace; keep the parent open.",
                )
                .unwrap()
            })
            .unwrap_or_default();
        let content = format!(
            concat!(
                "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n{completion}\n<!-- /agent:exchange -->\n\n",
                "## Run <!-- agent:run subagents priority go -->\n",
                "- ### Waiting on you <!-- agent-doc:waiting-on-you -->\n",
                "  - {parent}\n",
                "    - **Response:** Provide the workspace. <!-- agent-doc:waiting-metadata -->\n",
                "    - 🙋☑️ [#subagent:vscode_smoke#1] Resolve the open operator action to complete the parent item. [#vscodecodersmoke]\n",
                "  - [#later] keep later work live\n",
                "<!-- /agent:run -->\n\n",
                "## Todo <!-- agent:todo priority -->\n",
                "- [ ] {parent} (stays open: gated on a real Coder workspace)\n",
                "<!-- /agent:todo -->\n",
            ),
            completion = completion,
            parent = parent,
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        (doc, parent.to_string())
    }

    #[test]
    fn orphanreportedmigration_ack_reaps_attested_child_without_closing_waiting_parent() {
        let dir = tempfile::tempdir().unwrap();
        let (doc, parent) =
            orphan_waiting_attempt_document(dir.path(), Some("subagent:vscode_smoke"));

        assert!(
            crate::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .is_empty()
        );
        assert!(acknowledge_open_id_backed_queue_head(&doc, "vscodecodersmoke").unwrap());

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains(&format!("  - {parent}\n")), "{result}");
        assert!(
            result.contains(&format!(
                "- [ ] {parent} (stays open: gated on a real Coder workspace)\n"
            )),
            "{result}"
        );
        assert!(!result.contains("[#subagent:vscode_smoke#1]"), "{result}");
        assert!(!result.contains("orphan-completion-key"), "{result}");
        assert!(
            result.contains("  - [#later] keep later work live\n"),
            "{result}"
        );
    }

    #[test]
    fn orphanreportedmigration_ack_refuses_without_exact_owner_parent_response_proof() {
        let dir = tempfile::tempdir().unwrap();
        let (doc, _) = orphan_waiting_attempt_document(dir.path(), Some("subagent:other"));

        let refusal = acknowledge_open_id_backed_queue_head(&doc, "vscodecodersmoke")
            .unwrap_err()
            .to_string();

        assert!(
            refusal.contains("free-text prose that merely mentions the id"),
            "{refusal}"
        );
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("[#subagent:vscode_smoke#1]"), "{result}");
        assert!(result.contains("orphan-completion-key"), "{result}");
    }

    #[test]
    fn ack_id_is_component_local_while_a_sibling_free_text_worker_runs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("bugs.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "## Main <!-- agent:run id=main subagents priority go -->\n",
            "- do [#reported]\n",
            "<!-- /agent:run -->\n\n",
            "## Sibling <!-- agent:run id=sibling subagents priority go -->\n",
            "- keep the sibling worker running\n",
            "<!-- /agent:run -->\n\n",
            "## Todo <!-- agent:todo priority -->\n",
            "- [ ] [#reported] wait for an operator check (stays open: the operator check is still open)\n",
            "<!-- /agent:todo -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let reported_generation = running_claim(&doc, "#reported", "subagent:reported");
        let reported_prose =
            crate::queue_claim::report_attempt(&doc, "#reported", Some(reported_generation))
                .unwrap();
        // `#reportedcloseoutfacts`: the worker declared a prose-only result.
        crate::queue_lineage::record_prose_only(&doc, &reported_prose, "test prose result")
            .unwrap();
        let sibling_generation =
            running_claim(&doc, "keep the sibling worker running", "subagent:sibling");

        assert!(acknowledge_open_id_backed_queue_head(&doc, "reported").unwrap());

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(updated.contains("- ### ~~do [#reported]~~"), "{updated}");
        assert!(
            updated.contains("- keep the sibling worker running"),
            "the unrelated free-text row stays live:\n{updated}"
        );
        let claims = crate::queue_claim::load_ledger(&doc).unwrap();
        assert!(claims.claims.iter().any(|claim| {
            claim.owner == "subagent:sibling"
                && claim.generation == sibling_generation
                && claim.state == agent_doc_queue::queue_claim::QueueClaimState::Running
        }));
        assert!(
            claims
                .claims
                .iter()
                .all(|claim| claim.owner != "subagent:reported")
        );
    }

    /// `#ackstrikeopenbacklog` live shape (haiven-dev `tasks/sdk/sdk-dev.md`,
    /// 2026-11-04): the coordinator acknowledged the reported
    /// `do [#livestreamtree]` row with `--ack-id` while the backlog item stayed
    /// open. The bare strike `- ### ~~do [#livestreamtree]~~` sat beside the
    /// unchecked item and read as done. The acknowledged row must name the
    /// open item and its stays-open reason, stay a completed (never live) row,
    /// and keep the backlog item open; the snapshot converges on the same row.
    #[test]
    fn ackstrikeopenbacklog_struck_head_names_the_open_backlog_item_and_reason() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("sdk-dev.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "## Run <!-- agent:run id=main subagents priority go -->\n",
            "- do [#livestreamtree]\n",
            "- do [#p7d7]\n",
            "<!-- /agent:run -->\n\n",
            "## Backlog <!-- agent:backlog priority queue=\"main\" -->\n",
            "- [ ] [#livestreamtree] No livestream. Is this tree done? (stays open: no ",
            "livestream and nothing was trimmed, and [#tdoauthcodestream] still has unstruck ",
            "children)\n",
            "- [ ] [#p7d7] Is this done?\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let generation = running_claim(&doc, "#livestreamtree", "subagent:c465live");
        let reported =
            crate::queue_claim::report_attempt(&doc, "#livestreamtree", Some(generation)).unwrap();
        crate::queue_lineage::record_prose_only(&doc, &reported, "no livestream").unwrap();

        assert!(acknowledge_open_id_backed_queue_head(&doc, "livestreamtree").unwrap());

        let updated = std::fs::read_to_string(&doc).unwrap();
        let expected = format!(
            "- ### ~~do [#livestreamtree]~~{}acknowledged; backlog #livestreamtree stays open: \
             no livestream and nothing was trimmed, and #tdoauthcodestream still has unstruck \
             children\n",
            agent_doc_markdown_ast::overlay::STRUCK_ANNOTATION_SEPARATOR,
        );
        assert!(updated.contains(&expected), "{updated}");
        assert!(
            updated.contains("- [ ] [#livestreamtree] No livestream. Is this tree done?"),
            "the backlog item stays open:\n{updated}"
        );
        assert!(updated.contains("- do [#p7d7]\n"), "{updated}");
        let components = element::parse(&updated).unwrap();
        let queue = components.iter().find(|c| c.name == "queue").unwrap();
        let entries = agent_doc_queue::document_queue::parse(queue.content(&updated)).unwrap();
        assert!(
            entries.iter().any(|entry| matches!(
                entry,
                agent_doc_queue::document_queue::QueueEntry::Completed(prompt)
                    if prompt.text == "do [#livestreamtree]"
            )),
            "{entries:?}"
        );
        assert!(
            !entries.iter().any(|entry| matches!(
                entry,
                agent_doc_queue::document_queue::QueueEntry::Prompt(prompt)
                    if prompt.text.contains("livestreamtree")
            )),
            "the note must never make the acknowledged row live: {entries:?}"
        );
        let snapshot =
            load_snapshot_recovery_only(&doc, "ackstrikeopenbacklog test").expect("snapshot");
        assert!(snapshot.contains(&expected), "{snapshot}");
        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("id=livestreamtree") && ops_log.contains("stays_open_note=recorded"),
            "{ops_log}"
        );

        // A retry after the exact strike is still the idempotent no-op, and it
        // never stacks a second note.
        assert!(!acknowledge_open_id_backed_queue_head(&doc, "livestreamtree").unwrap());
        let retried = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(
            retried.matches("acknowledged; backlog").count(),
            1,
            "{retried}"
        );
    }

    /// `#acknoreason`: a reported `do [#id]` whose open backlog item has no
    /// `(stays open: ...)` clause is not struck. The worker response stays.
    #[test]
    fn acknoreason_ack_id_refuses_an_open_item_with_no_stays_open_clause() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("bugs.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "## Run <!-- agent:run id=main subagents priority go -->\n",
            "- do [#noreason]\n",
            "<!-- /agent:run -->\n\n",
            "## Backlog <!-- agent:backlog priority queue=\"main\" -->\n",
            "- [ ] [#noreason] explain why this stays open or close it\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let generation = running_claim(&doc, "#noreason", "subagent:noreason");
        let reported =
            crate::queue_claim::report_attempt(&doc, "#noreason", Some(generation)).unwrap();
        crate::queue_lineage::record_prose_only(&doc, &reported, "still open").unwrap();
        let before = std::fs::read_to_string(&doc).unwrap();

        let err = acknowledge_open_id_backed_queue_head(&doc, "noreason")
            .expect_err("an open item with no stays-open reason is not struck");
        let message = err.to_string();
        assert!(message.contains("#acknoreason"), "{message}");
        assert!(message.contains("did not strike"), "{message}");
        assert!(
            message.contains(&format!(
                "agent-doc backlog {} edit noreason",
                doc.display()
            )),
            "{message}"
        );
        assert!(
            message.contains(&format!(
                "agent-doc backlog {} done noreason",
                doc.display()
            )),
            "{message}"
        );

        let after = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(after, before, "a refused ack leaves the row unstruck");
        assert!(after.contains("- do [#noreason]\n"), "{after}");
        assert!(
            after.contains("- [ ] [#noreason] explain why this stays open or close it\n"),
            "{after}"
        );
        assert!(!after.contains("~~"), "{after}");
        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !ops_log.contains("stays_open_note="),
            "a refused ack does not record a strike: {ops_log}"
        );
    }

    /// `#acknoreason`: a historical bare strike is already terminal. Retrying
    /// it does not refuse and does not unstrike the row.
    #[test]
    fn acknoreason_already_struck_bare_row_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("bugs.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "## Run <!-- agent:run priority go -->\n",
            "- ### ~~do [#oldstrike]~~\n",
            "<!-- /agent:run -->\n\n",
            "## Backlog <!-- agent:backlog -->\n",
            "- [ ] [#oldstrike] still open with no recorded reason\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        assert!(
            !acknowledge_open_id_backed_queue_head(&doc, "oldstrike").unwrap(),
            "an already-struck row is an idempotent no-op"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
    }

    /// `#taggedidhead` live shape (haiven-dev sdk-demo.md, 2026-10-28): a
    /// reported `#review [#adr0043-publish]` row whose Todo was already closed.
    /// The claim keys it as `adr0043-publish`; `--id` must find it by the same
    /// key and end the reported attempt with the strike.
    #[test]
    fn taggedidhead_id_strike_closes_reported_tagged_row() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("sdk.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "## Run <!-- agent:run subagents priority go -->\n",
            "- #review [#adr0043-publish]\n",
            "- later operator work\n",
            "<!-- /agent:run -->\n\n",
            "## Todo <!-- agent:todo priority -->\n",
            "- [ ] [#other] unrelated\n",
            "<!-- /agent:todo -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let generation = running_claim(
            &doc,
            "#review [#adr0043-publish]",
            "subagent:adr0043-review",
        );
        let reported_prose = crate::queue_claim::report_attempt(
            &doc,
            "#review [#adr0043-publish]",
            Some(generation),
        )
        .unwrap();
        // `#reportedcloseoutfacts`: the worker declared a prose-only result.
        crate::queue_lineage::record_prose_only(&doc, &reported_prose, "test prose result")
            .unwrap();
        assert_eq!(
            id_backed_head_node_keys(content, "adr0043-publish")
                .unwrap()
                .len(),
            1,
            "the tagged row is the id-backed head its claim names"
        );

        assert!(strike_orphan_id_backed_queue_head(&doc, "adr0043-publish").unwrap());

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- ### ~~#review [#adr0043-publish]~~"),
            "{result}"
        );
        assert!(!result.contains("☑️"), "{result}");
        assert!(result.contains("- later operator work\n"), "{result}");
        let ledger = crate::queue_claim::load_ledger(&doc).unwrap();
        assert!(
            ledger
                .claims
                .iter()
                .all(|claim| claim.owner != "subagent:adr0043-review"),
            "the reported attempt ended with the strike: {ledger:?}"
        );
    }

    /// `#adnestedclaimedidrow`: the released failure had a default queue before
    /// `id=main`, with the reported id-backed row nested beneath a PR parent.
    /// `queue consume --id` must find that later child and retire its report.
    #[test]
    fn orphan_id_strike_closes_nested_reported_row_in_later_queue_component() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("sdk-dev.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "## Default <!-- agent:run id=default -->\n",
            "- unrelated default work\n",
            "<!-- /agent:run -->\n\n",
            "## Main <!-- agent:run id=main subagents priority go -->\n",
            "- https://github.com/example/project/pull/42\n",
            "  - do [#adnestedclaimedidrow]\n",
            "<!-- /agent:run -->\n\n",
            "## Todo <!-- agent:todo priority -->\n",
            "- [x] [#adnestedclaimedidrow] nested row work completed\n",
            "<!-- /agent:todo -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let generation = running_claim(
            &doc,
            "#adnestedclaimedidrow",
            "subagent:adnestedclaimedidrow",
        );
        crate::queue_claim::report_attempt(&doc, "#adnestedclaimedidrow", Some(generation))
            .unwrap();
        let reported = std::fs::read_to_string(&doc).unwrap();
        let exact_live_shape = reported.replace(
            "do [#adnestedclaimedidrow]",
            "🚧 [#subagent:adnestedclaimedidrow#1] ### 🚧 [#subagent:adnestedclaimedidrow#1] do [#adnestedclaimedidrow]",
        );
        assert_ne!(
            exact_live_shape, reported,
            "reported projection shape changed"
        );
        std::fs::write(&doc, &exact_live_shape).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &exact_live_shape,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        assert!(strike_orphan_id_backed_queue_head(&doc, "adnestedclaimedidrow").unwrap());

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- https://github.com/example/project/pull/42\n"),
            "the context parent survives:\n{result}"
        );
        assert!(
            result.contains("  - ~~do [#adnestedclaimedidrow]~~\n"),
            "the nested row is struck without projection metadata:\n{result}"
        );
        let ledger = crate::queue_claim::load_ledger(&doc).unwrap();
        assert!(
            ledger
                .claims
                .iter()
                .all(|claim| claim.owner != "subagent:adnestedclaimedidrow"),
            "the stuck reported attempt is retired: {ledger:?}"
        );
    }

    /// The normal `--done` closeout path uses the same all-component identity
    /// model; it must not leave the later reported child live for `--id` repair.
    #[test]
    fn done_id_mark_closes_nested_reported_row_in_later_queue_component() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("sdk-dev.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
            "## Default <!-- agent:run id=default -->\n",
            "- unrelated default work\n",
            "<!-- /agent:run -->\n\n",
            "## Main <!-- agent:run id=main subagents priority go -->\n",
            "- https://github.com/example/project/pull/42\n",
            "  - 🚧 [#subagent:adnestedclaimedidrow#1] ### 🚧 [#subagent:adnestedclaimedidrow#1] do [#adnestedclaimedidrow]\n",
            "<!-- /agent:run -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        assert_eq!(
            mark_completed_queue_prompts_for_done_ids(
                &doc,
                &["adnestedclaimedidrow".to_string()],
                false,
            )
            .unwrap(),
            1
        );

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- https://github.com/example/project/pull/42\n"),
            "the context parent survives:\n{result}"
        );
        assert!(
            result.contains("  - ~~do [#adnestedclaimedidrow]~~\n"),
            "the normal done-id path strikes the nested child:\n{result}"
        );
        let snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(snapshot, result, "document and recovery snapshot converge");
    }

    /// `#ackkeepsopen` live shape (haiven-dev game-sessions.md, 2026-10-28):
    /// a reported `do [#id]` row whose backlog item stays open (its worker
    /// reported the work is still blocked). `--ack-id` records the id as kept
    /// open, so session-check's removal guard accepts the acknowledged strike
    /// instead of offering `backlog requeue`, which re-dispatched the row.
    #[test]
    fn ackkeepsopen_ack_id_records_open_backlog_item_as_kept_open() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("sessions.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "## Run <!-- agent:run subagents priority go -->\n",
            "- do [#publish-session-contracts]\n",
            "<!-- /agent:run -->\n\n",
            "## Backlog <!-- agent:backlog priority queue -->\n",
            "- [ ] [#publish-session-contracts] publish the session contract delta (stays open: the contract delta is not published)\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        let generation = running_claim(
            &doc,
            "#publish-session-contracts",
            "subagent:publish-session-contracts",
        );
        let reported_prose = crate::queue_claim::report_attempt(
            &doc,
            "#publish-session-contracts",
            Some(generation),
        )
        .unwrap();
        // `#reportedcloseoutfacts`: the worker declared a prose-only result.
        crate::queue_lineage::record_prose_only(&doc, &reported_prose, "test prose result")
            .unwrap();

        assert!(acknowledge_open_id_backed_queue_head(&doc, "publish-session-contracts").unwrap());

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- ### ~~do [#publish-session-contracts]~~"),
            "{result}"
        );
        assert!(
            result
                .contains("- [ ] [#publish-session-contracts] publish the session contract delta"),
            "the backlog item stays open:\n{result}"
        );
        let state = agent_doc_cycle_state_io::load(&doc)
            .unwrap()
            .expect("cycle state");
        assert_eq!(
            state.pending_kept_open_ids,
            vec!["publish-session-contracts".to_string()],
            "the acknowledgement is the keep-unqueued proof"
        );
    }

    #[test]
    fn ack_id_keeps_reported_repository_work_live_until_integrated_lineage() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "queue-test@example.com"]);
        git(&["config", "user.name", "Queue Test"]);
        std::fs::write(dir.path().join("base.txt"), "base\n").unwrap();
        git(&["add", "base.txt"]);
        git(&["commit", "-qm", "base"]);
        let base = git(&["rev-parse", "HEAD"]);
        let branch = git(&["branch", "--show-current"]);

        let doc = dir.path().join("sessions.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n\n",
            "## Run <!-- agent:run subagents priority go -->\n",
            "- do [#repo-work]\n",
            "<!-- /agent:run -->\n\n",
            "## Backlog <!-- agent:backlog priority queue -->\n",
            "- [ ] [#repo-work] integrate repository work (stays open: integration is still open)\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let generation = running_claim(&doc, "#repo-work", "subagent:repo-work");
        crate::queue_lineage::record(
            &doc,
            "#repo-work",
            generation,
            crate::queue_lineage::RecordRequest {
                kind: crate::queue_lineage::QueueLineageEventKind::Attached,
                worker_id: Some("worker-subagent:repo-work".to_string()),
                repo_path: Some(dir.path().to_path_buf()),
                worktree_path: Some(dir.path().to_path_buf()),
                branch: Some(branch.clone()),
                base_sha: Some(base),
                ..crate::queue_lineage::RecordRequest::default()
            },
        )
        .unwrap();
        std::fs::write(dir.path().join("work.txt"), "work\n").unwrap();
        git(&["add", "work.txt"]);
        git(&["commit", "-qm", "worker work"]);
        let source = git(&["rev-parse", "HEAD"]);
        crate::queue_lineage::record(
            &doc,
            "#repo-work",
            generation,
            crate::queue_lineage::RecordRequest {
                kind: crate::queue_lineage::QueueLineageEventKind::Committed,
                source_sha: Some(source.clone()),
                ..crate::queue_lineage::RecordRequest::default()
            },
        )
        .unwrap();
        crate::queue_claim::report_attempt(&doc, "#repo-work", Some(generation)).unwrap();

        let before = std::fs::read_to_string(&doc).unwrap();
        let refusal = acknowledge_open_id_backed_queue_head(&doc, "repo-work")
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("is not integrated"), "{refusal}");
        assert!(refusal.contains("--sink-ref"), "{refusal}");
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), before);

        crate::queue_lineage::record(
            &doc,
            "#repo-work",
            generation,
            crate::queue_lineage::RecordRequest {
                kind: crate::queue_lineage::QueueLineageEventKind::Integrated,
                source_sha: Some(source.clone()),
                integration_sha: Some(source),
                sink_ref: Some(branch),
                integration_method: Some(crate::queue_lineage::IntegrationMethod::FastForward),
                ..crate::queue_lineage::RecordRequest::default()
            },
        )
        .unwrap();
        assert!(acknowledge_open_id_backed_queue_head(&doc, "repo-work").unwrap());
    }

    #[test]
    fn nestedechostrike_ack_id_refuses_undispatched_todo_row() {
        let dir = tempfile::tempdir().unwrap();
        let doc = reported_todo_row_doc(dir.path());
        let before = std::fs::read_to_string(&doc).unwrap();
        let err = acknowledge_open_id_backed_queue_head(&doc, "ahfe")
            .expect_err("an undispatched Todo row is operator work");
        let message = err.to_string();
        assert!(
            message.contains("no acknowledgement proof")
                && message.contains("Reported attempt")
                && message.contains("top-level bare"),
            "{message}"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), before);
    }

    #[test]
    fn ack_id_refuses_open_runnable_backlog_row_without_report_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("bugs.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:run go -->\n",
            "- do [#ordinary-work]\n",
            "<!-- /agent:run -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#ordinary-work] ordinary runnable work\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let err = acknowledge_open_id_backed_queue_head(&doc, "ordinary-work")
            .expect_err("the flag alone must not acknowledge runnable backlog work");
        let message = err.to_string();
        assert!(
            message.contains("no acknowledgement proof")
                && message.contains("Reported attempt")
                && message.contains("normal closeout path"),
            "{message}"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
    }

    #[test]
    fn ack_id_refuses_mirrored_nested_and_dispatch_owned_rows_without_report_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("bugs.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:run subagents go -->\n",
            "- do [#mirrored]\n",
            "- do [#mirrored]\n",
            "- parent group\n",
            "  - [#nested]\n",
            "- [#dispatch-owned]\n",
            "<!-- /agent:run -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#mirrored] mirrored runnable work\n",
            "- [ ] [#nested] nested runnable work\n",
            "- [ ] [#dispatch-owned] bare dispatch-owned work\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        for id in ["mirrored", "nested", "dispatch-owned"] {
            let err = acknowledge_open_id_backed_queue_head(&doc, id)
                .expect_err("non-correction runnable rows need reported provenance");
            assert!(
                err.to_string().contains("no acknowledgement proof"),
                "{id}: {err}"
            );
            assert_eq!(std::fs::read_to_string(&doc).unwrap(), content, "{id}");
        }
    }

    #[test]
    fn nestedechostrike_guarded_id_strikes_refuse_work_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let doc = reported_todo_row_doc(dir.path());
        let generation = running_claim(&doc, "#ahfe", "subagent:ahfe");
        let before = std::fs::read_to_string(&doc).unwrap();
        for (flag, err) in [
            (
                "--ack-id",
                acknowledge_open_id_backed_queue_head(&doc, "ahfe").unwrap_err(),
            ),
            (
                "--id",
                strike_orphan_id_backed_queue_head(&doc, "ahfe").unwrap_err(),
            ),
        ] {
            let message = err.to_string();
            assert!(
                message.contains("still dispatched to subagent:ahfe")
                    && message.contains(&format!("queue consume {flag}"))
                    && message.contains("queue report-complete")
                    && message.contains(&format!("--requeue --generation {generation}")),
                "{flag}: {message}"
            );
        }
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), before);
    }

    #[test]
    fn nestedechostrike_report_owned_by_another_live_session_is_refused() {
        use agent_doc_queue::queue_claim::{ClaimOwnerLiveness, ClaimOwnerSession};
        let session = |id: Option<&str>| ClaimOwnerSession {
            harness: Some("claude".to_string()),
            session_id: id.map(str::to_string),
            pane: Some("%1".to_string()),
            pid: Some(1),
        };
        let owner = session(Some("owner"));
        let other = session(Some("other"));
        let unrecorded = session(None);
        let live = || ClaimOwnerLiveness::Live;
        assert!(reported_attempt_owned_by_other_live_session(
            live(),
            Some(&other),
            Some(&owner)
        ));
        assert!(!reported_attempt_owned_by_other_live_session(
            live(),
            Some(&owner),
            Some(&owner)
        ));
        assert!(!reported_attempt_owned_by_other_live_session(
            ClaimOwnerLiveness::Unrecorded,
            Some(&other),
            Some(&owner)
        ));
        assert!(!reported_attempt_owned_by_other_live_session(
            live(),
            Some(&unrecorded),
            Some(&owner)
        ));
        assert!(!reported_attempt_owned_by_other_live_session(
            live(),
            None,
            Some(&owner)
        ));
        assert!(!reported_attempt_owned_by_other_live_session(
            live(),
            Some(&other),
            None
        ));
    }

    #[test]
    fn acknowledge_open_id_head_refuses_prose_that_mentions_open_id() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:queue go -->\n",
            "- Please keep [#freshqueueauth] open until the implementation lands\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#freshqueueauth] preserve fresh operator queue heads\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let err = acknowledge_open_id_backed_queue_head(&doc, "freshqueueauth")
            .expect_err("prose correction heads stay on the free-text consume path");
        assert!(
            err.to_string()
                .contains("prose that merely mentions the id"),
            "error should route prose heads to answer+consume guidance: {err}"
        );
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("Please keep [#freshqueueauth] open"),
            "prose queue head must be left intact:\n{result}"
        );
    }

    #[test]
    fn prune_noise_preserves_id_heads_when_no_backlog_component() {
        // A free-form id-head queue (no `agent:backlog`) treats id-heads AS the work:
        // the orphan prune must NOT fire, so nothing is struck (#orphanqhead gate).
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- do [#a]\n",
            "- do [#b]\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        assert_eq!(
            prune_noise_queue_heads(&doc).unwrap(),
            0,
            "no backlog component → id-heads are the work → nothing pruned"
        );
    }

    #[test]
    fn prune_noise_plans_all_log_multiline_blocks_and_writes_detached_disk_without_listener() {
        // #qnoise-multiline-strike: operator-pasted console dumps
        // land in the queue as multiline `---`-fenced Prompt blocks. They are NOT
        // bulleted list items and contain a ``` fence, so the bullet-only
        // `item_nodes` strike path never enumerated them — `queue prune-noise`
        // reported "nothing to prune" while the flood persisted on disk forever.
        // They must still be excised by byte range. A `preset` attr makes prose
        // reports drainable even when followed by fenced diagnostics, so prune
        // must preserve those operator prompts and delete only all-log blocks.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("s.md");
        let content = concat!(
            "---\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue preset=\"#spec-test-build-install-commit-push\" go -->\n",
            "- [#sqedit-race]\n", // id-backed → preserved
            "- [#keepme]\n",      // id-backed → preserved
            // Shape 1: all-log `---`-wrapped block whose text contains a nested
            // ``` fence and no prose lead.
            "---\n",
            "```\n",
            "[route] target tmux session: 0\n",
            "Error: dispatch blocked: only the gated #5eq8 remains.\n",
            "```\n",
            "---\n",
            // Shape 2: prose report with diagnostic evidence. Under a preset this
            // is real drainable work and must not be pruned.
            "---\n",
            ":pushpin: JB `Run Agent Doc` on agent-loop.md after switching from claude to codex. The actor record did not switch.\n",
            "```\n",
            "Error: authoritative actor record is bound to harness claude-code, not codex\n",
            "```\n",
            "---\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let (planned, struck) = strike_all_noise_queue_heads(content).unwrap();
        assert_eq!(struck, 1, "only the all-log pasted block must be excised");

        assert!(
            planned.contains("- [#sqedit-race]\n") && planned.contains("- [#keepme]\n"),
            "id-backed heads must survive:\n{planned}"
        );
        assert!(
            !planned.contains("[route] target tmux session: 0") && !planned.contains("#5eq8"),
            "the all-log block must be gone:\n{planned}"
        );
        assert!(
            planned.contains("JB `Run Agent Doc` on agent-loop.md")
                && planned.contains("bound to harness claude-code, not codex"),
            "the prose diagnostic report must be preserved as drainable work:\n{planned}"
        );

        assert_eq!(prune_noise_queue_heads(&doc).unwrap(), 1);
        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result, planned, "detached disk prune should apply plan");
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(snap, planned, "detached disk prune should update snapshot");
    }

    /// `#respondfinalizehard`: an all-struck queue is the end state of a drain.
    /// Re-consuming an already-consumed head (free-text or `--done` id) is an
    /// already-satisfied no-op, while an active queue that never held a prompt
    /// still fails closed.
    #[test]
    fn plan_consume_on_all_struck_queue_is_idempotent_noop() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        let content = concat!(
            "---\nqueue: go\nqueue_active: true\n---\n\n",
            "<!-- agent:queue -->\n",
            "- ~~#gt-fix https://github.com/btakita/agent-doc/issues/234~~\n",
            "- ~~do [#done1]~~\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:done -->\n",
            "- [x] [#done1] Close the loop\n",
            "<!-- /agent:done -->\n",
        );
        fs::write(&doc, content).unwrap();

        for done_ids in [vec![], vec!["done1".to_string()]] {
            for count in [0, 1] {
                let plan = plan_queue_prompt_consumption_with_snapshot_and_count(
                    &doc, content, None, &done_ids, count,
                )
                .unwrap_or_else(|err| {
                    panic!("all-struck queue must not fail (done_ids={done_ids:?}): {err:#}")
                });
                assert!(plan.is_none(), "all-struck queue must consume nothing");
            }
        }
    }

    #[test]
    fn plan_consume_on_active_queue_that_never_held_a_prompt_still_fails_closed() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        let content =
            "---\nqueue_active: true\n---\n\n<!-- agent:queue -->\n<!-- /agent:queue -->\n";
        fs::write(&doc, content).unwrap();
        let err =
            plan_queue_prompt_consumption_with_snapshot_and_count(&doc, content, None, &[], 1)
                .err()
                .expect("an empty active queue is malformed, not drained");
        assert!(
            format!("{err:#}").contains("no prompt to consume"),
            "{err:#}"
        );
    }

    #[test]
    fn consume_refuses_unclaimed_queue_subagent_head() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        let content = concat!(
            "---\nqueue: go\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: Run queued thing\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue subagents go -->\n",
            "- Run queued thing\n",
            "<!-- /agent:queue -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = consume_queue_prompt_with_outcome(&doc).unwrap();

        assert!(outcome.is_none());
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);
    }

    #[test]
    fn consume_allows_reported_queue_subagent_head() {
        let dir = TempDir::new().unwrap();
        let doc = dir.path().join("plan.md");
        let content = concat!(
            "---\nqueue: go\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: Run queued thing\n\n> **Queue prompt:** Run queued thing\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue subagents go -->\n",
            "- Run queued thing\n",
            "<!-- /agent:queue -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let (_, claimed) =
            crate::queue_claim::claim(&doc, "Run queued thing", "subagent:worker", 3600).unwrap();
        let running = crate::queue_claim::start_attempt(
            &doc,
            "Run queued thing",
            "subagent:worker",
            "worker:worker",
            3600,
            claimed.generation,
        )
        .unwrap();
        crate::queue_claim::report_attempt(&doc, "Run queued thing", Some(claimed.generation))
            .unwrap();
        let completion = agent_doc_document::subagent_completion::cell(
            &running.owner,
            &running.item_text,
            &crate::queue_claim::completion_feedback_key(&running).unwrap(),
        );
        let completed_content = content.replace(
            "<!-- /agent:exchange -->",
            &format!("{completion}\n<!-- /agent:exchange -->"),
        );
        fs::write(&doc, &completed_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &completed_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        crate::queue_claim::release(&doc, "Run queued thing")
            .unwrap()
            .expect("the reported claim remains active until coordinator integration");

        let outcome = consume_queue_prompt_with_outcome(&doc).unwrap();

        assert!(outcome.is_some(), "a reported handoff is ready to consume");
        let updated = fs::read_to_string(&doc).unwrap();
        assert!(!updated.contains("- Run queued thing"), "{updated}");
        assert!(
            !updated.contains(agent_doc_document::subagent_completion::MARKER_PREFIX),
            "consuming the handoff must retire its now-superseded completion evidence: {updated}"
        );
    }
}

#[cfg(test)]
mod queue_authority_projection_lag_tests {
    use super::retry_queue_authority_awaiting_projection;
    use std::cell::Cell;
    use std::time::Duration;

    const LAG: &str = "project controller command queue_authority_observation failed: derived state \
         projection for document abc has not activated the applied state yet \
         recovery=await_live_projection_then_retry_controller_commit";

    fn awaits(err: &anyhow::Error) -> bool {
        agent_doc_controller_io::project_controller::controller_commit_refusal_awaits_projection(
            err,
        )
    }

    /// `#respondfalseerror`: the 2026-11-04 closeouts surfaced the first
    /// activation-lag refusal; the projection activated on the next ask.
    #[test]
    fn transient_projection_lag_is_asked_again_until_it_settles() {
        let asks = Cell::new(0usize);
        let pauses = Cell::new(0usize);
        let mut events = Vec::new();
        let projected = retry_queue_authority_awaiting_projection(
            Duration::from_secs(10),
            || {
                asks.set(asks.get() + 1);
                if asks.get() < 3 {
                    Err(anyhow::anyhow!(LAG))
                } else {
                    Ok(2usize)
                }
            },
            awaits,
            || pauses.set(pauses.get() + 1),
            |event| events.push(event),
        )
        .expect("a lag that settles inside the budget is not an error");
        assert_eq!(projected, 2);
        assert_eq!(asks.get(), 3);
        assert_eq!(pauses.get(), 2);
        assert_eq!(events.len(), 1);
        assert!(events[0].starts_with("queue_authority_projection_lag_settled asks=3"));
    }

    #[test]
    fn a_non_lag_error_propagates_on_the_first_ask() {
        let asks = Cell::new(0usize);
        let err = retry_queue_authority_awaiting_projection(
            Duration::from_secs(10),
            || -> anyhow::Result<usize> {
                asks.set(asks.get() + 1);
                Err(anyhow::anyhow!("component `queue` was not found"))
            },
            awaits,
            || panic!("a real failure must not be awaited"),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(asks.get(), 1);
        assert!(format!("{err:#}").contains("component `queue` was not found"));
    }

    #[test]
    fn a_lag_that_outlives_the_budget_surfaces_the_refusal() {
        let asks = Cell::new(0usize);
        let mut events = Vec::new();
        let err = retry_queue_authority_awaiting_projection(
            Duration::ZERO,
            || -> anyhow::Result<usize> {
                asks.set(asks.get() + 1);
                Err(anyhow::anyhow!(LAG))
            },
            awaits,
            || panic!("an exhausted budget must not pause again"),
            |event| events.push(event),
        )
        .unwrap_err();
        assert_eq!(asks.get(), 1);
        assert!(
            awaits(&err),
            "the exhausted refusal keeps its recovery token"
        );
        assert_eq!(events.len(), 1);
        assert!(events[0].starts_with("queue_authority_projection_lag_exhausted asks=1"));
    }
}

#[cfg(test)]
#[path = "lineage_ack_consume_tests.rs"]
mod lineage_ack_consume_tests;

/// `#atomicstrikeresponse`: a closeout strike and its Response child are one
/// change. Each test injects a failure at the seam between the two writes the
/// closeout used to make (strike, then a separate `queue_response_backlink`).
#[cfg(test)]
mod atomic_strike_response_tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;
    use tempfile::TempDir;

    const RESPONSE: &str = concat!(
        "### Re: atomic strike — test\n\n",
        "> **Queue prompt:**\n>\n> do [#atomic]\n\n",
        "Completed `/work/tasks/atomic.md`.\n",
    );

    const RETAINED: &str = "retained";

    /// Disk-backed effects whose write for one `reason` fails: either a plain
    /// refusal, or a retained delivery deferral that may or may not land.
    struct FaultEffects {
        fail_reason: &'static str,
        mode: &'static str,
        lands: bool,
        writes: RefCell<Vec<(String, String)>>,
        awaited_targets: RefCell<Vec<String>>,
    }

    impl FaultEffects {
        fn failing(fail_reason: &'static str) -> Self {
            Self {
                fail_reason,
                mode: "refuse",
                lands: false,
                writes: RefCell::new(Vec::new()),
                awaited_targets: RefCell::new(Vec::new()),
            }
        }

        fn retained(fail_reason: &'static str, lands: bool) -> Self {
            Self {
                mode: RETAINED,
                lands,
                ..Self::failing(fail_reason)
            }
        }

        fn healthy() -> Self {
            Self::failing("never")
        }

        fn write_reasons(&self) -> Vec<String> {
            self.writes
                .borrow()
                .iter()
                .map(|(reason, _)| reason.clone())
                .collect()
        }
    }

    impl QueueConsumeWriteEffects for FaultEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            Ok(fs::read_to_string(file)?)
        }

        fn atomic_write(&self, file: &Path, content: &str) -> Result<()> {
            self.writes
                .borrow_mut()
                .push(("atomic_write".to_string(), content.to_string()));
            agent_doc_fs::write_atomic(file, content.as_bytes())
        }

        fn converge_document_or_disk(
            &self,
            file: &Path,
            target_content: &str,
            _source_content: &str,
            reason: &str,
        ) -> Result<()> {
            self.writes
                .borrow_mut()
                .push((reason.to_string(), target_content.to_string()));
            if reason != self.fail_reason {
                return agent_doc_fs::write_atomic(file, target_content.as_bytes());
            }
            if self.mode == RETAINED {
                if self.lands {
                    agent_doc_fs::write_atomic(file, target_content.as_bytes())?;
                }
                anyhow::bail!(
                    "visible document write retained [{}] [recovery={}]",
                    agent_doc_turn::write_ownership::RETAINED_DELIVERY_PROJECTION_PENDING_TOKEN,
                    "await_editor_replica_no_disk_write"
                );
            }
            anyhow::bail!("injected {reason} write failure")
        }

        fn await_retained_queue_write_landed(
            &self,
            file: &Path,
            target_content: &str,
            retired_completion_keys: &HashSet<String>,
        ) -> Result<bool> {
            self.awaited_targets
                .borrow_mut()
                .push(target_content.to_string());
            Ok(queue_write_landed(
                target_content,
                &fs::read_to_string(file)?,
                retired_completion_keys,
            ))
        }
    }

    fn response_id() -> String {
        agent_doc_markdown_ast::exchange_tree::ResponseTurnCellPolicy::from_response(Some(RESPONSE))
            .response_id()
            .to_string()
    }

    /// The closeout's authority cut: response already materialized, the
    /// answered `do [#atomic]` head still live.
    fn fixture() -> (TempDir, std::path::PathBuf, String) {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("session.md");
        let content = format!(
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:exchange -->\n{}<!-- /agent:exchange -->\n",
                "<!-- agent:queue -->\n",
                "- do [#atomic]\n",
                "- do [#later]\n",
                "<!-- /agent:queue -->\n",
            ),
            RESPONSE
        );
        fs::write(&doc, &content).unwrap();
        (tmp, doc, content)
    }

    fn queue_body(content: &str) -> String {
        let components = element::parse(content).unwrap();
        let queue = components
            .iter()
            .find(|component| component.name == "queue")
            .expect("queue component");
        queue.content(content).to_string()
    }

    fn struck(content: &str) -> bool {
        queue_body(content).contains("~~do [#atomic]~~")
    }

    /// The struck row's own child subtree carries this response's lookup id.
    fn struck_row_linked(content: &str) -> bool {
        let body = queue_body(content);
        let Some(start) = body.find("~~do [#atomic]~~") else {
            return false;
        };
        let rest = &body[start..];
        let row_end = rest.find("\n- ").unwrap_or(rest.len());
        rest[..row_end].contains(&format!("**Response {}**", response_id()))
    }

    fn consume(
        doc: &Path,
        response: Option<&str>,
        effects: &dyn QueueConsumeWriteEffects,
    ) -> Result<Option<QueueConsumptionOutcome>> {
        consume_queue_prompts_for_done_ids_selected_with_outcome(
            doc,
            &["atomic".to_string()],
            &[],
            None,
            false,
            response,
            effects,
        )
    }

    fn backlink_pass(
        doc: &Path,
        before: &str,
        effects: &dyn QueueConsumeWriteEffects,
    ) -> Result<usize> {
        annotate_newly_completed_queue_prompts_with_response_id(
            doc, before, RESPONSE, false, effects,
        )
    }

    /// The defect as it shipped: strike and backlink are two writes, so a
    /// failure between them publishes a struck row with no Response child —
    /// and a replay cannot repair it, because its pre-write cut already holds
    /// the row struck, so nothing is "newly" struck any more.
    #[test]
    fn split_strike_then_backlink_failure_leaves_a_bare_struck_row() {
        let (_tmp, doc, before) = fixture();
        let effects = FaultEffects::failing("queue_response_backlink");

        consume(&doc, None, &effects)
            .unwrap()
            .expect("the answered head is consumed");
        backlink_pass(&doc, &before, &effects)
            .expect_err("the injected backlink write failure surfaces");

        let landed = fs::read_to_string(&doc).unwrap();
        assert!(struck(&landed), "{landed}");
        assert!(!struck_row_linked(&landed), "{landed}");

        // Replayed closeout: its pre-write cut is the already-struck document.
        let replayed = backlink_pass(&doc, &landed, &FaultEffects::healthy()).unwrap();
        assert_eq!(replayed, 0);
        assert!(!struck_row_linked(&fs::read_to_string(&doc).unwrap()));
    }

    #[test]
    fn closeout_strike_lands_with_its_response_child_in_one_write() {
        let (_tmp, doc, before) = fixture();
        let effects = FaultEffects::failing("queue_response_backlink");

        consume(&doc, Some(RESPONSE), &effects)
            .unwrap()
            .expect("the answered head is consumed");

        let landed = fs::read_to_string(&doc).unwrap();
        assert!(struck(&landed), "{landed}");
        assert!(struck_row_linked(&landed), "{landed}");
        assert!(queue_body(&landed).contains("- do [#later]\n"), "{landed}");
        assert_eq!(effects.write_reasons(), ["queue_consume"]);

        // The later standalone backlink pass is now a convergent no-op: it
        // never reaches the write the injected failure sits on.
        assert_eq!(backlink_pass(&doc, &before, &effects).unwrap(), 0);
        assert_eq!(effects.write_reasons(), ["queue_consume"]);
        assert_eq!(fs::read_to_string(&doc).unwrap(), landed);
    }

    #[test]
    fn failed_strike_write_lands_neither_and_replay_lands_both() {
        let (_tmp, doc, content) = fixture();

        consume(
            &doc,
            Some(RESPONSE),
            &FaultEffects::failing("queue_consume"),
        )
        .expect_err("the injected strike write failure surfaces");
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);

        consume(&doc, Some(RESPONSE), &FaultEffects::healthy())
            .unwrap()
            .expect("the replayed closeout consumes the head");
        let landed = fs::read_to_string(&doc).unwrap();
        assert!(struck(&landed), "{landed}");
        assert!(struck_row_linked(&landed), "{landed}");
    }

    #[test]
    fn retained_strike_delivery_carries_its_response_child() {
        // Never lands: the retained target is refused whole — no strike, no child.
        let (_tmp, doc, content) = fixture();
        let effects = FaultEffects::retained("queue_consume", false);
        consume(&doc, Some(RESPONSE), &effects).expect_err("an unproven landing keeps failing");
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);
        let awaited = effects.awaited_targets.borrow().clone();
        assert_eq!(awaited.len(), 1);
        assert!(
            struck(&awaited[0]) && struck_row_linked(&awaited[0]),
            "{}",
            awaited[0]
        );

        // Lands later: the landing proof is over the one target holding both.
        let effects = FaultEffects::retained("queue_consume", true);
        consume(&doc, Some(RESPONSE), &effects)
            .unwrap()
            .expect("a landed retained strike completes the consume");
        let landed = fs::read_to_string(&doc).unwrap();
        assert!(struck(&landed), "{landed}");
        assert!(struck_row_linked(&landed), "{landed}");
    }

    #[test]
    fn refused_response_projection_refuses_the_strike_too() {
        // `refusing to terminalize unpublished queue work` used to fire in the
        // separate backlink pass, after the strike had already landed.
        let (_tmp, doc, _) = fixture();
        let unpublished = RESPONSE.replace(
            "Completed `/work/tasks/atomic.md`.",
            "Completed `/work/tasks/atomic.md`; the fix remains uncommitted.",
        );
        let content = fs::read_to_string(&doc)
            .unwrap()
            .replace(RESPONSE, &unpublished);
        fs::write(&doc, &content).unwrap();
        let effects = FaultEffects::healthy();

        let err = consume(&doc, Some(&unpublished), &effects)
            .expect_err("the strike must not land without its child");

        assert!(
            format!("{err:#}").contains("#atomicstrikeresponse"),
            "{err:#}"
        );
        assert!(effects.write_reasons().is_empty());
        assert_eq!(fs::read_to_string(&doc).unwrap(), content);
    }

    #[test]
    fn done_id_mark_lands_with_its_response_child_in_one_write() {
        let (_tmp, doc, before) = fixture();
        let effects = FaultEffects::failing("queue_response_backlink");

        let marked = mark_completed_queue_prompts_for_done_ids_with_response(
            &doc,
            &["atomic".to_string()],
            false,
            Some(RESPONSE),
            &effects,
        )
        .unwrap();

        assert_eq!(marked, 1);
        let landed = fs::read_to_string(&doc).unwrap();
        assert!(struck(&landed), "{landed}");
        assert!(struck_row_linked(&landed), "{landed}");
        assert_eq!(effects.write_reasons(), ["queue_done_id_mark"]);
        assert_eq!(backlink_pass(&doc, &before, &effects).unwrap(), 0);
        assert_eq!(effects.write_reasons(), ["queue_done_id_mark"]);
    }

    #[test]
    fn strike_without_a_response_is_unchanged() {
        let (_tmp, doc, content) = fixture();
        let struck_only = content.replace("- do [#atomic]\n", "- ~~do [#atomic]~~\n");
        assert_eq!(
            project_closeout_strike_with_response_backlink(
                &doc,
                &content,
                struck_only.clone(),
                None
            )
            .unwrap(),
            struck_only
        );
        // A response that is not materialized in the target projects nothing.
        let absent = struck_only.replace(RESPONSE, "");
        assert_eq!(
            project_closeout_strike_with_response_backlink(
                &doc,
                &content.replace(RESPONSE, ""),
                absent.clone(),
                Some(RESPONSE),
            )
            .unwrap(),
            absent
        );
    }
}
