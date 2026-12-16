//! Route dispatch transport and dispatch-start proof I/O.

use anyhow::{Context, Result};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::direct_pane_dispatch::{
    CommandDispatchResult, CommandDispatchStatus, RouteSubmitObservationLogFacts,
    log_dispatch_inject, log_route_latency, log_route_submit_observation,
    poll_direct_pane_acceptance, preserve_route_pane_snapshot, print_route_pane_snapshot_hint,
    read_composer_before_typing, send_command_once_unchecked, send_command_unchecked,
    send_direct_pane_enter_resubmit_until_stable,
    try_late_direct_pane_enter_resubmit_after_unproven_dispatch,
};
use crate::dispatch_start::{
    RoutedDispatchStartTracker, build_routed_dispatch_start_tracker, wait_for_routed_dispatch_start,
};
use crate::supervisor_runtime::supervisor_socket_path;
use agent_doc_controller::dispatch::{
    DirectPaneDispatchStartProofFacts, DirectPaneSubmitPolicy, PassThroughStrandedDraftAction,
    PassThroughStrandedDraftFacts, PassThroughStrandedDraftLogFacts,
    PreDispatchStrandedDraftAction, PreDispatchStrandedDraftFacts, RouteSubmitObservation,
    RoutedDispatchStartProof, RoutedTriggerPayloadFacts, busy_dispatch_start_outcome,
    classify_pass_through_stranded_draft_action, classify_pre_dispatch_stranded_draft_action,
    direct_pane_should_await_dispatch_start_proof, direct_pane_submit_acceptance_budget,
    direct_pane_submit_outcome, dispatch_start_busy_probe_timeout,
    dispatch_start_early_resubmit_probe_timeout, pass_through_stranded_draft_log_line,
    pass_through_stranded_draft_max_enter_resubmits,
    pass_through_stranded_draft_required_clear_observations,
    pre_dispatch_stranded_draft_admission_timeout, route_trigger_visible_in_current_draft,
    routed_dispatch_start_timeout_for_binary, routed_trigger_payload_rejection,
};
use agent_doc_harness::HarnessConfig;
use agent_doc_session_registry_io::dispatch_registry;
use agent_doc_supervisor::ipc_protocol::IpcMethod;
use agent_doc_turn::op_log::OpsLogEvent;
use agent_doc_turn_executor_tmux::prompt::composer_text_without_ghost_suggestions;
use tmux_router::Tmux;

use crate::queue_dispatch::{
    RouteQueueEffects, RouteQueueEnqueueOutcome, enqueue_route_dispatch_prompt,
};

#[derive(Debug, Clone, Copy)]
pub struct RouteDispatchEffects {
    pub file_route_dispatch_bug_report: for<'a> fn(RouteDispatchBugReportFacts<'a>),
    pub emit_busy_route_queued_diagnostic: for<'a> fn(BusyRouteQueuedDiagnosticFacts<'a>),
    pub queue_effects: RouteQueueEffects,
}

#[derive(Debug, Clone, Copy)]
pub struct RouteDispatchBugReportFacts<'a> {
    pub file: &'a Path,
    pub pane: &'a str,
    pub harness: &'a HarnessConfig,
    pub phase: &'a str,
    pub issue: &'a str,
    pub result: &'a str,
    pub elapsed: Duration,
    pub proof: Option<RoutedDispatchStartProof>,
    pub diagnostic_path: Option<&'a Path>,
}

#[derive(Clone, Copy)]
pub struct BusyRouteQueuedDiagnosticFacts<'a> {
    pub tmux: &'a Tmux,
    pub pane: &'a str,
    pub file: &'a Path,
    pub harness: &'a HarnessConfig,
}

/// If the target pane is mid-turn, the routed trigger is queued behind that
/// active turn and harness dispatch-start proof cannot arrive within the proof
/// budget. Detect that up front and short-circuit to a queued outcome instead
/// of blocking on the full `wait_for_routed_dispatch_start` budget (twice, via
/// the late-resubmit retry) and then filing a false
/// `accepted_without_dispatch_start_proof` bug (#kjw0 / #jbrunautobug).
///
/// Returns `Ok(Some(proof))` when the pane is busy — either because our own
/// routed prompt already produced dispatch-start proof (busy because it
/// started) or because the trigger is queued behind a prior active turn
/// (`AcceptedQueuedBehindActiveTurn`). Returns `Ok(None)` when the pane is not
/// mid-turn, so the caller proceeds to the normal proof wait. On pane-capture
/// failure it returns `Ok(None)` (never falsely claims queued).
fn short_circuit_dispatch_start_when_pane_busy(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    harness: &HarnessConfig,
    tracker: &RoutedDispatchStartTracker,
    effects: RouteDispatchEffects,
) -> Result<Option<RoutedDispatchStartProof>> {
    let content = match agent_doc_tmux_io::capture_pane(tmux, pane) {
        Ok(content) => content,
        Err(err) => {
            eprintln!(
                "[route] warning: failed to capture pane {} for busy dispatch-start check: {}",
                pane, err
            );
            return Ok(None);
        }
    };
    let Some(busy_line) = harness.busy_proof_line(&content) else {
        return Ok(None);
    };
    // The pane is mid-turn. Give the harness one short chance to prove the
    // active turn IS our routed prompt (so a real proof is not discarded),
    // then short-circuit to the queued outcome.
    let probe_proof = wait_for_routed_dispatch_start(
        tmux,
        file,
        tracker,
        harness,
        dispatch_start_busy_probe_timeout(cfg!(test)),
    )?;
    let outcome = busy_dispatch_start_outcome(true, probe_proof);
    if outcome == Some(RoutedDispatchStartProof::AcceptedQueuedBehindActiveTurn) {
        (effects.emit_busy_route_queued_diagnostic)(BusyRouteQueuedDiagnosticFacts {
            tmux,
            pane,
            file,
            harness,
        });
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_dispatch_start_queued_behind_active_turn file={} pane={} harness={} busy_proof={:?}",
                file.display(),
                pane,
                harness.binary,
                busy_line.trim(),
            ),
        );
    }
    Ok(outcome)
}

