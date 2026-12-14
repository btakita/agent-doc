//! Write convergence adapters.
//!
//! This crate connects pure realtime/write policy to the Lazily/CP document
//! authority and to purpose-specific durable recovery records. It keeps those
//! decision graphs out of the orchestration command crate.

use agent_doc_document::write_normalization::{
    AGENT_RESPONSE_COMPONENT, blank_components_except,
    convergence_recovered_editor_wins_for_payload,
    convergence_recovered_editor_wins_outside_response, strip_boundary_for_dedup,
};
use agent_doc_document_realtime::write_policy::{
    AckMismatchRecovery, FullContentSourceProof, OperatorReconcileStep, WholeBufferAuthority,
    WholeBufferAuthorityDecision, WholeBufferAuthorityFacts, WholeBufferDelivery,
    WholeBufferDeliveryAction, classify_socket_receipt_mismatch_recovery,
    decide_whole_buffer_delivery, dropped_prompt_lines_after_content_ours,
    editor_authority_blocks_disk_write, first_response_heading,
    ipc_snapshot_would_absorb_live_prompt_drift_after_preflight,
    live_prompt_drift_missing_block_committed_heading, live_prompt_drift_recovery_target,
    new_agent_response_headings, normalize_visible_recovery_compare, operator_reconcile_step,
    response_already_in_current, response_converged_in_visible_target,
    response_target_disjoint_from_user_edit, snapshot_contains_dropped_prompt,
};
use agent_doc_element_exchange::{
    duplicate_prompt_line_count, normalization_prefix_observation_counts,
    normalize_exchange_prefixes_for_targets, user_prompt_count_growth,
    verify_visible_normalization,
};
use agent_doc_element_exchange_io::DuplicatePromptRepairOptions;
use agent_doc_git_io::revision::content_matches_recent_committed_blob;
use agent_doc_ipc_io::editor_target::target_payload_to_editor;
use agent_doc_ipc_protocol::{
    AlreadyAppliedSnapshotOutcome, EditorBadStateFingerprint, FullContentIpcMode,
    FullContentRepairRedelivery, IpcDiskRepairReason, IpcLivePromptDriftState, IpcRepairDecision,
    IpcSnapshotSource, SocketDeliveryFailure, classify_socket_delivery_failure,
};
use agent_doc_queue::queue_prompt_drift::{
    dropped_queue_prompt_lines_after_content_ours, merge_visible_queue_additions_into_content_ours,
    preserve_content_ours_over_live_queue_deletions,
};
use agent_doc_turn::op_log::OpsLogEvent;
use agent_doc_turn::response_replay::{
    materialize_response_in_current_exchange, response_materialized_in_content,
};
use anyhow::{Context, Result};
use lazily::{DeadlineCore, TimelineSource};

fn live_editor_registration(
    file: &Path,
) -> Option<agent_doc_reliable_sync_io::liveness::EditorRegistration> {
    agent_doc_controller_io::project_controller::live_editor_registration_for_file(file)
        .ok()
        .flatten()
}

fn reliable_sync_editor_has_operator_text_authority(file: &Path) -> bool {
    agent_doc_crdt_relay_io::reliable_sync_editor_live_for_file(file)
}

fn target_payload_to_registered_editor(
    file: &Path,
    payload: &mut serde_json::Value,
    transport: &str,
) -> Option<agent_doc_reliable_sync_io::liveness::EditorRegistration> {
    let registration = live_editor_registration(file)?;
    target_payload_to_editor(
        file,
        payload,
        transport,
        &registration.editor_id,
        registration.pid,
    );
    Some(registration)
}

#[derive(Debug, Clone)]
pub struct EditorAuthorityGap {
    pub editor_id: Option<String>,
}
use std::collections::HashSet;
use std::path::Path;

pub mod retained_cli_write;

#[cfg(any(test, feature = "test-support"))]
const VISIBLE_WRITE_RECEIPT_TIMEOUT_MS: u64 = 100;
#[cfg(not(any(test, feature = "test-support")))]
const VISIBLE_WRITE_RECEIPT_TIMEOUT_MS: u64 = 6_000;
const VISIBLE_WRITE_RECEIPT_POLL_MS: u64 = 25;
/// `#lazily-hot-path` W1 — longest single park on the controller's receipt push.
///
/// The receipt lands through the controller, which pushes it the instant it
/// folds. The bounded chunk still protects against a dropped notification or a
/// controller transport interruption; the authoritative predicate is re-read
/// between chunks.
const VISIBLE_WRITE_RECEIPT_AWAIT_CHUNK_MS: u64 = VISIBLE_WRITE_RECEIPT_POLL_MS * 10;

/// Shared closeout budget for an editor's lazily-backed visible-write receipt.
///
/// Socket delivery, file-watcher delivery, and `already_applied` recovery must
/// all wait on the same authority boundary. Keeping this budget in one place
/// prevents a chain of contradictory 200/500ms timeouts from amplifying one
/// slow editor acknowledgement into duplicate delivery attempts.
pub fn visible_write_receipt_timeout() -> std::time::Duration {
    std::time::Duration::from_millis(VISIBLE_WRITE_RECEIPT_TIMEOUT_MS)
}

pub fn visible_write_receipt_poll_interval() -> std::time::Duration {
    std::time::Duration::from_millis(VISIBLE_WRITE_RECEIPT_POLL_MS)
}

fn log_flow_event(file: &Path, event: agent_doc_flow::types::FlowEvent) {
    let message =
        agent_doc_flow::types::flow_event_log_message(&file.display().to_string(), &event);
    agent_doc_ops_log_io::log_op(file, &message);
}

fn current_text_via_recovery_authority(
    file: &Path,
    source: &str,
) -> Result<Option<agent_doc_crdt_relay_io::CurrentText>> {
    #[cfg(any(test, feature = "test-support"))]
    if agent_doc_crdt_relay_io::embedded_relay_is_available_for_file(file) {
        return Ok(Some(agent_doc_crdt_relay_io::current_text_for_file(file)?));
    }
    agent_doc_controller_io::project_controller::current_text_via_controller_model_for_doc(
        file, source,
    )
}

pub fn checkpoint_document_baseline(file: &Path, snapshot_content: &str) -> Result<()> {
    agent_doc_snapshot_io::checkpoint_document_baseline(
        file,
        snapshot_content,
        agent_doc_ops_log_io::log_op,
    )?;
    Ok(())
}

pub fn checkpoint_ipc_baseline_nonfatal(
    file: &Path,
    snapshot_content: &str,
    saved_log_event: &str,
    success_message: Option<&str>,
) -> bool {
    if let Err(e) = agent_doc_snapshot_io::checkpoint_document_baseline(
        file,
        snapshot_content,
        agent_doc_ops_log_io::log_op,
    ) {
        eprintln!(
            "[write] WARNING: IPC write succeeded but snapshot save failed: {}. \
             Commit will auto-recover via divergence detection.",
            e
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "snapshot_save_failed_after_ipc file={} error={}",
                file.display(),
                e
            ),
        );
        return false;
    }

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "{saved_log_event} file={} snap_len={}",
            file.display(),
            snapshot_content.len()
        ),
    );
    if let Some(message) = success_message {
        eprintln!("{message}");
    }
    true
}

/// Merge the live editor `candidate` (operator-owned) with the agent's `content_ours`
/// against `base`.
///
/// `#semmergeargorder`: the roles are the ones every caller in this module means —
/// `candidate` is the visible editor text and `content_ours` is the agent's response
/// document. The body used to forward `candidate` into the merge's `ours_agent` slot,
/// so operator text was merged as the agent's and a conflicting operator edit (for
/// example deleting a queue line the agent struck) lost to the agent. The post-checks
/// read the same roles: operator prompts come from `candidate`, new response headings
/// from `content_ours`.
pub fn try_semantic_merge_convergence(
    base: &str,
    candidate: &str,
    content_ours: &str,
) -> Option<agent_doc_merge::document_cell_merge::DocumentCellMerge> {
    if agent_doc_markdown_ast::overlay::components(base).is_empty()
        || agent_doc_markdown_ast::overlay::components(candidate).is_empty()
        || agent_doc_markdown_ast::overlay::components(content_ours).is_empty()
    {
        return None;
    }

    let active =
        agent_doc_merge::document_cell_merge::ActiveNodes::new().active_component("exchange");
    let sm = agent_doc_merge::document_cell_merge::document_cell_merge_scoped(
        base,
        content_ours,
        candidate,
        &active,
    );

    if sm.merged_doc.is_empty() {
        return None;
    }
    if agent_doc_element::element::structural_corruption_reason(&sm.merged_doc).is_some() {
        return None;
    }
    if !dropped_prompt_lines_after_content_ours(base, candidate, &sm.merged_doc).is_empty() {
        return None;
    }
    if !dropped_queue_prompt_lines_after_content_ours(base, candidate, &sm.merged_doc).is_empty() {
        return None;
    }
    if !merge_keeps_operator_non_component_text(base, candidate, content_ours, &sm.merged_doc) {
        return None;
    }
    for heading in new_agent_response_headings(base, content_ours) {
        if !sm.merged_doc.contains(&heading) {
            return None;
        }
    }

    Some(sm)
}

/// Text outside components (frontmatter, headings, free prose) belongs to the operator:
/// the agent may not change it, and the merge must carry the operator's version.
fn merge_keeps_operator_non_component_text(
    base: &str,
    operator: &str,
    agent: &str,
    merged: &str,
) -> bool {
    let (Some(base_nc), Some(operator_nc), Some(agent_nc), Some(merged_nc)) = (
        blank_components_except(base, &[]),
        blank_components_except(operator, &[]),
        blank_components_except(agent, &[]),
        blank_components_except(merged, &[]),
    ) else {
        return false;
    };
    agent_nc == base_nc && merged_nc == operator_nc
}

fn preserves_visible_non_component_edits(base: &str, candidate: &str, _merged: &str) -> bool {
    let (Some(base_non_components), Some(candidate_non_components)) = (
        blank_components_except(base, &[]),
        blank_components_except(candidate, &[]),
    ) else {
        return false;
    };
    base_non_components == candidate_non_components
}

pub fn log_ipc_snapshot_adoption_allowed(
    file: &Path,
    source: &str,
    patch_id: Option<&str>,
    baseline: Option<&str>,
    content_ours: Option<&str>,
    decision: &IpcRepairDecision,
    was_blocked: bool,
) {
    if was_blocked {
        return;
    }
    let drift_recheck = match (baseline, content_ours) {
        (Some(base), Some(ours)) => ipc_snapshot_would_absorb_live_prompt_drift_after_preflight(
            base,
            &decision.snapshot_content,
            ours,
        ),
        _ => false,
    };
    let dup_recheck = content_ours
        .map(|ours| user_prompt_count_growth(ours, &decision.snapshot_content))
        .unwrap_or(0);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "ipc_snapshot_adoption_allowed file={} source={} patch_id={} snap_source={} snapshot_len={} snapshot_hash={} content_ours_len={} content_ours_hash={} drift_recheck={} dup_growth_recheck={}",
            file.display(),
            source,
            patch_id.unwrap_or("-"),
            decision.snap_source.label(),
            decision.snapshot_content.len(),
            agent_doc_hash::content_hash(&decision.snapshot_content),
            content_ours.map(|o| o.len()).unwrap_or(0),
            content_ours
                .map(agent_doc_hash::content_hash)
                .unwrap_or_else(|| "-".to_string()),
            drift_recheck,
            dup_recheck,
        ),
    );
}

struct StaleVisibleWriteContext<'a> {
    file: &'a Path,
    source: &'a str,
    patch_id: Option<&'a str>,
    baseline: Option<&'a str>,
    content_ours: Option<&'a str>,
    expected_response: &'a str,
}

fn visible_content_supersedes_visible_write_snapshot(
    context: &StaleVisibleWriteContext<'_>,
    snapshot_content: &str,
    visible_content: &str,
) -> bool {
    if strip_boundary_for_dedup(snapshot_content) == strip_boundary_for_dedup(visible_content) {
        return false;
    }
    if context.expected_response.trim().is_empty() {
        return false;
    }
    let response_present =
        response_materialized_in_content(context.expected_response, visible_content)
            || match (context.baseline, context.content_ours) {
                (Some(base), Some(ours)) => {
                    response_already_in_current(base, ours, visible_content)
                }
                _ => false,
            };
    if !response_present {
        return false;
    }
    let prompt_drift = match (context.baseline, context.content_ours) {
        (Some(base), Some(ours)) => {
            ipc_snapshot_would_absorb_live_prompt_drift_after_preflight(base, visible_content, ours)
        }
        _ => false,
    };
    agent_doc_ops_log_io::log_op(
        context.file,
        &format!(
            "{source}_visible_write_snapshot_stale_visible_adopted file={} patch_id={} visible_len={} visible_hash={} snapshot_len={} snapshot_hash={} response_present=true prompt_drift={}",
            context.file.display(),
            context.patch_id.unwrap_or("-"),
            visible_content.len(),
            agent_doc_hash::content_hash(visible_content),
            snapshot_content.len(),
            agent_doc_hash::content_hash(snapshot_content),
            prompt_drift,
            source = context.source
        ),
    );
    true
}

pub fn prefer_visible_content_over_stale_visible_write_snapshot(
    file: &Path,
    source: &str,
    patch_id: Option<&str>,
    baseline: Option<&str>,
    content_ours: Option<&str>,
    expected_response: &str,
    decision: &mut IpcRepairDecision,
) -> bool {
    if decision.snap_source != IpcSnapshotSource::LazilyVisibleWriteEvent {
        return false;
    }
    if decision.disk_repair_reason.is_some() {
        return false;
    }
    let Ok(visible_content) = std::fs::read_to_string(file) else {
        return false;
    };
    let context = StaleVisibleWriteContext {
        file,
        source,
        patch_id,
        baseline,
        content_ours,
        expected_response,
    };
    if !visible_content_supersedes_visible_write_snapshot(
        &context,
        &decision.snapshot_content,
        &visible_content,
    ) {
        return false;
    }
    *decision = IpcRepairDecision::file_read(visible_content);
    true
}

pub struct AlreadyAppliedSocketSnapshotContext<'a> {
    pub file: &'a Path,
    pub patch_id: &'a str,
    pub editor_id: Option<&'a str>,
    pub baseline: Option<&'a str>,
    pub content_ours: Option<&'a str>,
    pub normalize_prefix_lines: Option<&'a [String]>,
    pub expected_response: &'a str,
}

pub fn persist_already_applied_socket_content_ours_snapshot(
    effects: &dyn EditorConvergenceEffects,
    context: AlreadyAppliedSocketSnapshotContext<'_>,
) -> Result<AlreadyAppliedSnapshotOutcome> {
    let AlreadyAppliedSocketSnapshotContext {
        file,
        patch_id,
        editor_id,
        baseline,
        content_ours,
        normalize_prefix_lines,
        expected_response,
    } = context;
    let Some(ours) = content_ours else {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "ipc_socket_already_applied_no_content_ours_snapshot file={} patch_id={}",
                file.display(),
                patch_id
            ),
        );
        return Ok(AlreadyAppliedSnapshotOutcome::Persisted);
    };

    let mut publish_attempted = false;
    let mut visible_write_content = if !patch_id.is_empty() {
        file.canonicalize().ok().and_then(|canonical| {
            let project_root = agent_doc_project_root_io::resolve_ipc_project_root(&canonical);
            poll_visible_write_content_lazily_event_or_projection(
                file,
                &project_root,
                patch_id,
                std::time::Duration::ZERO,
                visible_write_receipt_poll_interval(),
            )
            .ok()
            .flatten()
            .map(|content| content.content)
        })
    } else {
        None
    };
    if visible_write_content.is_none() && !patch_id.is_empty() {
        publish_attempted = true;
        match effects
            .observe_lazily_current_text(file, "socket_already_applied_upgrade_legacy_receipt")
        {
            Ok(Some(content)) => {
                let response_present =
                    response_materialized_in_content(expected_response, &content)
                        || baseline
                            .is_some_and(|base| response_already_in_current(base, ours, &content));
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "ipc_socket_already_applied_live_buffer_published file={} patch_id={} response_present={} len={} hash={} action={}",
                        file.display(),
                        patch_id,
                        response_present,
                        content.len(),
                        agent_doc_hash::content_hash(&content),
                        if response_present {
                            "upgrade_lazily_receipt"
                        } else {
                            "retain_response_for_authoritative_retry"
                        },
                    ),
                );
                if !response_present {
                    log_ipc_proof_failure_with_recycle(
                        file,
                        "socket_already_applied",
                        Some(patch_id),
                        "published_live_buffer_missing_response",
                        "retry_response_cell_via_cp",
                        &format!(
                            "published_len={} published_hash={} response_sha256={}",
                            content.len(),
                            agent_doc_hash::content_hash(&content),
                            agent_doc_hash::content_hash(expected_response),
                        ),
                    );
                    return Ok(AlreadyAppliedSnapshotOutcome::NeedsAuthoritativeRetry);
                }
                agent_doc_controller_io::project_controller::record_visible_write_commit_candidate_for_file(
                    file,
                    patch_id,
                    &content,
                    "already_applied_live_buffer_publish_upgrade",
                )?;
                visible_write_content = Some(content);
            }
            Ok(None) => {}
            Err(err) => agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "ipc_socket_already_applied_live_buffer_publish_failed file={} patch_id={} error={}",
                    file.display(),
                    patch_id,
                    err.to_string().replace(char::is_whitespace, "_"),
                ),
            ),
        }
    }
    if visible_write_content.is_none() {
        let invariant = if patch_id.is_empty() {
            "already_applied_missing_patch_id"
        } else {
            "already_applied_missing_visible_write_receipt"
        };
        log_ipc_proof_failure_with_recycle(
            file,
            "socket_already_applied",
            (!patch_id.is_empty()).then_some(patch_id),
            invariant,
            "retry_without_secondary_transport_or_disk_write",
            &format!(
                "wait_ms=0 publish_attempted={} editor_buffer_authority_required=true disk_projection_ignored=true",
                publish_attempted,
            ),
        );
        return Ok(AlreadyAppliedSnapshotOutcome::NeedsAuthoritativeRetry);
    }
    let current_source = IpcSnapshotSource::LazilyVisibleWriteEvent;
    let current = visible_write_content;
    let mut repair_decision = IpcRepairDecision::content_ours(ours.to_string());
    if let Some(current) = current.as_deref()
        && strip_boundary_for_dedup(current) != strip_boundary_for_dedup(ours)
    {
        let response_present = response_materialized_in_content(expected_response, current)
            || baseline.is_some_and(|base| response_already_in_current(base, ours, current));
        let prompt_drift = baseline.is_some_and(|base| {
            ipc_snapshot_would_absorb_live_prompt_drift_after_preflight(base, current, ours)
        });
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "ipc_socket_already_applied_live_buffer_diverged file={} patch_id={} response_present={} current_len={} current_hash={} content_ours_len={} content_ours_hash={} prompt_drift={}",
                file.display(),
                patch_id,
                response_present,
                current.len(),
                agent_doc_hash::content_hash(current),
                ours.len(),
                agent_doc_hash::content_hash(ours),
                prompt_drift
            ),
        );
        // Prompt-shaped divergence is not enough to attribute activity to the
        // operator. Until the same authoritative cut proves the response is
        // present, this is unresolved delivery rather than user typing.
        if prompt_drift && response_present {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "finalize_typing_during_write file={} patch_id={} typed_delta_bytes={} response_present={} resolution=reliable_sync_visible_content_retained",
                    file.display(),
                    patch_id,
                    current.len() as i64 - ours.len() as i64,
                    response_present
                ),
            );
        }

        if !response_present {
            // `already_applied` is only a transport result. Even when a
            // visible-write receipt exists, it cannot authorize rebuilding a
            // whole document or writing a repaired disk image behind a live
            // editor. Retain the response operation and let the CP replay its
            // response-cell delta against a fresh canonical editor cut.
            log_ipc_proof_failure_with_recycle(
                file,
                "socket_already_applied",
                Some(patch_id),
                "visible_write_receipt_missing_response",
                "retry_response_cell_via_cp_without_disk_write",
                &format!(
                    "response_sha256={} visible_len={} visible_hash={} content_ours_len={} content_ours_hash={}",
                    agent_doc_hash::content_hash(expected_response),
                    current.len(),
                    agent_doc_hash::content_hash(current),
                    ours.len(),
                    agent_doc_hash::content_hash(ours)
                ),
            );
            return Ok(AlreadyAppliedSnapshotOutcome::NeedsAuthoritativeRetry);
        } else {
            repair_decision = match current_source {
                IpcSnapshotSource::LazilyVisibleWriteEvent => {
                    IpcRepairDecision::lazily_visible_write(current.to_string())
                }
                IpcSnapshotSource::FileRead | IpcSnapshotSource::ContentOurs => {
                    IpcRepairDecision::file_read(current.to_string())
                }
            };
            if let Some(lines) = normalize_prefix_lines
                && !lines.is_empty()
            {
                let normalized = normalize_exchange_prefixes_for_targets(
                    &repair_decision.snapshot_content,
                    lines,
                );
                if normalized != repair_decision.snapshot_content {
                    repair_decision = IpcRepairDecision::file_read_prefix_repair(
                        normalized,
                        current.to_string(),
                        lines,
                    );
                }
            }

            let before_response_dedupe = repair_decision.snapshot_content.clone();
            let response_deduped =
                dedupe_consecutive_response_blocks(&repair_decision.snapshot_content, file);
            if response_deduped != repair_decision.snapshot_content {
                repair_decision =
                    repair_decision.apply_ipc_dedupe(response_deduped, before_response_dedupe);
            }

            let pre_dedupe_snap = repair_decision.snapshot_content.clone();
            let (effective_snap, dedupe_repair) = dedupe_ipc_snapshot_content(
                file,
                baseline,
                &repair_decision.snapshot_content,
                "socket_already_applied_disk",
            )?;
            if dedupe_repair {
                repair_decision = repair_decision.apply_ipc_dedupe(effective_snap, pre_dedupe_snap);
            } else {
                repair_decision.snapshot_content = effective_snap;
            }
        }
    } else if let Some(current) = current.as_deref() {
        repair_decision = match current_source {
            IpcSnapshotSource::LazilyVisibleWriteEvent => {
                IpcRepairDecision::lazily_visible_write(current.to_string())
            }
            IpcSnapshotSource::FileRead | IpcSnapshotSource::ContentOurs => {
                IpcRepairDecision::file_read(current.to_string())
            }
        };
    }

    if prefer_visible_content_over_stale_visible_write_snapshot(
        file,
        "already_applied",
        Some(patch_id),
        baseline,
        Some(ours),
        expected_response,
        &mut repair_decision,
    ) {
        log_ipc_proof_failure_with_recycle(
            file,
            "socket_already_applied",
            Some(patch_id),
            "visible_write_receipt_superseded_by_worktree",
            "refresh_editor_cut_without_secondary_transport_or_disk_write",
            &format!(
                "worktree_len={} worktree_hash={}",
                repair_decision.snapshot_content.len(),
                agent_doc_hash::content_hash(&repair_decision.snapshot_content),
            ),
        );
        return Ok(AlreadyAppliedSnapshotOutcome::NeedsAuthoritativeRetry);
    }

    if expected_response.trim().is_empty() {
        log_ipc_proof_failure_with_recycle(
            file,
            "socket_already_applied",
            Some(patch_id),
            "already_applied_empty_response_probe",
            "authoritative_cp_retry",
            &format!(
                "snapshot_len={} snapshot_hash={} content_ours_len={} content_ours_hash={}",
                repair_decision.snapshot_content.len(),
                agent_doc_hash::content_hash(&repair_decision.snapshot_content),
                ours.len(),
                agent_doc_hash::content_hash(ours)
            ),
        );
        return Ok(AlreadyAppliedSnapshotOutcome::NeedsAuthoritativeRetry);
    }

    if repair_decision.snap_source == IpcSnapshotSource::ContentOurs {
        log_ipc_proof_failure_with_recycle(
            file,
            "socket_already_applied",
            Some(patch_id),
            "already_applied_unproven_content_ours",
            "authoritative_cp_retry",
            &format!(
                "snapshot_len={} snapshot_hash={} content_ours_len={} content_ours_hash={}",
                repair_decision.snapshot_content.len(),
                agent_doc_hash::content_hash(&repair_decision.snapshot_content),
                ours.len(),
                agent_doc_hash::content_hash(ours)
            ),
        );
        return Ok(AlreadyAppliedSnapshotOutcome::NeedsAuthoritativeRetry);
    }

    let response_present_in_snapshot =
        response_materialized_in_content(expected_response, &repair_decision.snapshot_content)
            || baseline.is_some_and(|base| {
                response_already_in_current(base, ours, &repair_decision.snapshot_content)
            });
    if !response_present_in_snapshot {
        log_ipc_proof_failure_with_recycle(
            file,
            "socket_already_applied",
            Some(patch_id),
            "already_applied_snapshot_missing_response",
            "retry_response_cell_via_cp",
            &format!(
                "response_sha256={} snapshot_len={} snapshot_hash={} content_ours_len={} content_ours_hash={}",
                agent_doc_hash::content_hash(expected_response),
                repair_decision.snapshot_content.len(),
                agent_doc_hash::content_hash(&repair_decision.snapshot_content),
                ours.len(),
                agent_doc_hash::content_hash(ours)
            ),
        );
        return Ok(AlreadyAppliedSnapshotOutcome::NeedsAuthoritativeRetry);
    }

    repair_ipc_decision_visible_state(
        effects,
        file,
        &mut repair_decision,
        Some(patch_id),
        |file, repaired_content, expected_bad_state| {
            try_ipc_full_content_response_fallback_from_source(
                effects,
                file,
                repaired_content,
                expected_bad_state,
            )
        },
    )?;
    let closeout_authority = decide_ipc_closeout_checkpoint(repair_decision.snap_source);
    if closeout_authority.action != WholeBufferDeliveryAction::Apply {
        log_ipc_proof_failure_with_recycle(
            file,
            "socket_already_applied",
            Some(patch_id),
            closeout_authority.reason,
            "retain_response_cell_for_cp_retry_without_disk_write",
            &format!(
                "snap_source={} action={} snapshot_len={} snapshot_hash={}",
                repair_decision.snap_source.label(),
                closeout_authority.action.as_str(),
                repair_decision.snapshot_content.len(),
                agent_doc_hash::content_hash(&repair_decision.snapshot_content),
            ),
        );
        return Ok(AlreadyAppliedSnapshotOutcome::NeedsAuthoritativeRetry);
    }
    if repair_decision.snap_source.is_visible_write_proven() {
        let proof = visible_write_disk_proof(file, editor_id, &repair_decision.snapshot_content);
        let disk_synced = write_visible_write_through_to_disk(
            effects,
            file,
            patch_id,
            &repair_decision.snapshot_content,
            proof,
        )?;
        if !disk_synced {
            log_ipc_proof_failure_with_recycle(
                file,
                "socket_already_applied",
                Some(patch_id),
                "visible_write_receipt_superseded_by_live_editor",
                "refresh_editor_cut_without_secondary_transport_or_disk_write",
                &format!(
                    "receipt_len={} receipt_hash={}",
                    repair_decision.snapshot_content.len(),
                    agent_doc_hash::content_hash(&repair_decision.snapshot_content),
                ),
            );
            return Ok(AlreadyAppliedSnapshotOutcome::NeedsAuthoritativeRetry);
        }
        mark_visible_write_live_buffer_synced_after_write(
            file,
            patch_id,
            editor_id,
            &repair_decision.snapshot_content,
        );
    }
    checkpoint_document_baseline(file, &repair_decision.snapshot_content)?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "ipc_socket_already_applied_snapshot file={} patch_id={} snap_source={} snap_len={} snap_hash={}",
            file.display(),
            patch_id,
            repair_decision.snap_source.label(),
            repair_decision.snapshot_content.len(),
            agent_doc_hash::content_hash(&repair_decision.snapshot_content)
        ),
    );
    Ok(AlreadyAppliedSnapshotOutcome::Persisted)
}

