//! Authoritative actor dispatch target and controller authorization I/O.

use agent_doc_sqlite::ledger_cas::{ActorGenerationDecision, ActorGenerationDrive};
use anyhow::Result;
use std::path::Path;
use std::time::{Duration, Instant};

use agent_doc_controller::dispatch::{
    ActorDispatchState, AuthoritativeActorReadyFacts, AuthoritativePromptReadyBarrierFacts,
    DegradedAuthoritativeActorFacts, PromptReadyBarrierDecision, RetryBudget,
    RoutedReopenGuardReason, STARTING_ACTOR_TIMEOUT_REASON, StartingActorLogFacts,
    StartingTimeoutActorFacts, actor_blocked_by_starting_timeout, actor_recovery_hint,
    authoritative_actor_ready_retry_budget, can_use_degraded_authoritative_actor,
    classify_authoritative_prompt_ready_barrier, prompt_ready_barrier_failed_event,
    starting_actor_not_ready_log_line, starting_actor_ready_log_line,
    starting_actor_terminal_log_line, starting_actor_timeout_coalesced_log_line,
    starting_timeout_blocked_actor_can_recover,
};
use agent_doc_controller_io::starting_actor_timeout::{
    StartingActorTimeoutLogDecision, clear_starting_actor_timeout_record,
    record_starting_actor_timeout, starting_actor_timeout_record_identity_matches,
    starting_actor_timeout_record_matches,
};
use agent_doc_harness::HarnessConfig;
use agent_doc_run_context_io::AgentDocContextExt;
use agent_doc_session_registry_io::dispatch_registry::registry_base_dir_for_dispatch;
use agent_doc_supervisor::agent_change::{AgentChangeRouteAction, agent_change_route_decision};
use agent_doc_supervisor::route_runtime::{
    RouteActorState, SupervisorHealth, SupervisorRuntime,
    authoritative_actor_dispatch_target_eligible as supervisor_authoritative_actor_dispatch_target_eligible,
    effective_authoritative_actor_state,
};
use tmux_router::Tmux;

