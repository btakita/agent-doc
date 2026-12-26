use std::cell::Cell;
use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

use agent_doc_document::commit_normalization::normalize_committed_exchange_artifacts;
use agent_doc_document::transient_markers::{
    normalize_post_commit_re_heading_drift, normalize_transient_agent_doc_markers,
    strip_head_markers,
};
use agent_doc_document_realtime::write_policy::{
    classify_committed_historical_agent_doc_mutation, classify_safe_out_of_band_agent_doc_mutation,
    detect_reintroduced_reaped_pending_ids, is_empty_template_scaffold_snapshot,
};
use agent_doc_git::{
    agent_doc_commit_message_for_file, classify_post_commit_local_drift, commit_retry_backoff,
    has_blocking_non_exchange_component_drift,
};
use agent_doc_git_io::{
    dirs::{narrow_to_submodule, resolve_to_git_root},
    transaction::{
        CommitFencePhase, CommitTransactionError, CommitTransactionFence, recover_live_turn_index,
        stage_and_commit_exact_paths_once, stage_and_commit_exact_paths_once_with_fence,
        update_parent_submodule_pointer, update_parent_submodule_pointer_with_fence,
    },
    worktree_repair::WorktreeRepair,
};
use anyhow::{Context, Result};

mod live_turn_commit;
pub use live_turn_commit::commit_clean_document_during_live_turn;

/// Bounded durable response history considered for response-index repair.
/// This matches structural repair's evidence window without letting a damaged
/// document turn session-check into an unbounded state-ledger scan.
const RETAINED_RESPONSE_EVIDENCE_HISTORY_LIMIT: usize = 16;

#[cfg(any(test, feature = "test-support"))]
use agent_doc_crdt_relay_io::commit_barrier_verdict_for_file as test_support_commit_barrier_verdict_for_file;

thread_local! {
    static FORCE_DISK_COMMIT_RESOLUTION: Cell<bool> = const { Cell::new(false) };
    /// Set while an authoritative compaction (`agent-doc compact --commit`) is
    /// closing out. The compaction has already archived the exchange turns it is
    /// dropping and re-asserted the compacted snapshot as authoritative, so the
    /// commit must NOT refuse the compacted state as "committed historical
    /// response patchback drift" just because HEAD still carries the (archived)
    /// `### Re:` turns. Correctness is guaranteed by the compaction's own
    /// `verify_compact_head_landed` post-commit check, not by this guard.
    static AUTHORITATIVE_COMPACTION_COMMIT: Cell<bool> = const { Cell::new(false) };
    /// Set while a commit is executing INSIDE the CP controller process (the
    /// `commit_document` runtime effect). Two jobs:
    ///  1. suppress re-delegation — `commit_with_outcome` must not round-trip back
    ///     to the controller socket (it is already running there); and
    ///  2. mark the commit barrier as pre-converged — the controller's
    ///     `handle_commit_document_rpc` already flushed live editor ops into the
    ///     canonical before invoking the effect, so `commit_barrier_ready` is
    ///     satisfied and the in-process resolve reads that authoritative canonical.
    static CONTROLLER_COMMIT_IN_PROGRESS: Cell<bool> = const { Cell::new(false) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitOutcome {
    pub did_commit: bool,
    pub vcs_refresh_signaled: Option<bool>,
}

fn report_post_closeout_push(
    file: &Path,
    outcome: &agent_doc_git_io::post_closeout_push::PostCloseoutPushOutcome,
) {
    use agent_doc_git_io::post_closeout_push::PostCloseoutPushOutcome;

    let message = match outcome {
        PostCloseoutPushOutcome::Disabled => return,
        PostCloseoutPushOutcome::Pushed(target) => format!(
            "post_closeout_push status=pushed mode=ff-only remote={} ref={}",
            target.remote, target.branch_ref
        ),
        PostCloseoutPushOutcome::Skipped { reason, detail } => format!(
            "post_closeout_push status=skipped mode=ff-only reason={} detail={}",
            reason,
            detail.replace(['\n', '\r'], " ")
        ),
        PostCloseoutPushOutcome::Rejected { target, detail } => format!(
            "post_closeout_push status=rejected mode=ff-only remote={} ref={} detail={}",
            target.remote,
            target.branch_ref,
            detail.replace(['\n', '\r'], " ")
        ),
        PostCloseoutPushOutcome::Failed { phase, detail } => format!(
            "post_closeout_push status=failed mode=ff-only phase={} detail={}",
            phase,
            detail.replace(['\n', '\r'], " ")
        ),
    };
    agent_doc_ops_log_io::log_op(file, &message);
    match outcome {
        PostCloseoutPushOutcome::Pushed(target) => eprintln!(
            "[commit] pushed closeout commit to {} {} (fast-forward only)",
            target.remote, target.branch_ref
        ),
        PostCloseoutPushOutcome::Skipped { reason, detail } => eprintln!(
            "[commit] warning: post-closeout push skipped ({reason}): {detail}; committed cycle remains valid"
        ),
        PostCloseoutPushOutcome::Rejected { target, detail } => eprintln!(
            "[commit] warning: post-closeout push to {} {} was rejected: {}; committed cycle remains valid",
            target.remote, target.branch_ref, detail
        ),
        PostCloseoutPushOutcome::Failed { phase, detail } => eprintln!(
            "[commit] warning: post-closeout push failed during {phase}: {detail}; committed cycle remains valid"
        ),
        PostCloseoutPushOutcome::Disabled => {}
    }
}

/// A typed refusal to commit a retained write whose lifecycle verdict names a
/// different transition. Callers must preserve the refusal unless they own
/// that exact transition.
#[derive(Debug)]
pub struct RetainedWriteCommitRefusal {
    verdict: agent_doc_turn::write_ownership::RetainedWriteVerdict,
    message: String,
}

impl RetainedWriteCommitRefusal {
    fn new(
        verdict: agent_doc_turn::write_ownership::RetainedWriteVerdict,
        message: String,
    ) -> Self {
        Self { verdict, message }
    }

    pub const fn verdict(&self) -> agent_doc_turn::write_ownership::RetainedWriteVerdict {
        self.verdict
    }
}

impl fmt::Display for RetainedWriteCommitRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RetainedWriteCommitRefusal {}

/// Recover the policy verdict from a commit refusal without parsing its
/// operator-facing diagnostic text.
pub fn retained_write_commit_refusal_verdict(
    error: &anyhow::Error,
) -> Option<agent_doc_turn::write_ownership::RetainedWriteVerdict> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<RetainedWriteCommitRefusal>()
            .map(RetainedWriteCommitRefusal::verdict)
    })
}

fn retained_pending_commit_proof(
    current_hash: &str,
    pending_only_target_hash: Option<&str>,
    latest_converged_pending_write_hash: Option<&str>,
) -> Option<&'static str> {
    if pending_only_target_hash.is_some_and(|target| target.eq_ignore_ascii_case(current_hash)) {
        Some("pending_only_exact_target")
    } else if latest_converged_pending_write_hash
        .is_some_and(|target| target.eq_ignore_ascii_case(current_hash))
    {
        Some("converged_pending_write_exact_target")
    } else {
        None
    }
}

/// Prove that a terminal cycle's only late typed-component delta is the exact
/// answered-free-text strike its captured response owned while the cycle was
/// open. This is deliberately reconstructed from committed HEAD, not from the
/// current document: an operator edit or a recurring later prompt changes the
/// exact target and therefore cannot satisfy the proof.
#[derive(Debug, PartialEq, Eq)]
enum LateAnsweredFreeTextStrike {
    Exact(String),
    Recurring(String),
}

fn without_blank_lines_immediately_before_response(
    content: &str,
    response_body: &str,
) -> Option<String> {
    let response_heading = response_body.lines().next()?.trim();
    if response_heading.is_empty() {
        return None;
    }
    let response_heading_without_id =
        agent_doc_markdown_ast::exchange_tree::strip_response_id_from_heading(response_heading);
    let components = agent_doc_element::element::parse(content).ok()?;
    let exchange = components
        .iter()
        .find(|component| component.name == "exchange")?;
    let exchange_body = exchange.content(content);
    let lines = exchange_body.split_inclusive('\n').collect::<Vec<_>>();
    let heading_index = lines.iter().rposition(|line| {
        agent_doc_markdown_ast::exchange_tree::strip_response_id_from_heading(line.trim())
            == response_heading_without_id
    })?;
    let mut normalized = Vec::with_capacity(lines.len());
    for (index, line) in lines.into_iter().enumerate() {
        if index == heading_index {
            while normalized
                .last()
                .is_some_and(|line: &&str| line.trim().is_empty())
            {
                normalized.pop();
            }
        }
        normalized.push(line);
    }
    Some(exchange.replace_content(content, &normalized.concat()))
}

fn exact_or_response_separator_equivalent(
    expected: &str,
    current: &str,
    response_body: &str,
) -> bool {
    expected == current
        || without_blank_lines_immediately_before_response(expected, response_body).is_some_and(
            |normalized_expected| {
                without_blank_lines_immediately_before_response(current, response_body)
                    .is_some_and(|normalized_current| normalized_expected == normalized_current)
            },
        )
}

fn late_answered_free_text_strike_capture(
    file: &Path,
    committed_content: &str,
    current_content: &str,
) -> Result<Option<LateAnsweredFreeTextStrike>> {
    let _goal_presets = agent_doc_queue_io::goal_terminal_presets_guard(file, committed_content);
    let state = agent_doc_cycle_state_io::load_with_closeout_projection(file)?;
    let addressed_at = state
        .as_ref()
        .and_then(|state| state.cycle_id.strip_prefix("cycle-"))
        .and_then(|millis| millis.parse::<u128>().ok())
        .map(|millis| {
            agent_doc_turn::turn_status::format_rfc3339_utc_secs(
                (millis / 1_000).min(u64::MAX as u128) as u64,
            )
        })
        // Legacy/corrupt state must still recover deterministically. Normal
        // runtime cycles always take the stable cycle-start timestamp above.
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string());
    // `#lateftstrikewriteapplied`: Git can land the response before snapshot
    // convergence advances the durable cycle to `Committed`. The asynchronous
    // answered-free-text projection may then land while the cycle still reads
    // `WriteApplied`; the exact capture/materialization checks below remain the
    // ownership proof. Earlier phases have not established a visible response
    // write and must still fail closed.
    if state.as_ref().is_some_and(|state| {
        !matches!(
            state.phase,
            agent_doc_turn::CyclePhase::WriteApplied | agent_doc_turn::CyclePhase::Committed
        )
    }) {
        return Ok(None);
    }
    let captured = if let Some(state) = state.as_ref() {
        agent_doc_cycle_state_io::load_closeout_projection(file)?
            .and_then(|projection| projection.captured_response)
            .filter(|capture| capture.cycle_id == state.cycle_id)
            .map(|capture| (capture.capture_id, capture.response_body))
    } else {
        None
    };
    let components = agent_doc_element::element::parse(committed_content)?;
    let Some(exchange) = components
        .iter()
        .find(|component| component.name == "exchange")
    else {
        return Ok(None);
    };
    let Some(response_body) =
        agent_doc_document::write_normalization::latest_response_block_from_exchange_body(
            exchange.content(committed_content),
        )
    else {
        return Ok(None);
    };
    let capture_owned = captured.is_some();
    let capture_id = if let Some((capture_id, captured_body)) = captured {
        // A strict-template capture retains its `patch:exchange` envelope while
        // committed HEAD contains only the visible response cell. Prove that
        // this capture is the latest committed cell, then project queue
        // consumption from those visible bytes rather than from patch syntax.
        if !agent_doc_turn::response_replay::response_materialized_in_content(
            &captured_body,
            committed_content,
        ) || !agent_doc_turn::response_replay::response_materialized_in_content(
            &captured_body,
            &response_body,
        ) {
            return Ok(None);
        }
        capture_id
    } else {
        format!(
            "committed-head:{}",
            agent_doc_hash::content_hash(&response_body)
        )
    };
    if agent_doc_queue::queue_heads::active_free_text_queue_heads(committed_content).is_empty() {
        return Ok(None);
    }
    // `#claimstrike`: the late strike this recovery proves is the finalize
    // strike: a worker claim does not hold an exactly-echoed head back, and
    // (`#ftstrikeclaimedmention`) a claimed head needs that exact echo.
    let claimed_heads = agent_doc_queue_io::queue_claim::claimed_live_head_texts_for_content(
        file,
        committed_content,
    );
    let Some(projection) =
        agent_doc_queue::queue_consume::project_answered_free_text_strike_with_claims_at(
            committed_content,
            &response_body,
            // Committed HEAD is the historical fence. Reusing the pre-response
            // baseline can change queue node keys after the Exchange insertion and
            // hide the exact late strike this recovery is proving.
            None,
            &claimed_heads,
            &addressed_at,
        )?
    else {
        return Ok(None);
    };
    // Live editor reconciliation can remove only the blank separator immediately
    // before the already-committed response while applying the terminal queue
    // projection. Treat that formatting-only shape as exact, but keep every
    // nonblank exchange line and every other component byte-for-byte fenced.
    let exact_struck_target = exact_or_response_separator_equivalent(
        &projection.target_content,
        current_content,
        &response_body,
    );
    let exact_reaped_target = if exact_struck_target {
        false
    } else {
        let reaped = agent_doc_queue::queue_consume::remove_queue_nodes_by_key(
            committed_content,
            &projection.node_keys,
        )?;
        exact_or_response_separator_equivalent(&reaped, current_content, &response_body)
    };
    // `#closeoutstrandedmsg`: the `--done` projection may strike an answered
    // head plain while `#ftstrike` annotates its neighbour; that mix is still
    // exactly the binary's own strike of these nodes.
    let exact_mixed_target = !exact_struck_target
        && !exact_reaped_target
        && agent_doc_queue::queue_consume::matches_answered_strike_in_any_projection_shape(
            committed_content,
            current_content,
            &projection.node_keys,
        )?;
    if exact_struck_target || exact_reaped_target || exact_mixed_target {
        return Ok(Some(LateAnsweredFreeTextStrike::Exact(capture_id)));
    }
    let recurring = answered_free_text_head_recurs(
        committed_content,
        current_content,
        &response_body,
        capture_owned,
        &claimed_heads,
    )?;
    Ok(recurring.then_some(LateAnsweredFreeTextStrike::Recurring(capture_id)))
}

/// Prove that post-HEAD typed-component drift is exactly the binary-owned
/// reported-queue handoff status projection (`#queuehandoffstatus`, GH #316).
///
/// Pending maintenance can converge this projection through the live editor
/// after Git has already committed the response snapshot. The terminal retry
/// must commit that exact deterministic projection instead of classifying it as
/// a fresh operator status edit. Fail closed unless the same response cycle is
/// already write-applied/committed and the durable claim ledger projects HEAD
/// to the editor-authoritative document byte-for-byte.
fn late_reported_queue_status_projection(
    file: &Path,
    committed_content: &str,
    current_content: &str,
) -> Result<Option<usize>> {
    let Some(state) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? else {
        return Ok(None);
    };
    if !matches!(
        state.phase,
        agent_doc_turn::CyclePhase::WriteApplied | agent_doc_turn::CyclePhase::Committed
    ) {
        return Ok(None);
    }

    let reported_count =
        agent_doc_queue_io::active_lifecycle::reported_count(file, current_content)?;
    let Some(target) =
        agent_doc_document::status_projection::reconcile_reported_queue_status_content(
            committed_content,
            reported_count,
        )?
    else {
        return Ok(None);
    };

    Ok((target == current_content).then_some(reported_count))
}

/// Which binary-owned projections a composed late-landing proof applied.
#[derive(Debug, PartialEq, Eq)]
struct LateComposedProjection {
    parts: Vec<&'static str>,
    capture_id: Option<String>,
}

/// The `--status` text the committed cycle's own captured closeout plan carried.
fn committed_cycle_plan_status(file: &Path) -> Result<Option<String>> {
    let Some(state) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? else {
        return Ok(None);
    };
    let Some(capture) = agent_doc_cycle_state_io::load_closeout_projection(file)?
        .and_then(|projection| projection.captured_response)
        .filter(|capture| capture.cycle_id == state.cycle_id)
    else {
        return Ok(None);
    };
    Ok(capture
        .mutation_plan_json
        .as_deref()
        .and_then(|json| {
            serde_json::from_str::<agent_doc_write_command_io::CapturedCloseoutMutationPlan>(json)
                .ok()
        })
        .and_then(|plan| plan.status))
}

/// Prove that post-HEAD drift is exactly a COMPOSITION of the committed cycle's
/// own late-landing projections (`#runchildresumesowner`).
///
/// The single-projection proofs above each demand that the whole document
/// equal HEAD plus that one projection. On 2026-10-20 a skill closeout's commit
/// landed before its retained tracked-work half: the captured plan's `--status`
/// and the `#ftstrike` answered-head strikes both converged through the live
/// editor seconds after Git committed the response. Neither proof alone matched
/// the document, so the terminal retry refused the binary's OWN projections as
/// an unanswered operator edit, and the live coordinator that obeyed the
/// remedy launched a headless child resuming itself.
///
/// Every candidate here is a deterministic projection the committed cycle owns:
/// the captured plan's status (`update_status_content`, the same projection the
/// closeout replays), the claim ledger's reported-handoff count, and the
/// capture-scoped answered-free-text strike. The proof still demands
/// byte-for-byte equality with the editor-authoritative document, so any
/// operator byte outside those projections keeps the strict refusal.
fn late_composed_binary_owned_projection(
    file: &Path,
    committed_content: &str,
    current_content: &str,
) -> Result<Option<LateComposedProjection>> {
    let Some(state) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? else {
        return Ok(None);
    };
    if !matches!(
        state.phase,
        agent_doc_turn::CyclePhase::WriteApplied | agent_doc_turn::CyclePhase::Committed
    ) {
        return Ok(None);
    }
    let reported_count =
        agent_doc_queue_io::active_lifecycle::reported_count(file, current_content)?;
    let mut bases: Vec<(String, Vec<&'static str>)> = Vec::new();
    if let Some(status) = committed_cycle_plan_status(file)?
        && let Ok(with_status) =
            agent_doc_document::status_projection::update_status_content(committed_content, &status)
        && with_status != committed_content
    {
        if let Some(with_count) =
            agent_doc_document::status_projection::reconcile_reported_queue_status_content(
                &with_status,
                reported_count,
            )?
        {
            bases.push((with_count, vec!["plan_status", "reported_queue_status"]));
        }
        bases.push((with_status, vec!["plan_status"]));
    }
    if let Some(with_count) =
        agent_doc_document::status_projection::reconcile_reported_queue_status_content(
            committed_content,
            reported_count,
        )?
    {
        bases.push((with_count, vec!["reported_queue_status"]));
    }
    // The active component is another deterministic binary-owned
    // projection. Compose it with every status/handoff candidate as well as
    // HEAD itself so a late maintenance pass cannot be mistaken for an
    // operator status edit.
    let active_item_bases = std::iter::once((committed_content.to_string(), Vec::new()))
        .chain(bases.clone())
        .collect::<Vec<_>>();
    for (base, mut parts) in active_item_bases {
        if let Some(with_active_items) =
            agent_doc_work_projection::reconcile_managed_active_items_for(file, &base)?
        {
            parts.push("active_component");
            bases.push((with_active_items, parts));
        }
    }
    for (base, parts) in bases {
        if base == current_content {
            return Ok(Some(LateComposedProjection {
                parts,
                capture_id: None,
            }));
        }
        if let Some(LateAnsweredFreeTextStrike::Exact(capture_id)) =
            late_answered_free_text_strike_capture(file, &base, current_content)?
        {
            let mut parts = parts;
            parts.push("answered_free_text_strike");
            return Ok(Some(LateComposedProjection {
                parts,
                capture_id: Some(capture_id),
            }));
        }
    }
    Ok(None)
}

/// `#synthcommitstrike`: whether the current document carries an answered
/// free-text head as a prompt typed again, rather than as unstruck residue.
///
/// Recurrence is only provable when a capture owned by the committed cycle
/// proves its strike was projected (`capture_owned`). A closeout that committed
/// under a synthetic cycle has no owning capture (the `committed-head:` id), so
/// HEAD never received the strike and a live answered head is residue. Refusing
/// it as "recurring" (agent-doc-bugs.md 2026-09-29 18:34:11) blocked the commit
/// before preflight's residue strike could clear it.
fn answered_free_text_head_recurs(
    committed_content: &str,
    current_content: &str,
    response_body: &str,
    capture_owned: bool,
    claimed_heads: &[String],
) -> Result<bool> {
    if !capture_owned || current_content == committed_content {
        return Ok(false);
    }
    Ok(
        !agent_doc_queue::queue_consume::answered_free_text_head_node_keys_with_claims(
            current_content,
            response_body,
            Some(committed_content),
            claimed_heads,
        )?
        .is_empty(),
    )
}

#[derive(Debug, PartialEq, Eq)]
enum OwnedComponentCommitRebase {
    Rebased {
        candidate: String,
        owned_component_names: BTreeSet<String>,
    },
    WholeDocumentFallback {
        reason: &'static str,
    },
}

/// Plan a per-component commit from exact retained expected→target
/// transitions. The current authority cut supplies every unowned byte.
///
/// Legacy intents and malformed transitions retain the pre-experiment
/// whole-document behavior. A proven ownership set whose target has not
/// reached current authority is an error: commit must not outrun delivery.
fn plan_owned_component_commit_rebase<'a>(
    agent_target: &str,
    operator_current: &str,
    transitions: impl IntoIterator<Item = (Option<&'a str>, &'a str)>,
) -> Result<OwnedComponentCommitRebase> {
    let mut owned_component_names = BTreeSet::new();
    for (expected_content, target_content) in transitions {
        let Some(expected_content) = expected_content else {
            return Ok(OwnedComponentCommitRebase::WholeDocumentFallback {
                reason: "legacy_intent_missing_expected_content",
            });
        };
        let changed = match agent_doc_document::authority_hashes::changed_component_names(
            expected_content,
            target_content,
        ) {
            Ok(changed) => changed,
            Err(_) => {
                return Ok(OwnedComponentCommitRebase::WholeDocumentFallback {
                    reason: "transition_parse_failed",
                });
            }
        };
        owned_component_names.extend(changed);
    }

    // No write is not ownership of the current document. In particular, a
    // failed harness launch leaves only the operator's unanswered prompt.
    if owned_component_names.is_empty() {
        return Ok(OwnedComponentCommitRebase::WholeDocumentFallback {
            reason: "no_owned_component_changes",
        });
    }
    if !owned_component_names.contains("exchange")
        && agent_doc_document::authority_hashes::changed_component_names(
            agent_target,
            operator_current,
        )?
        .contains("exchange")
    {
        // Let the normal unanswered-prompt guard decide whether exchange drift
        // can be absorbed. A queue-only write cannot bypass that guard.
        return Ok(OwnedComponentCommitRebase::WholeDocumentFallback {
            reason: "unowned_exchange_drift",
        });
    }

    let candidate = agent_doc_document::authority_hashes::rebase_owned_component_commit_candidate(
        agent_target,
        operator_current,
        &owned_component_names,
    )
    .context("refusing per-component commit before owned target delivery")?;
    Ok(OwnedComponentCommitRebase::Rebased {
        candidate,
        owned_component_names,
    })
}

const OWNED_DELIVERY_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
const OWNED_DELIVERY_SLICE: std::time::Duration = std::time::Duration::from_secs(2);

fn owned_target_undelivered(err: &anyhow::Error) -> bool {
    format!("{err:#}").contains("have not reached the current document authority")
}

/// Rebase the snapshot onto the operator cut, waiting (bounded) for a retained
/// write's owned components to reach the authority first (`#owneddeliverydefer`).
///
/// The per-component commit correctly refuses to outrun delivery, but a pending
/// delivery surfaced to the agent as a hard `write` failure (fpe.md, 2026-09-30:
/// `owned component(s) have not reached the current document authority: review`)
/// although the retained write committed itself moments later, once the stale
/// supervisor recycled. The closeout is the owner of that commit, so it waits
/// for the delivery like the tracked-work and queue-write closeouts do
/// (`#retaineddeferwedge`, `#qconsumedeferwedge`), then re-reads the authority
/// and retries. An unproven delivery keeps the original refusal. A commit
/// running inside the controller never waits: asking the controller for its own
/// convergence from there could deadlock.
///
/// Returns the rebased snapshot (if any) and the authority cut it was built on.
fn rebase_snapshot_awaiting_owned_delivery(
    file: &Path,
    snapshot: &str,
    initial_current: String,
) -> Result<(Option<String>, String)> {
    let may_wait = !controller_commit_in_progress();
    retry_rebase_until_owned_delivery(
        initial_current,
        OWNED_DELIVERY_WAIT,
        may_wait,
        |current| rebase_snapshot_onto_operator_current_if_enabled(file, snapshot, current),
        |slice| {
            if let Err(wait_err) =
                agent_doc_controller_io::project_controller::await_delivery_convergence_for_file(
                    file, slice,
                )
            {
                eprintln!(
                    "[commit] warning: could not await owned delivery for {}: {wait_err:#}",
                    file.display()
                );
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        },
        || commit_current_document_content(file, "commit_owned_delivery_retry"),
        |event| agent_doc_ops_log_io::log_op(file, &format!("{event} file={}", file.display())),
    )
}

/// The I/O-free core of [`rebase_snapshot_awaiting_owned_delivery`].
fn retry_rebase_until_owned_delivery(
    initial_current: String,
    budget: std::time::Duration,
    may_wait: bool,
    mut rebase: impl FnMut(&str) -> Result<Option<String>>,
    mut wait: impl FnMut(std::time::Duration),
    mut reread: impl FnMut() -> Result<String>,
    log: impl FnMut(String),
) -> Result<(Option<String>, String)> {
    let started = std::time::Instant::now();
    let deadline = started + budget;
    let current = std::cell::RefCell::new(initial_current);
    let log = std::cell::RefCell::new(log);
    // `#implementlazilyowned` (plan step 8): each rebase is one Lazily-claimed
    // attempt. An owned target that has not reached the authority yet is
    // `Retryable`; the bounded wait and the re-read run between attempts and
    // never decide whether to retry. Any other refusal, or the exhausted wait,
    // is returned unchanged.
    let drive = agent_doc_effect_cas::drive_effect_epochs(
        "owned-delivery-commit-rebase",
        "owned-target-undelivered",
        u32::MAX,
        &mut |_| {
            let err = match rebase(&current.borrow()) {
                Ok(rebased) => {
                    return Ok(agent_doc_effect_cas::EpochStep::Applied {
                        receipt: rebased,
                        authority: "owned-target-delivered".to_string(),
                    });
                }
                Err(err) => err,
            };
            if !owned_target_undelivered(&err) {
                return Err(err);
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if !may_wait || remaining.is_zero() {
                (log.borrow_mut())(format!(
                    "owned_delivery_wait_exhausted waited_ms={} may_wait={may_wait}",
                    started.elapsed().as_millis()
                ));
                return Err(err);
            }
            Ok(agent_doc_effect_cas::EpochStep::Retryable(remaining))
        },
        &mut |_, remaining| {
            wait((*remaining).min(OWNED_DELIVERY_SLICE));
            *current.borrow_mut() = reread()?;
            (log.borrow_mut())(format!(
                "owned_delivery_retry waited_ms={}",
                started.elapsed().as_millis()
            ));
            Ok(agent_doc_effect_cas::Pace::Continue)
        },
    )?;
    match drive {
        agent_doc_effect_cas::EpochDrive::Applied(rebased) => Ok((rebased, current.into_inner())),
        agent_doc_effect_cas::EpochDrive::Exhausted { attempts, .. }
        | agent_doc_effect_cas::EpochDrive::Stopped {
            attempt: attempts, ..
        } => anyhow::bail!("owned delivery commit rebase stopped after {attempts} attempt(s)"),
    }
}

fn rebase_snapshot_onto_operator_current_if_enabled(
    file: &Path,
    agent_target: &str,
    operator_current: &str,
) -> Result<Option<String>> {
    if agent_target == operator_current
        || !agent_doc_session_check_io::guard_modes::resolve_per_component_convergence(file)?
    {
        return Ok(None);
    }
    let journal = agent_doc_document_realtime_io::pending_document_write_journal(file);
    match plan_owned_component_commit_rebase(
        agent_target,
        operator_current,
        journal.iter().map(|intent| {
            (
                intent.expected_content.as_deref(),
                intent.target_content.as_str(),
            )
        }),
    )? {
        OwnedComponentCommitRebase::Rebased {
            candidate,
            owned_component_names,
        } => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "per_component_commit_rebase file={} owned={} old_snap_hash={} rebased_hash={}",
                    file.display(),
                    owned_component_names
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(","),
                    agent_doc_hash::content_hash(agent_target),
                    agent_doc_hash::content_hash(&candidate),
                ),
            );
            Ok(Some(candidate))
        }
        OwnedComponentCommitRebase::WholeDocumentFallback { reason } => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "per_component_commit_fallback file={} reason={reason}",
                    file.display()
                ),
            );
            Ok(None)
        }
    }
}