pub fn dispatch_via_supervisor_ipc_with_mode(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    session_id: &str,
    file_path: &str,
    harness: &HarnessConfig,
    options: SupervisorIpcDispatchOptions,
) -> Result<RoutedDispatchStartProof> {
    let effects = options.effects;
    let Some(sock) = supervisor_socket_path(file, session_id) else {
        anyhow::bail!(
            "authoritative actor for {} has no supervisor socket; run `agent-doc start {}` to recover",
            file.display(),
            file.display()
        );
    };
    let short_name = std::path::Path::new(file_path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| file_path.to_string());
    let trigger = harness.trigger_command(file_path);
    let payload = trigger.to_string();
    if let Some(rejection) = routed_trigger_payload_rejection(RoutedTriggerPayloadFacts {
        harness_binary: &harness.binary,
        trigger: &trigger,
        payload: &payload,
    }) {
        anyhow::bail!("{rejection}");
    }
    let tracker =
        build_routed_dispatch_start_tracker(file, file_path, harness, Some(tmux), Some(pane))?;
    let _route_submit_guard = agent_doc_controller_io::project_controller::begin_route_submit(
        file,
        pane,
        &harness.binary,
    )?;
    if let Some(proof) =
        guard_composer_before_typing(tmux, file, pane, file_path, harness, effects)?
    {
        return Ok(proof);
    }
    let flash_msg = format!("⏳ {}", harness.trigger_command(&short_name));
    if let Err(e) = agent_doc_tmux_io::show_message(tmux, pane, "2000", &flash_msg) {
        eprintln!("[route] warning: display-message failed: {}", e);
    }

    let method = IpcMethod::Inject {
        bytes: agent_doc_tmux_commands::submitted_text_without_trailing_line_endings(&payload)
            .to_string(),
    };
    agent_doc_tmux_io::input_diag::log_text_submit(
        agent_doc_tmux_io::input_diag::InputDiagSink::new(Some(file), agent_doc_ops_log_io::log_op),
        "route.supervisor_ipc",
        &format!("socket:{}:pane:{pane}", sock.display()),
        &payload,
        Some(&harness.binary),
        "supervisor_ipc_inject",
        "Inject",
    );
    log_dispatch_inject(file, pane, harness, "supervisor_ipc");
    let submit_start = Instant::now();
    let response =
        agent_doc_supervisor_io::ipc::send_command(&sock, &method).with_context(|| {
            format!(
                "failed to dispatch authoritative actor trigger for {} via supervisor IPC",
                file.display()
            )
        })?;
    log_route_latency(
        file,
        "supervisor_ipc_submit",
        submit_start.elapsed(),
        Duration::from_millis(500),
        pane,
        harness,
        if response.ok { "accepted" } else { "rejected" },
    );
    if !response.ok {
        let message = response
            .error
            .unwrap_or_else(|| "unknown supervisor error".to_string());
        anyhow::bail!(
            "authoritative actor for {} rejected routed trigger in pane {}: {}",
            file.display(),
            pane,
            message
        );
    }

    crate::route_focus::focus_route_pane(tmux, file, pane, "supervisor_ipc_submit");
    eprintln!(
        "[route] Dispatched {} via supervisor IPC → pane {}",
        trigger, pane
    );

    // Supervisor IPC `ok` proves only that the bytes crossed the transport.
    // Observe the owned pane before reporting success: the trigger must either
    // be seen and consumed or produce an active-turn cue. If it remains as a
    // draft, recover with bounded Enter-only resubmits; never inject the prompt
    // text a second time. A stable empty composer without either observation is
    // ambiguous and therefore fails closed instead of enabling a second route.
    let acceptance = poll_direct_pane_acceptance(
        tmux,
        pane,
        file,
        harness,
        &trigger,
        "supervisor_ipc_acceptance",
    );
    let acceptance = send_direct_pane_enter_resubmit_until_stable(
        tmux,
        pane,
        file,
        harness,
        &trigger,
        "supervisor_ipc_resubmit_acceptance",
        acceptance,
    );
    if acceptance.trigger_visible {
        let diagnostic = acceptance
            .diagnostic_path
            .as_ref()
            .map(|path| format!(" snapshot_path={}", path.display()))
            .unwrap_or_default();
        anyhow::bail!(
            "authoritative actor transport accepted the routed trigger for {} in pane {}, but the trigger remained drafted after {}ms; refusing duplicate prompt injection{}",
            file.display(),
            pane,
            acceptance.elapsed.as_millis(),
            diagnostic,
        );
    }

    if !acceptance.end_to_end_submitted() {
        // A fast harness can consume the trigger before the first capture and
        // clear its busy cue before the stable-empty poll completes. Transport
        // acceptance plus the controller's durable open dispatch receipt is
        // enough to suppress a second prompt. For synchronous routes, the
        // stronger dispatch-start tracker below still gets its full chance to
        // prove the turn; async editor routes return accepted admission now.
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_actor_transport_accepted_composer_unobserved file={} pane={} harness={} elapsed_ms={} action=retain_dispatch_receipt_no_prompt_reinject",
                file.display(),
                pane,
                harness.binary,
                acceptance.elapsed.as_millis(),
            ),
        );
    }

    if !options.await_start_proof {
        return Ok(RoutedDispatchStartProof::CommandAcceptedOnly);
    }

    let Some(tracker) = tracker else {
        return Ok(RoutedDispatchStartProof::CommandAcceptedOnly);
    };

    // Busy short-circuit (#kjw0 / #jbrunautobug): if the pane is mid-turn the
    // routed trigger is queued behind that active turn and dispatch-start proof
    // cannot arrive within budget — resolve to a queued outcome instead of
    // burning the full proof budget and filing a false unproven bug.
    if let Some(proof) =
        short_circuit_dispatch_start_when_pane_busy(tmux, file, pane, harness, &tracker, effects)?
    {
        return Ok(proof);
    }

    let timeout =
        routed_dispatch_start_timeout_for_binary(Some(harness.binary.as_str()), cfg!(test));
    let proof_start = Instant::now();
    if let Some(proof) = wait_for_routed_dispatch_start(tmux, file, &tracker, harness, timeout)? {
        log_route_latency(
            file,
            "dispatch_start_proof",
            proof_start.elapsed(),
            timeout,
            pane,
            harness,
            proof.dispatch_stage_label(),
        );
        log_route_submit_observation(RouteSubmitObservationLogFacts {
            file,
            pane,
            harness,
            phase: "supervisor_dispatch_start_proof",
            observation: RouteSubmitObservation::DispatchStartProven,
            trigger_visible: None,
            elapsed: proof_start.elapsed(),
            capture_len: None,
            capture_hash: None,
            proof: Some(proof),
        });
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_actor_dispatch_start_proven file={} pane={} harness={} proof={} timeout_secs={}",
                file.display(),
                pane,
                harness.binary,
                proof.dispatch_stage_label(),
                timeout.as_secs()
            ),
        );
        return Ok(proof);
    }

    log_route_latency(
        file,
        "dispatch_start_proof",
        proof_start.elapsed(),
        timeout,
        pane,
        harness,
        "unproven_but_accepted",
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_actor_dispatch_start_unproven_but_accepted file={} pane={} harness={} timeout_secs={}",
            file.display(),
            pane,
            harness.binary,
            timeout.as_secs()
        ),
    );
    let diagnostic_path = match agent_doc_tmux_io::capture_pane(tmux, pane) {
        Ok(content) => {
            let snapshot = preserve_route_pane_snapshot(
                file,
                pane,
                harness,
                "supervisor_dispatch_start_unproven",
                &content,
            );
            print_route_pane_snapshot_hint(
                file,
                pane,
                harness,
                "supervisor_dispatch_start_unproven",
                &snapshot,
            );
            snapshot.path
        }
        Err(err) => {
            eprintln!(
                "[route] warning: failed to capture pane {} after unproven supervisor dispatch: {}",
                pane, err
            );
            None
        }
    };
    log_route_submit_observation(RouteSubmitObservationLogFacts {
        file,
        pane,
        harness,
        phase: "supervisor_dispatch_start_proof",
        observation: RouteSubmitObservation::AcceptedWithoutDispatchProof,
        trigger_visible: None,
        elapsed: proof_start.elapsed(),
        capture_len: None,
        capture_hash: None,
        proof: None,
    });
    (effects.file_route_dispatch_bug_report)(RouteDispatchBugReportFacts {
        file,
        pane,
        harness,
        phase: "supervisor_dispatch_start_proof",
        issue: "accepted_without_dispatch_start_proof",
        result: RouteSubmitObservation::AcceptedWithoutDispatchProof.label(),
        elapsed: proof_start.elapsed(),
        proof: None,
        diagnostic_path: diagnostic_path.as_deref(),
    });
    if options.print_unproven_progress {
        eprintln!(
            "[route] authoritative actor accepted the {} reopen for {} in pane {}, but no routed submission proof appeared after {}s",
            harness.binary,
            file.display(),
            pane,
            timeout.as_secs()
        );
    }
    Ok(RoutedDispatchStartProof::DispatchStartUnproven)
}

#[derive(Debug, Clone, Copy)]
pub struct SupervisorIpcDispatchOptions {
    pub effects: RouteDispatchEffects,
    pub await_start_proof: bool,
    pub print_unproven_progress: bool,
}

pub fn dispatch_via_supervisor_ipc(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    session_id: &str,
    file_path: &str,
    harness: &HarnessConfig,
    effects: RouteDispatchEffects,
) -> Result<RoutedDispatchStartProof> {
    dispatch_via_supervisor_ipc_with_mode(
        tmux,
        file,
        pane,
        session_id,
        file_path,
        harness,
        SupervisorIpcDispatchOptions {
            effects,
            await_start_proof: true,
            print_unproven_progress: true,
        },
    )
}

pub fn send_command_checked(
    tmux: &Tmux,
    pane: &str,
    file_path: &str,
    harness: &HarnessConfig,
) -> Result<CommandDispatchResult> {
    dispatch_registry::ensure_dispatch_target_matches_file(pane, file_path)?;
    send_command_unchecked(tmux, pane, file_path, harness)
}

pub fn send_command_once_checked(
    tmux: &Tmux,
    pane: &str,
    file_path: &str,
    harness: &HarnessConfig,
) -> Result<String> {
    dispatch_registry::ensure_dispatch_target_matches_file(pane, file_path)?;
    send_command_once_unchecked(tmux, pane, file_path, harness)
}

pub fn dispatch_existing_managed_reopen(
    tmux: &Tmux,
    file: &Path,
    session_id: &str,
    pane: &str,
    file_path: &str,
    harness: &HarnessConfig,
    effects: RouteDispatchEffects,
) -> Result<RoutedDispatchStartProof> {
    // `#shellstart`: a deleted supervisor socket used to bail with "run
    // agent-doc start" while the claiming pane sat at a shell. Start it here
    // when no session is already running, then dispatch.
    crate::claiming_shell::ensure_claiming_shell_session(
        tmux, file, pane, file_path, harness, false,
    )?;
    dispatch_via_supervisor_ipc(tmux, file, pane, session_id, file_path, harness, effects)
}

pub fn dispatch_routed_reopen(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    file_path: &str,
    harness: &HarnessConfig,
    effects: RouteDispatchEffects,
) -> Result<RoutedDispatchStartProof> {
    dispatch_routed_reopen_with_mode(
        tmux,
        file,
        pane,
        file_path,
        harness,
        DirectPaneDispatchOptions {
            effects,
            await_start_proof: true,
            print_unproven_progress: true,
            submit_policy: DirectPaneSubmitPolicy::ObserveHarnessAcceptance,
        },
    )
}