pub fn dedupe_consecutive_response_blocks(content: &str, file: &Path) -> String {
    agent_doc_element_exchange_io::dedupe_consecutive_response_blocks_with_log(
        content,
        file,
        agent_doc_ops_log_io::log_op,
    )
}

fn log_duplicate_prompt_residue_guard(file: &Path) {
    log_flow_event(
        file,
        agent_doc_template::structure_guard::template_structure_guard_event(
            agent_doc_template::structure_guard::TemplateStructureGuardReason::DuplicatePromptResidue,
            agent_doc_flow::types::FlowOutcome::FailedClosed,
        ),
    );
}

pub fn dedupe_ipc_snapshot_content(
    file: &Path,
    before: Option<&str>,
    content: &str,
    source: &str,
) -> Result<(String, bool)> {
    let singleton_repair =
        agent_doc_document::singleton_repair::repair_duplicate_singleton_components(
            before, content,
        );
    let singleton_changed = singleton_repair.is_some();
    let singleton_repaired = singleton_repair
        .as_ref()
        .map(|repair| repair.content.as_str())
        .unwrap_or(content);
    let (deduped, report) =
        agent_doc_element_exchange_io::repair_duplicate_prompt_artifacts_with_log(
            singleton_repaired,
            file,
            DuplicatePromptRepairOptions::new(source)
                .with_before(before)
                .preserving(before),
            agent_doc_ops_log_io::log_op,
            log_duplicate_prompt_residue_guard,
        )?;
    let changed = singleton_changed || deduped != content;
    if let Some(repair) = &singleton_repair {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "duplicate_singleton_component_repaired file={} source={} groups={} removed={} canonical_source=before before_commit=true",
                file.display(),
                source,
                repair.groups.join(","),
                repair.removed
            ),
        );
    }
    if singleton_changed {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "ipc_snapshot_singleton_components_deduped file={} source={} before_commit=true",
                file.display(),
                source
            ),
        );
    }
    if singleton_changed || report.changed() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "ipc_snapshot_deduped file={} source={} before_commit=true",
                file.display(),
                source
            ),
        );
    }
    Ok((deduped, changed))
}

pub fn guard_ipc_snapshot_adoption_against_live_prompt_drift(
    file: &Path,
    source: &str,
    patch_id: Option<&str>,
    baseline: Option<&str>,
    content_ours: Option<&str>,
    decision: &mut IpcRepairDecision,
) -> bool {
    if decision.snap_source == IpcSnapshotSource::ContentOurs {
        return false;
    }
    let (Some(base), Some(ours)) = (baseline, content_ours) else {
        return false;
    };
    if let Some(reason) = agent_doc_element::element::structural_corruption_reason(ours) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "content_ours_adoption_refused_structural file={} source={} patch_id={} reason={} content_ours_len={} content_ours_hash={}",
                file.display(),
                source,
                patch_id.unwrap_or("-"),
                reason,
                ours.len(),
                agent_doc_hash::content_hash(ours),
            ),
        );
        return false;
    }
    if !ipc_snapshot_would_absorb_live_prompt_drift_after_preflight(
        base,
        &decision.snapshot_content,
        ours,
    ) {
        return false;
    }
    // `#cellcollide`: an editor receipt that carries the agent's written cells
    // exactly, and differs from `content_ours` only where the operator edited a
    // cell the agent did not write (queue, backlog, ...) or made a
    // non-overlapping edit inside a written non-exchange cell, is the per-cell
    // merge of both edits. It is not a collision: keep the receipt and report
    // no drift. Exchange, unscoped text and structure keep the strict rules.
    if decision.snap_source.is_visible_write_proven()
        && let Some(drift) =
            agent_doc_document_realtime::cell_collision::candidate_drift_confined_to_unowned_cells(
                base,
                &decision.snapshot_content,
                ours,
            )
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "live_prompt_drift_unowned_cells_preserved file={} source={} patch_id={} drifted_cells={} merged_owned_cells={} candidate_len={} candidate_hash={} content_ours_len={} content_ours_hash={} reason=cell_disjoint_operator_edit (#cellcollide)",
                file.display(),
                source,
                patch_id.unwrap_or("-"),
                drift.drifted_cells.join(","),
                drift.merged_owned_cells.join(","),
                decision.snapshot_content.len(),
                agent_doc_hash::content_hash(&decision.snapshot_content),
                ours.len(),
                agent_doc_hash::content_hash(ours),
            ),
        );
        decision.live_prompt_drift_state = IpcLivePromptDriftState::VisibleResponsePreserved;
        return false;
    }

    let candidate = decision.snapshot_content.clone();
    decision.live_prompt_drift_state = IpcLivePromptDriftState::Detected;
    let candidate_structure =
        agent_doc_template::normalize_editor_visible_template_structure(&candidate);
    if let Ok(normalized) = &candidate_structure
        && normalized != &candidate
    {
        decision.snapshot_content = normalized.clone();
        decision.disk_repair_reason = Some(IpcDiskRepairReason::LivePromptDrift);
        decision.editor_bad_state = Some(EditorBadStateFingerprint::new(candidate.clone()));
        decision.redeliver_editor = true;
        decision.live_prompt_drift_state = IpcLivePromptDriftState::SnapshotReconciled;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "ipc_visible_candidate_structure_normalized file={} source={} patch_id={} candidate_hash={} repaired_hash={}",
                file.display(),
                source,
                patch_id.unwrap_or("-"),
                agent_doc_hash::content_hash(&candidate),
                agent_doc_hash::content_hash(normalized),
            ),
        );
        return true;
    }
    if candidate_structure.is_err() {
        let ours_structure = agent_doc_template::normalize_editor_visible_template_structure(ours);
        if let Ok(normalized_ours) = ours_structure {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "ipc_invalid_visible_candidate_recovered file={} source={} patch_id={} candidate_hash={} recovery=content_ours_full_document",
                    file.display(),
                    source,
                    patch_id.unwrap_or("-"),
                    agent_doc_hash::content_hash(&candidate),
                ),
            );
            decision
                .replace_snapshot_with_content_ours_for_live_prompt_drift(&normalized_ours, true);
            return true;
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "ipc_invalid_visible_candidate_deferred file={} source={} patch_id={} candidate_hash={} reason=no_structurally_valid_full_document_target",
                file.display(),
                source,
                patch_id.unwrap_or("-"),
                agent_doc_hash::content_hash(&candidate),
            ),
        );
        return true;
    }
    let (queue_reconciled_ours, ignored_queue_deletions) =
        preserve_content_ours_over_live_queue_deletions(base, &candidate, ours);
    let prior_source = decision.snap_source.label();
    log_flow_event(
        file,
        agent_doc_flow::types::FlowEvent::new(
            agent_doc_flow::types::FlowName::DocumentMutation,
            agent_doc_flow::types::FlowStage::IpcSnapshotAdoption,
            agent_doc_flow::types::FlowOutcome::Blocked,
        )
        .with_reason("live_prompt_drift_after_preflight"),
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "ipc_snapshot_adoption_blocked file={} source={} patch_id={} snap_source={} reason=live_prompt_drift_after_preflight candidate_len={} candidate_hash={} content_ours_len={} content_ours_hash={}",
            file.display(),
            source,
            patch_id.unwrap_or("-"),
            prior_source,
            decision.snapshot_content.len(),
            agent_doc_hash::content_hash(&decision.snapshot_content),
            ours.len(),
            agent_doc_hash::content_hash(ours)
        ),
    );
    log_ipc_proof_failure_with_recycle(
        file,
        source,
        patch_id,
        "live_prompt_drift_after_preflight",
        "visible_repair_required",
        &format!(
            "snap_source={} candidate_len={} candidate_hash={} content_ours_len={} content_ours_hash={}",
            prior_source,
            decision.snapshot_content.len(),
            agent_doc_hash::content_hash(&decision.snapshot_content),
            ours.len(),
            agent_doc_hash::content_hash(ours)
        ),
    );
    let _ = agent_doc_cycle_state_io::record_ipc_snapshot_adoption_blocked(file);

    if !ignored_queue_deletions.is_empty() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_live_deletion_ignored file={} source={} patch_id={} count={} reason=unproven_ipc_candidate_queue_deletion",
                file.display(),
                source,
                patch_id.unwrap_or("-"),
                ignored_queue_deletions.len()
            ),
        );
    }

    let response_headings = new_agent_response_headings(base, &queue_reconciled_ours);
    let candidate_response_headings = new_agent_response_headings(base, &candidate);
    let visible_write_response_present = decision.snap_source.is_visible_write_proven()
        && ((!response_headings.is_empty()
            && response_converged_in_visible_target(base, &queue_reconciled_ours, &candidate))
            || (!candidate_response_headings.is_empty()
                && response_converged_in_visible_target(base, &candidate, &candidate)));
    if visible_write_response_present {
        if matches!(
            decision.disk_repair_reason,
            Some(IpcDiskRepairReason::PrefixDivergence)
        ) {
            let visible_candidate_has_non_component_edits =
                !preserves_visible_non_component_edits(base, &candidate, &candidate);
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "live_prompt_drift_visible_write_prefix_repair_evaluated file={} source={} patch_id={} visible_candidate_has_non_component_edits={} candidate_len={} candidate_hash={}",
                    file.display(),
                    source,
                    patch_id.unwrap_or("-"),
                    visible_candidate_has_non_component_edits,
                    candidate.len(),
                    agent_doc_hash::content_hash(&candidate),
                ),
            );
            if visible_candidate_has_non_component_edits {
                decision.disk_repair_reason = None;
                decision.editor_bad_state = None;
                decision.normalize_prefix_lines.clear();
                decision.redeliver_editor = false;
            }
            decision.live_prompt_drift_state = IpcLivePromptDriftState::VisibleResponsePreserved;
            return true;
        }
        if decision.snap_source.is_visible_write_proven() {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "live_prompt_drift_visible_write_authority_preserved file={} source={} patch_id={} candidate_len={} candidate_hash={} agent_target_len={} agent_target_hash={} reason=visible_write_contains_response",
                    file.display(),
                    source,
                    patch_id.unwrap_or("-"),
                    candidate.len(),
                    agent_doc_hash::content_hash(&candidate),
                    queue_reconciled_ours.len(),
                    agent_doc_hash::content_hash(&queue_reconciled_ours),
                ),
            );
            decision.disk_repair_reason = None;
            decision.editor_bad_state = None;
            decision.normalize_prefix_lines.clear();
            decision.redeliver_editor = false;
            decision.live_prompt_drift_state = IpcLivePromptDriftState::VisibleResponsePreserved;
            return true;
        }
        let dropped_visible_prompts =
            dropped_prompt_lines_after_content_ours(base, &candidate, &queue_reconciled_ours);
        let dropped_visible_queue =
            dropped_queue_prompt_lines_after_content_ours(base, &candidate, &queue_reconciled_ours);
        if dropped_visible_prompts.is_empty()
            && !dropped_visible_queue.is_empty()
            && preserves_visible_non_component_edits(base, &candidate, &candidate)
            && let Some(union) = merge_visible_queue_additions_into_content_ours(
                base,
                &candidate,
                &queue_reconciled_ours,
                &dropped_visible_queue,
            )
            .or_else(|| {
                agent_doc_merge_io::merge_contents(base, &queue_reconciled_ours, &candidate)
                    .ok()
                    .filter(|union| {
                        !agent_doc_merge::conflict_render::introduces_conflicts(
                            union,
                            &[base, &queue_reconciled_ours, &candidate],
                        )
                    })
                    .filter(|union| {
                        dropped_queue_prompt_lines_after_content_ours(base, &candidate, union)
                            .is_empty()
                    })
            })
            && response_converged_in_visible_target(base, &queue_reconciled_ours, &union)
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "live_prompt_drift_visible_write_component_reconciled file={} source={} patch_id={} candidate_len={} candidate_hash={} agent_target_len={} agent_target_hash={} union_len={} union_hash={} queue_prompts={} reason=visible_write_queue_component_reconcile",
                    file.display(),
                    source,
                    patch_id.unwrap_or("-"),
                    candidate.len(),
                    agent_doc_hash::content_hash(&candidate),
                    queue_reconciled_ours.len(),
                    agent_doc_hash::content_hash(&queue_reconciled_ours),
                    union.len(),
                    agent_doc_hash::content_hash(&union),
                    dropped_visible_queue.len(),
                ),
            );
            decision.replace_snapshot_with_content_ours_for_live_prompt_drift(&union, false);
            return true;
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "live_prompt_drift_agent_target_not_snapshot_authority file={} source={} patch_id={} live_candidate_contains_response=true visible_repair_required=false candidate_len={} candidate_hash={} agent_target_len={} agent_target_hash={}",
                file.display(),
                source,
                patch_id.unwrap_or("-"),
                candidate.len(),
                agent_doc_hash::content_hash(&candidate),
                queue_reconciled_ours.len(),
                agent_doc_hash::content_hash(&queue_reconciled_ours),
            ),
        );
        decision.replace_snapshot_with_content_ours_for_live_prompt_drift(
            &queue_reconciled_ours,
            false,
        );
        return true;
    }

    if !decision.snap_source.is_visible_write_proven()
        && let Some(sm) = try_semantic_merge_convergence(base, &candidate, &queue_reconciled_ours)
    {
        let merged_doc = sm.merged_doc.clone();
        let outcome_count = sm.outcomes.len();
        let conflict_count = sm.conflict_advisories.len();
        let merged_response_present = !response_headings.is_empty()
            && response_converged_in_visible_target(base, &queue_reconciled_ours, &merged_doc);
        let visible_repair_required = !visible_write_response_present;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "live_prompt_drift_semantic_merged file={} source={} patch_id={} base_len={} base_hash={} candidate_len={} candidate_hash={} content_ours_len={} content_ours_hash={} merged_len={} merged_hash={} outcomes={} conflicts={} visible_write_response_present={} merged_response_present={} visible_repair_required={} reason=node_keyed_semantic_merge",
                file.display(),
                source,
                patch_id.unwrap_or("-"),
                base.len(),
                agent_doc_hash::content_hash(base),
                candidate.len(),
                agent_doc_hash::content_hash(&candidate),
                queue_reconciled_ours.len(),
                agent_doc_hash::content_hash(&queue_reconciled_ours),
                merged_doc.len(),
                agent_doc_hash::content_hash(&merged_doc),
                outcome_count,
                conflict_count,
                visible_write_response_present,
                merged_response_present,
                visible_repair_required,
            ),
        );
        if conflict_count > 0 {
            let reasons: Vec<String> = sm
                .conflict_advisories
                .iter()
                .map(|advisory| {
                    format!(
                        "{}:{}:{}",
                        advisory.component,
                        advisory.id,
                        advisory.reason.token()
                    )
                })
                .collect();
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "document_cell_merge_conflict_projected file={} source={} patch_id={} conflict_count={} reasons={}",
                    file.display(),
                    source,
                    patch_id.unwrap_or("-"),
                    conflict_count,
                    reasons.join(","),
                ),
            );
            if let Err(e) = agent_doc_cycle_state_io::record_semantic_merge_conflict_advisories(
                file,
                &sm.conflict_advisories,
            ) {
                eprintln!(
                    "[write] warning: failed to project document_cell_merge conflict advisory: {e}"
                );
            }
        }
        decision.replace_snapshot_with_content_ours_for_live_prompt_drift(
            &merged_doc,
            visible_repair_required,
        );
        return true;
    }

    if !decision.snap_source.is_visible_write_proven()
        && response_target_disjoint_from_user_edit(
            base,
            &queue_reconciled_ours,
            &candidate,
            |base, ours, theirs| agent_doc_merge_io::merge_contents(base, ours, theirs).ok(),
        )
        && let Ok(union) =
            agent_doc_merge_io::merge_contents(base, &queue_reconciled_ours, &candidate)
        && !agent_doc_merge::conflict_render::introduces_conflicts(
            &union,
            &[base, &queue_reconciled_ours, &candidate],
        )
    {
        let union_response_present = !response_headings.is_empty()
            && response_converged_in_visible_target(base, &queue_reconciled_ours, &union);
        let visible_repair_required = !visible_write_response_present && !union_response_present;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "live_prompt_drift_forward_merged file={} source={} patch_id={} candidate_len={} candidate_hash={} union_len={} union_hash={} visible_write_response_present={} union_response_present={} visible_repair_required={} reason=independent_concurrent_edit",
                file.display(),
                source,
                patch_id.unwrap_or("-"),
                candidate.len(),
                agent_doc_hash::content_hash(&candidate),
                union.len(),
                agent_doc_hash::content_hash(&union),
                visible_write_response_present,
                union_response_present,
                visible_repair_required,
            ),
        );
        decision.replace_snapshot_with_content_ours_for_live_prompt_drift(
            &union,
            visible_repair_required,
        );
        return true;
    }

    let dropped = dropped_prompt_lines_after_content_ours(base, &candidate, ours);
    if !dropped.is_empty() {
        if let Err(e) = agent_doc_cycle_state_io::record_dropped_exchange_prompts(file, &dropped) {
            eprintln!(
                "[write] warning: failed to record dropped exchange prompt(s) for {}: {}",
                file.display(),
                e
            );
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "dropped_exchange_prompt_recorded file={} source={} patch_id={} count={}",
                file.display(),
                source,
                patch_id.unwrap_or("-"),
                dropped.len()
            ),
        );
    }
    let dropped_queue =
        dropped_queue_prompt_lines_after_content_ours(base, &candidate, &queue_reconciled_ours);
    if !dropped_queue.is_empty() {
        if let Err(e) = agent_doc_cycle_state_io::record_dropped_queue_prompts(file, &dropped_queue)
        {
            eprintln!(
                "[write] warning: failed to record dropped queue prompt(s) for {}: {}",
                file.display(),
                e
            );
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "dropped_queue_prompt_recorded file={} source={} patch_id={} count={}",
                file.display(),
                source,
                patch_id.unwrap_or("-"),
                dropped_queue.len()
            ),
        );
    }
    let live_candidate_contains_response = (!response_headings.is_empty()
        && response_converged_in_visible_target(base, &queue_reconciled_ours, &candidate))
        || (!candidate_response_headings.is_empty()
            && response_converged_in_visible_target(base, &candidate, &candidate));
    let visible_repair_required =
        !(decision.snap_source.is_visible_write_proven() && live_candidate_contains_response);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "live_prompt_drift_agent_target_not_snapshot_authority file={} source={} patch_id={} live_candidate_contains_response={} visible_repair_required={} candidate_len={} candidate_hash={} agent_target_len={} agent_target_hash={}",
            file.display(),
            source,
            patch_id.unwrap_or("-"),
            live_candidate_contains_response,
            visible_repair_required,
            candidate.len(),
            agent_doc_hash::content_hash(&candidate),
            queue_reconciled_ours.len(),
            agent_doc_hash::content_hash(&queue_reconciled_ours),
        ),
    );
    decision.replace_snapshot_with_content_ours_for_live_prompt_drift(
        &queue_reconciled_ours,
        visible_repair_required,
    );
    true
}