use crate::startup_ready::pane_ready_prompt_candidate;
use crate::supervisor_runtime::{query_supervisor_runtime, restart_via_supervisor};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingHarnessSwitch {
    pub previous_harness: String,
    pub target_harness: String,
    pub queue_paused: bool,
    pub restart_in_flight: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthoritativeActorDispatchTarget {
    pub record: agent_doc_controller::actor::ActorRecord,
    pub runtime: SupervisorRuntime,
    /// An explicit frontmatter harness change is waiting for the live
    /// supervisor's safe boundary. A target carrying this marker may be focused
    /// but must never receive prompt input from route.
    pub pending_harness_switch: Option<PendingHarnessSwitch>,
}

impl AuthoritativeActorDispatchTarget {
    pub fn actor_state(&self) -> agent_doc_controller::actor::ActorState {
        sqlite_actor_state_from_route(effective_authoritative_actor_state(
            route_actor_state_from_sqlite(self.record.state),
            self.runtime.actor_state,
        ))
    }

    pub const fn prompt_dispatch_allowed(&self) -> bool {
        self.pending_harness_switch.is_none()
    }
}

pub fn route_actor_state_from_sqlite(
    state: agent_doc_controller::actor::ActorState,
) -> RouteActorState {
    match state {
        agent_doc_controller::actor::ActorState::Starting => RouteActorState::Starting,
        agent_doc_controller::actor::ActorState::Ready => RouteActorState::Ready,
        agent_doc_controller::actor::ActorState::Busy => RouteActorState::Busy,
        agent_doc_controller::actor::ActorState::WaitingInput => RouteActorState::WaitingInput,
        agent_doc_controller::actor::ActorState::Closed => RouteActorState::Closed,
        agent_doc_controller::actor::ActorState::Blocked => RouteActorState::Blocked,
    }
}

pub fn sqlite_actor_state_from_route(
    state: RouteActorState,
) -> agent_doc_controller::actor::ActorState {
    match state {
        RouteActorState::Starting => agent_doc_controller::actor::ActorState::Starting,
        RouteActorState::Ready => agent_doc_controller::actor::ActorState::Ready,
        RouteActorState::Busy => agent_doc_controller::actor::ActorState::Busy,
        RouteActorState::WaitingInput => agent_doc_controller::actor::ActorState::WaitingInput,
        RouteActorState::Closed => agent_doc_controller::actor::ActorState::Closed,
        RouteActorState::Blocked => agent_doc_controller::actor::ActorState::Blocked,
    }
}

pub fn actor_dispatch_state(state: agent_doc_controller::actor::ActorState) -> ActorDispatchState {
    match state {
        agent_doc_controller::actor::ActorState::Ready => ActorDispatchState::Ready,
        agent_doc_controller::actor::ActorState::Starting => ActorDispatchState::Starting,
        agent_doc_controller::actor::ActorState::Busy => ActorDispatchState::Busy,
        agent_doc_controller::actor::ActorState::WaitingInput => ActorDispatchState::WaitingInput,
        agent_doc_controller::actor::ActorState::Blocked => ActorDispatchState::Blocked,
        agent_doc_controller::actor::ActorState::Closed => ActorDispatchState::Closed,
    }
}

pub fn authoritative_actor_dispatch_recovery_hint(
    state: agent_doc_controller::actor::ActorState,
    file: &Path,
) -> String {
    actor_recovery_hint(actor_dispatch_state(state), &file.display().to_string())
}

pub fn authoritative_actor_dispatch_can_queue_optimistically(
    state: agent_doc_controller::actor::ActorState,
) -> bool {
    agent_doc_controller::dispatch::actor_can_queue_optimistically(actor_dispatch_state(state))
}

pub fn authoritative_actor_ready_facts_from_target(
    target: &AuthoritativeActorDispatchTarget,
    prompt_ready: bool,
) -> AuthoritativeActorReadyFacts {
    AuthoritativeActorReadyFacts {
        pane_id: target.record.pane_id.clone(),
        generation: target.record.generation,
        actor_state: actor_dispatch_state(target.actor_state()),
        supervisor_health: target.runtime.health.label(),
        runtime_state: target.runtime.actor_state_label().to_string(),
        prompt_ready,
        last_transition_reason: target.record.last_transition.reason.clone(),
        last_transition_caller: target.record.last_transition.caller.clone(),
    }
}

pub fn tracked_harness_clear_requires_fresh_restart(
    harness: &HarnessConfig,
    latest_prompt: Option<&str>,
) -> bool {
    matches!(harness.binary.as_str(), "codex" | "opencode")
        && latest_prompt.is_some_and(agent_doc_codex_hook_io::prompt_requests_clear)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedCapabilityProofStatus {
    NotRequired,
    Pending,
    Proven,
    Failed,
    Missing,
}

pub fn managed_capability_proof_status(
    file: &Path,
    session_id: &str,
    harness: &HarnessConfig,
) -> Result<ManagedCapabilityProofStatus> {
    let content = agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        "route_managed_capability_proof_status",
    )?;
    let rc = agent_doc_run_context_io::cycle_context(file.to_path_buf());
    let fm = agent_doc_frontmatter_io::session::parse_for_file_with_context(
        &content,
        file,
        &rc.ssh_context(),
    )
    .map(|(fm, _)| fm)?;
    #[cfg(test)]
    let global_config = agent_doc_config::Config::default();
    #[cfg(not(test))]
    let global_config = rc.global_config();
    if !agent_doc_agent_io::agent::codex::managed_capability_contract_required_for_doc_and_harness(
        file,
        &fm,
        &global_config,
        &harness.binary,
    ) {
        return Ok(ManagedCapabilityProofStatus::NotRequired);
    }
    let prefix = format!("{}_capability_proof status=", harness.binary);
    let expected_writable_contract = if harness.binary == "codex" {
        agent_doc_agent_io::agent::codex::managed_writable_root_contract_id_for_doc(
            file,
            &fm,
            &global_config,
        )
    } else {
        None
    };
    let proven_prefix = format!("{}proven", prefix);
    let proven = if let Some(contract) = expected_writable_contract.as_deref() {
        agent_doc_supervisor_io::startup_miss::session_log_has_event_after_latest_start_containing(
            file,
            session_id,
            &proven_prefix,
            &format!("writable_root_contract={contract}"),
        )?
    } else {
        agent_doc_supervisor_io::startup_miss::session_log_has_event_after_latest_start(
            file,
            session_id,
            &proven_prefix,
        )?
    };
    if proven {
        return Ok(ManagedCapabilityProofStatus::Proven);
    }
    if agent_doc_supervisor_io::startup_miss::session_log_has_event_after_latest_start(
        file,
        session_id,
        &format!("{}failed", prefix),
    )? {
        return Ok(ManagedCapabilityProofStatus::Failed);
    }
    if agent_doc_supervisor_io::startup_miss::session_log_has_event_after_latest_start(
        file,
        session_id,
        &format!("{}pending", prefix),
    )? {
        return Ok(ManagedCapabilityProofStatus::Pending);
    }
    Ok(ManagedCapabilityProofStatus::Missing)
}

pub fn load_authoritative_actor_binding(
    tmux: &Tmux,
    file: &Path,
    session_id: &str,
    file_path: &str,
    harness: &HarnessConfig,
    respect_tracked_clear_restart: bool,
    enforce_capability_proof: bool,
) -> Result<Option<AuthoritativeActorDispatchTarget>> {
    if respect_tracked_clear_restart
        && tracked_harness_clear_requires_fresh_restart(
            harness,
            agent_doc_codex_hook_io::load_latest_prompt_for_file(file)?.as_deref(),
        )
    {
        return Ok(None);
    }

    let base_dir = registry_base_dir_for_dispatch(file_path);
    let Some(record) =
        agent_doc_controller_io::project_controller::authoritative_actor_binding(&base_dir, file)?
    else {
        return Ok(None);
    };
    if record.session_id != session_id {
        anyhow::bail!(
            "authoritative actor record for {} is bound to session {}, not {}",
            file.display(),
            record.session_id,
            session_id
        );
    }
    if !tmux.pane_alive(&record.pane_id) {
        return Ok(None);
    }
    let expected_harness = agent_doc_harness::normalize_harness_name(&harness.binary);
    // `#actorharnessnormcompare`: normalize BOTH sides. The record stores whatever
    // the writer had on hand — the restart path (`start-runtime-io`) records the raw
    // launch binary (`claude`), while `expected_harness` is always normalized
    // (`claude-code`). Comparing raw-vs-normalized reports a harness MISMATCH for two
    // spellings of the same harness, which is what made a completed codex->claude
    // switch defer forever to a boundary restart that had already run.
    let record_harness = agent_doc_harness::normalize_harness_name(&record.harness);
    if !record_harness.trim().is_empty()
        && record_harness != "default"
        && record_harness != expected_harness
    {
        let runtime = query_supervisor_runtime(file, session_id);
        let runtime_harness = runtime
            .current_harness
            .as_deref()
            .map(agent_doc_harness::normalize_harness_name);
        // The generation-fenced actor record is the transport identity. A
        // supervisor `current_harness` value is advisory here: it can already
        // reflect desired/frontmatter state while the owned pane still runs the
        // previous harness. Never rewrite the actor record from that projection;
        // the successful switch path persists the new identity itself.
        if runtime_harness.as_deref() == Some(expected_harness.as_str()) {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_authoritative_actor_harness_projection_disagrees file={} pane={} stored_harness={} runtime_harness={} expected_harness={} generation={} action=preserve_actor_transport_authority",
                    file.display(),
                    record.pane_id,
                    record.harness,
                    runtime_harness.as_deref().unwrap_or("unknown"),
                    expected_harness,
                    record.generation,
                ),
            );
        }
        let effective_state = effective_authoritative_actor_state(
            route_actor_state_from_sqlite(record.state),
            runtime.actor_state,
        );
        let frontmatter_harness_changed =
            document_declares_expected_harness(file, &expected_harness);
        if agent_doc_supervisor::route_runtime::mismatched_authoritative_actor_can_be_replaced(
            &runtime,
            effective_state,
        ) {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_authoritative_actor_harness_mismatch_stale file={} pane={} stored_harness={} expected_harness={} generation={} supervisor_health={} actor_state={} frontmatter_harness_changed={}",
                    file.display(),
                    record.pane_id,
                    record.harness,
                    expected_harness,
                    record.generation,
                    runtime.health.label(),
                    effective_state.as_str(),
                    frontmatter_harness_changed
                ),
            );
            return Ok(None);
        }
        if frontmatter_harness_changed {
            let queue_paused =
                agent_doc_queue_io::controller_pause::document_queue_controller_paused(file);
            let agent_change_restart_enabled =
                agent_doc_supervisor_io::config::agent_change_restart_enabled(file);
            let route_action =
                agent_change_route_decision(agent_change_restart_enabled, queue_paused);
            if route_action == AgentChangeRouteAction::RejectRestartDisabled {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "route_authoritative_actor_harness_mismatch_deferred file={} pane={} stored_harness={} expected_harness={} generation={} supervisor_health={} actor_state={} queue_paused={} frontmatter_harness_changed=true agent_change_restart=disabled action=bail_restart_disabled",
                        file.display(),
                        record.pane_id,
                        record.harness,
                        expected_harness,
                        record.generation,
                        runtime.health.label(),
                        effective_state.as_str(),
                        queue_paused,
                    ),
                );
                anyhow::bail!(
                    "authoritative actor record for {} is running harness {}, but frontmatter now resolves to {}; agent_change_restart is disabled; Run Agent Doc will not switch harnesses until it is re-enabled or agent: reverts to {}",
                    file.display(),
                    record.harness,
                    expected_harness,
                    record.harness,
                );
            }

            // `#harnesshotrebind`: a healthy old-harness actor remains the live
            // authority until its current turn reaches a safe boundary. Preserve
            // that authority, but return a typed non-dispatchable target so route
            // can report accepted/coalesced handoff instead of failing with a
            // manual-restart instruction or injecting the old harness.
            let restart_in_flight =
                agent_doc_supervisor::route_runtime::actor_busy_is_self_induced_restart(
                    &record.last_transition.reason,
                );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_authoritative_actor_harness_handoff file={} pane={} stored_harness={} expected_harness={} generation={} supervisor_health={} actor_state={} queue_paused={} restart_in_flight={} frontmatter_harness_changed=true action={}",
                    file.display(),
                    record.pane_id,
                    record.harness,
                    expected_harness,
                    record.generation,
                    runtime.health.label(),
                    effective_state.as_str(),
                    queue_paused,
                    restart_in_flight,
                    route_action.label(),
                ),
            );
            return Ok(Some(AuthoritativeActorDispatchTarget {
                pending_harness_switch: Some(PendingHarnessSwitch {
                    previous_harness: record.harness.clone(),
                    target_harness: expected_harness,
                    queue_paused,
                    restart_in_flight,
                }),
                record,
                runtime,
            }));
        }
        anyhow::bail!(
            "authoritative actor record for {} is bound to harness {}, not {}",
            file.display(),
            record.harness,
            expected_harness
        );
    }
    if enforce_capability_proof {
        // `#capproofbg`: dispatch to the authoritative actor immediately while the
        // managed-capability proof runs in the background. A still-`Pending` proof
        // no longer blocks dispatch (read status without polling for it to settle);
        // a later FAILURE is surfaced asynchronously by the supervisor (Blocked
        // actor + tmux `display-message`) and gates subsequent dispatch. Only an
        // already-failed proof disables dispatch here.
        match managed_capability_proof_status(file, session_id, harness)? {
            ManagedCapabilityProofStatus::NotRequired
            | ManagedCapabilityProofStatus::Proven
            | ManagedCapabilityProofStatus::Pending => {}
            ManagedCapabilityProofStatus::Failed => {
                anyhow::bail!(
                    "managed {} capability proof for {} on pane {} failed; prompt dispatch is disabled for this pane. Inspect diagnostics, then run `agent-doc start {}` manually to recover",
                    harness.binary,
                    file.display(),
                    record.pane_id,
                    file.display()
                );
            }
            ManagedCapabilityProofStatus::Missing => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "route_authoritative_actor_missing_{}_capability_proof file={} pane={} harness={} generation={}",
                        harness.binary,
                        file.display(),
                        record.pane_id,
                        harness.binary,
                        record.generation
                    ),
                );
                return Ok(None);
            }
        }
    }

    let runtime = query_supervisor_runtime(file, session_id);
    let (record, runtime) = promote_starting_authoritative_actor_if_dispatch_ready(
        tmux, file, file_path, record, runtime, harness,
    );
    Ok(Some(AuthoritativeActorDispatchTarget {
        record,
        runtime,
        pending_harness_switch: None,
    }))
}

fn document_declares_expected_harness(file: &Path, expected_harness: &str) -> bool {
    let Ok(content) = agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        "route_authoritative_expected_harness",
    ) else {
        return false;
    };
    let Ok((fm, _)) = agent_doc_frontmatter::frontmatter::parse(&content) else {
        return false;
    };
    let Some(agent) = fm.agent.as_deref() else {
        return false;
    };
    agent_doc_harness::normalize_harness_name(agent) == expected_harness
}