fn binary_owned_commit_side_effects(file: &Path, content: &str) -> Result<Vec<PathBuf>> {
    let mut paths = agent_doc_archive_io::response_archive_commit_paths(file)?;
    let Some(archive) =
        agent_doc_element_backlog_io::done_archive::configured_external_done_archive(
            file, content,
        )?
    else {
        return Ok(paths);
    };
    let worktree = match std::fs::read_to_string(&archive) {
        Ok(content) => Some(content),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "failed to read binary-owned done archive {}",
                    archive.display()
                )
            });
        }
    };
    let head = agent_doc_git_io::revision::show_head(&archive)?;
    if worktree != head {
        paths.push(archive);
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

pub struct CommitCoordinatorPorts<
    'a,
    PreStageRepair,
    CommitResultReporting,
    CaptureMaterializationGuard,
    GuardMarkerCleanup,
    LiveBufferGuard,
    BoundaryReposition,
    BoundaryInvariant,
    TransientCleanup,
    PostCommitCleanup,
    QueueConsumeWrite,
    WriteConvergence,
> {
    pub pre_stage_repair: &'a PreStageRepair,
    pub commit_result_reporting: &'a CommitResultReporting,
    pub capture_materialization_guard: &'a CaptureMaterializationGuard,
    pub guard_marker_cleanup: &'a GuardMarkerCleanup,
    pub live_buffer_guard: &'a LiveBufferGuard,
    pub boundary_reposition: &'a BoundaryReposition,
    pub boundary_invariant: &'a BoundaryInvariant,
    pub transient_cleanup: &'a TransientCleanup,
    pub post_commit_cleanup: &'a PostCommitCleanup,
    pub queue_consume_write: &'a QueueConsumeWrite,
    pub write_convergence: &'a WriteConvergence,
    pub closeout_owner_fence:
        Option<&'a agent_doc_controller_io::project_controller::CloseoutOwnerCapability>,
}

struct RuntimeCommitPreStageRepairEffects;

static COMMIT_PRE_STAGE_REPAIR_EFFECTS: RuntimeCommitPreStageRepairEffects =
    RuntimeCommitPreStageRepairEffects;

struct RuntimeCommitResultReportingEffects;

static COMMIT_RESULT_REPORTING_EFFECTS: RuntimeCommitResultReportingEffects =
    RuntimeCommitResultReportingEffects;

struct RuntimeCaptureMaterializationGuardEffects;

static CAPTURE_MATERIALIZATION_GUARD_EFFECTS: RuntimeCaptureMaterializationGuardEffects =
    RuntimeCaptureMaterializationGuardEffects;

struct RuntimeGuardMarkerCleanupEffects;

static GUARD_MARKER_CLEANUP_EFFECTS: RuntimeGuardMarkerCleanupEffects =
    RuntimeGuardMarkerCleanupEffects;

struct RuntimeLiveBufferGuardEffects;

static LIVE_BUFFER_GUARD_EFFECTS: RuntimeLiveBufferGuardEffects = RuntimeLiveBufferGuardEffects;

#[doc(hidden)]
pub struct RuntimeBoundaryRepositionEffects;

#[doc(hidden)]
pub static BOUNDARY_REPOSITION_EFFECTS: RuntimeBoundaryRepositionEffects =
    RuntimeBoundaryRepositionEffects;

struct RuntimeBoundaryInvariantEffects;

static BOUNDARY_INVARIANT_EFFECTS: RuntimeBoundaryInvariantEffects =
    RuntimeBoundaryInvariantEffects;

struct RuntimeTransientCleanupEffects;

static TRANSIENT_CLEANUP_EFFECTS: RuntimeTransientCleanupEffects = RuntimeTransientCleanupEffects;

#[doc(hidden)]
pub struct RuntimePostCommitCleanupEffects<'a> {
    closeout_owner_fence:
        Option<&'a agent_doc_controller_io::project_controller::CloseoutOwnerCapability>,
}
pub struct RuntimeForceDiskPipelineFrontmatterEffects;

pub static FORCE_DISK_PIPELINE_FRONTMATTER_EFFECTS: RuntimeForceDiskPipelineFrontmatterEffects =
    RuntimeForceDiskPipelineFrontmatterEffects;

fn maybe_pause_ref_landed_before_terminal_promotion(file: &Path) -> Result<()> {
    if !std::env::var("AGENT_DOC_TEST_CLOSEOUT_REF_LANDED_BARRIER_FILE")
        .ok()
        .is_some_and(|target| Path::new(&target) == file)
    {
        return Ok(());
    }
    if let Ok(ready) = std::env::var("AGENT_DOC_TEST_CLOSEOUT_REF_LANDED_BARRIER_READY") {
        std::fs::write(ready, b"ready")?;
    }
    if let Ok(release) = std::env::var("AGENT_DOC_TEST_CLOSEOUT_REF_LANDED_BARRIER_RELEASE") {
        let started = std::time::Instant::now();
        while !Path::new(&release).exists() {
            anyhow::ensure!(
                started.elapsed() < std::time::Duration::from_secs(30),
                "timed out waiting for ref-landed closeout promotion barrier release",
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    Ok(())
}

fn maybe_pause_ignored_path_before_terminal_promotion(file: &Path) -> Result<()> {
    if !std::env::var("AGENT_DOC_TEST_CLOSEOUT_IGNORED_PATH_BARRIER_FILE")
        .ok()
        .is_some_and(|target| Path::new(&target) == file)
    {
        return Ok(());
    }
    if let Ok(ready) = std::env::var("AGENT_DOC_TEST_CLOSEOUT_IGNORED_PATH_BARRIER_READY") {
        std::fs::write(ready, b"ready")?;
    }
    if let Ok(release) = std::env::var("AGENT_DOC_TEST_CLOSEOUT_IGNORED_PATH_BARRIER_RELEASE") {
        let started = std::time::Instant::now();
        while !Path::new(&release).exists() {
            anyhow::ensure!(
                started.elapsed() < std::time::Duration::from_secs(30),
                "timed out waiting for ignored-path closeout barrier release",
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    Ok(())
}

#[doc(hidden)]
pub static POST_COMMIT_CLEANUP_EFFECTS: RuntimePostCommitCleanupEffects<'static> =
    RuntimePostCommitCleanupEffects {
        closeout_owner_fence: None,
    };

struct RuntimeCommitTransactionFence<'a> {
    capability: &'a agent_doc_controller_io::project_controller::CloseoutOwnerCapability,
}

impl CommitTransactionFence for RuntimeCommitTransactionFence<'_> {
    fn ensure(&self, target: &Path, phase: CommitFencePhase) -> Result<()> {
        if phase == CommitFencePhase::BeforeParentRefUpdate {
            return self
                .capability
                .ensure_parent_submodule_transaction_boundary(target);
        }
        self.capability
            .ensure_git_transaction_boundary(target, phase == CommitFencePhase::BeforeRefUpdate)
    }

    fn ref_updated(&self, target: &Path) {
        self.capability.record_commit_ref_updated(target);
    }
}

macro_rules! repair_worktree_by_compared_write {
    ($($effects:ty),+) => {$(
        impl agent_doc_git_io::worktree_repair::WorktreeRepairEffects for $effects {
            fn repair_worktree(
                &self,
                file: &Path,
                operation: &str,
                derive: &mut dyn FnMut(&str) -> Result<Option<String>>,
            ) -> Result<WorktreeRepair> {
                repair_commit_worktree(file, operation, derive)
            }
        }
    )+};
}

repair_worktree_by_compared_write!(
    RuntimeCommitPreStageRepairEffects,
    RuntimeBoundaryRepositionEffects,
    RuntimeTransientCleanupEffects
);

impl agent_doc_git_io::pre_stage_repair::CommitPreStageRepairEffects
    for RuntimeCommitPreStageRepairEffects
{
    fn save_snapshot(&self, file: &Path, content: &str) -> Result<()> {
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            content,
            agent_doc_ops_log_io::log_op,
        )
    }

    fn log_op(&self, file: &Path, message: &str) {
        agent_doc_ops_log_io::log_op(file, message);
    }
}

trait CommitRecapEffects: agent_doc_git_io::pre_stage_repair::CommitPreStageRepairEffects {
    fn write_recap(&self, file: &Path, expected: &str, target: &str) -> Result<()>;
    fn read_after_recap(&self, file: &Path) -> Result<String>;
}

impl CommitRecapEffects for RuntimeCommitPreStageRepairEffects {
    fn write_recap(&self, file: &Path, expected: &str, target: &str) -> Result<()> {
        if force_disk_commit_resolution_enabled() {
            return commit_compared_write(file, expected, target, COMMIT_SETTLE_RECAP_SOURCE);
        }
        #[cfg(test)]
        repair_race_tests::run_concurrent_writer(COMMIT_SETTLE_RECAP_SOURCE, file);
        agent_doc_document_realtime_io::atomic_write_rebased_through_authority(
            file,
            expected,
            target,
            COMMIT_SETTLE_RECAP_SOURCE,
        )
    }

    fn read_after_recap(&self, file: &Path) -> Result<String> {
        commit_current_document_content(file, COMMIT_SETTLE_RECAP_SOURCE)
    }
}

/// `#recappair`: a turn that has published its recap and not yet committed shows
/// that recap beside the previous turn. Committing is what completes the turn,
/// so the snapshot and the worktree both drop the previous recap before staging.
/// A current section that is still only turn status restores the previous recap.
fn settle_in_progress_recap_for_commit(
    file: &Path,
    snapshot_content: &mut Option<String>,
    file_content: &mut String,
) -> Result<()> {
    let mut lost = false;
    agent_doc_element_backlog_io::backlog_cmd::rederive_on_lost_write(
        file,
        COMMIT_SETTLE_RECAP_SOURCE,
        || {
            if std::mem::replace(&mut lost, true) {
                agent_doc_document_realtime_io::invalidate_current_document_projection(file);
                *file_content = commit_current_document_content(file, COMMIT_SETTLE_RECAP_SOURCE)?;
                adopt_pending_completion_cells_from_disk(
                    file,
                    file_content,
                    COMMIT_SETTLE_RECAP_SOURCE,
                );
            }
            settle_in_progress_recap_for_commit_with(
                &COMMIT_PRE_STAGE_REPAIR_EFFECTS,
                &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
                recap_settle_retained_wait(
                    agent_doc_write_converge_io::retained_cli_write::configured_retained_cli_write_wait(),
                    agent_doc_debounce::admission_deadline::remaining(),
                ),
                file,
                snapshot_content,
                file_content,
            )
        },
    )
}

/// The longest a preflight admission waits for a retained recap-settle write
/// to converge before handing the commit on.
///
/// Dogfood key preflightlag (`#q-e9483473162d`): preflight's
/// `commit_previous_cycle` waited on the CLI bound (30s) for the editor to
/// deliver the recap-settle write. The write is already durable once retained;
/// waiting only decides whether this preflight or the next commit owner (the
/// turn's closeout, or the next preflight) seals the previous cycle. On live
/// `sdk-dev.md` the wait ran 4s and still ended `deferred` while the operator
/// typed. Inside an admission the wait is therefore one short slice.
pub const PREFLIGHT_RECAP_SETTLE_RETAINED_WAIT: std::time::Duration =
    std::time::Duration::from_secs(1);

/// The retained-write wait for the recap-settle write: `configured` outside a
/// preflight admission, else at most [`PREFLIGHT_RECAP_SETTLE_RETAINED_WAIT`]
/// and never past the admission deadline (`admission_remaining`).
fn recap_settle_retained_wait(
    configured: std::time::Duration,
    admission_remaining: Option<std::time::Duration>,
) -> std::time::Duration {
    match admission_remaining {
        None => configured,
        Some(left) => configured
            .min(PREFLIGHT_RECAP_SETTLE_RETAINED_WAIT)
            .min(left),
    }
}

/// The source label a retained recap-settle write reports.
const COMMIT_SETTLE_RECAP_SOURCE: &str = "commit_settle_recap";

/// [`settle_in_progress_recap_for_commit`] with its effects injected.
///
/// `#respondfalsefail`: the worktree write goes through the editor authority.
/// When a live replica has not acknowledged it yet, the authority retains it
/// and refuses with the narrow `retained=delivery_projection_pending` deferral
/// even though the write is durable. That refusal used to fail the whole
/// closeout (`failed to drop the previous turn recap before commit`) after the
/// response had already landed, so `respond` exited 1 and a coordinator that
/// trusted the exit code re-sent the response. The retention is now settled on
/// the delivery-convergence edge: converged with the settled recap visible →
/// the commit continues; still retained when the bound expires → the typed
/// retained-write deferral (exit 75), never a failure. Every other refusal
/// still fails, with the original context.
fn settle_in_progress_recap_for_commit_with(
    effects: &dyn CommitRecapEffects,
    convergence: &dyn agent_doc_write_converge_io::EditorConvergenceEffects,
    retained_wait: std::time::Duration,
    file: &Path,
    snapshot_content: &mut Option<String>,
    file_content: &mut String,
) -> Result<()> {
    let settled_file = agent_doc_element::recap::settle_recap_in_document(file_content)?;
    if settled_file != *file_content {
        // The target changes only the recap on this exact cut. A disk read
        // inside the writer could see newer queue edits and misattribute
        // their absence from the target to the recap write.
        if let Err(refusal) = effects.write_recap(file, file_content, &settled_file) {
            let deferred = agent_doc_turn::write_ownership::is_retained_delivery_projection_pending(
                &format!("{refusal:#}"),
            );
            agent_doc_write_converge_io::retained_cli_write::settle_retained_write_within(
                convergence,
                file,
                file_content,
                &settled_file,
                COMMIT_SETTLE_RECAP_SOURCE,
                retained_wait,
                refusal,
            )
            .map_err(|error| {
                if deferred {
                    error
                } else {
                    error.context(format!(
                        "failed to drop the previous turn recap before commit for {}",
                        file.display()
                    ))
                }
            })?;
        }
        let current = effects.read_after_recap(file)?;
        anyhow::ensure!(
            agent_doc_write_converge_io::retained_cli_write::retained_write_landed(
                file_content,
                &settled_file,
                &current,
            ),
            "settled recap no longer matches the current document for {} before staging",
            file.display()
        );
        effects.log_op(
            file,
            &format!(
                "commit_settled_in_progress_recap file={} target=worktree (#recappair)",
                file.display()
            ),
        );
        *file_content = current;
    }
    if let Some(snapshot) = snapshot_content.as_deref() {
        let settled_snapshot = agent_doc_element::recap::settle_recap_in_document(snapshot)?;
        if settled_snapshot != snapshot {
            effects.save_snapshot(file, &settled_snapshot)?;
            effects.log_op(
                file,
                &format!(
                    "commit_settled_in_progress_recap file={} target=snapshot (#recappair)",
                    file.display()
                ),
            );
            *snapshot_content = Some(settled_snapshot);
        }
    }
    Ok(())
}

impl agent_doc_git_io::commit_result_reporting::CommitResultReportingEffects
    for RuntimeCommitResultReportingEffects
{
    fn log_op(&self, file: &Path, message: &str) {
        agent_doc_ops_log_io::log_op(file, message);
    }
}

impl agent_doc_git_io::capture_materialization_guard::CaptureMaterializationGuardEffects
    for RuntimeCaptureMaterializationGuardEffects
{
    fn load_active_capture(
        &self,
        file: &Path,
    ) -> Result<Option<agent_doc_git_io::capture_materialization_guard::ActiveCaptureMaterialization>>
    {
        if let Some(capture) = projected_active_capture_materialization(file)? {
            return Ok(Some(capture));
        }
        Ok(agent_doc_capture_io::load_active(file)?.map(|capture| {
            let response_body =
                agent_doc_turn::response_replay::retained_response_materialization_body(
                    &capture.response_body,
                    capture.intent_body.as_deref(),
                )
                .to_string();
            agent_doc_git_io::capture_materialization_guard::ActiveCaptureMaterialization {
                capture_id: capture.capture_id,
                response_sha256: capture.response_sha256,
                response_body,
                terminal: matches!(
                    capture.state,
                    agent_doc_workflow::capture::CaptureState::Committed
                        | agent_doc_workflow::capture::CaptureState::Discarded
                ),
            }
        }))
    }

    fn retained_write_ownership(
        &self,
        file: &Path,
    ) -> agent_doc_turn::write_ownership::RetainedWriteOwnership {
        agent_doc_document_realtime_io::observed_retained_write_ownership(file)
    }

    fn response_materialized_in_referenced_compact_archive(
        &self,
        file: &Path,
        response_body: &str,
        commit_surface: &str,
    ) -> bool {
        agent_doc_archive_io::read_head_compact_archives(file, commit_surface)
            .into_iter()
            .any(|archive| {
                agent_doc_turn::response_replay::response_materialized_in_content(
                    response_body,
                    &archive,
                )
            })
    }

    fn log_op(&self, file: &Path, message: &str) {
        agent_doc_ops_log_io::log_op(file, message);
    }

    fn log_missing_capture_guard(&self, file: &Path) {
        agent_doc_flow_io::closeout::log_closeout_guard_event(
            file,
            agent_doc_flow::types::FlowStage::TerminalGuard,
            agent_doc_flow::types::FlowOutcome::FailedClosed,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::AlreadyCommitted,
        );
    }
}

fn projected_active_capture_materialization(
    file: &Path,
) -> Result<Option<agent_doc_git_io::capture_materialization_guard::ActiveCaptureMaterialization>> {
    let Some(state) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? else {
        return Ok(None);
    };
    let Some(capture_id) = state.capture_id.as_deref() else {
        return Ok(None);
    };
    let Some(projected) =
        agent_doc_cycle_state_io::load_projected_captured_response(file, capture_id)?
    else {
        return Ok(None);
    };
    if state.cycle_id != projected.cycle_id
        || state.response_sha256.as_deref() != Some(projected.response_sha256.as_str())
    {
        return Ok(None);
    }
    Ok(Some(
        agent_doc_git_io::capture_materialization_guard::ActiveCaptureMaterialization {
            capture_id: projected.capture_id,
            response_sha256: projected.response_sha256,
            response_body: agent_doc_turn::response_replay::retained_response_materialization_body(
                &projected.response_body,
                projected.intent_body.as_deref(),
            )
            .to_string(),
            terminal: !state.is_open(),
        },
    ))
}

impl agent_doc_git_io::guard_marker_cleanup::GuardMarkerCleanupEffects
    for RuntimeGuardMarkerCleanupEffects
{
    fn load_snapshot(&self, file: &Path) -> Result<Option<String>> {
        agent_doc_snapshot_io::load_document_baseline(file)
    }

    fn save_snapshot(&self, file: &Path, content: &str) -> Result<()> {
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            content,
            agent_doc_ops_log_io::log_op,
        )
    }

    fn read_to_string(&self, file: &Path) -> Result<String> {
        commit_current_document_content(file, "guard_marker_cleanup")
    }

    fn converge_or_disk_write(
        &self,
        file: &Path,
        current_content: &str,
        target_content: &str,
        reason: &str,
    ) -> Result<()> {
        if force_disk_commit_resolution_enabled() {
            return commit_compared_write(file, current_content, target_content, reason);
        }
        agent_doc_write_converge_io::converge_or_disk_write(
            &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
            file,
            current_content,
            target_content,
            reason,
        )
    }
}

impl agent_doc_git_io::live_buffer_guard::LiveBufferGuardEffects for RuntimeLiveBufferGuardEffects {
    fn commit_barrier(&self, file: &Path) -> agent_doc_turn::commit_barrier::CommitBarrierVerdict {
        use agent_doc_turn::commit_barrier::CommitBarrierVerdict;
        if force_disk_commit_resolution_enabled() {
            return CommitBarrierVerdict::Ready;
        }
        if controller_commit_in_progress() {
            // The controller's `handle_commit_document_rpc` already flushed live
            // editor ops into the canonical before invoking this in-process commit,
            // so the barrier is satisfied — and re-asking the controller here would
            // deadlock (we ARE the controller, single request-locked).
            return CommitBarrierVerdict::Ready;
        }
        if !agent_doc_document_realtime_io::live_editor_endpoint_attached_for_file(file) {
            return CommitBarrierVerdict::Ready;
        }
        #[cfg(any(test, feature = "test-support"))]
        if agent_doc_crdt_relay_io::embedded_relay_is_available_for_file(file) {
            return test_support_commit_barrier_verdict_for_file(file);
        }
        match agent_doc_controller_io::project_controller::commit_barrier_verdict_via_controller_model_for_doc(file) {
            Ok(verdict) => verdict,
            Err(err) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "commit_barrier_controller_error file={} error={err}",
                        file.display()
                    ),
                );
                CommitBarrierVerdict::CONVERGENCE_PENDING
            }
        }
    }

    fn editor_holds_unmerged_visible_text(&self, file: &Path) -> bool {
        // The explicit `--force-disk` override and the controller's in-process
        // commit (which must not query itself over its socket) keep their own
        // gates; the controller already refuses a cut the editor will not save.
        if force_disk_commit_resolution_enabled() || controller_commit_in_progress() {
            return false;
        }
        agent_doc_document_realtime_io::editor_holds_unmerged_visible_text(file).is_some()
    }

    fn retained_write_ownership(
        &self,
        file: &Path,
    ) -> agent_doc_turn::write_ownership::RetainedWriteOwnership {
        agent_doc_document_realtime_io::observed_retained_write_ownership(file)
    }

    fn log_op(&self, file: &Path, message: &str) {
        agent_doc_ops_log_io::log_op(file, message);
    }

    fn log_live_buffer_guard_blocked(&self, file: &Path) {
        agent_doc_flow_io::closeout::log_closeout_guard_event(
            file,
            agent_doc_flow::types::FlowStage::PreCommitGuard,
            agent_doc_flow::types::FlowOutcome::Blocked,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::ReplicaDeliveryPending,
        );
    }
}

impl agent_doc_git_io::boundary_reposition::BoundaryRepositionEffects
    for RuntimeBoundaryRepositionEffects
{
    fn active_run(&self, file: &Path) -> bool {
        agent_doc_repair_io::load_active_pending_response(file)
            .ok()
            .flatten()
            .is_some()
    }

    fn load_snapshot(&self, file: &Path) -> Result<Option<String>> {
        agent_doc_snapshot_io::load_document_baseline(file)
    }

    fn save_snapshot(&self, file: &Path, content: &str) -> Result<()> {
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            content,
            agent_doc_ops_log_io::log_op,
        )
    }

    fn ipc_listener_active(&self, file: &Path) -> bool {
        if !agent_doc_document_realtime_io::live_editor_endpoint_attached_for_file(file) {
            return false;
        }
        let Some(registration) =
            agent_doc_controller_io::project_controller::live_editor_registration_for_file(file)
                .ok()
                .flatten()
        else {
            return false;
        };
        file.canonicalize()
            .map(|canonical| agent_doc_project_root_io::resolve_ipc_project_root(&canonical))
            .map(|root| agent_doc_ipc_io::is_listener_active_for_pid(&root, registration.pid))
            .unwrap_or(false)
    }

    fn read_to_string(&self, file: &Path) -> Result<String> {
        commit_current_document_content(file, "live_buffer_guard")
    }

    fn request_editor_boundary_reposition(
        &self,
        file: &Path,
        _committed_boundary_id: Option<&str>,
        _normalize_prefix_lines: &[String],
    ) -> Result<agent_doc_git_io::boundary_reposition::BoundaryRepositionDelivery> {
        Ok(match agent_doc_write_ipc_io::try_ipc_reposition_boundary(file) {
            agent_doc_write_ipc_io::BoundaryRepositionAttempt::Delivered => {
                agent_doc_git_io::boundary_reposition::BoundaryRepositionDelivery::Delivered
            }
            agent_doc_write_ipc_io::BoundaryRepositionAttempt::RetainedForRetry => {
                agent_doc_git_io::boundary_reposition::BoundaryRepositionDelivery::RetainedForRetry
            }
            agent_doc_write_ipc_io::BoundaryRepositionAttempt::Unavailable => {
                agent_doc_git_io::boundary_reposition::BoundaryRepositionDelivery::Unavailable
            }
        })
    }

    fn preserve_live_post_boundary_prompt(&self, _file: &Path, working: &str) -> bool {
        authoritative_compaction_commit_enabled() && exchange_has_live_post_boundary_text(working)
    }
}

impl agent_doc_git_io::boundary_invariant::BoundaryInvariantEffects
    for RuntimeBoundaryInvariantEffects
{
    fn save_snapshot(&self, file: &Path, content: &str) -> Result<()> {
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            content,
            agent_doc_ops_log_io::log_op,
        )
    }

    fn log_op(&self, file: &Path, message: &str) {
        agent_doc_ops_log_io::log_op(file, message);
    }
}

impl agent_doc_git_io::transient_cleanup::TransientCleanupEffects
    for RuntimeTransientCleanupEffects
{
    fn save_snapshot(&self, file: &Path, content: &str) -> Result<()> {
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            content,
            agent_doc_ops_log_io::log_op,
        )
    }

    fn log_op(&self, file: &Path, message: &str) {
        agent_doc_ops_log_io::log_op(file, message);
    }

    fn send_vcs_refresh(&self, file: &Path) -> Result<bool> {
        if !agent_doc_controller_io::project_controller::reliable_sync_editor_live_for_file(file) {
            return Ok(false);
        }
        let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
        let project_root = agent_doc_project_root_io::resolve_ipc_project_root(&canonical);
        let registrations =
            agent_doc_controller_io::project_controller::live_editor_registrations_for_file(file)?;
        let mut delivered = false;
        for registration in registrations {
            if !agent_doc_ipc_io::is_listener_active_for_pid(&project_root, registration.pid) {
                continue;
            }
            delivered |= agent_doc_ipc_io::send_vcs_refresh_to_editor(
                &project_root,
                registration.pid,
                &registration.editor_id,
                &canonical.to_string_lossy(),
            )?;
        }
        Ok(delivered)
    }
}

impl agent_doc_git_io::post_commit_cleanup::PostCommitCleanupEffects
    for RuntimePostCommitCleanupEffects<'_>
{
    fn read_to_string(&self, file: &Path) -> Result<String> {
        commit_current_document_content(file, "post_commit_cleanup")
    }

    fn load_snapshot(&self, file: &Path) -> Option<String> {
        agent_doc_snapshot_io::load_document_baseline(file)
            .ok()
            .flatten()
    }

    fn cycle_is_terminal(&self, file: &Path) -> bool {
        agent_doc_cycle_state_io::load_with_closeout_projection(file)
            .ok()
            .flatten()
            .is_some_and(|state| !state.is_open())
    }

    fn open_cycle_carries_chat_prompts(&self, file: &Path) -> bool {
        agent_doc_cycle_state_io::load_with_closeout_projection(file)
            .ok()
            .flatten()
            .is_some_and(|state| state.is_open() && !state.chat_prompts.is_empty())
    }

    fn log_cycle(
        &self,
        file: &Path,
        event: &str,
        snapshot_content: Option<&str>,
        file_content: Option<&str>,
    ) {
        agent_doc_ops_log_io::log_cycle(file, event, snapshot_content, file_content);
    }

    fn log_op(&self, file: &Path, message: &str) {
        agent_doc_ops_log_io::log_op(file, message);
    }

    fn log_closeout_commit_completed(&self, file: &Path, reason: &str) {
        agent_doc_flow_io::log_flow_event(
            file,
            agent_doc_flow::types::FlowEvent::new(
                agent_doc_flow::types::FlowName::Closeout,
                agent_doc_flow::types::FlowStage::Commit,
                agent_doc_flow::types::FlowOutcome::Completed,
            )
            .with_reason(reason),
            agent_doc_ops_log_io::log_op,
        );
    }

    fn mark_pipeline_committed(
        &self,
        file: &Path,
        event: &str,
        snapshot_content: Option<&str>,
        file_content: Option<&str>,
    ) -> Result<()> {
        if compaction_preserves_open_turn(file, file_content) {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "compact_preserved_open_turn file={} reason=post_boundary_live",
                    file.display()
                ),
            );
            return Ok(());
        }
        if let Some(fence) = self.closeout_owner_fence {
            maybe_pause_ref_landed_before_terminal_promotion(file)?;
            fence.ensure_protects(file)?;
            fence.ensure_still_held()?;
        }
        let result = if force_disk_commit_resolution_enabled() {
            agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
                &FORCE_DISK_PIPELINE_FRONTMATTER_EFFECTS,
                file,
                event,
                snapshot_content,
                file_content,
            )
        } else {
            agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
                &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
                file,
                event,
                snapshot_content,
                file_content,
            )
        };
        if let Err(error) = result {
            if self.closeout_owner_fence.is_some() {
                return Err(error);
            }
            eprintln!("[commit] cycle-state update failed: {error} (non-fatal)");
        }
        if let Some(fence) = self.closeout_owner_fence {
            fence.record_terminal_promotion_landed(file)?;
        }
        Ok(())
    }

    fn mark_capture_committed(&self, file: &Path, current_content: &str) -> Result<()> {
        if compaction_preserves_open_turn(file, Some(current_content)) {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "compact_preserved_open_turn file={} reason=post_boundary_live",
                    file.display()
                ),
            );
            return Ok(());
        }
        if let Some(fence) = self.closeout_owner_fence {
            fence.ensure_protects(file)?;
            fence.ensure_still_held()?;
        }
        let result =
            agent_doc_capture_io::mark_committed_with_current_content(file, current_content);
        if let Err(error) = result {
            if self.closeout_owner_fence.is_some() {
                return Err(error);
            }
            eprintln!("[commit] capture-state update failed: {error} (non-fatal)");
        }
        Ok(())
    }

    fn reconcile_queue_continuation(
        &self,
        file: &Path,
        phase: &str,
    ) -> agent_doc_git_io::post_commit_cleanup::QueueContinuationReconcile {
        use agent_doc_git_io::post_commit_cleanup::{
            QueueContinuationProof, QueueContinuationReconcile,
        };
        use agent_doc_queue_io::continuation_reconcile::CloseoutReconcile;
        // `#q-c71d106debc4`: a running project controller reconciles in the
        // background; the Claude Stop hook settles a pending reconcile before
        // it reads the marker.
        match agent_doc_queue_io::continuation_reconcile::reconcile_after_closeout(file, phase) {
            CloseoutReconcile::Deferred { .. } => QueueContinuationReconcile::Deferred,
            CloseoutReconcile::Inline(continuation) => {
                QueueContinuationReconcile::Reconciled(continuation.map(|continuation| {
                    QueueContinuationProof {
                        head_prompt: continuation.head_prompt,
                        head_id: continuation.head_id,
                    }
                }))
            }
        }
    }

    fn read_session_id(&self, file: &Path) -> String {
        agent_doc_frontmatter_io::session::read_session_id(file).unwrap_or_default()
    }

    fn fire_post_commit(&self, file: &Path, session_id: &str) {
        agent_doc_hooks_io::fire_post_commit(file, session_id, None);
    }

    fn fire_doc_event(&self, file: &Path, event: &str) {
        agent_doc_hooks_io::fire_doc_event_with_authority(
            file,
            event,
            force_disk_commit_resolution_enabled(),
        );
    }
}