pub fn guard_ipc_snapshot_adoption_against_prompt_duplication(
    file: &Path,
    source: &str,
    patch_id: Option<&str>,
    content_ours: Option<&str>,
    decision: &mut IpcRepairDecision,
) -> bool {
    if decision.snap_source == IpcSnapshotSource::ContentOurs {
        return false;
    }
    let Some(ours) = content_ours else {
        return false;
    };
    if let Some(reason) = agent_doc_element::element::structural_corruption_reason(ours) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "content_ours_adoption_refused_structural file={} source={} patch_id={} reason={} guard=prompt_duplication content_ours_len={} content_ours_hash={}",
                file.display(),
                source,
                patch_id.unwrap_or("-"),
                reason,
                ours.len(),
                agent_doc_hash::content_hash(ours),
            ),
        );
        return false;
    }
    let duplicate_count = user_prompt_count_growth(ours, &decision.snapshot_content);
    if duplicate_count == 0 {
        return false;
    }

    let prior_source = decision.snap_source.label();
    let bad_state = decision.snapshot_content.clone();
    log_flow_event(
        file,
        agent_doc_flow::types::FlowEvent::new(
            agent_doc_flow::types::FlowName::DocumentMutation,
            agent_doc_flow::types::FlowStage::IpcSnapshotAdoption,
            agent_doc_flow::types::FlowOutcome::Blocked,
        )
        .with_reason("prompt_duplication_in_visible_write"),
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "ipc_snapshot_adoption_blocked file={} source={} patch_id={} snap_source={} reason=prompt_duplication_in_visible_write duplicate_prompt_count={} candidate_len={} candidate_hash={} content_ours_len={} content_ours_hash={}",
            file.display(),
            source,
            patch_id.unwrap_or("-"),
            prior_source,
            duplicate_count,
            decision.snapshot_content.len(),
            agent_doc_hash::content_hash(&decision.snapshot_content),
            ours.len(),
            agent_doc_hash::content_hash(ours)
        ),
    );
    log_ipc_proof_failure_with_recycle(
        file,
        source,
        patch_id,
        "prompt_duplication_in_visible_write",
        "content_ours_snapshot_and_visible_repair",
        &format!(
            "snap_source={} duplicate_prompt_count={} candidate_len={} candidate_hash={} content_ours_len={} content_ours_hash={}",
            prior_source,
            duplicate_count,
            decision.snapshot_content.len(),
            agent_doc_hash::content_hash(&decision.snapshot_content),
            ours.len(),
            agent_doc_hash::content_hash(ours)
        ),
    );
    let _ = agent_doc_cycle_state_io::record_ipc_snapshot_adoption_blocked(file);
    decision.replace_snapshot_with_content_ours_for_ipc_contamination(ours, bad_state);
    true
}

/// Reject a visible-write snapshot whose queue contains assistant response
/// prose from the canonical exchange. Queue entries are operator-owned; a
/// response may materialize only in `agent:exchange`.
pub fn guard_ipc_snapshot_adoption_against_response_contamination(
    file: &Path,
    source: &str,
    patch_id: Option<&str>,
    content_ours: Option<&str>,
    decision: &mut IpcRepairDecision,
) -> bool {
    if decision.snap_source == IpcSnapshotSource::ContentOurs {
        return false;
    }
    let Some(ours) = content_ours else {
        return false;
    };
    if let Some(reason) = agent_doc_element::element::structural_corruption_reason(ours) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "content_ours_adoption_refused_structural file={} source={} patch_id={} reason={} guard=response_contamination content_ours_len={} content_ours_hash={}",
                file.display(),
                source,
                patch_id.unwrap_or("-"),
                reason,
                ours.len(),
                agent_doc_hash::content_hash(ours),
            ),
        );
        return false;
    }
    let Ok(candidate_components) = agent_doc_element::element::parse(&decision.snapshot_content)
    else {
        return false;
    };
    let Ok(canonical_components) = agent_doc_element::element::parse(ours) else {
        return false;
    };
    let Some(queue) = candidate_components
        .iter()
        .find(|component| component.name == "queue")
    else {
        return false;
    };
    let Some(exchange) = canonical_components
        .iter()
        .find(|component| component.name == "exchange")
    else {
        return false;
    };
    let baseline_queue_body = canonical_components
        .iter()
        .find(|component| component.name == "queue")
        .map(|component| component.content(ours));
    let contaminated =
        agent_doc_workflow::session_check::queue_response_contamination_candidates_since_baseline(
            queue.content(&decision.snapshot_content),
            exchange.content(ours),
            baseline_queue_body,
        );
    if contaminated.is_empty() {
        return false;
    }

    let prior_source = decision.snap_source.label();
    let bad_state = decision.snapshot_content.clone();
    log_flow_event(
        file,
        agent_doc_flow::types::FlowEvent::new(
            agent_doc_flow::types::FlowName::DocumentMutation,
            agent_doc_flow::types::FlowStage::IpcSnapshotAdoption,
            agent_doc_flow::types::FlowOutcome::Blocked,
        )
        .with_reason("response_contamination_in_visible_write"),
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "ipc_snapshot_adoption_blocked file={} source={} patch_id={} snap_source={} reason=response_contamination_in_visible_write contamination_count={} candidate_len={} candidate_hash={} content_ours_len={} content_ours_hash={}",
            file.display(),
            source,
            patch_id.unwrap_or("-"),
            prior_source,
            contaminated.len(),
            decision.snapshot_content.len(),
            agent_doc_hash::content_hash(&decision.snapshot_content),
            ours.len(),
            agent_doc_hash::content_hash(ours)
        ),
    );
    log_ipc_proof_failure_with_recycle(
        file,
        source,
        patch_id,
        "response_contamination_in_visible_write",
        "content_ours_snapshot_and_visible_repair",
        &format!(
            "snap_source={} contamination_count={} candidate_len={} candidate_hash={} content_ours_len={} content_ours_hash={}",
            prior_source,
            contaminated.len(),
            decision.snapshot_content.len(),
            agent_doc_hash::content_hash(&decision.snapshot_content),
            ours.len(),
            agent_doc_hash::content_hash(ours)
        ),
    );
    let _ = agent_doc_cycle_state_io::record_ipc_snapshot_adoption_blocked(file);
    decision.replace_snapshot_with_content_ours_for_ipc_contamination(ours, bad_state);
    true
}

/// #ipcfullprompt-recur2 — default-on forensic capture for live editor
/// full-prompt corruption candidates.
pub fn log_ipcfullprompt_corruption_if_any(
    file: &Path,
    source: &str,
    patch_id: Option<&str>,
    baseline: Option<&str>,
    candidate: &str,
) {
    let mut findings =
        agent_doc_document_realtime::ipc_corruption::detect_duplicated_scaffold(candidate);
    if let Some(base) = baseline {
        findings.extend(
            agent_doc_document_realtime::ipc_corruption::detect_response_block_corruption(
                base, candidate,
            ),
        );
    }
    if findings.is_empty() {
        return;
    }
    let base = baseline.unwrap_or("");
    let summary = agent_doc_document_realtime::ipc_corruption::summarize_findings(&findings);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "ipcfullprompt_corruption_suspected file={} source={} patch_id={} candidate_len={} candidate_hash={} baseline_len={} baseline_hash={} {}",
            file.display(),
            source,
            patch_id.unwrap_or("-"),
            candidate.len(),
            agent_doc_hash::content_hash(candidate),
            base.len(),
            agent_doc_hash::content_hash(base),
            summary,
        ),
    );
    let _ = agent_doc_ipc_forensics_io::preserve_ipcfullprompt_forensic(
        file, patch_id, base, candidate,
    );
}

pub fn materialize_missing_response_for_socket_visible_write_drift(
    file: &Path,
    patch_id: Option<&str>,
    content_ours: Option<&str>,
    expected_response: &str,
    drift_fired: bool,
    decision: &mut IpcRepairDecision,
) -> bool {
    if !drift_fired || decision.snap_source != IpcSnapshotSource::LazilyVisibleWriteEvent {
        return false;
    }
    if matches!(
        decision.disk_repair_reason,
        Some(IpcDiskRepairReason::LivePromptDrift)
    ) {
        return false;
    }
    let response =
        agent_doc_template::response_materialization::response_materialization_probe_from_response(
            expected_response,
        );
    if response.trim().is_empty()
        || response_materialized_in_content(&response, &decision.snapshot_content)
    {
        return false;
    }
    let Some(ours) = content_ours else {
        return false;
    };
    if !response_materialized_in_content(&response, ours) {
        return false;
    }
    match agent_doc_template::normalize_editor_visible_template_structure(
        &decision.snapshot_content,
    ) {
        Err(_) => {
            let Ok(normalized_ours) =
                agent_doc_template::normalize_editor_visible_template_structure(ours)
            else {
                return false;
            };
            if !response_materialized_in_content(&response, &normalized_ours) {
                return false;
            }
            decision
                .replace_snapshot_with_content_ours_for_live_prompt_drift(&normalized_ours, true);
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "ipc_invalid_visible_candidate_response_recovered file={} patch_id={} recovery=content_ours_full_document repaired_hash={}",
                    file.display(),
                    patch_id.unwrap_or("-"),
                    agent_doc_hash::content_hash(&decision.snapshot_content),
                ),
            );
            return true;
        }
        Ok(normalized) if normalized != decision.snapshot_content => {
            let bad_state = decision.snapshot_content.clone();
            decision.snapshot_content = normalized;
            decision.disk_repair_reason = Some(IpcDiskRepairReason::LivePromptDrift);
            decision.editor_bad_state = Some(EditorBadStateFingerprint::new(bad_state));
            decision.redeliver_editor = true;
            decision.live_prompt_drift_state = IpcLivePromptDriftState::SnapshotReconciled;
        }
        Ok(_) => {}
    }
    if first_response_heading(&response).is_some_and(|heading| {
        decision
            .snapshot_content
            .lines()
            .any(|line| line.trim() == heading)
    }) {
        return false;
    }
    let Some(repaired) =
        materialize_response_in_current_exchange(&decision.snapshot_content, &response)
    else {
        return false;
    };
    if repaired == decision.snapshot_content
        || !response_materialized_in_content(&response, &repaired)
    {
        return false;
    }
    let repaired = match agent_doc_template::normalize_editor_visible_template_structure(&repaired)
    {
        Ok(normalized) if response_materialized_in_content(&response, &normalized) => normalized,
        _ => {
            let Some(ours) = content_ours
                .and_then(|ours| {
                    agent_doc_template::normalize_editor_visible_template_structure(ours).ok()
                })
                .filter(|ours| response_materialized_in_content(&response, ours))
            else {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "ipc_missing_response_materialization_deferred file={} patch_id={} reason=invalid_structural_target",
                        file.display(),
                        patch_id.unwrap_or("-"),
                    ),
                );
                return false;
            };
            decision.replace_snapshot_with_content_ours_for_live_prompt_drift(&ours, true);
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "ipc_missing_response_materialization_recovered file={} patch_id={} recovery=content_ours_full_document repaired_hash={}",
                    file.display(),
                    patch_id.unwrap_or("-"),
                    agent_doc_hash::content_hash(&decision.snapshot_content),
                ),
            );
            return true;
        }
    };

    let pre_materialize = decision.snapshot_content.clone();
    decision.snapshot_content = repaired;
    decision.disk_repair_reason = Some(IpcDiskRepairReason::LivePromptDrift);
    if decision.editor_bad_state.is_none() {
        decision.editor_bad_state = Some(EditorBadStateFingerprint::new(pre_materialize));
    }
    decision.redeliver_editor = true;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "ipc_socket_visible_write_drift_missing_response_materialized file={} patch_id={} repaired_len={} repaired_hash={} response_sha256={}",
            file.display(),
            patch_id.unwrap_or("-"),
            decision.snapshot_content.len(),
            agent_doc_hash::content_hash(&decision.snapshot_content),
            agent_doc_hash::content_hash(&response),
        ),
    );
    true
}

fn record_visible_write_commit_candidate_receipt(
    file: &Path,
    patch_id: &str,
    candidate_content: &str,
    source: &str,
) {
    if let Err(err) =
        agent_doc_controller_io::project_controller::record_visible_write_commit_candidate_for_file(
            file,
            patch_id,
            candidate_content,
            source,
        )
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{source}_visible_write_commit_candidate_proof_failed file={} patch_id={} error={}",
                file.display(),
                patch_id,
                err.to_string().replace('\n', " ")
            ),
        );
    }
}

fn visible_write_content_hash(content: &str) -> String {
    agent_doc_hash::content_hash(
        &agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(content),
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VisibleWriteContentAuthority {
    LazilyEvent,
    Projection,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VisibleWriteContent {
    pub content: String,
    pub authority: VisibleWriteContentAuthority,
}

fn visible_write_content_from_lazily_event(
    file: &Path,
    patch_id: &str,
) -> Result<
    Option<(
        String,
        agent_doc_state_backbone::VisibleWriteCommitCandidateProjection,
    )>,
> {
    let Some(proof) =
        agent_doc_controller_io::project_controller::visible_write_commit_candidate_for_patch_file(
            file, patch_id,
        )
    else {
        return Ok(None);
    };
    if let Some(content) = proof.commit_candidate_content.as_ref() {
        let content_hash = visible_write_content_hash(content);
        if !content_hash.eq_ignore_ascii_case(&proof.commit_candidate_hash) {
            anyhow::bail!(
                "durable Lazily visible-write content for {} patch_id={} does not match its candidate hash: expected={} actual={}",
                file.display(),
                patch_id,
                proof.commit_candidate_hash,
                content_hash,
            );
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "visible_write_lazily_event_content_recovered file={} patch_id={} candidate_hash={} source={} len={} authority=durable_editor_ack",
                file.display(),
                patch_id,
                proof.commit_candidate_hash,
                proof.source,
                content.len(),
            ),
        );
        return Ok(Some((content.clone(), proof)));
    }
    match current_text_via_recovery_authority(file, "visible_write_lazily_event_content") {
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::Current { text, .. }))
            if visible_write_content_hash(&text)
                .eq_ignore_ascii_case(&proof.commit_candidate_hash) =>
        {
            return Ok(Some((text, proof)));
        }
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::Current { text, .. })) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "visible_write_lazily_event_cp_current_hash_mismatch file={} patch_id={} candidate_hash={} current_len={} current_hash={}",
                    file.display(),
                    patch_id,
                    proof.commit_candidate_hash,
                    text.len(),
                    visible_write_content_hash(&text)
                ),
            );
        }
        Ok(_) => {}
        Err(err) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "visible_write_lazily_event_cp_current_unavailable file={} patch_id={} error={}",
                file.display(),
                patch_id,
                err
            ),
        ),
    }
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    if let Ok(content) = std::fs::read_to_string(&canonical)
        && visible_write_content_hash(&content).eq_ignore_ascii_case(&proof.commit_candidate_hash)
    {
        return Ok(Some((content, proof)));
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "visible_write_lazily_event_content_missing file={} patch_id={} candidate_hash={} source={}",
            file.display(),
            patch_id,
            proof.commit_candidate_hash,
            proof.source
        ),
    );
    Ok(None)
}

pub fn poll_visible_write_content_lazily_event(
    file: &Path,
    patch_id: &str,
    timeout: std::time::Duration,
    poll_interval: std::time::Duration,
) -> Result<Option<String>> {
    let start = std::time::Instant::now();
    let timeout_ms = timeout.as_millis().min(u128::from(u64::MAX)) as u64;
    let mut deadline = DeadlineCore::new(timeout_ms);
    loop {
        if let Some((content, proof)) = visible_write_content_from_lazily_event(file, patch_id)? {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "visible_write_lazily_event_observed file={} patch_id={} model_revision={} candidate_hash={} source={} len={}",
                    file.display(),
                    patch_id,
                    proof.model_revision,
                    proof.commit_candidate_hash,
                    proof.source,
                    content.len()
                ),
            );
            return Ok(Some(content));
        }
        let elapsed_ms = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        deadline.tick(elapsed_ms);
        if deadline.is_expired() {
            return Ok(None);
        }
        let remaining =
            std::time::Duration::from_millis(timeout_ms.saturating_sub(elapsed_ms).max(1));
        // `#lazily-hot-path` W1 — park on the live controller's receipt push instead
        // of re-deriving the fact on a private timer. The predicate above stays
        // authoritative: whether the await reports the receipt, times out, or cannot
        // be asked at all, the loop re-reads through the same authority, so a missed
        // notify or an absent controller degrades to the old poll cadence and never
        // wedges.
        //
        // The await is chunked rather than consuming the whole remaining deadline.
        // Chunking bounds recovery from a dropped notification while the common case
        // still returns the instant the controller-owned projection folds the fact.
        let await_window = remaining.min(std::time::Duration::from_millis(
            VISIBLE_WRITE_RECEIPT_AWAIT_CHUNK_MS,
        ));
        match agent_doc_controller_io::project_controller::await_visible_write_commit_candidate_for_patch_file(
            file,
            patch_id,
            await_window,
        ) {
            Ok(_) => {}
            Err(err) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "visible_write_receipt_await_unavailable file={} patch_id={} fallback=poll_interval detail={}",
                        file.display(),
                        patch_id,
                        format!("{err:#}").replace('\n', " | ").chars().take(160).collect::<String>()
                    ),
                );
                std::thread::sleep(poll_interval.min(remaining));
            }
        }
    }
}

pub fn poll_visible_write_text_lazily_event_or_projection(
    file: &Path,
    project_root: &Path,
    patch_id: &str,
    timeout: std::time::Duration,
    poll_interval: std::time::Duration,
) -> Result<Option<String>> {
    Ok(poll_visible_write_content_lazily_event_or_projection(
        file,
        project_root,
        patch_id,
        timeout,
        poll_interval,
    )?
    .map(|value| value.content))
}

pub fn poll_visible_write_content_lazily_event_or_projection(
    file: &Path,
    _project_root: &Path,
    patch_id: &str,
    timeout: std::time::Duration,
    poll_interval: std::time::Duration,
) -> Result<Option<VisibleWriteContent>> {
    if let Some(content) =
        poll_visible_write_content_lazily_event(file, patch_id, timeout, poll_interval)?
    {
        return Ok(Some(VisibleWriteContent {
            content,
            authority: VisibleWriteContentAuthority::LazilyEvent,
        }));
    }
    Ok(None)
}

/// Effects still owned by the orchestration command crate while the write
/// authority queue is being extracted.
pub trait EditorConvergenceEffects {
    fn atomic_write(&self, file: &Path, content: &str) -> Result<()>;

    /// Request and return one fresh, editor-authored full-buffer publication.
    /// The default is deliberately inert so pure convergence fixtures cannot
    /// accidentally manufacture editor authority.
    fn observe_lazily_current_text(&self, file: &Path, source: &str) -> Result<Option<String>> {
        let _ = (file, source);
        Ok(None)
    }

    /// Observe the typed realtime authority immediately before authorizing a
    /// detached disk write. Only `Detached` permits that write; every
    /// controller-owned or indeterminate state blocks it.
    fn observe_editor_authority_for_disk_write(
        &self,
        file: &Path,
        source: &str,
    ) -> Result<agent_doc_crdt_relay_io::CurrentText> {
        let _ = (file, source);
        Ok(agent_doc_crdt_relay_io::CurrentText::Detached)
    }

    fn apply_canonical_replace_if_attached(
        &self,
        file: &Path,
        expected_current: &str,
        content: &str,
        source: &str,
    ) -> Result<Option<agent_doc_crdt_relay_io::CpRelayWrite>> {
        let _ = (file, expected_current, content, source);
        Ok(None)
    }

    /// Await proof that any attached-editor delivery accepted above is visible.
    ///
    /// The default is inert for detached/test effects. Runtime effects override
    /// this with the controller-owned ACK barrier so a strong convergence call
    /// cannot return success while only a retained delivery intent exists.
    fn guard_visible_delivery_convergence(&self, file: &Path, source: &str) -> Result<()> {
        let _ = (file, source);
        Ok(())
    }

    /// `#binaryownedcli`: block on the delivery-convergence edge for a write the
    /// post-write barrier retained, up to `wait`.
    ///
    /// The default is inert (`StillRetained`) so detached/test effects can never
    /// manufacture a convergence. Runtime effects subscribe to the controller's
    /// delivery-convergence cell; they must not poll with sleeps and must never
    /// write disk.
    fn await_retained_delivery_projection(
        &self,
        file: &Path,
        source: &str,
        wait: std::time::Duration,
    ) -> Result<retained_cli_write::RetainedDeliveryAwait> {
        let _ = (file, source, wait);
        Ok(retained_cli_write::RetainedDeliveryAwait::StillRetained)
    }

    fn guard_visible_write_expected_current(
        &self,
        file: &Path,
        source: &str,
        expected_current: &str,
    ) -> Result<()>;

    fn atomic_write_if_current(
        &self,
        file: &Path,
        content: &str,
        expected_current: &str,
        source: &str,
    ) -> Result<()>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VisibleWriteDiskProof {
    pub authority: WholeBufferAuthority,
    pub source_buffer_matches: bool,
}

impl VisibleWriteDiskProof {
    fn unproven() -> Self {
        Self {
            authority: WholeBufferAuthority::None,
            source_buffer_matches: false,
        }
    }
}

/// Convert IPC provenance into the one policy-owned closeout authority.
///
/// `ContentOurs` and `FileRead` remain useful forensic labels, but cannot be
/// represented as whole-buffer authority. A component replay may later replace
/// them with a fresh Lazily visible-write receipt before this decision is made.
pub fn decide_ipc_closeout_checkpoint(source: IpcSnapshotSource) -> WholeBufferAuthorityDecision {
    let authority = if source.is_visible_write_proven() {
        WholeBufferAuthority::ReliableSyncOperatorText
    } else {
        WholeBufferAuthority::None
    };
    decide_whole_buffer_delivery(WholeBufferAuthorityFacts {
        delivery: WholeBufferDelivery::CloseoutCheckpoint,
        authority,
        source_buffer_matches: true,
        scope_rejection: None,
        enabled: true,
    })
}

pub fn visible_write_disk_proof(
    file: &Path,
    editor_id: Option<&str>,
    content: &str,
) -> VisibleWriteDiskProof {
    let Some(editor_id) = editor_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return VisibleWriteDiskProof::unproven();
    };
    let content_hash = agent_doc_hash::content_hash(content);