pub fn promote_starting_authoritative_actor_if_dispatch_ready(
    tmux: &Tmux,
    file: &Path,
    file_path: &str,
    record: agent_doc_controller::actor::ActorRecord,
    mut runtime: SupervisorRuntime,
    harness: &HarnessConfig,
) -> (agent_doc_controller::actor::ActorRecord, SupervisorRuntime) {
    let effective_state = effective_authoritative_actor_state(
        route_actor_state_from_sqlite(record.state),
        runtime.actor_state,
    );
    if runtime.health != SupervisorHealth::Healthy || effective_state != RouteActorState::Starting {
        return (record, runtime);
    }

    crate::route_focus::focus_route_pane(tmux, file, &record.pane_id, "starting_actor_probe");
    let pane_ready = agent_doc_tmux_io::capture_pane_with_ansi(tmux, &record.pane_id)
        .ok()
        .map(|content| {
            pane_ready_prompt_candidate(tmux, &record.pane_id, &content, harness).is_some()
        })
        .unwrap_or(false);
    if !pane_ready {
        return (record, runtime);
    }

    // `#bindingcallersaudit`: the prompt is projection evidence; the record the
    // route decided against may have moved on (the owner's same-generation
    // `Busy` turn start), so the promotion is fenced on that exact record.
    match mark_route_lifecycle_fenced(
        file,
        file_path,
        &record,
        agent_doc_controller::actor::ActorState::Ready,
        "dispatch_ready_prompt",
    ) {
        Ok(RouteLifecycleWrite::Superseded(current)) => {
            log_route_lifecycle_superseded(file, &record, current.as_ref(), "promote_ready");
            (record, runtime)
        }
        Ok(RouteLifecycleWrite::Written(updated)) => {
            runtime.actor_state = Some(RouteActorState::Ready);
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_authoritative_actor_promoted_ready file={} session={} pane={} generation={} reason=dispatch_ready_prompt",
                    file.display(),
                    updated.session_id,
                    updated.pane_id,
                    updated.generation
                ),
            );
            (updated, runtime)
        }
        Err(err) => {
            eprintln!(
                "[route] warning: failed to promote starting authoritative actor {} for {} after seeing a dispatch-ready prompt: {}",
                record.pane_id,
                file.display(),
                err
            );
            (record, runtime)
        }
    }
}

/// Wait for a starting authoritative actor to become dispatch-ready.
///
/// The caller owns the optional user-facing timeout override because the route
/// command scopes that setting per invocation. The default budget remains the
/// harness-specific controller policy.
pub fn wait_for_authoritative_actor_ready(
    tmux: &Tmux,
    file: &Path,
    session_id: &str,
    file_path: &str,
    harness: &HarnessConfig,
    initial: &AuthoritativeActorDispatchTarget,
    override_timeout: Option<Duration>,
) -> Result<Option<AuthoritativeActorDispatchTarget>> {
    let budget = match override_timeout {
        Some(timeout) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_wait_for_ready_override file={} harness={} timeout_secs={}",
                    file.display(),
                    harness.binary,
                    timeout.as_secs()
                ),
            );
            RetryBudget::new(timeout, Duration::from_millis(100))
        }
        None => authoritative_actor_ready_retry_budget(Some(harness.binary.as_str()), cfg!(test)),
    };
    let deadline = Instant::now() + budget.timeout;
    let mut ready_polls = 0u32;
    let mut last_facts = authoritative_actor_ready_facts_from_target(
        initial,
        current_generation_ready_prompt_proven(tmux, initial, harness),
    );
    // The record `last_facts` was read from: a timeout `Blocked` write is fenced
    // on it (`#bindingcallersaudit`).
    let mut last_record = initial.record.clone();
    let start = Instant::now();
    if last_facts.actor_state != ActorDispatchState::Starting
        && starting_actor_timeout_record_identity_matches(file_path, &last_facts)
    {
        clear_starting_actor_timeout_record(file_path, &last_facts);
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_starting_actor_timeout_cleared_nonstarting file={} pane={} generation={} actor_state={}",
                file.display(),
                last_facts.pane_id,
                last_facts.generation,
                last_facts.actor_state.as_str()
            ),
        );
    }
    if starting_actor_timeout_record_matches(file_path, &last_facts) {
        mark_starting_actor_timeout_blocked(file, file_path, &last_facts, &last_record);
        let file_display = file.display().to_string();
        agent_doc_ops_log_io::log_op(
            file,
            &starting_actor_timeout_coalesced_log_line(
                file_display.as_str(),
                harness.binary.as_str(),
                start.elapsed(),
                &last_facts,
            ),
        );
        return Ok(None);
    }

    while Instant::now() < deadline {
        // `#adobsiter`: memoize tmux's read-only structural answers for the
        // duration of ONE poll iteration, not the whole wait. A single
        // iteration re-asks `list-panes` style questions several times
        // (`load_authoritative_actor_binding` alone does `pane_alive` plus a
        // binding load), and at a 100ms interval over a 15s budget that is up
        // to 150 iterations of duplicate ~20ms subprocess scans. Scoping per
        // iteration keeps liveness live — the memo is discarded before the next
        // observation — which a wait-for-change loop requires. `capture-pane`
        // is excluded from the cache, so prompt-readiness proof stays fresh
        // even within an iteration.
        let _tmux_observations = agent_doc_tmux_io::begin_observation_scope();
        let _pane_snapshot = tmux_router::begin_pane_snapshot_scope();
        if let Some(refreshed) = load_authoritative_actor_binding(
            tmux, file, session_id, file_path, harness, false, false,
        )? {
            let prompt_ready = current_generation_ready_prompt_proven(tmux, &refreshed, harness);
            last_facts = authoritative_actor_ready_facts_from_target(&refreshed, prompt_ready);
            last_record = refreshed.record.clone();
            match classify_authoritative_prompt_ready_barrier(
                AuthoritativePromptReadyBarrierFacts {
                    ready_facts: &last_facts,
                    dispatch_eligible: supervisor_authoritative_actor_dispatch_target_eligible(
                        &refreshed.runtime,
                    ),
                },
            ) {
                PromptReadyBarrierDecision::Ready => {
                    let elapsed = start.elapsed();
                    let file_display = file.display().to_string();
                    clear_starting_actor_timeout_record(file_path, &last_facts);
                    agent_doc_ops_log_io::log_op(
                        file,
                        &starting_actor_ready_log_line(
                            file_display.as_str(),
                            harness.binary.as_str(),
                            elapsed,
                            &last_facts,
                        ),
                    );
                    if override_timeout.is_some() {
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "route_wait_for_ready_elapsed file={} harness={} elapsed_ms={} timeout_ms={}",
                                file.display(),
                                harness.binary,
                                elapsed.as_millis(),
                                budget.timeout.as_millis()
                            ),
                        );
                    }
                    return Ok(Some(refreshed));
                }
                PromptReadyBarrierDecision::Terminal => {
                    let elapsed = start.elapsed();
                    let file_display = file.display().to_string();
                    clear_starting_actor_timeout_record(file_path, &last_facts);
                    agent_doc_ops_log_io::log_op(
                        file,
                        &starting_actor_terminal_log_line(
                            file_display.as_str(),
                            harness.binary.as_str(),
                            elapsed,
                            &last_facts,
                        ),
                    );
                    return Ok(Some(refreshed));
                }
                PromptReadyBarrierDecision::Continue => {
                    // A proven live turn will not grow a ready prompt inside this
                    // transport budget. Stop on the first look, then about once a
                    // second, instead of holding Run Agent Doc for the whole
                    // editor wait. Grok's `Ctrl+c:cancel` footer is included;
                    // `busy_proof_line` does not see it.
                    ready_polls = ready_polls.saturating_add(1);
                    if last_facts.actor_state == ActorDispatchState::Busy
                        && (ready_polls == 1 || ready_polls.is_multiple_of(10))
                        && let Some(cue) = capture_active_turn_budget_abort_cue(
                            tmux,
                            &refreshed.record.pane_id,
                            harness,
                        )
                    {
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "route_wait_for_ready_aborted_live_turn file={} pane={} harness={} generation={} elapsed_ms={} cue={:?}",
                                file.display(),
                                refreshed.record.pane_id,
                                harness.binary,
                                refreshed.record.generation,
                                start.elapsed().as_millis(),
                                cue
                            ),
                        );
                        return Ok(None);
                    }
                }
            }
        }
        std::thread::sleep(budget.poll_interval);
    }

    let elapsed = start.elapsed();
    let log_line = route_starting_actor_not_ready_log_line(
        file,
        harness,
        budget.timeout,
        elapsed,
        &last_facts,
    );
    if last_facts.actor_state == ActorDispatchState::Starting {
        match record_starting_actor_timeout(file_path, &last_facts, &log_line) {
            Ok(StartingActorTimeoutLogDecision::NewTimeout) => {
                agent_doc_ops_log_io::log_op(file, &log_line);
                agent_doc_flow_io::log_flow_event(
                    file,
                    prompt_ready_barrier_failed_event(
                        RoutedReopenGuardReason::StartingActorNotReady,
                    ),
                    agent_doc_ops_log_io::log_op,
                );
                mark_starting_actor_timeout_blocked(file, file_path, &last_facts, &last_record);
            }
            Ok(StartingActorTimeoutLogDecision::DuplicateTimeout) => {
                mark_starting_actor_timeout_blocked(file, file_path, &last_facts, &last_record);
                let file_display = file.display().to_string();
                agent_doc_ops_log_io::log_op(
                    file,
                    &starting_actor_timeout_coalesced_log_line(
                        file_display.as_str(),
                        harness.binary.as_str(),
                        elapsed,
                        &last_facts,
                    ),
                );
            }
            Err(err) => {
                eprintln!(
                    "[route] warning: failed to persist starting actor timeout for {}: {}",
                    file.display(),
                    err
                );
                agent_doc_ops_log_io::log_op(file, &log_line);
                agent_doc_flow_io::log_flow_event(
                    file,
                    prompt_ready_barrier_failed_event(
                        RoutedReopenGuardReason::StartingActorNotReadyUnpersisted,
                    ),
                    agent_doc_ops_log_io::log_op,
                );
            }
        }
    } else {
        clear_starting_actor_timeout_record(file_path, &last_facts);
        agent_doc_ops_log_io::log_op(file, &log_line);
        // Diagnostic: capture the pane content at timeout so we can analyze why
        // ready_prompt_candidate never matched.
        if let Ok(content) =
            agent_doc_tmux_io::capture_pane_with_ansi(tmux, &initial.record.pane_id)
        {
            let candidate =
                pane_ready_prompt_candidate(tmux, &initial.record.pane_id, &content, harness);
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_wait_for_ready_timeout_diagnostic file={} pane={} harness={} candidate={:?} bottom_idle_chrome={} has_busy_cue={} lines={}",
                    file.display(),
                    initial.record.pane_id,
                    harness.binary,
                    candidate,
                    harness.is_bottom_idle_chrome(&content, 12),
                    harness.has_busy_cue(&content),
                    content.lines().count()
                ),
            );
        }
    }
    if override_timeout.is_some() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_wait_for_ready_timeout file={} harness={} elapsed_ms={} timeout_ms={}",
                file.display(),
                harness.binary,
                elapsed.as_millis(),
                budget.timeout.as_millis()
            ),
        );
    }
    Ok(None)
}