impl agent_doc_cycle_state_io::pipeline_frontmatter::PipelineFrontmatterEffects
    for RuntimeForceDiskPipelineFrontmatterEffects
{
    fn read_current_document_content(&self, file: &Path, source: &str) -> Result<String> {
        std::fs::read_to_string(file)
            .with_context(|| format!("{source}: failed to read {}", file.display()))
    }

    fn converge_or_disk_write(
        &self,
        file: &Path,
        current_content: &str,
        target_content: &str,
        reason: &str,
    ) -> Result<()> {
        if current_content != target_content {
            agent_doc_document_realtime_io::atomic_write_force_disk_if_current_through_authority(
                file,
                target_content,
                current_content,
                reason,
            )?;
        }
        Ok(())
    }

    fn log_op(&self, file: &Path, message: &str) {
        agent_doc_ops_log_io::log_op(file, message);
    }
}

pub fn commit(file: &Path) -> Result<bool> {
    Ok(commit_with_outcome(file)?.did_commit)
}

/// Whether HEAD is missing binary-attested queue feedback that the current
/// document or its checkpointed snapshot already holds.
///
/// Closed-cycle self-heal uses this to call [`commit`] when a completion
/// cell, queue-response record, or retired hand-back record landed after the
/// cycle commit. The snapshot may also hold that cycle's queue and backlog
/// closeout; those bytes ride along when [`commit`] stages the snapshot.
/// Operator exchange prose, and a closed-cycle steering edit beside a dirty
/// snapshot, keep the predicate false so the idle path does not stage them.
pub fn attested_queue_feedback_ahead_of_head(file: &Path) -> Result<bool> {
    let Some(head) = agent_doc_git_io::revision::show_head(file)? else {
        return Ok(false);
    };
    let Some(snapshot) = agent_doc_snapshot_io::load_document_baseline(file)? else {
        return Ok(false);
    };
    let authority = commit_current_document_content(file, "attested_queue_feedback_probe")?;
    if strip_head_markers(&snapshot) != head {
        // A refused commit may already have checkpointed the candidate.
        // That baseline is still pending feedback; HEAD has not moved.
        if agent_doc_document::queue_response_record::baseline_is_only_attested_feedback_ahead(
            &snapshot, &head,
        ) {
            return Ok(true);
        }
        // The snapshot is ahead by the feedback and by other component
        // drift. Stage it only when the exchange delta is attested feedback
        // and the extra drift is not an unanswered operator prompt.
        if current_carries_closed_cycle_steering(&head, Some(&snapshot), &authority) {
            return Ok(false);
        }
        return Ok(
            attested_feedback_candidate(file, &head, &authority).is_some()
                || attested_feedback_candidate(file, &head, &snapshot).is_some(),
        );
    }
    Ok(attested_feedback_candidate(file, &snapshot, &authority).is_some())
}

/// Commit document-only drift from the current document authority.
///
/// This is the operator/preflight recovery path named when no response body is
/// pending. Unlike an ordinary closeout commit, it may need to advance a stale
/// recovery snapshot to the editor-authoritative document before staging. It
/// never adopts an open cycle or a response-shaped change relative to `HEAD`.
pub fn commit_document_only_drift(file: &Path) -> Result<bool> {
    agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        let current = commit_current_document_content(file, "commit_document_only_drift")?;

        let cycle = agent_doc_cycle_state_io::load_with_closeout_projection(file)?;
        let cycle_is_open = cycle.as_ref().is_some_and(|state| state.phase.is_open());
        let head = agent_doc_git_io::revision::show_head(file)?.unwrap_or_default();
        let current_has_uncommitted_response =
            agent_doc_turn::document_drift::detect_bypassed_response_write_between(&head, &current)
                .is_some();
        let current_has_unresolved_prompt =
            agent_doc_turn::exchange_tail::unresolved_exchange_prompt_in_content(&current)
                .is_some();
        let current_exchange_is_unchanged = document_only_exchange_is_unchanged(&head, &current);
        let snapshot = agent_doc_snapshot_io::load_document_baseline(file)?;
        let snapshot_has_uncommitted_response = snapshot.as_deref().is_some_and(|snapshot| {
            agent_doc_turn::document_drift::detect_bypassed_response_write_between(&head, snapshot)
                .is_some()
        });

        if cycle_is_open {
            return Ok(commit_with_outcome_scoped(file)?.did_commit);
        }

        if current != head && current_has_uncommitted_response {
            anyhow::bail!(
                "refusing document-only commit for {}: current authority contains an uncommitted response; use `agent-doc write --commit {}`",
                file.display(),
                file.display()
            );
        }

        // `#admissionsteeringagree` (GH #118): adopting `current` as the new
        // baseline folds every operator edit in it into history. An unanswered
        // queue revision or exchange prompt would then stop being a diff and no
        // cycle would ever answer it, so steering keeps the snapshot as the
        // staging side and leaves the prompt for the next turn.
        let current_carries_operator_steering =
            current_carries_closed_cycle_steering(&head, snapshot.as_deref(), &current);
        let adopt_current = current != head
            && !current_has_uncommitted_response
            && !current_has_unresolved_prompt
            && current_exchange_is_unchanged
            && !snapshot_has_uncommitted_response
            && !current_carries_operator_steering;
        if current_carries_operator_steering {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "document_only_commit_kept_snapshot_for_operator_steering file={} (#admissionsteeringagree)",
                    file.display(),
                ),
            );
        }
        if !adopt_current {
            return Ok(commit_with_outcome_scoped(file)?.did_commit);
        }
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &current,
            agent_doc_ops_log_io::log_op,
        )?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "document_only_commit_adopted_current file={} len={} hash={}",
                file.display(),
                current.len(),
                agent_doc_hash::content_hash(&current),
            ),
        );

        let outcome = commit_with_outcome_scoped(file)?;
        let post_current = commit_current_document_content(file, "document_only_commit_post")?;
        let post_disk = agent_doc_document_realtime_io::resolve_disk_current_document_content(
            file,
            "document_only_commit_post_disk",
        )?;
        let post_head = agent_doc_git_io::revision::show_head(file)?.unwrap_or_default();
        let normalized_head = normalize_transient_agent_doc_markers(&post_head);
        anyhow::ensure!(
            normalize_transient_agent_doc_markers(&post_current) == normalized_head
                && normalize_transient_agent_doc_markers(&post_disk) == normalized_head,
            "document-only commit for {} did not reach exact authority/disk/HEAD convergence; the commit is not terminal",
            file.display()
        );
        Ok(outcome.did_commit)
    })
}

/// `#visibleresponseabsorb`: commit a response that is visible in the current
/// authority but missing from `HEAD` after its cycle already closed.
///
/// [`commit_document_only_drift`] refuses exactly this shape and names
/// `write --commit` as the remedy, but an empty-body `write --commit` had no
/// step that could absorb it, so the two commands pointed at each other forever
/// (agent-doc-bugs.md 2026-09-29 18:29: a finalize whose queue consume deferred
/// behind a missing editor replica left its response visible and uncommitted
/// with the cycle `committed`). Commits only when no cycle is open, the closed
/// cycle's snapshot already holds a response `HEAD` lacks, and the current
/// exchange still equals the snapshot's. A prompt the operator typed after the
/// closeout makes the exchange differ, so it is never swallowed into a commit
/// that would hide it from the next turn's diff. Returns `false`
/// without mutating otherwise.
pub fn commit_visible_uncommitted_response(file: &Path) -> Result<bool> {
    agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        let current = commit_current_document_content(file, "commit_visible_response")?;
        let cycle = agent_doc_cycle_state_io::load_with_closeout_projection(file)?;
        if cycle.as_ref().is_some_and(|state| state.phase.is_open()) {
            return Ok(false);
        }
        let head = agent_doc_git_io::revision::show_head(file)?.unwrap_or_default();
        let Some(snapshot) = agent_doc_snapshot_io::load_document_baseline(file)? else {
            return Ok(false);
        };
        if !visible_uncommitted_response_is_absorbable(&head, &snapshot, &current) {
            return Ok(false);
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "visible_response_commit_adopted_current file={} len={} hash={} #visibleresponseabsorb",
                file.display(),
                current.len(),
                agent_doc_hash::content_hash(&current),
            ),
        );
        let outcome = commit_with_outcome_scoped(file);
        let post_head = agent_doc_git_io::revision::show_head(file)?.unwrap_or_default();
        let landed = agent_doc_turn::document_drift::detect_bypassed_response_write_between(
            &post_head, &current,
        )
        .is_none();
        match outcome {
            Ok(outcome) => {
                anyhow::ensure!(
                    landed,
                    "visible-response commit for {} did not land the response in HEAD; the commit is not terminal",
                    file.display()
                );
                Ok(outcome.did_commit)
            }
            // The response reached HEAD; a later close refused only residual
            // binary-owned drift (observed: the frontmatter session id advancing
            // again during the commit). That drift belongs to the next commit, not to
            // this recovery, so it must not report the landed response as a failure.
            Err(error) if landed => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "visible_response_commit_landed_with_residual_refusal file={} error={} #visibleresponseabsorb",
                        file.display(),
                        format!("{error:#}").replace('\n', " "),
                    ),
                );
                Ok(true)
            }
            Err(error) => Err(error),
        }
    })
}

/// Pure decision for [`commit_visible_uncommitted_response`].
///
/// Only the exchange must still equal the snapshot: that is where an operator's
/// next prompt lands. Binary-owned components may legitimately advance after the
/// snapshot (the deferred queue strike and frontmatter session id did on
/// agent-doc-bugs.md), and committing them records their current value.
pub fn visible_uncommitted_response_is_absorbable(
    head: &str,
    snapshot: &str,
    current: &str,
) -> bool {
    visible_uncommitted_response_absorb_blocker(head, Some(snapshot), current).is_none()
}

/// Why [`commit_visible_uncommitted_response`] cannot absorb the visible
/// response. `write --commit` with an empty body and
/// the `direct_response_patchback` recovery `session-check` names both render
/// their next step from this one value, so the two commands cannot point at
/// each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibleResponseAbsorbBlocker {
    /// The current document carries no `### Re:` response that HEAD lacks.
    NoUncommittedResponse,
    /// The current document carries a response HEAD lacks, but the closed
    /// cycle's snapshot does not hold it, so it is not that cycle's response.
    ResponseNewerThanSnapshot,
    /// The snapshot holds the response, but the exchange changed after it
    /// (a later prompt or response). Committing it alone could hide the
    /// change from the next turn's diff.
    ExchangeChangedAfterSnapshot,
}

/// Pure blocker classification; `None` exactly when
/// [`visible_uncommitted_response_is_absorbable`] holds.
pub fn visible_uncommitted_response_absorb_blocker(
    head: &str,
    snapshot: Option<&str>,
    current: &str,
) -> Option<VisibleResponseAbsorbBlocker> {
    let snapshot_holds_response = snapshot.is_some_and(|snapshot| {
        agent_doc_turn::document_drift::detect_bypassed_response_write_between(head, snapshot)
            .is_some()
    });
    let Some(snapshot) = snapshot.filter(|_| snapshot_holds_response) else {
        return Some(
            if agent_doc_turn::document_drift::detect_bypassed_response_write_between(head, current)
                .is_some()
            {
                VisibleResponseAbsorbBlocker::ResponseNewerThanSnapshot
            } else {
                VisibleResponseAbsorbBlocker::NoUncommittedResponse
            },
        );
    };
    if !document_only_exchange_is_unchanged(snapshot, current) {
        return Some(VisibleResponseAbsorbBlocker::ExchangeChangedAfterSnapshot);
    }
    if normalize_transient_agent_doc_markers(current) == normalize_transient_agent_doc_markers(head)
    {
        return Some(VisibleResponseAbsorbBlocker::NoUncommittedResponse);
    }
    None
}

/// [`visible_uncommitted_response_absorb_blocker`] for `file`'s HEAD, durable
/// snapshot, and current authority. `None` also when a cycle is open: the open
/// cycle's own closeout owns its response.
pub fn visible_uncommitted_response_absorb_blocker_for_file(
    file: &Path,
) -> Result<Option<VisibleResponseAbsorbBlocker>> {
    let cycle = agent_doc_cycle_state_io::load_with_closeout_projection(file)?;
    if cycle.as_ref().is_some_and(|state| state.phase.is_open()) {
        return Ok(None);
    }
    let current = commit_current_document_content(file, "visible_response_absorb_blocker")?;
    let head = agent_doc_git_io::revision::show_head(file)?.unwrap_or_default();
    let snapshot = agent_doc_snapshot_io::load_document_baseline(file)?;
    Ok(visible_uncommitted_response_absorb_blocker(
        &head,
        snapshot.as_deref(),
        &current,
    ))
}

/// The one next step for a visible response the closed cycle never committed
/// and an empty-body `write --commit` cannot absorb.
pub fn visible_response_absorb_blocked_recovery(
    file: &str,
    blocker: VisibleResponseAbsorbBlocker,
) -> String {
    let reason = match blocker {
        VisibleResponseAbsorbBlocker::NoUncommittedResponse => {
            return format!(
                "the document carries no visible uncommitted `### Re:` response for an empty-body `agent-doc write --commit {file}` to absorb; run `agent-doc session-check {file}` for the remaining recovery"
            );
        }
        VisibleResponseAbsorbBlocker::ResponseNewerThanSnapshot => {
            "it is newer than the closed cycle's snapshot"
        }
        VisibleResponseAbsorbBlocker::ExchangeChangedAfterSnapshot => {
            "the exchange changed after the closed cycle's snapshot (a later prompt or response), and committing the response alone could hide that change from the next turn"
        }
    };
    format!(
        "the visible uncommitted `### Re:` response cannot be committed on its own because {reason}. Send this turn's next response through `agent-doc write --commit {file}`: it reopens a cycle from HEAD and commits the visible response with it. Do not re-send the visible response itself, and do not `--force-disk`"
    )
}

/// Whether a stale snapshot may be replaced by current document authority for
/// a document-only commit. This is intentionally read-only so preflight can
/// decide whether to run the recovery without mutating the document.
pub fn current_document_only_drift_is_safe_to_commit(file: &Path) -> bool {
    let Ok(current) = commit_current_document_content(file, "document_only_drift_candidate") else {
        return false;
    };
    let Ok(cycle) = agent_doc_cycle_state_io::load_with_closeout_projection(file) else {
        return false;
    };
    if cycle.as_ref().is_some_and(|state| state.phase.is_open()) {
        return false;
    }
    let Ok(Some(head)) = agent_doc_git_io::revision::show_head(file) else {
        return false;
    };
    let Ok(snapshot) = agent_doc_snapshot_io::load_document_baseline(file) else {
        return false;
    };
    current != head
        && agent_doc_turn::document_drift::detect_bypassed_response_write_between(&head, &current)
            .is_none()
        && agent_doc_turn::exchange_tail::unresolved_exchange_prompt_in_content(&current).is_none()
        && document_only_exchange_is_unchanged(&head, &current)
        && snapshot.as_deref().is_none_or(|snapshot| {
            agent_doc_turn::document_drift::detect_bypassed_response_write_between(&head, snapshot)
                .is_none()
        })
        && !current_carries_closed_cycle_steering(&head, snapshot.as_deref(), &current)
}

/// The closed-cycle steering observation every admission/recovery site reads
/// (`#admissionsteeringagree`). `head` is the empty string when the document has
/// no committed revision; then only the snapshot is a baseline.
fn current_carries_closed_cycle_steering(
    head: &str,
    snapshot: Option<&str>,
    current: &str,
) -> bool {
    agent_doc_document_realtime::baseline_comparison::closed_cycle_steering_between(
        (!head.is_empty()).then_some(head),
        snapshot,
        current,
    )
    .is_present()
}

fn document_only_exchange_is_unchanged(head: &str, current: &str) -> bool {
    let head = normalize_transient_agent_doc_markers(head);
    let current = normalize_transient_agent_doc_markers(current);
    let head =
        agent_doc_document::commit_normalization::normalize_committed_exchange_artifacts(&head);
    let current =
        agent_doc_document::commit_normalization::normalize_committed_exchange_artifacts(&current);
    agent_doc_turn::document_drift::extract_normalized_exchange_body(&head)
        == agent_doc_turn::document_drift::extract_normalized_exchange_body(&current)
}

pub fn commit_for_authority(file: &Path, force_disk: bool) -> Result<bool> {
    Ok(commit_with_outcome_for_authority(file, force_disk)?.did_commit)
}

pub fn commit_under_closeout_owner(
    file: &Path,
    fence: &agent_doc_controller_io::project_controller::CloseoutOwnerCapability,
) -> Result<bool> {
    fence.ensure_protects(file)?;
    Ok(commit_with_outcome_under_closeout_owner(file, fence)?.did_commit)
}

pub fn commit_for_authority_under_closeout_owner(
    file: &Path,
    force_disk: bool,
    fence: &agent_doc_controller_io::project_controller::CloseoutOwnerCapability,
) -> Result<bool> {
    fence.ensure_protects(file)?;
    Ok(with_force_disk_commit_resolution(force_disk, || {
        commit_with_outcome_under_closeout_owner(file, fence)
    })?
    .did_commit)
}

/// Close the git boundary for a response-replay canonicalization that
/// `session-check` already proved and projected through document authority.
///
/// This path is intentionally narrower than the normal cycle commit:
/// - `HEAD` must normalize through the lossless replay repair; concurrent
///   operator bytes in current authority/disk are preserved outside that
///   narrow commit instead of being mistaken for part of the repair;
/// - the private-index transaction commits only the session document and
///   preserves every unrelated staged entry;
/// - authority, disk, and `HEAD` are re-proven before the repaired baseline is
///   checkpointed.
///
/// Returns `true` when this call advanced `HEAD`, or `false` when a retry found
/// the exact repair already committed and only had to settle metadata.
pub fn commit_proven_response_replay_canonicalization(file: &Path) -> Result<bool> {
    agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        commit_proven_response_replay_canonicalization_scoped(file)
    })
}

fn commit_proven_response_replay_canonicalization_scoped(file: &Path) -> Result<bool> {
    let authority =
        commit_current_document_content(file, "commit_response_replay_canonicalization_authority")
            .with_context(|| {
                format!(
                    "failed to resolve response-replay repair authority for {}",
                    file.display()
                )
            })?;
    let disk = agent_doc_document_realtime_io::resolve_disk_current_document_content(
        file,
        "commit_response_replay_canonicalization_disk",
    )?;
    anyhow::ensure!(
        authority == disk,
        "refusing response-replay repair commit for {}: canonical authority and disk diverge",
        file.display()
    );

    let Some(head) = agent_doc_git_io::revision::show_head(file)? else {
        anyhow::bail!(
            "refusing response-replay repair commit for {}: HEAD has no session document baseline",
            file.display()
        );
    };
    let (super_root, resolved) = resolve_to_git_root(file)?;
    let (git_root, in_submodule) = narrow_to_submodule(&super_root, &resolved);
    let msg = agent_doc_commit_message_for_file(file, &chrono_timestamp());

    if head == authority {
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &authority,
            agent_doc_ops_log_io::log_op,
        )?;
        if in_submodule {
            update_parent_submodule_pointer(&super_root, &git_root, &msg)?;
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "response_replay_canonicalization_commit_settled file={} did_commit=false proof=head_exact",
                file.display()
            ),
        );
        return Ok(false);
    }

    let head_candidate =
        agent_doc_document_realtime_io::prepare_recoverable_response_replay_recovery_for_file(
            file,
            &head,
            "commit_response_replay_canonicalization_head",
        )?;
    let head_candidate = head_candidate.ok_or_else(|| {
        anyhow::anyhow!(
            "refusing response-replay repair commit for {}: HEAD has no losslessly canonicalizable response replay",
            file.display()
        )
    })?;
    let normalized_head = head_candidate.content.clone();
    anyhow::ensure!(
        normalized_head != head,
        "refusing response-replay repair commit for {}: HEAD replay normalization is a no-op",
        file.display()
    );
    let commit_surface =
        agent_doc_git_io::transaction::normalize_session_document_content(&normalized_head);
    anyhow::ensure!(
        commit_surface == normalized_head,
        "refusing response-replay repair commit for {}: canonical HEAD repair still contains transient commit artifacts",
        file.display()
    );

    let commit_output = match agent_doc_git_io::ref_cas::drive_commit_transaction(
        &git_root,
        agent_doc_git_io::ref_cas::COMMIT_TRANSACTION_MAX_ATTEMPTS,
        &mut || {
            stage_and_commit_exact_paths_once(
                &git_root,
                &resolved,
                Some(&normalized_head),
                &[],
                &msg,
            )
        },
        &mut |retry, error| {
            pace_commit_transaction(
                "response-replay repair ",
                "response-replay repair",
                retry,
                error,
            )
        },
    ) {
        Ok(output) => output,
        Err(CommitTransactionError::RetryableIndexLock { phase, detail }) => {
            anyhow::bail!(
                "git {phase} failed after response-replay repair index.lock retries: {detail}"
            );
        }
        Err(CommitTransactionError::RetryableHeadMoved { detail }) => {
            anyhow::bail!(
                "response-replay repair commit failed after HEAD compare-and-swap retries: {detail}"
            );
        }
        Err(CommitTransactionError::IgnoredPath { path }) => {
            anyhow::bail!(
                "refusing response-replay repair commit for ignored untracked path {path}"
            );
        }
        Err(CommitTransactionError::Fatal(error)) => return Err(error),
    };
    anyhow::ensure!(
        commit_output.status.success(),
        "response-replay repair update-ref did not report success for {}",
        file.display()
    );

    agent_doc_document_realtime_io::invalidate_current_document_projection(file);
    let post_authority = commit_current_document_content(
        file,
        "commit_response_replay_canonicalization_post_authority",
    )?;
    let post_disk = agent_doc_document_realtime_io::resolve_disk_current_document_content(
        file,
        "commit_response_replay_canonicalization_post_disk",
    )?;
    let post_head = agent_doc_git_io::revision::show_head(file)?;
    anyhow::ensure!(
        post_authority == authority
            && post_disk == authority
            && post_head.as_deref() == Some(normalized_head.as_str()),
        "response-replay repair commit for {} did not preserve authority/disk while committing the exact canonical HEAD repair",
        file.display()
    );

    agent_doc_snapshot_io::checkpoint_document_baseline(
        file,
        &normalized_head,
        agent_doc_ops_log_io::log_op,
    )?;
    if in_submodule {
        update_parent_submodule_pointer(&super_root, &git_root, &msg)?;
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "response_replay_canonicalization_commit_settled file={} did_commit=true proof=head_lossless_canonicalization authority_preserved={}",
            file.display(),
            authority != normalized_head,
        ),
    );
    agent_doc_document_realtime_io::report_applied_response_replay_recovery(file, &head_candidate);
    Ok(true)
}

/// Committed response-evidence self-heals that are pending for `file`, without
/// applying any of them (`#sessioncheckread`).
///
/// Mirrors the three repairs `agent-doc repair <FILE> --session-check-heal`
/// runs, in the same order: duplicate queue response-projection
/// canonicalization, historical archive/index restoration, and orphaned
/// queue response-projection detachment. Reads authority, disk, `HEAD`, the
/// response index/archive, and bounded Git history; writes nothing.
pub fn pending_committed_response_evidence_repair(file: &Path) -> Result<Option<String>> {
    agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        if let Some(ids) = duplicate_queue_response_projection_plan(
            file,
            ResponseEvidencePlanObservation::ReadOnly,
        )? {
            return Ok(Some(format!(
                "duplicate queue response projections in HEAD would be canonicalized and committed (ids={})",
                ids.into_iter().collect::<Vec<_>>().join(",")
            )));
        }
        if let Some(ids) = historical_response_evidence_restore_plan(
            file,
            ResponseEvidencePlanObservation::ReadOnly,
        )? {
            return Ok(Some(format!(
                "committed response evidence would be restored into the tracked response archive/index and committed (ids={})",
                ids.into_iter().collect::<Vec<_>>().join(",")
            )));
        }
        if let Some(ids) = orphaned_queue_response_projection_plan(
            file,
            ResponseEvidencePlanObservation::ReadOnly,
        )? {
            return Ok(Some(format!(
                "orphaned queue response projections would be detached and committed (ids={})",
                ids.into_iter().collect::<Vec<_>>().join(",")
            )));
        }
        Ok(None)
    })
}

#[derive(Clone, Copy)]
enum ResponseEvidencePlanObservation {
    Applying,
    ReadOnly,
}

impl ResponseEvidencePlanObservation {
    fn authority(self, file: &Path, source: &str) -> Result<String> {
        match self {
            Self::Applying => commit_current_document_content(file, source),
            Self::ReadOnly => {
                agent_doc_document_realtime_io::peek_current_document_content(file, source)
            }
        }
    }

    fn disk(self, file: &Path, source: &str) -> Result<String> {
        match self {
            Self::Applying => {
                agent_doc_document_realtime_io::resolve_disk_current_document_content(file, source)
            }
            Self::ReadOnly => {
                agent_doc_document_realtime_io::peek_disk_document_content(file, source)
            }
        }
    }
}

/// Read-only plan for [`restore_and_commit_historical_response_evidence`]: the
/// response ids it would restore/index, or `None` when it would do nothing.
fn historical_response_evidence_restore_plan(
    file: &Path,
    observation: ResponseEvidencePlanObservation,
) -> Result<Option<BTreeSet<String>>> {
    let authority = observation.authority(file, "plan_historical_response_evidence_authority")?;
    let Some(head) = agent_doc_git_io::revision::show_head(file)? else {
        return Ok(None);
    };
    let retained = retained_checkpoint_response_evidence(file, &authority)?;
    let retained_ids = retained
        .iter()
        .flat_map(|(_, response_ids)| response_ids.iter().cloned())
        .collect::<BTreeSet<_>>();
    if !retained_ids.is_empty() {
        return Ok(Some(retained_ids));
    }
    // `#respindexorphan`: structured queue projections committed in HEAD carry
    // their own evidence, so any number of them index without a history walk.
    let projections = committed_inline_response_projection_index_ids(file, &authority, &head)?;
    if !projections.is_empty() {
        return Ok(Some(projections));
    }
    let referenced = agent_doc_archive_io::extract_response_reference_ids(&authority);
    let multi_orphan = if referenced.is_empty() {
        false
    } else {
        let mut resolved = agent_doc_archive_io::indexed_response_ids(file)?;
        resolved.extend(agent_doc_archive_io::response_ids_in_content(&authority));
        referenced.difference(&resolved).count() > 1
    };
    if multi_orphan {
        // One missing id may be a legacy pre-index response and gets the
        // bounded compatibility history lookup below. Multiple missing ids
        // are corruption: absent retained checkpoint evidence above, preserve
        // the fail-closed result without turning every hook into a sequence of
        // whole-history pickaxe scans.
        return Ok(None);
    }
    let reproven = agent_doc_archive_io::unproven_response_index_entries_restorable_from_git(file)?;
    // `#archivedupid`: the repair restores these archive bytes FIRST; until
    // then every verified index read below refuses the unproven entry. Their
    // pending restoration alone already proves the repair would run. This
    // potentially expensive bounded history scan follows the multi-orphan
    // refusal above because that terminal guard already determines the check.
    if !reproven.is_empty() {
        return Ok(Some(reproven.into_iter().collect()));
    }
    if referenced.is_empty() {
        return Ok(None);
    }
    let restored = agent_doc_archive_io::committed_inline_response_references_restorable_from_git(
        file, &authority, &head,
    )?;
    let mut affected =
        agent_doc_archive_io::affected_response_ids_for_commit(file, Some(&head), &head)?;
    affected.retain(|response_id| referenced.contains(response_id));
    affected.extend(restored);
    Ok((!affected.is_empty()).then_some(affected))
}

/// Structured queue response projections committed in `head` that the tracked
/// archive/index does not resolve yet and that current authority has not
/// rewritten (`#respindexorphan`). Their committed summary is the evidence.
fn committed_inline_response_projection_index_ids(
    file: &Path,
    authority: &str,
    head: &str,
) -> Result<BTreeSet<String>> {
    let committed = agent_doc_archive_io::committed_inline_response_projection_ids(authority, head);
    if committed.is_empty() {
        return Ok(BTreeSet::new());
    }
    Ok(
        agent_doc_archive_io::unindexed_inline_response_projection_ids(file, head)?
            .intersection(&committed)
            .cloned()
            .collect(),
    )
}

/// Return checkpoint response bodies that cryptographically own unresolved
/// response references in the authoritative document.
///
/// A checkpoint is evidence only when both its captured response and baseline
/// hashes verify. The response cell itself supplies the public response id; we
/// never infer an id from queue text. Newest checkpoints win and each unresolved
/// id is selected once.
fn retained_checkpoint_response_evidence(
    file: &Path,
    authority: &str,
) -> Result<Vec<(String, BTreeSet<String>)>> {
    let referenced = agent_doc_archive_io::extract_response_reference_ids(authority);
    if referenced.is_empty() {
        return Ok(Vec::new());
    }
    // A prior evidence-heal can be interrupted after writing the sibling
    // archive/index but before its atomic commit. Keep the verified-index
    // error until we know whether an exact retained checkpoint can rebuild
    // that partial projection; never discard the error when no such evidence
    // exists.
    let (mut resolved, indexed_error) = match agent_doc_archive_io::indexed_response_ids(file) {
        Ok(resolved) => (resolved, None),
        Err(error) => (BTreeSet::new(), Some(error)),
    };
    resolved.extend(agent_doc_archive_io::response_ids_in_content(authority));
    let mut unresolved = referenced
        .difference(&resolved)
        .cloned()
        .collect::<BTreeSet<_>>();
    if unresolved.is_empty() {
        if let Some(error) = indexed_error {
            return Err(error);
        }
        return Ok(Vec::new());
    }

    let mut evidence = Vec::new();
    for checkpoint in agent_doc_cycle_state_io::load_recent_captured_response_checkpoints(
        file,
        RETAINED_RESPONSE_EVIDENCE_HISTORY_LIMIT,
    )? {
        if agent_doc_hash::content_hash(&checkpoint.response_body) != checkpoint.response_sha256
            || !checkpoint
                .baseline_content
                .as_deref()
                .zip(checkpoint.file_hash.as_deref())
                .is_some_and(|(baseline, file_hash)| {
                    agent_doc_hash::content_hash(baseline) == file_hash
                })
        {
            continue;
        }
        let body_ids = agent_doc_archive_io::response_ids_in_content(&checkpoint.response_body);
        let owned = body_ids
            .intersection(&unresolved)
            .cloned()
            .collect::<BTreeSet<_>>();
        if owned.is_empty() {
            continue;
        }
        unresolved.retain(|response_id| !owned.contains(response_id));
        evidence.push((checkpoint.response_body, owned));
        if unresolved.is_empty() {
            break;
        }
    }
    if evidence.is_empty()
        && let Some(error) = indexed_error
    {
        return Err(error);
    }
    Ok(evidence)
}