    match current_text_via_recovery_authority(file, "visible_write_disk_proof") {
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::Current { text, .. })) => {
            let current_hash = agent_doc_hash::content_hash(&text);
            let source_buffer_matches = current_hash.eq_ignore_ascii_case(&content_hash);
            if !source_buffer_matches {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "visible_write_cp_proof_hash_mismatch file={} editor_id={} expected_len={} expected_hash={} current_len={} current_hash={}",
                        file.display(),
                        editor_id,
                        content.len(),
                        content_hash,
                        text.len(),
                        current_hash
                    ),
                );
            }
            VisibleWriteDiskProof {
                authority: WholeBufferAuthority::ReliableSyncOperatorText,
                source_buffer_matches,
            }
        }
        Ok(_) => VisibleWriteDiskProof::unproven(),
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "visible_write_cp_proof_unavailable file={} editor_id={} error={}",
                    file.display(),
                    editor_id,
                    err
                ),
            );
            VisibleWriteDiskProof::unproven()
        }
    }
}

/// CP relay current text, or `None` when no editor-attached CRDT current is
/// available.
fn newest_operator_authoritative_buffer(file: &Path, editor_id: &str) -> Option<String> {
    match current_text_via_recovery_authority(file, "visible_write_reconcile_operator_buffer") {
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::Current { text, .. })) => Some(text),
        Ok(_) => None,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "visible_write_reconcile_cp_current_unavailable file={} editor_id={} error={}",
                    file.display(),
                    editor_id,
                    err
                ),
            );
            None
        }
    }
}

/// Max rounds of the bounded reconcile-before-accept loop. Each round settles the
/// Lazily current authority and re-samples it; the loop ends when the revision is
/// stable across two reads (a fixpoint) or this bound is hit.
const VISIBLE_WRITE_RECONCILE_MAX_ROUNDS: usize = 4;

/// `#adoc-live-prompt-drift-operator-edit` (Phase 2): the bounded
/// reconcile-before-accept loop. When the operator kept editing past the ack
/// capture (so the visible-write snapshot is stale relative to the live buffer),
/// re-sample Lazily current authority until it reaches a fixpoint
/// (unchanged across two reads) or the round bound is hit, then adopt that
/// settled operator-authoritative buffer as the snapshot, provided it still
/// presents this cycle's response. This owns only the IO/settling; the decision
/// each round is owned by the realtime model. Concurrent operator changes remain
/// protected by the expected-current CAS at the eventual delivery boundary.
pub fn reconcile_visible_write_snapshot_to_newer_operator_buffer(
    file: &Path,
    editor_id: Option<&str>,
    pre_write_content: Option<&str>,
    decision: &mut IpcRepairDecision,
) -> bool {
    let Some(editor_id) = editor_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return false;
    };
    let mut prev: Option<String> = None;
    for round in 0..VISIBLE_WRITE_RECONCILE_MAX_ROUNDS {
        let Some(curr) = newest_operator_authoritative_buffer(file, editor_id) else {
            return false;
        };
        match operator_reconcile_step(
            &decision.snapshot_content,
            pre_write_content,
            prev.as_deref(),
            &curr,
        ) {
            OperatorReconcileStep::Accept(content) => {
                if agent_doc_element::element::structural_corruption_reason(&content).is_some() {
                    return false;
                }
                decision.snap_source = IpcSnapshotSource::LazilyVisibleWriteEvent;
                if content == decision.snapshot_content {
                    return false;
                }
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "visible_write_snapshot_reconciled_forward file={} editor_id={} reason=operator_buffer_ahead rounds={} stale_len={} stale_hash={} newer_len={} newer_hash={}",
                        file.display(),
                        editor_id,
                        round + 1,
                        decision.snapshot_content.len(),
                        agent_doc_hash::content_hash(&decision.snapshot_content),
                        content.len(),
                        agent_doc_hash::content_hash(&content),
                    ),
                );
                decision.snapshot_content = content;
                return true;
            }
            OperatorReconcileStep::Continue => {
                prev = Some(curr);
            }
            OperatorReconcileStep::CanonicalPending => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "visible_write_snapshot_reconcile_deferred file={} editor_id={} reason=canonical_pending_visible_write rounds={}",
                        file.display(),
                        editor_id,
                        round + 1,
                    ),
                );
                return false;
            }
            OperatorReconcileStep::FailClosed => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "visible_write_snapshot_reconcile_fail_closed file={} editor_id={} reason=settled_buffer_dropped_response rounds={}",
                        file.display(),
                        editor_id,
                        round + 1,
                    ),
                );
                return false;
            }
        }
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "visible_write_snapshot_reconcile_timeout file={} editor_id={} reason=operator_still_editing rounds={}",
            file.display(),
            editor_id,
            VISIBLE_WRITE_RECONCILE_MAX_ROUNDS,
        ),
    );
    false
}

pub fn mark_visible_write_live_buffer_synced(
    file: &Path,
    patch_id: &str,
    _editor_id: Option<&str>,
    content: &str,
) {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "visible_write_live_buffer_sync_skipped file={} patch_id={} reason=sidecar_removed len={} hash={}",
            file.display(),
            patch_id,
            content.len(),
            agent_doc_hash::content_hash(content)
        ),
    );
}

pub fn write_visible_write_through_to_disk(
    effects: &dyn EditorConvergenceEffects,
    file: &Path,
    patch_id: &str,
    content: &str,
    proof: VisibleWriteDiskProof,
) -> Result<bool> {
    let decision = decide_whole_buffer_delivery(WholeBufferAuthorityFacts {
        delivery: WholeBufferDelivery::VisibleWriteDiskWriteThrough,
        authority: proof.authority,
        source_buffer_matches: proof.source_buffer_matches,
        scope_rejection: None,
        enabled: true,
    });
    if decision.action != WholeBufferDeliveryAction::Apply {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "visible_write_disk_write_through_blocked file={} patch_id={} authority={} source_buffer_matches={} action={} reason={} len={} hash={}",
                file.display(),
                patch_id,
                proof.authority.as_str(),
                proof.source_buffer_matches,
                decision.action.as_str(),
                decision.reason,
                content.len(),
                agent_doc_hash::content_hash(content)
            ),
        );
        let stale_operator_source = proof.authority
            == WholeBufferAuthority::ReliableSyncOperatorText
            && decision.reason == "stale_source_buffer";
        return Ok(!stale_operator_source);
    }

    let before = std::fs::read_to_string(file).ok();
    if before.as_deref() == Some(content) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "visible_write_disk_write_through_skipped file={} patch_id={} authority={} reason=already_current len={} hash={}",
                file.display(),
                patch_id,
                proof.authority.as_str(),
                content.len(),
                agent_doc_hash::content_hash(content)
            ),
        );
        return Ok(true);
    }

    effects.atomic_write(file, content).with_context(|| {
        format!(
            "failed to write proven visible-write content through to disk for {}",
            file.display()
        )
    })?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "visible_write_disk_write_through file={} patch_id={} authority={} before_len={} before_hash={} visible_len={} visible_hash={}",
            file.display(),
            patch_id,
            proof.authority.as_str(),
            before.as_deref().map(str::len).unwrap_or(0),
            before
                .as_deref()
                .map(agent_doc_hash::content_hash)
                .unwrap_or_else(|| "-".to_string()),
            content.len(),
            agent_doc_hash::content_hash(content)
        ),
    );
    Ok(true)
}

pub fn mark_visible_write_live_buffer_synced_after_write(
    file: &Path,
    patch_id: &str,
    editor_id: Option<&str>,
    content: &str,
) {
    let proof = visible_write_disk_proof(file, editor_id, content);
    if proof.authority == WholeBufferAuthority::ReliableSyncOperatorText
        && proof.source_buffer_matches
    {
        mark_visible_write_live_buffer_synced(file, patch_id, editor_id, content);
        return;
    }

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "visible_write_live_buffer_sync_skipped file={} patch_id={} reason=post_write_source_unproven authority={} source_buffer_matches={}",
            file.display(),
            patch_id,
            proof.authority.as_str(),
            proof.source_buffer_matches
        ),
    );
}

#[allow(dead_code)]
pub fn try_ipc_full_content(
    effects: &dyn EditorConvergenceEffects,
    file: &Path,
    content: &str,
) -> Result<bool> {
    try_ipc_full_content_with_mode(
        effects,
        file,
        content,
        FullContentIpcMode::ResponseFallback,
        None,
    )
}

pub fn try_ipc_full_content_response_fallback_from_source(
    effects: &dyn EditorConvergenceEffects,
    file: &Path,
    content: &str,
    source_content: &str,
) -> Result<bool> {
    try_ipc_full_content_with_mode(
        effects,
        file,
        content,
        FullContentIpcMode::ResponseFallback,
        Some(source_content),
    )
}

#[allow(dead_code)]
pub fn try_ipc_full_content_operator_mutation(
    effects: &dyn EditorConvergenceEffects,
    file: &Path,
    content: &str,
) -> Result<bool> {
    try_ipc_full_content_with_mode(
        effects,
        file,
        content,
        FullContentIpcMode::OperatorMutation,
        None,
    )
}

#[allow(dead_code)]
pub fn try_ipc_full_content_operator_mutation_from_source(
    effects: &dyn EditorConvergenceEffects,
    file: &Path,
    content: &str,
    source_content: &str,
) -> Result<bool> {
    try_ipc_full_content_with_mode(
        effects,
        file,
        content,
        FullContentIpcMode::OperatorMutation,
        Some(source_content),
    )
}

pub fn log_full_content_ipc_disabled(
    file: &Path,
    mode: FullContentIpcMode,
    patch_id: &str,
    target_content: &str,
    source_content: Option<&str>,
    current_content: Option<&str>,
) {
    let source = mode.source_label();
    eprintln!(
        "[write] full-content IPC disabled for {}: falling back to guarded disk path",
        file.display()
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "full_content_ipc_disabled file={} source={} patch_id={} reason=disabled_by_default target_len={} target_hash={} source_len={} source_hash={} current_len={} current_hash={}",
            file.display(),
            source,
            patch_id,
            target_content.len(),
            agent_doc_hash::content_hash(target_content),
            source_content.map(str::len).unwrap_or(0),
            source_content
                .map(agent_doc_hash::content_hash)
                .unwrap_or_else(|| "-".to_string()),
            current_content.map(str::len).unwrap_or(0),
            current_content
                .map(agent_doc_hash::content_hash)
                .unwrap_or_else(|| "-".to_string())
        ),
    );
}

struct FullContentIpcAuthorityRejectionLog<'a> {
    file: &'a Path,
    mode: FullContentIpcMode,
    patch_id: &'a str,
    target_content: &'a str,
    source_content: Option<&'a str>,
    current_content: Option<&'a str>,
    authority: WholeBufferAuthority,
    reason: &'a str,
}

fn log_full_content_ipc_authority_rejected(facts: FullContentIpcAuthorityRejectionLog<'_>) {
    let source = facts.mode.source_label();
    eprintln!(
        "[write] full-content IPC skipped for {}: whole-buffer delivery rejected ({})",
        facts.file.display(),
        facts.reason
    );
    agent_doc_ops_log_io::log_op(
        facts.file,
        &format!(
            "full_content_ipc_authority_rejected file={} source={} patch_id={} authority={} reason={} target_len={} target_hash={} source_len={} source_hash={} current_len={} current_hash={}",
            facts.file.display(),
            source,
            facts.patch_id,
            facts.authority.as_str(),
            facts.reason,
            facts.target_content.len(),
            agent_doc_hash::content_hash(facts.target_content),
            facts.source_content.map(str::len).unwrap_or(0),
            facts
                .source_content
                .map(agent_doc_hash::content_hash)
                .unwrap_or_else(|| "-".to_string()),
            facts.current_content.map(str::len).unwrap_or(0),
            facts
                .current_content
                .map(agent_doc_hash::content_hash)
                .unwrap_or_else(|| "-".to_string())
        ),
    );
}

pub fn full_content_ipc_scope_allows(
    file: &Path,
    mode: FullContentIpcMode,
    patch_id: &str,
    target_content: &str,
    source_content: Option<&str>,
    current_content: Option<&str>,
) -> bool {
    let reason = agent_doc_document_realtime::write_policy::full_content_scope_rejection_reason(&[
        Some(target_content),
        source_content,
        current_content,
    ]);
    let Some(reason) = reason else {
        return true;
    };

    let reason = reason.as_str();
    let source = mode.source_label();
    eprintln!(
        "[write] full-content IPC skipped for {}: {} is not eligible for whole-document editor replacement",
        file.display(),
        reason
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "full_content_ipc_scope_rejected file={} source={} patch_id={} scope={} target_len={} target_hash={} source_len={} source_hash={} current_len={} current_hash={}",
            file.display(),
            source,
            patch_id,
            reason,
            target_content.len(),
            agent_doc_hash::content_hash(target_content),
            source_content.map(str::len).unwrap_or(0),
            source_content
                .map(agent_doc_hash::content_hash)
                .unwrap_or_else(|| "-".to_string()),
            current_content.map(str::len).unwrap_or(0),
            current_content
                .map(agent_doc_hash::content_hash)
                .unwrap_or_else(|| "-".to_string())
        ),
    );
    false
}

pub fn try_ipc_full_content_with_mode(
    _effects: &dyn EditorConvergenceEffects,
    file: &Path,
    content: &str,
    mode: FullContentIpcMode,
    source_content: Option<&str>,
) -> Result<bool> {
    let _canonical = file.canonicalize()?;
    let before_content = std::fs::read_to_string(file).ok();
    let effective_source_content = match (mode, source_content) {
        (FullContentIpcMode::ResponseFallback, None) => Some(content),
        _ => source_content,
    };
    let patch_id = uuid::Uuid::new_v4().to_string();

    let scope_rejection =
        agent_doc_document_realtime::write_policy::full_content_scope_rejection_reason(&[
            Some(content),
            effective_source_content,
            before_content.as_deref(),
        ]);
    let authority = if reliable_sync_editor_has_operator_text_authority(file) {
        WholeBufferAuthority::ReliableSyncOperatorText
    } else {
        WholeBufferAuthority::None
    };
    let source_buffer_matches = effective_source_content
        .zip(before_content.as_deref())
        .is_some_and(|(source, current)| source == current);
    let decision = decide_whole_buffer_delivery(WholeBufferAuthorityFacts {
        delivery: WholeBufferDelivery::FullContentEditorIpc,
        authority,
        source_buffer_matches,
        scope_rejection,
        enabled: false,
    });
    match decision.action {
        WholeBufferDeliveryAction::Reject if scope_rejection.is_some() => {
            full_content_ipc_scope_allows(
                file,
                mode,
                &patch_id,
                content,
                effective_source_content,
                before_content.as_deref(),
            );
            return Ok(false);
        }
        WholeBufferDeliveryAction::Reject => {
            log_full_content_ipc_authority_rejected(FullContentIpcAuthorityRejectionLog {
                file,
                mode,
                patch_id: &patch_id,
                target_content: content,
                source_content: effective_source_content,
                current_content: before_content.as_deref(),
                authority,
                reason: decision.reason,
            });
            return Ok(false);
        }
        WholeBufferDeliveryAction::ObserveOnly => {
            log_full_content_ipc_disabled(
                file,
                mode,
                &patch_id,
                content,
                effective_source_content,
                before_content.as_deref(),
            );
        }
        WholeBufferDeliveryAction::Apply => {}
    }
    Ok(false)
}

fn write_converge_cycle_id_for_payload(file: &Path) -> Option<String> {
    agent_doc_cycle_state_io::load_closeout_projection(file)
        .ok()
        .flatten()
        .and_then(|projection| projection.cycle_id)
        .or_else(|| {
            agent_doc_cycle_state_io::load_with_closeout_projection(file)
                .ok()
                .flatten()
                .map(|cycle| cycle.cycle_id)
        })
}

/// `#exch-intermix`: auto-recover the `live_prompt_drift_after_preflight`
/// closeout wedge by rebasing the missing agent response onto the realtime
/// document. Returns the recovered file content on success (the caller must
/// refresh its `file_content` and snapshot), or `None` when no recovery applies.
pub fn try_auto_recover_live_prompt_drift(
    effects: &dyn EditorConvergenceEffects,
    file: &Path,
    snapshot: &str,
    file_content: &str,
) -> Result<Option<String>> {
    let Some(cycle) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? else {
        return Ok(None);
    };
    if !cycle.ipc_snapshot_adoption_blocked {
        return Ok(None);
    }

    let dropped_missing_from_snapshot = cycle
        .dropped_exchange_prompts
        .iter()
        .chain(cycle.dropped_queue_prompts.iter())
        .any(|prompt| !snapshot_contains_dropped_prompt(snapshot, prompt));
    if dropped_missing_from_snapshot {
        return Ok(None);
    }
    // `#responseblockmovedtail`: only this cycle's uncommitted response can be
    // the missing one. A failed HEAD read keeps the prior behaviour, because the
    // block guards in the recovery target still apply.
    if let Some(head) = agent_doc_git_io::revision::show_head(file).ok().flatten()
        && let Some(heading) = live_prompt_drift_missing_block_committed_heading(
            snapshot,
            file_content,
            &head,
            normalize_visible_recovery_compare,
        )
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "live_prompt_drift_recovery_refused_committed_response file={} heading={:?} file_len={} action=leave_document_unchanged #responseblockmovedtail",
                file.display(),
                heading,
                file_content.len(),
            ),
        );
        return Ok(None);
    }
    let Some(recovery_target) = live_prompt_drift_recovery_target(
        snapshot,
        file_content,
        normalize_visible_recovery_compare,
    ) else {
        return Ok(None);
    };

    let ipc_project_root = file
        .canonicalize()
        .ok()
        .map(|c| agent_doc_project_root_io::resolve_ipc_project_root(&c));
    let ipc_listener_active = editor_ipc_listener_active(file);

    if let Some(project_root) = ipc_project_root.as_deref()
        && ipc_listener_active
    {
        match try_editor_converge_live_prompt_drift(
            file,
            project_root,
            &recovery_target,
            file_content,
        ) {
            Ok(Some(recovered)) => {
                log_live_prompt_drift_auto_recovered(
                    file,
                    &recovery_target,
                    file_content,
                    true,
                    "editor_ipc",
                );
                log_flow_event(
                    file,
                    agent_doc_flow::types::FlowEvent::new(
                        agent_doc_flow::types::FlowName::DocumentMutation,
                        agent_doc_flow::types::FlowStage::IpcSnapshotAdoption,
                        agent_doc_flow::types::FlowOutcome::Completed,
                    )
                    .with_reason("live_prompt_drift_auto_recovered"),
                );
                eprintln!(
                    "[commit] auto-recovered live_prompt_drift wedge for {} via editor IPC convergence ({} bytes)",
                    file.display(),
                    recovery_target.len()
                );
                return Ok(Some(recovered));
            }
            Ok(None) => {}
            Err(err) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "[jbstalecache] editor_convergence_error file={} error={}",
                        file.display(),
                        err
                    ),
                );
            }
        }
    }

    if ipc_listener_active {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "[jbstalecache] auto_recovery_disk_write_blocked file={} target_len={} reason=editor_ipc_unconfirmed",
                file.display(),
                recovery_target.len()
            ),
        );
        return Ok(None);
    }

    effects
        .atomic_write(file, &recovery_target)
        .with_context(|| {
            format!(
                "live_prompt_drift auto-recover write for {}",
                file.display()
            )
        })?;
    checkpoint_document_baseline(file, &recovery_target)?;
    log_live_prompt_drift_auto_recovered(
        file,
        &recovery_target,
        file_content,
        ipc_listener_active,
        "disk_fallback",
    );
    log_flow_event(
        file,
        agent_doc_flow::types::FlowEvent::new(
            agent_doc_flow::types::FlowName::DocumentMutation,
            agent_doc_flow::types::FlowStage::IpcSnapshotAdoption,
            agent_doc_flow::types::FlowOutcome::Completed,
        )
        .with_reason("live_prompt_drift_auto_recovered"),
    );
    eprintln!(
        "[commit] auto-recovered live_prompt_drift wedge for {} — merged the missing response into the realtime document ({} bytes) so operator-visible edits stay authoritative",
        file.display(),
        recovery_target.len()
    );
    Ok(Some(recovery_target))
}

pub fn log_live_prompt_drift_auto_recovered(
    file: &Path,
    target: &str,
    file_content: &str,
    ipc_listener_active: bool,
    transport: &str,
) {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "live_prompt_drift_auto_recovered file={} target_len={} file_len={} target_hash={} ipc_listener_active={} transport={}",
            file.display(),
            target.len(),
            file_content.len(),
            agent_doc_hash::content_hash(target),
            ipc_listener_active,
            transport
        ),
    );
}

