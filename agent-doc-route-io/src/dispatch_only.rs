//! Dispatch-only route reopen I/O.

mod proof;
pub use proof::{
    DispatchOnlyBugReportFacts, dispatch_only_dispatch_start_proof_required,
    dispatch_only_sent_console_message_for, dispatch_only_sent_log_message_for,
    require_dispatch_only_dispatch_start_proof, wait_for_dispatch_only_recycle_inflight_settle,
};

use anyhow::Result;
use std::path::Path;
use std::time::{Duration, Instant};
use tmux_router::Tmux;

use crate::admission_projection::wait_for_start_projection;
use crate::authoritative_actor::{
    ManagedCapabilityProofStatus, authoritative_actor_ready_facts_from_target,
    current_generation_ready_prompt_proven, load_authoritative_actor_binding,
    managed_capability_proof_status,
};
use crate::busy_pane::{
    BusyPaneInterruptRecoveryOutcome, ExistingPaneDispatchReadiness,
    attempt_busy_existing_pane_auto_fix, attempt_busy_existing_pane_interrupt_recovery,
    ensure_existing_pane_ready_for_dispatch,
};
use crate::dispatch::{
    DirectPaneDispatchOptions, RouteDispatchBugReportFacts, RouteDispatchEffects,
    SupervisorIpcDispatchOptions, dispatch_routed_reopen_with_mode,
    dispatch_via_supervisor_ipc_with_mode,
};
use crate::dispatch_recovery::{
    StartingPaneRecoveryWaitOptions, wait_for_starting_pane_recovery_target,
};
use crate::dispatch_target::bind_running_dispatch_target;
use crate::launch_contract::reapply_codex_launch_contract_before_reuse;
use crate::restart_handoff::wait_for_busy_restart_handoff;
use crate::startup_ready::{pane_composer_projection, wait_for_agent_ready_outcome};
use crate::supervisor_runtime::restart_via_supervisor_with_mode;
use agent_doc_controller::dispatch::{
    AgentAddressedComposerRefusalFacts, AuthoritativeActorDispatchIntent,
    AuthoritativeActorDispatchOrigin, BusyPaneAutoFixOutcome, DirectPaneSubmitPolicy,
    DispatchOnlyActiveTurnActorFacts, DispatchOnlyActiveTurnProvenance,
    DispatchOnlyActiveTurnRefusalDecision, DispatchOnlyActiveTurnRefusalMessageFacts,
    DispatchOnlyAlreadyRunningMessageFacts, DispatchOnlyBlockerRecoveryHintFacts,
    DispatchOnlyReadyProbeResolutionFacts, DispatchOnlyReopenDelivery, DispatchOnlyRouteCycleStamp,
    DispatchOnlyStartingPaneActorReadyFacts, DispatchOnlyStartingPaneDraftMessageFacts,
    DispatchOnlyStartingPaneNotReadyMessageFacts, RoutedReopenGuardReason, StartingPaneBlocker,
    agent_addressed_composer_refusal_message, classify_direct_pane_submit_policy,
    classify_dispatch_only_active_turn_provenance, decide_dispatch_only_active_turn_refusal,
    dispatch_only_active_turn_refusal_message, dispatch_only_already_running_message,
    dispatch_only_blocked_guard_reason, dispatch_only_blocker_recovery_hint,
    dispatch_only_effective_ready_probe_required, dispatch_only_route_cycle_owns_input,
    dispatch_only_route_superseded_by_new_cycle, dispatch_only_should_print_unproven_progress,
    dispatch_only_starting_pane_actor_settled, dispatch_only_starting_pane_draft_message,
    dispatch_only_starting_pane_not_ready_message, prompt_ready_barrier_failed_event,
    routed_admission_timeout_with_client_deadline,
};
use agent_doc_harness::{HarnessConfig, PaneComposerProjection};
use agent_doc_supervisor::route_runtime::authoritative_actor_dispatch_target_eligible as supervisor_authoritative_actor_dispatch_target_eligible;
use agent_doc_supervisor::startup_miss::StartingPaneRecoveryTarget;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchOnlyQueuedPromptOutcome {
    pub prompt_text: String,
    pub appended: bool,
    pub already_present: bool,
    pub superseded: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct DispatchOnlyRouteEffects {
    pub route_dispatch_effects: RouteDispatchEffects,
    pub enqueue_route_dispatch_prompt:
        fn(&Path, &str, &str, bool) -> Result<DispatchOnlyQueuedPromptOutcome>,
    pub emit_busy_route_queued_diagnostic: fn(&Tmux, &str, &Path, &HarnessConfig),
    pub emit_busy_route_diagnostic: fn(&Tmux, &str, &Path, &HarnessConfig),
    pub dispatch_only_starting_pane_ready_timeout: fn(&HarnessConfig) -> Duration,
    pub file_route_dispatch_bug_report: for<'a> fn(RouteDispatchBugReportFacts<'a>),
}

fn remaining_ready_wait(deadline: Instant, now: Instant) -> Duration {
    deadline.saturating_duration_since(now)
}

fn dispatch_only_starting_pane_blocker(
    projection: &PaneComposerProjection,
    trigger: &str,
    clear_command: &str,
) -> StartingPaneBlocker {
    match projection {
        PaneComposerProjection::OperatorDraft { preview } => {
            StartingPaneBlocker::from_composer_draft_for_trigger_and_clear(
                Some(preview),
                Some(trigger),
                Some(clear_command),
            )
        }
        PaneComposerProjection::AgentAddressed { .. } => StartingPaneBlocker::AgentAddressed,
        PaneComposerProjection::ReadyEmpty { .. }
        | PaneComposerProjection::Busy
        | PaneComposerProjection::Absent => StartingPaneBlocker::Booting,
    }
}

/// Run the one-shot recovery effect in causal order: submit the already-typed
/// trigger once, then observe the reactive admission projection.
fn submit_stranded_trigger_then_await_projection(
    submit: impl FnOnce() -> Result<()>,
    await_projection: impl FnOnce() -> bool,
) -> Result<bool> {
    submit()?;
    Ok(await_projection())
}

/// Run the bounded context-clear recovery in causal order: submit the command
/// already present in the composer, record that clear against the document,
/// then prove that the harness returned to a fresh ready prompt.
fn submit_context_clear_then_await_ready(
    submit: impl FnOnce() -> Result<()>,
    record_clear: impl FnOnce() -> Result<()>,
    await_ready: impl FnOnce() -> bool,
) -> Result<bool> {
    submit()?;
    record_clear()?;
    Ok(await_ready())
}

fn submit_stranded_context_clear_dispatch_only(
    tmux: &Tmux,
    file: &Path,
    session_id: &str,
    pane: &str,
    harness: &HarnessConfig,
    timeout: Duration,
) -> Result<()> {
    let clear_command = harness.context_clear_command();
    let submit_key = agent_doc_tmux_commands::tmux_submit_key_for_harness(&harness.binary);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_dispatch_only_context_clear_resubmit file={} pane={} harness={} command={} submit_key={} timeout_millis={} note=exact context-clear command remained unsubmitted; resending bare submit once",
            file.display(),
            pane,
            harness.binary,
            clear_command,
            submit_key,
            timeout.as_millis(),
        ),
    );
    eprintln!(
        "[route] dispatch-only {} reopen for {} found the exact {} command stranded in pane {}; resending {} once before the document trigger",
        harness.binary,
        file.display(),
        clear_command,
        pane,
        submit_key,
    );

    let ready = submit_context_clear_then_await_ready(
        || {
            agent_doc_tmux_io::send_key_logged(
                tmux,
                pane,
                submit_key,
                agent_doc_tmux_io::input_diag::InputDiagSink::new(
                    Some(file),
                    agent_doc_ops_log_io::log_op,
                ),
                "route.dispatch_only_context_clear_resubmit",
            )?;
            Ok(())
        },
        || {
            if matches!(harness.binary.as_str(), "codex" | "opencode") {
                agent_doc_codex_hook_io::record_external_prompt_for_file(
                    file,
                    session_id,
                    clear_command,
                )?;
            }
            Ok(())
        },
        || wait_for_agent_ready_outcome(tmux, pane, timeout, harness).is_ready(),
    )?;
    if !ready {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_dispatch_only_context_clear_resubmit_missing file={} pane={} harness={} command={} timeout_millis={}",
                file.display(),
                pane,
                harness.binary,
                clear_command,
                timeout.as_millis(),
            ),
        );
        anyhow::bail!(
            "dispatch-only {} reopen submitted the stranded {} command once in pane {} for {}, but the harness did not return to a fresh ready prompt within {}ms",
            harness.binary,
            clear_command,
            pane,
            file.display(),
            timeout.as_millis(),
        );
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_dispatch_only_context_clear_resubmit_ready file={} pane={} harness={} command={} timeout_millis={}",
            file.display(),
            pane,
            harness.binary,
            clear_command,
            timeout.as_millis(),
        ),
    );
    Ok(())
}

fn resubmit_stranded_dispatch_only_trigger(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    harness: &HarnessConfig,
    baseline: Option<&agent_doc_cycle_state_io::CycleState>,
) -> Result<()> {
    let submit_key = agent_doc_tmux_commands::tmux_submit_key_for_harness(&harness.binary);
    let admission_timeout = routed_admission_timeout_with_client_deadline(
        true,
        cfg!(test),
        crate::invocation::wait_for_ready_override(),
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_dispatch_only_stranded_trigger_resubmit file={} pane={} harness={} submit_key={} timeout_secs={} note=exact agent-doc trigger remained unsubmitted; resending bare submit once",
            file.display(),
            pane,
            harness.binary,
            submit_key,
            admission_timeout.as_secs(),
        ),
    );
    eprintln!(
        "[route] dispatch-only {} reopen for {} found agent-doc's exact trigger stranded in pane {}; resending {} once and awaiting admission",
        harness.binary,
        file.display(),
        pane,
        submit_key,
    );

    let projected = submit_stranded_trigger_then_await_projection(
        || {
            Ok(agent_doc_tmux_io::send_key_logged(
                tmux,
                pane,
                submit_key,
                agent_doc_tmux_io::input_diag::InputDiagSink::new(
                    Some(file),
                    agent_doc_ops_log_io::log_op,
                ),
                "route.dispatch_only_stranded_trigger_resubmit",
            )?)
        },
        || wait_for_start_projection(file, baseline, admission_timeout).is_some(),
    )?;
    if !projected {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_dispatch_only_stranded_trigger_resubmit_missing file={} pane={} harness={} timeout_secs={}",
                file.display(),
                pane,
                harness.binary,
                admission_timeout.as_secs(),
            ),
        );
        anyhow::bail!(
            "dispatch-only {} reopen resubmitted the stranded agent-doc trigger once in pane {} for {}, but no new document cycle reached the admission projection after {}s",
            harness.binary,
            pane,
            file.display(),
            admission_timeout.as_secs(),
        );
    }

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_dispatch_only_stranded_trigger_projected file={} pane={} harness={} timeout_secs={}",
            file.display(),
            pane,
            harness.binary,
            admission_timeout.as_secs(),
        ),
    );
    Ok(())
}