pub(crate) fn capture_active_turn_budget_abort_cue(
    tmux: &Tmux,
    pane: &str,
    harness: &HarnessConfig,
) -> Option<String> {
    agent_doc_tmux_io::capture_pane_with_ansi(tmux, pane)
        .ok()
        .and_then(|content| harness.active_turn_budget_abort_cue(&content))
}

/// Poll the live pane of a blocked-by-starting-timeout actor for a dispatch-ready
/// prompt, up to the harness recovery budget.
///
/// A `starting_actor_timeout` is sticky: once recorded, `wait_for_authoritative_actor_ready`
/// short-circuits and never re-waits, so the only recovery path is catching a
/// dispatch-ready prompt here. A single capture dead-ends a healthy but slow-starting
/// harness — e.g. a heavy Codex model with a large cached context that takes several
/// seconds to present its idle composer after a supervisor restart. Polling lets that
/// pane recover automatically. Busy panes never satisfy
/// `current_generation_ready_prompt_proven` (the harness busy cue short-circuits it),
/// so this preserves the "promote only proven idle panes" fail-closed invariant.
pub fn poll_starting_timeout_blocked_actor_dispatch_ready(
    tmux: &Tmux,
    actor: &AuthoritativeActorDispatchTarget,
    harness: &HarnessConfig,
) -> bool {
    if !actor_blocked_by_starting_timeout(StartingTimeoutActorFacts {
        actor_blocked: actor.record.state == agent_doc_controller::actor::ActorState::Blocked,
        last_transition_reason: &actor.record.last_transition.reason,
        prompt_ready: false,
    }) {
        return false;
    }
    let budget = authoritative_actor_ready_retry_budget(Some(harness.binary.as_str()), cfg!(test));
    let deadline = Instant::now() + budget.timeout;
    loop {
        let prompt_ready = current_generation_ready_prompt_proven(tmux, actor, harness);
        if starting_timeout_blocked_actor_can_recover(StartingTimeoutActorFacts {
            actor_blocked: actor.record.state == agent_doc_controller::actor::ActorState::Blocked,
            last_transition_reason: &actor.record.last_transition.reason,
            prompt_ready,
        }) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(budget.poll_interval);
    }
}

pub fn recover_starting_timeout_blocked_actor_if_dispatch_ready(
    tmux: &Tmux,
    file: &Path,
    file_path: &str,
    actor: &AuthoritativeActorDispatchTarget,
    harness: &HarnessConfig,
) -> Option<AuthoritativeActorDispatchTarget> {
    if !poll_starting_timeout_blocked_actor_dispatch_ready(tmux, actor, harness) {
        return None;
    }

    // `#bindingcallersaudit`: fenced on the `Blocked` record the route decided
    // against; an owner that moved the actor on in between is followed, never
    // overwritten.
    match mark_route_lifecycle_fenced(
        file,
        file_path,
        &actor.record,
        agent_doc_controller::actor::ActorState::Ready,
        "dispatch_ready_prompt",
    ) {
        Ok(RouteLifecycleWrite::Superseded(current)) => {
            log_route_lifecycle_superseded(
                file,
                &actor.record,
                current.as_ref(),
                "recover_starting_timeout",
            );
            // The owner already left the timed-out `Blocked` on this same
            // binding: follow its record instead of failing the route.
            current
                .filter(|current| route_lifecycle_owner_recovered(&actor.record, current))
                .map(|current| AuthoritativeActorDispatchTarget {
                    record: current,
                    runtime: actor.runtime.clone(),
                    pending_harness_switch: None,
                })
        }
        Ok(RouteLifecycleWrite::Written(updated)) => {
            let recovered_facts = authoritative_actor_ready_facts_from_target(actor, true);
            clear_starting_actor_timeout_record(file_path, &recovered_facts);
            let mut runtime = actor.runtime.clone();
            runtime.actor_state = Some(RouteActorState::Ready);
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_authoritative_actor_starting_timeout_recovered_ready file={} session={} pane={} generation={}",
                    file.display(),
                    updated.session_id,
                    updated.pane_id,
                    updated.generation
                ),
            );
            Some(AuthoritativeActorDispatchTarget {
                record: updated,
                runtime,
                pending_harness_switch: None,
            })
        }
        Err(err) => {
            eprintln!(
                "[route] warning: failed to recover timed-out starting actor {} generation {} for {} after seeing a dispatch-ready prompt: {}",
                actor.record.pane_id,
                actor.record.generation,
                file.display(),
                err
            );
            None
        }
    }
}

/// `#watcherbusyrestart`: every ready-prompt proof here reads an ANSI capture.
/// `capture-pane -p` strips the faint/italic styling that is the only thing
/// separating a harness ghost suggestion (Grok's next-prompt prediction, a
/// Claude/Codex placeholder) from operator-typed text, so a plain capture made
/// an idle Grok pane with a suggested `agent-doc <FILE>` read as an operator
/// draft and the route waited out its whole ready budget (`prompt_ready=false`).
pub fn current_generation_ready_prompt_proven(
    tmux: &Tmux,
    target: &AuthoritativeActorDispatchTarget,
    harness: &HarnessConfig,
) -> bool {
    if agent_doc_tmux_io::capture_pane_with_ansi(tmux, &target.record.pane_id)
        .ok()
        .map(|content| {
            pane_ready_prompt_candidate(tmux, &target.record.pane_id, &content, harness).is_some()
        })
        .unwrap_or(false)
    {
        return true;
    }

    // Fallback: trust a current-generation transition whose reason already proves
    // dispatch readiness. `idle_pane_reconcile` (`#monster60stimeout`) is gated in
    // `start/idle_watch.rs` on `supervisor_pane_has_busy_cue == Some(false)` — the
    // supervisor captured the pane and found no busy cue before promoting the actor
    // to `Ready`. That direct pane evidence is as strong as the footer-shape proof
    // above, so accepting it here keeps the route from waiting the full 60s timeout
    // when the edge-triggered pty redraw missed re-emitting a recognized prompt shape.
    agent_doc_supervisor::route_runtime::transition_proves_current_generation_ready(
        agent_doc_supervisor::route_runtime::CurrentGenerationReadyTransitionFacts {
            current_generation: target.record.generation,
            transition_generation: target.record.last_transition.new_generation,
            transition_reason: target.record.last_transition.reason.as_str(),
            actor_state: route_actor_state_from_sqlite(target.actor_state()),
        },
    )
}

/// Direct structural proof that the exact authoritative pane currently shows
/// an empty dispatch-ready composer. Unlike
/// [`current_generation_ready_prompt_proven`], this never falls back to a
/// prior actor transition: callers that use the observation as closeout
/// recovery authority need current pane evidence.
pub fn current_pane_ready_prompt_proven(
    tmux: &Tmux,
    target: &AuthoritativeActorDispatchTarget,
    harness: &HarnessConfig,
) -> bool {
    agent_doc_tmux_io::capture_pane_with_ansi(tmux, &target.record.pane_id)
        .ok()
        .is_some_and(|content| {
            pane_ready_prompt_candidate(tmux, &target.record.pane_id, &content, harness).is_some()
        })
}