pub fn try_editor_converge_live_prompt_drift(
    file: &Path,
    project_root: &Path,
    target: &str,
    file_content: &str,
) -> Result<Option<String>> {
    let Some(registration) = live_editor_registration(file) else {
        return Ok(None);
    };
    let patches = live_prompt_drift_response_patches(file_content, target)?;
    let frontmatter = None;
    if patches.is_empty() && frontmatter.is_none() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "[jbstalecache] editor_convergence_skipped file={} skip=no_component_or_frontmatter_delta",
                file.display()
            ),
        );
        return Ok(None);
    }

    let canonical = file.canonicalize()?;
    let patch_id = uuid::Uuid::new_v4().to_string();
    let mut payload = serde_json::json!({
        "type": agent_doc_ipc_protocol::EditorIntent::ApplyCanonical.as_str(),
        "file": canonical.to_string_lossy(),
        "patches": patches,
        "node_patches": [],
        "unmatched": "",
        "baseline": file_content,
        "reposition_boundary": false,
        "patch_id": patch_id,
    });
    if let Some(frontmatter) = frontmatter {
        payload["frontmatter"] = serde_json::Value::String(frontmatter);
    }
    if let Some(cycle_id) = write_converge_cycle_id_for_payload(file) {
        payload["cycle_id"] = serde_json::Value::String(cycle_id);
    }
    target_payload_to_editor(
        file,
        &mut payload,
        "live_prompt_drift",
        &registration.editor_id,
        registration.pid,
    );

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "[jbstalecache] editor_convergence_attempt file={} patch_id={} patches={} frontmatter={} target_hash={}",
            file.display(),
            payload
                .get("patch_id")
                .and_then(|value| value.as_str())
                .unwrap_or("-"),
            payload
                .get("patches")
                .and_then(|value| value.as_array())
                .map(Vec::len)
                .unwrap_or(0),
            payload.get("frontmatter").is_some(),
            agent_doc_hash::content_hash(target)
        ),
    );

    match agent_doc_ipc_io::send_message_to_pid(project_root, registration.pid, &payload) {
        Ok(Some(_ack)) => {
            let patch_id = payload
                .get("patch_id")
                .and_then(|value| value.as_str())
                .unwrap_or("-");
            let visible_write = poll_visible_write_text_lazily_event_or_projection(
                file,
                project_root,
                patch_id,
                visible_write_receipt_timeout(),
                visible_write_receipt_poll_interval(),
            )?;
            let Some(recovered) = visible_write else {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "[jbstalecache] editor_convergence_no_visible_write_receipt file={} patch_id={} action=block_external_disk_write",
                        file.display(),
                        patch_id
                    ),
                );
                return Ok(None);
            };
            if agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(
                &recovered,
            ) == agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(
                target,
            ) {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "[jbstalecache] editor_convergence_succeeded file={} patch_id={} recovered_len={} transport=editor_ipc",
                        file.display(),
                        patch_id,
                        recovered.len()
                    ),
                );
                record_visible_write_commit_candidate_receipt(
                    file,
                    patch_id,
                    target,
                    "editor_convergence",
                );
                Ok(Some(recovered))
            } else if convergence_recovered_editor_wins_outside_response(&recovered, target) {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "[jbstalecache] editor_convergence_succeeded file={} patch_id={} recovered_len={} target_len={} transport=editor_ipc resolution=editor_wins_outside_response #qpcwcmerge",
                        file.display(),
                        patch_id,
                        recovered.len(),
                        target.len()
                    ),
                );
                record_visible_write_commit_candidate_receipt(
                    file,
                    patch_id,
                    &recovered,
                    "editor_convergence",
                );
                Ok(Some(recovered))
            } else {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "[jbstalecache] editor_convergence_ack_mismatch file={} patch_id={} recovered_len={} target_len={} action=block_external_disk_write",
                        file.display(),
                        patch_id,
                        recovered.len(),
                        target.len()
                    ),
                );
                Ok(None)
            }
        }
        Ok(None) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "[jbstalecache] editor_convergence_no_ack file={} action=block_external_disk_write",
                    file.display()
                ),
            );
            Ok(None)
        }
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "[jbstalecache] editor_convergence_send_failed file={} error={} action=block_external_disk_write",
                    file.display(),
                    err
                ),
            );
            Ok(None)
        }
    }
}

pub fn live_prompt_drift_response_patches(
    file_content: &str,
    snapshot: &str,
) -> Result<Vec<serde_json::Value>> {
    let mut patches =
        agent_doc_document::component_patches::component_replace_patches(file_content, snapshot)?;
    patches.retain(|patch| {
        patch.get("component").and_then(|value| value.as_str()) == Some(AGENT_RESPONSE_COMPONENT)
    });
    Ok(patches)
}

fn refuse_unproven_editor_delivery(
    file: &Path,
    source: &str,
    reason: &str,
    patch_id: Option<&str>,
) -> Result<bool> {
    let editor_endpoint = if editor_authority_blocks_disk_write(live_editor_attached(file)) {
        "live"
    } else {
        "absent"
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "{source}_writeback file={} transport=blocked reason={reason} editor_endpoint={} action=editor_convergence_required",
            file.display(),
            editor_endpoint
        ),
    );
    let detail = format!("editor_endpoint={editor_endpoint}");
    if let Err(err) = agent_doc_cycle_state_io::record_editor_convergence_required(
        file,
        source,
        reason,
        patch_id,
        Some(&detail),
    ) {
        eprintln!(
            "[write] WARNING: failed to record editor-convergence blocked closeout for {}: {err}",
            file.display()
        );
    }
    anyhow::bail!(
        "{source}: refused direct disk write for {} while editor convergence is unproven (reason={reason}, editor_endpoint={editor_endpoint})",
        file.display()
    );
}

fn live_editor_attached(file: &Path) -> bool {
    // P4: one authority function owns both the routed-model hot path and durable
    // reliable-sync cold replay. The write-convergence path no longer reads
    // plugin-owner leases, and a delayed liveness frame cannot authorize a disk
    // write behind a process-scoped replica that already registered.
    agent_doc_controller_io::project_controller::crdt_authority_for_file(&file.to_string_lossy())
        .editor_attached()
}

fn editor_ipc_listener_active(file: &Path) -> bool {
    let Some(registration) = live_editor_registration(file) else {
        return false;
    };
    file.canonicalize()
        .ok()
        .map(|canonical| agent_doc_project_root_io::resolve_ipc_project_root(&canonical))
        .map(|root| agent_doc_ipc_io::is_listener_active_for_pid(&root, registration.pid))
        .unwrap_or(false)
}

fn try_detached_disk_write(
    effects: &dyn EditorConvergenceEffects,
    file: &Path,
    current: &str,
    target: &str,
    source: &str,
    reason: &str,
) -> Result<bool> {
    let authority = effects.observe_editor_authority_for_disk_write(file, source)?;
    if !matches!(authority, agent_doc_crdt_relay_io::CurrentText::Detached) {
        let status = match authority {
            agent_doc_crdt_relay_io::CurrentText::Detached => "detached",
            agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica => {
                "editor_attached_model_missing"
            }
            agent_doc_crdt_relay_io::CurrentText::EditorSyncPending => "editor_sync_pending",
            agent_doc_crdt_relay_io::CurrentText::Current { .. } => "current",
        };
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{source}_writeback file={} transport=blocked reason={} authority={} action=retain_without_disk_write",
                file.display(),
                reason,
                status,
            ),
        );
        return Ok(false);
    }

    effects
        .atomic_write_if_current(file, target, current, source)
        .with_context(|| {
            format!(
                "{source}: failed detached disk write for {}",
                file.display()
            )
        })?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "{source}_writeback file={} transport=disk_detached reason={} len={} hash={}",
            file.display(),
            reason,
            target.len(),
            agent_doc_hash::content_hash(target)
        ),
    );
    Ok(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AckMismatchRefreshOutcome {
    NoRecovery,
    RevertedToCurrent,
    ReplayedTarget,
}

fn refresh_editor_after_ack_mismatch(
    file: &Path,
    project_root: &Path,
    canonical: &Path,
    target: &str,
    recovered: &str,
    current_content: &str,
    source: &str,
) -> AckMismatchRefreshOutcome {
    let stale_hash = agent_doc_hash::content_hash(recovered);
    let Some(recovery) = classify_socket_receipt_mismatch_recovery(
        target,
        recovered,
        agent_doc_document::transient_markers::normalize_transient_agent_doc_markers,
    ) else {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{source}_visible_write_mismatch_editor_refresh file={} transport=blocked reason=untrusted_visible_write_contains_user_drift action=leave_editor_owned_visible_write stale_len={} stale_hash={}",
                file.display(),
                recovered.len(),
                &stale_hash[..stale_hash.len().min(12)]
            ),
        );
        return AckMismatchRefreshOutcome::NoRecovery;
    };
    let (refresh_content, action, success_outcome) = match recovery {
        AckMismatchRecovery::RevertUntrustedAckToCurrent => (
            current_content,
            "revert_untrusted_visible_write",
            AckMismatchRefreshOutcome::RevertedToCurrent,
        ),
        AckMismatchRecovery::ReplayMissingAgentResponseToTarget => (
            target,
            "replay_missing_agent_response",
            AckMismatchRefreshOutcome::ReplayedTarget,
        ),
    };
    let target_hash = agent_doc_hash::content_hash(refresh_content);
    let failure_action = match recovery {
        AckMismatchRecovery::RevertUntrustedAckToCurrent => {
            "left_untrusted_visible_write_editor_owned"
        }
        AckMismatchRecovery::ReplayMissingAgentResponseToTarget => {
            "left_missing_agent_response_editor_owned"
        }
    };
    let failure_reason = match recovery {
        AckMismatchRecovery::RevertUntrustedAckToCurrent => "safe_stale_prompt_refresh_failed",
        AckMismatchRecovery::ReplayMissingAgentResponseToTarget => {
            "safe_missing_agent_response_refresh_failed"
        }
    };
    let Some(registration) = live_editor_registration(file) else {
        return AckMismatchRefreshOutcome::NoRecovery;
    };
    match agent_doc_ipc_io::send_refresh_content_to_editor(
        project_root,
        registration.pid,
        &registration.editor_id,
        &canonical.to_string_lossy(),
        refresh_content,
        &stale_hash,
        recovered.len(),
    ) {
        Ok(true) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{source}_ack_mismatch_editor_refresh file={} transport=editor_ipc action={} stale_len={} stale_hash={} target_len={} target_hash={}",
                    file.display(),
                    action,
                    recovered.len(),
                    &stale_hash[..stale_hash.len().min(12)],
                    refresh_content.len(),
                    &target_hash[..target_hash.len().min(12)]
                ),
            );
            success_outcome
        }
        Ok(false) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{source}_ack_mismatch_editor_refresh file={} transport=blocked reason={} no_ack=true action={} stale_len={} stale_hash={}",
                    file.display(),
                    failure_reason,
                    failure_action,
                    recovered.len(),
                    &stale_hash[..stale_hash.len().min(12)]
                ),
            );
            AckMismatchRefreshOutcome::NoRecovery
        }
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{source}_ack_mismatch_editor_refresh file={} transport=blocked reason={} send_failed=true error={} action={} stale_len={} stale_hash={}",
                    file.display(),
                    failure_reason,
                    err,
                    failure_action,
                    recovered.len(),
                    &stale_hash[..stale_hash.len().min(12)]
                ),
            );
            AckMismatchRefreshOutcome::NoRecovery
        }
    }
}

pub fn editor_delivery_missing_operator_text_authority(file: &Path) -> Option<EditorAuthorityGap> {
    let canonical_file = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    editor_authority_gap(&canonical_file)
}

fn editor_authority_gap(file: &Path) -> Option<EditorAuthorityGap> {
    if !agent_doc_crdt_relay_io::reliable_sync_editor_live_for_file(file) {
        return None;
    }
    let registration = live_editor_registration(file);
    if registration.as_ref().is_some_and(|registration| {
        registration
            .capabilities
            .iter()
            .any(|capability| capability == agent_doc_document_realtime::editor_contract::OPERATOR_TEXT_AUTHORITY_CAPABILITY)
    }) {
        return None;
    }
    Some(EditorAuthorityGap {
        editor_id: registration.map(|registration| registration.editor_id),
    })
}

pub fn ipc_repair_decision_from_visible_write(
    file: &Path,
    patch_id: Option<&str>,
    baseline: Option<&str>,
    snap_content: String,
    _content_ours: Option<&str>,
    normalize_prefix_lines: Option<&[String]>,
) -> IpcRepairDecision {
    if let Some(lines) = normalize_prefix_lines
        && !lines.is_empty()
        && !verify_visible_normalization(&snap_content, lines)
    {
        let bad_state = snap_content;
        let normalized = normalize_exchange_prefixes_for_targets(&bad_state, lines);
        let repaired = agent_doc_element_exchange_io::repair_duplicate_prompt_artifacts_with_log(
            &normalized,
            file,
            DuplicatePromptRepairOptions::new("normalization_sidecar_retry")
                .with_before(baseline)
                .preserving(baseline)
                .without_residue_guard(),
            agent_doc_ops_log_io::log_op,
            |_| {},
        )
        .map(|(repaired, _)| repaired)
        .unwrap_or(normalized);
        let (required_prefix_count, observed_prefix_count) =
            normalization_prefix_observation_counts(&bad_state, lines);
        let duplicate_prompt_count = duplicate_prompt_line_count(&bad_state);
        eprintln!(
            "[write] visible-write normalization diverged — retrying from lazily event ({} bytes)",
            repaired.len()
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "visible_write_normalization_fallback file={} patch_id={} snap_source=lazily_visible_write_event reason=prefix_divergence bad_len={} bad_hash={} fallback_len={} fallback_hash={} required_prefix_count={} observed_prefix_count={} duplicate_prompt_count={}",
                file.display(),
                patch_id.unwrap_or("-"),
                bad_state.len(),
                agent_doc_hash::content_hash(&bad_state),
                repaired.len(),
                agent_doc_hash::content_hash(&repaired),
                required_prefix_count,
                observed_prefix_count,
                duplicate_prompt_count
            ),
        );
        return IpcRepairDecision::lazily_visible_write_prefix_repair(repaired, bad_state, lines);
    }

    IpcRepairDecision::lazily_visible_write(snap_content)
}

pub fn redelivery_missing_operator_text_authority(
    file: &Path,
    expected_bad_state: &str,
    label: &str,
    source_patch_id: Option<&str>,
) -> bool {
    let Some(live) = editor_delivery_missing_operator_text_authority(file) else {
        return false;
    };
    let editor_id = live.editor_id.as_deref().unwrap_or("unknown");
    // The capability gate exists to avoid clobbering a live buffer that may hold
    // unsaved operator edits. If the stale buffer byte-matches a recent
    // committed blob, it is recoverable, so refresh the editor from disk instead
    // of blocking the write.
    if content_matches_recent_committed_blob(file, expected_bad_state, 15) {
        let stale_hash = agent_doc_hash::content_hash(expected_bad_state);
        if let Ok(canonical) = file.canonicalize() {
            let project_root = agent_doc_project_root_io::resolve_ipc_project_root(&canonical);
            let disk = std::fs::read_to_string(&canonical).unwrap_or_default();
            let refresh_target = if disk.is_empty() {
                expected_bad_state
            } else {
                &disk
            };
            if let Some(registration) = live_editor_registration(file) {
                let _ = agent_doc_ipc_io::send_refresh_content_to_editor(
                    &project_root,
                    registration.pid,
                    &registration.editor_id,
                    &canonical.to_string_lossy(),
                    refresh_target,
                    &stale_hash,
                    expected_bad_state.len(),
                );
            }
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{label}_editor_authority_autoheal file={} action=refresh_editor_from_disk reason=stale_behind_committed_blob editor_id={} stale_len={} stale_hash={}",
                file.display(),
                editor_id,
                expected_bad_state.len(),
                &stale_hash[..stale_hash.len().min(12)],
            ),
        );
        return false;
    }
    eprintln!(
        "[write] {label} editor repair skipped: live editor buffer {editor_id} lacks required capability {}",
        agent_doc_document_realtime::editor_contract::OPERATOR_TEXT_AUTHORITY_CAPABILITY
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "{label}_editor_redelivery_skipped file={} patch_id={} skip=editor_capability_missing capability={} editor_id={} live_len={} live_hash={}",
            file.display(),
            source_patch_id.unwrap_or("-"),
            agent_doc_document_realtime::editor_contract::OPERATOR_TEXT_AUTHORITY_CAPABILITY,
            editor_id,
            expected_bad_state.len(),
            agent_doc_hash::content_hash(expected_bad_state)
        ),
    );
    true
}

pub fn verify_normalization_repair_observed(
    file: &Path,
    project_root: &Path,
    patch_id: &str,
    repaired_content: &str,
    transport: &str,
) -> bool {
    let observed = match poll_visible_write_content_lazily_event_or_projection(
        file,
        project_root,
        patch_id,
        visible_write_receipt_timeout(),
        visible_write_receipt_poll_interval(),
    ) {
        Ok(Some(content)) => content.content,
        Ok(None) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "canonical_normalization_recovery_narrow_repair_lazily_receipt_missing file={} patch_id={} transport={}",
                    file.display(),
                    patch_id,
                    transport,
                ),
            );
            return false;
        }
        Err(e) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "canonical_normalization_recovery_narrow_repair_lazily_receipt_read_failed file={} patch_id={} transport={} error={}",
                    file.display(),
                    patch_id,
                    transport,
                    e
                ),
            );
            return false;
        }
    };

    let observed_matches =
        strip_boundary_for_dedup(&observed) == strip_boundary_for_dedup(repaired_content);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "canonical_normalization_recovery_narrow_repair_observed file={} patch_id={} transport={} observed_len={} observed_hash={} expected_len={} expected_hash={} matched={}",
            file.display(),
            patch_id,
            transport,
            observed.len(),
            agent_doc_hash::content_hash(&observed),
            repaired_content.len(),
            agent_doc_hash::content_hash(repaired_content),
            observed_matches
        ),
    );
    observed_matches
}

pub fn try_ipc_normalization_repair_patch(
    file: &Path,
    repaired_content: &str,
    expected_bad_state: &str,
    normalize_prefix_lines: &[String],
    source_patch_id: Option<&str>,
) -> Result<bool> {
    if !agent_doc_document_realtime::write_policy::normalization_repair_candidate_matches(
        expected_bad_state,
        repaired_content,
        normalize_prefix_lines,
    ) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "canonical_normalization_recovery_narrow_repair_ineligible file={} patch_id={} skip=normalization_only_patch_not_equivalent normalize_targets={}",
                file.display(),
                source_patch_id.unwrap_or("-"),
                normalize_prefix_lines.len()
            ),
        );
        return Ok(false);
    }

    let current_content = std::fs::read_to_string(file).with_context(|| {
        format!(
            "failed to read {} before normalization repair",
            file.display()
        )
    })?;
    if current_content != expected_bad_state {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "canonical_normalization_recovery_narrow_repair_skipped file={} patch_id={} skip=stale_bad_state expected_len={} expected_hash={} current_len={} current_hash={}",
                file.display(),
                source_patch_id.unwrap_or("-"),
                expected_bad_state.len(),
                agent_doc_hash::content_hash(expected_bad_state),
                current_content.len(),
                agent_doc_hash::content_hash(&current_content)
            ),
        );
        return Ok(false);
    }

    if redelivery_missing_operator_text_authority(
        file,
        expected_bad_state,
        "canonical_normalization_recovery_narrow_repair",
        source_patch_id,
    ) {
        return Ok(false);
    }

    let canonical = file.canonicalize()?;
    let project_root = agent_doc_project_root_io::resolve_ipc_project_root(&canonical);
    let patch_id = uuid::Uuid::new_v4().to_string();
    let canonical_path = canonical.to_string_lossy();
    let proof = FullContentSourceProof::from_content(expected_bad_state);
    let mut payload = agent_doc_ipc_protocol::normalization_repair_patch_message(
        canonical_path.as_ref(),
        &patch_id,
        normalize_prefix_lines,
        &proof.expected_content_hash,
        proof.expected_content_len,
        true,
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "canonical_normalization_recovery_narrow_repair_attempt file={} patch_id={} source_patch_id={} normalize_targets={} expected_bad_len={} expected_bad_hash={} repaired_len={} repaired_hash={}",
            file.display(),
            patch_id,
            source_patch_id.unwrap_or("-"),
            normalize_prefix_lines.len(),
            expected_bad_state.len(),
            agent_doc_hash::content_hash(expected_bad_state),
            repaired_content.len(),
            agent_doc_hash::content_hash(repaired_content)
        ),
    );

    if let Some(registration) =
        target_payload_to_registered_editor(file, &mut payload, "normalization_repair")
        && agent_doc_ipc_io::is_listener_active_for_pid(&project_root, registration.pid)
    {
        match agent_doc_ipc_io::send_message_to_pid(&project_root, registration.pid, &payload) {
            Ok(Some(_)) => {
                if verify_normalization_repair_observed(
                    file,
                    &project_root,
                    &patch_id,
                    repaired_content,
                    "socket",
                ) {
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "canonical_normalization_recovery_narrow_repaired_editor file={} patch_id={} transport=socket",
                            file.display(),
                            patch_id
                        ),
                    );
                    return Ok(true);
                }
                return Ok(false);
            }
            Ok(None) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "canonical_normalization_recovery_narrow_repair_not_consumed file={} patch_id={} transport=socket",
                        file.display(),
                        patch_id
                    ),
                );
            }
            Err(e) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "canonical_normalization_recovery_narrow_repair_failed file={} patch_id={} transport=socket error={}",
                        file.display(),
                        patch_id,
                        e
                    ),
                );
            }
        }
    }

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "canonical_normalization_recovery_narrow_repair_not_consumed file={} patch_id={} transport=targeted_socket",
            file.display(),
            patch_id
        ),
    );
    Ok(false)
}

pub fn redeliver_normalization_fallback_to_editor(
    file: &Path,
    repaired_content: &str,
    expected_bad_state: &str,
    normalize_prefix_lines: &[String],
    source_patch_id: Option<&str>,
    full_content_fallback: impl FnOnce(&Path, &str, &str, Option<&str>) -> bool,
) -> bool {
    if redelivery_missing_operator_text_authority(
        file,
        expected_bad_state,
        "canonical_normalization_recovery_narrow_repair",
        source_patch_id,
    ) {
        return false;
    }

    match try_ipc_normalization_repair_patch(
        file,
        repaired_content,
        expected_bad_state,
        normalize_prefix_lines,
        source_patch_id,
    ) {
        Ok(true) => return true,
        Ok(false) => {}
        Err(e) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "canonical_normalization_recovery_narrow_repair_failed file={} patch_id={} error={}",
                    file.display(),
                    source_patch_id.unwrap_or("-"),
                    e
                ),
            );
        }
    }

    full_content_fallback(file, repaired_content, expected_bad_state, source_patch_id)
}