/// `#grokreopen`: read who made the dispatch pane busy from the authoritative
/// actor record. A missing or unreadable record attributes nothing.
fn dispatch_only_active_turn_provenance(
    tmux: &Tmux,
    file: &Path,
    session_id: &str,
    file_path: &str,
    dispatch_pane: &str,
    harness: &HarnessConfig,
) -> DispatchOnlyActiveTurnProvenance {
    let actor = match load_authoritative_actor_binding(
        tmux, file, session_id, file_path, harness, false, false,
    ) {
        Ok(actor) => actor,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_dispatch_only_active_turn_actor_probe_failed file={} pane={} harness={} error={}",
                    file.display(),
                    dispatch_pane,
                    harness.binary,
                    agent_doc_secret_redact::redact(&err.to_string())
                ),
            );
            None
        }
    };
    classify_dispatch_only_active_turn_provenance(actor.as_ref().map(|actor| {
        DispatchOnlyActiveTurnActorFacts {
            requested_pane: dispatch_pane,
            actor_pane: &actor.record.pane_id,
            actor_busy: actor.actor_state() == agent_doc_controller::actor::ActorState::Busy,
            transition_reason: &actor.record.last_transition.reason,
            transition_timestamp_secs: actor.record.last_transition.timestamp,
        }
    }))
}

fn dispatch_only_starting_pane_settled_via_authoritative_actor(
    tmux: &Tmux,
    file: &Path,
    session_id: &str,
    file_path: &str,
    dispatch_pane: &str,
    harness: &HarnessConfig,
) -> bool {
    let actor = match load_authoritative_actor_binding(
        tmux, file, session_id, file_path, harness, false, false,
    ) {
        Ok(Some(actor)) => actor,
        Ok(None) => return false,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_dispatch_only_starting_pane_actor_probe_failed file={} pane={} harness={} error={}",
                    file.display(),
                    dispatch_pane,
                    harness.binary,
                    agent_doc_secret_redact::redact(&err.to_string())
                ),
            );
            return false;
        }
    };
    let prompt_ready = current_generation_ready_prompt_proven(tmux, &actor, harness);
    // Escapes preserved: `dispatch_only_blocker_reason` reaches
    // `protected_prompt_input_reason`, which uses the dim/faint styling of the
    // composer body to tell a ghost hint from real unsent input.
    let recognized_blocker = agent_doc_tmux_io::capture_pane_with_ansi(tmux, dispatch_pane)
        .ok()
        .and_then(|content| agent_doc_harness::dispatch_only_blocker_reason(harness, &content));
    let ready_facts = authoritative_actor_ready_facts_from_target(&actor, prompt_ready);
    if !dispatch_only_starting_pane_actor_settled(
        DispatchOnlyStartingPaneActorReadyFacts {
            requested_pane: dispatch_pane,
            ready_facts: &ready_facts,
            dispatch_eligible: supervisor_authoritative_actor_dispatch_target_eligible(
                &actor.runtime,
            ),
        },
        recognized_blocker.is_some(),
    ) {
        return false;
    }

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_dispatch_only_starting_pane_settled_via_actor_state file={} pane={} harness={} generation={} runtime_state={} transition={} prompt_ready={} recognized_blocker={}",
            file.display(),
            dispatch_pane,
            harness.binary,
            actor.record.generation,
            actor.runtime.actor_state_label(),
            actor.record.last_transition.reason,
            prompt_ready,
            recognized_blocker.as_deref().unwrap_or("none"),
        ),
    );
    true
}

/// `#jbdisprecycle` — refused-because-supervisor-recycling error. Distinct from
/// the not-booted-yet error: the pane may already be at a prompt, but the
/// project supervisor is mid-`execve` hot-reload, so a trigger typed now would
/// be dropped before submit. Fail closed (don't type) and let the caller retry
/// once the recycle settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DispatchOnlyBlockerAction {
    AlreadyQueuedTrigger,
    StopHookOwnsQueueContinuation,
    SubmitPlainTrigger,
    /// GH #319: an automated origin found a live active turn where
    /// an operator plain trigger would steer. Submit nothing and defer.
    DeferAutomatedActiveTurn,
    QueuePrompt(&'static str),
    Refuse,
}

/// GH #319: the active-turn plain-trigger submit is operator
/// real-time steering. An automated (controller-originated) route reaching the
/// same pane-level blocker defers instead, so the pre-submit capture is a second
/// fence behind the authoritative-actor classification.
fn gate_dispatch_only_blocker_action_by_origin(
    origin: AuthoritativeActorDispatchOrigin,
    action: DispatchOnlyBlockerAction,
) -> DispatchOnlyBlockerAction {
    match (origin, action) {
        (
            AuthoritativeActorDispatchOrigin::AutomatedBackground,
            DispatchOnlyBlockerAction::SubmitPlainTrigger,
        ) => DispatchOnlyBlockerAction::DeferAutomatedActiveTurn,
        (_, action) => action,
    }
}

fn classify_dispatch_only_blocker(
    intent: AuthoritativeActorDispatchIntent,
    harness_binary: &str,
    blocker_reason: &str,
    has_queue_prompt: bool,
    requested_trigger_already_queued: bool,
    active_auto_queue_owns_codex_stop: bool,
) -> DispatchOnlyBlockerAction {
    // Codex leaves an accepted type-ahead message visible in the composer while
    // the active turn runs and labels that surface `tab to queue message`. If
    // the visible draft is exactly this route's trigger, the reopen has already
    // crossed the pane-input boundary. The exact-draft projection is computed
    // by the caller; a trigger plus any operator text remains fail-closed.
    if blocker_reason == "queued draft in composer" && requested_trigger_already_queued {
        return DispatchOnlyBlockerAction::AlreadyQueuedTrigger;
    }
    // Codex Stop `decision: "block"` is itself the queue continuation
    // transport. Typing a second plain trigger into the active-turn composer
    // races that host-generated follow-up and can strand both inputs. While an
    // active auto queue has a pending prompt, the Stop hook exclusively owns
    // the active -> continuation transition.
    if active_auto_queue_owns_codex_stop
        && intent == AuthoritativeActorDispatchIntent::PlainTrigger
        && harness_binary == "codex"
        && blocker_reason == "active codex turn"
    {
        return DispatchOnlyBlockerAction::StopHookOwnsQueueContinuation;
    }
    if intent == AuthoritativeActorDispatchIntent::PlainTrigger
        && agent_doc_queue::route_dispatch::dispatch_active_turn_accepts_plain_trigger(
            harness_binary,
            blocker_reason,
        )
    {
        return DispatchOnlyBlockerAction::SubmitPlainTrigger;
    }
    if has_queue_prompt
        && let Some(source) = agent_doc_queue::route_dispatch::dispatch_active_turn_queue_source(
            harness_binary,
            blocker_reason,
        )
    {
        return DispatchOnlyBlockerAction::QueuePrompt(source);
    }
    DispatchOnlyBlockerAction::Refuse
}

/// The cycle identity and phase that decide pane-input ownership.
///
/// The raw closeout projection phase can regress after a commit: a retained
/// pending write projected after `commit_success` re-stamps `write_applied` on
/// the committed cycle. `session-check` reads the reconstructed cycle state,
/// where the terminal turn-intent checkpoint wins, and reports `committed`;
/// reading the raw phase here made the route treat that finished cycle as open
/// forever, so every Run Agent Doc logged `route_dispatch_only_cycle_owns_input`
/// and typed nothing (`#fpenoop`, 2026-09-30). The same resolution
/// (`resolve_closeout_phase`) now governs both. A reconstruction failure keeps
/// the raw projection, which fails closed.
fn route_cycle_ownership_stamp(
    file: &Path,
) -> Result<(Option<String>, Option<agent_doc_turn::CyclePhase>)> {
    let projection = agent_doc_cycle_state_io::load_closeout_projection(file)?;
    let cycle_id = projection
        .as_ref()
        .and_then(|projection| projection.cycle_id.clone());
    let phase = projection.as_ref().and_then(|projection| projection.phase);
    let reconstructed = if phase.is_some_and(|phase| phase.is_open()) {
        agent_doc_cycle_state_io::load(file).ok().flatten()
    } else {
        None
    };
    let resolved = route_ownership_phase(
        cycle_id.as_deref(),
        phase,
        reconstructed
            .as_ref()
            .map(|state| (state.cycle_id.as_str(), state.phase)),
    );
    Ok((cycle_id, resolved))
}

/// Pure core of [`route_cycle_ownership_stamp`]: an open projected phase yields
/// to the reconstructed phase of the SAME cycle; anything else keeps the
/// projection.
fn route_ownership_phase(
    projected_cycle: Option<&str>,
    projected_phase: Option<agent_doc_turn::CyclePhase>,
    reconstructed: Option<(&str, agent_doc_turn::CyclePhase)>,
) -> Option<agent_doc_turn::CyclePhase> {
    match (projected_phase, reconstructed) {
        (Some(phase), Some((cycle, reconstructed_phase)))
            if phase.is_open() && projected_cycle == Some(cycle) =>
        {
            Some(reconstructed_phase)
        }
        _ => projected_phase,
    }
}