/// Outcome of a route-side controller dispatch authorization.
///
/// `#qflood2`: a benign in-flight coalesce (an identical dispatch for this cycle is
/// already in flight) must NOT re-send the routed trigger — re-sending is the flood.
/// It is also not a failure: the requested work is already happening. Modeling this
/// as a distinct variant forces every dispatch site to handle the deduped case at
/// compile time, so no send path can accidentally fire on a coalesce and a coalesce
/// can never surface as an exit-1 to the operator.
pub enum RouteDispatchAuthorization {
    Authorized,
    CoalescedDeduped {
        detail: String,
    },
    /// Operator Run Agent Doc met a live owner turn (`#steercoalesce`).
    /// `coalesced` means a steering request was already pending. Either way
    /// the route must not inject a reopen trigger.
    LiveTurnSteering {
        coalesced: bool,
    },
}

fn route_authorization_from_controller(
    authorization: agent_doc_controller_io::project_controller::DispatchAuthorization,
) -> RouteDispatchAuthorization {
    match authorization.accepted_stage.as_str() {
        agent_doc_controller::dispatch::DISPATCH_OPERATOR_STEERING_STAGE => {
            RouteDispatchAuthorization::LiveTurnSteering { coalesced: false }
        }
        agent_doc_controller::dispatch::DISPATCH_OPERATOR_STEERING_COALESCED_STAGE => {
            RouteDispatchAuthorization::LiveTurnSteering { coalesced: true }
        }
        _ => RouteDispatchAuthorization::Authorized,
    }
}

pub fn authorize_controller_dispatch(
    file: &Path,
    session_id: &str,
    file_path: &str,
    actor: &AuthoritativeActorDispatchTarget,
    command_kind: &str,
    diagnostic_payload: &str,
) -> Result<RouteDispatchAuthorization> {
    let base_dir = registry_base_dir_for_dispatch(file_path);
    let generation = actor.record.generation;
    let dispatch_request = || agent_doc_controller_io::project_controller::DispatchRequest {
        file: file.to_path_buf(),
        session_id: session_id.to_string(),
        pane_id: actor.record.pane_id.clone(),
        generation,
        command_kind: command_kind.to_string(),
        diagnostic_payload: diagnostic_payload.to_string(),
    };
    match agent_doc_controller_io::project_controller::authorize_dispatch(
        &base_dir,
        dispatch_request(),
    ) {
        Ok(authorization) => Ok(route_authorization_from_controller(authorization)),
        Err(err)
            if agent_doc_controller::dispatch::dispatch_error_is_coalesced(&err.to_string()) =>
        {
            Ok(RouteDispatchAuthorization::CoalescedDeduped {
                detail: err.to_string(),
            })
        }
        // `#jbrestale`: a `queue_paused` bail whose pause was written by the churn
        // detector because a STALE supervisor re-injected a head is recoverable —
        // restart the supervisor once, lift the stale-injected pause, and re-dispatch a
        // single time instead of failing closed and forcing manual stale-supervisor
        // recovery. A deliberate operator/spent-preset pause carries no marker and
        // falls through to the terminal arm.
        Err(err) => {
            if let Some(recovery) =
                agent_doc_controller::dispatch::stale_queue_pause_recovery_from_dispatch_error(
                    &err.to_string(),
                )
            {
                recover_dispatch_via_supervisor_restart(
                    file,
                    session_id,
                    &base_dir,
                    generation,
                    recovery,
                    &dispatch_request,
                    err,
                )
            } else {
                Err(err)
            }
        }
    }
}

/// `#jbrestale`: one-shot recovery for a dispatch blocked by a stale-supervisor
/// churn-stop. Restart the supervisor (continue-mode, preserves the live child), lift
/// the stale-injected queue pause, then re-dispatch exactly once. Bounded to a single
/// restart + re-dispatch: a still-paused / re-injected queue (or a genuinely wedged one)
/// surfaces the error to the caller, so there is no restart loop. When the restart could
/// not even be issued, fail closed with the original bail and keep the pane alive.
fn recover_dispatch_via_supervisor_restart(
    file: &Path,
    session_id: &str,
    base_dir: &Path,
    generation: u64,
    recovery: agent_doc_controller::dispatch::StaleQueuePauseRecovery,
    dispatch_request: &dyn Fn() -> agent_doc_controller_io::project_controller::DispatchRequest,
    original_err: anyhow::Error,
) -> Result<RouteDispatchAuthorization> {
    let stale_pid = recovery.stale_pid;
    let outcome_fields = recovery.outcome.log_fields();
    if !restart_via_supervisor(file, session_id) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_dispatch_recovery action=restart_supervisor cause=churn_stop_stale_supervisor stale_pid={stale_pid} result=reexec_failed {outcome_fields}"
            ),
        );
        return Err(original_err);
    }
    // Lift the stale-injected pause so the re-dispatch is not re-blocked by the same
    // churn-stop. Pass the observed generation (the dispatch target's) so the resume is
    // not rejected as `missing_observed_generation`. A failed resume is non-fatal — the
    // re-dispatch below simply fails closed again if the pause somehow survives.
    match agent_doc_controller_io::project_controller::control_queue(
        base_dir,
        Some(file),
        "resume",
        Some(generation),
        Some("#jbrestale: auto-resume after restarting stale supervisor"),
        None,
    ) {
        Ok(_) => {}
        Err(e) => eprintln!(
            "[route] warning: failed to lift stale-injected queue pause for {}: {e}",
            file.display()
        ),
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_dispatch_recovery action=restart_supervisor cause=churn_stop_stale_supervisor stale_pid={stale_pid} result=restarted {outcome_fields}"
        ),
    );
    match agent_doc_controller_io::project_controller::authorize_dispatch(
        base_dir,
        dispatch_request(),
    ) {
        Ok(authorization) => Ok(route_authorization_from_controller(authorization)),
        Err(err)
            if agent_doc_controller::dispatch::dispatch_error_is_coalesced(&err.to_string()) =>
        {
            Ok(RouteDispatchAuthorization::CoalescedDeduped {
                detail: err.to_string(),
            })
        }
        Err(err) => Err(err),
    }
}

/// Shared deduped-success handler for every route dispatch site: log the dedup and
/// hand back the already-running dispatch pane without re-sending the trigger.
pub fn route_dispatch_deduped_pane(
    file: &Path,
    command_kind: &str,
    dispatch_pane: String,
    detail: &str,
) -> String {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_dispatch_deduped file={} pane={} command_kind={} reason=in_flight_coalesce detail={}",
            file.display(),
            dispatch_pane,
            command_kind,
            detail.chars().take(160).collect::<String>(),
        ),
    );
    dispatch_pane
}

pub fn load_authoritative_actor_dispatch_target(
    tmux: &Tmux,
    file: &Path,
    session_id: &str,
    file_path: &str,
    harness: &HarnessConfig,
    respect_tracked_clear_restart: bool,
    enforce_capability_proof: bool,
) -> Result<Option<AuthoritativeActorDispatchTarget>> {
    Ok(load_authoritative_actor_binding(
        tmux,
        file,
        session_id,
        file_path,
        harness,
        respect_tracked_clear_restart,
        enforce_capability_proof,
    )?
    .filter(|target| {
        target.prompt_dispatch_allowed()
            && supervisor_authoritative_actor_dispatch_target_eligible(&target.runtime)
    }))
}

pub fn load_authoritative_actor_for_registered_pane(
    tmux: &Tmux,
    file: &Path,
    session_id: &str,
    file_path: &str,
    pane: &str,
) -> Result<Option<AuthoritativeActorDispatchTarget>> {
    let base_dir = registry_base_dir_for_dispatch(file_path);
    let document_id = agent_doc_session_actor_io::canonical_document_id_in(&base_dir, file_path);
    let record = agent_doc_controller_io::project_controller::load_actor_store(&base_dir)?
        .values()
        .find(|record| {
            record.document_id == document_id
                && record.session_id == session_id
                && record.pane_id == pane
        })
        .cloned();
    let Some(record) = record else {
        return Ok(None);
    };
    if !tmux.pane_alive(&record.pane_id) {
        return Ok(None);
    }
    Ok(Some(AuthoritativeActorDispatchTarget {
        record,
        runtime: query_supervisor_runtime(file, session_id),
        pending_harness_switch: None,
    }))
}

pub fn dispatch_only_can_use_degraded_authoritative_actor(
    actor: &AuthoritativeActorDispatchTarget,
    registered: Option<&str>,
    live_owner: Option<&str>,
) -> bool {
    can_use_degraded_authoritative_actor(DegradedAuthoritativeActorFacts {
        actor_pane: actor.record.pane_id.as_str(),
        transition_caller: actor.record.last_transition.caller.as_str(),
        transition_reason: actor.record.last_transition.reason.as_str(),
        registered_pane: registered,
        live_owner_pane: live_owner,
    })
}