/// `#runfilesubmit`: verify the pass-through single submit actually crossed the
/// composer, and repair it when it did not.
///
/// `PassThroughSingleSubmit` exists so a plain `agent-doc <FILE>` trigger (the
/// JetBrains "Run Agent Doc" action) returns immediately instead of paying the
/// dispatch-start proof budget. It returned `TransportSubmittedOnly` without
/// ever looking at the pane, so a submit key absorbed by the harness TUI left
/// the trigger sitting unsent in the composer forever: route logged
/// `exit_code=0` / `pass_through_single_submit` while no cycle ever started.
///
/// `#runsubmitclaude`: positive busy/draft evidence can decide after one
/// `PASS_THROUGH_STRANDED_DRAFT_SETTLE` window. An idle-and-empty pane remains
/// ambiguous for the ordinary direct-pane stable-empty acceptance window.
/// `tmux send-keys` returns once the bytes reach the pty, so a capture taken
/// immediately after it shows the pane *before* the trigger arrived; reading
/// that empty composer as `Cleared` ended the repair in a millisecond and left
/// the operator's real strand unrepaired. The bounded 900ms stable-empty check
/// remains below the dispatch-start proof budget this path exists to skip.
/// A capture failure is never read as "stranded": unknown pane state must not
/// authorize pressing keys. This is a one-shot transport boundary inside a
/// single route call with no long-lived state relationship, so it stays a
/// direct command rather than a lifecycle-scoped `Effect`
/// (`#lazily-reactive-first`), matching the sibling
/// `send_direct_pane_enter_resubmit_until_stable` on the observed-acceptance
/// path.
///
/// `#plaincapturepassthrough`: every look reads the styled capture through
/// [`pass_through_draft_and_busy`]. After a submit that did cross, Grok and
/// Claude render their next-prompt prediction, often the trigger itself, as a
/// ghost in the now-empty composer; a plain capture reads that as the trigger
/// still sitting there and presses Enter at a suggestion.
fn repair_pass_through_stranded_draft(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    harness: &HarnessConfig,
    trigger: &str,
) -> Result<RoutedDispatchStartProof> {
    let start = Instant::now();
    let max_enters = pass_through_stranded_draft_max_enter_resubmits();
    let mut enters_sent = 0usize;
    let mut clear_observations = 0usize;
    let mut settled = false;
    let mut capture_failed = false;
    let settle = agent_doc_controller::dispatch::pass_through_stranded_draft_settle();
    let required_clear_observations =
        pass_through_stranded_draft_required_clear_observations(settle);
    loop {
        let capture = match agent_doc_tmux_io::capture_pane_with_ansi(tmux, pane) {
            Ok(captured) => Some(captured),
            Err(e) => {
                capture_failed = true;
                eprintln!(
                    "[route] warning: pass-through draft check could not capture pane {}: {}",
                    pane, e
                );
                None
            }
        };
        let (draft_visible, pane_busy) = capture
            .as_deref()
            .map(|captured| pass_through_draft_and_busy(captured, trigger, harness))
            .unwrap_or_default();
        let action = classify_pass_through_stranded_draft_action(PassThroughStrandedDraftFacts {
            draft_visible,
            pane_busy,
            settled,
            enters_sent,
            max_enters,
            clear_observations,
            required_clear_observations,
        });
        match action {
            PassThroughStrandedDraftAction::SettleAndReobserve => {
                // Only a SETTLED idle-and-empty look counts toward the
                // confirmation; the pre-settle look observed nothing about this
                // submit at all (`#runsubmitclaude`).
                if settled && !draft_visible && !pane_busy {
                    clear_observations += 1;
                }
                settled = true;
                std::thread::sleep(settle);
                continue;
            }
            PassThroughStrandedDraftAction::EnterResubmit => {
                enters_sent += 1;
                clear_observations = 0;
                send_pass_through_stranded_draft_enter(tmux, file, pane, harness);
                std::thread::sleep(settle);
                continue;
            }
            _ => {}
        }
        agent_doc_ops_log_io::log_op(
            file,
            &pass_through_stranded_draft_log_line(PassThroughStrandedDraftLogFacts {
                file_display: &file.display().to_string(),
                pane,
                harness_binary: &harness.binary,
                action,
                enters_sent,
                elapsed_ms: start.elapsed().as_millis(),
                capture_failed,
            }),
        );
        if action == PassThroughStrandedDraftAction::DeferredPaneBusy && harness.binary == "codex" {
            let cursor_y = agent_doc_tmux_io::pane_cursor_y(tmux, pane);
            if let Some(captured) = capture.as_deref()
                && codex_route_draft_can_queue(captured, cursor_y, harness, trigger)
            {
                return submit_pass_through_codex_queue_key(tmux, file, pane, harness);
            }
        }
        if action == PassThroughStrandedDraftAction::ExhaustedStillStranded {
            eprintln!(
                "[route] warning: {} trigger is still unsent in pane {} for {} after {} submit-key retries",
                harness.binary,
                pane,
                file.display(),
                enters_sent
            );
        }
        return Ok(RoutedDispatchStartProof::TransportSubmittedOnly);
    }
}

/// Codex advertises Tab to queue a populated composer during a turn. Only the
/// exact routed text in the cursor-scoped composer authorizes that key. The
/// queue footer by itself says neither that Tab was pressed nor what it would
/// queue. Ghost suggestions and text outside the live composer prove neither.
fn codex_route_draft_can_queue(
    captured: &str,
    cursor_y: Option<usize>,
    harness: &HarnessConfig,
    trigger: &str,
) -> bool {
    cursor_y.is_some()
        && harness.binary == "codex"
        && harness.dispatch_blocker_reason(captured).as_deref() == Some("queued draft in composer")
        && matches!(
            agent_doc_harness::project_pane_composer_at_cursor(captured, harness, cursor_y),
            agent_doc_harness::PaneComposerProjection::OperatorDraft { .. }
        )
        && agent_doc_harness::restorable_composer_draft_text(&harness.binary, captured, cursor_y)
            .as_deref()
            == Some(trigger)
        && agent_doc_harness::restorable_composer_draft_text(&harness.binary, captured, None)
            .as_deref()
            == Some(trigger)
}

fn submit_pass_through_codex_queue_key(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    harness: &HarnessConfig,
) -> Result<RoutedDispatchStartProof> {
    agent_doc_tmux_io::send_key_logged(
        tmux,
        pane,
        "Tab",
        agent_doc_tmux_io::input_diag::InputDiagSink::new(Some(file), agent_doc_ops_log_io::log_op),
        "route.pass_through_codex_queue_key",
    )
    .context("queue the exact drafted Codex trigger")?;
    let deadline = Instant::now() + direct_pane_submit_acceptance_budget();
    while Instant::now() < deadline {
        if let Ok(captured) = agent_doc_tmux_io::capture_pane_with_ansi(tmux, pane)
            && let Some(cursor_y) = agent_doc_tmux_io::pane_cursor_y(tmux, pane)
            && let Some(prompt_row) = captured.lines().nth(cursor_y)
            && harness.is_dispatch_ready_prompt_line(prompt_row)
            && harness.prompt_proves_harness_over_shell(&captured)
        {
            // A queued message is rendered above the composer and can still
            // contain the trigger. Only the current, empty composer is the
            // acceptance observation after the single queue key.
            return Ok(RoutedDispatchStartProof::CommandAcceptedOnly);
        }
        std::thread::sleep(
            crate::direct_pane_dispatch::DIRECT_PANE_SUBMIT_ACCEPTANCE_POLL_INTERVAL,
        );
    }
    anyhow::bail!(
        "Codex pane {pane} did not confirm acceptance of the drafted trigger for {}; no additional input was sent",
        file.display(),
    );
}

/// `(draft_visible, pane_busy)` for one pass-through look at an ANSI capture.
/// Both read the ghost-free projection, so a ghost suggestion is neither a
/// stranded draft nor a busy cue, while the same text typed at normal intensity
/// is still the draft (`#plaincapturepassthrough`).
fn pass_through_draft_and_busy(
    captured: &str,
    trigger: &str,
    harness: &HarnessConfig,
) -> (bool, bool) {
    let content = composer_text_without_ghost_suggestions(captured);
    (
        route_trigger_visible_in_current_draft(&content, trigger, |line| {
            harness.is_prompt_line(line)
        }),
        harness.has_busy_cue(&content),
    )
}

fn send_pass_through_stranded_draft_enter(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    harness: &HarnessConfig,
) {
    let submit_key = agent_doc_tmux_commands::tmux_submit_key_for_harness(&harness.binary);
    agent_doc_tmux_io::input_diag::log_text_submit(
        agent_doc_tmux_io::input_diag::InputDiagSink::new(Some(file), agent_doc_ops_log_io::log_op),
        "route.pass_through_draft_resubmit",
        &format!("pane:{pane}"),
        "",
        Some(&harness.binary),
        "pass_through_stranded_draft_submit_key",
        submit_key,
    );
    if let Err(e) = agent_doc_tmux_io::send_submitted_text_for_harness_logged(
        tmux,
        pane,
        "",
        &harness.binary,
        agent_doc_tmux_io::input_diag::InputDiagSink::new(None, agent_doc_ops_log_io::log_op),
        "sessions.send_submitted_text_for_harness",
    ) {
        eprintln!(
            "[route] warning: {} stranded-draft {} resubmit failed for pane {}: {}",
            harness.binary, submit_key, pane, e
        );
    }
}