/// Re-check document-turn ownership at the pane-input edge.
///
/// The outer route drains closeout before it begins actor/readiness work, but a
/// supervisor auto-trigger or another route can admit the document during that
/// wait. The current open cycle wins even when it was already present by the
/// time `dispatch_only_send_reopen` started; using it as a fresh baseline was
/// the race that injected a second Codex trigger into `frontend.md`.
fn dispatch_only_cycle_owns_pane_input(
    file: &Path,
    pane: &str,
    harness: &HarnessConfig,
    baseline: DispatchOnlyRouteCycleStamp<'_>,
) -> Result<bool> {
    let (current_cycle_id, current_phase) = route_cycle_ownership_stamp(file)?;
    let current = DispatchOnlyRouteCycleStamp {
        cycle_id: current_cycle_id.as_deref(),
        phase: current_phase,
    };
    let open_cycle_owns_input = dispatch_only_route_cycle_owns_input(current);
    let newer_cycle_owns_input = dispatch_only_route_superseded_by_new_cycle(baseline, current);
    if !open_cycle_owns_input && !newer_cycle_owns_input {
        return Ok(false);
    }

    let reason = if open_cycle_owns_input {
        "open_cycle"
    } else {
        "newer_cycle"
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_dispatch_only_cycle_owns_input file={} pane={} harness={} baseline_cycle={} current_cycle={} current_phase={} reason={} outcome=no_pane_input",
            file.display(),
            pane,
            harness.binary,
            baseline.cycle_id.unwrap_or("none"),
            current.cycle_id.unwrap_or("none"),
            current
                .phase
                .map(agent_doc_turn::CyclePhase::as_str)
                .unwrap_or("none"),
            reason,
        ),
    );
    eprintln!(
        "[route] coalesced dispatch-only {} reopen for {}: document cycle {} is already {}; no duplicate trigger was submitted",
        harness.binary,
        file.display(),
        current.cycle_id.unwrap_or("unknown"),
        current
            .phase
            .map(agent_doc_turn::CyclePhase::as_str)
            .unwrap_or("active"),
    );
    Ok(true)
}

#[derive(Debug, Clone, Copy)]
pub struct DispatchOnlySendReopenOptions<'a> {
    pub delivery: DispatchOnlyReopenDelivery,
    pub queue_prompt_text: Option<&'a str>,
    pub intent: AuthoritativeActorDispatchIntent,
    pub effects: DispatchOnlyRouteEffects,
}

