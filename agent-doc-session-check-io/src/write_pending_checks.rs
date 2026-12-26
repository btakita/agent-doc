//! Write-time pending capture/done closeout guards.

use anyhow::Result;
use std::path::Path;

use crate::{
    promised_backlog_item_inventory_shortfall, promised_plan_reference_shortfall,
    unresolved_backlog_capture_targets, unresolved_promised_backlog_item_ids,
};

#[derive(Clone, Debug, Default)]
pub struct PendingWriteFlags {
    pub has_pending_add: bool,
    pub has_pending_done: bool,
    pub pending_done_ids: Vec<String>,
    pub pending_kept_open_ids: Vec<String>,
    pub strict_closeout: bool,
    pub force_disk: bool,
    pub rerun_command_base: Option<String>,
}

fn log_closeout_guard(
    file: &Path,
    stage: agent_doc_flow::types::FlowStage,
    outcome: agent_doc_flow::types::FlowOutcome,
    reason: agent_doc_turn::closeout_guard::CloseoutGuardReason,
) {
    agent_doc_flow_io::log_flow_event(
        file,
        agent_doc_turn::closeout_guard::closeout_guard_event(stage, outcome, reason),
        agent_doc_ops_log_io::log_op,
    );
}

pub fn precommit_pending_capture_check(file: &Path) -> Result<()> {
    precommit_pending_capture_check_with_force_disk(file, false)
}