/// (`#strandeddraftresubmit`) Observe the composer BEFORE injecting a trigger.
///
/// The "still unsubmitted" test is scoped to the CURRENT draft of a
/// cursor-anchored dispatch-ready prompt. This path runs against long-lived
/// panes whose scrollback holds every previously submitted trigger and whose
/// queued-input region echoes an accepted trigger verbatim, so a whole-capture
/// substring match (`pane_composer_has_pending_trigger`, sound only on the
/// brand-new fresh pane it was written for) would read consumed history as a
/// stranded draft (`#autotriggerscrollbackecho`).
fn observe_pre_dispatch_stranded_draft(
    tmux: &Tmux,
    pane: &str,
    harness: &HarnessConfig,
    trigger: &str,
) -> PreDispatchDraftObservation {
    let capture = agent_doc_tmux_io::capture_pane_with_ansi(tmux, pane).ok();
    let cursor_y = agent_doc_tmux_io::pane_cursor_y(tmux, pane);
    classify_pre_dispatch_stranded_draft_observation(capture.as_deref(), cursor_y, harness, trigger)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreDispatchDraftObservation {
    action: PreDispatchStrandedDraftAction,
    draft_preview: Option<String>,
}

/// Classify only text that the harness composer projection owns as an operator
/// draft. A trigger-shaped Claude autosuggestion is rendered in the composer
/// line too, but its faint ANSI style means the input buffer is empty. Treating
/// that ghost text as a stranded trigger makes every bare `Enter` a no-op and
/// prevents route from ever typing the real trigger (`#routeghostdraft`).
#[cfg(test)]
fn classify_pre_dispatch_stranded_draft_capture(
    capture: Option<&str>,
    cursor_y: Option<usize>,
    harness: &HarnessConfig,
    trigger: &str,
) -> PreDispatchStrandedDraftAction {
    classify_pre_dispatch_stranded_draft_observation(capture, cursor_y, harness, trigger).action
}

fn classify_pre_dispatch_stranded_draft_observation(
    capture: Option<&str>,
    cursor_y: Option<usize>,
    harness: &HarnessConfig,
    trigger: &str,
) -> PreDispatchDraftObservation {
    let projection = capture.map(|content| {
        agent_doc_harness::project_pane_composer_at_cursor(content, harness, cursor_y)
    });
    let history_recall = capture.and_then(|content| {
        agent_doc_harness::claude_history_recall_at_cursor(harness, content, cursor_y)
    });
    let draft_preview = match (history_recall.as_ref(), projection.as_ref()) {
        (Some(_), _) => None,
        (None, Some(agent_doc_harness::PaneComposerProjection::OperatorDraft { preview })) => {
            Some(preview.clone())
        }
        _ => None,
    };
    let operator_draft = draft_preview.is_some();
    // Preserve the raw capture for wrapped-path matching, but only after the
    // composer policy owner proves those glyphs are real input rather than a
    // faint autosuggestion.
    let trigger_drafted = operator_draft
        && capture.is_some_and(|content| {
            route_trigger_visible_in_current_draft(content, trigger, |line| {
                harness.is_prompt_line(line)
            })
        });
    let action = classify_pre_dispatch_stranded_draft_action(PreDispatchStrandedDraftFacts {
        pane_captured: capture.is_some(),
        trigger_drafted,
        pane_busy: capture.is_some_and(|content| harness.has_busy_cue(content)),
        // `#concatdraftinject`: the composer projection already distinguishes an
        // empty ready composer from one holding a draft. A draft that is not this
        // trigger is exactly the state that concatenates.
        foreign_draft: operator_draft && !trigger_drafted,
        // `#agentpanelghostdraft`: the cursor below Claude's bottom rule means a
        // panel, not the composer, receives keys.
        composer_unfocused: capture.is_some_and(|content| {
            agent_doc_harness::claude_composer_unfocused_at_cursor(harness, content, cursor_y)
        }),
    });
    PreDispatchDraftObservation {
        action,
        draft_preview,
    }
}

/// GH #98/#246: clear composer text that the harness or agent-doc owns before
/// draft classification instead of asking the operator to submit or remove
/// text they did not type. This covers an echoed supervisor diagnostic and
/// Claude Code's cursor-anchored prompt-history recall UI.
fn clear_non_operator_composer_residue(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    harness: &HarnessConfig,
) -> Result<()> {
    let Ok(capture) = agent_doc_tmux_io::capture_pane_with_ansi(tmux, pane) else {
        return Ok(());
    };
    let cursor_y = agent_doc_tmux_io::pane_cursor_y(tmux, pane);
    let residue =
        agent_doc_harness::agent_owned_composer_notice_at_cursor(harness, &capture, cursor_y)
            .map(|notice| ("agent_doc_notice", notice))
            .or_else(|| {
                agent_doc_harness::claude_history_recall_at_cursor(harness, &capture, cursor_y)
                    .map(|label| ("claude_history_recall", label))
            });
    let Some((kind, detail)) = residue else {
        return Ok(());
    };

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_non_operator_composer_residue file={} pane={} harness={} kind={} action=clear detail={:?}",
            file.display(),
            pane,
            harness.binary,
            kind,
            detail,
        ),
    );
    agent_doc_tmux_io::send_key_logged(
        tmux,
        pane,
        "C-u",
        agent_doc_tmux_io::input_diag::InputDiagSink::new(Some(file), agent_doc_ops_log_io::log_op),
        "route.clear_non_operator_composer_residue",
    )
    .context("clear non-operator composer residue")?;

    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        std::thread::sleep(Duration::from_millis(25));
        if let Ok(capture) = agent_doc_tmux_io::capture_pane_with_ansi(tmux, pane) {
            let cursor_y = agent_doc_tmux_io::pane_cursor_y(tmux, pane);
            let notice = agent_doc_harness::agent_owned_composer_notice_at_cursor(
                harness, &capture, cursor_y,
            );
            let recall =
                agent_doc_harness::claude_history_recall_at_cursor(harness, &capture, cursor_y);
            if notice.is_none() && recall.is_none() {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "pane {pane} still contains non-operator composer residue after automatic \
                 clear; route refused to append another command"
            );
        }
    }
}

/// `#managedipcdraftguard`: the guard for a path that types with no composer
/// check of its own, supervisor IPC inject and the pass-through single submit.
/// `Ok(Some(proof))` means a stranded trigger was submitted instead; `Ok(None)`
/// means the composer was read and is safe to type into. A composer that could
/// not be read refuses, because a miss here loses text that exists nowhere else.
fn guard_composer_before_typing(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    file_path: &str,
    harness: &HarnessConfig,
    effects: RouteDispatchEffects,
) -> Result<Option<RoutedDispatchStartProof>> {
    if let Some(proof) =
        try_pre_dispatch_stranded_draft_submit(tmux, file, pane, file_path, harness, effects)?
    {
        return Ok(Some(proof));
    }
    match read_composer_before_typing(tmux, pane, file, file_path, harness)? {
        Some(read) if read.trigger_visible => anyhow::bail!(
            "pane {pane} composer already holds the unsubmitted {} trigger behind a running turn; \
             route never appends a second trigger to it. Retry once that turn has ended.",
            file.display(),
        ),
        Some(_) => Ok(None),
        None => anyhow::bail!(
            "route could not read the composer of pane {pane} for {}; nothing was typed. Retry.",
            file.display(),
        ),
    }
}

fn unfocused_composer_queued_message(pane: &str, queued: &RouteQueueEnqueueOutcome) -> String {
    let queued_as_work = queued.appended || queued.already_present || queued.superseded;
    let disposition = if queued_as_work {
        format!(
            "queued pending dispatch {:?} in active agent:queue (appended={}, already_present={}, superseded={}). The supervisor will dispatch Run Agent Doc once focus returns to the composer",
            queued.prompt_text, queued.appended, queued.already_present, queued.superseded,
        )
    } else {
        "did not record the session trigger in agent:queue, so the supervisor has no queued Run Agent Doc to dispatch".to_string()
    };
    format!(
        "[route] pane {pane} composer does not have focus: the cursor is below it, on a panel \
         such as the agents panel. Nothing was typed or submitted, and route {disposition}. \
         Move focus back to that pane's composer to let it run. {}",
        agent_doc_flow::outcome::user_outcome_fields(
            agent_doc_flow::outcome::UserFacingOutcomeKind::QueuedBehindOwner,
        ),
    )
}

fn foreign_draft_queued_message(
    pane: &str,
    draft_preview: &str,
    queued: &RouteQueueEnqueueOutcome,
) -> String {
    let queued_as_work = queued.appended || queued.already_present || queued.superseded;
    let disposition = if queued_as_work {
        format!(
            "queued pending dispatch {:?} in active agent:queue (appended={}, already_present={}, superseded={}). The supervisor will dispatch Run Agent Doc after the composer and any turn it starts drain",
            queued.prompt_text, queued.appended, queued.already_present, queued.superseded,
        )
    } else {
        "did not record the session trigger in agent:queue. Nothing was typed or submitted, and the supervisor has no queued Run Agent Doc to dispatch after the composer drains".to_string()
    };
    format!(
        "[route] pane {pane} composer holds an unrelated unsubmitted draft; preserved it \
         without typing or submitting it and {disposition}. Redacted \
         draft preview: {:?}. {}",
        agent_doc_secret_redact::redact(draft_preview),
        agent_doc_flow::outcome::user_outcome_fields(
            agent_doc_flow::outcome::UserFacingOutcomeKind::QueuedBehindOwner,
        ),
    )
}