pub fn dispatch_only_send_reopen(
    tmux: &Tmux,
    file: &Path,
    session_id: &str,
    pane: &str,
    file_path: &str,
    harness: &HarnessConfig,
    options: DispatchOnlySendReopenOptions<'_>,
) -> Result<String> {
    let delivery = options.delivery;

    // `#jbdisprecycle`: gate BEFORE any pane input. If the project supervisor is
    // mid-`execve` recycle (lib-install auto-recycle / operator restart), a
    // trigger typed now is dropped before submit — the live no-submit repro.
    // Wait a bounded window for the fresh supervisor to settle (it clears the
    // marker on watch-loop start), then proceed with the normal ready probe.
    // Fail closed (never type) if it never settles, so the caller retries
    // instead of stacking an unsubmitted trigger.
    wait_for_dispatch_only_recycle_inflight_settle(file, file_path, pane, &harness.binary)?;

    let (route_start_cycle_id, route_start_phase) = route_cycle_ownership_stamp(file)?;
    let route_start_stamp = DispatchOnlyRouteCycleStamp {
        cycle_id: route_start_cycle_id.as_deref(),
        phase: route_start_phase,
    };
    let route_trigger = harness.trigger_command(file_path);
    if dispatch_only_cycle_owns_pane_input(file, pane, harness, route_start_stamp)? {
        return Ok(pane.to_string());
    }
    let mut dispatch_pane = pane.to_string();
    let mut log_status =
        agent_doc_supervisor_io::startup_miss::session_log_status(file, session_id)
            .ok()
            .flatten();
    let mut recovery_attempts = 0usize;
    let historical_probe_required =
        agent_doc_supervisor::startup_miss::dispatch_only_requires_ready_probe(
            log_status.as_ref(),
            &dispatch_pane,
            &harness.binary,
        );
    let authoritative_actor_settled = historical_probe_required
        && dispatch_only_starting_pane_settled_via_authoritative_actor(
            tmux,
            file,
            session_id,
            file_path,
            &dispatch_pane,
            harness,
        );
    let requires_ready_probe =
        dispatch_only_effective_ready_probe_required(DispatchOnlyReadyProbeResolutionFacts {
            historical_probe_required,
            authoritative_actor_settled,
        });
    if historical_probe_required && !requires_ready_probe {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_dispatch_only_historical_ready_probe_superseded file={} pane={} harness={} source=authoritative_actor",
                file.display(),
                dispatch_pane,
                harness.binary,
            ),
        );
    }
    let mut pre_dispatch_route_guard = Some(
        agent_doc_controller_io::project_controller::begin_route_submit_with_reason(
            file,
            &dispatch_pane,
            &harness.binary,
            if requires_ready_probe {
                agent_doc_state_backbone::ROUTE_DISPATCH_ONLY_READY_PROBE_REASON
            } else {
                "dispatch_only_pre_dispatch"
            },
        )?,
    );
    // The native clear command is safe to submit only as a one-shot recovery.
    // If the same draft survives that submit, fail closed instead of repeatedly
    // pressing Enter into an ambiguous composer.
    let mut context_clear_submitted = false;
    if requires_ready_probe {
        let route_start_cycle = agent_doc_cycle_state_io::load_with_closeout_projection(file)?;
        // `--wait-for-ready` is one request budget, not a fresh allowance for
        // every same-pane/handoff recovery attempt. Resetting it here made the
        // async controller publish a useful terminal refusal after the editor
        // had already stopped polling (#jbroutasync-starting).
        let ready_timeout = (options.effects.dispatch_only_starting_pane_ready_timeout)(harness);
        let ready_deadline = Instant::now() + ready_timeout;
        loop {
            // A visible draft is classified before spending the editor's route
            // budget. Operator text is a terminal blocker; agent-doc's exact
            // stranded trigger is the one safe submit-once recovery.
            // Capture WITH escapes: the draft/ghost discriminator is the composer
            // body's *styling* (dim/faint SGR 2 = placeholder, normal intensity =
            // real keystrokes), so a plain `capture-pane -p` throws away the only
            // signal that tells them apart and reports every autosuggest hint as an
            // operator draft. Prompt parsing strips ANSI per line itself
            // (`last_prompt_candidate`), so the candidate is unchanged either way.
            if let Ok(content) = agent_doc_tmux_io::capture_pane_with_ansi(tmux, &dispatch_pane) {
                let projection = pane_composer_projection(tmux, &dispatch_pane, &content, harness);
                match dispatch_only_starting_pane_blocker(
                    &projection,
                    &route_trigger,
                    harness.context_clear_command(),
                ) {
                    StartingPaneBlocker::StrandedTrigger => {
                        if dispatch_only_cycle_owns_pane_input(
                            file,
                            &dispatch_pane,
                            harness,
                            route_start_stamp,
                        )? {
                            return Ok(dispatch_pane);
                        }
                        drop(pre_dispatch_route_guard.take());
                        bind_running_dispatch_target(tmux, session_id, &dispatch_pane, file_path)?;
                        resubmit_stranded_dispatch_only_trigger(
                            tmux,
                            file,
                            &dispatch_pane,
                            harness,
                            route_start_cycle.as_ref(),
                        )?;
                        return Ok(dispatch_pane);
                    }
                    StartingPaneBlocker::OperatorDraft => {
                        let PaneComposerProjection::OperatorDraft { preview } = &projection else {
                            unreachable!(
                                "operator-draft blocker requires operator-draft projection"
                            )
                        };
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "route_dispatch_only_starting_pane_not_ready file={} pane={} harness={} outcome=operator_draft composer_draft=true",
                                file.display(),
                                dispatch_pane,
                                harness.binary,
                            ),
                        );
                        let outcome_fields =
                            agent_doc_flow::outcome::blocked_with_exact_unblocker_fields(
                                StartingPaneBlocker::OperatorDraft.unblocker(),
                            );
                        anyhow::bail!(dispatch_only_starting_pane_draft_message(
                            DispatchOnlyStartingPaneDraftMessageFacts {
                                harness_binary: &harness.binary,
                                pane: &dispatch_pane,
                                file_display: &file.display().to_string(),
                                draft_preview: preview,
                                outcome_fields: &outcome_fields,
                            },
                        ));
                    }
                    StartingPaneBlocker::ContextClearDraft => {
                        if context_clear_submitted {
                            anyhow::bail!(
                                "dispatch-only {} reopen submitted the exact {} command once in pane {} for {}, but the command remained stranded",
                                harness.binary,
                                harness.context_clear_command(),
                                dispatch_pane,
                                file.display(),
                            );
                        }
                        let remaining = remaining_ready_wait(ready_deadline, Instant::now());
                        if remaining.is_zero() {
                            anyhow::bail!(
                                "dispatch-only {} reopen found the exact {} command stranded in pane {} for {}, but its startup-ready budget was already exhausted",
                                harness.binary,
                                harness.context_clear_command(),
                                dispatch_pane,
                                file.display(),
                            );
                        }
                        context_clear_submitted = true;
                        submit_stranded_context_clear_dispatch_only(
                            tmux,
                            file,
                            session_id,
                            &dispatch_pane,
                            harness,
                            remaining,
                        )?;
                        continue;
                    }
                    StartingPaneBlocker::AgentAddressed => {
                        let PaneComposerProjection::AgentAddressed { target } = &projection else {
                            unreachable!("agent-addressed blocker requires addressed projection")
                        };
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "route_dispatch_only_starting_pane_not_ready file={} pane={} harness={} outcome=agent_addressed target={}",
                                file.display(),
                                dispatch_pane,
                                harness.binary,
                                target,
                            ),
                        );
                        let outcome_fields =
                            agent_doc_flow::outcome::blocked_with_exact_unblocker_fields(
                                StartingPaneBlocker::AgentAddressed.unblocker(),
                            );
                        anyhow::bail!(agent_addressed_composer_refusal_message(
                            AgentAddressedComposerRefusalFacts {
                                harness_binary: &harness.binary,
                                pane: &dispatch_pane,
                                file_display: &file.display().to_string(),
                                target,
                                outcome_fields: &outcome_fields,
                            },
                        ));
                    }
                    StartingPaneBlocker::Booting => {
                        // Ready, busy, and absent projections continue through the
                        // existing readiness observation below.
                    }
                }
            }
            if dispatch_only_starting_pane_settled_via_authoritative_actor(
                tmux,
                file,
                session_id,
                file_path,
                &dispatch_pane,
                harness,
            ) {
                break;
            }

            let remaining = remaining_ready_wait(ready_deadline, Instant::now());
            let ready_outcome = if remaining.is_zero() {
                crate::startup_ready::AgentReadyWaitOutcome::TimedOut
            } else {
                wait_for_agent_ready_outcome(tmux, &dispatch_pane, remaining, harness)
            };
            if ready_outcome.is_ready() {
                break;
            }
            if dispatch_only_starting_pane_settled_via_authoritative_actor(
                tmux,
                file,
                session_id,
                file_path,
                &dispatch_pane,
                harness,
            ) {
                break;
            }

            let recovery_remaining = remaining_ready_wait(ready_deadline, Instant::now());
            if recovery_attempts < 2
                && !recovery_remaining.is_zero()
                && let Some(target) = wait_for_starting_pane_recovery_target(
                    tmux,
                    file,
                    session_id,
                    &dispatch_pane,
                    file_path,
                    harness,
                    StartingPaneRecoveryWaitOptions {
                        initial_status: log_status.as_ref(),
                        max_wait: Some(recovery_remaining),
                    },
                )
            {
                recovery_attempts += 1;
                match target {
                    StartingPaneRecoveryTarget::SamePane => {
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "route_dispatch_only_starting_pane_retry_same_pane file={} pane={} harness={} attempt={}",
                                file.display(),
                                dispatch_pane,
                                harness.binary,
                                recovery_attempts
                            ),
                        );
                        log_status = agent_doc_supervisor_io::startup_miss::session_log_status(
                            file, session_id,
                        )
                        .ok()
                        .flatten();
                        continue;
                    }
                    StartingPaneRecoveryTarget::DifferentPane(next_pane) => {
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "route_dispatch_only_starting_pane_handoff file={} old_pane={} new_pane={} harness={} attempt={}",
                                file.display(),
                                dispatch_pane,
                                next_pane,
                                harness.binary,
                                recovery_attempts
                            ),
                        );
                        dispatch_pane = next_pane;
                        log_status = agent_doc_supervisor_io::startup_miss::session_log_status(
                            file, session_id,
                        )
                        .ok()
                        .flatten();
                        continue;
                    }
                }
            }

            let detail = ready_outcome.blocker_reason().unwrap_or("timed_out");
            // An operator draft parked in the composer can never satisfy the
            // dispatch-ready predicate, so "wait for the pane to become ready"
            // would be an unsatisfiable instruction. Report the draft and the
            // real unblocker instead (#panedraftunblocker).
            // Escapes preserved for the same reason as the pre-ready check above:
            // dim/faint styling is what separates a ghost hint from real input.
            let projection = agent_doc_tmux_io::capture_pane_with_ansi(tmux, &dispatch_pane)
                .ok()
                .map(|content| pane_composer_projection(tmux, &dispatch_pane, &content, harness));
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_dispatch_only_starting_pane_not_ready file={} pane={} harness={} outcome={} composer_state={:?}",
                    file.display(),
                    dispatch_pane,
                    harness.binary,
                    detail,
                    projection
                ),
            );
            let file_display = file.display().to_string();
            let blocker = projection
                .as_ref()
                .map_or(StartingPaneBlocker::Booting, |projection| {
                    dispatch_only_starting_pane_blocker(
                        projection,
                        &route_trigger,
                        harness.context_clear_command(),
                    )
                });
            let outcome_fields =
                agent_doc_flow::outcome::blocked_with_exact_unblocker_fields(blocker.unblocker());
            match (blocker, projection.as_ref()) {
                (StartingPaneBlocker::StrandedTrigger, Some(_)) => {
                    if dispatch_only_cycle_owns_pane_input(
                        file,
                        &dispatch_pane,
                        harness,
                        route_start_stamp,
                    )? {
                        return Ok(dispatch_pane);
                    }
                    drop(pre_dispatch_route_guard.take());
                    bind_running_dispatch_target(tmux, session_id, &dispatch_pane, file_path)?;
                    resubmit_stranded_dispatch_only_trigger(
                        tmux,
                        file,
                        &dispatch_pane,
                        harness,
                        route_start_cycle.as_ref(),
                    )?;
                    return Ok(dispatch_pane);
                }
                (StartingPaneBlocker::ContextClearDraft, Some(_)) => {
                    anyhow::bail!(
                        "dispatch-only {} reopen found the exact {} command stranded in pane {} for {}, but its startup-ready budget expired before the command could be settled",
                        harness.binary,
                        harness.context_clear_command(),
                        dispatch_pane,
                        file.display(),
                    );
                }
                (
                    StartingPaneBlocker::OperatorDraft,
                    Some(PaneComposerProjection::OperatorDraft {
                        preview: draft_preview,
                    }),
                ) => {
                    anyhow::bail!(dispatch_only_starting_pane_draft_message(
                        DispatchOnlyStartingPaneDraftMessageFacts {
                            harness_binary: &harness.binary,
                            pane: &dispatch_pane,
                            file_display: &file_display,
                            draft_preview,
                            outcome_fields: &outcome_fields,
                        },
                    ));
                }
                (
                    StartingPaneBlocker::AgentAddressed,
                    Some(PaneComposerProjection::AgentAddressed { target }),
                ) => {
                    anyhow::bail!(agent_addressed_composer_refusal_message(
                        AgentAddressedComposerRefusalFacts {
                            harness_binary: &harness.binary,
                            pane: &dispatch_pane,
                            file_display: &file_display,
                            target,
                            outcome_fields: &outcome_fields,
                        },
                    ));
                }
                _ => anyhow::bail!(dispatch_only_starting_pane_not_ready_message(
                    DispatchOnlyStartingPaneNotReadyMessageFacts {
                        harness_binary: &harness.binary,
                        pane: &dispatch_pane,
                        file_display: &file_display,
                        detail,
                        outcome_fields: &outcome_fields,
                    },
                )),
            }
        }
    }

    if dispatch_only_cycle_owns_pane_input(file, &dispatch_pane, harness, route_start_stamp)? {
        return Ok(dispatch_pane);
    }

    // This final capture is the fail-closed transport fence for every delivery
    // mode, including paths that did not require the startup-ready wait above.
    // An addressed Claude composer would accept the bytes but silently deliver
    // them to the wrong agent, so it must never reach either submit adapter.
    let (pre_submit_content, pre_submit_projection) = loop {
        let content = agent_doc_tmux_io::capture_pane_with_ansi(tmux, &dispatch_pane)?;
        let projection = pane_composer_projection(tmux, &dispatch_pane, &content, harness);
        if dispatch_only_starting_pane_blocker(
            &projection,
            &route_trigger,
            harness.context_clear_command(),
        ) != StartingPaneBlocker::ContextClearDraft
        {
            break (content, projection);
        }
        if context_clear_submitted {
            anyhow::bail!(
                "dispatch-only {} reopen submitted the exact {} command once in pane {} for {}, but the command remained stranded at the pre-submit fence",
                harness.binary,
                harness.context_clear_command(),
                dispatch_pane,
                file.display(),
            );
        }
        context_clear_submitted = true;
        submit_stranded_context_clear_dispatch_only(
            tmux,
            file,
            session_id,
            &dispatch_pane,
            harness,
            (options.effects.dispatch_only_starting_pane_ready_timeout)(harness),
        )?;
    };
    if let PaneComposerProjection::AgentAddressed { target } = &pre_submit_projection {
        let outcome_fields = agent_doc_flow::outcome::blocked_with_exact_unblocker_fields(
            StartingPaneBlocker::AgentAddressed.unblocker(),
        );
        anyhow::bail!(agent_addressed_composer_refusal_message(
            AgentAddressedComposerRefusalFacts {
                harness_binary: &harness.binary,
                pane: &dispatch_pane,
                file_display: &file.display().to_string(),
                target,
                outcome_fields: &outcome_fields,
            },
        ));
    }

    // Escapes preserved for the same reason as the recognized-blocker probe above.
    if let Some(reason) =
        agent_doc_harness::dispatch_only_blocker_reason(harness, &pre_submit_content)
    {
        let active_auto_queue_owns_codex_stop = if options.intent
            == AuthoritativeActorDispatchIntent::PlainTrigger
            && harness.binary == "codex"
            && reason == "active codex turn"
        {
            let content = std::fs::read_to_string(file)?;
            !agent_doc_queue::route_dispatch::active_auto_route_queue_prompt_texts(&content)?
                .is_empty()
        } else {
            false
        };
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_dispatch_only_blocked file={} pane={} harness={} reason={}",
                file.display(),
                dispatch_pane,
                harness.binary,
                reason
            ),
        );
        let dispatch_origin = crate::invocation::dispatch_origin();
        match gate_dispatch_only_blocker_action_by_origin(
            dispatch_origin,
            classify_dispatch_only_blocker(
                options.intent,
                &harness.binary,
                &reason,
                options.queue_prompt_text.is_some(),
                dispatch_only_starting_pane_blocker(
                    &pre_submit_projection,
                    &route_trigger,
                    harness.context_clear_command(),
                ) == StartingPaneBlocker::StrandedTrigger,
                active_auto_queue_owns_codex_stop,
            ),
        ) {
            DispatchOnlyBlockerAction::DeferAutomatedActiveTurn => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "route_automated_dispatch_deferred_live_turn file={} pane={} harness={} blocker={} origin={} action=retry_after_backoff focus_effect=preserved pane_effect=none",
                        file.display(),
                        dispatch_pane,
                        harness.binary,
                        reason,
                        dispatch_origin.as_str(),
                    ),
                );
                crate::invocation::record_route_deferral(format!(
                    "[route] automated dispatch for {} deferred: pane {} is on an active {} turn ({}); no trigger was typed into the live turn, the caller retries after its backoff",
                    file.display(),
                    dispatch_pane,
                    harness.binary,
                    reason,
                ));
                return Ok(dispatch_pane);
            }
            DispatchOnlyBlockerAction::AlreadyQueuedTrigger => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "route_dispatch_only_trigger_already_queued file={} pane={} harness={} blocker={} outcome=accepted_existing_input",
                        file.display(),
                        dispatch_pane,
                        harness.binary,
                        reason,
                    ),
                );
                eprintln!(
                    "[route] coalesced dispatch-only {} reopen for {}: pane {} already holds this exact trigger in Codex's queued-input surface; no duplicate input was submitted {}",
                    harness.binary,
                    file.display(),
                    dispatch_pane,
                    agent_doc_flow::outcome::user_outcome_fields(
                        agent_doc_flow::outcome::UserFacingOutcomeKind::QueuedBehindOwner
                    )
                );
                return Ok(dispatch_pane);
            }
            DispatchOnlyBlockerAction::StopHookOwnsQueueContinuation => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "route_dispatch_only_codex_stop_owns_queue_continuation file={} pane={} harness={} blocker={} outcome=queued_behind_owner",
                        file.display(),
                        dispatch_pane,
                        harness.binary,
                        reason,
                    ),
                );
                eprintln!(
                    "[route] coalesced dispatch-only {} reopen for {}: pane {} has an active turn and auto queue, so the Codex Stop hook owns the next continuation; no competing trigger was submitted {}",
                    harness.binary,
                    file.display(),
                    dispatch_pane,
                    agent_doc_flow::outcome::user_outcome_fields(
                        agent_doc_flow::outcome::UserFacingOutcomeKind::QueuedBehindOwner,
                    )
                );
                return Ok(dispatch_pane);
            }
            DispatchOnlyBlockerAction::SubmitPlainTrigger => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "route_dispatch_only_plain_trigger_active_turn file={} pane={} harness={} blocker={} outcome=submit_bare_trigger",
                        file.display(),
                        dispatch_pane,
                        harness.binary,
                        reason,
                    ),
                );
            }
            DispatchOnlyBlockerAction::QueuePrompt(source) => {
                let prompt_text = options
                    .queue_prompt_text
                    .expect("classified queue action requires prompt text");
                // #jb-run-preempt-autoloop-priority: manual Run Agent Doc into a busy
                // active turn preempts pending auto items (head-insert).
                let queued = (options.effects.enqueue_route_dispatch_prompt)(
                    file,
                    prompt_text,
                    source,
                    true,
                )?;
                eprintln!(
                    "[route] dispatch-only {} reopen for {} found {} on pane {}; queued pending dispatch {:?} in active agent:queue (appended={}, already_present={}, superseded={}) instead of injecting a duplicate trigger {}",
                    harness.binary,
                    file.display(),
                    reason,
                    dispatch_pane,
                    queued.prompt_text,
                    queued.appended,
                    queued.already_present,
                    queued.superseded,
                    agent_doc_flow::outcome::user_outcome_fields(
                        agent_doc_flow::outcome::UserFacingOutcomeKind::QueuedBehindOwner
                    )
                );
                // #claude-busy-status-during-active-turn: this queued path previously
                // returned Ok silently, so the operator saw nothing and the session
                // looked idle while a turn was in flight. Surface the turn-in-progress
                // + queued status on the pane (status-only; no hard block — the prompt
                // already auto-queued above and runs when the current turn finishes).
                (options.effects.emit_busy_route_queued_diagnostic)(
                    tmux,
                    &dispatch_pane,
                    file,
                    harness,
                );
                return Ok(dispatch_pane);
            }
            DispatchOnlyBlockerAction::Refuse => {
                let file_display = file.display().to_string();
                // `#grokreopen`: an active-turn refusal is either a duplicate
                // of the supervisor's own trigger (already running → success)
                // or a genuinely busy pane (say so, with the turn's start).
                match decide_dispatch_only_active_turn_refusal(
                    &harness.binary,
                    &reason,
                    options.queue_prompt_text.is_some(),
                    || {
                        dispatch_only_active_turn_provenance(
                            tmux,
                            file,
                            session_id,
                            file_path,
                            &dispatch_pane,
                            harness,
                        )
                    },
                ) {
                    DispatchOnlyActiveTurnRefusalDecision::NotActiveTurn => {}
                    DispatchOnlyActiveTurnRefusalDecision::AlreadyRunning { started_at_secs } => {
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "route_dispatch_only_document_trigger_already_running file={} pane={} harness={} blocker={} started_at={} outcome=coalesced_already_running (#grokreopen)",
                                file.display(),
                                dispatch_pane,
                                harness.binary,
                                reason,
                                started_at_secs,
                            ),
                        );
                        eprintln!(
                            "{}",
                            dispatch_only_already_running_message(
                                DispatchOnlyAlreadyRunningMessageFacts {
                                    harness_binary: &harness.binary,
                                    pane: &dispatch_pane,
                                    file_display: &file_display,
                                    started_at_secs,
                                    outcome_fields: &agent_doc_flow::outcome::user_outcome_fields(
                                        agent_doc_flow::outcome::UserFacingOutcomeKind::QueuedBehindOwner,
                                    ),
                                },
                            )
                        );
                        return Ok(dispatch_pane);
                    }
                    DispatchOnlyActiveTurnRefusalDecision::RefuseRunningTurn {
                        busy_since_secs,
                    } => {
                        agent_doc_flow_io::log_flow_event(
                            file,
                            prompt_ready_barrier_failed_event(
                                RoutedReopenGuardReason::DispatchOnlyBusyActorNotReady,
                            ),
                            agent_doc_ops_log_io::log_op,
                        );
                        anyhow::bail!(dispatch_only_active_turn_refusal_message(
                            DispatchOnlyActiveTurnRefusalMessageFacts {
                                harness_binary: &harness.binary,
                                pane: &dispatch_pane,
                                file_display: &file_display,
                                reason: &reason,
                                busy_since_secs,
                            },
                        ));
                    }
                }
                let recovery =
                    dispatch_only_blocker_recovery_hint(DispatchOnlyBlockerRecoveryHintFacts {
                        harness_binary: &harness.binary,
                        reason: &reason,
                        file_display: &file_display,
                    });
                // #snrun: name the interactive shell substate distinctly from a generic
                // busy actor so the failure says which terminal state blocked dispatch.
                let guard_reason = dispatch_only_blocked_guard_reason(&reason);
                agent_doc_flow_io::log_flow_event(
                    file,
                    prompt_ready_barrier_failed_event(guard_reason),
                    agent_doc_ops_log_io::log_op,
                );
                if guard_reason == RoutedReopenGuardReason::BlockedInInteractiveSubstate {
                    anyhow::bail!(
                        "dispatch-only {} reopen refused to inject into pane {} for {} because the pane is blocked in an interactive terminal substate ({}), not a dispatch-ready composer; {}",
                        harness.binary,
                        dispatch_pane,
                        file.display(),
                        reason,
                        recovery
                    );
                }
                anyhow::bail!(
                    "dispatch-only {} reopen refused to inject into pane {} for {} because the pane still shows {}; {}",
                    harness.binary,
                    dispatch_pane,
                    file.display(),
                    reason,
                    recovery
                );
            }
        }
    }

    drop(pre_dispatch_route_guard.take());
    // GH #243 follow-up: one document, one live supervisor pane. When this
    // route targets the document's authoritative actor pane, every other
    // proven agent-doc supervisor pane for the same document is a superseded
    // owner (its writes are already refused): retire it rather than leave a
    // second harness running, possibly in the very pane the operator watches.
    // Background and cross-document routes stay topology-neutral.
    if !crate::invocation::background_existing_pane_only()
        && !crate::invocation::cross_document_existing_pane_only()
        && agent_doc_sync_io::sync::authoritative_actor_pane_for_document(tmux, file, session_id)
            .as_deref()
            == Some(dispatch_pane.as_str())
    {
        agent_doc_sync_io::superseded_owner::retire_duplicate_owner_panes(
            tmux,
            file,
            &dispatch_pane,
        );
    }
    bind_running_dispatch_target(tmux, session_id, &dispatch_pane, file_path)?;
    let direct_pane_submit_policy = classify_direct_pane_submit_policy(options.intent);
    let await_start_proof = direct_pane_submit_policy
        == DirectPaneSubmitPolicy::ObserveHarnessAcceptance
        && dispatch_only_dispatch_start_proof_required(file, harness);
    let dispatch_start = match delivery {
        DispatchOnlyReopenDelivery::SupervisorIpcOnce => dispatch_via_supervisor_ipc_with_mode(
            tmux,
            file,
            &dispatch_pane,
            session_id,
            file_path,
            harness,
            SupervisorIpcDispatchOptions {
                effects: options.effects.route_dispatch_effects,
                await_start_proof,
                print_unproven_progress: dispatch_only_should_print_unproven_progress(),
            },
        )?,
        DispatchOnlyReopenDelivery::DirectPaneSubmit => dispatch_routed_reopen_with_mode(
            tmux,
            file,
            &dispatch_pane,
            file_path,
            harness,
            DirectPaneDispatchOptions {
                effects: options.effects.route_dispatch_effects,
                await_start_proof,
                print_unproven_progress: dispatch_only_should_print_unproven_progress(),
                submit_policy: direct_pane_submit_policy,
            },
        )?,
    };
    if direct_pane_submit_policy == DirectPaneSubmitPolicy::ObserveHarnessAcceptance {
        require_dispatch_only_dispatch_start_proof(
            file,
            &dispatch_pane,
            harness,
            delivery,
            dispatch_start,
            |DispatchOnlyBugReportFacts { elapsed, proof }| {
                (options.effects.file_route_dispatch_bug_report)(RouteDispatchBugReportFacts {
                    file,
                    pane: &dispatch_pane,
                    harness,
                    phase: "dispatch_only_dispatch_start_proof",
                    issue: "accepted_without_dispatch_start_proof",
                    result: "accepted_without_dispatch_start_proof",
                    elapsed,
                    proof: Some(proof),
                    diagnostic_path: None,
                });
            },
        )?;
    }
    agent_doc_ops_log_io::log_op(
        file,
        &dispatch_only_sent_log_message_for(
            file,
            &dispatch_pane,
            harness,
            delivery,
            dispatch_start,
        ),
    );
    eprintln!(
        "{}",
        dispatch_only_sent_console_message_for(
            file,
            &dispatch_pane,
            harness,
            delivery,
            dispatch_start
        )
    );
    // GH #243: `transport_submitted` proves the keys reached the pane, not
    // that anyone can see it. A pane in a client-less session answers on no
    // screen, so the route says so instead of reporting plain success.
    crate::invocation::report_pane_if_not_visible(
        tmux,
        file,
        &dispatch_pane,
        "route_dispatch_target_not_visible",
    );
    Ok(dispatch_pane)
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_only_reopen_existing_pane(
    tmux: &Tmux,
    file: &Path,
    pane: Option<&str>,
    col_args: &[String],
    session_id: &str,
    file_path: &str,
    target_session: &str,
    harness: &HarnessConfig,
    created_panes: &mut Vec<String>,
    prompt_bearing_marker: Option<&str>,
    queue_prompt_text: Option<&str>,
    allow_auto_fix_retry: bool,
    allow_busy_interrupt_retry: bool,
    auto_fix_attempted: bool,
    pane_id: &str,
    delivery: DispatchOnlyReopenDelivery,
    effects: DispatchOnlyRouteEffects,
    skip_capability_proof: bool,
) -> Result<String> {
    let dispatch_pane = reapply_codex_launch_contract_before_reuse(
        tmux, file, pane_id, session_id, file_path, harness, false, false,
    )?;
    // `#shellstart`: Run Agent Doc starts `agent-doc` when this pane is a shell
    // and no session is running, then dispatches. The trigger is not typed into
    // the shell. A serving start is left on the existing path.
    let launched_claiming_shell = crate::claiming_shell::ensure_claiming_shell_session(
        tmux,
        file,
        &dispatch_pane,
        file_path,
        harness,
        true,
    )?;
    if launched_claiming_shell {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_dispatch_only_skip_capability_proof file={} pane={} harness={} reason=claiming_shell_start",
                file.display(),
                dispatch_pane,
                harness.binary
            ),
        );
    } else if !skip_capability_proof {
        // `#capproofbg`: a still-`Pending` proof no longer blocks the dispatch-only
        // reopen. Read status without polling for it to settle; a pending proof lets
        // the reopen dispatch proceed while the proof runs in the background, and a
        // later FAILURE is surfaced asynchronously by the supervisor. Only an
        // already-failed/missing proof disables the reopen.
        match managed_capability_proof_status(file, session_id, harness)? {
            ManagedCapabilityProofStatus::NotRequired
            | ManagedCapabilityProofStatus::Proven
            | ManagedCapabilityProofStatus::Pending => {}
            ManagedCapabilityProofStatus::Failed => anyhow::bail!(
                "dispatch-only {} reopen for {} on pane {} is disabled because managed capability proof failed",
                harness.binary,
                file.display(),
                dispatch_pane
            ),
            ManagedCapabilityProofStatus::Missing => anyhow::bail!(
                "dispatch-only {} reopen for {} on pane {} is disabled because this network/SSH/write-root session has no current capability proof",
                harness.binary,
                file.display(),
                dispatch_pane
            ),
        }
    } else {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_dispatch_only_skip_capability_proof file={} pane={} harness={} reason=degraded_supervisor_unreachable",
                file.display(),
                dispatch_pane,
                harness.binary
            ),
        );
    }
    let log_status = agent_doc_supervisor_io::startup_miss::session_log_status(file, session_id)
        .ok()
        .flatten();
    if agent_doc_supervisor::startup_miss::dispatch_only_requires_ready_probe(
        log_status.as_ref(),
        &dispatch_pane,
        &harness.binary,
    ) {
        return dispatch_only_send_reopen(
            tmux,
            file,
            session_id,
            &dispatch_pane,
            file_path,
            harness,
            DispatchOnlySendReopenOptions {
                delivery,
                queue_prompt_text,
                intent: AuthoritativeActorDispatchIntent::PromptAware,
                effects,
            },
        );
    }
    if harness.binary == "codex"
        && agent_doc_supervisor_io::startup_miss::load_startup_miss(file)
            .ok()
            .flatten()
            .is_some_and(|miss| miss.pane_id == dispatch_pane)
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_dispatch_only_startup_miss_bypass file={} pane={} harness={}",
                file.display(),
                dispatch_pane,
                harness.binary
            ),
        );
        return dispatch_only_send_reopen(
            tmux,
            file,
            session_id,
            &dispatch_pane,
            file_path,
            harness,
            DispatchOnlySendReopenOptions {
                delivery,
                queue_prompt_text,
                intent: AuthoritativeActorDispatchIntent::PromptAware,
                effects,
            },
        );
    }
    bind_running_dispatch_target(tmux, session_id, &dispatch_pane, file_path)?;
    match ensure_existing_pane_ready_for_dispatch(
        tmux,
        file,
        &dispatch_pane,
        harness,
        prompt_bearing_marker,
    )? {
        ExistingPaneDispatchReadiness::Ready => dispatch_only_send_reopen(
            tmux,
            file,
            session_id,
            &dispatch_pane,
            file_path,
            harness,
            DispatchOnlySendReopenOptions {
                delivery,
                queue_prompt_text,
                intent: AuthoritativeActorDispatchIntent::PromptAware,
                effects,
            },
        ),
        ExistingPaneDispatchReadiness::BusyAlreadyRunning => Ok(dispatch_pane),
        ExistingPaneDispatchReadiness::BusyNeedsAutoFix {
            provenance,
            blocker_reason,
        } => retry_dispatch_only_after_busy_pane(
            tmux,
            file,
            pane,
            col_args,
            session_id,
            file_path,
            target_session,
            harness,
            created_panes,
            prompt_bearing_marker,
            queue_prompt_text,
            allow_auto_fix_retry,
            allow_busy_interrupt_retry,
            auto_fix_attempted,
            &dispatch_pane,
            &provenance,
            blocker_reason.as_deref(),
            delivery,
            effects,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn retry_dispatch_only_after_busy_pane(
    tmux: &Tmux,
    file: &Path,
    pane: Option<&str>,
    col_args: &[String],
    session_id: &str,
    file_path: &str,
    target_session: &str,
    harness: &HarnessConfig,
    created_panes: &mut Vec<String>,
    prompt_bearing_marker: Option<&str>,
    queue_prompt_text: Option<&str>,
    allow_auto_fix_retry: bool,
    allow_busy_interrupt_retry: bool,
    auto_fix_attempted: bool,
    busy_pane: &str,
    provenance: &str,
    blocker_reason: Option<&str>,
    delivery: DispatchOnlyReopenDelivery,
    effects: DispatchOnlyRouteEffects,
) -> Result<String> {
    if let Some(reason) = blocker_reason
        && let Some(source) = agent_doc_queue::route_dispatch::dispatch_active_turn_queue_source(
            &harness.binary,
            reason,
        )
        && let Some(prompt_text) = queue_prompt_text
    {
        // A queueable blocker (an active turn or operator-owned modal) is
        // neither an idle composer nor a broken actor. Preserve the prompt
        // durably and let the normal queue drain resume when it clears; never
        // run document repair or send Escape/Enter into the pane.
        let queued = (effects.enqueue_route_dispatch_prompt)(file, prompt_text, source, true)?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_dispatch_only_blocker_queued file={} pane={} harness={} reason={} source={} appended={} already_present={} superseded={}",
                file.display(),
                busy_pane,
                harness.binary,
                reason,
                source,
                queued.appended,
                queued.already_present,
                queued.superseded,
            ),
        );
        (effects.emit_busy_route_queued_diagnostic)(tmux, busy_pane, file, harness);
        return Ok(busy_pane.to_string());
    }
    let fallback_detail =
        blocker_reason.map(agent_doc_controller::dispatch::busy_existing_pane_blocker_detail);
    if allow_auto_fix_retry {
        match attempt_busy_existing_pane_auto_fix(
            tmux,
            file,
            session_id,
            busy_pane,
            file_path,
            blocker_reason,
        )? {
            BusyPaneAutoFixOutcome::RetryRoute => {
                return dispatch_only_reopen_existing_pane(
                    tmux,
                    file,
                    pane,
                    col_args,
                    session_id,
                    file_path,
                    target_session,
                    harness,
                    created_panes,
                    prompt_bearing_marker,
                    queue_prompt_text,
                    false,
                    allow_busy_interrupt_retry,
                    true,
                    busy_pane,
                    delivery,
                    effects,
                    false,
                );
            }
            BusyPaneAutoFixOutcome::RetryRouteAfterSupervisorRestart => {
                wait_for_busy_restart_handoff(tmux, file, file_path, session_id, busy_pane);
                return dispatch_only_reopen_existing_pane(
                    tmux,
                    file,
                    pane,
                    col_args,
                    session_id,
                    file_path,
                    target_session,
                    harness,
                    created_panes,
                    prompt_bearing_marker,
                    queue_prompt_text,
                    false,
                    allow_busy_interrupt_retry,
                    true,
                    busy_pane,
                    delivery,
                    effects,
                    false,
                );
            }
            BusyPaneAutoFixOutcome::RetryRouteAfterFreshRestart => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "route_dispatch_only_retry_after_fresh_restart file={} pane={} harness={}",
                        file.display(),
                        busy_pane,
                        harness.binary
                    ),
                );
                eprintln!(
                    "[route] dispatch-only {} reopen for {} found busy authoritative pane {} after the scoped recovery path — restarting the live session fresh once before retrying",
                    harness.binary,
                    file.display(),
                    busy_pane
                );
                if !restart_via_supervisor_with_mode(file, session_id, "fresh") {
                    (effects.emit_busy_route_diagnostic)(tmux, busy_pane, file, harness);
                    anyhow::bail!(
                        agent_doc_controller::dispatch::format_busy_existing_pane_error(
                            file.display(),
                            busy_pane,
                            &harness.binary,
                            provenance,
                            fallback_detail.as_deref(),
                            true
                        )
                    );
                }
                wait_for_busy_restart_handoff(tmux, file, file_path, session_id, busy_pane);
                return dispatch_only_reopen_existing_pane(
                    tmux,
                    file,
                    pane,
                    col_args,
                    session_id,
                    file_path,
                    target_session,
                    harness,
                    created_panes,
                    prompt_bearing_marker,
                    queue_prompt_text,
                    false,
                    allow_busy_interrupt_retry,
                    true,
                    busy_pane,
                    delivery,
                    effects,
                    false,
                );
            }
            BusyPaneAutoFixOutcome::FailClosed => {}
        }
    }
    if allow_busy_interrupt_retry {
        match attempt_busy_existing_pane_interrupt_recovery(
            tmux,
            file,
            busy_pane,
            harness,
            blocker_reason,
        )? {
            BusyPaneInterruptRecoveryOutcome::Recovered => {
                return dispatch_only_reopen_existing_pane(
                    tmux,
                    file,
                    pane,
                    col_args,
                    session_id,
                    file_path,
                    target_session,
                    harness,
                    created_panes,
                    prompt_bearing_marker,
                    queue_prompt_text,
                    false,
                    false,
                    true,
                    busy_pane,
                    delivery,
                    effects,
                    false,
                );
            }
            BusyPaneInterruptRecoveryOutcome::Blocked { reason } => {
                (effects.emit_busy_route_diagnostic)(tmux, busy_pane, file, harness);
                let detail = format!(
                    "bounded interrupt recovery {}",
                    agent_doc_controller::dispatch::busy_existing_pane_blocker_detail(&reason),
                );
                anyhow::bail!(
                    agent_doc_controller::dispatch::format_busy_existing_pane_error(
                        file.display(),
                        busy_pane,
                        &harness.binary,
                        provenance,
                        Some(detail.as_str()),
                        auto_fix_attempted || allow_auto_fix_retry
                    )
                );
            }
            BusyPaneInterruptRecoveryOutcome::TimedOut => {
                (effects.emit_busy_route_diagnostic)(tmux, busy_pane, file, harness);
                anyhow::bail!(
                    agent_doc_controller::dispatch::format_busy_existing_pane_error(
                        file.display(),
                        busy_pane,
                        &harness.binary,
                        provenance,
                        Some("bounded interrupt recovery never restored a dispatch-ready prompt"),
                        auto_fix_attempted || allow_auto_fix_retry
                    )
                );
            }
            BusyPaneInterruptRecoveryOutcome::Skipped => {}
        }
    }
    (effects.emit_busy_route_diagnostic)(tmux, busy_pane, file, harness);
    anyhow::bail!(
        agent_doc_controller::dispatch::format_busy_existing_pane_error(
            file.display(),
            busy_pane,
            &harness.binary,
            provenance,
            fallback_detail.as_deref(),
            auto_fix_attempted || allow_auto_fix_retry
        )
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScopedCurrentDir(std::path::PathBuf);

    impl ScopedCurrentDir {
        fn set(path: &Path) -> Self {
            let prev = std::env::current_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")));
            std::env::set_current_dir(path).unwrap();
            Self(prev)
        }
    }

    impl Drop for ScopedCurrentDir {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    /// `#grokreopen`: the route adapter reads the real actor store. The live
    /// repro's record (Busy, `dispatch`/`auto_trigger_inject` on the pane the
    /// route targets) attributes the Grok turn to the document's own trigger;
    /// the same Busy record from any other transition does not.
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn active_turn_provenance_reads_the_supervisor_trigger_inject_from_the_actor_store() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-grokreopen-provenance");
        let pane = iso
            .new_session(&format!("grokreopen-{}", std::process::id()), dir.path())
            .unwrap();
        let doc = dir.path().join("dev.md");
        std::fs::write(&doc, "---\nagent: grok\n---\n\n# Session\n").unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-grokreopen-provenance";
        agent_doc_session_actor_io::record_session_start_direct(
            &doc, session_id, &pane, "@grok", 1,
        )
        .unwrap();
        let key = agent_doc_session_actor_io::canonical_document_id_in(dir.path(), &file_path);
        let harness = HarnessConfig::grok();
        let transition = |reason: &str| {
            agent_doc_session_actor_io::transition_state_in(
                dir.path(),
                &key,
                session_id,
                &pane,
                Some(1),
                agent_doc_controller::actor::ActorState::Busy,
                "dispatch",
                reason,
            )
            .unwrap()
        };

        let record = transition("auto_trigger_inject");
        let provenance = dispatch_only_active_turn_provenance(
            &iso, &doc, session_id, &file_path, &pane, &harness,
        );
        assert_eq!(
            provenance,
            DispatchOnlyActiveTurnProvenance::DocumentTriggerAlreadyRunning {
                started_at_secs: record.last_transition.timestamp,
            }
        );
        assert!(record.last_transition.timestamp > 0);

        let record = transition("turn_started");
        assert_eq!(
            dispatch_only_active_turn_provenance(
                &iso, &doc, session_id, &file_path, &pane, &harness,
            ),
            DispatchOnlyActiveTurnProvenance::OtherActiveTurn {
                busy_since_secs: Some(record.last_transition.timestamp),
            }
        );

        // The route targets a different pane than the actor owns.
        transition("auto_trigger_inject");
        assert_eq!(
            dispatch_only_active_turn_provenance(
                &iso, &doc, session_id, &file_path, "%9999", &harness,
            ),
            DispatchOnlyActiveTurnProvenance::OtherActiveTurn {
                busy_since_secs: None
            }
        );
    }

    #[test]
    fn send_edge_coalesces_an_open_cycle_that_started_after_the_outer_drain() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("frontend.md");
        let content = "---\nagent_doc_session: frontend\n---\n\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        let projection = agent_doc_cycle_state_io::load_closeout_projection(&doc)
            .unwrap()
            .expect("open cycle projection");
        let baseline = DispatchOnlyRouteCycleStamp {
            cycle_id: projection.cycle_id.as_deref(),
            phase: projection.phase,
        };
        let harness = HarnessConfig::codex();

        assert!(
            dispatch_only_cycle_owns_pane_input(&doc, "%158", &harness, baseline).unwrap(),
            "a supervisor auto-trigger admitted during route readiness must own the pane input edge"
        );

        agent_doc_cycle_state_io::mark_committed(&doc, "test_commit", Some(content), Some(content))
            .unwrap();
        assert!(
            !dispatch_only_cycle_owns_pane_input(&doc, "%158", &harness, baseline).unwrap(),
            "the same terminal cycle no longer blocks a later route"
        );
    }

    #[test]
    fn committed_cycle_with_stale_write_applied_projection_does_not_own_input() {
        // #fpenoop live shape (fpe.md, 2026-09-30): the closeout projection held
        // `write_applied` for synthetic-1790730269723 while its turn-intent
        // checkpoint and terminal proof said `committed`.
        use agent_doc_turn::CyclePhase;
        let cycle = "synthetic-1790730269723";
        let resolved = route_ownership_phase(
            Some(cycle),
            Some(CyclePhase::WriteApplied),
            Some((cycle, CyclePhase::Committed)),
        );
        assert_eq!(resolved, Some(CyclePhase::Committed));
        assert!(
            !dispatch_only_route_cycle_owns_input(DispatchOnlyRouteCycleStamp {
                cycle_id: Some(cycle),
                phase: resolved,
            }),
            "a committed cycle must not swallow Run Agent Doc"
        );

        // A genuinely open cycle still owns input, and a reconstruction for a
        // different cycle never overrides the projection.
        assert_eq!(
            route_ownership_phase(
                Some(cycle),
                Some(CyclePhase::WriteApplied),
                Some((cycle, CyclePhase::WriteApplied)),
            ),
            Some(CyclePhase::WriteApplied)
        );
        assert_eq!(
            route_ownership_phase(
                Some(cycle),
                Some(CyclePhase::WriteApplied),
                Some(("other-cycle", CyclePhase::Committed)),
            ),
            Some(CyclePhase::WriteApplied)
        );
    }

    /// Operator-reported 2026-07-25: Run Agent Doc refused to dispatch into a pane
    /// whose composer held only Claude's dim autosuggest hint
    /// ("❯\u{a0}Please compact the exchange"), reporting
    /// `unblocker=submit_or_clear_pane_draft` — an instruction the operator cannot
    /// satisfy, because there is nothing to submit or clear.
    ///
    /// The discriminator (`prompt_candidate_is_dim_placeholder`) was already correct;
    /// it was being fed a **plain** `capture-pane -p`, which strips the SGR-2 styling
    /// that is the ONLY signal separating a ghost hint from real unsent input. This
    /// pins the plumbing: every pane capture whose content reaches a dim-sensitive
    /// predicate must preserve escapes. A behavioural test cannot cover it here (the
    /// predicates need a live tmux pane and cursor), and the harness-level unit tests
    /// pass either way precisely because they are handed raw content directly — which
    /// is exactly how this regression slipped through.
    #[test]
    fn composer_draft_and_blocker_probes_capture_with_escapes() {
        let full = include_str!("dispatch_only.rs");
        // Scan production code only — otherwise this guard matches its own needle.
        let source = full
            .split_once("\n#[cfg(test)]")
            .map(|(production, _)| production)
            .expect("dispatch_only.rs must keep its tests behind #[cfg(test)]");
        for (probe, context) in [
            (
                "pane_composer_projection(tmux, &dispatch_pane",
                "typed composer classification",
            ),
            (
                "agent_doc_harness::dispatch_only_blocker_reason(harness,",
                "blocker reason",
            ),
        ] {
            assert!(
                source.contains(probe),
                "{context} probe moved; update this guard"
            );
        }
        assert!(
            !source.contains("agent_doc_tmux_io::capture_pane(tmux,"),
            "a dim-sensitive probe is reading a plain capture again — the SGR-2 \
             styling that distinguishes an autosuggest ghost from real unsent \
             operator input is stripped by `capture-pane -p`, so every hint would be \
             reported as a draft with an unsatisfiable unblocker"
        );
    }

    #[test]
    fn starting_pane_recovery_consumes_one_total_ready_budget() {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(15);

        assert_eq!(
            remaining_ready_wait(deadline, start + Duration::from_secs(10)),
            Duration::from_secs(5)
        );
        assert_eq!(
            remaining_ready_wait(deadline, start + Duration::from_secs(15)),
            Duration::ZERO
        );
        assert_eq!(
            remaining_ready_wait(deadline, start + Duration::from_secs(20)),
            Duration::ZERO
        );
    }

    #[test]
    fn blocker_policy_does_not_compete_with_codex_stop_for_an_active_auto_queue() {
        assert_eq!(
            classify_dispatch_only_blocker(
                AuthoritativeActorDispatchIntent::PlainTrigger,
                "codex",
                "active codex turn",
                false,
                false,
                true,
            ),
            DispatchOnlyBlockerAction::StopHookOwnsQueueContinuation,
            "the active auto queue's Stop hook must be the sole continuation owner",
        );
        assert_eq!(
            classify_dispatch_only_blocker(
                AuthoritativeActorDispatchIntent::PlainTrigger,
                "codex",
                "active codex turn",
                false,
                false,
                false,
            ),
            DispatchOnlyBlockerAction::SubmitPlainTrigger,
            "plain active-turn triggers without an auto queue keep their existing behavior",
        );
        assert_eq!(
            classify_dispatch_only_blocker(
                AuthoritativeActorDispatchIntent::PlainTrigger,
                "claude",
                "claude artifact picker open",
                false,
                false,
                false,
            ),
            DispatchOnlyBlockerAction::Refuse,
        );
    }

    /// GH #319: every blocker classification an automated origin
    /// can reach keeps its meaning, except the operator-only active-turn plain
    /// trigger submit, which becomes a deferral. Operator origin is untouched.
    #[test]
    fn automated_origin_defers_where_operator_plain_trigger_would_steer_into_active_turn() {
        let actions = [
            DispatchOnlyBlockerAction::AlreadyQueuedTrigger,
            DispatchOnlyBlockerAction::StopHookOwnsQueueContinuation,
            DispatchOnlyBlockerAction::SubmitPlainTrigger,
            DispatchOnlyBlockerAction::DeferAutomatedActiveTurn,
            DispatchOnlyBlockerAction::QueuePrompt("dispatch_only_claude_active_turn"),
            DispatchOnlyBlockerAction::Refuse,
        ];
        for action in actions {
            assert_eq!(
                gate_dispatch_only_blocker_action_by_origin(
                    AuthoritativeActorDispatchOrigin::Operator,
                    action
                ),
                action
            );
            let automated = gate_dispatch_only_blocker_action_by_origin(
                AuthoritativeActorDispatchOrigin::AutomatedBackground,
                action,
            );
            assert_ne!(automated, DispatchOnlyBlockerAction::SubmitPlainTrigger);
            if action != DispatchOnlyBlockerAction::SubmitPlainTrigger {
                assert_eq!(automated, action);
            }
        }
        for (harness, reason) in [
            ("claude", "active claude turn"),
            ("codex", "active codex turn"),
            ("opencode", "opencode active turn"),
        ] {
            let classified = classify_dispatch_only_blocker(
                AuthoritativeActorDispatchIntent::PlainTrigger,
                harness,
                reason,
                false,
                false,
                false,
            );
            assert_eq!(
                classified,
                DispatchOnlyBlockerAction::SubmitPlainTrigger,
                "{harness}: fixture must reach the operator steering submit it gates"
            );
            assert_eq!(
                gate_dispatch_only_blocker_action_by_origin(
                    AuthoritativeActorDispatchOrigin::AutomatedBackground,
                    classified
                ),
                DispatchOnlyBlockerAction::DeferAutomatedActiveTurn,
                "{harness}: an automated plain trigger must not type into the active turn"
            );
        }
    }

    #[test]
    fn blocker_policy_preserves_prompt_aware_queue_or_refuse_behavior() {
        assert_eq!(
            classify_dispatch_only_blocker(
                AuthoritativeActorDispatchIntent::PromptAware,
                "codex",
                "active codex turn",
                true,
                false,
                false,
            ),
            DispatchOnlyBlockerAction::QueuePrompt("dispatch_only_codex_active_turn"),
        );
        assert_eq!(
            classify_dispatch_only_blocker(
                AuthoritativeActorDispatchIntent::PromptAware,
                "codex",
                "active codex turn",
                false,
                false,
                false,
            ),
            DispatchOnlyBlockerAction::Refuse,
        );
    }

    #[test]
    fn blocker_policy_coalesces_only_the_requested_trigger_on_codex_queued_input() {
        assert_eq!(
            classify_dispatch_only_blocker(
                AuthoritativeActorDispatchIntent::PlainTrigger,
                "codex",
                "queued draft in composer",
                false,
                true,
                false,
            ),
            DispatchOnlyBlockerAction::AlreadyQueuedTrigger,
        );
        assert_eq!(
            classify_dispatch_only_blocker(
                AuthoritativeActorDispatchIntent::PlainTrigger,
                "codex",
                "queued draft in composer",
                false,
                false,
                false,
            ),
            DispatchOnlyBlockerAction::Refuse,
            "foreign queued drafts remain protected",
        );
        assert_eq!(
            classify_dispatch_only_blocker(
                AuthoritativeActorDispatchIntent::PlainTrigger,
                "codex",
                "codex hook review prompt",
                false,
                true,
                false,
            ),
            DispatchOnlyBlockerAction::Refuse,
            "an exact-looking draft cannot bypass a different protected substate",
        );
    }

    #[test]
    fn starting_pane_draft_effect_resubmits_only_the_exact_route_trigger() {
        let trigger = "agent-doc tasks/sample.md";

        assert_eq!(
            dispatch_only_starting_pane_blocker(
                &PaneComposerProjection::OperatorDraft {
                    preview: "›\u{a0}agent-doc tasks/sample.md".to_string(),
                },
                trigger,
                "/clear",
            ),
            StartingPaneBlocker::StrandedTrigger,
        );
        assert_eq!(
            dispatch_only_starting_pane_blocker(
                &PaneComposerProjection::OperatorDraft {
                    preview: "❯ agent-doc tasks/sample.md please continue".to_string(),
                },
                trigger,
                "/clear",
            ),
            StartingPaneBlocker::OperatorDraft,
        );
        assert_eq!(
            dispatch_only_starting_pane_blocker(
                &PaneComposerProjection::OperatorDraft {
                    preview: "› /clear".to_string(),
                },
                trigger,
                "/clear",
            ),
            StartingPaneBlocker::ContextClearDraft,
        );
        assert_eq!(
            dispatch_only_starting_pane_blocker(
                &PaneComposerProjection::OperatorDraft {
                    preview: "› /clear then inspect logs".to_string(),
                },
                trigger,
                "/clear",
            ),
            StartingPaneBlocker::OperatorDraft,
            "surrounding operator text must remain protected",
        );
        assert_eq!(
            dispatch_only_starting_pane_blocker(
                &PaneComposerProjection::OperatorDraft {
                    preview: "❯ agent-doc tasks/other.md".to_string(),
                },
                trigger,
                "/clear",
            ),
            StartingPaneBlocker::OperatorDraft,
        );
    }

    #[test]
    fn grok_ghost_suggestion_does_not_raise_the_operator_draft_unblocker() {
        let harness = HarnessConfig::grok();
        let visible = "agent-doc tasks/sdk/sdk-pr.md";
        let ghost = format!(
            "╭──╮\n│ ❯ \x1b[3;38;2;88;88;88m{visible}\x1b[0m │\n╰──╯\n\
             Tab/→:accept suggestion │ Shift+Tab:mode │ Ctrl+x:shortcuts\n\
             sdk-pr ~/work/project 93K / 256K │ [Dashboard]\n"
        );
        let projection = agent_doc_harness::project_pane_composer(&ghost, &harness);
        assert!(matches!(
            projection,
            PaneComposerProjection::ReadyEmpty { .. }
        ));
        assert_eq!(
            dispatch_only_starting_pane_blocker(
                &projection,
                "agent-doc /abs/tasks/sdk/sdk-pr.md",
                harness.context_clear_command(),
            ),
            StartingPaneBlocker::Booting,
            "visual ghost text must continue through readiness instead of asking the operator to submit or clear it"
        );

        let typed = ghost.replace("\x1b[3;38;2;88;88;88m", "\x1b[38;2;192;202;245m");
        let projection = agent_doc_harness::project_pane_composer(&typed, &harness);
        assert!(matches!(
            projection,
            PaneComposerProjection::OperatorDraft { .. }
        ));
        assert_eq!(
            dispatch_only_starting_pane_blocker(
                &projection,
                "agent-doc /abs/tasks/sdk/sdk-pr.md",
                harness.context_clear_command(),
            ),
            StartingPaneBlocker::OperatorDraft,
            "real typed input must retain the exact submit-or-clear safety blocker"
        );
    }

    #[test]
    fn agent_addressing_is_a_terminal_misdelivery_blocker_not_a_draft() {
        assert_eq!(
            dispatch_only_starting_pane_blocker(
                &PaneComposerProjection::AgentAddressed {
                    target: "@general-purpose".to_string(),
                },
                "agent-doc tasks/sample.md",
                "/clear",
            ),
            StartingPaneBlocker::AgentAddressed,
        );
        assert_eq!(
            StartingPaneBlocker::AgentAddressed.unblocker(),
            "clear_pane_agent_addressing",
        );
    }

    #[test]
    fn stranded_trigger_effect_submits_once_before_reawaiting_projection() {
        let events = std::cell::RefCell::new(Vec::new());

        let projected = submit_stranded_trigger_then_await_projection(
            || {
                events.borrow_mut().push("submit");
                Ok(())
            },
            || {
                assert_eq!(events.borrow().as_slice(), ["submit"]);
                events.borrow_mut().push("await_projection");
                true
            },
        )
        .unwrap();

        assert!(projected);
        assert_eq!(events.into_inner(), ["submit", "await_projection"]);
    }

    #[test]
    fn context_clear_effect_submits_records_and_only_then_awaits_ready() {
        let events = std::cell::RefCell::new(Vec::new());

        let ready = submit_context_clear_then_await_ready(
            || {
                events.borrow_mut().push("submit_clear");
                Ok(())
            },
            || {
                assert_eq!(events.borrow().as_slice(), ["submit_clear"]);
                events.borrow_mut().push("record_clear");
                Ok(())
            },
            || {
                assert_eq!(events.borrow().as_slice(), ["submit_clear", "record_clear"]);
                events.borrow_mut().push("await_ready");
                true
            },
        )
        .unwrap();

        assert!(ready);
        assert_eq!(
            events.into_inner(),
            ["submit_clear", "record_clear", "await_ready"]
        );
    }

    #[test]
    fn dispatch_only_progress_policy_is_harness_neutral() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("tasks/agent-doc/agent-doc-bugs2.md");

        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::create_dir_all(dir.path().join(".codex")).unwrap();
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(dir.path().join(".codex/hooks.json"), "{}").unwrap();
        std::fs::write(&doc, "# Session\n").unwrap();

        assert!(
            dispatch_only_should_print_unproven_progress(),
            "dispatch-only reroutes report accepted-delivery progress the same way for all harnesses"
        );
        assert!(
            dispatch_only_should_print_unproven_progress(),
            "Codex hook visibility does not change the dispatch-only progress policy"
        );
    }
}