/// Read-only plan for
/// [`canonicalize_and_commit_duplicate_queue_response_projections`].
fn duplicate_queue_response_projection_plan(
    file: &Path,
    observation: ResponseEvidencePlanObservation,
) -> Result<Option<BTreeSet<String>>> {
    let authority =
        observation.authority(file, "plan_duplicate_queue_response_projection_authority")?;
    let disk = observation.disk(file, "plan_duplicate_queue_response_projection_disk")?;
    if authority != disk {
        return Ok(None);
    }
    let Some(head) = agent_doc_git_io::revision::show_head(file)? else {
        return Ok(None);
    };
    let response_ids =
        agent_doc_queue::queue_consume::duplicate_queue_response_projection_ids(&head)?;
    Ok((!response_ids.is_empty()).then_some(response_ids.into_iter().collect()))
}

/// Read-only plan for [`detach_and_commit_orphaned_queue_response_projections`]:
/// the response ids whose struck queue projection it would detach.
fn orphaned_queue_response_projection_plan(
    file: &Path,
    observation: ResponseEvidencePlanObservation,
) -> Result<Option<BTreeSet<String>>> {
    let authority =
        observation.authority(file, "plan_orphaned_queue_response_projection_authority")?;
    let disk = observation.disk(file, "plan_orphaned_queue_response_projection_disk")?;
    if authority != disk {
        return Ok(None);
    }
    let Some(head) = agent_doc_git_io::revision::show_head(file)? else {
        return Ok(None);
    };
    let dangling = agent_doc_archive_io::dangling_response_references(file, &head)?
        .into_iter()
        .collect::<BTreeSet<_>>();
    if dangling.is_empty() {
        return Ok(None);
    }
    if dangling.len() > 1 {
        // Detachment is a compatibility repair for one legacy projection.
        // Several missing ids are corruption and must reach the orphan guard
        // unchanged; attempting each queue rewrite here is both destructive
        // guesswork and expensive on large documents.
        return Ok(None);
    }
    let project_root = agent_doc_project_root_io::project_root_or_file_parent(file)?;
    let decision_dangling = agent_doc_decision_io::validate(&project_root)?
        .dangling_response_ids
        .into_iter()
        .collect::<BTreeSet<_>>();
    let candidates = dangling
        .difference(&decision_dangling)
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut head_target = head;
    let mut detached = BTreeSet::new();
    for response_id in candidates {
        let candidate = agent_doc_queue::queue_consume::detach_struck_queue_response_projections(
            &head_target,
            &BTreeSet::from([response_id.clone()]),
        )?;
        if candidate != head_target
            && !agent_doc_archive_io::extract_response_reference_ids(&candidate)
                .contains(&response_id)
        {
            head_target = candidate;
            detached.insert(response_id);
        }
    }
    Ok((!detached.is_empty()).then_some(detached))
}

/// Recover a response summary already proven by committed document history into
/// the tracked sibling archive/index without changing the session document.
///
/// This is the narrow status-check self-heal for pre-index inline response
/// children. Authority, disk, and `HEAD` must be byte-identical before the
/// archive projection is created, and the private-index transaction stages the
/// unchanged `HEAD` document plus only binary-owned response archive paths.
pub fn restore_and_commit_historical_response_evidence(file: &Path) -> Result<bool> {
    agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        // `#sessioncheckread`: the read-only plan is the gate, so the status
        // check's report and this repair can never disagree about whether a
        // restoration is pending.
        if historical_response_evidence_restore_plan(
            file,
            ResponseEvidencePlanObservation::Applying,
        )?
        .is_none()
        {
            return Ok(false);
        }
        let authority =
            commit_current_document_content(file, "commit_historical_response_evidence_authority")?;
        let Some(head) = agent_doc_git_io::revision::show_head(file)? else {
            return Ok(false);
        };
        let retained = retained_checkpoint_response_evidence(file, &authority)?;
        // `#respindexorphan`: index HEAD's structured queue projections from
        // the committed document itself; this needs no history walk and has
        // no single-id limit.
        let projection_ids = if retained.is_empty() {
            committed_inline_response_projection_index_ids(file, &authority, &head)?
        } else {
            BTreeSet::new()
        };
        let projected = if projection_ids.is_empty() {
            Vec::new()
        } else {
            agent_doc_archive_io::index_inline_response_projections(
                file,
                &head,
                Some(&projection_ids),
            )?
        };
        // A verified retained response is already exact local evidence and is
        // the bounded repair selected by the plan. Do not precede it with an
        // unrelated archive-history scan; any independent unproven index
        // entry remains eligible for the next repair pass.
        let reproven = if retained.is_empty() && projected.is_empty() {
            // `#archivedupid`: restore archive bytes an index entry already
            // committed to but its archive lost; only the archive changes and
            // the commit below stages HEAD's document.
            agent_doc_archive_io::restore_unproven_response_index_entries_from_git(file)?
        } else {
            Vec::new()
        };
        if reproven.is_empty()
            && retained.is_empty()
            && projected.is_empty()
            && agent_doc_archive_io::extract_response_reference_ids(&authority).is_empty()
        {
            return Ok(false);
        }

        let mut retained_restored = BTreeSet::new();
        for (response_body, response_ids) in retained {
            agent_doc_archive_io::write_exchange_archive(file, &response_body)?;
            retained_restored.extend(response_ids);
        }

        let restored = agent_doc_archive_io::restore_committed_inline_response_references_from_git(
            file, &authority, &head,
        )?;
        let referenced = agent_doc_archive_io::extract_response_reference_ids(&authority);
        let mut affected =
            agent_doc_archive_io::affected_response_ids_for_commit(file, Some(&head), &head)?;
        affected.retain(|response_id| referenced.contains(response_id));
        affected.extend(restored);
        affected.extend(reproven.iter().cloned());
        affected.extend(retained_restored);
        affected.extend(projected);
        if affected.is_empty() {
            return Ok(false);
        }

        let side_effects = agent_doc_archive_io::response_archive_commit_paths(file)?;
        anyhow::ensure!(
            !side_effects.is_empty(),
            "historical response-evidence recovery produced no archive/index paths"
        );
        let (super_root, resolved) = resolve_to_git_root(file)?;
        let (git_root, in_submodule) = narrow_to_submodule(&super_root, &resolved);
        let relative_document = resolved
            .strip_prefix(&git_root)
            .unwrap_or(&resolved)
            .to_string_lossy()
            .replace('\\', "/");
        let msg = agent_doc_archive_io::append_affected_id_trailers(
            "agent-doc: restore committed response evidence",
            &relative_document,
            affected.clone(),
            std::iter::empty(),
        );

        let commit_output = match agent_doc_git_io::ref_cas::drive_commit_transaction(
            &git_root,
            agent_doc_git_io::ref_cas::COMMIT_TRANSACTION_MAX_ATTEMPTS,
            &mut || {
                stage_and_commit_exact_paths_once(
                    &git_root,
                    &resolved,
                    Some(&head),
                    &side_effects,
                    &msg,
                )
            },
            &mut |retry, error| {
                pace_commit_transaction(
                    "historical response recovery ",
                    "historical response recovery",
                    retry,
                    error,
                )
            },
        ) {
            Ok(output) => output,
            Err(CommitTransactionError::RetryableIndexLock { phase, detail }) => {
                anyhow::bail!(
                    "git {phase} failed after historical response recovery retries: {detail}"
                );
            }
            Err(CommitTransactionError::RetryableHeadMoved { detail }) => {
                anyhow::bail!(
                    "historical response recovery failed after HEAD compare-and-swap retries: {detail}"
                );
            }
            Err(CommitTransactionError::IgnoredPath { path }) => {
                anyhow::bail!(
                    "refusing historical response recovery for ignored untracked path {path}"
                );
            }
            Err(CommitTransactionError::Fatal(error)) => return Err(error),
        };
        anyhow::ensure!(
            commit_output.status.success(),
            "historical response recovery update-ref did not report success for {}",
            file.display()
        );
        let post_head = agent_doc_git_io::revision::show_head(file)?;
        anyhow::ensure!(
            post_head.as_deref() == Some(head.as_str()),
            "historical response recovery changed the session document in HEAD for {}",
            file.display()
        );
        let indexed = agent_doc_archive_io::indexed_response_ids(file)?;
        anyhow::ensure!(
            affected.is_subset(&indexed),
            "historical response recovery commit omitted referenced response id(s): {}",
            affected
                .difference(&indexed)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
        if in_submodule {
            update_parent_submodule_pointer(&super_root, &git_root, &msg)?;
        }
        agent_doc_archive_io::record_exchange_archive_receipt(file)?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "historical_response_evidence_restored file={} ids={} proof=git_history_inline_response",
                file.display(),
                affected.into_iter().collect::<Vec<_>>().join(",")
            ),
        );
        Ok(true)
    })
}

/// Write a queue response-projection repair over the document it was derived
/// from. `false` when another writer changed the document first.
///
/// The repair is then left to the next run instead of being derived again:
/// this caller commits the whole document, and must not commit text that
/// arrived while it ran.
fn write_queue_response_repair(
    file: &Path,
    authority: &str,
    target: &str,
    operation: &str,
) -> Result<bool> {
    let written = commit_compared_write(file, authority, target, operation);
    agent_doc_document_realtime_io::invalidate_current_document_projection(file);
    match written {
        Err(error) if error.is::<agent_doc_effect_cas::LostWriteRace>() => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "commit_worktree_repair_skipped file={} operation={operation} reason=lost_write error={} (#q-e6af1a5b0ab5)",
                    file.display(),
                    format!("{error:#}").replace('\n', " | "),
                ),
            );
            Ok(false)
        }
        written => written.map(|()| true),
    }
}

/// Bring the baseline to a queue response-projection repair that HEAD now
/// holds.
///
/// The commit has landed, so a later change does not fail it. Newer text in the
/// document stays a diff against this baseline. When another commit already
/// moved HEAD on, the baseline is that commit's to write.
fn checkpoint_committed_queue_response_repair(
    file: &Path,
    target: &str,
    operation: &str,
) -> Result<()> {
    #[cfg(test)]
    repair_race_tests::run_concurrent_writer(&format!("{operation}_committed"), file);
    let committed = agent_doc_git_io::transaction::normalize_session_document_content(target);
    if agent_doc_git_io::revision::show_head(file)?.as_deref() != Some(committed.as_str()) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_response_repair_checkpoint_skipped file={} operation={operation} reason=head_moved",
                file.display()
            ),
        );
        return Ok(());
    }
    agent_doc_snapshot_io::checkpoint_document_baseline(file, target, agent_doc_ops_log_io::log_op)
}

/// Collapse committed duplicate queue response projections to one canonical
/// response node and inert backlinks.
///
/// The pure projection preserves operator-authored descendants. Committed
/// duplicates are the proof boundary, while the deterministic repair is
/// applied to the current authority so newer operator/editor changes survive.
/// The result is recorded through the normal private-index CAS path.
pub fn canonicalize_and_commit_duplicate_queue_response_projections(file: &Path) -> Result<bool> {
    agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        let authority = commit_current_document_content(
            file,
            "canonicalize_duplicate_queue_response_projection_authority",
        )?;
        let disk = agent_doc_document_realtime_io::resolve_disk_current_document_content(
            file,
            "canonicalize_duplicate_queue_response_projection_disk",
        )?;
        if authority != disk {
            return Ok(false);
        }
        let Some(response_ids) = duplicate_queue_response_projection_plan(
            file,
            ResponseEvidencePlanObservation::Applying,
        )?
        else {
            return Ok(false);
        };
        let target =
            agent_doc_queue::queue_consume::canonicalize_duplicate_queue_response_projections(
                &authority,
            )?;
        if authority != target
            && !write_queue_response_repair(
                file,
                &authority,
                &target,
                "canonicalize_duplicate_queue_response_projection",
            )?
        {
            return Ok(false);
        }
        let repaired_authority = commit_current_document_content(
            file,
            "canonicalize_duplicate_queue_response_projection_repaired_authority",
        )?;
        let repaired_disk = agent_doc_document_realtime_io::resolve_disk_current_document_content(
            file,
            "canonicalize_duplicate_queue_response_projection_repaired_disk",
        )?;
        anyhow::ensure!(
            repaired_authority == target && repaired_disk == target,
            "duplicate queue response-projection migration for {} did not converge authority and disk on the exact repair",
            file.display(),
        );

        let (super_root, resolved) = resolve_to_git_root(file)?;
        let (git_root, in_submodule) = narrow_to_submodule(&super_root, &resolved);
        let relative_document = resolved
            .strip_prefix(&git_root)
            .unwrap_or(&resolved)
            .to_string_lossy()
            .replace('\\', "/");
        let message = agent_doc_archive_io::append_affected_id_trailers(
            "agent-doc: canonicalize duplicate queue response projections",
            &relative_document,
            response_ids.clone(),
            std::iter::empty(),
        );
        let commit_output = match agent_doc_git_io::ref_cas::drive_commit_transaction(
            &git_root,
            agent_doc_git_io::ref_cas::COMMIT_TRANSACTION_MAX_ATTEMPTS,
            &mut || {
                stage_and_commit_exact_paths_once(
                    &git_root,
                    &resolved,
                    Some(&target),
                    &[],
                    &message,
                )
            },
            &mut |retry, error| {
                pace_commit_transaction(
                    "duplicate response migration ",
                    "duplicate response migration",
                    retry,
                    error,
                )
            },
        ) {
            Ok(output) => output,
            Err(CommitTransactionError::RetryableIndexLock { phase, detail }) => {
                anyhow::bail!(
                    "git {phase} failed after duplicate response migration retries: {detail}"
                );
            }
            Err(CommitTransactionError::RetryableHeadMoved { detail }) => anyhow::bail!(
                "duplicate response migration failed after HEAD compare-and-swap retries: {detail}"
            ),
            Err(CommitTransactionError::IgnoredPath { path }) => anyhow::bail!(
                "refusing duplicate response migration for ignored untracked path {path}"
            ),
            Err(CommitTransactionError::Fatal(error)) => return Err(error),
        };
        anyhow::ensure!(
            commit_output.status.success(),
            "duplicate response migration update-ref did not report success for {}",
            file.display()
        );

        checkpoint_committed_queue_response_repair(
            file,
            &target,
            "canonicalize_duplicate_queue_response_projection",
        )?;
        if in_submodule {
            update_parent_submodule_pointer(&super_root, &git_root, &message)?;
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "duplicate_queue_response_projections_canonicalized_from_committed_binary_owned_projection file={} ids={} operator_descendants=preserved",
                file.display(),
                response_ids.into_iter().collect::<Vec<_>>().join(","),
            ),
        );
        Ok(true)
    })
}

/// Remove committed, binary-owned queue response projections whose response
/// evidence is no longer live, indexed, recoverable from Git, or pinned by a
/// decision.
///
/// This remains separate from duplicate canonicalization: these ids have no
/// durable response at all, so retaining even one queue node would be unsafe.
pub fn detach_and_commit_orphaned_queue_response_projections(file: &Path) -> Result<bool> {
    agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        let authority = commit_current_document_content(
            file,
            "detach_orphaned_queue_response_projection_authority",
        )?;
        let disk = agent_doc_document_realtime_io::resolve_disk_current_document_content(
            file,
            "detach_orphaned_queue_response_projection_disk",
        )?;
        if authority != disk {
            return Ok(false);
        }
        let Some(detached) = orphaned_queue_response_projection_plan(
            file,
            ResponseEvidencePlanObservation::Applying,
        )?
        else {
            return Ok(false);
        };
        let mut target = authority.clone();
        for response_id in &detached {
            target = agent_doc_queue::queue_consume::detach_struck_queue_response_projections(
                &target,
                &BTreeSet::from([response_id.clone()]),
            )?;
            anyhow::ensure!(
                !agent_doc_archive_io::extract_response_reference_ids(&target)
                    .contains(response_id),
                "orphaned queue response-projection detach for {} left response {} in current authority",
                file.display(),
                response_id,
            );
        }
        if authority != target
            && !write_queue_response_repair(
                file,
                &authority,
                &target,
                "detach_orphaned_queue_response_projection",
            )?
        {
            return Ok(false);
        }
        let repaired_authority = commit_current_document_content(
            file,
            "detach_orphaned_queue_response_projection_repaired_authority",
        )?;
        let repaired_disk = agent_doc_document_realtime_io::resolve_disk_current_document_content(
            file,
            "detach_orphaned_queue_response_projection_repaired_disk",
        )?;
        anyhow::ensure!(
            repaired_authority == target && repaired_disk == target,
            "orphaned queue response-projection detach for {} did not converge authority and disk on the exact repair",
            file.display(),
        );

        let (super_root, resolved) = resolve_to_git_root(file)?;
        let (git_root, in_submodule) = narrow_to_submodule(&super_root, &resolved);
        let relative_document = resolved
            .strip_prefix(&git_root)
            .unwrap_or(&resolved)
            .to_string_lossy()
            .replace('\\', "/");
        let message = agent_doc_archive_io::append_affected_id_trailers(
            "agent-doc: detach orphaned queue response projection",
            &relative_document,
            detached.clone(),
            std::iter::empty(),
        );
        let commit_output = match agent_doc_git_io::ref_cas::drive_commit_transaction(
            &git_root,
            agent_doc_git_io::ref_cas::COMMIT_TRANSACTION_MAX_ATTEMPTS,
            &mut || {
                stage_and_commit_exact_paths_once(
                    &git_root,
                    &resolved,
                    Some(&target),
                    &[],
                    &message,
                )
            },
            &mut |retry, error| {
                pace_commit_transaction(
                    "orphaned response detach ",
                    "orphaned response detach",
                    retry,
                    error,
                )
            },
        ) {
            Ok(output) => output,
            Err(CommitTransactionError::RetryableIndexLock { phase, detail }) => {
                anyhow::bail!("git {phase} failed after orphaned response detach retries: {detail}")
            }
            Err(CommitTransactionError::RetryableHeadMoved { detail }) => anyhow::bail!(
                "orphaned response detach failed after HEAD compare-and-swap retries: {detail}"
            ),
            Err(CommitTransactionError::IgnoredPath { path }) => {
                anyhow::bail!("refusing orphaned response detach for ignored untracked path {path}")
            }
            Err(CommitTransactionError::Fatal(error)) => return Err(error),
        };
        anyhow::ensure!(
            commit_output.status.success(),
            "orphaned response detach update-ref did not report success for {}",
            file.display()
        );

        checkpoint_committed_queue_response_repair(
            file,
            &target,
            "detach_orphaned_queue_response_projection",
        )?;
        if in_submodule {
            update_parent_submodule_pointer(&super_root, &git_root, &message)?;
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "orphaned_queue_response_projection_detached file={} ids={} proof=committed_struck_queue_projection_without_durable_response",
                file.display(),
                detached.into_iter().collect::<Vec<_>>().join(","),
            ),
        );
        Ok(true)
    })
}

/// How a closeout's delegation to the CP controller's `commit_document` ended.
#[derive(Debug)]
enum ControllerCommitAttempt<T> {
    /// The controller sealed the commit.
    Committed(T),
    /// No live editor authority to defer to; the local commit is authoritative.
    Headless,
    /// The controller could not seal it; the local commit path takes over.
    Fallback(anyhow::Error),
}

/// Budget a closing cycle gives the controller to accept its commit once the
/// live projection carrying the cycle's own late writes has landed.
const CONTROLLER_PROJECTION_WAIT: std::time::Duration = OWNED_DELIVERY_WAIT;
const CONTROLLER_PROJECTION_SLICE: std::time::Duration = OWNED_DELIVERY_SLICE;
/// Spin guard between two controller asks when the delivery frontier reports
/// converged without moving. The editor's native save has no event stream into
/// this process: the controller observes it only through its readiness probe
/// (`controller_commit_projection_pending ... request_sent=false`), so the ask
/// itself is the observation and this pause only keeps it from hot-looping.
const CONTROLLER_PROJECTION_CONVERGED_BACKOFF: std::time::Duration =
    std::time::Duration::from_millis(100);

/// Delegate the commit to the controller, and while the closing cycle owns the
/// document, order it after the cycle's own late projections.
///
/// On 2026-10-20 (`tasks/agent-doc/agent-doc-bugs.md`, `cycle-1792520608189`)
/// the controller refused a `respond --stream --done ... --status ...` closeout
/// because the editor had not saved the converged canonical. The caller fell
/// straight back to its local commit, which sealed the response two seconds
/// before the cycle's held-back `--status` and its answered free-text strikes
/// landed through the live editor; the terminal retry then refused that drift
/// as an unanswered typed-component edit. The controller's refusal is the
/// receipt gate (disk projection saved, strike application receipt matched),
/// so an open cycle awaits the delivery frontier and asks again instead of
/// sealing around it. The composed late-projection proof in
/// `commit_with_ports_outcome` stays as the backstop for a budget that runs
/// out, and a document without an open cycle keeps the immediate fallback.
fn commit_via_controller_awaiting_live_projection(
    file: &Path,
) -> ControllerCommitAttempt<
    agent_doc_controller_io::project_controller::ControllerCommitDocumentOutcome,
> {
    let may_await = open_cycle_owns_closeout_commit(file);
    let authoritative_compaction = authoritative_compaction_commit_enabled();
    let mut seen_version: Option<u64> = None;
    retry_controller_commit_awaiting_projection(
        CONTROLLER_PROJECTION_WAIT,
        may_await,
        || {
            agent_doc_controller_io::project_controller::commit_document_via_controller(
                file,
                authoritative_compaction,
            )
        },
        agent_doc_controller_io::project_controller::controller_commit_refusal_awaits_projection,
        |slice| {
            let observed = match seen_version {
                Some(after) => {
                    agent_doc_controller_io::project_controller::await_delivery_convergence_change_for_file(
                        file, after, slice,
                    )
                }
                None => agent_doc_controller_io::project_controller::await_delivery_convergence_for_file(
                    file, slice,
                ),
            };
            let advanced = match observed {
                Ok(Some(status)) => {
                    let advanced = seen_version != Some(status.version) || !status.converged;
                    seen_version = Some(status.version);
                    advanced
                }
                Ok(None) => false,
                Err(err) => {
                    eprintln!(
                        "[commit] warning: could not await the live projection for {}: {err:#}",
                        file.display()
                    );
                    false
                }
            };
            if !advanced {
                std::thread::sleep(CONTROLLER_PROJECTION_CONVERGED_BACKOFF);
            }
        },
        |event| agent_doc_ops_log_io::log_op(file, &format!("{event} file={}", file.display())),
    )
}

/// Whether an open cycle (not committed, not abandoned) owns the commit, so its
/// own late projections must land before it seals.
fn open_cycle_owns_closeout_commit(file: &Path) -> bool {
    match agent_doc_cycle_state_io::load(file) {
        Ok(state) => state.is_some_and(|state| state.is_open()),
        Err(err) => {
            eprintln!(
                "[commit] warning: could not read the cycle state for {}; committing without awaiting its late projections: {err:#}",
                file.display()
            );
            false
        }
    }
}

/// The I/O-free core of [`commit_via_controller_awaiting_live_projection`].
///
/// `attempt` asks the controller to commit (`Ok(None)` = headless). An error
/// `awaits_projection` classifies as "the live projection has not landed" is
/// awaited with `wait` and asked again while `may_await` and the budget allow;
/// any other error, or an exhausted budget, hands the commit to the local path.
fn retry_controller_commit_awaiting_projection<T>(
    budget: std::time::Duration,
    may_await: bool,
    mut attempt: impl FnMut() -> Result<Option<T>>,
    awaits_projection: impl Fn(&anyhow::Error) -> bool,
    mut wait: impl FnMut(std::time::Duration),
    mut log: impl FnMut(String),
) -> ControllerCommitAttempt<T> {
    let started = std::time::Instant::now();
    let deadline = started + budget;
    // `#implementlazilyowned` (plan step 8): each controller ask is one
    // Lazily-claimed attempt (its attempt number is `asks`). A refusal that
    // awaits the live projection is `Retryable`; the delivery wait runs between
    // attempts. Any other refusal, or the exhausted budget, is the local
    // fallback, unchanged.
    let drive = agent_doc_effect_cas::drive_effect_epochs(
        "controller-commit-live-projection",
        "live-projection-pending",
        u32::MAX,
        &mut |claimed| {
            let asks = claimed.attempt;
            let err = match attempt() {
                Ok(Some(outcome)) => {
                    if asks > 1 {
                        log(format!(
                            "controller_commit_live_projection_landed asks={asks} waited_ms={}",
                            started.elapsed().as_millis()
                        ));
                    }
                    return Ok(agent_doc_effect_cas::EpochStep::Applied {
                        receipt: ControllerCommitAttempt::Committed(outcome),
                        authority: "live-projection-landed".to_string(),
                    });
                }
                Ok(None) => {
                    return Ok(agent_doc_effect_cas::EpochStep::Applied {
                        receipt: ControllerCommitAttempt::Headless,
                        authority: "headless".to_string(),
                    });
                }
                Err(err) => err,
            };
            if !awaits_projection(&err) || !may_await {
                return Err(err);
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                log(format!(
                    "controller_commit_live_projection_wait_exhausted asks={asks} waited_ms={} recovery=local_commit_then_composed_late_projection_proof",
                    started.elapsed().as_millis()
                ));
                return Err(err);
            }
            log(format!(
                "controller_commit_awaiting_live_projection asks={asks} waited_ms={}",
                started.elapsed().as_millis()
            ));
            Ok(agent_doc_effect_cas::EpochStep::Retryable(remaining))
        },
        &mut |_, remaining| {
            wait((*remaining).min(CONTROLLER_PROJECTION_SLICE));
            Ok(agent_doc_effect_cas::Pace::Continue)
        },
    );
    match drive {
        Ok(agent_doc_effect_cas::EpochDrive::Applied(outcome)) => outcome,
        Ok(
            agent_doc_effect_cas::EpochDrive::Exhausted { attempts, .. }
            | agent_doc_effect_cas::EpochDrive::Stopped {
                attempt: attempts, ..
            },
        ) => ControllerCommitAttempt::Fallback(anyhow::anyhow!(
            "controller commit stopped after {attempts} ask(s)"
        )),
        Err(err) => ControllerCommitAttempt::Fallback(err),
    }
}

pub fn commit_with_outcome(file: &Path) -> Result<CommitOutcome> {
    agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        commit_with_outcome_scoped(file)
    })
}

/// `#trackedworkdropped`: a cycle whose closeout requested tracked-work
/// mutations that were neither applied nor retained for later delivery — the
/// tracked-work half was rejected — observed before the commit runs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UnlandedTrackedWorkHalf {
    cycle_id: String,
    /// The captured plan's mutations, when the capture is still recorded.
    lost: Vec<String>,
}

/// Pure decision: does this cycle state describe a closeout whose tracked-work
/// half never landed and never will without a rerun?
///
/// A retained envelope still lands once delivery converges, an applied one has
/// landed, and a closed cycle was already reported by the commit that closed it.
fn tracked_work_half_unlanded(
    cycle_open: bool,
    requested: bool,
    applied: bool,
    retained: bool,
) -> bool {
    cycle_open && requested && !applied && !retained
}

fn observe_unlanded_tracked_work_half(file: &Path) -> Option<UnlandedTrackedWorkHalf> {
    let state = match agent_doc_cycle_state_io::load(file) {
        Ok(state) => state?,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "commit_tracked_work_half_probe_failed file={} error={}",
                    file.display(),
                    format!("{err:#}").replace('\n', "\\n")
                ),
            );
            return None;
        }
    };
    if !tracked_work_half_unlanded(
        state.is_open(),
        state.requested_tracked_work_mutations,
        state.tracked_work_mutations_applied,
        state.tracked_work_mutations_retained,
    ) {
        return None;
    }
    let capture = agent_doc_cycle_state_io::load_projected_retained_captured_response(file)
        .ok()
        .flatten()
        .filter(|capture| capture.cycle_id == state.cycle_id)
        .or_else(|| {
            state.capture_id.as_deref().and_then(|capture_id| {
                agent_doc_cycle_state_io::load_projected_captured_response(file, capture_id)
                    .ok()
                    .flatten()
            })
        });
    let lost = capture
        .and_then(|capture| capture.mutation_plan_json)
        .and_then(|plan| {
            serde_json::from_str::<agent_doc_write_command_io::CapturedCloseoutMutationPlan>(&plan)
                .ok()
        })
        .map(|plan| plan.mutation_summary())
        .unwrap_or_default();
    Some(UnlandedTrackedWorkHalf {
        cycle_id: state.cycle_id,
        lost,
    })
}