pub fn redeliver_full_content_repair_to_editor(
    file: &Path,
    repaired_content: &str,
    expected_bad_state: &str,
    kind: FullContentRepairRedelivery,
    source_patch_id: Option<&str>,
    try_full_content_response_fallback: &mut dyn FnMut(&Path, &str, &str) -> Result<bool>,
) -> bool {
    let current_content = match std::fs::read_to_string(file) {
        Ok(content) => content,
        Err(e) => {
            eprintln!(
                "[write] WARNING: {} editor repair skipped because {} could not be read: {}",
                kind.label(),
                file.display(),
                e
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{}_editor_redelivery_skipped file={} patch_id={} skip=read_failed error={}",
                    kind.label(),
                    file.display(),
                    source_patch_id.unwrap_or("-"),
                    e
                ),
            );
            return false;
        }
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "{}_editor_redelivery_proof file={} patch_id={} proof_source=bad_editor_state expected_len={} expected_hash={} current_len={} current_hash={} redeliver={}",
            kind.label(),
            file.display(),
            source_patch_id.unwrap_or("-"),
            expected_bad_state.len(),
            agent_doc_hash::content_hash(expected_bad_state),
            current_content.len(),
            agent_doc_hash::content_hash(&current_content),
            current_content == expected_bad_state
        ),
    );
    let source_buffer_matches = current_content == expected_bad_state;
    let authority = if source_buffer_matches
        && redelivery_missing_operator_text_authority(
            file,
            expected_bad_state,
            kind.label(),
            source_patch_id,
        ) {
        WholeBufferAuthority::None
    } else {
        WholeBufferAuthority::ReliableSyncOperatorText
    };
    let decision = decide_whole_buffer_delivery(WholeBufferAuthorityFacts {
        delivery: WholeBufferDelivery::EditorRepairRedelivery,
        authority,
        source_buffer_matches,
        scope_rejection: None,
        enabled: true,
    });
    if decision.action != WholeBufferDeliveryAction::Apply {
        if !source_buffer_matches {
            eprintln!(
                "[write] {} editor repair skipped: visible buffer no longer matches the bad state",
                kind.label()
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{}_editor_redelivery_skipped file={} patch_id={} skip=stale_bad_state expected_len={} expected_hash={} current_len={} current_hash={} table_reason={}",
                    kind.label(),
                    file.display(),
                    source_patch_id.unwrap_or("-"),
                    expected_bad_state.len(),
                    agent_doc_hash::content_hash(expected_bad_state),
                    current_content.len(),
                    agent_doc_hash::content_hash(&current_content),
                    decision.reason
                ),
            );
        } else if decision.reason != "missing_operator_text_authority" {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{}_editor_redelivery_skipped file={} patch_id={} skip=authority_table action={} reason={} authority={}",
                    kind.label(),
                    file.display(),
                    source_patch_id.unwrap_or("-"),
                    decision.action.as_str(),
                    decision.reason,
                    authority.as_str()
                ),
            );
        }
        return false;
    }

    match current_text_via_recovery_authority(file, "editor_redelivery_guard") {
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::Current { text, .. }))
            if text != expected_bad_state =>
        {
            eprintln!(
                "[write] {} editor repair skipped: CP document model has advanced past the bad state",
                kind.label()
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{}_editor_redelivery_skipped file={} patch_id={} skip=cp_model_diverges expected_len={} expected_hash={} cp_len={} cp_hash={}",
                    kind.label(),
                    file.display(),
                    source_patch_id.unwrap_or("-"),
                    expected_bad_state.len(),
                    agent_doc_hash::content_hash(expected_bad_state),
                    text.len(),
                    agent_doc_hash::content_hash(&text)
                ),
            );
            return false;
        }
        Ok(_) => {}
        Err(err) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{}_editor_redelivery_cp_guard_unavailable file={} patch_id={} error={}",
                kind.label(),
                file.display(),
                source_patch_id.unwrap_or("-"),
                err
            ),
        ),
    }

    match try_full_content_response_fallback(file, repaired_content, expected_bad_state) {
        Ok(true) => {
            eprintln!("{}", kind.success_message());
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{}_redelivered_editor file={} patch_id={} bytes={} expected_bad_len={} expected_bad_hash={}",
                    kind.label(),
                    file.display(),
                    source_patch_id.unwrap_or("-"),
                    repaired_content.len(),
                    expected_bad_state.len(),
                    agent_doc_hash::content_hash(expected_bad_state)
                ),
            );
            true
        }
        Ok(false) => {
            eprintln!("{}", kind.not_consumed_message());
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{}_editor_repair_not_consumed file={} patch_id={} bytes={}",
                    kind.label(),
                    file.display(),
                    source_patch_id.unwrap_or("-"),
                    repaired_content.len()
                ),
            );
            false
        }
        Err(e) => {
            eprintln!("{}", kind.failed_message(&e));
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{}_editor_repair_failed file={} patch_id={} error={}",
                    kind.label(),
                    file.display(),
                    source_patch_id.unwrap_or("-"),
                    e
                ),
            );
            false
        }
    }
}

fn log_ipc_proof_failure_with_recycle(
    file: &Path,
    source: &str,
    patch_id: Option<&str>,
    invariant: &str,
    recovery: &str,
    detail: &str,
) {
    eprintln!(
        "[write] IPC proof insufficient for {}: source={} patch_id={} invariant={} recovery={}{}{}",
        file.display(),
        source,
        patch_id.unwrap_or("-"),
        invariant,
        recovery,
        if detail.is_empty() { "" } else { " " },
        detail
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "{} file={} source={} patch_id={} invariant={} recovery={}{}{}",
            OpsLogEvent::IpcProofInsufficient,
            file.display(),
            source,
            patch_id.unwrap_or("-"),
            invariant,
            recovery,
            if detail.is_empty() { "" } else { " " },
            detail
        ),
    );
}

pub fn repair_ipc_decision_visible_state(
    effects: &dyn EditorConvergenceEffects,
    file: &Path,
    decision: &mut IpcRepairDecision,
    patch_id: Option<&str>,
    mut try_full_content_response_fallback: impl FnMut(&Path, &str, &str) -> Result<bool>,
) -> Result<()> {
    let Some(reason) = decision.disk_repair_reason else {
        return Ok(());
    };
    let closeout_authority = decide_ipc_closeout_checkpoint(decision.snap_source);
    let bad_len = decision
        .editor_bad_state
        .as_ref()
        .map(|state| state.len)
        .unwrap_or(0);
    let bad_hash = decision
        .editor_bad_state
        .as_ref()
        .map(|state| state.hash.as_str())
        .unwrap_or("-");
    let current = std::fs::read_to_string(file).ok();
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "ipc_repair_decision file={} patch_id={} snap_source={} repair_reason={} redeliver_editor={} bad_len={} bad_hash={} repaired_len={} repaired_hash={} current_len={} current_hash={} normalize_targets={} duplicate_prompt_count={}",
            file.display(),
            patch_id.unwrap_or("-"),
            decision.snap_source.label(),
            reason.label(),
            decision.redeliver_editor,
            bad_len,
            bad_hash,
            decision.snapshot_content.len(),
            agent_doc_hash::content_hash(&decision.snapshot_content),
            current.as_deref().map(str::len).unwrap_or(0),
            current
                .as_deref()
                .map(agent_doc_hash::content_hash)
                .unwrap_or_else(|| "-".to_string()),
            decision.normalize_prefix_lines.len(),
            duplicate_prompt_line_count(
                decision
                    .editor_bad_state
                    .as_ref()
                    .map(|state| state.content())
                    .unwrap_or(&decision.snapshot_content)
            )
        ),
    );

    if decision.redeliver_editor
        && closeout_authority.action == WholeBufferDeliveryAction::Apply
        && let Some(expected_bad_state) = decision.editor_bad_state.as_ref()
        && match reason {
            IpcDiskRepairReason::PrefixDivergence => redeliver_normalization_fallback_to_editor(
                file,
                &decision.snapshot_content,
                expected_bad_state.content(),
                &decision.normalize_prefix_lines,
                patch_id,
                |file, repaired_content, expected_bad_state, source_patch_id| {
                    redeliver_full_content_repair_to_editor(
                        file,
                        repaired_content,
                        expected_bad_state,
                        FullContentRepairRedelivery::NormalizationFallback,
                        source_patch_id,
                        &mut try_full_content_response_fallback,
                    )
                },
            ),
            IpcDiskRepairReason::IpcDedupe
            | IpcDiskRepairReason::PrefixDivergenceThenIpcDedupe
            | IpcDiskRepairReason::LivePromptDrift => redeliver_full_content_repair_to_editor(
                file,
                &decision.snapshot_content,
                expected_bad_state.content(),
                reason.redelivery_kind(),
                patch_id,
                &mut try_full_content_response_fallback,
            ),
        }
    {
        return Ok(());
    }

    if decision.redeliver_editor && closeout_authority.action != WholeBufferDeliveryAction::Apply {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "ipc_whole_buffer_repair_authority_rejected file={} patch_id={} snap_source={} action={} reason={} recovery=component_replay_only",
                file.display(),
                patch_id.unwrap_or("-"),
                decision.snap_source.label(),
                closeout_authority.action.as_str(),
                closeout_authority.reason,
            ),
        );
    }

    if matches!(reason, IpcDiskRepairReason::LivePromptDrift) {
        let ipc_project_root = file
            .canonicalize()
            .ok()
            .map(|canonical| agent_doc_project_root_io::resolve_ipc_project_root(&canonical));
        let listener_active = editor_ipc_listener_active(file);

        let log_reconciled = |transport: &str, snapshot_content: &str| {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "ipc_visible_repair_incycle_editor_converged file={} patch_id={} repair_reason={} redeliver_editor={} bad_len={} bad_hash={} repaired_len={} repaired_hash={} transport={}",
                    file.display(),
                    patch_id.unwrap_or("-"),
                    reason.label(),
                    decision.redeliver_editor,
                    bad_len,
                    bad_hash,
                    snapshot_content.len(),
                    agent_doc_hash::content_hash(snapshot_content),
                    transport,
                ),
            );
        };

        if let Ok(file_content) = std::fs::read_to_string(file) {
            if let Some(project_root) = ipc_project_root.as_deref()
                && listener_active
                && let Ok(Some(recovered)) = try_editor_converge_live_prompt_drift(
                    file,
                    project_root,
                    &decision.snapshot_content,
                    &file_content,
                )
            {
                decision.snapshot_content = recovered;
                decision.snap_source = IpcSnapshotSource::LazilyVisibleWriteEvent;
                log_reconciled("editor_ipc", &decision.snapshot_content);
                return Ok(());
            }

            let bad_state_matches = decision
                .editor_bad_state
                .as_ref()
                .is_some_and(|state| state.content() == file_content);
            if closeout_authority.action == WholeBufferDeliveryAction::Apply
                && !live_editor_attached(file)
                && bad_state_matches
            {
                effects
                    .atomic_write(file, &decision.snapshot_content)
                    .with_context(|| {
                        format!(
                            "live_prompt_drift visible repair write for {}",
                            file.display()
                        )
                    })?;
                checkpoint_document_baseline(file, &decision.snapshot_content)?;
                log_reconciled("disk_fallback", &decision.snapshot_content);
                log_flow_event(
                    file,
                    agent_doc_flow::types::FlowEvent::new(
                        agent_doc_flow::types::FlowName::DocumentMutation,
                        agent_doc_flow::types::FlowStage::IpcSnapshotAdoption,
                        agent_doc_flow::types::FlowOutcome::Completed,
                    )
                    .with_reason("live_prompt_drift_visible_repair_reconciled"),
                );
                eprintln!(
                    "[commit] reconciled live_prompt_drift visible repair for {} via guarded disk fallback ({} bytes)",
                    file.display(),
                    decision.snapshot_content.len()
                );
                return Ok(());
            }

            if (closeout_authority.action == WholeBufferDeliveryAction::Apply || listener_active)
                && let Ok(Some(recovered)) = try_auto_recover_live_prompt_drift(
                    effects,
                    file,
                    &decision.snapshot_content,
                    &file_content,
                )
            {
                decision.snapshot_content = recovered;
                if listener_active {
                    decision.snap_source = IpcSnapshotSource::LazilyVisibleWriteEvent;
                }
                log_reconciled(
                    if listener_active {
                        "editor_ipc"
                    } else {
                        "disk_fallback"
                    },
                    &decision.snapshot_content,
                );
                return Ok(());
            }
        }
    }

    let detail = format!(
        "redeliver_editor={} bad_len={} bad_hash={} repaired_len={} repaired_hash={}",
        decision.redeliver_editor,
        bad_len,
        bad_hash,
        decision.snapshot_content.len(),
        agent_doc_hash::content_hash(&decision.snapshot_content)
    );
    log_ipc_proof_failure_with_recycle(
        file,
        "ipc_visible_repair",
        patch_id,
        reason.label(),
        "retry_without_disk_write",
        &detail,
    );
    if let Err(err) = agent_doc_cycle_state_io::record_editor_convergence_required(
        file,
        "ipc_visible_repair",
        reason.label(),
        patch_id,
        Some(&detail),
    ) {
        eprintln!(
            "[write] WARNING: failed to record IPC repair blocked closeout for {}: {err}",
            file.display()
        );
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "ipc_visible_repair_retry_required_no_disk_write file={} patch_id={} repair_reason={} recovery=retry_without_disk_write",
            file.display(),
            patch_id.unwrap_or("-"),
            reason.label()
        ),
    );
    anyhow::bail!(
        "editor IPC repair did not prove visible state for {}; pending response retained for retry; refusing direct document write",
        file.display()
    );
}

pub fn try_editor_converge(
    effects: &dyn EditorConvergenceEffects,
    file: &Path,
    target: &str,
    current_content: &str,
    source: &str,
) -> Result<bool> {
    // A previous strike on this thread must not leak its published body into
    // this write. The note, if any, is taken by the strike after we return.
    agent_doc_crdt_relay_io::clear_strike_published_target();
    let canonical_file = file
        .canonicalize()
        .with_context(|| format!("{source}: failed to resolve {}", file.display()))?;
    let project_root = agent_doc_project_root_io::resolve_ipc_project_root(&canonical_file);
    if current_content == target {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{source}_writeback file={} transport=already_current",
                file.display()
            ),
        );
        return Ok(true);
    }
    // `Some` means the editor-fed canonical accepted the write. `None` means the
    // relay resolved to disk authority. Durable reliable-sync liveness, rather
    // than relay membership or a plugin-owner lease, decides whether an editor
    // endpoint must still be protected below.
    if let Some(relay_write) =
        effects.apply_canonical_replace_if_attached(file, current_content, target, source)?
    {
        // An attached CRDT replica is the sole mutation plane. The runtime
        // effect returns after the canonical target (rebased with any settled
        // operator edits) is either ACKed by every live editor or durably
        // retained with active asynchronous delivery recovery. In both cases
        // legacy replay is forbidden; callers that require a disk projection
        // separately verify `delivery_converged` at that boundary.
        // Replaying the same change through legacy component IPC would make
        // the editor's DocumentListener publish it as fresh local typing and
        // can double the document / trigger a JetBrains file-cache conflict.
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{source}_writeback file={} transport=crdt_relay content_hash={} live_editors={} delivery_converged={} secondary_transport=none",
                file.display(),
                relay_write.content_hash,
                relay_write.live_editors,
                relay_write.delivery_converged,
            ),
        );
        return Ok(true);
    }
    if let Some(snapshot) = editor_delivery_missing_operator_text_authority(&canonical_file) {
        let editor_id = snapshot.editor_id.as_deref().unwrap_or("unknown");
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{source}_writeback file={} transport=blocked reason=editor_capability_missing capability={} editor_id={} live_len={} live_hash={} action=editor_reload_required",
                file.display(),
                agent_doc_document_realtime::editor_contract::OPERATOR_TEXT_AUTHORITY_CAPABILITY,
                editor_id,
                current_content.len(),
                agent_doc_hash::content_hash(current_content)
            ),
        );
        anyhow::bail!(
            "{source}: refused editor convergence for {} because live editor buffer {} lacks required capability {}",
            file.display(),
            editor_id,
            agent_doc_document_realtime::editor_contract::OPERATOR_TEXT_AUTHORITY_CAPABILITY
        );
    }
    let Some(registration) = live_editor_registration(file) else {
        if try_detached_disk_write(
            effects,
            file,
            current_content,
            target,
            source,
            "no_listener",
        )? {
            return Ok(true);
        }
        return refuse_unproven_editor_delivery(file, source, "no_registration", None);
    };
    if !agent_doc_ipc_io::is_listener_active_for_pid(&project_root, registration.pid) {
        return refuse_unproven_editor_delivery(file, source, "no_listener", None);
    }

    let canonical = canonical_file;
    let patch_id = uuid::Uuid::new_v4().to_string();
    let Some(mut payload) =
        editor_convergence_payload(&canonical, target, current_content, source, &patch_id)?
    else {
        if try_detached_disk_write(
            effects,
            file,
            current_content,
            target,
            source,
            "no_component_delta",
        )? {
            return Ok(true);
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{source}_writeback file={} transport=blocked reason=no_component_delta action=refuse_external_disk_write",
                file.display()
            ),
        );
        anyhow::bail!(
            "{source}: refused direct disk write for {} while editor IPC listener is active (reason=no_component_delta)",
            file.display()
        );
    };
    target_payload_to_editor(
        file,
        &mut payload,
        "editor_convergence",
        &registration.editor_id,
        registration.pid,
    );

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "{source}_editor_convergence_attempt file={} patch_id={} patches={} node_patches={} frontmatter={}",
            file.display(),
            patch_id,
            payload
                .get("patches")
                .and_then(|value| value.as_array())
                .map(Vec::len)
                .unwrap_or(0),
            payload
                .get("node_patches")
                .and_then(|value| value.as_array())
                .map(Vec::len)
                .unwrap_or(0),
            payload.get("frontmatter").is_some(),
        ),
    );

    match agent_doc_ipc_io::send_message_to_pid(&project_root, registration.pid, &payload) {
        Ok(Some(_ack)) => {
            let visible_write = poll_visible_write_text_lazily_event_or_projection(
                file,
                &project_root,
                &patch_id,
                visible_write_receipt_timeout(),
                visible_write_receipt_poll_interval(),
            )?;
            let Some(recovered) = visible_write else {
                return refuse_unproven_editor_delivery(
                    file,
                    source,
                    "no_visible_write_receipt",
                    Some(&patch_id),
                );
            };
            if agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(
                &recovered,
            ) == agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(
                target,
            ) {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "{source}_writeback file={} patch_id={} recovered_len={} transport=editor_ipc",
                        file.display(),
                        patch_id,
                        recovered.len()
                    ),
                );
                if let Err(e) = clear_ipc_socket_ack_timeouts(&project_root, file, source) {
                    eprintln!(
                        "[write] WARNING: {source} converge ack-timeout clear failed (non-fatal): {e}"
                    );
                }
                record_visible_write_commit_candidate_receipt(
                    file,
                    &patch_id,
                    target,
                    "editor_convergence",
                );
                Ok(true)
            } else if convergence_recovered_editor_wins_for_payload(&recovered, target, &payload) {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "{source}_writeback file={} patch_id={} recovered_len={} target_len={} transport=editor_ipc resolution=editor_wins_outside_touched_components",
                        file.display(),
                        patch_id,
                        recovered.len(),
                        target.len()
                    ),
                );
                if let Err(e) = clear_ipc_socket_ack_timeouts(&project_root, file, source) {
                    eprintln!(
                        "[write] WARNING: {source} converge ack-timeout clear failed (non-fatal): {e}"
                    );
                }
                record_visible_write_commit_candidate_receipt(
                    file,
                    &patch_id,
                    &recovered,
                    "editor_convergence",
                );
                agent_doc_crdt_relay_io::note_strike_published_target(
                    file, source, target, &recovered,
                );
                Ok(true)
            } else {
                let recovery = refresh_editor_after_ack_mismatch(
                    file,
                    &project_root,
                    &canonical,
                    target,
                    &recovered,
                    current_content,
                    source,
                );
                if recovery == AckMismatchRefreshOutcome::ReplayedTarget {
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "{source}_writeback file={} patch_id={} recovered_len={} target_len={} transport=editor_ipc recovery=ack_mismatch_replayed_target",
                            file.display(),
                            patch_id,
                            recovered.len(),
                            target.len()
                        ),
                    );
                    if let Err(e) = clear_ipc_socket_ack_timeouts(&project_root, file, source) {
                        eprintln!(
                            "[write] WARNING: {source} converge ack-timeout clear failed (non-fatal): {e}"
                        );
                    }
                    record_visible_write_commit_candidate_receipt(
                        file,
                        &patch_id,
                        target,
                        "editor_convergence",
                    );
                    return Ok(true);
                }
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "{source}_writeback file={} patch_id={} transport=blocked reason=ack_mismatch recovered_len={} target_len={} action=editor_convergence_required",
                        file.display(),
                        patch_id,
                        recovered.len(),
                        target.len()
                    ),
                );
                refuse_unproven_editor_delivery(file, source, "ack_mismatch", Some(&patch_id))
            }
        }
        Ok(None) => {
            if try_detached_disk_write(effects, file, current_content, target, source, "no_ack")? {
                return Ok(true);
            }
            refuse_unproven_editor_delivery(file, source, "no_ack", Some(&patch_id))
        }
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{source}_writeback file={} reason=send_failed error={} note=converge_send_error",
                    file.display(),
                    err
                ),
            );
            // `#rejectioncountswedge`: a definitive receipt REJECTION must count
            // toward the wedge, not only a timeout.
            //
            // This branch used to record only `is_socket_receipt_timeout_error`, so
            // an endpoint that answered `IPC receipt rejected` accrued nothing:
            // `degraded` stayed false, `editor_ipc_write_wedge_needs_recycle`
            // returned false, and the `#midturn-wedge-recycle` escape never armed.
            // The result is a circular wait — the recycle defers on
            // `agent_doc_cycle_open` while the cycle cannot close until the stale
            // supervisor is replaced. Observed 2026-09-27 on
            // `tasks/agent-doc/agent-doc-bugs.md`: `supervisor_recycle_deferred_cycle_open
            // stale=true inflight=0` every second against a durable 12687-byte capture.
            //
            // A rejection is STRONGER evidence than a timeout, which is the
            // inversion `formal/tla/EditorReplicaStrand.tla` already names: "The
            // endpoint is ALIVE — it returns a receipt — and it REJECTS. That is a
            // definitive negative answer, not a timeout." Counting the weaker signal
            // and discarding the stronger one is the defect.
            //
            // It shares the timeout counter and threshold rather than escalating on
            // the first rejection: this arms a supervisor recycle, so two
            // consecutive refusals is the conservative bar.
            //
            // GH #131: classified into a TYPED outcome, so a rejection is
            // remembered as "the endpoint answered NO" (it strands the retained
            // write rather than reading as a pending convergence).
            if let Some(failure) = classify_socket_delivery_failure(err.to_string()) {
                let failure_kind = failure.as_str();
                match record_ipc_socket_ack_failure(
                    &project_root,
                    file,
                    Some(&patch_id),
                    source,
                    failure,
                ) {
                    Ok(true) => {
                        eprintln!(
                            "[write] IPC listener degraded for {} after repeated {source} receipt {failure_kind}s",
                            file.display()
                        );
                        log_write_wedge_requests_supervisor_recycle(file, source);
                    }
                    Ok(false) => {}
                    Err(e) => eprintln!(
                        "[write] WARNING: {source} converge ack-{failure_kind} record failed (non-fatal): {e}"
                    ),
                }
            }
            if try_detached_disk_write(
                effects,
                file,
                current_content,
                target,
                source,
                "send_failed",
            )? {
                return Ok(true);
            }
            refuse_unproven_editor_delivery(file, source, "send_failed", Some(&patch_id))
        }
    }
}