pub fn authoritative_actor_start_wait_terminal_state(
    state: agent_doc_controller::actor::ActorState,
) -> bool {
    agent_doc_controller::dispatch::actor_start_wait_terminal_state(actor_dispatch_state(state))
}

pub fn route_starting_actor_not_ready_log_line(
    file: &Path,
    harness: &HarnessConfig,
    timeout: Duration,
    elapsed: Duration,
    facts: &AuthoritativeActorReadyFacts,
) -> String {
    let file_display = file.display().to_string();
    starting_actor_not_ready_log_line(StartingActorLogFacts {
        file_display: file_display.as_str(),
        harness_binary: harness.binary.as_str(),
        timeout,
        elapsed,
        ready_facts: facts,
    })
}

/// Mark the `Starting` actor the route timed out waiting on as `Blocked`.
///
/// `decided` is the record the timeout was observed against
/// (`#bindingcallersaudit`): the write is fenced on it, so an owner that
/// reached `Ready`/`Busy` (same generation) after the route's last poll is
/// never overwritten with `Blocked`.
pub fn mark_starting_actor_timeout_blocked(
    file: &Path,
    file_path: &str,
    facts: &AuthoritativeActorReadyFacts,
    decided: &agent_doc_controller::actor::ActorRecord,
) {
    match mark_route_lifecycle_fenced(
        file,
        file_path,
        decided,
        agent_doc_controller::actor::ActorState::Blocked,
        STARTING_ACTOR_TIMEOUT_REASON,
    ) {
        Ok(RouteLifecycleWrite::Superseded(current)) => {
            log_route_lifecycle_superseded(
                file,
                decided,
                current.as_ref(),
                "starting_timeout_blocked",
            );
        }
        Ok(RouteLifecycleWrite::Written(updated)) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_authoritative_actor_starting_marked_blocked file={} session={} pane={} generation={} blocker=starting_actor_timeout",
                    file.display(),
                    updated.session_id,
                    updated.pane_id,
                    updated.generation
                ),
            );
        }
        Err(err) => {
            eprintln!(
                "[route] warning: failed to mark timed-out starting actor {} generation {} for {} as blocked: {}",
                facts.pane_id,
                facts.generation,
                file.display(),
                err
            );
        }
    }
}

/// Outcome of a route lifecycle write fenced on the record it decided against
/// (`#bindingcallersaudit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteLifecycleWrite {
    /// The transition committed over the record the route decided against.
    Written(agent_doc_controller::actor::ActorRecord),
    /// The record moved after the route's decision; nothing was written. Carries
    /// the record that stands now, when there is one.
    Superseded(Option<agent_doc_controller::actor::ActorRecord>),
}

/// Whether `current` is still the record write `decided` was read from: same
/// binding, state, and last transition. Any commit after it (an owner's
/// same-generation `Busy`/`Ready`, a rebind, a close) changes one of them.
fn route_lifecycle_decision_still_current(
    decided: &agent_doc_controller::actor::ActorRecord,
    current: &agent_doc_controller::actor::ActorRecord,
) -> bool {
    current.document_id == decided.document_id
        && current.session_id == decided.session_id
        && current.pane_id == decided.pane_id
        && current.generation == decided.generation
        && current.state == decided.state
        && current.last_transition == decided.last_transition
}

/// The owner left a timed-out `Blocked` itself on the same binding.
fn route_lifecycle_owner_recovered(
    decided: &agent_doc_controller::actor::ActorRecord,
    current: &agent_doc_controller::actor::ActorRecord,
) -> bool {
    current.session_id == decided.session_id
        && current.pane_id == decided.pane_id
        && current.generation == decided.generation
        && !matches!(
            current.state,
            agent_doc_controller::actor::ActorState::Blocked
                | agent_doc_controller::actor::ActorState::Closed
        )
}

/// Write a route lifecycle transition (`caller = route`) fenced on `decided`,
/// the record the route observed when it decided (`#bindingcallersaudit`).
///
/// The route's evidence (a ready prompt in the pane, a ready-wait timeout) is
/// projection evidence: it never outranks a commit the owner made after it.
/// The controller's lifecycle transition alone is fenced on the generation,
/// which every lifecycle transition keeps, so a stale route decision landed
/// over the owner's `Busy` (and a `Ready` over a `Busy` released that turn's
/// dispatch receipt). This reads the record with its `ActorRevision`, writes
/// nothing when the record already moved, and otherwise compare-and-swaps the
/// transition on that revision; a lost race reports the newer record.
pub fn mark_route_lifecycle_fenced(
    file: &Path,
    file_path: &str,
    decided: &agent_doc_controller::actor::ActorRecord,
    state: agent_doc_controller::actor::ActorState,
    reason: &str,
) -> Result<RouteLifecycleWrite> {
    mark_route_lifecycle_fenced_with_hook(file, file_path, decided, state, reason, &|| {})
}

/// [`mark_route_lifecycle_fenced`] with a hook between the decision read and
/// the write, so tests interleave an owner commit there deterministically.
pub(crate) fn mark_route_lifecycle_fenced_with_hook(
    file: &Path,
    file_path: &str,
    decided: &agent_doc_controller::actor::ActorRecord,
    state: agent_doc_controller::actor::ActorState,
    reason: &str,
    between_decision_and_write: &dyn Fn(),
) -> Result<RouteLifecycleWrite> {
    let base_dir = registry_base_dir_for_dispatch(file_path);
    let file_key = file.to_string_lossy();
    // `#implementlazilyowned`: one Lazily actor-generation epoch. A route
    // decision is projection evidence, so a lost fence is final (one
    // decision): the newer record is reported, never re-decided over.
    let drive = agent_doc_sqlite::ledger_cas::drive_actor_generation_decisions(
        &file_key,
        1,
        &mut |_| {
            let (current, revision) =
                agent_doc_session_actor_io::load_record_with_revision_in(&base_dir, &file_key)?;
            let Some(current) = current else {
                return Ok(ActorGenerationDecision::Settled(
                    RouteLifecycleWrite::Superseded(None),
                ));
            };
            if !route_lifecycle_decision_still_current(decided, &current) {
                return Ok(ActorGenerationDecision::Settled(
                    RouteLifecycleWrite::Superseded(Some(current)),
                ));
            }
            between_decision_and_write();
            Ok(ActorGenerationDecision::Write {
                authority: agent_doc_sqlite::ledger_cas::ActorGenerationAuthority {
                    generation: current.generation,
                    revision,
                },
                write: current,
            })
        },
        &mut |authority, current| {
            agent_doc_controller_io::project_controller::mark_lifecycle(
                &base_dir,
                agent_doc_controller_io::project_controller::LifecycleRequest {
                    file: file.to_path_buf(),
                    session_id: current.session_id.clone(),
                    pane_id: current.pane_id.clone(),
                    generation: authority.generation,
                    state,
                    caller: "route".to_string(),
                    reason: reason.to_string(),
                    expected_revision: Some(authority.revision),
                },
            )
        },
        &mut |_, _, _, _| {},
    )?;
    match drive {
        ActorGenerationDrive::Settled(write) => Ok(write),
        ActorGenerationDrive::Applied { receipt, .. } => Ok(RouteLifecycleWrite::Written(receipt)),
        ActorGenerationDrive::Exhausted { .. } => {
            let (newer, _) =
                agent_doc_session_actor_io::load_record_with_revision_in(&base_dir, &file_key)?;
            Ok(RouteLifecycleWrite::Superseded(newer))
        }
    }
}

fn log_route_lifecycle_superseded(
    file: &Path,
    decided: &agent_doc_controller::actor::ActorRecord,
    current: Option<&agent_doc_controller::actor::ActorRecord>,
    write: &str,
) {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_authoritative_actor_lifecycle_superseded file={} write={} decided_pane={} decided_generation={} decided_state={} current_pane={} current_generation={} current_state={} current_caller={} current_reason={}",
            file.display(),
            write,
            decided.pane_id,
            decided.generation,
            decided.state.as_str(),
            current.map(|record| record.pane_id.as_str()).unwrap_or("-"),
            current
                .map(|record| record.generation.to_string())
                .unwrap_or_else(|| "-".to_string()),
            current.map(|record| record.state.as_str()).unwrap_or("-"),
            current
                .map(|record| record.last_transition.caller.as_str())
                .unwrap_or("-"),
            current
                .map(|record| record.last_transition.reason.as_str())
                .unwrap_or("-"),
        ),
    );
}

#[cfg(test)]
mod tests {
    #![allow(unused_imports)]
    use super::*;
    use agent_doc_supervisor::ipc_protocol::{IpcMethod, IpcResponse};
    use agent_doc_supervisor_io::ipc::SupervisorIpc;
    use tmux_router::IsolatedTmux;