/// The operator-facing report for a commit that landed a response without its
/// tracked-work half. Pure so the wording is pinned by a unit test.
fn unlanded_tracked_work_half_report(file: &Path, half: &UnlandedTrackedWorkHalf) -> String {
    let lost = if half.lost.is_empty() {
        "the captured mutation plan is no longer recorded; check this cycle's \
         `--backlog-add` / `--todo-add` / `--done` flags in the transcript"
            .to_string()
    } else {
        half.lost
            .iter()
            .map(|line| format!("\n    {line}"))
            .collect::<String>()
    };
    format!(
        "[commit] WARNING: committed the response for {} WITHOUT its tracked-work half — cycle \
         `{}` requested tracked-work mutations that were rejected and never applied, so none of \
         them are in the document or this commit. Re-apply them with `agent-doc write {} \
         --backlog-only --commit <flags>` (fix the rejected item first). Lost mutations: {lost} \
         (#trackedworkdropped)",
        file.display(),
        half.cycle_id,
        file.display(),
    )
}

fn report_unlanded_tracked_work_half(file: &Path, half: Option<UnlandedTrackedWorkHalf>) {
    let Some(half) = half else {
        return;
    };
    eprintln!("{}", unlanded_tracked_work_half_report(file, &half));
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "commit_landed_response_without_tracked_work_half file={} cycle_id={} lost={}",
            file.display(),
            half.cycle_id,
            half.lost.len()
        ),
    );
}

fn commit_with_outcome_scoped(file: &Path) -> Result<CommitOutcome> {
    commit_with_outcome_scoped_with_fence(file, None)
}

fn commit_with_outcome_under_closeout_owner(
    file: &Path,
    fence: &agent_doc_controller_io::project_controller::CloseoutOwnerCapability,
) -> Result<CommitOutcome> {
    agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        commit_with_outcome_scoped_with_fence(file, Some(fence))
    })
}

fn commit_with_outcome_scoped_with_fence(
    file: &Path,
    closeout_owner_fence: Option<
        &agent_doc_controller_io::project_controller::CloseoutOwnerCapability,
    >,
) -> Result<CommitOutcome> {
    // `#trackedworkdropped`: a recovery `commit` after a rejected tracked-work
    // half used to land the response silently while every `--backlog-add` /
    // `--todo-add` in the closeout was lost. Observe the half BEFORE the commit
    // (the commit closes the cycle) and report it once the commit lands.
    let unlanded_half = if controller_commit_in_progress() {
        None
    } else {
        observe_unlanded_tracked_work_half(file)
    };
    let outcome = commit_with_outcome_scoped_inner(file, closeout_owner_fence)?;
    if outcome.did_commit {
        report_unlanded_tracked_work_half(file, unlanded_half);
    }
    Ok(outcome)
}

fn commit_with_outcome_scoped_inner(
    file: &Path,
    closeout_owner_fence: Option<
        &agent_doc_controller_io::project_controller::CloseoutOwnerCapability,
    >,
) -> Result<CommitOutcome> {
    if !controller_commit_in_progress() {
        let _ =
            agent_doc_controller_io::project_controller::recycle_stale_supervisor_for_turn_stage(
                file,
                "commit_start",
            );
    }
    // `#cp-commit`: when a live editor owns the document, delegate the git commit
    // to the CP controller — the authoritative owner of the converged relay
    // canonical — so it commits IN-PROCESS where its canonical is authority,
    // instead of the CLI failing closed as a non-authoritative replica
    // (`editor is the current authority ... was not used as commit authority`).
    // Skipped when already executing inside the controller (avoids socket
    // re-entry/deadlock) or under a `--force-disk` operator override. The client
    // returns `Ok(None)` for a headless document (no editor authority to defer to),
    // and any delegation error falls through to the local path, which keeps the
    // existing fail-closed safety.
    if closeout_owner_fence.is_none()
        && !controller_commit_in_progress()
        && !force_disk_commit_resolution_enabled()
    {
        match commit_via_controller_awaiting_live_projection(file) {
            ControllerCommitAttempt::Committed(outcome) => {
                return Ok(CommitOutcome {
                    did_commit: outcome.did_commit,
                    vcs_refresh_signaled: outcome.vcs_refresh_signaled,
                });
            }
            ControllerCommitAttempt::Headless => {}
            ControllerCommitAttempt::Fallback(err) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "commit_document_via_controller_error file={} error={} recovery=local_commit",
                        file.display(),
                        format!("{err:#}").replace('\n', "\\n")
                    ),
                );
            }
        }
    }
    let post_commit_cleanup = RuntimePostCommitCleanupEffects {
        closeout_owner_fence,
    };
    commit_with_ports_outcome(
        CommitCoordinatorPorts {
            pre_stage_repair: &COMMIT_PRE_STAGE_REPAIR_EFFECTS,
            commit_result_reporting: &COMMIT_RESULT_REPORTING_EFFECTS,
            capture_materialization_guard: &CAPTURE_MATERIALIZATION_GUARD_EFFECTS,
            guard_marker_cleanup: &GUARD_MARKER_CLEANUP_EFFECTS,
            live_buffer_guard: &LIVE_BUFFER_GUARD_EFFECTS,
            boundary_reposition: &BOUNDARY_REPOSITION_EFFECTS,
            boundary_invariant: &BOUNDARY_INVARIANT_EFFECTS,
            transient_cleanup: &TRANSIENT_CLEANUP_EFFECTS,
            post_commit_cleanup: &post_commit_cleanup,
            queue_consume_write:
                &agent_doc_document_realtime_io::RUNTIME_QUEUE_CONSUME_WRITEBACK_EFFECTS,
            write_convergence: &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
            closeout_owner_fence,
        },
        file,
    )
}

pub fn commit_with_outcome_for_authority(file: &Path, force_disk: bool) -> Result<CommitOutcome> {
    with_force_disk_commit_resolution(force_disk, || commit_with_outcome(file))
}

fn with_force_disk_commit_resolution<T>(
    force_disk: bool,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if !force_disk {
        return f();
    }
    FORCE_DISK_COMMIT_RESOLUTION.with(|slot| {
        let previous = slot.replace(true);
        let result = f();
        slot.set(previous);
        result
    })
}

fn force_disk_commit_resolution_enabled() -> bool {
    FORCE_DISK_COMMIT_RESOLUTION.with(Cell::get)
}

/// Commit the closeout of an authoritative compaction. Same as
/// [`commit_with_outcome`], but marks the commit so the committed-historical
/// response-patchback guard does not refuse the compacted document when HEAD
/// still carries the `### Re:` turns the compaction just archived. Use ONLY from
/// the compaction closeout, which archives the dropped turns first and verifies
/// HEAD landed the compacted content afterward.
pub fn commit_with_authoritative_compaction(file: &Path) -> Result<CommitOutcome> {
    AUTHORITATIVE_COMPACTION_COMMIT.with(|slot| {
        let previous = slot.replace(true);
        let result = commit_with_outcome(file);
        slot.set(previous);
        result
    })
}

fn authoritative_compaction_commit_enabled() -> bool {
    AUTHORITATIVE_COMPACTION_COMMIT.with(Cell::get)
}

/// An authoritative compact must not close a turn whose unresolved exchange
/// text is still live. That text may still sit after the boundary, or the
/// live projection may already have carried it above a terminal boundary
/// while the committed snapshot omitted it. The closeout string can be the
/// snapshot; the relay is the live surface, and disk is only a fallback when
/// the relay has no current text. A document whose live exchange matches the
/// snapshot still closes.
fn compaction_preserves_open_turn(file: &Path, live: Option<&str>) -> bool {
    if !authoritative_compaction_commit_enabled() {
        return false;
    }
    if !agent_doc_cycle_state_io::load(file)
        .ok()
        .flatten()
        .is_some_and(|state| state.is_open())
    {
        return false;
    }
    let snapshot = agent_doc_snapshot_io::load_document_baseline(file)
        .ok()
        .flatten();
    let snapshot = snapshot.as_deref();
    if live.is_some_and(|text| live_surface_keeps_open_exchange_turn(snapshot, text)) {
        return true;
    }
    match agent_doc_crdt_relay_io::current_text_for_file_nonblocking(file) {
        Ok(agent_doc_crdt_relay_io::CurrentText::Current { text, .. }) => {
            live_surface_keeps_open_exchange_turn(snapshot, &text)
        }
        Ok(_) | Err(_) => std::fs::read_to_string(file)
            .ok()
            .is_some_and(|disk| live_surface_keeps_open_exchange_turn(snapshot, &disk)),
    }
}

fn live_surface_keeps_open_exchange_turn(snapshot: Option<&str>, live: &str) -> bool {
    if exchange_has_live_post_boundary_text(live) {
        return true;
    }
    let Some(snapshot) = snapshot else {
        return false;
    };
    let (Some(live_body), Some(snapshot_body)) = (
        exchange_body_without_boundary(live),
        exchange_body_without_boundary(snapshot),
    ) else {
        return false;
    };
    let live_body = live_body.trim();
    let snapshot_body = snapshot_body.trim();
    !snapshot_body.is_empty() && live_body != snapshot_body && live_body.contains(snapshot_body)
}

fn exchange_body_without_boundary(content: &str) -> Option<String> {
    let components = agent_doc_element::element::parse(content).ok()?;
    let exchange = components
        .iter()
        .find(|component| component.name == "exchange")?;
    let mut kept = String::new();
    for line in exchange.content(content).lines() {
        if line.starts_with("<!-- agent:boundary:") {
            continue;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    Some(kept)
}

fn exchange_has_live_post_boundary_text(content: &str) -> bool {
    let Ok(components) = agent_doc_element::element::parse(content) else {
        return false;
    };
    let Some(exchange) = components
        .iter()
        .find(|component| component.name == "exchange")
    else {
        return false;
    };
    let body = exchange.content(content);
    if agent_doc_document::compact_projection::boundary_marker_line(body).is_none() {
        return false;
    }
    let (_, after) =
        agent_doc_document::compact_projection::split_component_content_at_boundary(body);
    !after.trim().is_empty()
}

/// Run `f` (the actual git commit) marked as executing inside the CP controller,
/// so the commit does not re-delegate to the controller socket and treats the
/// relay barrier as pre-converged. The binary wires this around the
/// `commit_document` runtime effect (`agent-doc-commit-io` cannot be called from
/// `agent-doc-controller-io` directly — it depends on it). Restores `AUTHORITATIVE_COMPACTION_COMMIT`
/// too when `authoritative_compaction` is requested.
pub fn commit_document_in_controller(
    file: &Path,
    authoritative_compaction: bool,
) -> Result<CommitOutcome> {
    CONTROLLER_COMMIT_IN_PROGRESS.with(|slot| {
        let previous = slot.replace(true);
        let result = if authoritative_compaction {
            commit_with_authoritative_compaction(file)
        } else {
            commit_with_outcome(file)
        };
        slot.set(previous);
        result
    })
}

fn controller_commit_in_progress() -> bool {
    CONTROLLER_COMMIT_IN_PROGRESS.with(Cell::get)
}

pub(crate) fn commit_current_document_content(file: &Path, source: &str) -> Result<String> {
    if force_disk_commit_resolution_enabled() {
        std::fs::read_to_string(file)
            .with_context(|| format!("{source}: failed to read {}", file.display()))
    } else if controller_commit_in_progress()
        && let Some(content) = controller_local_relay_content(file, source)?
    {
        Ok(content)
    } else {
        agent_doc_document_realtime_io::try_resolve_current_document_content(file, source)
    }
}

/// HEAD plus attested completion cells and queue-response records from
/// `authority` and, when disk is ahead of that cut, from disk.
///
/// `None` when that feedback is absent, or when the authority exchange still
/// carries response prose the digest does not attest. Other components are
/// not copied: a queue edit beside the feedback stays out of the candidate.
fn attested_feedback_candidate(file: &Path, snapshot: &str, authority: &str) -> Option<String> {
    let mut source = authority.to_string();
    if let Ok(disk) = std::fs::read_to_string(file)
        && let Some(from_disk) =
            agent_doc_document::queue_response_record::merge_missing_attested_queue_feedback(
                &source, &disk,
            )
    {
        source = from_disk;
    }
    let candidate =
        agent_doc_document::queue_response_record::merge_missing_attested_queue_feedback(
            snapshot, &source,
        )?;
    let stripped =
        agent_doc_document::queue_response_record::strip_attested_queue_feedback_absent_from(
            authority, snapshot,
        );
    let baseline_exchange =
        agent_doc_turn::document_drift::extract_normalized_exchange_body(snapshot);
    let stripped_exchange =
        agent_doc_turn::document_drift::extract_normalized_exchange_body(&stripped);
    let unattested_exchange = match (baseline_exchange, stripped_exchange) {
        (Some(baseline), Some(current)) => {
            exchange_nonblank_lines(&current) != exchange_nonblank_lines(&baseline)
        }
        _ => stripped != snapshot,
    };
    if unattested_exchange {
        return None;
    }
    Some(candidate)
}

fn exchange_nonblank_lines(body: &str) -> Vec<String> {
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Restores the pre-adopt baseline unless this commit's git transaction lands.
///
/// The candidate is checkpointed before the pre-stage guards so boundary
/// reposition reloads it. If this commit does not land, put that baseline
/// back so the next pass starts from the snapshot that still matches HEAD.
/// A crash skips this restore; the idle predicate still retries a baseline
/// that is only attested feedback ahead of HEAD.
struct AttestedBaselineRestore {
    file: std::path::PathBuf,
    previous: String,
    armed: bool,
}

impl AttestedBaselineRestore {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AttestedBaselineRestore {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Err(error) = agent_doc_snapshot_io::checkpoint_document_baseline(
            &self.file,
            &self.previous,
            agent_doc_ops_log_io::log_op,
        ) {
            eprintln!(
                "[commit] failed to restore baseline after attested feedback did not land: {error:#}"
            );
        }
    }
}

fn adopt_attested_queue_feedback_ahead_of_head(
    file: &Path,
    snapshot_content: &mut Option<String>,
    file_content: &str,
    snapshot_matches_head: &mut bool,
) -> Result<()> {
    if authoritative_compaction_commit_enabled() || !*snapshot_matches_head {
        return Ok(());
    }
    let Some(snapshot) = snapshot_content.as_deref() else {
        return Ok(());
    };
    let Some(candidate) = attested_feedback_candidate(file, snapshot, file_content) else {
        return Ok(());
    };
    let partial = normalize_transient_agent_doc_markers(&candidate)
        != normalize_transient_agent_doc_markers(file_content);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "commit_adopted_attested_queue_feedback file={} basis=binary_attested_exchange partial={partial} snap_len={} candidate_len={} file_len={}",
            file.display(),
            snapshot.len(),
            candidate.len(),
            file_content.len(),
        ),
    );
    agent_doc_snapshot_io::checkpoint_document_baseline(
        file,
        &candidate,
        agent_doc_ops_log_io::log_op,
    )?;
    *snapshot_content = Some(candidate);
    *snapshot_matches_head = false;
    Ok(())
}

fn adopt_pending_completion_cells_from_disk(file: &Path, current: &mut String, stage: &str) {
    let Ok(disk_content) = std::fs::read_to_string(file) else {
        return;
    };
    let stripped = agent_doc_document::subagent_completion::strip_completion_cells_absent_from(
        &disk_content,
        current,
    );
    let normalized_nonblank = |content: &str| {
        agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(content)
            .lines()
            .filter(|line| {
                !line.trim().is_empty() && !line.trim().starts_with("<!-- agent:boundary:")
            })
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let pending_cells_only =
        agent_doc_document::subagent_completion::only_pending_completion_cells_between(
            current,
            &disk_content,
        ) || (stripped != disk_content
            && normalized_nonblank(current) == normalized_nonblank(&stripped));
    let pending_cells_plus_active = stripped != disk_content
        && agent_doc_work_projection::reconcile_managed_active_items_for(file, &stripped)
            .ok()
            .flatten()
            .is_some_and(|reconciled| {
                normalized_nonblank(&reconciled) == normalized_nonblank(current)
            });
    if !pending_cells_only && !pending_cells_plus_active {
        return;
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "commit_adopted_pending_completion_cells file={} stage={} basis=binary_attested_disk_delta active_projection={}",
            file.display(),
            stage,
            pending_cells_plus_active,
        ),
    );
    if let Some(merged) =
        agent_doc_document::subagent_completion::merge_missing_attested_completion_cells(
            current,
            &disk_content,
        )
    {
        *current = merged;
    }
}

fn guard_committable_document_content(file: &Path, content: &str, stage: &str) -> Result<()> {
    if let Some(reason) = agent_doc_element::element::structural_corruption_reason(content) {
        anyhow::bail!(
            "commit refused structurally corrupt document {} at {} ({reason})",
            file.display(),
            stage,
        );
    }
    agent_doc_template::guard_no_conversation_content_inside_tracked_components(content)
        .with_context(|| {
            // GH #86: a refusal with no remedy strands the open cycle forever.
            let remedy = match agent_doc_template::repair_response_welded_inside_backlog_item(
                content,
            ) {
                Ok(Some(_)) => format!(
                    "; run `agent-doc repair {}` to move the response welded into `agent:backlog` back into `agent:exchange`",
                    file.display()
                ),
                Ok(None) => String::new(),
                Err(err) => format!("; backlog weld repair is unavailable: {err:#}"),
            };
            format!(
                "commit refused semantically corrupt document {} at {stage}{remedy}",
                file.display()
            )
        })
}

/// A CP-owned commit runs in the same process as the authoritative relay. The
/// `commit_document` RPC handler has already crossed the commit barrier before
/// entering this scope, so asking the controller socket for the same canonical
/// again only queues a request back into ourselves. A normal commit performs
/// several current-document reads; avoiding those re-entrant RPCs removes their
/// cumulative timeout/queue latency while preserving the existing resolver as
/// the fallback when the local relay is unexpectedly unavailable.
fn controller_local_relay_content(file: &Path, source: &str) -> Result<Option<String>> {
    match controller_local_relay_text(agent_doc_crdt_relay_io::current_text_for_file(file)?) {
        Some(text) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "controller_commit_current_text_local file={} source={} len={}",
                    file.display(),
                    source,
                    text.len()
                ),
            );
            Ok(Some(text))
        }
        None => Ok(None),
    }
}

fn controller_local_relay_text(current: agent_doc_crdt_relay_io::CurrentText) -> Option<String> {
    match current {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => Some(text),
        agent_doc_crdt_relay_io::CurrentText::Detached
        | agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica
        | agent_doc_crdt_relay_io::CurrentText::EditorSyncPending => None,
    }
}

/// Write a repair of this commit only over `expected`, the text it was derived
/// from. A lost comparison is [`agent_doc_effect_cas::LostWriteRace`] and has
/// written nothing.
///
/// The structure of `content` is not checked: these repairs also run on
/// documents whose markers are already damaged.
fn commit_compared_write(file: &Path, expected: &str, content: &str, source: &str) -> Result<()> {
    #[cfg(test)]
    repair_race_tests::run_concurrent_writer(source, file);
    if force_disk_commit_resolution_enabled() {
        // Keep post-commit boundary and transient-marker cleanup in the same
        // durable force-disk lineage. A raw filesystem write here used to leave
        // Lazily pointing at the pre-cleanup boundary, so a later JetBrains
        // reconnect could restore stale canonical text and restart turn churn.
        return agent_doc_document_realtime_io::atomic_write_force_disk_if_current_through_authority(
            file, content, expected, source,
        );
    }
    // An attached editor's write is merged with newer typing instead of
    // compared. Compare here first, so a repair that replaces a component is
    // derived again; only typing during the write itself is merged.
    agent_doc_document_realtime_io::invalidate_current_document_projection(file);
    let current = commit_current_document_content(file, source)?;
    if current != expected {
        return Err(agent_doc_effect_cas::LostWriteRace {
            message: format!(
                "{source}: {} changed after the repair was derived",
                file.display()
            ),
            current_hash: agent_doc_hash::content_hash(&current),
        }
        .into());
    }
    agent_doc_document_realtime_io::atomic_write_rebased_unvalidated_through_authority(
        file, expected, content, source,
    )
}

/// `#q-e6af1a5b0ab5`: derive one worktree repair from the current document and
/// write it only over that text.
///
/// A lost write is derived again within the budget of `rederive_on_lost_write`
/// and is then skipped with an op-log line, because no repair here decides
/// what the commit records. Any other write error is returned unchanged.
fn repair_commit_worktree(
    file: &Path,
    operation: &str,
    derive: &mut dyn FnMut(&str) -> Result<Option<String>>,
) -> Result<WorktreeRepair> {
    let repaired =
        agent_doc_element_backlog_io::backlog_cmd::rederive_on_lost_write(file, operation, || {
            agent_doc_document_realtime_io::invalidate_current_document_projection(file);
            let current = commit_current_document_content(file, operation)?;
            let mut with_pending_cells = current.clone();
            adopt_pending_completion_cells_from_disk(file, &mut with_pending_cells, operation);
            let Some(target) = derive(&with_pending_cells)? else {
                return Ok(WorktreeRepair::Unneeded(with_pending_cells));
            };
            commit_compared_write(file, &current, &target, operation)?;
            Ok(WorktreeRepair::Applied(target))
        });
    match repaired {
        Err(error) if error.is::<agent_doc_effect_cas::LostWriteRace>() => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "commit_worktree_repair_skipped file={} operation={operation} reason=lost_write error={} (#q-e6af1a5b0ab5)",
                    file.display(),
                    format!("{error:#}").replace('\n', " | "),
                ),
            );
            Ok(WorktreeRepair::Skipped)
        }
        repaired => repaired,
    }
}

/// `#retainedmutdrop`: whether this cycle's own recorded tracked-work mutations
/// are still missing from `disk_content`.
///
/// Shared with `session-check` through the one predicate in `agent-doc-turn`, so
/// the two commands cannot drift back into contradicting each other the way
/// `#strandedremedydeadlock` describes.
fn unlanded_own_tracked_work(file: &Path, disk_content: &str) -> bool {
    agent_doc_cycle_state_io::load(file)
        .ok()
        .flatten()
        .is_some_and(|state| {
            agent_doc_turn::write_ownership::recorded_tracked_work_is_unlanded(
                agent_doc_turn::write_ownership::RecordedTrackedWork {
                    done_ids: &state.pending_done_ids,
                    added_ids: &state.pending_added_ids,
                    // `#mutprovenancepreresponse`: intent recorded BEFORE the
                    // response write, so a write that fails once the response
                    // has landed still proves the divergence is ours.
                    requested_done_ids: &state.requested_done_ids,
                    requested_added_ids: &state.requested_added_ids,
                    // `#mutplanwitness`: a gate/edit/reorder/status-only
                    // closeout has no id witness; ask the cycle whether its
                    // mutation envelope ever published.
                    requested_mutations: state.requested_tracked_work_mutations,
                    mutations_applied: state.tracked_work_mutations_applied,
                },
                disk_content,
            )
        })
}

fn commit_detect_bypassed_response_write(file: &Path) -> Result<Option<String>> {
    agent_doc_session_check_io::detect_bypassed_response_write_with_force_disk(
        file,
        force_disk_commit_resolution_enabled(),
    )
}

pub fn commit_with_ports_outcome<
    PreStageRepair,
    CommitResultReporting,
    CaptureMaterializationGuard,
    GuardMarkerCleanup,
    LiveBufferGuard,
    BoundaryReposition,
    BoundaryInvariant,
    TransientCleanup,
    PostCommitCleanup,
    QueueConsumeWrite,
    WriteConvergence,