pub fn editor_convergence_payload(
    canonical_file: &Path,
    target: &str,
    current_content: &str,
    source: &str,
    patch_id: &str,
) -> Result<Option<serde_json::Value>> {
    let mut patches =
        agent_doc_document::component_patches::component_replace_patches(current_content, target)?;
    let frontmatter = live_prompt_drift_convergence_frontmatter(current_content, target);
    let node_patches = queue_consume_node_patches(current_content, target, source);

    if !node_patches.is_empty() {
        let node_patched_components = node_patches
            .iter()
            .filter_map(|patch| patch.get("component").and_then(|value| value.as_str()))
            .map(str::to_string)
            .collect::<HashSet<_>>();
        patches.retain(|patch| {
            patch
                .get("component")
                .and_then(|value| value.as_str())
                .is_none_or(|component| !node_patched_components.contains(component))
        });
    }

    if patches.is_empty() && node_patches.is_empty() && frontmatter.is_none() {
        return Ok(None);
    }

    let normalized_baseline =
        agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(
            current_content,
        );
    let mut payload = serde_json::json!({
        "type": agent_doc_ipc_protocol::EditorIntent::ApplyCanonical.as_str(),
        "file": canonical_file.to_string_lossy(),
        "patches": patches,
        "node_patches": node_patches,
        "unmatched": "",
        "baseline": current_content,
        "baseline_hash": agent_doc_hash::content_hash(current_content),
        "baseline_normalized_hash": agent_doc_hash::content_hash(&normalized_baseline),
        "reposition_boundary": false,
        "patch_id": patch_id,
    });
    if let Some(frontmatter) = frontmatter {
        payload["frontmatter"] = serde_json::Value::String(frontmatter);
    }
    Ok(Some(payload))
}

fn queue_consume_node_patches(
    current_content: &str,
    target: &str,
    source: &str,
) -> Vec<serde_json::Value> {
    if source != "queue_consume" {
        return Vec::new();
    }
    agent_doc_ipc_protocol::build_ipc_node_patches_json(Some(current_content), Some(target))
        .into_iter()
        .filter(|patch| patch.get("component").and_then(|value| value.as_str()) == Some("queue"))
        .collect()
}

/// The post-write barrier every write-convergence entry point runs, with a
/// retained converging projection settled under the binary-owned CLI write
/// policy when the calling command installed it (`#binaryownedcli`).
fn guard_visible_delivery_convergence_settling_cli_writes(
    effects: &dyn EditorConvergenceEffects,
    file: &Path,
    current: &str,
    target: &str,
    source: &str,
) -> Result<()> {
    match effects.guard_visible_delivery_convergence(file, source) {
        Ok(()) => Ok(()),
        Err(refusal) => retained_cli_write::settle_retained_cli_write(
            effects, file, current, target, source, refusal,
        ),
    }
}

/// `#queueeditselfsteer`: a binary-owned CLI command (`agent-doc queue …`,
/// `backlog`, `status`, …) writes the queue for the agent. Record the landed
/// write's queue rows so mid-turn steering knows them as the agent's own and
/// never delivers them back to the turn as operator steering. Only a write that
/// landed reaches this point; a deferred or refused write is never recorded.
fn record_landed_binary_owned_cli_queue_write(
    file: &Path,
    current: &str,
    target: &str,
    source: &str,
) {
    if retained_cli_write::binary_owned_cli_write_wait().is_none() {
        return;
    }
    agent_doc_snapshot_io::record_agent_queue_write_logged(
        file,
        current,
        target,
        source,
        agent_doc_ops_log_io::log_op,
    );
}

pub fn converge_document_or_disk(
    effects: &dyn EditorConvergenceEffects,
    file: &Path,
    target: &str,
    current: &str,
    source: &str,
) -> Result<()> {
    // GH #40 / `#ghrecvpolicy`: a write that creates a component follows the
    // recipient's `[receive]` policy for non-owner senders. No I/O otherwise.
    agent_doc_project_config_io::workspace_access::enforce_sender_created_components(
        file, current, target,
    )?;
    if try_editor_converge(effects, file, target, current, source)? {
        guard_visible_delivery_convergence_settling_cli_writes(
            effects, file, current, target, source,
        )?;
        record_landed_binary_owned_cli_queue_write(file, current, target, source);
        return Ok(());
    }
    anyhow::bail!(
        "{source}: refused direct disk write for {} because editor convergence did not complete",
        file.display()
    )
}

pub fn converge_or_disk_write(
    effects: &dyn EditorConvergenceEffects,
    file: &Path,
    current: &str,
    target: &str,
    source: &str,
) -> Result<()> {
    agent_doc_project_config_io::workspace_access::enforce_sender_created_components(
        file, current, target,
    )?;
    if try_editor_converge(effects, file, target, current, source)? {
        guard_visible_delivery_convergence_settling_cli_writes(
            effects, file, current, target, source,
        )?;
        record_landed_binary_owned_cli_queue_write(file, current, target, source);
        return Ok(());
    }
    anyhow::bail!(
        "{source}: refused direct disk write for {} because editor convergence did not complete",
        file.display()
    )
}

pub fn live_prompt_drift_convergence_frontmatter(
    file_content: &str,
    snapshot: &str,
) -> Option<String> {
    let file_frontmatter = agent_doc_frontmatter::frontmatter::raw_frontmatter_yaml(file_content);
    let snapshot_frontmatter = agent_doc_frontmatter::frontmatter::raw_frontmatter_yaml(snapshot)?;
    if file_frontmatter == Some(snapshot_frontmatter) {
        None
    } else {
        Some(snapshot_frontmatter.to_string())
    }
}

pub const IPC_DEWEDGE_TIMEOUT_THRESHOLD: u64 =
    agent_doc_ipc_protocol::EDITOR_TRANSPORT_DEGRADE_FAILURE_THRESHOLD;

fn editor_transport_health_for_current_session(
    project_root: &Path,
    file: &Path,
) -> Result<Option<serde_json::Value>> {
    let session_id =
        agent_doc_frontmatter_io::session::read_session_id(file).unwrap_or_else(|| "-".to_string());
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    Ok(
        agent_doc_controller_io::project_controller::load_editor_transport_health(
            project_root,
            &document_hash,
        )?
        .filter(|health| health.session_id == session_id)
        .map(|health| {
            serde_json::json!({
                "session_id": health.session_id,
                "consecutive_timeouts": health.consecutive_timeouts,
                "consecutive_rejections": health.consecutive_rejections,
                "degraded": health.degraded,
                "recycle_attempted": health.recycle_attempted,
                "last_patch_id": health.last_delivery_id.as_deref().unwrap_or("-"),
                "last_transport": health.last_transport,
                "updated_at_secs": health.updated_at_secs,
            })
        }),
    )
}

/// Compatibility alias for the timeout-only spelling.
pub fn record_ipc_socket_ack_timeout(
    project_root: &Path,
    file: &Path,
    patch_id: Option<&str>,
    transport: &str,
) -> Result<bool> {
    record_ipc_socket_ack_failure(
        project_root,
        file,
        patch_id,
        transport,
        SocketDeliveryFailure::Timeout,
    )
}

/// `#rejectioncountswedge` — record one unproven-delivery failure against the
/// editor transport health record, and report whether it crossed the wedge
/// threshold.
///
/// Every failure kind accrues on the same counter: the question the threshold
/// answers is "has a nominally-active listener refused this many consecutive
/// writes without proving delivery", and a rejection answers it at least as
/// strongly as a timeout.
///
/// GH #131: a rejection ALSO accrues `consecutive_rejections`, the durable fact
/// the retained-write ownership predicate reads. A timeout or unsupported
/// receipt resets it — only an unbroken run of explicit NO answers proves the
/// endpoint is refusing, rather than merely slow.
pub fn record_ipc_socket_ack_failure(
    project_root: &Path,
    file: &Path,
    patch_id: Option<&str>,
    transport: &str,
    failure: SocketDeliveryFailure,
) -> Result<bool> {
    agent_doc_editor_transport_health_io::record_failure(
        project_root,
        file,
        patch_id,
        transport,
        failure,
        |consecutive_failures| {
            agent_doc_supervisor::lifecycle::write_wedged_from_ipc_failures(
                consecutive_failures,
                true,
                IPC_DEWEDGE_TIMEOUT_THRESHOLD,
            )
        },
    )
}

/// `#gh131nonipc` — a socket ACK proves the endpoint is alive, not that the
/// write was delivered: the visible-write receipt that follows it can still be
/// refused (`socket_visible_write` divergence). Clearing the whole health record
/// on the ACK erased every refusal before the next one was recorded, so the run
/// could never exceed one and neither the degradation bar nor the unregister
/// threshold was reachable from that shape.
///
/// So the ACK clears the record only when no refusal run is open (the previous
/// behaviour: liveness clears timeouts). With a run open the record is kept
/// until a PROVEN delivery clears it via [`clear_ipc_socket_ack_timeouts`].
pub fn note_ipc_socket_ack(project_root: &Path, file: &Path, reason: &str) -> Result<()> {
    let prior_rejections = editor_transport_health_for_current_session(project_root, file)?
        .and_then(|value| value.get("consecutive_rejections").and_then(|v| v.as_u64()))
        .unwrap_or(0);
    if prior_rejections == 0 {
        return clear_editor_transport_health(project_root, file, reason);
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "ipc_socket_ack_kept_refusal_run file={} reason={} consecutive_rejections={} note=ack_is_liveness_not_delivery_proof (#gh131nonipc)",
            file.display(),
            reason,
            prior_rejections,
        ),
    );
    Ok(())
}

/// `#gh131nonipc` — whether this document's editor endpoint currently counts as
/// unregistered for delivery: its trailing refusal run reached
/// [`agent_doc_ipc_protocol::EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD`] and
/// the bounded probe window since the most recent recorded failure has not
/// elapsed. A missing or unreadable record is "registered" (not looked is not
/// refused).
pub fn editor_delivery_endpoint_unregistered(project_root: &Path, file: &Path) -> bool {
    agent_doc_editor_transport_health_io::endpoint_unregistered(project_root, file).unwrap_or(false)
}

fn clear_editor_transport_health(project_root: &Path, file: &Path, reason: &str) -> Result<()> {
    agent_doc_editor_transport_health_io::clear_after_proven_delivery(project_root, file, reason)
}

pub fn clear_ipc_socket_ack_timeouts(project_root: &Path, file: &Path, reason: &str) -> Result<()> {
    // A receipt from the selected PID proves recovery and clears health votes.
    clear_editor_transport_health(project_root, file, reason)
}

/// `#supselfheal` Phase 2 — read the persisted editor-IPC wedge fact for `file`
/// so the route-owned supervisor idle watch can feed `write_wedged` into
/// `supervisor_recycle_action`. Best effort: a missing/unreadable marker is
/// "not wedged".
pub fn editor_ipc_write_wedged(project_root: &Path, file: &Path) -> bool {
    editor_transport_health_for_current_session(project_root, file)
        .ok()
        .flatten()
        .and_then(|value| value.get("degraded").and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

/// `#midturn-wedge-recycle` — a latched editor-IPC wedge that has NOT yet had a
/// mid-turn recycle attempted for this episode. This is the signal the idle watch
/// feeds into `supervisor_recycle_action` as `write_wedged`: it goes false as soon
/// as [`mark_ipc_wedge_recycle_attempted`] latches the guard, so a single wedge
/// episode drives at most one auto-recycle and cannot spin. Best effort: a
/// missing/unreadable marker is "no recycle needed".
pub fn editor_ipc_write_wedge_needs_recycle(project_root: &Path, file: &Path) -> bool {
    let Some(value) = editor_transport_health_for_current_session(project_root, file)
        .ok()
        .flatten()
    else {
        return false;
    };
    let degraded = value
        .get("degraded")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let recycle_attempted = value
        .get("recycle_attempted")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    degraded && !recycle_attempted
}

/// `#midturn-wedge-recycle` — latch the once-per-episode recycle guard on the
/// dewedge marker so the fresh supervisor (post-`execve`) does not immediately
/// re-read the still-latched wedge and recycle-loop. Called right before the
/// recycle `execve`. A no-op (Ok) when there is no current-session marker.
pub fn mark_ipc_wedge_recycle_attempted(project_root: &Path, file: &Path) -> Result<()> {
    let document_hash = agent_doc_fs::document_state_hash(file)?;
    let Some(mut health) =
        agent_doc_controller_io::project_controller::load_editor_transport_health(
            project_root,
            &document_hash,
        )?
    else {
        return Ok(());
    };
    health.recycle_attempted = true;
    agent_doc_controller_io::project_controller::upsert_editor_transport_health(
        project_root,
        &health,
    )?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "ipc_wedge_recycle_attempted_latched file={} reason=midturn_wedge_recycle",
            file.display()
        ),
    );
    Ok(())
}

/// `#supselfheal` Phase 2 — log that a wedged editor-IPC write is now requesting
/// a supervisor recycle through the policy owner.
pub fn log_write_wedge_requests_supervisor_recycle(file: &Path, source: &str) {
    let request_status = if !agent_doc_supervisor_io::config::supervisor_auto_recycle_enabled(file)
    {
        "request_skipped reason=auto_recycle_disabled".to_string()
    } else if let Some(project_root) = agent_doc_project_root_io::project_root_containing(file) {
        match agent_doc_supervisor_io::recycle_request::request_recycle_for_doc(
            file,
            agent_doc_supervisor::recycle_request::RECYCLE_REQUEST_EDITOR_WRITE_WEDGE,
        ) {
            Ok(()) => format!("requested project_root={}", project_root.display()),
            Err(err) => format!(
                "request_failed project_root={} error={}",
                project_root.display(),
                format!("{err:#}").replace('\n', "\\n")
            ),
        }
    } else {
        "request_skipped reason=no_project_root".to_string()
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "write_wedged_supervisor_recycle_requested file={} source={} action=request_recycle_through_owner request_status={} reason=repeated_ack_timeout_active_listener",
            file.display(),
            source,
            request_status
        ),
    );
}