/// (`#strandeddraftresubmit`) Submit a trigger already stranded in the composer
/// instead of appending a second one to it.
///
/// Returns `Ok(Some(proof))` when the stranded draft was submitted and the
/// controller then projected turn admission — the routed request is running, so
/// the caller must NOT inject. When `Enter` was sent but admission was not
/// observed in the bounded window (`#netadv5` R8), it returns submitted-unproven
/// if the draft left the composer, or a retryable error if the identical draft
/// is still there — never `Ok(None)`, which would inject a second trigger.
/// Returns `Ok(None)` only when nothing was submitted (nothing stranded,
/// unobservable pane, busy pane, submit-key failure).
fn try_pre_dispatch_stranded_draft_submit(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    file_path: &str,
    harness: &HarnessConfig,
    effects: RouteDispatchEffects,
) -> Result<Option<RoutedDispatchStartProof>> {
    clear_non_operator_composer_residue(tmux, file, pane, harness)?;
    let trigger = harness.trigger_command(file_path);
    let observation = observe_pre_dispatch_stranded_draft(tmux, pane, harness, &trigger);
    let action = observation.action;
    if matches!(
        action,
        PreDispatchStrandedDraftAction::DeferForeignDraft
            | PreDispatchStrandedDraftAction::DeferComposerUnfocused
    ) {
        // `#concatdraftinject`: operator-reported 2026-09-28 — a composer holding
        // `agent-doc tasks/api.md` received `agent-doc /abs/.../tasks/api.md`
        // appended with no separator, and the harness submitted the single line
        // `agent-doc tasks/api.mdagent-doc /abs/.../tasks/api.md`. Preflight then
        // refused a document path that never existed. The draft is not ours to
        // clear and appending to it can only produce a wrong path. Preserve it
        // and queue this trigger even when agent:queue already has other work.
        // The supervisor submits Run Agent Doc for that queued trigger after
        // the draft (and any turn it starts) drains. Repeated Run Agent Doc
        // actions coalesce instead of growing a retry list.
        // `#agentpanelghostdraft`: an unfocused composer (the agents panel holds
        // the cursor) is deferred the same way: nothing reaches the composer
        // until focus returns, and the supervisor's idle watch dispatches the
        // queued trigger once its composer read is ready again.
        let unfocused = action == PreDispatchStrandedDraftAction::DeferComposerUnfocused;
        let queued = enqueue_route_dispatch_prompt(
            file,
            &trigger,
            if unfocused {
                "unfocused_composer"
            } else {
                "foreign_composer_draft"
            },
            true,
            effects.queue_effects,
        )?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_pre_dispatch_draft_observation file={} pane={} harness={} action={} draft_preview={:?} queued_prompt_hash={} appended={} already_present={} superseded={} note={}",
                file.display(),
                pane,
                harness.binary,
                action.as_str(),
                agent_doc_secret_redact::redact(
                    observation
                        .draft_preview
                        .as_deref()
                        .unwrap_or("<unavailable>"),
                ),
                agent_doc_hash::content_hash(&queued.prompt_text),
                queued.appended,
                queued.already_present,
                queued.superseded,
                if unfocused {
                    "composer does not have focus (cursor below its bottom rule); trigger queued without pane input"
                } else {
                    "composer holds a different draft; draft preserved and trigger queued without pane input"
                },
            ),
        );
        let message = if unfocused {
            unfocused_composer_queued_message(pane, &queued)
        } else {
            let preview = observation
                .draft_preview
                .as_deref()
                .unwrap_or("<unavailable>");
            foreign_draft_queued_message(pane, preview, &queued)
        };
        eprintln!("{message}");
        crate::invocation::record_route_deferral(message);
        return Ok(Some(
            RoutedDispatchStartProof::AcceptedQueuedBehindActiveTurn,
        ));
    }
    if action != PreDispatchStrandedDraftAction::ResubmitStrandedDraft {
        // Only log the states that diverted or could not be observed; a clean
        // fresh dispatch is the common case and stays silent.
        if action != PreDispatchStrandedDraftAction::DispatchFresh {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_pre_dispatch_draft_observation file={} pane={} harness={} action={}",
                    file.display(),
                    pane,
                    harness.binary,
                    action.as_str(),
                ),
            );
        }
        return Ok(None);
    }

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_pre_dispatch_stranded_draft_resubmit file={} pane={} harness={} action={} note=composer already held this trigger unsubmitted; submitting it instead of appending a second trigger",
            file.display(),
            pane,
            harness.binary,
            action.as_str(),
        ),
    );
    eprintln!(
        "[route] {} composer in pane {} still holds the {} trigger unsubmitted — submitting that draft instead of injecting a second one",
        harness.binary,
        pane,
        file.display()
    );
    let baseline = agent_doc_cycle_state_io::load(file).ok().flatten();
    send_pass_through_stranded_draft_enter(tmux, file, pane, harness);
    let timeout = pre_dispatch_stranded_draft_admission_timeout(cfg!(test));
    match crate::admission_projection::wait_for_start_projection(file, baseline.as_ref(), timeout) {
        Some(state) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_pre_dispatch_stranded_draft_admitted file={} pane={} harness={} cycle={} phase={} timeout_ms={}",
                    file.display(),
                    pane,
                    harness.binary,
                    state.cycle_id,
                    state.phase.as_str(),
                    timeout.as_millis(),
                ),
            );
            Ok(Some(RoutedDispatchStartProof::StrandedDraftSubmitted))
        }
        None => {
            // "Could not observe admission" must stay distinct from "the draft
            // was not submitted" (`#idlerevisionreactive`).
            //
            // `#netadv5` R8: falling through to the normal path used to send the
            // FULL trigger again, so a slow admission projection (a loaded
            // workspace, Coder + Zscaler) duplicated the prompt. Re-observe the
            // composer instead: only the identical draft still sitting there is
            // evidence the Enter did not land, and even then the remedy is a
            // retry of the same Enter, never a second trigger.
            let after = observe_pre_dispatch_stranded_draft(tmux, pane, harness, &trigger).action;
            let followup =
                agent_doc_controller::dispatch::stranded_draft_unobserved_admission_followup(after);
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "route_pre_dispatch_stranded_draft_admission_unobserved file={} pane={} harness={} timeout_ms={} after={} followup={:?} note=never re-injecting the trigger",
                    file.display(),
                    pane,
                    harness.binary,
                    timeout.as_millis(),
                    after.as_str(),
                    followup,
                ),
            );
            match followup {
                agent_doc_controller::dispatch::StrandedDraftUnobservedAdmission::SubmittedUnproven => {
                    Ok(Some(RoutedDispatchStartProof::TransportSubmittedOnly))
                }
                agent_doc_controller::dispatch::StrandedDraftUnobservedAdmission::RetryLater => {
                    anyhow::bail!(
                        "pane {pane} composer still holds the unsubmitted {} trigger after Enter; \
                         admission was not observed within {}ms. Retry later — route never \
                         appends a second trigger to a stranded draft.",
                        file.display(),
                        timeout.as_millis()
                    )
                }
            }
        }
    }
}