>(
    ports: CommitCoordinatorPorts<
        '_,
        PreStageRepair,
        CommitResultReporting,
        CaptureMaterializationGuard,
        GuardMarkerCleanup,
        LiveBufferGuard,
        BoundaryReposition,
        BoundaryInvariant,
        TransientCleanup,
        PostCommitCleanup,
        QueueConsumeWrite,
        WriteConvergence,
    >,
    file: &Path,
) -> Result<CommitOutcome>
where
    PreStageRepair: agent_doc_git_io::pre_stage_repair::CommitPreStageRepairEffects,
    CommitResultReporting: agent_doc_git_io::commit_result_reporting::CommitResultReportingEffects,
    CaptureMaterializationGuard:
        agent_doc_git_io::capture_materialization_guard::CaptureMaterializationGuardEffects,
    GuardMarkerCleanup: agent_doc_git_io::guard_marker_cleanup::GuardMarkerCleanupEffects,
    LiveBufferGuard: agent_doc_git_io::live_buffer_guard::LiveBufferGuardEffects,
    BoundaryReposition: agent_doc_git_io::boundary_reposition::BoundaryRepositionEffects,
    BoundaryInvariant: agent_doc_git_io::boundary_invariant::BoundaryInvariantEffects,
    TransientCleanup: agent_doc_git_io::transient_cleanup::TransientCleanupEffects,
    PostCommitCleanup: agent_doc_git_io::post_commit_cleanup::PostCommitCleanupEffects,
    QueueConsumeWrite: agent_doc_queue_io::queue_consume::QueueConsumeWriteEffects,
    WriteConvergence: agent_doc_write_converge_io::EditorConvergenceEffects,
{
    let t_total = std::time::Instant::now();

    let (super_root, resolved) = resolve_to_git_root(file)?;
    let (git_root, in_submodule) = narrow_to_submodule(&super_root, &resolved);
    if in_submodule {
        eprintln!(
            "[commit] file is in submodule {} - running git ops there",
            git_root.display()
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "submodule_route file={} submodule={}",
                file.display(),
                git_root.display()
            ),
        );
    }
    let timestamp = chrono_timestamp();
    let mut msg = agent_doc_commit_message_for_file(file, &timestamp);

    let mut snapshot_content = agent_doc_snapshot_io::load_document_baseline(file)?;
    let mut file_content = commit_current_document_content(file, "commit_initial_current")
        .with_context(|| {
            format!(
                "commit failed to resolve current document content for {}",
                file.display()
            )
        })?;
    // `queue report-complete` can durably publish its binary-attested cell to
    // disk one controller edge before the relay's current cut observes it.
    // A following status-only commit must not stage a relay cut that silently
    // drops the worker's only in-document handoff. Import only completion cells
    // whose response digest and keyed marker prove binary ownership; every
    // unrelated authority byte remains untouched.
    adopt_pending_completion_cells_from_disk(file, &mut file_content, "initial_authority");
    guard_committable_document_content(file, &file_content, "initial_authority")?;
    let head_doc = agent_doc_git_io::revision::show_head(file)?;
    let rebased_snapshot = match snapshot_content.as_deref() {
        Some(snapshot) => {
            let (rebased, current) =
                rebase_snapshot_awaiting_owned_delivery(file, snapshot, file_content)?;
            file_content = current;
            rebased
        }
        None => None,
    };
    if let Some(rebased) = rebased_snapshot {
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &rebased,
            agent_doc_ops_log_io::log_op,
        )?;
        snapshot_content = Some(rebased);
    }
    let cycle_state_for_commit = agent_doc_cycle_state_io::load_with_closeout_projection(file)?;
    let active_response_body =
        captured_response_body_for_commit(file, cycle_state_for_commit.as_ref());
    // A retained historical capture is replay evidence, not an answer to a
    // newly typed prompt, even when its heading matches the new question.
    let uncommitted_response_body = active_response_body.as_deref().filter(|body| {
        !head_doc.as_deref().is_some_and(|head| {
            agent_doc_turn::response_replay::response_materialized_in_content(body, head)
        })
    });
    let captured_response_materialized = active_response_body.as_deref().is_some_and(|body| {
        agent_doc_turn::response_replay::response_materialized_in_content(body, &file_content)
    });
    let snapshot_matched_head_before_absorb = snapshot_content
        .as_deref()
        .zip(head_doc.as_deref())
        .is_some_and(|(snapshot, head)| strip_head_markers(snapshot) == head);
    let bypassed_response_write = snapshot_matched_head_before_absorb
        .then(|| commit_detect_bypassed_response_write(file))
        .transpose()?
        .flatten();
    let safe_out_of_band_mutation = snapshot_content
        .as_deref()
        .and_then(|snapshot| classify_safe_out_of_band_agent_doc_mutation(snapshot, &file_content));
    let safe_out_of_band_exchange_only = safe_out_of_band_mutation == Some("exchange");
    let only_heading_attribution_drift = head_doc.as_deref().is_some_and(|head| {
        normalize_post_commit_re_heading_drift(&file_content)
            == normalize_post_commit_re_heading_drift(head)
    });
    if let Some(marker) = bypassed_response_write
        && !safe_out_of_band_exchange_only
        && !only_heading_attribution_drift
        && !captured_response_materialized
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "commit_blocked_bypassed_patchback file={} basis=head marker={}",
                file.display(),
                marker.replace('\n', " ")
            ),
        );
        anyhow::bail!(
            "refusing to treat {} as already committed: found likely direct response patchback without agent-doc cycle: {}",
            file.display(),
            marker
        );
    }

    let turn_scope = agent_doc_turn_scope_io::load(file);
    let committed_historical_patchback =
        snapshot_content
            .as_deref()
            .zip(head_doc.as_deref())
            .map(|(snapshot, head)| {
                let mutation = classify_committed_historical_agent_doc_mutation(snapshot, head);
                (
                    mutation.or_else(|| {
                        has_blocking_non_exchange_component_drift(
                            snapshot,
                            head,
                            turn_scope.as_ref(),
                        )
                        .then_some("typed_component_drift")
                    }),
                    agent_doc_document_realtime::baseline_comparison::detect_bypassed_response_write_between(
                        snapshot, head,
                    ),
                )
            });
    let file_len = file_content.len();
    let snap_len = snapshot_content.as_ref().map(|s| s.len()).unwrap_or(0);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "commit_staging file={} snap_len={} file_len={}",
            file.display(),
            snap_len,
            file_len
        ),
    );
    if let Some(snapshot) = snapshot_content.as_deref()
        && let Some(recovered) = agent_doc_write_converge_io::try_auto_recover_live_prompt_drift(
            ports.write_convergence,
            file,
            snapshot,
            &file_content,
        )?
    {
        file_content = recovered;
        snapshot_content = agent_doc_snapshot_io::load_document_baseline(file)?;
    }
    // `#jb-compact-commit-left-uncommitted`: under an authoritative-compaction
    // commit the snapshot loaded above IS the freshly re-asserted compacted
    // content (`commit_compacted_authoritative` re-saved it before the Git-native
    // commit transaction). It legitimately differs from HEAD — dropping the archived `### Re:`
    // turns is the whole point of the commit — so the committed-historical drift
    // repair must NOT run here. It would classify the compacted snapshot as stale
    // exchange drift and revert it back to the pre-compact HEAD (observed live:
    // `repaired committed historical exchange drift` immediately followed by
    // `staged snapshot already matches HEAD`), leaving the "Compact Exchange left
    // uncommitted changes" desync that `verify_compact_head_landed` then reports.
    // Suppressing the repair here cannot hide a real miss: the compaction closeout
    // still fails closed via `verify_compact_head_landed` if HEAD does not land the
    // compacted content.
    let repaired_committed_historical = if authoritative_compaction_commit_enabled() {
        false
    } else if let Some(reason) =
        agent_doc_repair_io::repair_committed_historical_snapshot_drift(file)?
    {
        eprintln!(
            "[commit] repaired committed historical {} drift into snapshot for {}",
            reason,
            file.display()
        );
        snapshot_content = agent_doc_snapshot_io::load_document_baseline(file)?;
        true
    } else {
        false
    };

    let latest_converged_pending_write_hash =
        agent_doc_cycle_state_io::load_latest_converged_pending_write_hash(file)?;
    let ipc_snapshot_adoption_blocked = cycle_state_for_commit
        .as_ref()
        .is_some_and(|state| state.ipc_snapshot_adoption_blocked);
    let has_dropped_queue_prompt_evidence = cycle_state_for_commit
        .as_ref()
        .is_some_and(|state| !state.dropped_queue_prompts.is_empty());
    let active_response_target = uncommitted_response_body.and_then(|response_body| {
        agent_doc_turn::response_text::response_prompt_target_from_re_heading(response_body)
    });
    if ipc_snapshot_adoption_blocked
        && let Some(snapshot) = snapshot_content.as_deref()
        && live_prompt_drift_missing_response_with_unanswered_prompt_for_commit(
            snapshot,
            &file_content,
            active_response_target.as_deref(),
        )
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "commit_blocked_live_prompt_drift_user_prompt file={} old_snap_len={} new_snap_len={}",
                file.display(),
                snap_len,
                file_len
            ),
        );
        anyhow::bail!(
            "refusing to close {}: the recovery checkpoint contains a response that is missing from the visible file, and the visible exchange also contains a new unanswered prompt. Re-run preflight after preserving the visible prompt.",
            file.display()
        );
    }
    let reintroduced_reaped_ids = cycle_state_for_commit
        .as_ref()
        .map(|state| {
            state
                .reaped_pending_ids
                .iter()
                .cloned()
                .collect::<HashSet<_>>()
        })
        .map(|ids| detect_reintroduced_reaped_pending_ids(&file_content, &ids))
        .transpose()?
        .unwrap_or_default();
    if !reintroduced_reaped_ids.is_empty() {
        let refs = reintroduced_reaped_ids
            .iter()
            .map(|id| format!("#{}", id))
            .collect::<Vec<_>>()
            .join(", ");
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "commit_blocked_reintroduced_reaped_pending file={} ids={}",
                file.display(),
                refs
            ),
        );
        anyhow::bail!(
            "refusing to close {}: tracked backlog/icebox item(s) reaped earlier in this cycle reappeared in the live file: {}. Re-run preflight after resolving the stale local/editor rewrite",
            file.display(),
            refs
        );
    }

    let snapshot_matches_current_file = snapshot_content.as_deref().is_some_and(|snapshot| {
        snapshot == file_content
            || normalize_transient_agent_doc_markers(snapshot)
                == normalize_transient_agent_doc_markers(&file_content)
    });
    let current_file_hash = agent_doc_hash::content_hash(&file_content);
    let retained_pending_commit_reason = retained_pending_commit_proof(
        &current_file_hash,
        cycle_state_for_commit
            .as_ref()
            .and_then(|state| state.pending_only_commit_target_hash.as_deref()),
        latest_converged_pending_write_hash.as_deref(),
    );

    if !repaired_committed_historical
        && !snapshot_matches_current_file
        && !authoritative_compaction_commit_enabled()
        && let Some((Some(kind), Some(marker))) = committed_historical_patchback.as_ref()
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "commit_blocked_committed_historical_patchback file={} kind={} marker={}",
                file.display(),
                kind,
                marker.replace('\n', " ")
            ),
        );
        // Name the exact unblocker. The self-heal above
        // (`repair_committed_historical_snapshot_drift`) only rebases the snapshot
        // when the visible document normalizes equal to HEAD; once the live file
        // carries content BEYOND HEAD it declines, and refusing here is correct —
        // auto-adopting would drop that operator content. But the operator is then
        // left with an opaque refusal and has to know the recovery incantation,
        // which is the wedge they actually feel. `reset --from-current
        // --preserve-session` is non-destructive (it rebuilds the cold recovery
        // projections from the visible file and keeps session state), so it is
        // always the right next step here. Same convention as capture-io's
        // baseline-mismatch bail.
        anyhow::bail!(
            "refusing to auto-adopt committed historical response patchback for {}: HEAD contains an out-of-band {} mutation with response marker {}. The visible document has content beyond HEAD, so adopting HEAD would drop it. Rebuild the recovery projections from the visible file without clearing session state: `agent-doc reset --from-current --preserve-session {}` then `agent-doc commit {}`",
            file.display(),
            kind,
            marker,
            file.display(),
            file.display()
        );
    }

    if !authoritative_compaction_commit_enabled()
        && let Some(ref snapshot) = snapshot_content
        && snapshot != &file_content
        && let Some(reason) = retained_pending_commit_reason
    {
        eprintln!(
            "[commit] adopting exact binary-owned retained target for {} ({reason})",
            file.display()
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "snapshot_absorb file={} reason={} target_hash={} old_snap_len={} new_snap_len={}",
                file.display(),
                reason,
                current_file_hash,
                snap_len,
                file_len
            ),
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &file_content,
            agent_doc_ops_log_io::log_op,
        )?;
        snapshot_content = Some(file_content.clone());
    // `#jb-compact-commit-left-uncommitted`: same authoritative-compaction guard as
    // the historical-drift repair above. If the reliable-sync plane is still frozen
    // at the pre-compact canonical (fail-open `adopt_authoritative_text_for_file`
    // returned `Ok(None)`), `file_content` resolved through realtime authority can
    // still read pre-compact. Absorbing that into the authoritative compacted
    // snapshot would revert the commit surface, so skip the out-of-band absorb under
    // the compaction scope and let `verify_compact_head_landed` fail closed instead.
    } else if !authoritative_compaction_commit_enabled()
        && let Some(ref snapshot) = snapshot_content
        && snapshot != &file_content
        && !(repaired_committed_historical
            && snapshot
                .as_str()
                .eq(head_doc.as_deref().unwrap_or_default()))
        && let Some(reason) = classify_safe_out_of_band_agent_doc_mutation(snapshot, &file_content)
        // A status delta after the baseline has already reached HEAD is not a
        // generic snapshot adoption: it may be an operator edit. Leave it for
        // the exact cycle/ledger-derived late-projection proofs below.
        && !(snapshot_matched_head_before_absorb
            && reason.split('+').any(|part| part == "status"))
    {
        if reason.contains("exchange")
            && exchange_has_unanswered_disk_only_prompt_target_for_commit(
                snapshot,
                &file_content,
                active_response_target.as_deref(),
            )
        {
            let uncommitted_response_materialized = uncommitted_response_body.is_some_and(|body| {
                agent_doc_turn::response_replay::response_materialized_in_content(
                    body,
                    &file_content,
                )
            });
            if uncommitted_response_materialized {
                eprintln!(
                    "[commit] rebasing the captured response onto newer operator prompt drift for {}",
                    file.display()
                );
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "snapshot_rebased_onto_operator_prompt_current file={} reason={} old_snap_len={} new_snap_len={} captured_response_materialized=true",
                        file.display(),
                        reason,
                        snap_len,
                        file_len
                    ),
                );
                agent_doc_snapshot_io::checkpoint_document_baseline(
                    file,
                    &file_content,
                    agent_doc_ops_log_io::log_op,
                )?;
                snapshot_content = Some(file_content.clone());
            } else {
                eprintln!(
                    "[commit] leaving out-of-band exchange prompt drift unabsorbed for {}",
                    file.display()
                );
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "snapshot_absorb_skipped_prompt_target file={} reason={} old_snap_len={} new_snap_len={} uncommitted_response_materialized=false",
                        file.display(),
                        reason,
                        snap_len,
                        file_len
                    ),
                );
            }
        } else if ipc_snapshot_adoption_blocked {
            eprintln!(
                "[commit] refusing to absorb out-of-band {} mutation after IPC snapshot adoption was blocked for {}",
                reason,
                file.display()
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "snapshot_absorb_blocked_after_ipc_snapshot_adoption file={} blocked_by={} old_snap_len={} new_snap_len={}",
                    file.display(),
                    reason,
                    snap_len,
                    file_len
                ),
            );
        } else {
            eprintln!(
                "[commit] absorbing out-of-band {} mutation into snapshot for {}",
                reason,
                file.display()
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "snapshot_absorb file={} reason={} old_snap_len={} new_snap_len={}",
                    file.display(),
                    reason,
                    snap_len,
                    file_len
                ),
            );
            agent_doc_snapshot_io::checkpoint_document_baseline(
                file,
                &file_content,
                agent_doc_ops_log_io::log_op,
            )?;
            snapshot_content = Some(file_content.clone());
        }
    }

    // `#zerolivecapturecommitloop`: session-check deliberately names
    // `agent-doc commit` when the rejecting editor route has been removed and
    // authority reports zero live replicas. At that point no editor can move
    // the durable capture forward. Generic snapshot adoption remains blocked
    // in this state because it cannot prove response identity, but this site
    // has both the exact capture and controller-authoritative current text.
    // Adopt only that response-bearing cut, and only when doing so cannot
    // consume a newer prompt or unproved typed-component edit.
    if !authoritative_compaction_commit_enabled()
        && let Some(response_body) = active_response_body.as_deref()
    {
        let ownership = agent_doc_git_io::capture_materialization_guard::CaptureMaterializationGuardEffects::retained_write_ownership(
            ports.capture_materialization_guard,
            file,
        );
        let has_fresh_unanswered_prompt = snapshot_content.as_deref().is_none_or(|snapshot| {
            exchange_has_unanswered_disk_only_prompt_target_for_commit(
                snapshot,
                &file_content,
                active_response_target.as_deref(),
            )
        });
        let has_unproved_typed_component_edit =
            snapshot_content.as_deref().is_none_or(|snapshot| {
                has_blocking_non_exchange_component_drift(snapshot, &file_content, None)
                    && !unlanded_own_tracked_work(file, &file_content)
            });
        let decision =
            agent_doc_git_io::capture_materialization_guard::plan_unowned_editor_capture_recovery(
                ownership,
                response_body,
                snapshot_content.as_deref(),
                &file_content,
                has_fresh_unanswered_prompt || has_unproved_typed_component_edit,
            );
        if decision
            == agent_doc_git_io::capture_materialization_guard::UnownedEditorCaptureRecovery::AdoptAuthoritativeCurrent
        {
            let capture_id = cycle_state_for_commit
                .as_ref()
                .and_then(|state| state.capture_id.as_deref())
                .unwrap_or("unknown");
            let response_sha256 = cycle_state_for_commit
                .as_ref()
                .and_then(|state| state.response_sha256.as_deref())
                .unwrap_or("unknown");
            eprintln!(
                "[commit] recovering exact captured response from unowned editor authority for {}",
                file.display()
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "commit_adopted_unowned_editor_capture_authority file={} capture_id={} response_sha256={} basis=unregistered_zero_live_replica_authority old_snap_len={} new_snap_len={}",
                    file.display(),
                    capture_id,
                    response_sha256,
                    snapshot_content.as_ref().map(|content| content.len()).unwrap_or(0),
                    file_content.len(),
                ),
            );
            agent_doc_snapshot_io::checkpoint_document_baseline(
                file,
                &file_content,
                agent_doc_ops_log_io::log_op,
            )?;
            snapshot_content = Some(file_content.clone());
        }
    }

    agent_doc_git_io::pre_stage_repair::dedupe_snapshot_and_worktree_before_commit(
        ports.pre_stage_repair,
        file,
        &mut snapshot_content,
        &mut file_content,
    )?;
    guard_committable_document_content(file, &file_content, "pre_stage")?;

    let mut snapshot_matches_head = snapshot_content
        .as_deref()
        .zip(head_doc.as_deref())
        .is_some_and(|(snapshot, head)| strip_head_markers(snapshot) == head);
    let mut stale_response_collapse_repaired = false;
    if snapshot_matches_head
        && let Some(head) = head_doc.as_deref()
        && let Some(cleaned) =
            agent_doc_template::deleted_conversation_tail_cleanup(head, &file_content)?
    {
        eprintln!(
            "[commit] committing manual escaped conversation tail cleanup for {}",
            file.display()
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "post_commit_escaped_tail_cleanup file={} basis=head",
                file.display()
            ),
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &cleaned,
            agent_doc_ops_log_io::log_op,
        )?;
        snapshot_content = Some(cleaned);
        snapshot_matches_head = false;
    }
    if snapshot_matches_head
        && let Some(head) = head_doc.as_deref()
        && let Some(repaired) =
            agent_doc_git_io::transient_cleanup::repair_stale_agent_response_collapse_worktree(
                ports.transient_cleanup,
                file,
                head,
                &file_content,
            )?
    {
        file_content = repaired;
        stale_response_collapse_repaired = true;
    }
    let post_commit_local_drift = if snapshot_matches_head {
        head_doc
            .as_deref()
            .and_then(|head| classify_post_commit_local_drift(head, &file_content))
    } else {
        None
    };
    // `#closedcyclefeedbackcommit`: a cycle that already committed can still
    // receive completion cells and queue-response records through the editor.
    // Those bytes are attested feedback, not a later agent response. Stage
    // them alone. Exchange prose the digest does not attest, and every other
    // component, stays in the worktree.
    let baseline_before_attested_feedback = snapshot_content.clone();
    adopt_attested_queue_feedback_ahead_of_head(
        file,
        &mut snapshot_content,
        &file_content,
        &mut snapshot_matches_head,
    )?;
    let mut attested_baseline_restore = baseline_before_attested_feedback.and_then(|previous| {
        if snapshot_content.as_deref() == Some(previous.as_str()) {
            None
        } else {
            Some(AttestedBaselineRestore {
                file: file.to_path_buf(),
                previous,
                armed: true,
            })
        }
    });
    if snapshot_matches_head
        && let Some(drift_kind) = post_commit_local_drift
        && let Some(head) = head_doc.as_deref()
        && response_bearing_exchange_drift_after_committed_head(head, &file_content)
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "commit_blocked_response_patchback_uncommitted file={} basis=head drift_kind={}",
                file.display(),
                drift_kind.as_str()
            ),
        );
        agent_doc_flow_io::closeout::log_closeout_guard_event(
            file,
            agent_doc_flow::types::FlowStage::Commit,
            agent_doc_flow::types::FlowOutcome::FailedClosed,
            agent_doc_turn::closeout_guard::CloseoutGuardReason::ResponsePatchbackUncommitted,
        );
        anyhow::bail!(
            "refusing to close {} as already committed: the staged snapshot matches HEAD, but the working tree has response-bearing exchange edits that are not committed. Run `agent-doc write --commit {}` after verifying the visible response body, then run `agent-doc session-check {}`.",
            file.display(),
            file.display(),
            file.display()
        );
    }
    if snapshot_matches_head
        && (ipc_snapshot_adoption_blocked
            || has_dropped_queue_prompt_evidence
            || stale_response_collapse_repaired)
        && let Some(head) = head_doc.as_deref()
        && let Some(added_prompts) =
            agent_doc_queue::queue_replay::preserved_queue_additions_neutralized_by_replay(
                head,
                &file_content,
            )
    {
        eprintln!(
            "[commit] committing preserved queue addition drift for {} ({} prompt(s)); replay normalization neutralized the queue component",
            file.display(),
            added_prompts
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "snapshot_absorb file={} reason=preserved_queue_addition_replay_neutralized prompts={} old_snap_len={} new_snap_len={}",
                file.display(),
                added_prompts,
                snap_len,
                file_content.len()
            ),
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &file_content,
            agent_doc_ops_log_io::log_op,
        )?;
        snapshot_content = Some(file_content.clone());
        snapshot_matches_head = false;
    }

    let snap_len = snapshot_content.as_ref().map(|s| s.len()).unwrap_or(0);
    let file_len_after_repair = file_content.len();
    if snap_len > 0 && file_len_after_repair > snap_len && post_commit_local_drift.is_none() {
        let drift = file_len_after_repair - snap_len;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "out_of_band_write file={} drift={} snap_len={} file_len={}",
                file.display(),
                drift,
                snap_len,
                file_len_after_repair
            ),
        );
        if drift > 100 && post_commit_local_drift.is_none() {
            eprintln!(
                "[commit] WARNING: file is {} bytes larger than snapshot for {} - possible out-of-band write (snap={}, file={})",
                drift,
                file.display(),
                snap_len,
                file_len_after_repair
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "drift_warning file={} drift={} snap_len={} file_len={}",
                    file.display(),
                    drift,
                    snap_len,
                    file_len_after_repair
                ),
            );

            if file_len_after_repair > snap_len * 5
                && let Some(ref snapshot) = snapshot_content
            {
                let head_exists = head_doc.is_some();
                let scaffold_snapshot = is_empty_template_scaffold_snapshot(snapshot);
                if !head_exists && scaffold_snapshot {
                    eprintln!(
                        "[commit] Extreme drift detected ({}x) - re-syncing bootstrap scaffold snapshot from file content",
                        file_len_after_repair / snap_len.max(1)
                    );
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "snapshot_resync file={} old_snap_len={} new_snap_len={}",
                            file.display(),
                            snap_len,
                            file_len_after_repair
                        ),
                    );
                    agent_doc_snapshot_io::checkpoint_document_baseline(
                        file,
                        &file_content,
                        agent_doc_ops_log_io::log_op,
                    )?;
                    snapshot_content = Some(file_content.clone());
                } else {
                    eprintln!(
                        "[commit] Extreme drift detected ({}x) - NOT re-syncing tracked/non-scaffold snapshot",
                        file_len_after_repair / snap_len.max(1)
                    );
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "snapshot_resync_blocked file={} head_exists={} scaffold_snapshot={} old_snap_len={} file_len={}",
                            file.display(),
                            head_exists,
                            scaffold_snapshot,
                            snap_len,
                            file_len_after_repair
                        ),
                    );
                }
            }
        }
    }

    if snapshot_content.is_none() && !file_content.is_empty() {
        eprintln!(
            "[commit] WARNING: no snapshot exists for {}. Creating from file content.",
            file.display()
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &file_content,
            agent_doc_ops_log_io::log_op,
        )?;
        snapshot_content = Some(file_content.clone());
    }

    let mut binary_owned_side_effects = binary_owned_commit_side_effects(file, &file_content)?;
    // `#latequeuehandoffstatus` (GH #316): pending maintenance can project the
    // reported-handoff status through the live editor just after Git commits the
    // response snapshot. Admit only the exact ledger-derived status projection
    // from HEAD; all other typed-component drift continues through the strict
    // ownership refusal below.
    if snapshot_matches_head
        && binary_owned_side_effects.is_empty()
        && let Some(head) = head_doc.as_deref()
        && let Some(reported_count) =
            late_reported_queue_status_projection(file, head, &file_content)?
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "commit_reconciled_late_reported_queue_status file={} basis=committed_head_exact_projection reported_count={} snap_len={} file_len={}",
                file.display(),
                reported_count,
                snapshot_content.as_ref().map(|s| s.len()).unwrap_or(0),
                file_content.len(),
            ),
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &file_content,
            agent_doc_ops_log_io::log_op,
        )?;
        snapshot_content = Some(file_content.clone());
        snapshot_matches_head = false;
    }
    let late_answered_free_text = if snapshot_matches_head
        && binary_owned_side_effects.is_empty()
        && let Some(head) = head_doc.as_deref()
    {
        late_answered_free_text_strike_capture(file, head, &file_content)?
    } else {
        None
    };
    if let Some(LateAnsweredFreeTextStrike::Recurring(capture_id)) =
        late_answered_free_text.as_ref()
    {
        anyhow::bail!(
            "refusing to close {}: a later queue prompt recurs after committed response capture {}; run agent-doc again to answer the new prompt",
            file.display(),
            capture_id,
        );
    }
    if let Some(LateAnsweredFreeTextStrike::Exact(capture_id)) = late_answered_free_text {
        eprintln!(
            "[commit] committing exact late answered free-text strike or its reaped target for {} (capture_id={capture_id})",
            file.display()
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "commit_reconciled_late_answered_free_text_strike file={} capture_id={} basis=committed_head_exact_projection_or_reap snap_len={} file_len={}",
                file.display(),
                capture_id,
                snapshot_content.as_ref().map(|s| s.len()).unwrap_or(0),
                file_content.len(),
            ),
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &file_content,
            agent_doc_ops_log_io::log_op,
        )?;
        snapshot_content = Some(file_content.clone());
        snapshot_matches_head = false;
    }
    // `#runchildresumesowner`: the committed cycle's own late projections can
    // land TOGETHER (plan status + answered strike + handoff count). The
    // single-projection proofs above each require the others to be absent, so
    // the composition is proven here before the strict refusal reads it as an
    // operator edit.
    if snapshot_matches_head
        && binary_owned_side_effects.is_empty()
        && let Some(head) = head_doc.as_deref()
        && let Some(composed) = late_composed_binary_owned_projection(file, head, &file_content)?
    {
        eprintln!(
            "[commit] committing the committed cycle's own late projections for {} ({})",
            file.display(),
            composed.parts.join("+")
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "commit_reconciled_late_binary_owned_projection file={} basis=committed_head_exact_projection parts={} capture_id={} snap_len={} file_len={}",
                file.display(),
                composed.parts.join("+"),
                composed.capture_id.as_deref().unwrap_or("none"),
                snapshot_content.as_ref().map(|s| s.len()).unwrap_or(0),
                file_content.len(),
            ),
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &file_content,
            agent_doc_ops_log_io::log_op,
        )?;
        snapshot_content = Some(file_content.clone());
        snapshot_matches_head = false;
    }
    // `#strandedremedydeadlock`: refusing here is correct — a fresh operator
    // queue/backlog edit is the NEXT turn's prompt and committing it would
    // swallow that prompt — but the refusal used to end at "without an exact
    // binary-owned retained-target proof", which names no next move. Meanwhile
    // `session-check` read the same state through the ownership predicate, saw
    // no cycle and no capture, called it `Stranded`, and told the agent to run
    // `agent-doc commit <FILE>` — this exact command. Observed 2026-08-09 on
    // `tasks/agent-doc/agent-doc-bugs2.md`: the named recovery was refused by
    // the state that named it, and an agent obeying faithfully had no move.
    //
    // Two commands, one state, two predicates. The verdict owns it now: this
    // site proves the diverging components are an edit the turn's write never
    // produced and hands that fact to the shared predicate, which resolves to
    // `UnansweredEditPending` and stops naming `commit` as the recovery. The
    // refusal then quotes that same remedy, so both commands say the one
    // actionable thing — answer the edit by running the document again.
    if snapshot_matches_head
        && binary_owned_side_effects.is_empty()
        && let Some(head) = head_doc.as_deref()
        && has_blocking_non_exchange_component_drift(head, &file_content, None)
    {
        let ownership =
            agent_doc_git_io::live_buffer_guard::LiveBufferGuardEffects::retained_write_ownership(
                ports.live_buffer_guard,
                file,
            )
            // `#retainedmutdrop`: "the exchange is converged, so whatever diverges
            // is not this turn's write" is FALSE — a closeout's write produces
            // `queue`, `backlog`, `status`, `review`, and `done` as well. Ask the
            // one fact that separates them: are this cycle's own recorded
            // tracked-work mutations visible on disk yet? If not, the divergence is
            // the binary's own unlanded write and `commit` must reconcile it rather
            // than refuse and strand it. If they have all landed, the divergence is
            // a fresh edit and the refusal stays correct — that is what stops
            // `commit` swallowing the operator's next prompt.
            .with_unanswered_edit(!unlanded_own_tracked_work(file, &file_content));
        let verdict = ownership.verdict();
        // The one verdict whose remedy names THIS command. `write_applied` means
        // the binary's own response write already landed and only the terminal
        // commit is outstanding, so refusing here would deadlock exactly the way
        // the unowned case did — and the drift is the binary's own, not a fresh
        // operator prompt. Absorb it and fall through to a real commit.
        if verdict == agent_doc_turn::write_ownership::RetainedWriteVerdict::AwaitingTerminalCommit
        {
            eprintln!(
                "[commit] committing typed-component drift for {} awaiting its terminal commit",
                file.display()
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "commit_reconciled_head_current_component_drift file={} basis=head verdict={} snap_len={} file_len={}",
                    file.display(),
                    verdict.as_str(),
                    snapshot_content.as_ref().map(|s| s.len()).unwrap_or(0),
                    file_content.len()
                ),
            );
            agent_doc_snapshot_io::checkpoint_document_baseline(
                file,
                &file_content,
                agent_doc_ops_log_io::log_op,
            )?;
            snapshot_content = Some(file_content.clone());
            snapshot_matches_head = false;
        }
        if snapshot_matches_head {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "commit_blocked_unproved_head_current_component_drift file={} basis=head verdict={}",
                    file.display(),
                    verdict.as_str()
                ),
            );
            return Err(anyhow::Error::new(RetainedWriteCommitRefusal::new(
                verdict,
                format!(
                    "refusing to close {} as already committed: the staged snapshot matches HEAD, but the editor-authoritative document has uncommitted queue, backlog, status, or other typed-component drift without an exact binary-owned retained-target proof. {}",
                    file.display(),
                    agent_doc_turn::write_ownership::retained_write_remedy(
                        ownership,
                        &file.display().to_string()
                    )
                ),
            )));
        }
    }
    if snapshot_matches_head && binary_owned_side_effects.is_empty() {
        agent_doc_git_io::capture_materialization_guard::ensure_active_capture_materialized_for_head_current_noop(
            ports.capture_materialization_guard,
            file,
            snapshot_content.as_deref(),
            head_doc.as_deref(),
        )?;
        agent_doc_git_io::live_buffer_guard::ensure_no_live_editor_buffer_ahead_of_disk(
            ports.live_buffer_guard,
            file,
            &file_content,
            "already_current",
            snapshot_content.as_deref().or(head_doc.as_deref()),
        )?;
        // A landed ref can precede real-index installation. Recover the
        // selected entries inside this closeout effect before reporting an
        // already-current result, including when the CLI owns a detached turn.
        recover_live_turn_index(&git_root)?;
        let disposition =
            agent_doc_git_io::post_commit_cleanup::log_already_current_local_drift_handoff(
                ports.post_commit_cleanup,
                file,
                post_commit_local_drift,
            );
        if disposition
            == agent_doc_git_io::post_commit_cleanup::AlreadyCurrentLocalDriftDisposition::PromptHandoffNoop
        {
            let elapsed_total = t_total.elapsed().as_millis();
            if elapsed_total > 0 {
                eprintln!("[perf] commit total: {}ms", elapsed_total);
            }
            return Ok(CommitOutcome {
                did_commit: false,
                vcs_refresh_signaled: None,
            });
        }
        eprintln!(
            "[commit] staged snapshot already matches HEAD for {} - closing cycle as already committed",
            file.display()
        );
        let (snapshot_after_noop, file_after_noop) =
            agent_doc_git_io::transient_cleanup::repair_clean_head_if_only_transient_worktree_drift(
                ports.transient_cleanup,
                file,
                &file_content,
            )?
            .unwrap_or((snapshot_content.clone(), file_content.clone()));
        agent_doc_git_io::post_commit_cleanup::finalize_already_committed_noop(
            ports.post_commit_cleanup,
            file,
            "commit_already_current",
            snapshot_after_noop.as_deref(),
            Some(&file_after_noop),
            post_commit_local_drift,
        )?;

        if in_submodule && agent_doc_git_io::submodule::is_submodule_pointer_stale(file) {
            eprintln!("[commit] submodule pointer stale in parent after no-op commit - updating");
            if let Some(fence) = ports.closeout_owner_fence {
                let transaction_fence = RuntimeCommitTransactionFence { capability: fence };
                update_parent_submodule_pointer_with_fence(
                    &super_root,
                    &git_root,
                    &msg,
                    file,
                    &transaction_fence,
                )?;
            } else {
                update_parent_submodule_pointer(&super_root, &git_root, &msg)?;
            }
        }

        let elapsed_total = t_total.elapsed().as_millis();
        if elapsed_total > 0 {
            eprintln!("[perf] commit total: {}ms", elapsed_total);
        }
        return Ok(CommitOutcome {
            did_commit: false,
            vcs_refresh_signaled: None,
        });
    }

    if let (Some(snapshot), Some(head)) = (snapshot_content.as_deref(), head_doc.as_deref()) {
        let dropped = agent_doc_document::commit_integrity::dropped_committed_frontmatter_keys(
            snapshot,
            head,
            &file_content,
        );
        if !dropped.is_empty() {
            let corrected = agent_doc_document::commit_integrity::overlay_live_frontmatter(
                snapshot,
                &file_content,
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "commit_frontmatter_self_heal file={} restored={} basis=live (#fmdrop)",
                    file.display(),
                    dropped.join(",")
                ),
            );
            eprintln!(
                "[commit] snapshot dropped operator frontmatter key(s) [{}] - restoring from the live document and regenerating the snapshot (#fmdrop)",
                dropped.join(", ")
            );
            if let Err(e) = agent_doc_snapshot_io::checkpoint_document_baseline(
                file,
                &corrected,
                agent_doc_ops_log_io::log_op,
            ) {
                eprintln!(
                    "[commit] warning: snapshot regenerate after frontmatter self-heal failed: {e} (non-fatal)"
                );
            }
            snapshot_content = Some(corrected);
        }
    }

    let elapsed_pre_reposition = t_total.elapsed().as_millis();
    let t_reposition = std::time::Instant::now();
    // `reposition` spans every pre-stage guard and
    // projection below, so its total alone cannot name the slow step (21-51s
    // live on sdk-dev). Each mark records the time since the previous one.
    let mut reposition_phases = CommitPhaseClock::start();
    let _snap_changed = agent_doc_git_io::boundary_reposition::reposition_boundary_in_snapshot(
        ports.boundary_reposition,
        file,
    );
    reposition_phases.mark("boundary");
    if let Ok(Some(reloaded)) = agent_doc_snapshot_io::load_document_baseline(file) {
        snapshot_content = Some(reloaded);
    }
    file_content = commit_current_document_content(file, "commit_after_boundary_reposition")
        .unwrap_or_default();
    reposition_phases.mark("reload");
    // Boundary reposition performs a second authority read. Preserve the same
    // attested handoff across that cut as well; otherwise the first adoption is
    // silently discarded immediately before staging.
    adopt_pending_completion_cells_from_disk(file, &mut file_content, "after_boundary_reposition");
    agent_doc_git_io::pre_stage_repair::dedupe_snapshot_and_worktree_before_commit(
        ports.pre_stage_repair,
        file,
        &mut snapshot_content,
        &mut file_content,
    )?;
    reposition_phases.mark("dedupe");
    settle_in_progress_recap_for_commit(file, &mut snapshot_content, &mut file_content)?;
    if let Some(snapshot) = snapshot_content.as_mut() {
        adopt_pending_completion_cells_from_disk(file, snapshot, "snapshot_before_stage");
    }
    reposition_phases.mark("recap_settle");
    // `agent:active` is a derived index. A snapshot captured before
    // `report-complete` can already contain the reported queue row and newly
    // merged completion cell while retaining the older `running` active
    // metadata. Re-derive only that binary-owned component from the snapshot's
    // own sources before staging; operator descendants (for example `- close`)
    // are preserved by the projection reconciler.
    let mut snapshot_active_projection_reconciled = false;
    if let Some(reconciled) = snapshot_content
        .as_deref()
        .map(|snapshot| {
            agent_doc_work_projection::reconcile_managed_active_items_for(file, snapshot)
        })
        .transpose()?
        .flatten()
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "commit_snapshot_reconciled_active_projection file={} basis=snapshot_sources",
                file.display()
            ),
        );
        snapshot_content = Some(reconciled);
        snapshot_active_projection_reconciled = true;
    }
    reposition_phases.mark("active_projection");
    agent_doc_git_io::live_buffer_guard::ensure_no_live_editor_buffer_ahead_of_disk(
        ports.live_buffer_guard,
        file,
        &file_content,
        "pre_stage",
        snapshot_content.as_deref(),
    )?;
    reposition_phases.mark("live_buffer_guard");
    agent_doc_git_io::capture_materialization_guard::ensure_active_capture_materialized_for_commit(
        ports.capture_materialization_guard,
        file,
        snapshot_content.as_deref().or(Some(file_content.as_str())),
        "staged",
    )?;
    reposition_phases.mark("capture_guard");
    // `#respindexorphan`: a queue strike mints the response id of a hand-back
    // or stopped-row projection without an exchange cell to archive. Index the
    // projections this commit records so the reference and its durable
    // locator land in the same commit; the staged side effects below pick up
    // the archive/index. A failure leaves the commit itself intact and the
    // `--session-check-heal` repair can index from HEAD later.
    match agent_doc_archive_io::index_inline_response_projections(
        file,
        snapshot_content.as_deref().unwrap_or(&file_content),
        None,
    ) {
        Ok(indexed) if !indexed.is_empty() => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "commit_indexed_inline_response_projections file={} ids={}",
                file.display(),
                indexed.join(",")
            ),
        ),
        Ok(_) => {}
        Err(error) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "commit_inline_response_projection_index_failed file={} error={error:#}",
                file.display()
            ),
        ),
    }
    reposition_phases.mark("inline_response_index");
    // `#reportcompletereap`: a checked row this commit drops lands in the
    // external done archive in this same commit, never nowhere.
    if let Some(head) = head_doc.as_deref() {
        let archived =
            agent_doc_element_backlog_io::done_archive::archive_completed_items_dropped_since(
                file,
                head,
                snapshot_content.as_deref().unwrap_or(&file_content),
            )?;
        if !archived.is_empty() {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "commit_archived_dropped_completed_items file={} ids={} (#reportcompletereap)",
                    file.display(),
                    archived.join(",")
                ),
            );
        }
    }
    binary_owned_side_effects = binary_owned_commit_side_effects(file, &file_content)?;
    if !binary_owned_side_effects.is_empty() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "commit_binary_owned_side_effects file={} paths={}",
                file.display(),
                binary_owned_side_effects
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        );
    }
    reposition_phases.mark("side_effects");
    let prospective_document = snapshot_content.as_deref().unwrap_or(&file_content);
    let decision_trailers = agent_doc_decision_io::trailers_for_diff(
        head_doc.as_deref().unwrap_or_default(),
        prospective_document,
    );
    let mut affected_response_ids = agent_doc_archive_io::affected_response_ids_for_commit(
        file,
        head_doc.as_deref(),
        prospective_document,
    )?;
    affected_response_ids.extend(decision_trailers.response_ids);
    if !affected_response_ids.is_empty() || !decision_trailers.decision_ids.is_empty() {
        let relative_document = resolved
            .strip_prefix(&git_root)
            .unwrap_or(&resolved)
            .to_string_lossy()
            .replace('\\', "/");
        msg = agent_doc_archive_io::append_affected_id_trailers(
            &msg,
            &relative_document,
            affected_response_ids,
            decision_trailers.decision_ids,
        );
    }
    reposition_phases.mark("trailers");
    let elapsed_reposition = t_reposition.elapsed().as_millis();
    let reposition_phases = reposition_phases.render();
    if elapsed_reposition > 0 {
        eprintln!(
            "[perf] commit.reposition: {}ms ({})",
            elapsed_reposition, reposition_phases
        );
    }

    let t_commit = std::time::Instant::now();
    let transaction_fence = ports
        .closeout_owner_fence
        .map(|capability| RuntimeCommitTransactionFence { capability });
    // `#splicectlcommit`: set when the refused ignored path is a declared
    // scratch document, so the refusal is reported as a clean skip.
    let mut ignored_scratch_skip: Option<String> = None;
    // `#implementlazilyowned`: Lazily owns the transaction's retries (a moved
    // HEAD is superseded and re-desired, a held lock is retryable).
    let commit_output = 'commit: {
        match agent_doc_git_io::ref_cas::drive_commit_transaction(
            &git_root,
            agent_doc_git_io::ref_cas::COMMIT_TRANSACTION_MAX_ATTEMPTS,
            &mut || {
                let t_staging = std::time::Instant::now();
                let attempt = stage_and_commit_exact_paths_once_with_fence(
                    &git_root,
                    &resolved,
                    snapshot_content.as_deref(),
                    &binary_owned_side_effects,
                    &msg,
                    transaction_fence
                        .as_ref()
                        .map(|fence| fence as &dyn CommitTransactionFence),
                );
                if matches!(
                    attempt,
                    Ok(_) | Err(CommitTransactionError::RetryableIndexLock { .. })
                ) {
                    let elapsed_staging = t_staging.elapsed().as_millis();
                    if elapsed_staging > 0 {
                        eprintln!(
                            "[perf] commit.staging (hash_object+update-index): {}ms",
                            elapsed_staging
                        );
                    }
                }
                attempt
            },
            &mut |retry, error| pace_commit_transaction("", "exact-path commit", retry, error),
        ) {
            Ok(out) => Ok(out),
            Err(CommitTransactionError::RetryableIndexLock { phase, detail }) => Err(
                anyhow::anyhow!("git {} failed after index.lock retries: {}", phase, detail),
            ),
            Err(CommitTransactionError::RetryableHeadMoved { detail }) => Err(anyhow::anyhow!(
                "git exact-path commit failed after HEAD compare-and-swap retries: {}",
                detail
            )),
            Err(CommitTransactionError::IgnoredPath { path }) => {
                // `#ignoredpathwedge`: refusing to commit an ignored path is
                // correct and deliberate, but leaving the cycle at
                // `write_applied` is not. That phase means "the write landed,
                // a terminal commit is still expected" — and for a path
                // `.gitignore` matches, no commit will EVER follow. The cycle
                // then reads as INTERRUPTED forever and no recovery path can
                // clear it: `repair` retires the retained intent and then hits
                // this same refusal, and `reset` clears the session without
                // touching the cycle. Observed on
                // `.agent-doc/live-repro/xdotool-captured-splice.md`, whose
                // whole directory is ignored by design, so every live-repro
                // run wedged its own scratch document.
                //
                // Abandon is the honest terminal phase here: the write is real
                // and stays on disk, and the cycle is closed because its
                // commit is unreachable, not because it succeeded. The refusal
                // itself is unchanged — same message, same error, still never
                // committed.
                if let Some(fence) = ports.closeout_owner_fence {
                    maybe_pause_ignored_path_before_terminal_promotion(file)?;
                    fence.ensure_protects(file)?;
                    fence.ensure_still_held()?;
                }
                if let Err(abandon_error) = agent_doc_cycle_state_io::mark_abandoned(
                    file,
                    agent_doc_cycle_state_io::COMMIT_REFUSED_IGNORED_PATH_EVENT,
                    None,
                    None,
                ) {
                    if ports.closeout_owner_fence.is_some() {
                        return Err(abandon_error).with_context(|| {
                            format!("could not close fenced cycle for ignored path {path}")
                        });
                    }
                    eprintln!(
                        "[commit] WARNING: could not close the cycle for ignored path {path}: {abandon_error:#}"
                    );
                }
                // `#splicectlcommit`: a document that declares itself a
                // scratch/proof document (`agent_doc_scratch: true`) is
                // ignored on purpose, so the same refusal is its expected
                // terminal, not an error. The declaration is read from the
                // exact candidate this commit would have staged, so every
                // committing process — the CLI, session-check recovery, or
                // the project controller handling a live-editor commit —
                // reaches the same verdict from the document itself rather
                // than from its own environment. Nothing is staged either way.
                let candidate = snapshot_content.as_deref().unwrap_or(file_content.as_str());
                if agent_doc_frontmatter::declares_scratch_document(candidate) {
                    ignored_scratch_skip = Some(path.clone());
                    break 'commit Err(anyhow::anyhow!(
                        "declared scratch document {path} is ignored by .gitignore; not staged"
                    ));
                }
                break 'commit Err(
                    agent_doc_git_io::commit_result_reporting::ignored_untracked_path_error(
                        ports.commit_result_reporting,
                        file,
                        &path,
                    ),
                );
            }
            Err(CommitTransactionError::Fatal(err)) => Err(err),
        }
    };
    let elapsed_commit = t_commit.elapsed().as_millis();
    if elapsed_commit > 0 {
        eprintln!("[perf] commit.git_commit: {}ms", elapsed_commit);
    }

    let post_commit_finalize_started = std::time::Instant::now();
    let commit_outcome = match ignored_scratch_skip.as_deref() {
        Some(path) => agent_doc_git_io::commit_result_reporting::report_ignored_scratch_skip(
            ports.commit_result_reporting,
            file,
            path,
        ),
        None => agent_doc_git_io::commit_result_reporting::report_commit_output(
            ports.commit_result_reporting,
            file,
            commit_output.as_ref(),
        ),
    };

    let mut did_commit = false;
    match commit_outcome {
        agent_doc_git_io::commit_result_reporting::CommitCommandOutcome::Success => {
            if let Some(restore) = attested_baseline_restore.as_mut() {
                restore.disarm();
            }
            did_commit = true;
            agent_doc_git_io::boundary_invariant::enforce_committed_single_boundary_invariant(
                ports.boundary_invariant,
                file,
                &git_root,
                &resolved,
            )?;
            if snapshot_active_projection_reconciled
                && let Some(committed) = agent_doc_git_io::revision::show_head(file)?
            {
                if let Some(fence) = ports.closeout_owner_fence {
                    fence.ensure_protects(file)?;
                    fence.ensure_still_held()?;
                }
                // The active projection was staged from a derived snapshot.
                // Advance its durable baseline only after the commit succeeds;
                // a pre-stage checkpoint would strand the baseline ahead of
                // HEAD when commit later refuses.
                agent_doc_snapshot_io::checkpoint_document_baseline(
                    file,
                    &committed,
                    agent_doc_ops_log_io::log_op,
                )?;
            }
            agent_doc_git_io::post_commit_cleanup::finalize_successful_commit(
                ports.post_commit_cleanup,
                file,
                head_doc.as_deref(),
            )?;
        }
        agent_doc_git_io::commit_result_reporting::CommitCommandOutcome::Failed
        | agent_doc_git_io::commit_result_reporting::CommitCommandOutcome::Error
        | agent_doc_git_io::commit_result_reporting::CommitCommandOutcome::SkippedIgnoredScratch => {
        }
    }
    let elapsed_post_commit_finalize = post_commit_finalize_started.elapsed().as_millis();

    let transient_cleanup_started = std::time::Instant::now();
    let mut vcs_refresh_signaled = None;
    let mut elapsed_transient_cleanup = 0;
    let mut elapsed_postcommit_check = 0;
    if commit_outcome == agent_doc_git_io::commit_result_reporting::CommitCommandOutcome::Success {
        vcs_refresh_signaled =
            agent_doc_git_io::transient_cleanup::signal_vcs_refresh(ports.transient_cleanup, file);

        agent_doc_git_io::guard_marker_cleanup::strip_guard_markers_from_disk(
            ports.guard_marker_cleanup,
            file,
        );
        if let Ok(cleaned) = commit_current_document_content(file, "commit_transient_cleanup") {
            match agent_doc_git_io::transient_cleanup::repair_clean_head_if_only_transient_worktree_drift(
                ports.transient_cleanup,
                file,
                &cleaned,
            ) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    if let Err(e) =
                        agent_doc_git_io::transient_cleanup::signal_live_closeout_refresh(
                            ports.transient_cleanup,
                            file,
                            false,
                        )
                    {
                        eprintln!(
                            "[commit] warning: failed to signal the live closeout refresh after post-commit cleanup: {}",
                            e
                        );
                    }
                }
                Err(e) => {
                    eprintln!(
                        "[commit] warning: failed to reconcile post-commit transient worktree drift: {}",
                        e
                    );
                }
        }
        }
        elapsed_transient_cleanup = transient_cleanup_started.elapsed().as_millis();

        let postcommit_check_started = std::time::Instant::now();
        agent_doc_git_io::post_commit_cleanup::emit_postcommit_worktree_check(
            ports.post_commit_cleanup,
            file,
        );
        elapsed_postcommit_check = postcommit_check_started.elapsed().as_millis();

        if in_submodule {
            if let Some(fence) = ports.closeout_owner_fence {
                let transaction_fence = RuntimeCommitTransactionFence { capability: fence };
                update_parent_submodule_pointer_with_fence(
                    &super_root,
                    &git_root,
                    &msg,
                    file,
                    &transaction_fence,
                )?;
            } else {
                update_parent_submodule_pointer(&super_root, &git_root, &msg)?;
            }
        }

        if did_commit {
            let push_mode = agent_doc_project_config_io::load_project_for_doc(file)
                .commit
                .push;
            let push_outcome =
                agent_doc_git_io::post_closeout_push::push_after_closeout(&git_root, push_mode);
            report_post_closeout_push(file, &push_outcome);
        }
    }

    let elapsed_total = t_total.elapsed().as_millis();
    let elapsed_post_commit = elapsed_total.saturating_sub(
        elapsed_pre_reposition
            .saturating_add(elapsed_reposition)
            .saturating_add(elapsed_commit),
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "commit_latency file={} total_ms={} phases=pre_reposition:{}ms,reposition:{}ms,git_commit:{}ms,post_commit:{}ms post_commit_phases=finalize:{}ms,transient_cleanup:{}ms,worktree_check:{}ms reposition_phases={} did_commit={}",
            file.display(),
            elapsed_total,
            elapsed_pre_reposition,
            elapsed_reposition,
            elapsed_commit,
            elapsed_post_commit,
            elapsed_post_commit_finalize,
            elapsed_transient_cleanup,
            elapsed_postcommit_check,
            reposition_phases,
            did_commit,
        ),
    );
    if elapsed_total > 0 {
        eprintln!("[perf] commit total: {}ms", elapsed_total);
    }
    Ok(CommitOutcome {
        did_commit,
        vcs_refresh_signaled,
    })
}