#[cfg(test)]
fn atomic_write(path: &Path, content: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod convergence_fixture_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn ipc_closeout_checkpoint_accepts_only_reliable_sync_provenance() {
        let reliable = decide_ipc_closeout_checkpoint(IpcSnapshotSource::LazilyVisibleWriteEvent);
        assert_eq!(reliable.action, WholeBufferDeliveryAction::Apply);

        for audit_source in [IpcSnapshotSource::ContentOurs, IpcSnapshotSource::FileRead] {
            let decision = decide_ipc_closeout_checkpoint(audit_source);
            assert_eq!(decision.action, WholeBufferDeliveryAction::Reject);
            assert_eq!(decision.reason, "missing_operator_text_authority");
        }
    }

    struct CrdtOnlyConvergenceEffects;

    struct RetainedCrdtConvergenceEffects;

    struct ControllerOwnedWithoutEndpointEffects {
        authority: agent_doc_crdt_relay_io::CurrentText,
    }

    struct PublishedBufferConvergenceEffects {
        content: String,
    }

    impl EditorConvergenceEffects for PublishedBufferConvergenceEffects {
        fn atomic_write(&self, file: &Path, content: &str) -> Result<()> {
            fs::write(file, content)?;
            Ok(())
        }

        fn observe_lazily_current_text(
            &self,
            _file: &Path,
            _source: &str,
        ) -> Result<Option<String>> {
            Ok(Some(self.content.clone()))
        }

        fn guard_visible_write_expected_current(
            &self,
            _file: &Path,
            _source: &str,
            _expected_current: &str,
        ) -> Result<()> {
            Ok(())
        }

        fn atomic_write_if_current(
            &self,
            file: &Path,
            content: &str,
            expected_current: &str,
            _source: &str,
        ) -> Result<()> {
            anyhow::ensure!(
                fs::read_to_string(file)? == expected_current,
                "stale test write"
            );
            fs::write(file, content)?;
            Ok(())
        }
    }

    impl EditorConvergenceEffects for CrdtOnlyConvergenceEffects {
        fn atomic_write(&self, _file: &Path, _content: &str) -> Result<()> {
            panic!("CRDT convergence must not fall through to a disk write")
        }

        fn apply_canonical_replace_if_attached(
            &self,
            _file: &Path,
            _expected_current: &str,
            content: &str,
            _source: &str,
        ) -> Result<Option<agent_doc_crdt_relay_io::CpRelayWrite>> {
            Ok(Some(agent_doc_crdt_relay_io::CpRelayWrite {
                applied: true,
                content_len: content.len(),
                content_hash: agent_doc_hash::content_hash(content),
                update_bytes: 1,
                targets: 1,
                live_editors: 1,
                delivery_converged: true,
            }))
        }

        fn guard_visible_write_expected_current(
            &self,
            _file: &Path,
            _source: &str,
            _expected_current: &str,
        ) -> Result<()> {
            panic!("CRDT convergence must not enter the legacy write path")
        }

        fn atomic_write_if_current(
            &self,
            _file: &Path,
            _content: &str,
            _expected_current: &str,
            _source: &str,
        ) -> Result<()> {
            panic!("CRDT convergence must not enter the legacy write path")
        }
    }

    impl EditorConvergenceEffects for RetainedCrdtConvergenceEffects {
        fn atomic_write(&self, _file: &Path, _content: &str) -> Result<()> {
            panic!("retained CRDT convergence must not fall through to a disk write")
        }

        fn apply_canonical_replace_if_attached(
            &self,
            _file: &Path,
            _expected_current: &str,
            content: &str,
            _source: &str,
        ) -> Result<Option<agent_doc_crdt_relay_io::CpRelayWrite>> {
            Ok(Some(agent_doc_crdt_relay_io::CpRelayWrite {
                applied: true,
                content_len: content.len(),
                content_hash: agent_doc_hash::content_hash(content),
                update_bytes: 1,
                targets: 1,
                live_editors: 1,
                delivery_converged: false,
            }))
        }

        fn guard_visible_delivery_convergence(&self, _file: &Path, _source: &str) -> Result<()> {
            anyhow::bail!("retained delivery is still awaiting its visible ACK")
        }

        fn guard_visible_write_expected_current(
            &self,
            _file: &Path,
            _source: &str,
            _expected_current: &str,
        ) -> Result<()> {
            panic!("retained CRDT convergence must not enter the legacy write path")
        }

        fn atomic_write_if_current(
            &self,
            _file: &Path,
            _content: &str,
            _expected_current: &str,
            _source: &str,
        ) -> Result<()> {
            panic!("retained CRDT convergence must not enter the legacy write path")
        }
    }

    impl EditorConvergenceEffects for ControllerOwnedWithoutEndpointEffects {
        fn atomic_write(&self, _file: &Path, _content: &str) -> Result<()> {
            panic!("controller-owned authority must not fall through to disk")
        }

        fn observe_editor_authority_for_disk_write(
            &self,
            _file: &Path,
            _source: &str,
        ) -> Result<agent_doc_crdt_relay_io::CurrentText> {
            Ok(self.authority.clone())
        }

        fn guard_visible_write_expected_current(
            &self,
            _file: &Path,
            _source: &str,
            _expected_current: &str,
        ) -> Result<()> {
            panic!("controller-owned authority must not enter the disk guard")
        }

        fn atomic_write_if_current(
            &self,
            _file: &Path,
            _content: &str,
            _expected_current: &str,
            _source: &str,
        ) -> Result<()> {
            panic!("controller-owned authority must not enter the disk write")
        }
    }

    #[test]
    fn detached_disk_write_requires_explicit_detached_authority() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("test.md");
        let current = "# Session\n\nCurrent.\n";
        let target = "# Session\n\nTarget.\n";
        fs::write(&doc, current).unwrap();

        let controller_owned_states = [
            agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica,
            agent_doc_crdt_relay_io::CurrentText::EditorSyncPending,
            agent_doc_crdt_relay_io::CurrentText::Current {
                text: current.to_string(),
                live_editors: 0,
                delivery_converged: false,
                delivery_version: 7,
                semantics: None,
                quarantined_replicas: 0,
            },
        ];
        for authority in controller_owned_states {
            let effects = ControllerOwnedWithoutEndpointEffects { authority };
            assert!(
                !try_detached_disk_write(
                    &effects,
                    &doc,
                    current,
                    target,
                    "pending_write",
                    "no_listener",
                )
                .unwrap()
            );
            assert_eq!(fs::read_to_string(&doc).unwrap(), current);
        }
    }

    #[test]
    fn attached_crdt_write_has_no_secondary_transport() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("test.md");
        let current = "# Session\n\nCurrent.\n";
        let target = "# Session\n\nCurrent.\n\n### Re: once\n\nOne mutation plane.\n";
        fs::write(&doc, current).unwrap();

        assert!(
            try_editor_converge(
                &CrdtOnlyConvergenceEffects,
                &doc,
                target,
                current,
                "test_crdt_only",
            )
            .unwrap()
        );
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("transport=crdt_relay"));
        assert!(log.contains("secondary_transport=none"));
        assert!(!log.contains("editor_convergence_attempt"));
    }

    #[test]
    fn strong_convergence_blocks_secondary_effects_until_retained_delivery_is_acked() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("test.md");
        let current = "# Session\n\nCurrent.\n";
        let target = "# Session\n\nCurrent.\n\nQueued maintenance.\n";
        fs::write(&doc, current).unwrap();

        assert!(
            try_editor_converge(
                &RetainedCrdtConvergenceEffects,
                &doc,
                target,
                current,
                "retained_raw_convergence",
            )
            .unwrap()
        );

        let error = converge_document_or_disk(
            &RetainedCrdtConvergenceEffects,
            &doc,
            target,
            current,
            "queue_maintenance",
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("retained delivery is still awaiting its visible ACK")
        );
    }

    #[test]
    fn lazily_editor_ack_recovers_content_when_relay_and_disk_are_stale() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let file = dir.path().join("test.md");
        let stale = "# Session\n\nstale projection\n";
        let candidate = "# Session\n\nstale projection\n\n### Re: recovered\n\nComplete.\n";
        let patch_id = "patch-content-bearing-ack";
        fs::write(&file, stale).unwrap();
        let canonical = file.canonicalize().unwrap();
        let document_hash = agent_doc_hash::document_id_for_path(&canonical);
        let candidate_hash = visible_write_content_hash(candidate);
        let generation = 7;
        for (event_id, fact) in [
            (
                "candidate-generation".to_string(),
                agent_doc_state_backbone::StateFact::OwnerGenerationChanged {
                    document_hash: document_hash.clone(),
                    owner: agent_doc_state_backbone::StateOwner::EditorIpcBridge,
                    generation,
                },
            ),
            (
                "candidate-applied".to_string(),
                agent_doc_state_backbone::StateFact::EditorPatchApplied {
                    document_hash: document_hash.clone(),
                    patch_id: patch_id.to_string(),
                    actor_generation: generation,
                },
            ),
            (
                "candidate-content".to_string(),
                agent_doc_state_backbone::StateFact::VisibleWriteCommitCandidateObserved {
                    document_hash: document_hash.clone(),
                    patch_id: patch_id.to_string(),
                    model_revision: generation,
                    editor_visible_hash: candidate_hash.clone(),
                    commit_candidate_hash: candidate_hash,
                    commit_candidate_content: Some(candidate.to_string()),
                    source: "editor_content_ack".to_string(),
                },
            ),
        ] {
            let event = agent_doc_state_backbone::StateEvent::new(event_id, fact);
            agent_doc_controller_io::project_controller::append_state_event_for_test(
                dir.path(),
                &event,
            )
            .unwrap();
        }

        let observed = visible_write_content_from_lazily_event(&file, patch_id)
            .unwrap()
            .expect("durable content-bearing ACK should be sufficient");
        assert_eq!(observed.0, candidate);
        assert_eq!(fs::read_to_string(&file).unwrap(), stale);
        assert_eq!(
            observed.1.commit_candidate_content.as_deref(),
            Some(candidate)
        );
    }

    #[test]
    fn already_applied_publish_upgrades_legacy_hash_only_receipt_in_lazily_state() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let file = dir.path().join("test.md");
        let baseline = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "<!-- /agent:exchange -->\n"
        );
        let candidate = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "### Re: Please reply — gpt-5\n\n",
            "Recovered once.\n",
            "<!-- /agent:exchange -->\n"
        );
        let response = "### Re: Please reply — gpt-5\n\nRecovered once.\n";
        let patch_id = "legacy-hash-only-receipt";
        fs::write(&file, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let canonical = file.canonicalize().unwrap();
        let document_hash = agent_doc_hash::document_id_for_path(&canonical);
        let candidate_hash = visible_write_content_hash(candidate);
        let generation = 11;
        for (event_id, fact) in [
            (
                "legacy-generation".to_string(),
                agent_doc_state_backbone::StateFact::OwnerGenerationChanged {
                    document_hash: document_hash.clone(),
                    owner: agent_doc_state_backbone::StateOwner::EditorIpcBridge,
                    generation,
                },
            ),
            (
                "legacy-applied".to_string(),
                agent_doc_state_backbone::StateFact::EditorPatchApplied {
                    document_hash: document_hash.clone(),
                    patch_id: patch_id.to_string(),
                    actor_generation: generation,
                },
            ),
            (
                "legacy-candidate".to_string(),
                agent_doc_state_backbone::StateFact::VisibleWriteCommitCandidateObserved {
                    document_hash,
                    patch_id: patch_id.to_string(),
                    model_revision: generation,
                    editor_visible_hash: candidate_hash.clone(),
                    commit_candidate_hash: candidate_hash,
                    commit_candidate_content: None,
                    source: "legacy_editor_ack".to_string(),
                },
            ),
        ] {
            agent_doc_controller_io::project_controller::append_state_event_for_test(
                dir.path(),
                &agent_doc_state_backbone::StateEvent::new(event_id, fact),
            )
            .unwrap();
        }
        // `#remainingwallclock`: serve the RPCs below from a warm in-process
        // actor, started after the legacy facts so it hydrates them. The first
        // RPC used to `connect_or_launch` a cold detached controller, whose
        // whole startup was charged to the 2s test-mode response deadline
        // (`timed out after 2.0s waiting for project controller response` at
        // load average 60-100). The actor's socket gets a hang-ceiling deadline.
        let _actor =
            agent_doc_controller_io::project_controller::start_state_actor_for_tests(dir.path())
                .unwrap();

        let outcome = persist_already_applied_socket_content_ours_snapshot(
            &PublishedBufferConvergenceEffects {
                content: candidate.to_string(),
            },
            AlreadyAppliedSocketSnapshotContext {
                file: &file,
                patch_id,
                editor_id: None,
                baseline: Some(baseline),
                content_ours: Some(candidate),
                normalize_prefix_lines: None,
                expected_response: response,
            },
        )
        .unwrap();

        assert_eq!(outcome, AlreadyAppliedSnapshotOutcome::Persisted);
        let upgraded = agent_doc_controller_io::project_controller::visible_write_commit_candidate_for_patch_file(
            &file,
            patch_id,
        )
        .expect("the explicit editor publication should upgrade the legacy receipt");
        let ops_log =
            fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            !ops_log.contains("controller_detached_child_launched"),
            "the warm actor must serve these RPCs, not a cold-launched controller:\n{ops_log}"
        );
        assert_eq!(
            upgraded.commit_candidate_content.as_deref(),
            Some(candidate)
        );
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&file)
                .unwrap()
                .as_deref(),
            Some(candidate)
        );
    }

    #[test]
    fn write_converge_payload_cycle_id_uses_latest_state_projection() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("test.md");
        let content = "---\nsession: test-session\n---\n\ncontent";
        fs::write(&doc, content).unwrap();

        let first =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(content),
            Some(content),
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        assert_ne!(first.cycle_id, second.cycle_id);
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(content),
            Some(content),
        )
        .unwrap();
        assert_eq!(
            write_converge_cycle_id_for_payload(&doc).as_deref(),
            Some(second.cycle_id.as_str())
        );
    }

    #[test]
    fn ipc_ack_timeouts_record_health_without_authorizing_disk() {
        let dir = TempDir::new().unwrap();
        let agent_doc_dir = dir.path().join(".agent-doc");
        fs::create_dir_all(agent_doc_dir.join("logs")).unwrap();
        let doc = dir.path().join("test.md");
        fs::write(&doc, "---\nsession: test-session\n---\n\ncontent").unwrap();

        assert!(
            !record_ipc_socket_ack_timeout(dir.path(), &doc, Some("p1"), "socket_ipc").unwrap(),
            "first timeout should only record health state"
        );
        assert!(
            record_ipc_socket_ack_timeout(dir.path(), &doc, Some("p2"), "socket_ipc").unwrap(),
            "second consecutive timeout should mark the listener degraded"
        );
        assert!(editor_ipc_write_wedged(dir.path(), &doc));

        fs::write(&doc, "---\nsession: next-session\n---\n\ncontent").unwrap();
        assert!(
            !editor_ipc_write_wedged(dir.path(), &doc),
            "a new session id must not inherit old transport health"
        );
    }

    /// `#rejectioncountswedge` — a definitive `IPC receipt rejected` must arm the
    /// wedge exactly as a timeout does.
    ///
    /// It did not: the record site classified only
    /// `is_socket_receipt_timeout_error`, so a rejecting endpoint accrued nothing,
    /// `editor_ipc_write_wedge_needs_recycle` stayed false, and the
    /// `#midturn-wedge-recycle` escape never armed — leaving the recycle deferred
    /// on `agent_doc_cycle_open` while the cycle waited on the recycle.
    #[test]
    fn ipc_receipt_rejections_arm_the_wedge_like_timeouts() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("test.md");
        fs::write(&doc, "---\nsession: reject-session\n---\n\ncontent").unwrap();

        assert!(
            !record_ipc_socket_ack_failure(
                dir.path(),
                &doc,
                Some("p1"),
                "finalize",
                SocketDeliveryFailure::Rejected
            )
            .unwrap(),
            "the first rejection only records health state"
        );
        assert!(
            record_ipc_socket_ack_failure(
                dir.path(),
                &doc,
                Some("p2"),
                "finalize",
                SocketDeliveryFailure::Rejected
            )
            .unwrap(),
            "a second consecutive rejection must mark the listener degraded"
        );
        assert!(editor_ipc_write_wedged(dir.path(), &doc));
        assert!(
            editor_ipc_write_wedge_needs_recycle(dir.path(), &doc),
            "a degraded-by-rejection listener must request the midturn recycle, \
             or the open-cycle defer becomes a circular wait"
        );
    }

    /// The classifier that chooses between them. `IPC receipt rejected` is the
    /// real message a rejecting endpoint produces; it must not fall through to
    /// "no failure worth recording".
    #[test]
    fn a_rejected_receipt_is_classified_as_a_recordable_failure() {
        let rejected = r#"IPC receipt rejected: {"type":"receipt","status":"rejected"}"#;
        assert!(
            !agent_doc_ipc_protocol::is_socket_receipt_timeout_error(rejected),
            "a rejection is not a timeout — which is why it was being dropped"
        );
        assert_eq!(
            classify_socket_delivery_failure(rejected),
            Some(SocketDeliveryFailure::Rejected)
        );
        assert!(agent_doc_ipc_protocol::is_socket_receipt_timeout_error(
            "IPC receipt timeout (2s)"
        ));
    }

    /// GH #131: a run of rejections is remembered as a REJECTION run, durable
    /// beside the degradation counter, so the ownership predicate can tell "the
    /// endpoint answered NO" from "the endpoint has not answered yet". A
    /// timeout breaks the run; a proven delivery clears it.
    #[test]
    fn a_rejection_run_is_recorded_distinctly_and_reset_by_a_timeout() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("test.md");
        fs::write(&doc, "---\nsession: reject-run\n---\n\ncontent").unwrap();

        assert!(!agent_doc_capture_io::editor_delivery_endpoint_rejected(
            &doc
        ));
        record_ipc_socket_ack_failure(
            dir.path(),
            &doc,
            Some("p1"),
            "socket_ipc",
            SocketDeliveryFailure::Rejected,
        )
        .unwrap();
        assert!(
            agent_doc_capture_io::editor_delivery_endpoint_rejected(&doc),
            "one explicit NO is already a definitive answer"
        );
        record_ipc_socket_ack_timeout(dir.path(), &doc, Some("p2"), "socket_ipc").unwrap();
        assert!(
            !agent_doc_capture_io::editor_delivery_endpoint_rejected(&doc),
            "a timeout is 'no answer', which must not keep the rejection verdict"
        );
        assert!(
            editor_ipc_write_wedged(dir.path(), &doc),
            "the rejection still counted toward degradation alongside the timeout"
        );
        record_ipc_socket_ack_failure(
            dir.path(),
            &doc,
            Some("p3"),
            "socket_ipc",
            SocketDeliveryFailure::Rejected,
        )
        .unwrap();
        assert!(agent_doc_capture_io::editor_delivery_endpoint_rejected(
            &doc
        ));
        clear_ipc_socket_ack_timeouts(dir.path(), &doc, "delivery_receipt").unwrap();
        assert!(!agent_doc_capture_io::editor_delivery_endpoint_rejected(
            &doc
        ));
    }

    fn gh131nonipc_doc(session: &str) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("test.md");
        fs::write(&doc, format!("---\nsession: {session}\n---\n\ncontent")).unwrap();
        (dir, doc)
    }

    fn gh131nonipc_health(
        project_root: &Path,
        doc: &Path,
    ) -> agent_doc_controller_io::project_controller::EditorTransportHealthRecord {
        agent_doc_controller_io::project_controller::load_editor_transport_health(
            project_root,
            &agent_doc_fs::document_state_hash(doc).unwrap(),
        )
        .unwrap()
        .expect("a transport health record")
    }

    /// `#gh131nonipc`: a refused visible-write receipt (`socket_visible_write`
    /// divergence) never reached the socket error branch, so it accrued nothing.
    /// Routed through the typed recorder it counts toward degradation AND
    /// extends the same refusal run a receipt rejection does.
    #[test]
    fn a_refused_visible_write_receipt_accrues_transport_health() {
        let (dir, doc) = gh131nonipc_doc("diverge-run");
        assert!(
            !record_ipc_socket_ack_failure(
                dir.path(),
                &doc,
                Some("p1"),
                "socket_visible_write",
                SocketDeliveryFailure::VisibleWriteDiverged,
            )
            .unwrap()
        );
        let health = gh131nonipc_health(dir.path(), &doc);
        assert_eq!(health.consecutive_timeouts, 1);
        assert_eq!(health.consecutive_rejections, 1);
        assert_eq!(health.last_transport, "socket_visible_write");
        assert!(
            agent_doc_capture_io::editor_delivery_endpoint_rejected(&doc),
            "a refused receipt is an answer, not silence"
        );
        assert!(
            record_ipc_socket_ack_failure(
                dir.path(),
                &doc,
                Some("p2"),
                "socket_visible_write",
                SocketDeliveryFailure::VisibleWriteDiverged,
            )
            .unwrap(),
            "two consecutive refused receipts must degrade the transport"
        );
        assert!(editor_ipc_write_wedge_needs_recycle(dir.path(), &doc));
    }

    /// `#gh131nonipc`: a `serialized_atomic_write` retention never touched the
    /// socket. Routed through the recorder it counts toward degradation (so it
    /// can drive the recycle) but carries the refusal run unchanged — it is no
    /// evidence either way about whether the endpoint is refusing.
    #[test]
    fn a_serialized_write_retention_accrues_failures_and_carries_the_refusal_run() {
        let (dir, doc) = gh131nonipc_doc("retain-run");
        record_ipc_socket_ack_failure(
            dir.path(),
            &doc,
            Some("hash-1"),
            "serialized_atomic_write",
            SocketDeliveryFailure::ProjectionUnconverged,
        )
        .unwrap();
        let health = gh131nonipc_health(dir.path(), &doc);
        assert_eq!(health.consecutive_timeouts, 1);
        assert_eq!(health.consecutive_rejections, 0);
        assert!(!agent_doc_capture_io::editor_delivery_endpoint_rejected(
            &doc
        ));
        assert!(
            record_ipc_socket_ack_failure(
                dir.path(),
                &doc,
                Some("hash-2"),
                "serialized_atomic_write",
                SocketDeliveryFailure::ProjectionUnconverged,
            )
            .unwrap(),
            "repeated non-socket retentions must reach degraded and arm the recycle"
        );
        assert!(editor_ipc_write_wedge_needs_recycle(dir.path(), &doc));

        record_ipc_socket_ack_failure(
            dir.path(),
            &doc,
            Some("p3"),
            "socket_ipc",
            SocketDeliveryFailure::Rejected,
        )
        .unwrap();
        record_ipc_socket_ack_failure(
            dir.path(),
            &doc,
            Some("hash-3"),
            "serialized_atomic_write",
            SocketDeliveryFailure::ProjectionUnconverged,
        )
        .unwrap();
        assert_eq!(
            gh131nonipc_health(dir.path(), &doc).consecutive_rejections,
            1,
            "a retention must neither extend nor end an open refusal run"
        );
    }

    /// `#gh131nonipc`: the endpoint becomes unregistered exactly at
    /// `EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD` consecutive refusals —
    /// any mix of receipt rejections and refused visible-write receipts — and a
    /// proven delivery resets it. A timeout breaks the run.
    #[test]
    fn an_endpoint_is_unregistered_after_n_consecutive_refusals_and_reset_on_success() {
        use agent_doc_ipc_protocol::EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD as N;
        let (dir, doc) = gh131nonipc_doc("unregister-run");
        let refusals = [
            SocketDeliveryFailure::Rejected,
            SocketDeliveryFailure::VisibleWriteDiverged,
        ];
        for i in 0..N - 1 {
            record_ipc_socket_ack_failure(
                dir.path(),
                &doc,
                Some(&format!("p{i}")),
                "socket_ipc",
                refusals[(i % 2) as usize],
            )
            .unwrap();
            assert!(
                !editor_delivery_endpoint_unregistered(dir.path(), &doc),
                "{} refusals is below the threshold {N}",
                i + 1
            );
        }
        // A non-socket retention in the middle does not break the run.
        record_ipc_socket_ack_failure(
            dir.path(),
            &doc,
            Some("hash"),
            "serialized_atomic_write",
            SocketDeliveryFailure::ProjectionUnconverged,
        )
        .unwrap();
        assert!(!editor_delivery_endpoint_unregistered(dir.path(), &doc));
        assert!(
            record_ipc_socket_ack_failure(
                dir.path(),
                &doc,
                Some("pN"),
                "socket_visible_write",
                SocketDeliveryFailure::VisibleWriteDiverged,
            )
            .unwrap()
        );
        assert!(
            editor_delivery_endpoint_unregistered(dir.path(), &doc),
            "the Nth consecutive refusal unregisters the endpoint"
        );
        assert_eq!(
            gh131nonipc_health(dir.path(), &doc).consecutive_rejections,
            N
        );

        // A socket ACK is liveness, not delivery proof: it keeps the open run.
        note_ipc_socket_ack(dir.path(), &doc, "socket_ack").unwrap();
        assert!(editor_delivery_endpoint_unregistered(dir.path(), &doc));

        // A proven delivery is the success that resets it.
        clear_ipc_socket_ack_timeouts(dir.path(), &doc, "socket_visible_write_proven").unwrap();
        assert!(!editor_delivery_endpoint_unregistered(dir.path(), &doc));
        assert!(!editor_ipc_write_wedged(dir.path(), &doc));

        // A timeout breaks the run: N-1 refusals, a timeout, one refusal is not N.
        for i in 0..N - 1 {
            record_ipc_socket_ack_failure(
                dir.path(),
                &doc,
                Some(&format!("q{i}")),
                "socket_ipc",
                SocketDeliveryFailure::Rejected,
            )
            .unwrap();
        }
        record_ipc_socket_ack_timeout(dir.path(), &doc, Some("qt"), "socket_ipc").unwrap();
        record_ipc_socket_ack_failure(
            dir.path(),
            &doc,
            Some("qr"),
            "socket_ipc",
            SocketDeliveryFailure::Rejected,
        )
        .unwrap();
        assert!(!editor_delivery_endpoint_unregistered(dir.path(), &doc));
    }

    /// `#gh131nonipc`, GH #284: the unregister verdict is bounded in time. Once
    /// the window since the last recorded failure elapses, the next observation
    /// starts a fresh episode rather than inheriting degradation and recycle
    /// votes from an idle document's prior endpoint generation.
    #[test]
    fn an_unregistered_endpoint_expires_into_a_fresh_health_episode() {
        use agent_doc_ipc_protocol::{
            EDITOR_ENDPOINT_UNREGISTER_PROBE_AFTER_SECS,
            EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD,
        };
        let (dir, doc) = gh131nonipc_doc("probe-window");
        for i in 0..EDITOR_ENDPOINT_UNREGISTER_REFUSAL_THRESHOLD {
            record_ipc_socket_ack_failure(
                dir.path(),
                &doc,
                Some(&format!("p{i}")),
                "socket_ipc",
                SocketDeliveryFailure::Rejected,
            )
            .unwrap();
        }
        assert!(editor_delivery_endpoint_unregistered(dir.path(), &doc));
        let mut health = gh131nonipc_health(dir.path(), &doc);
        let stale_at = health
            .updated_at_secs
            .saturating_sub(EDITOR_ENDPOINT_UNREGISTER_PROBE_AFTER_SECS + 1);
        health.updated_at_secs = stale_at;
        agent_doc_controller_io::project_controller::upsert_editor_transport_health(
            dir.path(),
            &health,
        )
        .unwrap();
        record_ipc_socket_ack_failure(
            dir.path(),
            &doc,
            Some("hash"),
            "serialized_atomic_write",
            SocketDeliveryFailure::ProjectionUnconverged,
        )
        .unwrap();
        let restarted = gh131nonipc_health(dir.path(), &doc);
        assert!(restarted.updated_at_secs > stale_at);
        assert_eq!(restarted.consecutive_timeouts, 1);
        assert_eq!(restarted.consecutive_rejections, 0);
        assert!(
            !editor_delivery_endpoint_unregistered(dir.path(), &doc),
            "the expired endpoint generation must no longer be unregistered"
        );
        assert!(
            !editor_ipc_write_wedged(dir.path(), &doc),
            "a fresh episode must not inherit degradation or recycle votes"
        );
    }

    /// `#gh131nonipc`: with no refusal run open, a socket ACK keeps its old
    /// meaning — liveness clears accrued timeouts.
    #[test]
    fn a_socket_ack_without_a_refusal_run_clears_timeouts() {
        let (dir, doc) = gh131nonipc_doc("ack-clear");
        record_ipc_socket_ack_timeout(dir.path(), &doc, Some("p1"), "socket_ipc").unwrap();
        record_ipc_socket_ack_timeout(dir.path(), &doc, Some("p2"), "socket_ipc").unwrap();
        assert!(editor_ipc_write_wedged(dir.path(), &doc));
        note_ipc_socket_ack(dir.path(), &doc, "socket_ack").unwrap();
        assert!(!editor_ipc_write_wedged(dir.path(), &doc));
    }

    #[test]
    fn successful_delivery_clears_transport_health_without_a_sidecar() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("test.md");
        fs::write(&doc, "---\nsession: heal-session\n---\n\ncontent").unwrap();

        record_ipc_socket_ack_timeout(dir.path(), &doc, Some("p1"), "socket_ipc").unwrap();
        record_ipc_socket_ack_timeout(dir.path(), &doc, Some("p2"), "socket_ipc").unwrap();
        assert!(editor_ipc_write_wedged(dir.path(), &doc));
        clear_ipc_socket_ack_timeouts(dir.path(), &doc, "delivery_receipt").unwrap();
        assert!(!editor_ipc_write_wedged(dir.path(), &doc));
        assert!(!dir.path().join(".agent-doc/ipc-degraded").exists());
    }

    #[test]
    fn editor_ipc_write_wedged_reads_latched_degraded_marker() {
        let dir = TempDir::new().unwrap();
        let project_root = dir.path();
        let file = project_root.join("plan.md");
        fs::write(&file, "# plan\n").unwrap();
        assert!(!editor_ipc_write_wedged(project_root, &file));
        for _ in 0..IPC_DEWEDGE_TIMEOUT_THRESHOLD {
            record_ipc_socket_ack_timeout(project_root, &file, Some("p1"), "finalize").unwrap();
        }
        assert!(
            editor_ipc_write_wedged(project_root, &file),
            "a latched degraded marker should read as a write wedge"
        );
    }

    #[test]
    fn wedge_needs_recycle_latches_once_per_episode() {
        let dir = TempDir::new().unwrap();
        let project_root = dir.path();
        let file = project_root.join("plan.md");
        fs::write(&file, "# plan\n").unwrap();

        // No marker yet → nothing to recycle.
        assert!(!editor_ipc_write_wedge_needs_recycle(project_root, &file));

        // Latch the degraded wedge.
        for _ in 0..IPC_DEWEDGE_TIMEOUT_THRESHOLD {
            record_ipc_socket_ack_timeout(project_root, &file, Some("p1"), "finalize").unwrap();
        }
        assert!(
            editor_ipc_write_wedge_needs_recycle(project_root, &file),
            "a fresh latched wedge should request a mid-turn recycle"
        );
        // After the recycle is attempted, the guard flips false so the fresh
        // supervisor cannot re-read the still-latched wedge and recycle-loop.
        mark_ipc_wedge_recycle_attempted(project_root, &file).unwrap();
        assert!(
            !editor_ipc_write_wedge_needs_recycle(project_root, &file),
            "an already-attempted recycle must not request another one"
        );
        assert!(
            editor_ipc_write_wedged(project_root, &file),
            "the underlying degrade latch is unchanged; only the recycle guard flipped"
        );

        // Further accruing timeouts must NOT reset the guard (no spin).
        record_ipc_socket_ack_timeout(project_root, &file, Some("p2"), "finalize").unwrap();
        assert!(
            !editor_ipc_write_wedge_needs_recycle(project_root, &file),
            "accruing more timeouts after a recycle attempt must not re-arm the recycle"
        );

        // A full self-heal removal starts a clean episode.
        clear_ipc_socket_ack_timeouts(project_root, &file, "test_self_heal").unwrap();
        for _ in 0..IPC_DEWEDGE_TIMEOUT_THRESHOLD {
            record_ipc_socket_ack_timeout(project_root, &file, Some("p3"), "finalize").unwrap();
        }
        assert!(
            editor_ipc_write_wedge_needs_recycle(project_root, &file),
            "a fresh wedge episode after marker removal should request a recycle again"
        );
    }
}