pub fn dispatch_routed_reopen_with_mode(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    file_path: &str,
    harness: &HarnessConfig,
    options: DirectPaneDispatchOptions,
) -> Result<RoutedDispatchStartProof> {
    let effects = options.effects;
    let _route_submit_guard = agent_doc_controller_io::project_controller::begin_route_submit(
        file,
        pane,
        &harness.binary,
    )?;
    if options.submit_policy == DirectPaneSubmitPolicy::PassThroughSingleSubmit {
        if let Some(proof) =
            guard_composer_before_typing(tmux, file, pane, file_path, harness, effects)?
        {
            return Ok(proof);
        }
        let submit_start = Instant::now();
        let trigger = send_command_once_checked(tmux, pane, file_path, harness)?;
        let proof = repair_pass_through_stranded_draft(tmux, file, pane, harness, &trigger)?;
        let outcome = if proof == RoutedDispatchStartProof::CommandAcceptedOnly {
            "codex_queue_key_accepted"
        } else {
            "single_text_enter_submit"
        };
        let elapsed = submit_start.elapsed();
        log_route_latency(
            file,
            "direct_pane_submit",
            elapsed,
            direct_pane_submit_acceptance_budget(),
            pane,
            harness,
            "pass_through_single_submit",
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_direct_pane_plain_trigger_pass_through file={} pane={} harness={} outcome={} elapsed_ms={}",
                file.display(),
                pane,
                harness.binary,
                outcome,
                elapsed.as_millis(),
            ),
        );
        return Ok(proof);
    }
    // `#strandeddraftresubmit`: a trigger already stranded in the composer must
    // be submitted, never have a second trigger appended to it. Anything else
    // falls through to `send_command_checked`, whose own composer read owns it.
    if let Some(proof) =
        try_pre_dispatch_stranded_draft_submit(tmux, file, pane, file_path, harness, effects)?
    {
        return Ok(proof);
    }
    let tracker =
        build_routed_dispatch_start_tracker(file, file_path, harness, Some(tmux), Some(pane))?;
    let submit_result = send_command_checked(tmux, pane, file_path, harness)?;
    let Some(tracker) = tracker else {
        log_route_latency(
            file,
            "direct_pane_submit",
            submit_result.elapsed,
            direct_pane_submit_acceptance_budget(),
            pane,
            harness,
            direct_pane_submit_outcome(submit_result.status, None),
        );
        return Ok(RoutedDispatchStartProof::CommandAcceptedOnly);
    };
    if !direct_pane_should_await_dispatch_start_proof(DirectPaneDispatchStartProofFacts {
        await_start_proof: options.await_start_proof,
        submit_status: submit_result.status,
    }) {
        log_route_latency(
            file,
            "direct_pane_submit",
            submit_result.elapsed,
            direct_pane_submit_acceptance_budget(),
            pane,
            harness,
            direct_pane_submit_outcome(submit_result.status, None),
        );
        return Ok(RoutedDispatchStartProof::CommandAcceptedOnly);
    }

    // Busy short-circuit (#kjw0 / #jbrunautobug): if the pane is mid-turn the
    // routed trigger is queued behind that active turn and dispatch-start proof
    // cannot arrive within budget — resolve to a queued outcome instead of
    // burning the full proof budget (twice, via late-resubmit) and filing a
    // false accepted_without_dispatch_start_proof bug.
    if let Some(proof) =
        short_circuit_dispatch_start_when_pane_busy(tmux, file, pane, harness, &tracker, effects)?
    {
        log_route_latency(
            file,
            "direct_pane_submit",
            submit_result.elapsed,
            direct_pane_submit_acceptance_budget(),
            pane,
            harness,
            direct_pane_submit_outcome(submit_result.status, Some(proof)),
        );
        return Ok(proof);
    }

    let timeout =
        routed_dispatch_start_timeout_for_binary(Some(harness.binary.as_str()), cfg!(test));
    let proof_start = Instant::now();
    let early_probe_timeout = dispatch_start_early_resubmit_probe_timeout(cfg!(test));
    if let Some(proof) =
        wait_for_routed_dispatch_start(tmux, file, &tracker, harness, early_probe_timeout)?
    {
        log_route_latency(
            file,
            "direct_pane_submit",
            submit_result.elapsed,
            direct_pane_submit_acceptance_budget(),
            pane,
            harness,
            direct_pane_submit_outcome(submit_result.status, Some(proof)),
        );
        log_route_latency(
            file,
            "dispatch_start_proof",
            proof_start.elapsed(),
            timeout,
            pane,
            harness,
            proof.dispatch_stage_label(),
        );
        log_route_submit_observation(RouteSubmitObservationLogFacts {
            file,
            pane,
            harness,
            phase: "dispatch_start_proof",
            observation: RouteSubmitObservation::DispatchStartProven,
            trigger_visible: None,
            elapsed: proof_start.elapsed(),
            capture_len: None,
            capture_hash: None,
            proof: Some(proof),
        });
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{} file={} pane={} harness={} proof={} timeout_secs={}",
                OpsLogEvent::RouteDispatchStartProven,
                file.display(),
                pane,
                harness.binary,
                proof.dispatch_stage_label(),
                timeout.as_secs()
            ),
        );
        return Ok(proof);
    }

    log_route_latency(
        file,
        "direct_pane_submit",
        submit_result.elapsed,
        direct_pane_submit_acceptance_budget(),
        pane,
        harness,
        direct_pane_submit_outcome(submit_result.status, None),
    );
    match submit_result.status {
        CommandDispatchStatus::Accepted => {
            if let Some(proof) = try_late_direct_pane_enter_resubmit_after_unproven_dispatch(
                tmux,
                file,
                pane,
                file_path,
                harness,
                timeout,
                || {
                    wait_for_routed_dispatch_start(
                        tmux,
                        file,
                        &tracker,
                        harness,
                        timeout.saturating_sub(proof_start.elapsed()),
                    )
                },
            )? {
                return Ok(proof);
            }
            if let Some(proof) = wait_for_routed_dispatch_start(
                tmux,
                file,
                &tracker,
                harness,
                timeout.saturating_sub(proof_start.elapsed()),
            )? {
                log_route_latency(
                    file,
                    "dispatch_start_proof",
                    proof_start.elapsed(),
                    timeout,
                    pane,
                    harness,
                    proof.dispatch_stage_label(),
                );
                log_route_submit_observation(RouteSubmitObservationLogFacts {
                    file,
                    pane,
                    harness,
                    phase: "dispatch_start_proof",
                    observation: RouteSubmitObservation::DispatchStartProven,
                    trigger_visible: None,
                    elapsed: proof_start.elapsed(),
                    capture_len: None,
                    capture_hash: None,
                    proof: Some(proof),
                });
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "{} file={} pane={} harness={} proof={} timeout_secs={}",
                        OpsLogEvent::RouteDispatchStartProven,
                        file.display(),
                        pane,
                        harness.binary,
                        proof.dispatch_stage_label(),
                        timeout.as_secs()
                    ),
                );
                return Ok(proof);
            }
            log_route_latency(
                file,
                "dispatch_start_proof",
                proof_start.elapsed(),
                timeout,
                pane,
                harness,
                "unproven_but_accepted",
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{} file={} pane={} harness={} timeout_secs={}",
                    OpsLogEvent::RouteDispatchStartUnprovenButAccepted,
                    file.display(),
                    pane,
                    harness.binary,
                    timeout.as_secs()
                ),
            );
            let diagnostic_path = match agent_doc_tmux_io::capture_pane(tmux, pane) {
                Ok(content) => {
                    let snapshot = preserve_route_pane_snapshot(
                        file,
                        pane,
                        harness,
                        "direct_pane_dispatch_start_unproven",
                        &content,
                    );
                    print_route_pane_snapshot_hint(
                        file,
                        pane,
                        harness,
                        "direct_pane_dispatch_start_unproven",
                        &snapshot,
                    );
                    snapshot.path
                }
                Err(err) => {
                    eprintln!(
                        "[route] warning: failed to capture pane {} after unproven direct dispatch: {}",
                        pane, err
                    );
                    None
                }
            };
            log_route_submit_observation(RouteSubmitObservationLogFacts {
                file,
                pane,
                harness,
                phase: "dispatch_start_proof",
                observation: RouteSubmitObservation::AcceptedWithoutDispatchProof,
                trigger_visible: None,
                elapsed: proof_start.elapsed(),
                capture_len: None,
                capture_hash: None,
                proof: None,
            });
            (effects.file_route_dispatch_bug_report)(RouteDispatchBugReportFacts {
                file,
                pane,
                harness,
                phase: "dispatch_start_proof",
                issue: "accepted_without_dispatch_start_proof",
                result: RouteSubmitObservation::AcceptedWithoutDispatchProof.label(),
                elapsed: proof_start.elapsed(),
                proof: None,
                diagnostic_path: diagnostic_path.as_deref(),
            });
            if options.print_unproven_progress {
                eprintln!(
                    "[route] bare {} reopen for {} was accepted in pane {}, but no routed submission proof appeared after {}s",
                    harness.binary,
                    file.display(),
                    pane,
                    timeout.as_secs()
                );
            }
            Ok(RoutedDispatchStartProof::DispatchStartUnproven)
        }
        CommandDispatchStatus::TimedOut => {
            log_route_latency(
                file,
                "dispatch_start_proof",
                proof_start.elapsed(),
                timeout,
                pane,
                harness,
                "submit_timed_out_without_proof",
            );
            (effects.file_route_dispatch_bug_report)(RouteDispatchBugReportFacts {
                file,
                pane,
                harness,
                phase: "direct_pane_submit_final",
                issue: "prompt_not_submitted",
                result: "submit_timed_out_without_proof",
                elapsed: proof_start.elapsed(),
                proof: None,
                diagnostic_path: submit_result.diagnostic_path.as_deref(),
            });
            anyhow::bail!(
                "routed {} trigger for {} left the bare reopen drafted in pane {} and still showed no routed submission proof after waiting {}s",
                harness.binary,
                file.display(),
                pane,
                timeout.as_secs()
            )
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DirectPaneDispatchOptions {
    pub effects: RouteDispatchEffects,
    pub await_start_proof: bool,
    pub print_unproven_progress: bool,
    pub submit_policy: DirectPaneSubmitPolicy,
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRIGGER: &str = "/agent-doc /workspace/sample-app/tasks/docs.md";

    fn claude_pane(prompt: &str) -> String {
        format!(
            "completed response\n\
             ────────\n\
             {prompt}\n\
             ────────\n\
               Sample 5.1 ctx:16% ~/src/sample-app main user@host\n\
               ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        )
    }

    /// `#plaincapturepassthrough`: after a pass-through submit crossed, the
    /// harness predicts the next prompt in the empty composer. Read through the
    /// ghost-free projection that is no stranded draft to press Enter at; the
    /// same text at normal intensity still is one.
    #[test]
    fn pass_through_reads_a_ghost_trigger_as_clear_and_a_typed_trigger_as_stranded() {
        let grok_composer = |body: &str| {
            format!(
                concat!(
                    "● Done.\n",
                    "╭────────────────────────────────╮\n",
                    "\x1b[38;2;88;88;88m│\x1b[0m \x1b[38;2;122;162;247m❯\x1b[0m {} \x1b[38;2;88;88;88m│\x1b[0m\n",
                    "╰──── Grok 4.7 (high) ───────────╯\n",
                    "Tab/→:accept suggestion  │  Shift+Tab:mode  │  Ctrl+x:shortcuts\n",
                ),
                body
            )
        };
        let codex_composer = |body: &str| format!("• Done.\n\n› {body}\n\n  gpt-5.5 high\n");
        for (name, harness, ghost, typed) in [
            (
                "claude",
                HarnessConfig::claude(),
                claude_pane(&format!("\x1b[39m❯\u{a0}\x1b[2m{TRIGGER}\x1b[0m")),
                claude_pane(&format!("\x1b[39m❯\u{a0}\x1b[39m{TRIGGER}\x1b[0m")),
            ),
            (
                "grok",
                HarnessConfig::grok(),
                grok_composer(&format!("\x1b[3;38;2;88;88;88m{TRIGGER}\x1b[0m")),
                grok_composer(&format!("\x1b[38;2;192;202;245m{TRIGGER}\x1b[0m")),
            ),
            (
                "codex",
                HarnessConfig::codex(),
                codex_composer(&format!("\x1b[2m{TRIGGER}\x1b[0m")),
                codex_composer(TRIGGER),
            ),
        ] {
            let plain = agent_doc_turn_executor_tmux::prompt::strip_ansi(&ghost);
            assert!(
                route_trigger_visible_in_current_draft(&plain, TRIGGER, |line| {
                    harness.is_prompt_line(line)
                }),
                "{name}: the plain capture is what read the ghost as a stranded draft"
            );
            assert_eq!(
                pass_through_draft_and_busy(&ghost, TRIGGER, &harness),
                (false, false),
                "{name}: a ghost of the trigger is an empty composer"
            );
            assert_eq!(
                pass_through_draft_and_busy(&typed, TRIGGER, &harness),
                (true, false),
                "{name}: the typed trigger is still the stranded draft"
            );
        }
    }

    /// `#plaincapturepassthrough`: a busy cue survives the projection, so a
    /// working pane still ends the repair without a keypress.
    #[test]
    fn pass_through_keeps_reading_busy_cues_from_the_projection() {
        let harness = HarnessConfig::claude();
        let captured = format!(
            "\x1b[38;5;174m✻ Thinking…\x1b[0m (esc to interrupt)\n{}",
            claude_pane("\x1b[39m❯\u{a0}\x1b[0m")
        );
        assert_eq!(
            pass_through_draft_and_busy(&captured, TRIGGER, &harness),
            (false, true)
        );
    }

    #[test]
    fn pass_through_codex_queue_key_requires_the_exact_current_typed_draft_and_footer() {
        let harness = HarnessConfig::codex();
        let trigger = "agent-doc /workspace/sample-app/tasks/docs.md";
        let frame = |draft: &str, footer: &str| {
            format!(
                "• Working (2s • esc to interrupt)\n\n› {draft}\n\n{footer}\nGPT-5.5 high · Context 41% used\n"
            )
        };
        let queue_footer = "tab to queue message";
        let exact = frame(trigger, queue_footer);
        assert!(codex_route_draft_can_queue(
            &exact,
            Some(2),
            &harness,
            trigger
        ));
        assert!(!codex_route_draft_can_queue(
            &exact, None, &harness, trigger
        ));
        assert!(!codex_route_draft_can_queue(
            &exact,
            Some(0),
            &harness,
            trigger
        ));
        assert!(!codex_route_draft_can_queue(
            &frame(trigger, "? for shortcuts"),
            Some(2),
            &harness,
            trigger,
        ));
        for draft in [
            format!("\x1b[2m{trigger}\x1b[0m"),
            format!("{trigger} and keep this note"),
            format!("{trigger}\n  and keep this note on the next line"),
            "a different prompt".to_string(),
        ] {
            assert!(!codex_route_draft_can_queue(
                &frame(&draft, queue_footer),
                Some(2),
                &harness,
                trigger,
            ));
        }
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn pass_through_codex_rescues_a_stranded_busy_trigger_with_one_queue_key() {
        let fixture = tempfile::tempdir().unwrap();
        let keys = fixture.path().join("keys");
        let script = fixture.path().join("composer.sh");
        let trigger = "agent-doc /workspace/sample-app/tasks/docs.md";
        std::fs::write(
            &script,
            format!(
                "stty -echo -icanon min 1 time 0\n\
                 printf '\\033[2J\\033[H• Working (2s • esc to interrupt)\\n\\n'\n\
                 printf '› {trigger}'\n\
                 printf '\\0337\\n\\ntab to queue message\\nGPT-5.5 high · Context 41%% used\\n\\0338'\n\
                 dd bs=1 count=1 of='{keys}' 2>/dev/null\n\
                 printf '\\033[2J\\033[H• Working (2s • esc to interrupt)\\n\\nQueued message: {trigger}\\n\\n› \\0337\\nGPT-5.5 high · Context 41%% used\\n\\0338'\n\
                 exec cat >> '{keys}'\n",
                keys = keys.display(),
            ),
        )
        .unwrap();
        let tmux = agent_doc_tmux_io::isolated_test_tmux("route-codex-queued-trigger-submit");
        let pane = tmux.auto_start("codex", fixture.path()).unwrap();
        tmux.send_keys(&pane, &format!("sh '{}'", script.display()))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !tmux
            .capture_pane(&pane, None)
            .unwrap_or_default()
            .contains("tab to queue message")
        {
            assert!(Instant::now() < deadline, "composer never rendered");
            std::thread::sleep(Duration::from_millis(20));
        }
        let file = fixture.path().join("session.md");
        std::fs::write(&file, "# session\n").unwrap();
        let proof = repair_pass_through_stranded_draft(
            &tmux,
            &file,
            &pane,
            &HarnessConfig::codex(),
            trigger,
        )
        .unwrap();
        assert_eq!(proof, RoutedDispatchStartProof::CommandAcceptedOnly);
        assert_eq!(std::fs::read(keys).unwrap(), b"\t");
    }

    /// `#plaincapturepassthrough`: drives the real repair over a real pane. The
    /// pane's program records every key it receives, so a bare Enter pressed at
    /// the ghost cannot go unseen.
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn pass_through_repair_presses_no_key_at_a_real_ghost_but_resubmits_a_typed_trigger() {
        fn run(style: &str, socket: &str) -> usize {
            let dir = tempfile::tempdir().unwrap();
            let keys = dir.path().join("keys");
            let script = dir.path().join("composer.sh");
            std::fs::write(
                &script,
                format!(
                    ": > '{keys}'\n\
                     stty -echo -icanon min 1 time 0\n\
                     printf '\\033[2J\\033[Hcompleted response\\n'\n\
                     printf '\\342\\235\\257 \\033[{style}m{TRIGGER}\\033[0m\\n'\n\
                     printf 'composer-rendered\\n'\n\
                     exec cat > '{keys}'\n",
                    keys = keys.display()
                ),
            )
            .unwrap();
            let iso = agent_doc_tmux_io::isolated_test_tmux(socket);
            let pane = iso.auto_start("claude", dir.path()).unwrap();
            iso.send_keys(&pane, &format!("sh '{}'", script.display()))
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !iso
                .capture_pane(&pane, None)
                .unwrap_or_default()
                .contains("composer-rendered")
            {
                assert!(Instant::now() < deadline, "composer never rendered");
                std::thread::sleep(Duration::from_millis(20));
            }
            let doc = dir.path().join("session.md");
            std::fs::write(&doc, "# session\n").unwrap();
            repair_pass_through_stranded_draft(
                &iso,
                &doc,
                &pane,
                &HarnessConfig::claude(),
                TRIGGER,
            )
            .unwrap();
            std::fs::read(&keys).unwrap().len()
        }

        assert_eq!(
            run("2", "route-test-pass-through-ghost"),
            0,
            "a faint ghost of the trigger must not draw a submit key"
        );
        assert_eq!(
            run("0", "route-test-pass-through-typed"),
            pass_through_stranded_draft_max_enter_resubmits(),
            "a typed trigger is the strand this repair exists to resubmit"
        );
    }

    #[test]
    fn dim_exact_trigger_autosuggestion_is_an_empty_composer() {
        let harness = HarnessConfig::claude();
        let pane = claude_pane(&format!(
            "\x1b[39m❯\u{a0}\x1b[2m/agent-doc\x1b[0m \x1b[2m{}\x1b[0m",
            "/workspace/sample-app/tasks/docs.md"
        ));

        assert_eq!(
            classify_pre_dispatch_stranded_draft_capture(Some(&pane), Some(2), &harness, TRIGGER,),
            PreDispatchStrandedDraftAction::DispatchFresh,
            "faint trigger-shaped ghost text must not absorb repeated bare Enter submits"
        );
    }

    #[test]
    fn real_exact_trigger_draft_is_resubmitted_without_retyping() {
        let harness = HarnessConfig::claude();
        let pane = claude_pane(&format!("❯\u{a0}{TRIGGER}"));

        assert_eq!(
            classify_pre_dispatch_stranded_draft_capture(Some(&pane), Some(2), &harness, TRIGGER,),
            PreDispatchStrandedDraftAction::ResubmitStrandedDraft,
        );
    }

    #[test]
    fn build_anything_draft_queues_run_agent_doc_without_operator_cleanup() {
        let harness = HarnessConfig::claude();
        let pane = claude_pane("❯\u{a0}Build anything");

        assert_eq!(
            classify_pre_dispatch_stranded_draft_capture(Some(&pane), Some(2), &harness, TRIGGER,),
            PreDispatchStrandedDraftAction::DeferForeignDraft,
        );

        let message = foreign_draft_queued_message(
            "%10",
            "Build anything",
            &RouteQueueEnqueueOutcome {
                prompt_text: TRIGGER.to_string(),
                appended: true,
                already_present: false,
                superseded: false,
                component_created: false,
                activated: true,
            },
        );
        assert!(message.contains("preserved it without typing or submitting it"));
        assert!(message.contains(&format!("queued pending dispatch {TRIGGER:?}")));
        assert!(message.contains("ui_outcome=queued_behind_owner"));
        assert!(!message.contains("Submit or clear"));
        assert!(!message.contains("re-run the trigger"));
    }

    /// Other queue work is not a reason to drop the trigger. An enqueue that
    /// actually recorded nothing must not claim the trigger was queued.
    #[test]
    fn foreign_draft_message_does_not_claim_a_queue_the_enqueue_did_not_record() {
        let message = foreign_draft_queued_message(
            "%10",
            "Build anything",
            &RouteQueueEnqueueOutcome {
                prompt_text: TRIGGER.to_string(),
                appended: false,
                already_present: false,
                superseded: false,
                component_created: false,
                activated: false,
            },
        );
        assert!(message.contains("did not record the session trigger"));
        assert!(!message.contains("did not queue the session trigger as work"));
        assert!(!message.contains("queued pending dispatch"));
        assert!(message.contains("ui_outcome=queued_behind_owner"));
        assert!(message.contains("preserved it without typing or submitting it"));
    }

    #[test]
    fn claude_history_recall_is_not_a_foreign_operator_draft() {
        let harness = HarnessConfig::claude();
        let pane = concat!(
            "completed response\n",
            "\x1b[38;5;240m─── History 93/100 ───\x1b[0m\n",
            "\x1b[38;5;153m❯\u{a0}/agent-doc /workspace/sample-app/tasks/other.md\x1b[0m\n",
            "────────\n",
            "  ⏵⏵ auto mode on (shift+tab to cycle)\n",
        );

        let observation = classify_pre_dispatch_stranded_draft_observation(
            Some(pane),
            Some(2),
            &harness,
            TRIGGER,
        );
        assert_eq!(
            observation.action,
            PreDispatchStrandedDraftAction::DispatchFresh,
        );
        assert_eq!(observation.draft_preview, None);
        assert_eq!(
            agent_doc_harness::claude_history_recall_at_cursor(&harness, pane, Some(2)).as_deref(),
            Some("History 93/100")
        );
    }

    /// `#agentpanelghostdraft` (2026-12-06): Run Agent Doc deferred on
    /// `draft_preview="❯ ◯ general-purpose  waiting on 1 shell · …"` while the
    /// composer was empty. The agents panel Claude draws below its composer had
    /// focus, so its selected row carried `❯` and the cursor. That row is not a
    /// draft; the unfocused composer defers without a preview, and the same
    /// pane with the cursor back in the composer dispatches.
    #[test]
    fn a_focused_claude_agents_panel_row_is_not_a_foreign_draft() {
        let harness = HarnessConfig::claude();
        const RULE: &str = "\x1b[38;5;244m────────────────────────────────────────";
        let pane = |selected: bool| {
            [
                "\x1b[38;5;246m✻\x1b[39m \x1b[38;5;246mBrewed for 4m 0s · done 9:01 AM\x1b[39m",
                "",
                RULE,
                "\x1b[39m❯\u{a0}",
                RULE,
                "\x1b[39m  \x1b[35mOpus 5.5\x1b[38;5;246m \x1b[34mctx:13%\x1b[38;5;246m \x1b[33m~/…/src/sample-app\x1b[39m",
                "  \x1b[38;5;211m⏵⏵ bypass permissions on\x1b[38;5;246m · 2 shells · ← 3 agents · ↓ to manage\x1b[39m",
                "",
                "  \x1b[1m● main\x1b[0m",
                if selected {
                    "\x1b[38;5;153m❯\x1b[39m \x1b[38;5;246m◯ general-purpose\x1b[39m  \x1b[38;5;246mwaiting on 1 shell · #445 adversarial review + push · since Friday 12:03 AM\x1b[39m"
                } else {
                    "  \x1b[38;5;246m◯ general-purpose\x1b[39m  \x1b[38;5;246mwaiting on 1 shell · #445 adversarial review + push · since Friday 12:03 AM\x1b[39m"
                },
            ]
            .join("\n")
        };

        let focused = pane(true);
        let observation = classify_pre_dispatch_stranded_draft_observation(
            Some(&focused),
            Some(9),
            &harness,
            TRIGGER,
        );
        assert_eq!(
            observation.action,
            PreDispatchStrandedDraftAction::DeferComposerUnfocused
        );
        assert_eq!(observation.draft_preview, None);

        for (pane, cursor) in [(focused.clone(), 3), (pane(false), 3)] {
            assert_eq!(
                classify_pre_dispatch_stranded_draft_capture(
                    Some(&pane),
                    Some(cursor),
                    &harness,
                    TRIGGER,
                ),
                PreDispatchStrandedDraftAction::DispatchFresh,
            );
        }
    }

    #[test]
    fn claude_context_chip_does_not_block_route_but_following_draft_does() {
        let harness = HarnessConfig::claude();
        let chip = "\x1b[38;5;246m❯\u{a0}\x1b[38;5;74m[⧉ In tasks/docs.md]\x1b[0m";
        let pane = claude_pane(chip);
        assert_eq!(
            classify_pre_dispatch_stranded_draft_capture(Some(&pane), Some(2), &harness, TRIGGER,),
            PreDispatchStrandedDraftAction::DispatchFresh,
        );

        let chip_with_draft = format!("{chip} operator text");
        let pane = claude_pane(&chip_with_draft);
        let observation = classify_pre_dispatch_stranded_draft_observation(
            Some(&pane),
            Some(2),
            &harness,
            TRIGGER,
        );
        assert_eq!(
            observation.action,
            PreDispatchStrandedDraftAction::DeferForeignDraft
        );
        assert_eq!(
            observation.draft_preview.as_deref(),
            Some("❯ operator text")
        );
    }

    /// `#managedipcdraftguard`: a draft refuses under a running turn too, on
    /// every harness that has a composer to read. The trigger that is already
    /// the draft gets its own action, because typing it again would glue the two.
    #[test]
    fn pre_dispatch_refuses_a_draft_under_a_running_turn() {
        const RULE: &str = "────────────────────────────────────────\n";
        for (harness, frame, cursor) in [
            (
                HarnessConfig::claude(),
                format!("✶ Generating… (3s · esc to interrupt)\n{RULE}❯ fix the tests\n{RULE}"),
                Some(2),
            ),
            (
                HarnessConfig::claude(),
                format!(
                    "✶ Generating… (3s · esc to interrupt)\n{RULE}❯ fix the tests\n  and more\n{RULE}"
                ),
                Some(3),
            ),
            (
                HarnessConfig::codex(),
                "• Working (3s • esc to interrupt)\n\n› fix the tests\n\n  my own status line\n"
                    .to_string(),
                Some(2),
            ),
            (
                HarnessConfig::grok(),
                "╭────────────╮\n│ ❯ fix the tests │\n╰──── Grok ───╯\nCtrl+c:cancel\n".to_string(),
                None,
            ),
        ] {
            let action = classify_pre_dispatch_stranded_draft_capture(
                Some(&frame),
                cursor,
                &harness,
                TRIGGER,
            );
            assert_eq!(
                action,
                PreDispatchStrandedDraftAction::DeferForeignDraft,
                "{}: {frame}",
                harness.binary
            );
        }

        let harness = HarnessConfig::codex();
        let frame =
            format!("• Working (3s • esc to interrupt)\n\n› {TRIGGER}\n\n  my own status line\n");
        assert_eq!(
            classify_pre_dispatch_stranded_draft_capture(Some(&frame), Some(2), &harness, TRIGGER),
            PreDispatchStrandedDraftAction::DeferPaneBusy
        );
    }

    #[test]
    fn pre_dispatch_lets_a_running_turn_with_an_empty_composer_through() {
        const RULE: &str = "────────────────────────────────────────\n";
        let frame = format!("✶ Generating… (3s · esc to interrupt)\n{RULE}❯ \n{RULE}");
        assert_eq!(
            classify_pre_dispatch_stranded_draft_capture(
                Some(&frame),
                Some(2),
                &HarnessConfig::claude(),
                TRIGGER
            ),
            PreDispatchStrandedDraftAction::DispatchFresh
        );
    }

    /// `#codexfooterrowcomposer`: a draft ending on a row with no `›` projected
    /// `Absent`, which this guard reads as an empty composer.
    #[test]
    fn pre_dispatch_refuses_to_append_to_a_codex_draft_of_several_rows() {
        let (draft, cursor) =
            crate::startup_ready::codex_composer_fixture::default_status_typed(&[
                "a long operator draft that wrapped",
                "onto a second row",
            ]);
        let observation = classify_pre_dispatch_stranded_draft_observation(
            Some(&draft),
            Some(cursor),
            &HarnessConfig::codex(),
            TRIGGER,
        );
        assert_eq!(
            observation.action,
            PreDispatchStrandedDraftAction::DeferForeignDraft
        );
        assert_eq!(
            observation.draft_preview.as_deref(),
            Some("› a long operator draft that wrapped")
        );
    }
}