/// Named sub-phase timings for one commit stretch.
/// Each [`CommitPhaseClock::mark`] records the time elapsed since the previous
/// mark, so the rendered phases sum to the stretch total.
struct CommitPhaseClock {
    last: std::time::Instant,
    phases: Vec<(&'static str, u128)>,
}

impl CommitPhaseClock {
    fn start() -> Self {
        Self {
            last: std::time::Instant::now(),
            phases: Vec::new(),
        }
    }

    fn mark(&mut self, phase: &'static str) {
        let now = std::time::Instant::now();
        self.phases
            .push((phase, now.duration_since(self.last).as_millis()));
        self.last = now;
    }

    fn render(&self) -> String {
        self.phases
            .iter()
            .map(|(phase, ms)| format!("{phase}:{ms}ms"))
            .collect::<Vec<_>>()
            .join(",")
    }
}

fn captured_response_body_for_commit(
    file: &Path,
    state: Option<&agent_doc_cycle_state_io::CycleState>,
) -> Option<String> {
    if let Some(state) = state
        && let Some(capture_id) = state.capture_id.as_deref()
        && let Ok(Some(projected)) =
            agent_doc_cycle_state_io::load_projected_captured_response(file, capture_id)
        && state.cycle_id == projected.cycle_id
        && state.response_sha256.as_deref() == Some(projected.response_sha256.as_str())
    {
        return Some(
            agent_doc_turn::response_replay::retained_response_materialization_body(
                &projected.response_body,
                projected.intent_body.as_deref(),
            )
            .to_string(),
        );
    }
    agent_doc_capture_io::load_active(file)
        .ok()
        .flatten()
        .map(|capture| {
            agent_doc_turn::response_replay::retained_response_materialization_body(
                &capture.response_body,
                capture.intent_body.as_deref(),
            )
            .to_string()
        })
}

fn exchange_has_unanswered_disk_only_prompt_target_for_commit(
    snapshot_doc: &str,
    current_doc: &str,
    active_response_target: Option<&str>,
) -> bool {
    let (Ok(snapshot_components), Ok(current_components)) = (
        agent_doc_element::element::parse(snapshot_doc),
        agent_doc_element::element::parse(current_doc),
    ) else {
        return true;
    };
    let (Some(snapshot_exchange), Some(current_exchange)) = (
        snapshot_components
            .iter()
            .find(|component| component.name == "exchange"),
        current_components
            .iter()
            .find(|component| component.name == "exchange"),
    ) else {
        return true;
    };

    let snapshot_counts =
        exchange_prompt_target_counts_for_commit(snapshot_exchange.content(snapshot_doc));
    let mut seen = std::collections::HashMap::<String, usize>::new();
    for prompt in exchange_prompt_target_lines_for_commit(current_exchange.content(current_doc)) {
        let count = seen.entry(prompt.clone()).or_insert(0);
        *count += 1;
        if *count > snapshot_counts.get(&prompt).copied().unwrap_or(0) {
            let answered_by_active_response = active_response_target.is_some_and(|target| {
                prompt_target_matches_active_response_for_commit(&prompt, target)
            });
            if !answered_by_active_response {
                return true;
            }
        }
    }
    false
}

fn live_prompt_drift_missing_response_with_unanswered_prompt_for_commit(
    snapshot_doc: &str,
    current_doc: &str,
    active_response_target: Option<&str>,
) -> bool {
    if agent_doc_document_realtime::baseline_comparison::detect_bypassed_response_write_between(
        current_doc,
        snapshot_doc,
    )
    .is_none()
    {
        return false;
    }
    exchange_has_unanswered_disk_only_prompt_target_for_commit(
        snapshot_doc,
        current_doc,
        active_response_target,
    )
}

fn exchange_prompt_target_counts_for_commit(
    exchange_body: &str,
) -> std::collections::HashMap<String, usize> {
    let mut counts = std::collections::HashMap::new();
    for prompt in exchange_prompt_target_lines_for_commit(exchange_body) {
        *counts.entry(prompt).or_insert(0) += 1;
    }
    counts
}

fn exchange_prompt_target_lines_for_commit(exchange_body: &str) -> Vec<String> {
    exchange_body
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with('❯')
                || agent_doc_prompt_lines::text_line_looks_like_prompt_target(trimmed)
            {
                Some(
                    trimmed
                        .strip_prefix('❯')
                        .unwrap_or(trimmed)
                        .trim()
                        .to_string(),
                )
            } else {
                None
            }
        })
        .collect()
}

fn prompt_target_matches_active_response_for_commit(
    prompt: &str,
    active_response_target: &str,
) -> bool {
    let prompt = prompt_match_key_for_commit(prompt);
    let target = prompt_match_key_for_commit(active_response_target);
    if prompt.is_empty() || target.is_empty() {
        return false;
    }
    if prompt == target || prompt.contains(&target) || target.contains(&prompt) {
        return true;
    }
    let target_tokens = target.split_whitespace().collect::<Vec<_>>();
    target_tokens.len() >= 2 && target_tokens.iter().all(|token| prompt.contains(token))
}