    /// `#watcherbusyrestart`: the ready-prompt proofs classify the composer,
    /// which needs the SGR styling a plain `capture-pane -p` strips. A Grok
    /// ghost suggestion in an idle box otherwise reads as an operator draft.
    #[test]
    fn ready_prompt_proofs_read_an_ansi_capture() {
        let full = include_str!("authoritative_actor.rs");
        let source = full
            .split_once("\n#[cfg(test)]\nmod tests {")
            .map(|(production, _)| production)
            .expect("authoritative_actor.rs must keep its tests behind #[cfg(test)]");
        assert!(
            source.contains("pane_ready_prompt_candidate(tmux, &target.record.pane_id"),
            "ready-prompt proof moved; update this guard"
        );
        assert!(
            !source.contains("agent_doc_tmux_io::capture_pane(tmux,"),
            "a composer-classifying ready proof is reading a plain capture again"
        );
        // `#plaincaptureghost`: the route's startup, auto-start and
        // dispatch-start composer checks classify the same composer, so they
        // must not read a plain `capture-pane -p` either. Production code only;
        // a test fixture may still name the plain helper.
        for (name, full) in [
            ("startup_ready.rs", include_str!("startup_ready.rs")),
            ("dispatch_start.rs", include_str!("dispatch_start.rs")),
            (
                "direct_pane_dispatch.rs",
                include_str!("direct_pane_dispatch.rs"),
            ),
        ] {
            let production = full
                .split_once("\n#[cfg(test)]\nmod tests {")
                .map_or(full, |(production, _)| production);
            assert!(
                production.contains("capture_pane_with_ansi("),
                "{name}: composer check moved; update this guard"
            );
            assert!(
                !production.contains("agent_doc_tmux_io::capture_pane("),
                "{name}: a route composer check is reading a plain capture again; \
                 use capture_pane_with_ansi and composer_text_without_ghost_suggestions"
            );
        }
        // `#plaincapturepassthrough`: dispatch.rs keeps plain captures for busy
        // cues and diagnostic snapshots, so this pins the one composer check it
        // has that reads pane text as a draft: the pass-through stranded-draft
        // repair, and the projection every one of its looks goes through.
        let dispatch = include_str!("dispatch.rs");
        let repair = dispatch
            .split_once("fn repair_pass_through_stranded_draft(")
            .and_then(|(_, rest)| rest.split_once("\nfn pass_through_draft_and_busy("))
            .map(|(repair, _)| repair)
            .expect("pass-through repair moved; update this guard");
        assert!(
            repair.contains("agent_doc_tmux_io::capture_pane_with_ansi(tmux, pane)")
                && repair.contains("pass_through_draft_and_busy(&captured, trigger, harness)"),
            "the pass-through repair must read a styled capture through its projection"
        );
        assert!(
            !repair.contains("agent_doc_tmux_io::capture_pane("),
            "the pass-through repair is reading a plain capture again"
        );
        let projection = dispatch
            .split_once("\nfn pass_through_draft_and_busy(")
            .and_then(|(_, rest)| rest.split_once("\nfn send_pass_through_stranded_draft_enter("))
            .map(|(projection, _)| projection)
            .expect("pass-through projection moved; update this guard");
        assert!(
            projection.contains("composer_text_without_ghost_suggestions(captured)"),
            "the pass-through repair must match the trigger against the ghost-free projection"
        );
        let harness = agent_doc_harness::HarnessConfig::grok();
        let idle_with_ghost = concat!(
            "╭────────────────────────╮\n",
            "│ ❯ \x1b[3;38;2;88;88;88magent-doc tasks/sample.md\x1b[0m │\n",
            "╰──── Grok 4.7 (high) ───╯\n",
            "Tab/→:accept suggestion  │  Shift+Tab:mode  │  Ctrl+x:shortcuts\n",
        );
        assert!(agent_doc_harness::ready_prompt_candidate(idle_with_ghost, &harness).is_some());
        let plain = agent_doc_turn_executor_tmux::prompt::strip_ansi(idle_with_ghost);
        assert!(
            agent_doc_harness::ready_prompt_candidate(&plain, &harness).is_none(),
            "the plain capture is exactly what lost the ghost style"
        );
    }

    fn test_cwd() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    struct ScopedCurrentDir {
        prev_cwd: std::path::PathBuf,
    }

    impl ScopedCurrentDir {
        fn set(path: &std::path::Path) -> Self {
            let prev_cwd = std::env::current_dir().unwrap_or_else(|_| test_cwd());
            std::env::set_current_dir(path).unwrap();
            Self { prev_cwd }
        }
    }