pub fn precommit_pending_capture_check_with_force_disk(
    file: &Path,
    force_disk: bool,
) -> Result<()> {
    let Some(state) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? else {
        return Ok(());
    };
    if state.had_pending_mutations && state.required_backlog_targets.is_empty() {
        return Ok(());
    }

    let Some(capture_id) = state.capture_id.as_deref() else {
        return Ok(());
    };
    let Some(capture) = crate::captured_response_guard_evidence(file, &state, capture_id)? else {
        return Ok(());
    };
    if capture
        .response_body
        .contains("<!-- no-pending-capture -->")
    {
        return Ok(());
    }

    let response_text =
        agent_doc_turn::closeout_signal::response_text_for_guards(&capture.response_body);
    if response_text.trim().is_empty() {
        return Ok(());
    }
    let missing_targets = unresolved_backlog_capture_targets(file, &state);
    if !agent_doc_turn::heuristics::response_explicitly_has_no_followups(&response_text)
        && !missing_targets.is_empty()
    {
        log_closeout_guard(
            file,
            agent_doc_flow::types::FlowStage::PreCommitGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingCaptureTargetMissing,
        );
        anyhow::bail!(
            "[finalize] pre-commit gate: active prompt required backlog capture in {} \
             but those tracked-work surfaces did not change this cycle\n\
             [finalize] hint: update those backlog targets before finalize, \
             explicitly state that there were no actionable follow-up items, \
             add <!-- no-pending-capture --> to suppress, \
             or set pending_capture_guard = \"warn\" to downgrade heuristic-only captures",
            missing_targets.join(", ")
        );
    }
    if !agent_doc_turn::heuristics::response_explicitly_has_no_followups(&response_text)
        && let Some((expected_count, promised_count)) =
            promised_backlog_item_inventory_shortfall(&state, &response_text)
    {
        log_closeout_guard(
            file,
            agent_doc_flow::types::FlowStage::PreCommitGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingCaptureInventoryShortfall,
        );
        anyhow::bail!(
            "[finalize] pre-commit gate: active #agent-doc-bug contract described at least {} distinct issue(s), \
             but the response only enumerated {} explicit backlog item(s) for target(s) {}\n\
             [finalize] hint: enumerate each transferred bug as a tracked backlog item in the response \
             (for example `- [ ] [#id] ...`) before finalize, \
             explicitly state that there were no actionable follow-up items, \
             add <!-- no-pending-capture --> to suppress, \
             or set pending_capture_guard = \"warn\" to downgrade heuristic-only captures",
            expected_count,
            promised_count,
            state
                .required_backlog_targets
                .iter()
                .map(|target| target.path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !agent_doc_turn::heuristics::response_explicitly_has_no_followups(&response_text)
        && let Some((expected_count, promised_count)) =
            promised_plan_reference_shortfall(file, &state, &response_text)
    {
        log_closeout_guard(
            file,
            agent_doc_flow::types::FlowStage::PreCommitGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingCapturePlanShortfall,
        );
        anyhow::bail!(
            "[finalize] pre-commit gate: active #agent-doc-bug contract required at least {} explicit plan reference(s), \
             but the response only cited {} existing plan path(s)\n\
             [finalize] hint: create each plan file and cite it in the response \
             (for example `Plan: tasks/agent-doc/plan-foo.md`) before finalize, \
             explicitly state that there were no actionable follow-up items, \
             add <!-- no-pending-capture --> to suppress, \
             or set pending_capture_guard = \"warn\" to downgrade heuristic-only captures",
            expected_count,
            promised_count
        );
    }
    let missing_ids = unresolved_promised_backlog_item_ids(file, &state, &response_text);
    if !agent_doc_turn::heuristics::response_explicitly_has_no_followups(&response_text)
        && !missing_ids.is_empty()
    {
        log_closeout_guard(
            file,
            agent_doc_flow::types::FlowStage::PreCommitGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingCapturePromisedIdsMissing,
        );
        anyhow::bail!(
            "[finalize] pre-commit gate: response promised new tracked item(s) {} \
             for explicit backlog target(s) {}, but those ids are still missing after this cycle\n\
             [finalize] hint: transfer every listed item into the explicit target backlog, \
             explicitly state that there were no actionable follow-up items, \
             add <!-- no-pending-capture --> to suppress, \
             or set pending_capture_guard = \"warn\" to downgrade heuristic-only captures",
            missing_ids.join(", "),
            state
                .required_backlog_targets
                .iter()
                .map(|target| target.path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if crate::untargeted_backlog_capture_unmet(file, &state)
        && !agent_doc_turn::heuristics::response_explicitly_has_no_followups(&response_text)
    {
        log_closeout_guard(
            file,
            agent_doc_flow::types::FlowStage::PreCommitGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingCaptureRequired,
        );
        anyhow::bail!(
            "[finalize] pre-commit gate: active prompt requested backlog capture \
             but no backlog mutations were recorded this cycle\n\
             [finalize] hint: re-run finalize with --pending-add flags, \
             explicitly state that there were no actionable follow-up items, \
             add <!-- no-pending-capture --> to suppress, \
             or set pending_capture_guard = \"warn\" to downgrade heuristic-only captures"
        );
    }

    if state.had_pending_mutations {
        return Ok(());
    }

    let mode = crate::resolve_pending_capture_mode_with_force_disk(file, force_disk)?;
    if mode != agent_doc_frontmatter::frontmatter::PendingCaptureGuardMode::Strict {
        return Ok(());
    }

    let signal = agent_doc_turn::heuristics::detect_uncaptured_recommendations(&response_text);
    let skip = match signal.estimated_count {
        0 => true,
        1 => signal.confidence < 0.7,
        _ => signal.confidence < 0.5,
    };
    if skip {
        return Ok(());
    }

    log_closeout_guard(
        file,
        agent_doc_flow::types::FlowStage::PreCommitGuard,
        agent_doc_flow::types::FlowOutcome::Blocked,
        agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingCaptureRecommendations,
    );
    anyhow::bail!(
        "[finalize] pre-commit gate: response contains ~{} recommendation-like items \
         but no --pending-add flags were used this cycle\n\
         [finalize] hint: re-run finalize with --pending-add flags, \
         add <!-- no-pending-capture --> to suppress, \
         or set pending_capture_guard = \"warn\" to downgrade",
        signal.estimated_count
    );
}

pub fn prewrite_pending_capture_check(
    file: &Path,
    response_body: &str,
    flags: &PendingWriteFlags,
) -> Result<()> {
    if !flags.strict_closeout {
        return Ok(());
    }

    // A reserved harness-owned effect is part of this cycle's outcome. Only
    // its operation adapter's exact applied/failed observation may settle it.
    agent_doc_cycle_state_io::inline_effect::ensure_open_cycle_terminal(file)?;

    let state = agent_doc_cycle_state_io::load_with_closeout_projection(file)?;
    let has_explicit_targets = state
        .as_ref()
        .is_some_and(|state| !state.required_backlog_targets.is_empty());
    if !has_explicit_targets
        && (state
            .as_ref()
            .is_some_and(|state| state.had_pending_mutations)
            || flags.has_pending_add
            || flags.has_pending_done)
    {
        return Ok(());
    }
    if response_body.contains("<!-- no-pending-capture -->") {
        return Ok(());
    }

    let response_text = agent_doc_turn::closeout_signal::response_text_for_guards(response_body);
    if response_text.trim().is_empty() {
        return Ok(());
    }
    let missing_targets = state
        .as_ref()
        .map(|state| unresolved_backlog_capture_targets(file, state))
        .unwrap_or_default();
    if !agent_doc_turn::heuristics::response_explicitly_has_no_followups(&response_text)
        && !missing_targets.is_empty()
    {
        log_closeout_guard(
            file,
            agent_doc_flow::types::FlowStage::PreWriteGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingCaptureTargetMissing,
        );
        anyhow::bail!(
            "[finalize] pre-write gate: active prompt required backlog capture in {} \
             but those tracked-work surfaces did not change this cycle\n\
             [finalize] hint: update those backlog targets before finalize, \
             explicitly state that there were no actionable follow-up items, \
             add <!-- no-pending-capture --> to suppress, \
             or set pending_capture_guard = \"warn\" to downgrade heuristic-only captures",
            missing_targets.join(", ")
        );
    }
    if !agent_doc_turn::heuristics::response_explicitly_has_no_followups(&response_text)
        && let Some((expected_count, promised_count)) = state
            .as_ref()
            .and_then(|state| promised_backlog_item_inventory_shortfall(state, &response_text))
    {
        log_closeout_guard(
            file,
            agent_doc_flow::types::FlowStage::PreWriteGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingCaptureInventoryShortfall,
        );
        anyhow::bail!(
            "[finalize] pre-write gate: active #agent-doc-bug contract described at least {} distinct issue(s), \
             but the response only enumerated {} explicit backlog item(s) for target(s) {}\n\
             [finalize] hint: enumerate each transferred bug as a tracked backlog item in the response \
             (for example `- [ ] [#id] ...`) before finalize, \
             explicitly state that there were no actionable follow-up items, \
             add <!-- no-pending-capture --> to suppress, \
             or set pending_capture_guard = \"warn\" to downgrade heuristic-only captures",
            expected_count,
            promised_count,
            state
                .as_ref()
                .map(|state| {
                    state
                        .required_backlog_targets
                        .iter()
                        .map(|target| target.path.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default()
        );
    }
    if !agent_doc_turn::heuristics::response_explicitly_has_no_followups(&response_text)
        && let Some((expected_count, promised_count)) = state
            .as_ref()
            .and_then(|state| promised_plan_reference_shortfall(file, state, &response_text))
    {
        log_closeout_guard(
            file,
            agent_doc_flow::types::FlowStage::PreWriteGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingCapturePlanShortfall,
        );
        anyhow::bail!(
            "[finalize] pre-write gate: active #agent-doc-bug contract required at least {} explicit plan reference(s), \
             but the response only cited {} existing plan path(s)\n\
             [finalize] hint: create each plan file and cite it in the response \
             (for example `Plan: tasks/agent-doc/plan-foo.md`) before finalize, \
             explicitly state that there were no actionable follow-up items, \
             add <!-- no-pending-capture --> to suppress, \
             or set pending_capture_guard = \"warn\" to downgrade heuristic-only captures",
            expected_count,
            promised_count
        );
    }
    let missing_ids = state
        .as_ref()
        .map(|state| unresolved_promised_backlog_item_ids(file, state, &response_text))
        .unwrap_or_default();
    if !agent_doc_turn::heuristics::response_explicitly_has_no_followups(&response_text)
        && !missing_ids.is_empty()
    {
        log_closeout_guard(
            file,
            agent_doc_flow::types::FlowStage::PreWriteGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingCapturePromisedIdsMissing,
        );
        anyhow::bail!(
            "[finalize] pre-write gate: response promised new tracked item(s) {} \
             for explicit backlog target(s) {}, but those ids are still missing after this cycle\n\
             [finalize] hint: transfer every listed item into the explicit target backlog, \
             explicitly state that there were no actionable follow-up items, \
             add <!-- no-pending-capture --> to suppress, \
             or set pending_capture_guard = \"warn\" to downgrade heuristic-only captures",
            missing_ids.join(", "),
            state
                .as_ref()
                .map(|state| {
                    state
                        .required_backlog_targets
                        .iter()
                        .map(|target| target.path.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default()
        );
    }
    if state
        .as_ref()
        .is_some_and(|state| crate::untargeted_backlog_capture_unmet(file, state))
        && !agent_doc_turn::heuristics::response_explicitly_has_no_followups(&response_text)
    {
        log_closeout_guard(
            file,
            agent_doc_flow::types::FlowStage::PreWriteGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingCaptureRequired,
        );
        anyhow::bail!(
            "[finalize] pre-write gate: active prompt requested backlog capture \
             but no backlog mutations were recorded this cycle\n\
             [finalize] hint: re-run finalize with --pending-add flags, \
             explicitly state that there were no actionable follow-up items, \
             add <!-- no-pending-capture --> to suppress, \
             or set pending_capture_guard = \"warn\" to downgrade heuristic-only captures"
        );
    }

    if state
        .as_ref()
        .is_some_and(|state| state.had_pending_mutations)
        || flags.has_pending_add
        || flags.has_pending_done
    {
        return Ok(());
    }

    let mode = crate::resolve_pending_capture_mode_with_force_disk(file, flags.force_disk)?;
    if mode != agent_doc_frontmatter::frontmatter::PendingCaptureGuardMode::Strict {
        return Ok(());
    }

    let signal = agent_doc_turn::heuristics::detect_uncaptured_recommendations(&response_text);
    let skip = match signal.estimated_count {
        0 => true,
        1 => signal.confidence < 0.7,
        _ => signal.confidence < 0.5,
    };
    if skip {
        return Ok(());
    }

    log_closeout_guard(
        file,
        agent_doc_flow::types::FlowStage::PreWriteGuard,
        agent_doc_flow::types::FlowOutcome::Blocked,
        agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingCaptureRecommendations,
    );
    anyhow::bail!(
        "[finalize] pre-write gate: response contains ~{} recommendation-like items \
         but no --pending-add flags were used this cycle\n\
         [finalize] hint: re-run finalize with --pending-add flags, \
         add <!-- no-pending-capture --> to suppress, \
         or set pending_capture_guard = \"warn\" to downgrade",
        signal.estimated_count
    );
}

#[derive(Clone, Copy, Default)]
pub struct PendingDoneCheckOptions<'a> {
    pub force_disk: bool,
    pub backlog_effects: Option<&'static dyn agent_doc_element_backlog_io::BacklogCommandEffects>,
    /// GH #123: structured completion outcomes THIS invocation requested
    /// (`--done`, `--review-resolve`). Unioned with the cycle state so the
    /// pre-commit gate reads the same evidence the pre-write gate already
    /// passed, even when the tracked-work envelope was retained and its cycle
    /// facts were never recorded.
    pub recorded_done_ids: &'a [String],
    /// GH #123: structured non-completion outcomes THIS invocation requested
    /// (`--backlog-gate`, `--backlog-edit`, ...). A structured outcome for an
    /// id always outranks the prose completion heuristic.
    pub kept_open_ids: &'a [String],
    /// GH #123: the response is already materialized (`write_applied`), so the
    /// cycle's commit is owed and captured-finalize recovery will complete it
    /// whatever this gate returns. A refusal here could only make `respond`
    /// report a terminal failure for a cycle that then commits; the gate is
    /// advisory instead, and the pre-write gate (same evidence) is the one
    /// that blocks.
    pub response_materialized: bool,
}

fn malformed_tracked_item_refs_completed_by_response(
    doc_content: &str,
    response_text: &str,
) -> Result<Vec<String>> {
    Ok(
        agent_doc_element_backlog::backlog::malformed_tracked_item_refs(doc_content)
            .into_iter()
            .filter(|item| {
                agent_doc_turn::closeout_signal::response_clearly_completes_pending_id(
                    response_text,
                    &item.item.id,
                )
            })
            .map(|item| item.reference())
            .collect(),
    )
}

#[cfg(test)]
pub fn precommit_pending_done_check(file: &Path) -> Result<()> {
    precommit_pending_done_check_with_options(file, PendingDoneCheckOptions::default())
}

pub fn precommit_pending_done_check_with_options(
    file: &Path,
    options: PendingDoneCheckOptions<'_>,
) -> Result<()> {
    let mode = crate::resolve_pending_done_mode_with_force_disk(file, options.force_disk)?;
    if mode != agent_doc_frontmatter::frontmatter::PendingCaptureGuardMode::Strict {
        return Ok(());
    }

    let Some(state) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? else {
        return Ok(());
    };

    let Some(capture_id) = state.capture_id.as_deref() else {
        return Ok(());
    };
    let Some(capture) = crate::captured_response_guard_evidence(file, &state, capture_id)? else {
        return Ok(());
    };
    if agent_doc_turn::closeout_signal::pending_done_suppressed(&capture.response_body) {
        return Ok(());
    }

    let response_text =
        agent_doc_turn::closeout_signal::response_text_for_guards(&capture.response_body);
    let doc_content = crate::resolve_current_document_content_with_force_disk(
        file,
        "precommit_pending_done_check",
        options.force_disk,
    )?;
    let malformed =
        malformed_tracked_item_refs_completed_by_response(&doc_content, &response_text)?;
    if !malformed.is_empty() {
        log_closeout_guard(
            file,
            agent_doc_flow::types::FlowStage::PreCommitGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingDoneMalformedTrackedItem,
        );
        anyhow::bail!(
            "[finalize] pre-commit gate: {}",
            agent_doc_element_backlog::backlog::malformed_tracked_item_interruption_message(
                &malformed
            )
        );
    }
    let open_tracked_work_ids =
        agent_doc_document::tracked_work_projection::open_tracked_work_ids(&doc_content);
    // GH #123: every structured outcome for an id — recorded `--done`, a reap,
    // or this invocation's own `--done`/`--review-resolve`/`--backlog-gate`/
    // `--backlog-edit` — answers the gate before prose is consulted.
    let recorded_done_ids: Vec<String> = state
        .pending_done_ids
        .iter()
        .chain(state.reaped_pending_ids.iter())
        .chain(options.recorded_done_ids.iter())
        .cloned()
        .collect();
    let kept_open_ids: Vec<String> = state
        .pending_kept_open_ids
        .iter()
        .chain(state.pending_gated_ids.iter())
        .chain(options.kept_open_ids.iter())
        .cloned()
        .collect();
    let missing = agent_doc_turn::closeout_signal::tracked_work_completion_missing_done_ids(
        &response_text,
        &recorded_done_ids,
        &kept_open_ids,
        &open_tracked_work_ids,
    );
    if missing.is_empty() {
        return Ok(());
    }

    if crate::resolve_auto_done_with_force_disk(file, options.force_disk)? {
        let Some(backlog_effects) = options.backlog_effects else {
            anyhow::bail!(
                "auto_done is enabled for {} but backlog command effects are not installed",
                file.display()
            );
        };
        agent_doc_element_backlog_io::with_backlog_command_effects(backlog_effects, || {
            agent_doc_element_backlog_io::backlog_cmd::with_force_disk_pending_writes(
                options.force_disk,
                || {
                    for id in &missing {
                        auto_apply_pending_done_id(file, id)?;
                    }
                    Ok(())
                },
            )
        })?;
        agent_doc_cycle_state_io::record_pending_done_ids(file, &missing)?;
        agent_doc_cycle_state_io::mark_pending_mutations(file)?;
        eprintln!(
            "[finalize] auto_done: recorded {}",
            missing
                .iter()
                .map(|id| format!("--done {}", id))
                .collect::<Vec<_>>()
                .join(" ")
        );
        return Ok(());
    }

    let ids = missing
        .iter()
        .map(|id| format!("#{}", id))
        .collect::<Vec<_>>()
        .join(", ");
    let hint = missing
        .iter()
        .map(|id| format!("--done {}", id))
        .collect::<Vec<_>>()
        .join(" ");

    if options.response_materialized {
        // GH #123: the response already landed and the commit is owed; a
        // refusal cannot keep this cycle uncommitted, only make `respond`
        // disagree with the `session-check` verdict that follows.
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "pending_done_gate_post_write_advisory file={} missing={} reason=response_materialized_commit_owed (#gh123)",
                file.display(),
                ids
            ),
        );
        // GH #131 (`#trackedrepairterminates`): name the follow-up through the
        // write-ownership predicate so it is never a command the write path
        // refuses in the current state.
        let repair = agent_doc_turn::write_ownership::tracked_work_repair_instruction(
            agent_doc_document_realtime_io::observed_retained_write_ownership(file),
            &file.display().to_string(),
            &format!(
                "agent-doc write --commit {} --backlog-only {hint}",
                file.display()
            ),
        );
        eprintln!(
            "[finalize] warn: response appears to complete existing pending {ids} \
             but no matching `--done` or `--backlog-gate` was recorded this cycle; \
             the response is already written, so this cycle commits.\n\
             [finalize] hint: if the item is complete, follow up with {repair}"
        );
        return Ok(());
    }

    log_closeout_guard(
        file,
        agent_doc_flow::types::FlowStage::PreCommitGuard,
        agent_doc_flow::types::FlowOutcome::Blocked,
        agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingDoneMissing,
    );
    anyhow::bail!(
        "[finalize] pre-commit gate: response appears to complete existing pending {} \
         but no matching `--done` (completed) or `--backlog-gate` (kept open) was recorded this cycle\n\
         [finalize] hint: re-run finalize with {}, \
         add <!-- no-pending-done-guard --> to suppress, \
         or set pending_done_guard = \"warn\" to downgrade",
        ids,
        hint
    );
}

pub fn prewrite_pending_done_check(
    file: &Path,
    response_body: &str,
    flags: &PendingWriteFlags,
) -> Result<()> {
    if !flags.strict_closeout {
        return Ok(());
    }

    let mode = crate::resolve_pending_done_mode_with_force_disk(file, flags.force_disk)?;
    if mode != agent_doc_frontmatter::frontmatter::PendingCaptureGuardMode::Strict {
        return Ok(());
    }

    let state = agent_doc_cycle_state_io::load_with_closeout_projection(file)?;
    let mut recorded_done_ids = state
        .as_ref()
        .map(|state| state.pending_done_ids.clone())
        .unwrap_or_default();
    recorded_done_ids.extend(flags.pending_done_ids.clone());
    let mut kept_open_ids = state
        .as_ref()
        .map(|state| state.pending_kept_open_ids.clone())
        .unwrap_or_default();
    kept_open_ids.extend(flags.pending_kept_open_ids.clone());
    if agent_doc_turn::closeout_signal::pending_done_suppressed(response_body) {
        return Ok(());
    }

    let response_text = agent_doc_turn::closeout_signal::response_text_for_guards(response_body);
    let doc_content = crate::resolve_current_document_content_with_force_disk(
        file,
        "prewrite_pending_done_check",
        flags.force_disk,
    )?;
    let malformed =
        malformed_tracked_item_refs_completed_by_response(&doc_content, &response_text)?;
    if !malformed.is_empty() {
        log_closeout_guard(
            file,
            agent_doc_flow::types::FlowStage::PreWriteGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingDoneMalformedTrackedItem,
        );
        anyhow::bail!(
            "[finalize] pre-write gate: {}",
            agent_doc_element_backlog::backlog::malformed_tracked_item_interruption_message(
                &malformed
            )
        );
    }
    if crate::resolve_auto_done_with_force_disk(file, flags.force_disk)? {
        return Ok(());
    }
    let open_tracked_work_ids =
        agent_doc_document::tracked_work_projection::open_tracked_work_ids(&doc_content);
    let missing = agent_doc_turn::closeout_signal::tracked_work_completion_missing_done_ids(
        &response_text,
        &recorded_done_ids,
        &kept_open_ids,
        &open_tracked_work_ids,
    );
    if missing.is_empty() {
        return Ok(());
    }

    let ids = missing
        .iter()
        .map(|id| format!("#{}", id))
        .collect::<Vec<_>>()
        .join(", ");
    let hint = missing
        .iter()
        .map(|id| format!("--done {}", id))
        .collect::<Vec<_>>()
        .join(" ");
    let recovery = flags
        .rerun_command_base
        .as_ref()
        .map(|base| {
            format!(
                "\n[finalize] recovery: re-run the same response with {} {}",
                base, hint
            )
        })
        .unwrap_or_default();

    log_closeout_guard(
        file,
        agent_doc_flow::types::FlowStage::PreWriteGuard,
        agent_doc_flow::types::FlowOutcome::Blocked,
        agent_doc_turn::closeout_guard::CloseoutGuardReason::PendingDoneMissing,
    );
    anyhow::bail!(
        "[finalize] pre-write gate: response appears to complete existing pending {} \
         but no matching `--done` (completed) or `--backlog-gate` (kept open) was recorded this cycle\n\
         [finalize] hint: re-run finalize with {}, \
         add <!-- no-pending-done-guard --> to suppress, \
         or set pending_done_guard = \"warn\" to downgrade{}",
        ids,
        hint,
        recovery
    );
}

pub fn auto_apply_pending_done_if_enabled(
    file: &Path,
    response_body: &str,
    flags: &PendingWriteFlags,
    current_content: &mut String,
    backlog_effects: &'static dyn agent_doc_element_backlog_io::BacklogCommandEffects,
) -> Result<()> {
    if !flags.strict_closeout || !crate::resolve_auto_done_with_force_disk(file, flags.force_disk)?
    {
        return Ok(());
    }
    if agent_doc_turn::closeout_signal::pending_done_suppressed(response_body) {
        return Ok(());
    }

    let state = agent_doc_cycle_state_io::load_with_closeout_projection(file)?;
    let mut recorded_done_ids = state
        .as_ref()
        .map(|state| state.pending_done_ids.clone())
        .unwrap_or_default();
    recorded_done_ids.extend(flags.pending_done_ids.clone());
    let mut kept_open_ids = state
        .as_ref()
        .map(|state| state.pending_kept_open_ids.clone())
        .unwrap_or_default();
    kept_open_ids.extend(flags.pending_kept_open_ids.clone());

    let doc_content = crate::resolve_current_document_content_with_force_disk(
        file,
        "auto_apply_pending_done_if_enabled",
        flags.force_disk,
    )?;
    let open_tracked_work_ids =
        agent_doc_document::tracked_work_projection::open_tracked_work_ids(&doc_content);
    let missing = agent_doc_turn::closeout_signal::tracked_work_completion_decision(
        agent_doc_turn::closeout_signal::TrackedWorkCompletionEvidence {
            response_body,
            recorded_done_ids: &recorded_done_ids,
            kept_open_ids: &kept_open_ids,
            open_tracked_work_ids: &open_tracked_work_ids,
        },
    );
    let agent_doc_turn::closeout_signal::TrackedWorkCompletionDecision::MissingDone {
        missing_ids: missing,
    } = missing
    else {
        return Ok(());
    };

    agent_doc_element_backlog_io::with_backlog_command_effects(backlog_effects, || {
        agent_doc_element_backlog_io::backlog_cmd::with_force_disk_pending_writes(
            flags.force_disk,
            || {
                for id in &missing {
                    auto_apply_pending_done_id(file, id)?;
                }
                Ok(())
            },
        )
    })?;
    agent_doc_cycle_state_io::record_pending_done_ids(file, &missing)?;
    agent_doc_cycle_state_io::mark_pending_mutations(file)?;
    *current_content = crate::resolve_current_document_content_with_force_disk(
        file,
        "auto_apply_pending_done_if_enabled_refresh",
        flags.force_disk,
    )?;
    eprintln!(
        "[finalize] auto_done: recorded {}",
        missing
            .iter()
            .map(|id| format!("--done {}", id))
            .collect::<Vec<_>>()
            .join(" ")
    );
    Ok(())
}

pub fn auto_apply_pending_done_id(file: &Path, id: &str) -> Result<()> {
    if let Some(component) =
        agent_doc_element_backlog_io::backlog_cmd::open_item_component_name(file, id)?
        && agent_doc_element::element::is_backlog_component(&component)
    {
        agent_doc_element_backlog_io::backlog_cmd::rederive_on_lost_write(
            file,
            "backlog_gate",
            || agent_doc_element_backlog_io::backlog_cmd::gate(file, id),
        )?;
    }
    enforce_review_done_guard(file, id)?;
    agent_doc_element_backlog_io::backlog_cmd::done(file, id)
}

pub fn enforce_review_done_guard(file: &Path, id: &str) -> Result<()> {
    let mode = crate::resolve_review_done_guard_mode(file)?;
    if mode == agent_doc_frontmatter::frontmatter::PendingCaptureGuardMode::Off {
        return Ok(());
    }
    let Some(component_name) =
        agent_doc_element_backlog_io::backlog_cmd::open_item_component_name(file, id)?
    else {
        return Ok(());
    };
    if agent_doc_element::element::is_review_component(&component_name) {
        return Ok(());
    }

    let normalized = agent_doc_element_backlog::backlog::normalize_pending_id(id);
    let message = format!(
        "review_done_guard: --done #{} resolved from agent:{} instead of agent:review; run --backlog-gate {} first or set review_done_guard = \"off\"",
        normalized, component_name, normalized
    );
    match mode {
        agent_doc_frontmatter::frontmatter::PendingCaptureGuardMode::Warn => {
            eprintln!("[write] warning: {}", message);
            Ok(())
        }
        agent_doc_frontmatter::frontmatter::PendingCaptureGuardMode::Strict => {
            log_closeout_guard(
                file,
                agent_doc_flow::types::FlowStage::PreWriteGuard,
                agent_doc_flow::types::FlowOutcome::Blocked,
                agent_doc_turn::closeout_guard::CloseoutGuardReason::ReviewDoneSourceNotReviewed,
            );
            anyhow::bail!("{}", message)
        }
        agent_doc_frontmatter::frontmatter::PendingCaptureGuardMode::Off => Ok(()),
    }
}

pub fn run_closeout_pending_maintenance(
    file: &Path,
    commit_required: bool,
    force_disk: bool,
    run_pending_maintenance: impl FnOnce(&Path, bool) -> Result<()>,
) -> Result<()> {
    if !commit_required {
        return Ok(());
    }
    let need = closeout_pending_maintenance_required(file, force_disk)?;
    if need == CloseoutPendingMaintenanceNeed::None {
        log_closeout_pending_maintenance_skip(file);
        return Ok(());
    }
    match run_pending_maintenance(file, force_disk) {
        Ok(()) => Ok(()),
        Err(err)
            if need == CloseoutPendingMaintenanceNeed::StatusOnly
                && !force_disk
                && editor_authority_resolution_unavailable(&err) =>
        {
            // Managed status is derived housekeeping. Try to land it in the
            // response commit when the authority is writable, but never turn
            // a listener without a registered replica into a new closeout
            // refusal. A later admission can reconcile the projection.
            log_closeout_pending_maintenance_skip(file);
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn log_closeout_pending_maintenance_skip(file: &Path) {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "closeout_pending_maintenance_skipped file={} basis=no_tracked_work_closeout",
            file.display()
        ),
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseoutPendingMaintenanceNeed {
    None,
    StatusOnly,
    Required,
}

fn closeout_pending_maintenance_required(
    file: &Path,
    force_disk: bool,
) -> Result<CloseoutPendingMaintenanceNeed> {
    if let Some(state) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? {
        // An abandoned cycle has no captured response to publish. Preserve the
        // final-gate refusal instead of letting derived status maintenance
        // start a new write/controller path ahead of that refusal.
        if state.phase == agent_doc_turn::CyclePhase::Abandoned {
            return Ok(CloseoutPendingMaintenanceNeed::None);
        }
        if state.had_pending_mutations
            || state.pending_added_this_cycle
            || !state.pending_done_ids.is_empty()
            || !state.reaped_pending_ids.is_empty()
            || !state.pending_gated_ids.is_empty()
            || !state.pending_added_ids.is_empty()
        {
            return Ok(CloseoutPendingMaintenanceNeed::Required);
        }
        if state.tracked_work_maintenance_required_at_preflight == Some(true) {
            return Ok(CloseoutPendingMaintenanceNeed::Required);
        }
    }

    let content = match crate::resolve_current_document_content_with_force_disk(
        file,
        "closeout_pending_maintenance_required",
        force_disk,
    ) {
        Ok(content) => content,
        Err(err) if !force_disk && editor_authority_resolution_unavailable(&err) => {
            let reason = editor_authority_resolution_reason(&err);
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "visible_write_editor_authority_unavailable file={} source=pending_maintenance reason={}",
                    file.display(),
                    reason
                ),
            );
            anyhow::bail!(
                "editor is the current authority for {}; editor authority unavailable: {}; disk is a non-authoritative replica and was not read",
                file.display(),
                if reason == "sync_pending" {
                    "editor_sync_pending"
                } else {
                    "editor_attached_model_missing"
                }
            );
        }
        Err(err) => return Err(err),
    };
    content_closeout_pending_maintenance_need(file, &content)
}

fn content_closeout_pending_maintenance_need(
    file: &Path,
    content: &str,
) -> Result<CloseoutPendingMaintenanceNeed> {
    if agent_doc_document::tracked_work_projection::tracked_work_maintenance_required(content)
        || agent_doc_element_done::prune_proven_redundant_terminal_debris(content).is_some()
    {
        return Ok(CloseoutPendingMaintenanceNeed::Required);
    }
    // The managed active component is derived from queue and tracked-work
    // state that this closeout may have changed. Reconcile it before the
    // closeout commit when possible, while retaining its weaker housekeeping
    // classification for an unavailable editor replica.
    if agent_doc_work_projection::reconcile_managed_active_items_for(file, content)?.is_some() {
        return Ok(CloseoutPendingMaintenanceNeed::StatusOnly);
    }
    Ok(CloseoutPendingMaintenanceNeed::None)
}

#[cfg(test)]
fn content_requires_closeout_pending_maintenance(content: &str) -> Result<bool> {
    Ok(
        content_closeout_pending_maintenance_need(Path::new("test.md"), content)?
            != CloseoutPendingMaintenanceNeed::None,
    )
}
fn editor_authority_resolution_unavailable(err: &anyhow::Error) -> bool {
    let detail = err
        .chain()
        .map(|cause| cause.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    detail.contains("editor_attached_model_missing")
        || detail.contains("editor_sync_pending")
        || detail.contains("recovery=retry_without_disk_write")
        || detail.contains("recovery=await_editor_replica_no_disk_write")
}

fn editor_authority_resolution_reason(err: &anyhow::Error) -> &'static str {
    let detail = err
        .chain()
        .map(|cause| cause.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    if detail.contains("editor_sync_pending") {
        "sync_pending"
    } else {
        "missing_replica"
    }
}

#[cfg(test)]
mod precommit_pending_capture_tests {
    use std::fs;
    use std::path::Path;

    #[test]
    fn terminal_debris_requires_closeout_pending_maintenance() {
        let content = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#current] Current item\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n",
            "- [ ] [#current] Superseded copy\n",
        );

        assert!(super::content_requires_closeout_pending_maintenance(content).unwrap());
    }

    #[test]
    fn managed_status_drift_requires_closeout_pending_maintenance() {
        let content = concat!(
            "<!-- agent:status -->\n",
            "<!-- /agent:status -->\n\n",
            "<!-- agent:queue -->\n",
            "- open item\n",
            "<!-- /agent:queue -->\n",
        );

        assert!(super::content_requires_closeout_pending_maintenance(content).unwrap());
        let reconciled = agent_doc_work_projection::reconcile_managed_active_items(content)
            .unwrap()
            .expect("status projection should be added");
        assert!(!super::content_requires_closeout_pending_maintenance(&reconciled).unwrap());
    }

    #[test]
    fn closeout_pending_maintenance_fails_closed_during_an_active_apply() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        std::fs::write(
            &file,
            "<!-- agent:backlog -->\n- [x] [#done] completed\n<!-- /agent:backlog -->\n",
        )
        .unwrap();
        let active = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&file).unwrap();

        let error = super::run_closeout_pending_maintenance(&file, true, false, |file, _| {
            let _guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
            Ok(())
        })
        .unwrap_err();
        assert!(
            error.to_string().contains("queue mutation deferred"),
            "{error:#}"
        );
        drop(active);

        super::run_closeout_pending_maintenance(&file, true, false, |file, _| {
            let _guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
            Ok(())
        })
        .unwrap();
    }

    struct TestBacklogCommandEffects;

    static TEST_BACKLOG_COMMAND_EFFECTS: TestBacklogCommandEffects = TestBacklogCommandEffects;

    impl agent_doc_element_backlog_io::BacklogCommandEffects for TestBacklogCommandEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> anyhow::Result<String> {
            Ok(fs::read_to_string(file)?)
        }

        fn force_disk_document_content(
            &self,
            file: &Path,
            _source: &str,
        ) -> anyhow::Result<String> {
            Ok(fs::read_to_string(file)?)
        }

        fn converge_or_disk_write(
            &self,
            file: &Path,
            _current_content: &str,
            target_content: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            fs::write(file, target_content)?;
            Ok(())
        }

        fn record_document_write_provenance(&self, _file: &Path, _content: &str) {}
    }

    fn setup_precommit(
        root: &std::path::Path,
        frontmatter: &str,
        response: &str,
        had_pending_mutations: bool,
    ) -> std::path::PathBuf {
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();
        let doc = root.join("doc.md");
        let content = format!("{frontmatter}## Exchange\n\nHello\n");
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&content), Some(&content)).unwrap();
        agent_doc_capture_io::capture_response(&doc, response).unwrap();
        if had_pending_mutations {
            agent_doc_cycle_state_io::mark_pending_mutations(&doc).unwrap();
        }
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_template",
            Some(&content),
            Some(&content),
        )
        .unwrap();
        doc
    }

    fn setup_precommit_with_pending(
        root: &std::path::Path,
        frontmatter: &str,
        response: &str,
        pending_body: &str,
        pending_done_ids: &[&str],
    ) -> std::path::PathBuf {
        setup_precommit_with_tracked_work(
            root,
            frontmatter,
            response,
            pending_body,
            None,
            pending_done_ids,
        )
    }

    fn setup_precommit_with_tracked_work(
        root: &std::path::Path,
        frontmatter: &str,
        response: &str,
        pending_body: &str,
        icebox_body: Option<&str>,
        pending_done_ids: &[&str],
    ) -> std::path::PathBuf {
        fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();
        let doc = root.join("doc.md");
        let mut content = format!(
            "{frontmatter}<!-- agent:exchange -->\n❯ Please reply\n<!-- /agent:exchange -->\n\n<!-- agent:pending -->\n{pending_body}<!-- /agent:pending -->\n"
        );
        if let Some(icebox_body) = icebox_body {
            content.push_str("\n<!-- agent:icebox -->\n");
            content.push_str(icebox_body);
            if !icebox_body.ends_with('\n') {
                content.push('\n');
            }
            content.push_str("<!-- /agent:icebox -->\n");
        }
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&content), Some(&content)).unwrap();
        agent_doc_capture_io::capture_response(&doc, response).unwrap();
        if !pending_done_ids.is_empty() {
            agent_doc_cycle_state_io::record_pending_done_ids(
                &doc,
                &pending_done_ids
                    .iter()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        }
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_template",
            Some(&content),
            Some(&content),
        )
        .unwrap();
        doc
    }

    fn write_backlog_doc(path: &Path, backlog_body: &str) {
        let content = format!(
            "---\nagent_doc_session: target\n---\n\n<!-- agent:backlog -->\n{backlog_body}<!-- /agent:backlog -->\n"
        );
        fs::write(path, content).unwrap();
    }

    fn backlog_component_hash(path: &Path) -> String {
        let content = fs::read_to_string(path).unwrap();
        let components = agent_doc_element::element::parse(&content).unwrap();
        let component = components
            .iter()
            .find(|component| agent_doc_element::element::is_backlog_component(&component.name))
            .unwrap();
        agent_doc_hash::content_hash(component.content(&content))
    }

    #[test]
    fn precommit_blocks_without_pending_add() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: strict\n---\n\n",
            "### Re: recommendations — opus-4-6\n\n## Recommendations\n1. Add regression coverage\n2. Update the spec\n",
            false,
        );

        let err = super::precommit_pending_capture_check(&doc).unwrap_err();
        assert!(err.to_string().contains("[finalize] pre-commit gate"));
        assert!(err.to_string().contains("--pending-add"));
    }

    #[test]
    fn precommit_passes_with_pending_add() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: strict\n---\n\n",
            "### Re: recommendations — opus-4-6\n\n## Recommendations\n1. Add regression coverage\n2. Update the spec\n",
            true,
        );

        super::precommit_pending_capture_check(&doc)
            .expect("should pass when pending mutations were recorded");
    }

    #[test]
    fn prewrite_pending_capture_accepts_pending_done_resolution() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: strict\n---\n\n",
            "### Re: #done1 — gpt-5\n\nImplemented and verified.\n",
            false,
        );
        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();

        super::prewrite_pending_capture_check(
            &doc,
            "### Re: #done1 — gpt-5\n\nImplemented and verified.\n",
            &super::PendingWriteFlags {
                has_pending_done: true,
                pending_done_ids: vec!["done1".to_string()],
                strict_closeout: true,
                ..Default::default()
            },
        )
        .expect("pending-done should satisfy do-id backlog capture");
    }

    #[test]
    fn precommit_pending_capture_accepts_recorded_pending_done_mutation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: strict\n---\n\n",
            "### Re: #done1 — gpt-5\n\nImplemented and verified.\n",
            false,
        );
        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();
        agent_doc_cycle_state_io::record_pending_done_ids(&doc, &["done1".to_string()]).unwrap();
        agent_doc_cycle_state_io::mark_pending_mutations(&doc).unwrap();

        super::precommit_pending_capture_check(&doc)
            .expect("recorded pending-done mutation should satisfy capture guard");
    }

    #[test]
    fn precommit_inactive_in_warn_mode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            "### Re: recommendations — opus-4-6\n\n## Recommendations\n1. Add regression coverage\n2. Update the spec\n",
            false,
        );

        super::precommit_pending_capture_check(&doc)
            .expect("should pass in warn mode — only post-commit session-check fires");
    }

    #[test]
    fn precommit_inactive_in_default_mode() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\n---\n\n",
            "### Re: recommendations — opus-4-6\n\n## Recommendations\n1. Add regression coverage\n2. Update the spec\n",
            false,
        );

        super::precommit_pending_capture_check(&doc).expect("should pass in default (warn) mode");
    }

    #[test]
    fn precommit_respects_suppression_marker() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: strict\n---\n\n",
            "### Re: recommendations — opus-4-6\n\n<!-- no-pending-capture -->\n## Recommendations\n1. Add regression coverage\n2. Update the spec\n",
            false,
        );

        super::precommit_pending_capture_check(&doc)
            .expect("should pass when suppression marker present");
    }

    #[test]
    fn precommit_blocks_single_unresolved_bug_without_pending_add() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: strict\n---\n\n",
            "### Re: tmux pane closure — opus-4-6\n\nBecause that session was still hitting the older tmux route/sync cleanup bug that #4qgx was meant to close.\n",
            false,
        );

        let err = super::precommit_pending_capture_check(&doc).unwrap_err();
        assert!(err.to_string().contains("[finalize] pre-commit gate"));
        assert!(err.to_string().contains("--pending-add"));
    }

    #[test]
    fn precommit_blocks_backlog_required_review_without_pending_add() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            "### Re: code review — opus-4-6\n\n1. High: Queue closeout can drift.\n2. Medium: Snapshot repair is too permissive.\n",
            false,
        );
        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();

        let err = super::precommit_pending_capture_check(&doc).unwrap_err();
        assert!(err.to_string().contains("requested backlog capture"));
        assert!(err.to_string().contains("--pending-add"));
    }

    #[test]
    fn precommit_allows_backlog_required_review_with_explicit_no_followups() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            "### Re: code review — opus-4-6\n\nNo new backlog item came out of this change.\n",
            false,
        );
        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();

        super::precommit_pending_capture_check(&doc)
            .expect("explicit no-follow-up proof should satisfy backlog-required closeout");
    }

    /// `#capturegatedispatched`: a coordinator cycle that put its actionable
    /// follow-ups into the queue with `agent-doc queue follow-up` (not
    /// `--pending-add`) recorded tracked work, so the generic capture
    /// requirement is met at both the pre-write and the pre-commit gate.
    #[test]
    fn queue_followups_satisfy_the_generic_backlog_capture_requirement() {
        let tmp = tempfile::TempDir::new().unwrap();
        let response = "### Re: dispatch — opus-4-6\n\nGH 326 phase 5 is running.\n";
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            response,
            false,
        );
        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();
        let flags = super::PendingWriteFlags {
            strict_closeout: true,
            ..Default::default()
        };
        // Control: without the follow-ups the same cycle is refused.
        let err = super::prewrite_pending_capture_check(&doc, response, &flags).unwrap_err();
        assert!(
            err.to_string().contains("requested backlog capture"),
            "{err:#}"
        );
        super::precommit_pending_capture_check(&doc).unwrap_err();

        agent_doc_cycle_state_io::mark_queue_followups_added(&doc).unwrap();
        super::prewrite_pending_capture_check(&doc, response, &flags)
            .expect("queue follow-up heads are tracked capture");
        super::precommit_pending_capture_check(&doc)
            .expect("queue follow-up heads are tracked capture");
    }

    /// `#capturegatedispatched`: start a worker on the live queue head `item`.
    fn start_worker(doc: &std::path::Path, item: &str, owner: &str) {
        let (_, claim) = agent_doc_queue_io::queue_claim::claim(doc, item, owner, 3600).unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            doc,
            item,
            owner,
            &format!("worker-{owner}"),
            3600,
            claim.generation,
        )
        .unwrap();
    }

    /// `#capturegatedispatched`: preflight recorded two drainable heads behind
    /// the generic capture requirement, then the coordinator claimed them for
    /// workers mid-cycle. The pre-write and pre-commit gates stay armed until
    /// every recorded head is worker-owned, and a claim no worker acknowledged
    /// is not ownership.
    #[test]
    fn worker_claims_on_every_recorded_head_release_the_generic_requirement() {
        let tmp = tempfile::TempDir::new().unwrap();
        let response = "### Re: dispatch — opus-4-6\n\nStarted workers for both heads.\n";
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            response,
            false,
        );
        let mut content = fs::read_to_string(&doc).unwrap();
        content.push_str(
            "\n<!-- agent:queue -->\n- #actionable-review\n- add the leftovers to the backlog\n<!-- /agent:queue -->\n",
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();
        agent_doc_cycle_state_io::record_backlog_capture_heads(
            &doc,
            &[
                "#actionable-review".to_string(),
                "add the leftovers to the backlog".to_string(),
            ],
        )
        .unwrap();
        let flags = super::PendingWriteFlags {
            strict_closeout: true,
            ..Default::default()
        };
        let armed = |doc: &std::path::Path| {
            let err = super::prewrite_pending_capture_check(doc, response, &flags).unwrap_err();
            assert!(
                err.to_string().contains("requested backlog capture"),
                "{err:#}"
            );
            let err = super::precommit_pending_capture_check(doc).unwrap_err();
            assert!(
                err.to_string().contains("requested backlog capture"),
                "{err:#}"
            );
        };

        armed(&doc);
        // A dispatch claim with no worker acknowledgement is not ownership.
        agent_doc_queue_io::queue_claim::claim(&doc, "#actionable-review", "subagent:a", 3600)
            .unwrap();
        armed(&doc);
        // One of the two heads worker-owned: still armed.
        start_worker(&doc, "#actionable-review", "subagent:a");
        armed(&doc);

        start_worker(&doc, "add the leftovers to the backlog", "subagent:b");
        super::prewrite_pending_capture_check(&doc, response, &flags)
            .expect("every head behind the requirement is worker-owned");
        super::precommit_pending_capture_check(&doc)
            .expect("every head behind the requirement is worker-owned");
    }

    /// `#capturegatedispatched`: a requirement with no recorded heads rests on
    /// operator text that is not a queue head, so worker claims never release
    /// it.
    #[test]
    fn worker_claims_never_release_a_requirement_with_no_recorded_heads() {
        let tmp = tempfile::TempDir::new().unwrap();
        let response = "### Re: dispatch — opus-4-6\n\nStarted a worker.\n";
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            response,
            false,
        );
        let mut content = fs::read_to_string(&doc).unwrap();
        content.push_str("\n<!-- agent:queue -->\n- #actionable-review\n<!-- /agent:queue -->\n");
        fs::write(&doc, &content).unwrap();
        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();
        start_worker(&doc, "#actionable-review", "subagent:a");

        let err = super::precommit_pending_capture_check(&doc).unwrap_err();
        assert!(
            err.to_string().contains("requested backlog capture"),
            "{err:#}"
        );
    }

    /// Queue follow-ups meet only the generic requirement: a response that
    /// lists untracked recommendations is still refused in strict mode.
    #[test]
    fn queue_followups_do_not_silence_uncaptured_recommendations() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: strict\n---\n\n",
            "### Re: recommendations — opus-4-6\n\n## Recommendations\n1. Add regression coverage\n2. Update the spec\n",
            false,
        );
        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();
        agent_doc_cycle_state_io::mark_queue_followups_added(&doc).unwrap();

        let err = super::precommit_pending_capture_check(&doc).unwrap_err();
        assert!(
            err.to_string().contains("recommendation-like items"),
            "{err:#}"
        );
    }

    #[test]
    fn precommit_blocks_when_explicit_backlog_target_is_unchanged() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            "### Re: #agent-doc-bug — opus-4-6\n\nTransferred issue notes.\n",
            false,
        );
        let target = tmp.path().join("bugs.md");
        write_backlog_doc(&target, "- [ ] [#old1] Existing item\n");

        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();
        agent_doc_cycle_state_io::record_backlog_target_requirements(
            &doc,
            &[agent_doc_cycle_state_io::BacklogTargetRequirement {
                path: std::fs::canonicalize(&target)
                    .unwrap()
                    .display()
                    .to_string(),
                component: Some("backlog".to_string()),
                baseline_hash: Some(backlog_component_hash(&target)),
                baseline_item_ids: vec!["old1".to_string()],
            }],
        )
        .unwrap();

        let err = super::precommit_pending_capture_check(&doc).unwrap_err();
        assert!(err.to_string().contains("required backlog capture in"));
        assert!(err.to_string().contains(target.to_string_lossy().as_ref()));
    }

    #[test]
    fn precommit_still_checks_explicit_backlog_target_after_current_pending_add() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            "### Re: #agent-doc-bug — opus-4-6\n\nPlanned item:\n- [ ] [#new1] New transferred item\n",
            true,
        );
        let target = tmp.path().join("bugs.md");
        write_backlog_doc(&target, "- [ ] [#old1] Existing item\n");

        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();
        agent_doc_cycle_state_io::record_backlog_target_requirements(
            &doc,
            &[agent_doc_cycle_state_io::BacklogTargetRequirement {
                path: std::fs::canonicalize(&target)
                    .unwrap()
                    .display()
                    .to_string(),
                component: Some("backlog".to_string()),
                baseline_hash: Some(backlog_component_hash(&target)),
                baseline_item_ids: vec!["old1".to_string()],
            }],
        )
        .unwrap();

        let err = super::precommit_pending_capture_check(&doc).unwrap_err();
        assert!(err.to_string().contains("required backlog capture in"));
        assert!(err.to_string().contains(target.to_string_lossy().as_ref()));
    }

    #[test]
    fn prewrite_still_checks_explicit_backlog_target_after_pending_add_flag() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            "### Re: #agent-doc-bug — gpt-5\n\nPlanned item:\n- [ ] [#new1] New transferred item\n",
            false,
        );
        let target = tmp.path().join("bugs.md");
        write_backlog_doc(&target, "- [ ] [#old1] Existing item\n");

        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();
        agent_doc_cycle_state_io::record_backlog_target_requirements(
            &doc,
            &[agent_doc_cycle_state_io::BacklogTargetRequirement {
                path: std::fs::canonicalize(&target)
                    .unwrap()
                    .display()
                    .to_string(),
                component: Some("backlog".to_string()),
                baseline_hash: Some(backlog_component_hash(&target)),
                baseline_item_ids: vec!["old1".to_string()],
            }],
        )
        .unwrap();

        let err = super::prewrite_pending_capture_check(
            &doc,
            "### Re: #agent-doc-bug — gpt-5\n\nPlanned item:\n- [ ] [#new1] New transferred item\n",
            &super::PendingWriteFlags {
                has_pending_add: true,
                strict_closeout: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("required backlog capture in"));
        assert!(err.to_string().contains(target.to_string_lossy().as_ref()));
    }

    #[test]
    fn precommit_allows_when_explicit_backlog_target_changed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            "### Re: #agent-doc-bug — opus-4-6\n\nTransferred issue notes.\n",
            false,
        );
        let target = tmp.path().join("bugs.md");
        write_backlog_doc(&target, "- [ ] [#old1] Existing item\n");
        let requirement = agent_doc_cycle_state_io::BacklogTargetRequirement {
            path: std::fs::canonicalize(&target)
                .unwrap()
                .display()
                .to_string(),
            component: Some("backlog".to_string()),
            baseline_hash: Some(backlog_component_hash(&target)),
            baseline_item_ids: vec!["old1".to_string()],
        };
        write_backlog_doc(
            &target,
            "- [ ] [#new1] New transferred item\n- [ ] [#old1] Existing item\n",
        );

        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();
        agent_doc_cycle_state_io::record_backlog_target_requirements(&doc, &[requirement]).unwrap();

        super::precommit_pending_capture_check(&doc)
            .expect("changed explicit backlog target should satisfy closeout");
    }

    #[test]
    fn precommit_blocks_when_bug_transfer_inventory_is_smaller_than_prompt_contract() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            "### Re: #agent-doc-bug — opus-4-6\n\nPlanned agent-doc backlog items:\n- [ ] [#zpc0] Existing transfer that landed\n- [ ] [#lvak] Turn admission projection follow-up\n",
            false,
        );
        let target = tmp.path().join("bugs.md");
        write_backlog_doc(
            &target,
            "- [ ] [#zpc0] Existing transfer that landed\n- [ ] [#lvak] Turn admission projection follow-up\n- [ ] [#old1] Existing item\n",
        );
        let requirement = agent_doc_cycle_state_io::BacklogTargetRequirement {
            path: std::fs::canonicalize(&target)
                .unwrap()
                .display()
                .to_string(),
            component: Some("backlog".to_string()),
            baseline_hash: Some("baseline".to_string()),
            baseline_item_ids: vec!["old1".to_string()],
        };

        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();
        agent_doc_cycle_state_io::record_backlog_target_requirements(&doc, &[requirement]).unwrap();
        agent_doc_cycle_state_io::record_required_explicit_backlog_item_count(&doc, 4).unwrap();

        let err = super::precommit_pending_capture_check(&doc).unwrap_err();
        assert!(
            err.to_string()
                .contains("described at least 4 distinct issue(s)")
        );
        assert!(
            err.to_string()
                .contains("only enumerated 2 explicit backlog item(s)")
        );
    }

    #[test]
    fn precommit_blocks_when_response_promises_multiple_new_target_items_but_only_some_exist() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            "### Re: #agent-doc-bug — opus-4-6\n\nPlanned agent-doc backlog items:\n- [ ] [#zpc0] Existing transfer that landed\n- [ ] [#mcrc] Uncommitted repair follow-up\n- [ ] [#lvls] Preserve list-shape constraint\n",
            false,
        );
        let target = tmp.path().join("bugs.md");
        write_backlog_doc(&target, "- [ ] [#old1] Existing item\n");
        let requirement = agent_doc_cycle_state_io::BacklogTargetRequirement {
            path: std::fs::canonicalize(&target)
                .unwrap()
                .display()
                .to_string(),
            component: Some("backlog".to_string()),
            baseline_hash: Some(backlog_component_hash(&target)),
            baseline_item_ids: vec!["old1".to_string()],
        };
        write_backlog_doc(
            &target,
            "- [ ] [#zpc0] Existing transfer that landed\n- [ ] [#old1] Existing item\n",
        );

        agent_doc_cycle_state_io::record_backlog_capture_requirement(&doc, true).unwrap();
        agent_doc_cycle_state_io::record_backlog_target_requirements(&doc, &[requirement]).unwrap();

        let err = super::precommit_pending_capture_check(&doc).unwrap_err();
        assert!(err.to_string().contains("promised new tracked item(s)"));
        assert!(err.to_string().contains("#mcrc"));
        assert!(err.to_string().contains("#lvls"));
    }

    #[test]
    fn precommit_blocks_when_bug_plan_reference_inventory_is_smaller_than_prompt_contract() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            "### Re: #agent-doc-bug — opus-4-6\n\nFiled two bugs.\nPlan: `tasks/agent-doc/plan-session-check-prefix-duplication.md`\n",
            false,
        );
        let plan = tmp
            .path()
            .join("tasks/agent-doc/plan-session-check-prefix-duplication.md");
        std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
        std::fs::write(&plan, "# Plan\n").unwrap();

        agent_doc_cycle_state_io::record_required_plan_reference_count(&doc, 2).unwrap();

        let err = super::precommit_pending_capture_check(&doc).unwrap_err();
        assert!(
            err.to_string()
                .contains("required at least 2 explicit plan reference(s)")
        );
        assert!(
            err.to_string()
                .contains("only cited 1 existing plan path(s)")
        );
    }

    #[test]
    fn precommit_allows_when_bug_plan_reference_inventory_matches_prompt_contract() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit(
            tmp.path(),
            "---\nagent_doc_session: test\npending_capture_guard: warn\n---\n\n",
            "### Re: #agent-doc-bug — opus-4-6\n\nFiled two bugs.\n1. **#scpd** Plan: `tasks/agent-doc/plan-session-check-prefix-duplication.md`\n2. **#nbla** Plan: `tasks/agent-doc/plan-chat-level-agent-doc-bug-contract.md`\n",
            false,
        );
        let first_plan = tmp
            .path()
            .join("tasks/agent-doc/plan-session-check-prefix-duplication.md");
        let second_plan = tmp
            .path()
            .join("tasks/agent-doc/plan-chat-level-agent-doc-bug-contract.md");
        std::fs::create_dir_all(first_plan.parent().unwrap()).unwrap();
        std::fs::write(&first_plan, "# Plan\n").unwrap();
        std::fs::write(&second_plan, "# Plan\n").unwrap();

        agent_doc_cycle_state_io::record_required_plan_reference_count(&doc, 2).unwrap();

        super::precommit_pending_capture_check(&doc)
            .expect("matching plan references should satisfy closeout");
    }

    #[test]
    fn precommit_pending_done_blocks_by_default_for_session_docs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_pending(
            tmp.path(),
            "---\nagent_doc_session: test\n---\n\n",
            "### Re: #4qja streaming orchestrate patchback — gpt-5\n\nImplemented the sequential orchestration streaming path for CRDT docs.\nVerification:\n- cargo test\n",
            "- [ ] [#4qja] Stream orchestrate patchback\n",
            &[],
        );

        let err = super::precommit_pending_done_check(&doc).unwrap_err();
        assert!(err.to_string().contains("[finalize] pre-commit gate"));
        assert!(err.to_string().contains("#4qja"));
        assert!(err.to_string().contains("--done 4qja"));
    }

    #[test]
    fn precommit_pending_done_passes_when_id_was_recorded() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_pending(
            tmp.path(),
            "---\nagent_doc_session: test\n---\n\n",
            "### Re: #4qja streaming orchestrate patchback — gpt-5\n\nImplemented the sequential orchestration streaming path for CRDT docs.\nVerification:\n- cargo test\n",
            "- [ ] [#4qja] Stream orchestrate patchback\n",
            &["4qja"],
        );

        super::precommit_pending_done_check(&doc)
            .expect("should pass when matching pending-done was recorded");
    }

    #[test]
    fn precommit_pending_done_auto_done_marks_item_done() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_pending(
            tmp.path(),
            "---\nagent_doc_session: test\nauto_done: true\n---\n\n",
            "### Re: #4qja streaming orchestrate patchback — gpt-5\n\nImplemented the sequential orchestration streaming path for CRDT docs.\nVerification:\n- cargo test\n",
            "- [ ] [#4qja] Stream orchestrate patchback\n",
            &[],
        );

        super::precommit_pending_done_check_with_options(
            &doc,
            super::PendingDoneCheckOptions {
                force_disk: true,
                backlog_effects: Some(&TEST_BACKLOG_COMMAND_EFFECTS),
                ..Default::default()
            },
        )
        .expect("auto_done should record and apply missing --done mutations");
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("- [x] [#4qja] Stream orchestrate patchback"));
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert!(state.pending_done_ids.contains(&"4qja".to_string()));
        assert!(state.had_pending_mutations);
    }

    #[test]
    fn prewrite_pending_done_auto_done_defers_mutation_until_response_lands() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_pending(
            tmp.path(),
            "---\nagent_doc_session: test\nauto_done: true\n---\n\n",
            "placeholder response",
            "- [ ] [#4qja] Stream orchestrate patchback\n",
            &[],
        );

        super::prewrite_pending_done_check(
            &doc,
            "### Re: #4qja streaming orchestrate patchback — gpt-5\n\nImplemented the sequential orchestration streaming path for CRDT docs.\nVerification:\n- cargo test\n",
            &super::PendingWriteFlags {
                strict_closeout: true,
                ..Default::default()
            },
        )
        .expect("auto_done should defer missing --done resolution to precommit");

        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("- [ ] [#4qja] Stream orchestrate patchback"));
    }

    #[test]
    fn precommit_pending_done_passes_when_id_was_kept_open() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_pending(
            tmp.path(),
            "---\nagent_doc_session: test\n---\n\n",
            "### Re: #fvtg rescope — gpt-5\n\nUpdated #fvtg to keep the rollout validation item open.\nVerification:\n- cargo test\n",
            "- [ ] [#fvtg] Rollout validation item\n",
            &[],
        );
        agent_doc_cycle_state_io::record_pending_kept_open_ids(&doc, &["fvtg".to_string()])
            .unwrap()
            .unwrap();

        super::precommit_pending_done_check(&doc)
            .expect("kept-open pending ids should not require --done");
    }

    #[test]
    fn prewrite_pending_done_uses_kept_open_flag_ids() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_pending(
            tmp.path(),
            "---\nagent_doc_session: test\n---\n\n",
            "placeholder response",
            "- [ ] [#fvtg] Rollout validation item\n",
            &[],
        );

        super::prewrite_pending_done_check(
            &doc,
            "### Re: #fvtg rescope — gpt-5\n\nUpdated #fvtg to keep the rollout validation item open.\nVerification:\n- cargo test\n",
            &super::PendingWriteFlags {
                pending_kept_open_ids: vec!["#FVTG".to_string()],
                strict_closeout: true,
                ..Default::default()
            },
        )
        .expect("pre-write kept-open ids should not require --done");
    }

    const GH123_COMPLETING_RESPONSE: &str = "### Re: do [#verify120] — opus\n\nImplemented the release check.\nVerification:\n- cargo test\n";

    /// GH #123: `--backlog-gate <id>` is a documented `do #id` closeout. The
    /// pre-commit gate must read this invocation's structured outcome even when
    /// the retained tracked-work envelope never recorded it in cycle state.
    #[test]
    fn precommit_pending_done_accepts_this_invocations_backlog_gate() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_pending(
            tmp.path(),
            "---\nagent_doc_session: test\n---\n\n",
            GH123_COMPLETING_RESPONSE,
            "- [ ] [#verify120] Verify the fix against a release\n",
            &[],
        );
        assert!(
            super::precommit_pending_done_check(&doc).is_err(),
            "fixture must exercise the gate: without a structured outcome it refuses"
        );

        let gated = vec!["verify120".to_string()];
        super::precommit_pending_done_check_with_options(
            &doc,
            super::PendingDoneCheckOptions {
                kept_open_ids: &gated,
                ..Default::default()
            },
        )
        .expect("an explicit --backlog-gate outranks the prose completion heuristic");

        let done = vec!["#VERIFY120".to_string()];
        super::precommit_pending_done_check_with_options(
            &doc,
            super::PendingDoneCheckOptions {
                recorded_done_ids: &done,
                ..Default::default()
            },
        )
        .expect("this invocation's --done satisfies the gate");
    }

    /// GH #123: recorded gated and reaped ids are structured outcomes too.
    #[test]
    fn precommit_pending_done_accepts_recorded_gated_or_reaped_ids() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_pending(
            tmp.path(),
            "---\nagent_doc_session: test\n---\n\n",
            GH123_COMPLETING_RESPONSE,
            "- [ ] [#verify120] Verify the fix against a release\n",
            &[],
        );
        agent_doc_cycle_state_io::record_pending_gated_ids(&doc, &["verify120".to_string()])
            .unwrap()
            .unwrap();
        super::precommit_pending_done_check(&doc)
            .expect("a recorded --backlog-gate outranks the prose completion heuristic");

        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_pending(
            tmp.path(),
            "---\nagent_doc_session: test\n---\n\n",
            GH123_COMPLETING_RESPONSE,
            "- [ ] [#verify120] Verify the fix against a release\n",
            &[],
        );
        agent_doc_cycle_state_io::record_reaped_pending_ids(&doc, &["verify120".to_string()])
            .unwrap()
            .unwrap();
        super::precommit_pending_done_check(&doc)
            .expect("a recorded reap outranks the prose completion heuristic");
    }

    /// GH #123: once the response is materialized the commit is owed and
    /// captured-finalize recovery completes it, so a refusal here only made
    /// `respond` report `terminal_failure` for a cycle `session-check` then
    /// called committed. The gate must not disagree with the durable outcome.
    #[test]
    fn precommit_pending_done_is_advisory_once_response_materialized() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_pending(
            tmp.path(),
            "---\nagent_doc_session: test\n---\n\n",
            GH123_COMPLETING_RESPONSE,
            "- [ ] [#verify120] Verify the fix against a release\n",
            &[],
        );
        super::precommit_pending_done_check_with_options(
            &doc,
            super::PendingDoneCheckOptions {
                response_materialized: true,
                ..Default::default()
            },
        )
        .expect("a materialized response's owed commit is not refused");
        let err = super::precommit_pending_done_check(&doc).unwrap_err();
        assert!(
            err.to_string().contains("`--backlog-gate`"),
            "the refusal names every structured outcome that satisfies it: {err}"
        );
    }

    #[test]
    fn precommit_pending_done_blocks_for_icebox_only_item_without_recorded_done() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_tracked_work(
            tmp.path(),
            "---\nagent_doc_session: test\n---\n\n",
            "### Re: #ice01 parked follow-up — gpt-5\n\nImplemented the parked follow-up.\n",
            "- [ ] [#keep1] Keep backlog item\n",
            Some("- [ ] [#ice01] Parked follow-up\n"),
            &[],
        );

        let err = super::precommit_pending_done_check(&doc).unwrap_err();
        assert!(err.to_string().contains("#ice01"));
        assert!(err.to_string().contains("--done ice01"));
    }

    #[test]
    fn precommit_pending_done_warn_mode_skips_precommit_block() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_pending(
            tmp.path(),
            "---\nagent_doc_session: test\npending_done_guard: warn\n---\n\n",
            "### Re: #4qja streaming orchestrate patchback — gpt-5\n\nImplemented the sequential orchestration streaming path for CRDT docs.\nVerification:\n- cargo test\n",
            "- [ ] [#4qja] Stream orchestrate patchback\n",
            &[],
        );

        super::precommit_pending_done_check(&doc)
            .expect("warn mode should defer to post-commit session-check");
    }

    #[test]
    fn precommit_pending_done_respects_suppression_marker() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = setup_precommit_with_pending(
            tmp.path(),
            "---\nagent_doc_session: test\n---\n\n",
            "### Re: #4qja streaming orchestrate patchback — gpt-5\n\n<!-- no-pending-done-guard -->\nImplemented the sequential orchestration streaming path for CRDT docs.\nVerification:\n- cargo test\n",
            "- [ ] [#4qja] Stream orchestrate patchback\n",
            &[],
        );

        super::precommit_pending_done_check(&doc)
            .expect("suppression marker should disable the pre-commit pending-done gate");
    }
}