fn prompt_match_key_for_commit(text: &str) -> String {
    text.trim()
        .trim_start_matches('❯')
        .trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn response_bearing_exchange_drift_after_committed_head(head_doc: &str, current_doc: &str) -> bool {
    // `#statussynccommitrefusal`: a binary-attested `queue report-complete` cell
    // opens with an inert `### Re:` heading, so the append test below read every
    // pending cell as an uncommitted agent response and told the agent to run
    // `write --commit` with a body it does not own. The cells are binary
    // feedback awaiting coordinator integration (`#subagentcompletionfeedback`),
    // recognized structurally; a body-edited cell loses its attestation and is
    // still counted.
    let current_doc =
        agent_doc_document::queue_response_record::strip_attested_queue_feedback_absent_from(
            current_doc,
            head_doc,
        );
    let normalized_head = normalize_committed_exchange_artifacts(head_doc);
    let normalized_current = normalize_committed_exchange_artifacts(&current_doc);
    if normalized_head == normalized_current {
        return false;
    }
    if agent_doc_document_realtime::baseline_comparison::detect_bypassed_response_write_between(
        &normalized_head,
        &normalized_current,
    )
    .is_some()
    {
        return true;
    }
    agent_doc_document_realtime::baseline_comparison::exchange_has_new_appended_content(
        &normalized_head,
        &normalized_current,
    ) && !exchange_append_is_prompt_target_only(&normalized_head, &normalized_current)
}

fn exchange_append_is_prompt_target_only(snapshot_doc: &str, current_doc: &str) -> bool {
    let Some(diff) = agent_doc_diff::unified_diff_from_contents(snapshot_doc, current_doc) else {
        return false;
    };
    let changes = agent_doc_diff::classify_prompt_bearing_changes(&diff);
    !changes.is_empty()
        && changes
            .iter()
            .all(|change| change.kind == agent_doc_diff::PromptBearingChangeKind::PromptTarget)
}

fn chrono_timestamp() -> String {
    let output = Command::new("date")
        .args(["+%Y-%m-%d %H:%M:%S"])
        .output()
        .ok();
    match output {
        Some(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        None => "unknown".to_string(),
    }
}

/// Diagnostics and physical pacing before a Lazily-owned commit-transaction
/// retry (`#implementlazilyowned`). Lazily decides whether the transaction
/// retries; this only reports it and waits the backoff.
fn pace_commit_transaction(
    lock_context: &str,
    head_context: &str,
    retry: u32,
    error: &CommitTransactionError,
) {
    match error {
        CommitTransactionError::RetryableIndexLock { phase, detail } => eprintln!(
            "[commit] {lock_context}index.lock contention during {phase} (retry {retry}/3): {detail}"
        ),
        CommitTransactionError::RetryableHeadMoved { detail } => {
            eprintln!("[commit] HEAD moved during {head_context} (retry {retry}/3): {detail}")
        }
        CommitTransactionError::IgnoredPath { .. } | CommitTransactionError::Fatal(_) => {}
    }
    std::thread::sleep(commit_retry_backoff(retry));
}

#[cfg(test)]
mod repair_race_tests;

#[cfg(test)]
mod retained_recap_settle_tests {
    use super::*;
    use agent_doc_write_converge_io::retained_cli_write::{
        RetainedDeliveryAwait, retained_cli_write_deferral,
    };
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct RecapWrite {
        refusal: Option<fn() -> anyhow::Error>,
        snapshots: RefCell<Vec<String>>,
    }

    impl agent_doc_git_io::worktree_repair::WorktreeRepairEffects for RecapWrite {
        fn repair_worktree(
            &self,
            _file: &Path,
            _operation: &str,
            _derive: &mut dyn FnMut(&str) -> Result<Option<String>>,
        ) -> Result<WorktreeRepair> {
            panic!("settling a recap repairs nothing else")
        }
    }

    impl agent_doc_git_io::pre_stage_repair::CommitPreStageRepairEffects for RecapWrite {
        fn save_snapshot(&self, _file: &Path, content: &str) -> Result<()> {
            self.snapshots.borrow_mut().push(content.to_string());
            Ok(())
        }

        fn log_op(&self, _file: &Path, _message: &str) {}
    }

    impl CommitRecapEffects for RecapWrite {
        fn write_recap(&self, file: &Path, expected: &str, target: &str) -> Result<()> {
            if let Some(refusal) = self.refusal {
                return Err(refusal());
            }
            let editor = std::fs::read_to_string(file)?;
            let rebased =
                agent_doc_document_realtime::write_policy::rebase_agent_candidate_over_editor_cut(
                    expected, target, &editor,
                )?;
            std::fs::write(file, rebased)?;
            Ok(())
        }

        fn read_after_recap(&self, file: &Path) -> Result<String> {
            Ok(std::fs::read_to_string(file)?)
        }
    }

    fn pending_refusal() -> anyhow::Error {
        anyhow::anyhow!(
            "serialized_atomic_write: binary-owned write for doc.md remains retained while the \
             editor projection converges (content_hash=abc). Do NOT re-send the response [{}] [{}]",
            agent_doc_turn::write_ownership::RETAINED_DELIVERY_PROJECTION_PENDING_TOKEN,
            agent_doc_turn::write_ownership::AWAIT_EDITOR_REPLICA_NO_DISK_WRITE_TOKEN,
        )
    }

    fn unrelated_refusal() -> anyhow::Error {
        anyhow::anyhow!("serialized_atomic_write: editor bridge connect failed")
    }

    struct ScriptedConvergence {
        outcome: RefCell<Option<RetainedDeliveryAwait>>,
        awaits: AtomicUsize,
    }

    impl agent_doc_write_converge_io::EditorConvergenceEffects for ScriptedConvergence {
        fn atomic_write(&self, _file: &Path, _content: &str) -> Result<()> {
            panic!("settling a retained write never writes disk")
        }

        fn await_retained_delivery_projection(
            &self,
            _file: &Path,
            _source: &str,
            _wait: Duration,
        ) -> Result<RetainedDeliveryAwait> {
            self.awaits.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .outcome
                .borrow_mut()
                .take()
                .unwrap_or(RetainedDeliveryAwait::StillRetained))
        }

        fn guard_visible_write_expected_current(
            &self,
            _file: &Path,
            _source: &str,
            _expected_current: &str,
        ) -> Result<()> {
            panic!("not reached")
        }

        fn atomic_write_if_current(
            &self,
            _file: &Path,
            _content: &str,
            _expected_current: &str,
            _source: &str,
        ) -> Result<()> {
            panic!("settling a retained write never writes disk")
        }
    }

    fn in_progress_doc() -> String {
        let committed = "<!-- agent:recap -->\n**Recap:** previous turn.\n<!-- /agent:recap -->\n\n<!-- agent:exchange -->\n### Re: prune completed subagents\n\n- Pruned two workers.\n<!-- /agent:exchange -->\n";
        let doc =
            agent_doc_element::recap::replace_recap_in_document(committed, "**Recap:** this turn.")
                .unwrap();
        assert!(doc.contains("previous turn"), "{doc}");
        assert!(doc.contains("this turn"), "{doc}");
        doc
    }

    fn doc_path() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let file = dir.path().join("doc.md");
        (dir, file)
    }

    /// `#respondfalsefail`: the live 2026-11-23 closeout. The response had
    /// landed; only the commit's recap-settle write was retained while the
    /// replica converged, and the closeout exited 1 with `failed to drop the
    /// previous turn recap before commit`. A converged retention continues the
    /// commit with the settled recap.
    #[test]
    fn preflight_admission_bounds_the_recap_settle_wait_to_one_short_slice() {
        let configured = std::time::Duration::from_secs(30);
        assert_eq!(recap_settle_retained_wait(configured, None), configured);
        assert_eq!(
            recap_settle_retained_wait(configured, Some(std::time::Duration::from_secs(60))),
            PREFLIGHT_RECAP_SETTLE_RETAINED_WAIT
        );
        assert_eq!(
            recap_settle_retained_wait(configured, Some(std::time::Duration::from_millis(200))),
            std::time::Duration::from_millis(200)
        );
        assert_eq!(
            recap_settle_retained_wait(
                std::time::Duration::from_millis(100),
                Some(std::time::Duration::from_secs(60))
            ),
            std::time::Duration::from_millis(100)
        );
    }

    #[test]
    fn a_retained_recap_settle_that_converges_continues_the_commit() {
        let (_dir, file) = doc_path();
        let mut file_content = in_progress_doc();
        let settled = agent_doc_element::recap::settle_recap_in_document(&file_content).unwrap();
        assert_ne!(settled, file_content);
        let mut snapshot = Some(file_content.clone());
        std::fs::write(&file, &settled).unwrap();
        let effects = RecapWrite {
            refusal: Some(pending_refusal),
            snapshots: RefCell::default(),
        };
        let convergence = ScriptedConvergence {
            outcome: RefCell::new(Some(RetainedDeliveryAwait::Converged {
                observed_text: Some(settled.clone()),
            })),
            awaits: AtomicUsize::new(0),
        };
        settle_in_progress_recap_for_commit_with(
            &effects,
            &convergence,
            Duration::from_secs(5),
            &file,
            &mut snapshot,
            &mut file_content,
        )
        .expect("a converged retained settle is not a closeout failure");
        assert_eq!(convergence.awaits.load(Ordering::SeqCst), 1);
        assert_eq!(file_content, settled);
        assert_eq!(snapshot.as_deref(), Some(settled.as_str()));
        assert!(!file_content.contains("previous turn"));
    }

    #[test]
    fn settling_a_recap_preserves_a_queue_edit_after_the_commit_read() {
        let (_dir, file) = doc_path();
        let old_queue = "- ### ~~Convert sample report.pdf to Markdown.~~\n";
        let new_queue = "- /work/sample/Result Report.md\n  - Check the instructions.\n";
        let mut file_content = in_progress_doc()
            + &format!("\n<!-- agent:run id=\"main\" -->\n{old_queue}<!-- /agent:run -->\n");
        let mut snapshot = Some(file_content.clone());
        let editor = file_content.replace(old_queue, new_queue);
        std::fs::write(&file, &editor).unwrap();
        let settled_editor = agent_doc_element::recap::settle_recap_in_document(&editor).unwrap();
        let effects = RecapWrite {
            refusal: None,
            snapshots: RefCell::default(),
        };
        let convergence = ScriptedConvergence {
            outcome: RefCell::new(None),
            awaits: AtomicUsize::new(0),
        };

        settle_in_progress_recap_for_commit_with(
            &effects,
            &convergence,
            Duration::ZERO,
            &file,
            &mut snapshot,
            &mut file_content,
        )
        .unwrap();

        assert_eq!(std::fs::read_to_string(&file).unwrap(), settled_editor);
        assert_eq!(
            file_content, settled_editor,
            "pre-stage checks need the new live cut"
        );
        let settled_snapshot = snapshot.unwrap();
        assert!(settled_snapshot.contains(old_queue));
        assert!(!settled_snapshot.contains("previous turn"));
    }

    /// Still retained when the bound expires: the typed retained-write
    /// deferral (exit 75, no dogfood fix prompt), never the generic failure.
    #[test]
    fn a_retained_recap_settle_that_does_not_converge_is_a_typed_deferral() {
        let (_dir, file) = doc_path();
        let mut file_content = in_progress_doc();
        let before = file_content.clone();
        let mut snapshot = Some(file_content.clone());
        let effects = RecapWrite {
            refusal: Some(pending_refusal),
            snapshots: RefCell::default(),
        };
        let convergence = ScriptedConvergence {
            outcome: RefCell::new(Some(RetainedDeliveryAwait::StillRetained)),
            awaits: AtomicUsize::new(0),
        };
        let err = settle_in_progress_recap_for_commit_with(
            &effects,
            &convergence,
            Duration::ZERO,
            &file,
            &mut snapshot,
            &mut file_content,
        )
        .unwrap_err();
        let deferral = retained_cli_write_deferral(&err).expect("typed deferral");
        assert_eq!(deferral.source, COMMIT_SETTLE_RECAP_SOURCE);
        assert!(
            !format!("{err:#}").contains("failed to drop the previous turn recap"),
            "{err:#}"
        );
        assert_eq!(file_content, before, "nothing is staged past a deferral");
        assert!(effects.snapshots.borrow().is_empty());
    }

    /// A refusal that is not the converging-projection deferral still fails,
    /// with the original context, and never waits.
    #[test]
    fn an_unrelated_recap_settle_failure_still_fails() {
        let (_dir, file) = doc_path();
        let mut file_content = in_progress_doc();
        let mut snapshot = None;
        let effects = RecapWrite {
            refusal: Some(unrelated_refusal),
            snapshots: RefCell::default(),
        };
        let convergence = ScriptedConvergence {
            outcome: RefCell::new(None),
            awaits: AtomicUsize::new(0),
        };
        let err = settle_in_progress_recap_for_commit_with(
            &effects,
            &convergence,
            Duration::from_secs(5),
            &file,
            &mut snapshot,
            &mut file_content,
        )
        .unwrap_err();
        assert!(retained_cli_write_deferral(&err).is_none());
        assert!(
            format!("{err:#}").contains("failed to drop the previous turn recap before commit"),
            "{err:#}"
        );
        assert_eq!(convergence.awaits.load(Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod commit_phase_clock_tests {
    use super::*;

    /// Every mark names its phase in order, so the
    /// `commit_latency` op-log line can attribute a slow `reposition` stretch.
    #[test]
    fn phase_clock_renders_each_mark_in_order() {
        let mut clock = CommitPhaseClock::start();
        clock.mark("boundary");
        clock.mark("capture_guard");
        clock.mark("inline_response_index");
        let rendered = clock.render();
        let names = rendered
            .split(',')
            .map(|phase| {
                let (name, ms) = phase.split_once(':').expect("name:ms");
                assert!(ms.ends_with("ms"), "{phase}");
                ms.trim_end_matches("ms").parse::<u128>().expect("millis");
                name
            })
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            ["boundary", "capture_guard", "inline_response_index"]
        );
    }
}

#[cfg(test)]
mod unlanded_tracked_work_half_tests {
    use super::*;

    /// `#trackedworkdropped`: only an open cycle whose requested envelope was
    /// neither applied nor retained is reported.
    #[test]
    fn tracked_work_half_unlanded_only_for_rejected_envelopes() {
        assert!(tracked_work_half_unlanded(true, true, false, false));
        assert!(
            !tracked_work_half_unlanded(true, false, false, false),
            "nothing requested"
        );
        assert!(
            !tracked_work_half_unlanded(true, true, true, false),
            "applied"
        );
        assert!(
            !tracked_work_half_unlanded(true, true, false, true),
            "retained, lands later"
        );
        assert!(
            !tracked_work_half_unlanded(false, true, false, false),
            "cycle closed"
        );
    }

    #[test]
    fn unlanded_tracked_work_half_report_names_cycle_and_lost_mutations() {
        let file = Path::new("tasks/session.md");
        let report = unlanded_tracked_work_half_report(
            file,
            &UnlandedTrackedWorkHalf {
                cycle_id: "cycle-42".to_string(),
                lost: vec![
                    "--backlog-add id=newitem follow up".to_string(),
                    "--todo-add Check fpe.md ends with <!-- /agent:run -->".to_string(),
                ],
            },
        );
        assert!(report.starts_with("[commit] WARNING:"), "{report}");
        assert!(report.contains("WITHOUT its tracked-work half"), "{report}");
        assert!(report.contains("`cycle-42`"), "{report}");
        assert!(
            report.contains("\n    --backlog-add id=newitem follow up"),
            "{report}"
        );
        assert!(report.contains("\n    --todo-add Check fpe.md"), "{report}");
        assert!(report.contains("--backlog-only --commit"), "{report}");

        let unknown = unlanded_tracked_work_half_report(
            file,
            &UnlandedTrackedWorkHalf {
                cycle_id: "cycle-43".to_string(),
                lost: Vec::new(),
            },
        );
        assert!(unknown.contains("no longer recorded"), "{unknown}");
    }
}

#[cfg(test)]
mod controller_commit_scope_tests {
    use super::*;
    use agent_doc_git_io::live_buffer_guard::LiveBufferGuardEffects;
    use std::path::Path;

    #[test]
    fn controller_commit_scope_preconverges_barrier_and_suppresses_reentry() {
        // `#cp-commit`: inside the controller-owned commit scope the relay barrier
        // is treated as pre-converged (the `commit_document` RPC handler already
        // flushed live editor ops into the canonical), so the in-process commit
        // neither re-asks the controller over the socket (which would deadlock — the
        // controller is single request-locked) nor fails closed. Outside the scope
        // the flag stays clear.
        assert!(!controller_commit_in_progress());
        CONTROLLER_COMMIT_IN_PROGRESS.with(|slot| {
            let prev = slot.replace(true);
            assert!(controller_commit_in_progress());
            assert!(
                RuntimeLiveBufferGuardEffects
                    .commit_barrier(Path::new("/does/not/exist.md"))
                    .is_ready(),
                "barrier must be pre-converged inside the controller commit scope"
            );
            slot.set(prev);
        });
        assert!(!controller_commit_in_progress());
    }

    #[test]
    fn controller_local_relay_content_projects_current_canonical() {
        let current = agent_doc_crdt_relay_io::CurrentText::Current {
            text: "authoritative compacted text".to_string(),
            live_editors: 1,
            delivery_converged: true,
            delivery_version: 1,
            semantics: None,
            quarantined_replicas: 0,
        };
        let content = controller_local_relay_text(current);

        assert_eq!(content.as_deref(), Some("authoritative compacted text"));
        assert_eq!(
            controller_local_relay_text(agent_doc_crdt_relay_io::CurrentText::EditorSyncPending),
            None
        );
    }

    #[test]
    fn retained_pending_commit_proof_accepts_current_and_migration_targets() {
        assert_eq!(
            retained_pending_commit_proof("abc", Some("ABC"), None),
            Some("pending_only_exact_target")
        );
        assert_eq!(
            retained_pending_commit_proof("abc", None, Some("ABC")),
            Some("converged_pending_write_exact_target")
        );
        assert_eq!(
            retained_pending_commit_proof("abc", Some("def"), Some("ghi")),
            None
        );
    }

    fn component_document(exchange: &str, queue: &str) -> String {
        format!(
            "<!-- agent:exchange -->\n{exchange}\n<!-- /agent:exchange -->\n\
             <!-- agent:queue -->\n{queue}\n<!-- /agent:queue -->\n"
        )
    }

    /// `#statussynccommitrefusal`: a pending binary-attested completion cell is
    /// not a response-bearing edit, so the already-committed refusal never
    /// names `write --commit` for a body the agent does not own. A real agent
    /// response appended beside it, or a body-edited cell, still counts.
    #[test]
    fn response_bearing_drift_ignores_attested_completion_cells() {
        let head = "---\nagent_doc_session: s\n---\n\n<!-- agent:exchange patch=append -->\n### Re: prior — claude\n\nDone.\n<!-- /agent:exchange -->\n";
        let cell = agent_doc_document::subagent_completion::cell_with_response(
            "subagent:work",
            "do [#work]",
            "k1",
            "Completed work.",
        )
        .unwrap();
        let with_cell = head.replace(
            "<!-- /agent:exchange -->",
            &format!("\n{cell}\n<!-- /agent:exchange -->"),
        );
        assert!(!response_bearing_exchange_drift_after_committed_head(
            head, &with_cell
        ));

        let with_response = with_cell.replace(
            "<!-- /agent:exchange -->",
            "### Re: unwritten — claude\n\nbody\n<!-- /agent:exchange -->",
        );
        assert!(response_bearing_exchange_drift_after_committed_head(
            head,
            &with_response
        ));

        let edited = with_cell.replace("> Completed work.", "> Completed work, edited.");
        assert!(response_bearing_exchange_drift_after_committed_head(
            head, &edited
        ));
    }

    #[test]
    fn per_component_commit_without_owned_changes_keeps_prompt_guard() {
        let target = component_document("old response", "- queued work");
        let current = component_document("old response\nNew question?", "- queued work");
        for transitions in [vec![], vec![(Some(target.as_str()), target.as_str())]] {
            assert_eq!(
                plan_owned_component_commit_rebase(&target, &current, transitions).unwrap(),
                OwnedComponentCommitRebase::WholeDocumentFallback {
                    reason: "no_owned_component_changes"
                }
            );
        }
    }

    #[test]
    fn per_component_queue_write_cannot_absorb_unowned_exchange_prompt() {
        let expected = component_document("old response", "- queued work");
        let target = component_document("old response", "- updated queue");
        let current = component_document("old response\nNew question?", "- updated queue");
        assert_eq!(
            plan_owned_component_commit_rebase(
                &target,
                &current,
                [(Some(expected.as_str()), target.as_str())],
            )
            .unwrap(),
            OwnedComponentCommitRebase::WholeDocumentFallback {
                reason: "unowned_exchange_drift"
            }
        );
    }

    #[test]
    fn per_component_commit_preserves_every_operator_queue_keystroke() {
        let expected = component_document("old response", "- queued work");
        let target = component_document("new response", "- queued work");
        let mut current = target.clone();
        let mut typed = String::new();
        for tick in 0..64 {
            typed.push(char::from(b'a' + (tick % 26) as u8));
            current = component_document(
                "new response",
                &format!("- queued work\n- operator keystrokes: {typed}"),
            );
        }

        let planned = plan_owned_component_commit_rebase(
            &target,
            &current,
            [(Some(expected.as_str()), target.as_str())],
        )
        .unwrap();

        let OwnedComponentCommitRebase::Rebased {
            candidate,
            owned_component_names,
        } = planned
        else {
            panic!("exact transition should produce a scoped commit candidate");
        };
        assert_eq!(
            owned_component_names,
            BTreeSet::from(["exchange".to_string()])
        );
        assert_eq!(candidate, current);
        assert!(candidate.contains(&typed));
    }

    #[test]
    fn per_component_commit_overclaim_is_a_live_negative_control() {
        let expected = component_document("old response", "- queued work");
        let target = component_document("new response", "- agent rewrote queue");
        let current = component_document(
            "new response",
            "- queued work\n- operator keystrokes: abcdef",
        );

        let error = plan_owned_component_commit_rebase(
            &target,
            &current,
            [(Some(expected.as_str()), target.as_str())],
        )
        .expect_err("an over-claimed queue must block instead of losing operator text");

        assert!(format!("{error:#}").contains("queue"));
        assert!(current.contains("operator keystrokes: abcdef"));
    }

    #[test]
    fn per_component_commit_legacy_transition_uses_whole_document_fallback() {
        let target = component_document("new response", "- queued work");
        let current = target.replace("- queued work", "- operator typing");

        assert_eq!(
            plan_owned_component_commit_rebase(&target, &current, [(None, target.as_str())],)
                .unwrap(),
            OwnedComponentCommitRebase::WholeDocumentFallback {
                reason: "legacy_intent_missing_expected_content"
            }
        );
    }

    #[test]
    fn commit_guard_rejects_response_welded_into_review_component() {
        let document = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: prior — gpt-5\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:review -->\n",
            "- [ ] [#rotate-secrets] Rotate secrets",
            "> **Queue prompt:**\n",
            ">\n",
            "> do [#audit]\n\n",
            "Audit complete.\n",
            "- [ ] [#rotate-secrets] Rotate secrets\n",
            "<!-- /agent:review -->\n",
        );
        let error = guard_committable_document_content(
            Path::new("/tmp/monster-rod-holders.md"),
            document,
            "pre_stage",
        )
        .expect_err("semantically corrupt tracked component must not reach git");

        assert!(error.to_string().contains("semantically corrupt"));
        assert!(
            format!("{error:#}").contains("agent:review"),
            "the rejection should name the owning component: {error:#}"
        );
    }
}

// `#strayclosemarker`: kept out of this FlowCore hot-path file's token budget.
#[cfg(test)]
mod stray_close_marker_tests;

#[cfg(test)]
mod visible_response_absorb_tests {
    use super::{answered_free_text_head_recurs, visible_uncommitted_response_is_absorbable};

    const HEAD: &str = concat!(
        "---\nagent_doc_session: t\nagent_doc_format: template\n---\n\n",
        "<!-- agent:exchange patch=append -->\n",
        "❯ Prior question?\n",
        "<!-- /agent:exchange -->\n",
    );

    fn with_exchange(body: &str) -> String {
        format!(
            "---\nagent_doc_session: t\nagent_doc_format: template\n---\n\n<!-- agent:exchange patch=append -->\n❯ Prior question?\n{body}<!-- /agent:exchange -->\n"
        )
    }

    fn with_queue(exchange_body: &str, queue: &str) -> String {
        format!(
            "{}\n<!-- agent:queue -->\n{queue}<!-- /agent:queue -->\n",
            with_exchange(exchange_body)
        )
    }

    const ANSWER: &str = "### Re: issue -- opus\n\n> **Queue prompt:** Fix https://github.com/btakita/agent-doc/issues/59. release + publish\n\nReleased.\n";

    /// `#synthcommitstrike`: agent-doc-bugs.md 2026-09-29 18:34:11. HEAD kept the
    /// answered head unstruck; an unrelated operator edit must not turn that
    /// residue into a "recurring prompt" refusal.
    #[test]
    fn unstruck_residue_with_an_unrelated_edit_is_not_a_recurring_prompt() {
        let head = "- Fix https://github.com/btakita/agent-doc/issues/59. release + publish\n";
        let committed = with_queue(ANSWER, head);
        let current = with_queue(ANSWER, &format!("{head}- do [#other]\n"));
        assert!(!answered_free_text_head_recurs(&committed, &current, ANSWER, false, &[]).unwrap());
    }

    /// With a capture owned by the committed cycle, the strike was projected, so
    /// a live answered head in a changed document is a prompt typed again.
    #[test]
    fn a_live_answered_head_recurs_only_under_an_owning_capture() {
        let head = "- Fix https://github.com/btakita/agent-doc/issues/59. release + publish\n";
        let committed = with_queue(ANSWER, head);
        let current = with_queue(ANSWER, &format!("{head}- do [#other]\n"));
        assert!(answered_free_text_head_recurs(&committed, &current, ANSWER, true, &[]).unwrap());
    }

    /// `#visibleresponseabsorb`: agent-doc-bugs.md 2026-09-29 18:29. The response was
    /// visible and uncommitted with the cycle closed; `commit` refused it and named
    /// `write --commit`, whose empty body could not absorb it.
    #[test]
    fn a_visible_response_missing_from_head_is_absorbable() {
        let snapshot =
            with_exchange("### Re: prior — opus-5 · 2026-09-29T18:29-04:00\n\nAnswer.\n");
        assert!(visible_uncommitted_response_is_absorbable(
            HEAD, &snapshot, &snapshot
        ));
    }

    #[test]
    fn an_edit_after_the_closeout_is_never_swallowed() {
        let snapshot =
            with_exchange("### Re: prior — opus-5 · 2026-09-29T18:29-04:00\n\nAnswer.\n");
        let current = with_exchange(
            "### Re: prior — opus-5 · 2026-09-29T18:29-04:00\n\nAnswer.\n\n❯ A new question?\n",
        );
        assert!(!visible_uncommitted_response_is_absorbable(
            HEAD, &snapshot, &current
        ));
    }

    /// The observed shape: after the snapshot, the deferred queue consume struck the
    /// answered head and the frontmatter session id advanced. Neither is operator
    /// input, so they do not block the absorb.
    #[test]
    fn binary_owned_changes_after_the_snapshot_do_not_block_the_absorb() {
        let snapshot = format!(
            "{}\n<!-- agent:queue -->\n- 🚧 Fix it\n<!-- /agent:queue -->\n",
            with_exchange("### Re: prior — opus-5 · 2026-09-29T18:29-04:00\n\nAnswer.\n")
        );
        let current = snapshot
            .replace("- 🚧 Fix it", "- ~~Fix it~~")
            .replace("agent_doc_session: t", "agent_doc_session: t2");
        assert!(visible_uncommitted_response_is_absorbable(
            HEAD, &snapshot, &current
        ));
    }

    #[test]
    fn identical_or_non_response_drift_is_not_absorbed() {
        assert!(!visible_uncommitted_response_is_absorbable(
            HEAD, HEAD, HEAD
        ));
        let local = HEAD.replace("❯ Prior question?\n", "❯ Prior question, reworded?\n");
        assert!(!visible_uncommitted_response_is_absorbable(
            HEAD, &local, &local
        ));
    }
}

#[cfg(test)]
mod controller_projection_order_tests {
    //! The closeout commit seals only after the closing cycle's own late
    //! projections landed: replays of the 2026-10-20 `cycle-1792520608189`
    //! ordering, with every receipt delivered through the `wait` handshake.
    use super::*;
    use agent_doc_controller_io::project_controller::{
        CONTROLLER_COMMIT_AWAIT_PROJECTION_TOKEN, controller_commit_refusal_awaits_projection,
    };
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    const RESPONSE_ONLY: &str = "response";

    /// One receipt the live editor/controller publishes for the closing cycle.
    #[derive(Debug, Clone, Copy)]
    enum Receipt {
        /// The editor saved the converged canonical (`disk_projection_ready`).
        DiskSaved,
        /// The held-back `--status` reached the canonical.
        StatusLanded,
        /// The answered free-text strike adapter published its receipt.
        StrikeApplied,
    }

    /// The controller side of the handshake: its refusals are exactly the
    /// stamped ones `handle_commit_document_rpc` raises, and it seals whatever
    /// the canonical holds once every gate passes.
    struct LiveController {
        canonical: RefCell<String>,
        disk_saved: Cell<bool>,
        strike_owed: Cell<bool>,
        pending: RefCell<VecDeque<Receipt>>,
        asks: Cell<usize>,
        waits: Cell<usize>,
    }

    impl LiveController {
        fn incident() -> Self {
            Self {
                canonical: RefCell::new(RESPONSE_ONLY.to_string()),
                disk_saved: Cell::new(false),
                strike_owed: Cell::new(true),
                pending: RefCell::new(VecDeque::from([
                    Receipt::DiskSaved,
                    Receipt::StatusLanded,
                    Receipt::StrikeApplied,
                    Receipt::DiskSaved,
                ])),
                asks: Cell::new(0),
                waits: Cell::new(0),
            }
        }

        fn commit(&self) -> Result<Option<String>> {
            self.asks.set(self.asks.get() + 1);
            if !self.disk_saved.get() {
                anyhow::bail!(
                    "live editor commit projection is not durable yet for doc.md (barrier_ready=true disk_projection_ready=false); native editor save/reconciliation remains pending {CONTROLLER_COMMIT_AWAIT_PROJECTION_TOKEN}"
                );
            }
            if self.strike_owed.get() {
                anyhow::bail!(
                    "answered free-text queue projection is not durable yet for doc.md (strike_receipt=pending); the closing cycle's own queue strike has not been applied {CONTROLLER_COMMIT_AWAIT_PROJECTION_TOKEN}"
                );
            }
            Ok(Some(self.canonical.borrow().clone()))
        }

        /// The `wait` handshake: deliver exactly one pending receipt.
        fn deliver_next(&self) {
            self.waits.set(self.waits.get() + 1);
            let Some(receipt) = self.pending.borrow_mut().pop_front() else {
                return;
            };
            match receipt {
                Receipt::DiskSaved => self.disk_saved.set(true),
                // Each late write is a new canonical revision the editor has
                // not saved yet.
                Receipt::StatusLanded => {
                    self.canonical.borrow_mut().push_str("+status");
                    self.disk_saved.set(false);
                }
                Receipt::StrikeApplied => {
                    self.canonical.borrow_mut().push_str("+strike");
                    self.strike_owed.set(false);
                    self.disk_saved.set(false);
                }
            }
        }
    }

    fn run(
        controller: &LiveController,
        budget: std::time::Duration,
        may_await: bool,
        logs: &RefCell<Vec<String>>,
    ) -> ControllerCommitAttempt<String> {
        retry_controller_commit_awaiting_projection(
            budget,
            may_await,
            || controller.commit(),
            controller_commit_refusal_awaits_projection,
            |_| controller.deliver_next(),
            |event| logs.borrow_mut().push(event),
        )
    }

    #[test]
    fn an_open_cycle_seals_only_after_its_own_late_projections_land() {
        let controller = LiveController::incident();
        let logs = RefCell::new(Vec::new());
        let attempt = run(&controller, std::time::Duration::from_secs(30), true, &logs);
        let ControllerCommitAttempt::Committed(sealed) = attempt else {
            panic!("the controller must seal the closeout, not the local fallback: {attempt:?}");
        };
        assert_eq!(
            sealed, "response+status+strike",
            "the sealed cut carries the held-back status and the answered strike"
        );
        assert_eq!(
            controller.waits.get(),
            4,
            "one wait per outstanding receipt"
        );
        assert_eq!(controller.asks.get(), 5);
        assert!(
            logs.borrow()
                .iter()
                .any(|line| line.starts_with("controller_commit_live_projection_landed asks=5")),
            "{:?}",
            logs.borrow()
        );
    }

    #[test]
    fn the_incident_refusal_text_is_awaited_not_sealed_around() {
        // Verbatim (path shortened) from ops.log 2026-10-20T18:23:39Z: a
        // controller built before the stamped token still orders the commit.
        let legacy = anyhow::anyhow!(
            "live editor commit projection is not durable yet for tasks/agent-doc/agent-doc-bugs.md (barrier_ready=true disk_projection_ready=false); native editor save/reconciliation remains pending"
        )
        .context("project controller command `commit_document` failed");
        assert!(controller_commit_refusal_awaits_projection(&legacy));
        let failed_strike = anyhow::anyhow!(
            "answered free-text queue projection was not applied for doc.md (projection_id=abc): retained"
        );
        assert!(controller_commit_refusal_awaits_projection(&failed_strike));
        let unbound = anyhow::anyhow!("controller commit has no live actor binding for doc.md");
        assert!(!controller_commit_refusal_awaits_projection(&unbound));
    }

    #[test]
    fn without_an_open_cycle_or_on_other_errors_the_local_fallback_is_immediate() {
        // No open cycle owns the commit: the legacy immediate fallback.
        let controller = LiveController::incident();
        let logs = RefCell::new(Vec::new());
        let attempt = run(
            &controller,
            std::time::Duration::from_secs(30),
            false,
            &logs,
        );
        assert!(matches!(attempt, ControllerCommitAttempt::Fallback(_)));
        assert_eq!(controller.waits.get(), 0);

        // A refusal that is not a pending live projection is never awaited.
        let waits = Cell::new(0);
        let attempt = retry_controller_commit_awaiting_projection::<String>(
            std::time::Duration::from_secs(30),
            true,
            || anyhow::bail!("controller commit has no live actor binding for doc.md"),
            controller_commit_refusal_awaits_projection,
            |_| waits.set(waits.get() + 1),
            |_| {},
        );
        assert!(matches!(attempt, ControllerCommitAttempt::Fallback(_)));
        assert_eq!(waits.get(), 0);

        // Headless: nothing to defer to.
        let attempt = retry_controller_commit_awaiting_projection::<String>(
            std::time::Duration::from_secs(30),
            true,
            || Ok(None),
            controller_commit_refusal_awaits_projection,
            |_| waits.set(waits.get() + 1),
            |_| {},
        );
        assert!(matches!(attempt, ControllerCommitAttempt::Headless));
        assert_eq!(waits.get(), 0);
    }

    #[test]
    fn an_exhausted_budget_hands_the_commit_to_the_backstop() {
        let controller = LiveController::incident();
        let logs = RefCell::new(Vec::new());
        let attempt = run(&controller, std::time::Duration::ZERO, true, &logs);
        let ControllerCommitAttempt::Fallback(err) = attempt else {
            panic!("an exhausted budget falls back: {attempt:?}");
        };
        assert!(controller_commit_refusal_awaits_projection(&err));
        assert_eq!(controller.waits.get(), 0);
        assert!(
            logs.borrow()
                .iter()
                .any(|line| line.starts_with("controller_commit_live_projection_wait_exhausted")),
            "{:?}",
            logs.borrow()
        );
    }
}

#[cfg(test)]
mod owned_delivery_defer_tests {
    use super::*;
    use std::cell::Cell;

    fn undelivered() -> anyhow::Error {
        anyhow::anyhow!(
            "owned component(s) have not reached the current document authority: review"
        )
        .context("refusing per-component commit before owned target delivery")
    }

    #[test]
    fn a_pending_owned_delivery_is_awaited_then_committed() {
        // #owneddeliverydefer live shape (fpe.md, 2026-09-30): the review item
        // reached the authority moments after the first commit attempt.
        let waits = Cell::new(0);
        let (rebased, current) = retry_rebase_until_owned_delivery(
            "cut-without-review".to_string(),
            std::time::Duration::from_secs(30),
            true,
            |current| {
                if current == "cut-with-review" {
                    Ok(Some("rebased".to_string()))
                } else {
                    Err(undelivered())
                }
            },
            |_| waits.set(waits.get() + 1),
            || Ok("cut-with-review".to_string()),
            |_| {},
        )
        .expect("a delivered owned target commits");
        assert_eq!(rebased.as_deref(), Some("rebased"));
        assert_eq!(
            current, "cut-with-review",
            "the commit uses the delivered cut"
        );
        assert_eq!(waits.get(), 1);
    }

    #[test]
    fn an_undelivered_owned_target_still_refuses_and_other_errors_never_wait() {
        let waits = Cell::new(0);
        let err = retry_rebase_until_owned_delivery(
            "cut".to_string(),
            std::time::Duration::from_millis(0),
            true,
            |_| Err(undelivered()),
            |_| waits.set(waits.get() + 1),
            || Ok("cut".to_string()),
            |_| {},
        )
        .unwrap_err();
        assert!(owned_target_undelivered(&err), "{err:#}");

        // Inside the controller the commit never waits on its own convergence.
        let err = retry_rebase_until_owned_delivery(
            "cut".to_string(),
            std::time::Duration::from_secs(30),
            false,
            |_| Err(undelivered()),
            |_| waits.set(waits.get() + 1),
            || Ok("cut".to_string()),
            |_| {},
        )
        .unwrap_err();
        assert!(owned_target_undelivered(&err));

        let err = retry_rebase_until_owned_delivery(
            "cut".to_string(),
            std::time::Duration::from_secs(30),
            true,
            |_| Err(anyhow::anyhow!("transition parse failed")),
            |_| waits.set(waits.get() + 1),
            || Ok("cut".to_string()),
            |_| {},
        )
        .unwrap_err();
        assert!(!owned_target_undelivered(&err));
        assert_eq!(waits.get(), 0, "only a pending owned delivery is awaited");
    }
}