    impl Drop for ScopedCurrentDir {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.prev_cwd);
        }
    }

    fn test_actor_record(pane_id: &str) -> agent_doc_controller::actor::ActorRecord {
        agent_doc_controller::actor::ActorRecord {
            document_id: "test-doc".to_string(),
            session_id: "test-session".to_string(),
            generation: 1,
            pane_id: pane_id.to_string(),
            window_id: "@1".to_string(),
            harness: "codex".to_string(),
            state: agent_doc_controller::actor::ActorState::Ready,
            last_transition: agent_doc_controller::actor::ActorLastTransition {
                caller: "test".to_string(),
                reason: "test".to_string(),
                timestamp: 0,
                prior_generation: 0,
                new_generation: 1,
            },
        }
    }

    fn test_degraded_actor(pane_id: &str) -> AuthoritativeActorDispatchTarget {
        AuthoritativeActorDispatchTarget {
            record: test_actor_record(pane_id),
            runtime: SupervisorRuntime {
                health: SupervisorHealth::NoSocket,
                actor_state: None,
                current_harness: None,
            },
            pending_harness_switch: None,
        }
    }

    #[test]
    fn pending_harness_switch_target_never_allows_prompt_dispatch() {
        let mut actor = test_degraded_actor("%1");
        assert!(actor.prompt_dispatch_allowed());

        actor.pending_harness_switch = Some(PendingHarnessSwitch {
            previous_harness: "claude-code".to_string(),
            target_harness: "codex".to_string(),
            queue_paused: false,
            restart_in_flight: false,
        });

        assert!(!actor.prompt_dispatch_allowed());
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn load_authoritative_actor_dispatch_target_accepts_normalized_claude_harness_identity() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso =
            agent_doc_tmux_io::isolated_test_tmux("route-test-authoritative-actor-claude-harness");
        let session = "claude";
        let cwd = test_cwd();
        let actor_pane = iso.auto_start(session, &cwd).unwrap();

        let doc = dir.path().join("session.md");
        std::fs::write(
            &doc,
            "---\nagent: claude\n---\n\n<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n",
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-authoritative-actor-claude";
        let actor_window = iso.pane_window(&actor_pane).unwrap();
        agent_doc_session_actor_io::project_binding_in(
            dir.path(),
            &file_path,
            session_id,
            &actor_pane,
            &actor_window,
            "route",
            "dispatch_bind",
        )
        .unwrap();

        let mut ipc = SupervisorIpc::start(dir.path(), session_id, move |method| match method {
            IpcMethod::State => IpcResponse::ok(serde_json::json!({
                "running": true,
                "state": "healthy",
                "actor_state": "ready",
                "restart_count": 0
            })),
            IpcMethod::Inject { .. } | IpcMethod::Clear { .. } => IpcResponse::ok_empty(),
            IpcMethod::Restart { .. } => IpcResponse::ok_empty(),
            IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
            IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                IpcResponse::ok_empty()
            }
        })
        .unwrap();

        let actor = load_authoritative_actor_dispatch_target(
            &iso,
            &doc,
            session_id,
            &file_path,
            &HarnessConfig::claude(),
            true,
            true,
        )
        .expect("normalized Claude harness name should not fail the authoritative actor lookup")
        .expect("healthy actor record should remain dispatchable");
        assert_eq!(actor.record.harness, "claude-code");
        assert_eq!(actor.record.pane_id, actor_pane);

        ipc.stop();
    }
    #[test]
    fn dispatch_only_can_use_degraded_authoritative_actor_returns_true_when_registered_matches() {
        let actor = test_degraded_actor("%42");
        assert!(dispatch_only_can_use_degraded_authoritative_actor(
            &actor,
            Some("%42"),
            None,
        ));
    }
    #[test]
    fn dispatch_only_can_use_degraded_authoritative_actor_returns_true_when_live_owner_matches() {
        let actor = test_degraded_actor("%42");
        assert!(dispatch_only_can_use_degraded_authoritative_actor(
            &actor,
            None,
            Some("%42"),
        ));
    }
    #[test]
    fn dispatch_only_can_use_degraded_authoritative_actor_returns_true_when_both_match() {
        let actor = test_degraded_actor("%42");
        assert!(dispatch_only_can_use_degraded_authoritative_actor(
            &actor,
            Some("%42"),
            Some("%42"),
        ));
    }
    #[test]
    fn dispatch_only_can_use_degraded_authoritative_actor_returns_false_when_no_match() {
        let actor = test_degraded_actor("%42");
        assert!(!dispatch_only_can_use_degraded_authoritative_actor(
            &actor,
            Some("%99"),
            Some("%99"),
        ));
    }
    #[test]
    fn dispatch_only_can_use_degraded_authoritative_actor_returns_false_when_none_provided() {
        let actor = test_degraded_actor("%42");
        assert!(!dispatch_only_can_use_degraded_authoritative_actor(
            &actor, None, None,
        ));
    }
    #[test]
    fn document_declares_expected_harness_normalizes_claude_alias() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "---\nagent: claude\n---\n").unwrap();
        assert!(document_declares_expected_harness(&doc, "claude-code"));
        assert!(!document_declares_expected_harness(&doc, "codex"));
    }

    // ----- `#bindingcallersaudit`: route lifecycle writes fenced on the
    // record they decided against. No tmux: the decision record is seeded in
    // the project's state DB and the controller's lifecycle transition runs
    // in-process (`test-support`). The hook lands an owner commit between the
    // route's decision read and its write, deterministically.

    struct RouteLifecycleFixture {
        _dir: tempfile::TempDir,
        doc: std::path::PathBuf,
        file_path: String,
        root: std::path::PathBuf,
    }

    impl RouteLifecycleFixture {
        fn new(state: agent_doc_controller::actor::ActorState, caller: &str, reason: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
            let doc = root.join("route-lifecycle.md");
            std::fs::write(&doc, "---\nagent: codex\n---\n").unwrap();
            let file_path = doc.to_string_lossy().to_string();
            agent_doc_controller_io::project_controller::store_actor_record(
                &root,
                None,
                &agent_doc_controller::actor::ActorRecord {
                    document_id: agent_doc_session_actor_io::canonical_document_id_in(
                        &root, &file_path,
                    ),
                    session_id: "route-lifecycle-session".to_string(),
                    generation: 3,
                    pane_id: "%91".to_string(),
                    window_id: "@9".to_string(),
                    harness: "codex".to_string(),
                    state,
                    last_transition: agent_doc_controller::actor::ActorLastTransition {
                        caller: caller.to_string(),
                        reason: reason.to_string(),
                        timestamp: 1,
                        prior_generation: 2,
                        new_generation: 3,
                    },
                },
            )
            .unwrap();
            Self {
                _dir: dir,
                doc,
                file_path,
                root,
            }
        }

        fn record(&self) -> agent_doc_controller::actor::ActorRecord {
            agent_doc_session_actor_io::load_record_with_revision_in(
                &self.root,
                &self.doc.to_string_lossy(),
            )
            .unwrap()
            .0
            .expect("seeded actor record")
        }

        /// The owner's own same-generation lifecycle transition (generation
        /// fence only, as supervisors write it).
        fn owner_transition(
            &self,
            state: agent_doc_controller::actor::ActorState,
            caller: &str,
            reason: &str,
        ) {
            let current = self.record();
            agent_doc_controller_io::project_controller::mark_lifecycle(
                &self.root,
                agent_doc_controller_io::project_controller::LifecycleRequest {
                    file: self.doc.clone(),
                    session_id: current.session_id,
                    pane_id: current.pane_id,
                    generation: current.generation,
                    state,
                    caller: caller.to_string(),
                    reason: reason.to_string(),
                    expected_revision: None,
                },
            )
            .unwrap();
        }
    }

    #[test]
    fn route_lifecycle_write_commits_over_the_unchanged_decision_record() {
        use agent_doc_controller::actor::ActorState;
        let fx = RouteLifecycleFixture::new(ActorState::Starting, "start", "session_start");
        let decided = fx.record();
        let outcome = mark_route_lifecycle_fenced(
            &fx.doc,
            &fx.file_path,
            &decided,
            ActorState::Ready,
            "dispatch_ready_prompt",
        )
        .unwrap();
        let RouteLifecycleWrite::Written(updated) = outcome else {
            panic!("an unchanged decision record must take the route's write: {outcome:?}");
        };
        assert_eq!(updated.state, ActorState::Ready);
        let stored = fx.record();
        assert_eq!(stored.state, ActorState::Ready);
        assert_eq!(stored.last_transition.caller, "route");
        assert_eq!(stored.last_transition.reason, "dispatch_ready_prompt");
        assert_eq!(stored.generation, decided.generation);
    }

    #[test]
    fn route_ready_promotion_never_overwrites_an_owner_busy_committed_after_the_decision() {
        use agent_doc_controller::actor::ActorState;
        let fx = RouteLifecycleFixture::new(ActorState::Starting, "start", "session_start");
        let decided = fx.record();
        let outcome = mark_route_lifecycle_fenced_with_hook(
            &fx.doc,
            &fx.file_path,
            &decided,
            ActorState::Ready,
            "dispatch_ready_prompt",
            &|| fx.owner_transition(ActorState::Busy, "dispatch", "dispatch_turn_started"),
        )
        .unwrap();
        let RouteLifecycleWrite::Superseded(Some(current)) = outcome else {
            panic!("the owner's same-generation Busy must supersede the route: {outcome:?}");
        };
        assert_eq!(current.state, ActorState::Busy);
        let stored = fx.record();
        assert_eq!(
            stored.state,
            ActorState::Busy,
            "route wrote Ready over a live Busy turn"
        );
        assert_eq!(stored.last_transition.caller, "dispatch");
        assert_eq!(stored.generation, decided.generation);
    }

    #[test]
    fn route_starting_timeout_block_never_overwrites_an_owner_ready_committed_after_the_decision() {
        use agent_doc_controller::actor::ActorState;
        let fx = RouteLifecycleFixture::new(ActorState::Starting, "start", "session_start");
        let decided = fx.record();
        let outcome = mark_route_lifecycle_fenced_with_hook(
            &fx.doc,
            &fx.file_path,
            &decided,
            ActorState::Blocked,
            STARTING_ACTOR_TIMEOUT_REASON,
            &|| fx.owner_transition(ActorState::Ready, "supervisor", "prompt_ready"),
        )
        .unwrap();
        assert!(
            matches!(&outcome, RouteLifecycleWrite::Superseded(Some(current)) if current.state == ActorState::Ready),
            "the owner's Ready must supersede the route's timeout block: {outcome:?}"
        );
        let stored = fx.record();
        assert_eq!(
            stored.state,
            ActorState::Ready,
            "route blocked an owner that reached Ready"
        );
        assert_eq!(stored.last_transition.reason, "prompt_ready");
    }

    #[test]
    fn route_starting_timeout_recovery_never_resurrects_an_owner_close_committed_after_the_decision()
     {
        use agent_doc_controller::actor::ActorState;
        let fx =
            RouteLifecycleFixture::new(ActorState::Blocked, "route", STARTING_ACTOR_TIMEOUT_REASON);
        let decided = fx.record();
        let outcome = mark_route_lifecycle_fenced_with_hook(
            &fx.doc,
            &fx.file_path,
            &decided,
            ActorState::Ready,
            "dispatch_ready_prompt",
            &|| fx.owner_transition(ActorState::Closed, "supervisor", "agent_exit"),
        )
        .unwrap();
        let RouteLifecycleWrite::Superseded(Some(current)) = outcome else {
            panic!("the owner's close must supersede the route's recovery: {outcome:?}");
        };
        assert_eq!(fx.record().state, ActorState::Closed);
        assert!(
            !route_lifecycle_owner_recovered(&decided, &current),
            "a closed owner is not a recovered one: the route must not follow it as dispatchable"
        );
    }

    #[test]
    fn route_lifecycle_write_skips_a_decision_record_that_already_moved() {
        use agent_doc_controller::actor::ActorState;
        let fx = RouteLifecycleFixture::new(ActorState::Starting, "start", "session_start");
        let decided = fx.record();
        // The owner committed before the route's write even read the record:
        // the route's decision is stale and nothing is written.
        fx.owner_transition(ActorState::Busy, "dispatch", "dispatch_turn_started");
        let outcome = mark_route_lifecycle_fenced(
            &fx.doc,
            &fx.file_path,
            &decided,
            ActorState::Ready,
            "dispatch_ready_prompt",
        )
        .unwrap();
        assert!(
            matches!(&outcome, RouteLifecycleWrite::Superseded(Some(current)) if current.state == ActorState::Busy),
            "a stale route decision must not write: {outcome:?}"
        );
        assert_eq!(fx.record().state, ActorState::Busy);
        assert_eq!(fx.record().last_transition.caller, "dispatch");
    }

    #[test]
    fn route_starting_timeout_recovery_follows_an_owner_that_recovered_itself() {
        use agent_doc_controller::actor::ActorState;
        let decided = {
            let mut record = test_actor_record("%91");
            record.state = ActorState::Blocked;
            record.last_transition.reason = STARTING_ACTOR_TIMEOUT_REASON.to_string();
            record
        };
        let mut current = decided.clone();
        current.state = ActorState::Ready;
        assert!(route_lifecycle_owner_recovered(&decided, &current));
        current.pane_id = "%92".to_string();
        assert!(
            !route_lifecycle_owner_recovered(&decided, &current),
            "an owner on another pane is not this binding's recovery"
        );
    }
}
