use anyhow::Result;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tmux_router::Tmux;

pub use agent_doc_controller::dispatch::DirectPaneSubmitStatus as CommandDispatchStatus;
use agent_doc_controller::dispatch::{
    AgentAddressedComposerRefusalFacts, DeadHarnessShellDispatchFacts,
    DirectPaneAcceptancePollState, DirectPaneEnterResubmitAttemptFacts,
    DirectPaneExistingDraftSubmitFacts, DirectPaneResubmitProofFacts, DispatchInjectLogFacts,
    RouteLatencyFacts, RouteLatencyStatus, RouteSubmitObservation,
    RouteSubmitObservationFacts as ControllerRouteSubmitObservationFacts, RoutedDispatchStartProof,
    RoutedTriggerPayloadFacts, StartingPaneBlocker, agent_addressed_composer_refusal_message,
    classify_dead_harness_shell_dispatch_block, direct_pane_acceptance_poll_status,
    direct_pane_can_continue_enter_resubmit, direct_pane_can_enter_existing_draft,
    direct_pane_fast_accept_on_processing, direct_pane_max_enter_resubmits,
    direct_pane_resubmit_proof_line, direct_pane_submit_acceptance_budget,
    direct_pane_submit_acceptance_timeout, direct_pane_submit_outcome, dispatch_inject_log_line,
    recent_lines_contain_trigger, route_latency_message, route_latency_status,
    route_submit_issue_message, route_submit_observation_message,
    route_trigger_visible_in_current_draft, routed_trigger_payload_rejection,
};
use agent_doc_controller_io::route_snapshot::RoutePaneSnapshot;
use agent_doc_harness::{
    HarnessConfig, PaneComposerProjection, protected_prompt_draft_preview_at_cursor,
};
use agent_doc_hash::short_content_hash;
use agent_doc_supervisor::lifecycle::recycle_interrupted_resubmit_should_wait;
use agent_doc_tmux::pane_current_command_is_bare_shell;
use agent_doc_turn_executor_tmux::prompt::composer_text_without_ghost_suggestions;

/// Poll cadence for the direct-pane submit-acceptance check.
pub const DIRECT_PANE_SUBMIT_ACCEPTANCE_POLL_INTERVAL: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandDispatchResult {
    pub status: CommandDispatchStatus,
    pub elapsed: Duration,
    pub diagnostic_path: Option<PathBuf>,
}

/// Outcome of one direct-pane submit-acceptance poll window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectPaneAcceptance {
    pub status: CommandDispatchStatus,
    pub elapsed: Duration,
    /// True only when pane evidence proved that this submission crossed the
    /// composer boundary: the trigger was observed and then consumed, or the
    /// harness exposed an active-turn busy cue. A stable empty composer alone
    /// remains transport acceptance, not end-to-end submission proof.
    pub dispatch_observed: bool,
    /// Whether the trigger text was still visible in the pane when the window
    /// closed (only meaningful when `status == TimedOut`).
    pub trigger_visible: bool,
    pub diagnostic_path: Option<PathBuf>,
}

impl DirectPaneAcceptance {
    /// End-to-end submission proof is deliberately stronger than transport
    /// acceptance: stable-empty without a consumed draft or busy cue is not
    /// enough to authorize another route attempt.
    pub fn end_to_end_submitted(&self) -> bool {
        self.status == CommandDispatchStatus::Accepted && self.dispatch_observed
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RouteSubmitObservationLogFacts<'a> {
    pub file: &'a Path,
    pub pane: &'a str,
    pub harness: &'a HarnessConfig,
    pub phase: &'a str,
    pub observation: RouteSubmitObservation,
    pub trigger_visible: Option<bool>,
    pub elapsed: Duration,
    pub capture_len: Option<usize>,
    pub capture_hash: Option<&'a str>,
    pub proof: Option<RoutedDispatchStartProof>,
}

/// `#rdypoll` (§D / img_52): process-global count of real trigger injections
/// into a harness composer for this `agent-doc route` invocation.
static DISPATCH_INJECT_ATTEMPTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

thread_local! {
    /// `#sendoncepollcounter`: entries into [`poll_direct_pane_acceptance`] on
    /// this thread. A process-global counter races when parallel tests poll.
    static DIRECT_PANE_ACCEPTANCE_POLL_ENTRIES: Cell<u64> = const { Cell::new(0) };
}

/// How many times this thread has entered the direct-pane acceptance poll.
///
/// `#sendoncepollcounter`: a test snapshots this instead of bounding wall
/// time. The single-submit path must not enter the poll window at all.
pub fn direct_pane_acceptance_poll_count() -> u64 {
    DIRECT_PANE_ACCEPTANCE_POLL_ENTRIES.with(Cell::get)
}

fn record_direct_pane_acceptance_poll_entry() {
    DIRECT_PANE_ACCEPTANCE_POLL_ENTRIES.with(|entries| {
        entries.set(entries.get().saturating_add(1));
    });
}

pub fn editor_route_attempt_id() -> Option<String> {
    agent_doc_controller_io::route_snapshot::editor_route_attempt_id()
}

pub fn preserve_route_pane_snapshot(
    file: &Path,
    pane: &str,
    harness: &HarnessConfig,
    phase: &str,
    content: &str,
) -> RoutePaneSnapshot {
    let outcome = agent_doc_controller_io::route_snapshot::preserve_route_pane_snapshot(
        file,
        pane,
        &harness.binary,
        phase,
        content,
        agent_doc_ops_log_io::log_op,
    );
    if let Some(err) = outcome.warning.as_deref() {
        eprintln!(
            "[route] warning: failed to preserve pane snapshot for {} phase {}: {}",
            file.display(),
            phase,
            err
        );
    }
    outcome.snapshot
}

pub fn print_route_pane_snapshot_hint(
    file: &Path,
    pane: &str,
    harness: &HarnessConfig,
    phase: &str,
    snapshot: &RoutePaneSnapshot,
) {
    let message = agent_doc_controller_io::route_snapshot::route_pane_snapshot_hint(
        file,
        pane,
        &harness.binary,
        phase,
        snapshot,
    );
    eprintln!("{message}");
}

pub fn log_route_submit_observation(facts: RouteSubmitObservationLogFacts<'_>) {
    let file_display = facts.file.display().to_string();
    let editor_attempt_id = editor_route_attempt_id();
    let controller_facts = ControllerRouteSubmitObservationFacts {
        file_display: &file_display,
        pane: facts.pane,
        harness_binary: &facts.harness.binary,
        phase: facts.phase,
        observation: facts.observation,
        trigger_visible: facts.trigger_visible,
        elapsed_ms: facts.elapsed.as_millis(),
        capture_len: facts.capture_len,
        capture_hash: facts.capture_hash,
        proof: facts.proof,
        editor_attempt_id: editor_attempt_id.as_deref(),
    };
    agent_doc_ops_log_io::log_op(
        facts.file,
        &route_submit_observation_message(controller_facts),
    );
    if let Some(issue) = route_submit_issue_message(controller_facts) {
        agent_doc_ops_log_io::log_op(facts.file, &issue);
    }
}

pub fn log_route_latency(
    file: &Path,
    phase: &str,
    elapsed: Duration,
    budget: Duration,
    pane: &str,
    harness: &HarnessConfig,
    outcome: &str,
) {
    let editor_attempt_id = editor_route_attempt_id();
    let elapsed_ms = elapsed.as_millis();
    let budget_ms = budget.as_millis();
    let message = route_latency_message(RouteLatencyFacts {
        phase,
        elapsed_ms,
        budget_ms,
        pane,
        harness_binary: &harness.binary,
        outcome,
        editor_attempt_id: editor_attempt_id.as_deref(),
    });
    agent_doc_ops_log_io::log_op(file, &message);
    if route_latency_status(elapsed_ms, budget_ms) == RouteLatencyStatus::OverBudget {
        eprintln!(
            "[route] latency budget exceeded: phase {} took {}ms (budget {}ms, pane={}, harness={}, outcome={})",
            phase,
            elapsed.as_millis(),
            budget.as_millis(),
            pane,
            harness.binary,
            outcome
        );
    }
}

/// Record one real trigger injection and emit the `dispatch_inject attempt=N`
/// marker.
pub fn log_dispatch_inject(file: &Path, pane: &str, harness: &HarnessConfig, transport: &str) {
    let attempt = DISPATCH_INJECT_ATTEMPTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    let file_display = file.display().to_string();
    agent_doc_ops_log_io::log_op(
        file,
        &dispatch_inject_log_line(DispatchInjectLogFacts {
            file_display: &file_display,
            pane,
            harness_binary: &harness.binary,
            transport,
            attempt,
        }),
    );
}

/// Poll the pane capture until the trigger text is consumed or the acceptance
/// window expires. Pure detection: it never sends input.
pub fn poll_direct_pane_acceptance(
    tmux: &Tmux,
    pane: &str,
    file: &Path,
    harness: &HarnessConfig,
    trigger: &str,
    phase: &str,
) -> DirectPaneAcceptance {
    record_direct_pane_acceptance_poll_entry();
    let start = std::time::Instant::now();
    let timeout = direct_pane_submit_acceptance_timeout();
    let poll_interval = DIRECT_PANE_SUBMIT_ACCEPTANCE_POLL_INTERVAL;
    let mut last_capture: Option<(bool, usize, String, String)> = None;
    let mut poll_state = DirectPaneAcceptancePollState::default();
    let mut capture_failed = false;
    while start.elapsed() < timeout {
        match agent_doc_tmux_io::capture_pane_with_ansi(tmux, pane) {
            Ok(captured) => {
                // `#plaincaptureghost`: a ghost suggestion repeating the trigger
                // after Enter is not the trigger still sitting in the input.
                let content = composer_text_without_ghost_suggestions(&captured);
                let elapsed = start.elapsed();
                let cmd_still_in_input = recent_lines_contain_trigger(&content, trigger);
                let capture_hash = short_content_hash(&content);
                let capture_len = content.len();
                last_capture = Some((cmd_still_in_input, capture_len, capture_hash, content));

                if direct_pane_acceptance_poll_status(&mut poll_state, elapsed, cmd_still_in_input)
                    .is_some()
                {
                    let dispatch_observed = poll_state.saw_trigger_visible();
                    let capture_hash = last_capture.as_ref().map(|(_, _, hash, _)| hash.as_str());
                    log_route_submit_observation(RouteSubmitObservationLogFacts {
                        file,
                        pane,
                        harness,
                        phase,
                        observation: RouteSubmitObservation::Accepted,
                        trigger_visible: Some(false),
                        elapsed,
                        capture_len: Some(capture_len),
                        capture_hash,
                        proof: None,
                    });
                    return DirectPaneAcceptance {
                        status: CommandDispatchStatus::Accepted,
                        elapsed,
                        dispatch_observed,
                        trigger_visible: false,
                        diagnostic_path: None,
                    };
                }

                let pane_busy = last_capture
                    .as_ref()
                    .map(|(_, _, _, content)| harness.has_busy_cue(content))
                    .unwrap_or(false);
                if direct_pane_fast_accept_on_processing(
                    cmd_still_in_input,
                    poll_state.saw_trigger_visible(),
                    pane_busy,
                ) {
                    let capture_hash = last_capture.as_ref().map(|(_, _, hash, _)| hash.as_str());
                    log_route_submit_observation(RouteSubmitObservationLogFacts {
                        file,
                        pane,
                        harness,
                        phase,
                        observation: RouteSubmitObservation::Accepted,
                        trigger_visible: Some(false),
                        elapsed,
                        capture_len: Some(capture_len),
                        capture_hash,
                        proof: None,
                    });
                    return DirectPaneAcceptance {
                        status: CommandDispatchStatus::Accepted,
                        elapsed,
                        dispatch_observed: true,
                        trigger_visible: false,
                        diagnostic_path: None,
                    };
                }
            }
            Err(_) => {
                capture_failed = true;
            }
        }
        std::thread::sleep(poll_interval);
    }
    let elapsed = start.elapsed();
    let trigger_visible = last_capture
        .as_ref()
        .map(|(visible, _, _, _)| *visible)
        .unwrap_or(false);
    let mut diagnostic_path = None;
    if let Some((visible, capture_len, capture_hash, content)) = last_capture.as_ref() {
        if *visible {
            diagnostic_path =
                preserve_route_pane_snapshot(file, pane, harness, phase, content).path;
        }
        log_route_submit_observation(RouteSubmitObservationLogFacts {
            file,
            pane,
            harness,
            phase,
            observation: if *visible {
                RouteSubmitObservation::TriggerStillVisible
            } else {
                RouteSubmitObservation::Accepted
            },
            trigger_visible: Some(*visible),
            elapsed,
            capture_len: Some(*capture_len),
            capture_hash: Some(capture_hash.as_str()),
            proof: None,
        });
    } else if capture_failed {
        log_route_submit_observation(RouteSubmitObservationLogFacts {
            file,
            pane,
            harness,
            phase,
            observation: RouteSubmitObservation::CaptureFailed,
            trigger_visible: None,
            elapsed,
            capture_len: None,
            capture_hash: None,
            proof: None,
        });
    }
    DirectPaneAcceptance {
        status: CommandDispatchStatus::TimedOut,
        elapsed,
        dispatch_observed: false,
        trigger_visible,
        diagnostic_path,
    }
}

pub fn send_direct_pane_enter_resubmit(
    tmux: &Tmux,
    pane: &str,
    file: &Path,
    harness: &HarnessConfig,
    trigger: &str,
    phase: &str,
    attempt: usize,
) -> DirectPaneAcceptance {
    let submit_key = agent_doc_tmux_commands::tmux_submit_key_for_harness(&harness.binary);
    agent_doc_tmux_io::input_diag::log_text_submit(
        agent_doc_tmux_io::input_diag::InputDiagSink::new(Some(file), agent_doc_ops_log_io::log_op),
        "route.direct_pane_resubmit",
        &format!("pane:{pane}"),
        "",
        Some(&harness.binary),
        "routed_resubmit_submit_key",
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
            "[route] warning: {} resubmit {} failed for pane {}: {}",
            harness.binary, submit_key, pane, e
        );
    }
    let second = poll_direct_pane_acceptance(tmux, pane, file, harness, trigger, phase);
    let file_display = file.display().to_string();
    let editor_attempt_id = editor_route_attempt_id();
    agent_doc_ops_log_io::log_op(
        file,
        &direct_pane_resubmit_proof_line(DirectPaneResubmitProofFacts {
            file_display: &file_display,
            pane,
            harness_binary: &harness.binary,
            submit_key,
            status: second.status,
            elapsed_ms: second.elapsed.as_millis(),
            attempt,
            editor_attempt_id: editor_attempt_id.as_deref(),
        }),
    );
    second
}

pub fn send_direct_pane_enter_resubmit_until_stable(
    tmux: &Tmux,
    pane: &str,
    file: &Path,
    harness: &HarnessConfig,
    trigger: &str,
    phase: &str,
    initial: DirectPaneAcceptance,
) -> DirectPaneAcceptance {
    let mut status = initial.status;
    let mut trigger_visible = initial.trigger_visible;
    let mut elapsed = initial.elapsed;
    let mut dispatch_observed = initial.dispatch_observed;
    let mut diagnostic_path = initial.diagnostic_path;
    let mut attempts_sent = 0usize;
    let profile_allows_pending_draft_enter_resubmit =
        agent_doc_tmux_commands::tmux_submit_profile_for_harness(&harness.binary)
            .pending_draft_enter_resubmit();
    let max_attempts = direct_pane_max_enter_resubmits();

    while direct_pane_can_continue_enter_resubmit(DirectPaneEnterResubmitAttemptFacts {
        profile_allows_pending_draft_enter_resubmit,
        status,
        trigger_visible,
        attempts_sent,
        max_attempts,
    }) {
        attempts_sent += 1;
        let retry = send_direct_pane_enter_resubmit(
            tmux,
            pane,
            file,
            harness,
            trigger,
            phase,
            attempts_sent,
        );
        elapsed += retry.elapsed;
        dispatch_observed |= retry.dispatch_observed;
        status = retry.status;
        trigger_visible = retry.trigger_visible;
        if retry.diagnostic_path.is_some() {
            diagnostic_path = retry.diagnostic_path;
        }
    }

    DirectPaneAcceptance {
        status,
        elapsed,
        dispatch_observed,
        trigger_visible,
        diagnostic_path,
    }
}

/// Returns the shell command name when route must fail closed instead of
/// dispatching into a dead harness shell.
pub fn dead_harness_shell_dispatch_block(
    tmux: &Tmux,
    pane: &str,
    harness: &HarnessConfig,
) -> Option<String> {
    let bare_shell_command = agent_doc_tmux_io::target_current_command(tmux, pane)
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .filter(|cmd| pane_current_command_is_bare_shell(cmd))?;
    // `#runfrontendcrashed`: with a bare shell in the foreground, a lone `❯`
    // is the shell's own (Powerlevel10k/starship) prompt as often as it is an
    // empty composer — demand harness-specific evidence.
    let pane_shows_harness_prompt = agent_doc_tmux_io::capture_pane_with_ansi(tmux, pane)
        .ok()
        .map(|captured| composer_text_without_ghost_suggestions(&captured))
        .is_some_and(|content| harness.prompt_proves_harness_over_shell(&content));
    classify_dead_harness_shell_dispatch_block(DeadHarnessShellDispatchFacts {
        pane_shows_harness_prompt,
        bare_shell_command: Some(bare_shell_command),
    })
}

/// What the composer held when a path read it immediately before typing.
pub(crate) struct ComposerBeforeTyping {
    /// This trigger is already the current draft.
    pub trigger_visible: bool,
    pub diagnostic_path: Option<PathBuf>,
}

/// The last composer read before text is typed. Refuses a composer that text
/// must not land in, and returns `None` when the pane could not be read.
pub(crate) fn read_composer_before_typing(
    tmux: &Tmux,
    pane: &str,
    file: &Path,
    file_path: &str,
    harness: &HarnessConfig,
) -> Result<Option<ComposerBeforeTyping>> {
    let trigger = harness.trigger_command(file_path);
    // `#plaincaptureghost`: no plain-capture fallback — a plain capture cannot
    // tell a ghost suggestion from a typed draft, and a failed ANSI capture is
    // the same unreachable tmux a plain retry would hit.
    let captured = match agent_doc_tmux_io::capture_pane_with_ansi(tmux, pane) {
        Ok(captured) => captured,
        Err(e) => {
            eprintln!(
                "[route] warning: failed to capture pane {} before direct submit: {}",
                pane, e
            );
            return Ok(None);
        }
    };
    let cursor_y = agent_doc_tmux_io::pane_cursor_y(tmux, pane);
    if let PaneComposerProjection::AgentAddressed { target } =
        agent_doc_harness::project_pane_composer_at_cursor(&captured, harness, cursor_y)
    {
        let outcome_fields = agent_doc_flow::outcome::blocked_with_exact_unblocker_fields(
            StartingPaneBlocker::AgentAddressed.unblocker(),
        );
        anyhow::bail!(agent_addressed_composer_refusal_message(
            AgentAddressedComposerRefusalFacts {
                harness_binary: &harness.binary,
                pane,
                file_display: &file.display().to_string(),
                target: &target,
                outcome_fields: &outcome_fields,
            },
        ));
    }
    // `#agentpanelghostdraft`: with the cursor below Claude's bottom rule, the
    // agents panel (or another surface) has focus and receives the keys.
    if agent_doc_harness::claude_composer_unfocused_at_cursor(harness, &captured, cursor_y) {
        anyhow::bail!(
            "pane {pane} composer does not have focus ({}); nothing was typed for {}. \
             Retry once focus is back on the composer.",
            agent_doc_harness::CLAUDE_COMPOSER_UNFOCUSED_REASON,
            file.display(),
        );
    }
    // Keep SGR attributes for protected-input classification: Codex uses
    // DIM to distinguish generated composer suggestions from operator
    // drafts. Diagnostics and trigger matching use the ghost-free plain
    // projection (`#plaincaptureghost`).
    let content = composer_text_without_ghost_suggestions(&captured);
    let trigger_visible = route_trigger_visible_in_current_draft(&content, &trigger, |line| {
        harness.is_prompt_line(line)
    });
    if trigger_visible {
        let diagnostic_path = preserve_route_pane_snapshot(
            file,
            pane,
            harness,
            "direct_pane_existing_draft_visible",
            &content,
        )
        .path;
        return Ok(Some(ComposerBeforeTyping {
            trigger_visible,
            diagnostic_path,
        }));
    }
    let Some(reason) = harness.protected_prompt_input_reason_at_cursor(&captured, cursor_y) else {
        return Ok(Some(ComposerBeforeTyping {
            trigger_visible,
            diagnostic_path: None,
        }));
    };
    let diagnostic_path = preserve_route_pane_snapshot(
        file,
        pane,
        harness,
        "direct_pane_protected_prompt_input",
        &content,
    )
    .path;
    let draft_preview_field =
        protected_prompt_draft_preview_at_cursor(harness, &captured, cursor_y)
            .map(|preview| format!(" draft_preview={preview:?}"))
            .unwrap_or_default();
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_dispatch_direct_pane_blocked file={} pane={} harness={} protected_input={}{}",
            file.display(),
            pane,
            harness.binary,
            reason,
            draft_preview_field,
        ),
    );
    let diagnostic = diagnostic_path
        .as_ref()
        .map(|path| format!(" snapshot_path={}", path.display()))
        .unwrap_or_default();
    anyhow::bail!(
        "route refusing to dispatch {} into pane {} for {} because the composer contains protected prompt input ({}){}; clear or submit that draft, then rerun agent-doc route{}",
        trigger,
        pane,
        file.display(),
        reason,
        draft_preview_field,
        diagnostic,
    );
}

pub fn send_command_unchecked(
    tmux: &Tmux,
    pane: &str,
    file_path: &str,
    harness: &HarnessConfig,
) -> Result<CommandDispatchResult> {
    let file = Path::new(file_path);
    if let Some(shell) = dead_harness_shell_dispatch_block(tmux, pane, harness) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_dispatch_into_dead_shell_blocked file={} pane={} harness={} pane_current_command={} reason=harness_exited_to_bare_shell",
                file.display(),
                pane,
                harness.binary,
                shell
            ),
        );
        anyhow::bail!(
            "route refusing to dispatch {} into pane {}: harness '{}' is not running (pane is a bare '{}' shell). The harness crashed/exited — claim/restart the harness before routing.",
            harness.trigger_command(file_path),
            pane,
            harness.binary,
            shell
        );
    }
    let trigger = harness.trigger_command(file_path);
    let payload = trigger.to_string();
    if let Some(rejection) = routed_trigger_payload_rejection(RoutedTriggerPayloadFacts {
        harness_binary: &harness.binary,
        trigger: &trigger,
        payload: &payload,
    }) {
        anyhow::bail!("{rejection}");
    }
    let composer = read_composer_before_typing(tmux, pane, file, file_path, harness)?;
    let existing_draft_visible = composer.as_ref().is_some_and(|read| read.trigger_visible);
    let existing_draft_diagnostic_path = composer.and_then(|read| read.diagnostic_path);
    if direct_pane_can_enter_existing_draft(DirectPaneExistingDraftSubmitFacts {
        profile_allows_pending_draft_enter_resubmit:
            agent_doc_tmux_commands::tmux_submit_profile_for_harness(&harness.binary)
                .pending_draft_enter_resubmit(),
        trigger_visible: existing_draft_visible,
    }) {
        let first = send_direct_pane_enter_resubmit_until_stable(
            tmux,
            pane,
            file,
            harness,
            &trigger,
            "direct_pane_existing_draft_acceptance",
            DirectPaneAcceptance {
                status: CommandDispatchStatus::TimedOut,
                elapsed: Duration::ZERO,
                dispatch_observed: false,
                trigger_visible: true,
                diagnostic_path: existing_draft_diagnostic_path,
            },
        );
        return Ok(CommandDispatchResult {
            status: first.status,
            elapsed: first.elapsed,
            diagnostic_path: first.diagnostic_path,
        });
    }

    let trigger = send_command_once_unchecked(tmux, pane, file_path, harness)?;
    let mut acceptance = poll_direct_pane_acceptance(
        tmux,
        pane,
        file,
        harness,
        &trigger,
        "direct_pane_acceptance",
    );

    if acceptance.status != CommandDispatchStatus::Accepted
        && recycle_interrupted_resubmit_should_wait(
            true,
            agent_doc_controller_io::project_controller::supervisor_recycle_pending_for_file(
                std::path::Path::new(file_path),
            ),
        )
    {
        let settled =
            agent_doc_controller_io::project_controller::wait_for_supervisor_recycle_settle_for_file(
                std::path::Path::new(file_path),
            )
            .is_ok();
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_dispatch_submit_recycle_settle file={} pane={} harness={} settled={} action=submit_once_after_settle",
                file.display(),
                pane,
                harness.binary,
                settled
            ),
        );
        acceptance = poll_direct_pane_acceptance(
            tmux,
            pane,
            file,
            harness,
            &trigger,
            "direct_pane_post_recycle_acceptance",
        );
    }

    // The full trigger has crossed the tmux transport exactly once. If a fast
    // harness consumes it between captures, absence is ambiguous and the outer
    // dispatch-start proof owns the decision. Only an exact visible draft may
    // receive bounded bare-Enter recovery below.
    if acceptance.status == CommandDispatchStatus::Accepted {
        return Ok(CommandDispatchResult {
            status: acceptance.status,
            elapsed: acceptance.elapsed,
            diagnostic_path: acceptance.diagnostic_path,
        });
    }

    let second = send_direct_pane_enter_resubmit_until_stable(
        tmux,
        pane,
        file,
        harness,
        &trigger,
        "direct_pane_resubmit_acceptance",
        acceptance,
    );

    Ok(CommandDispatchResult {
        status: second.status,
        elapsed: second.elapsed,
        diagnostic_path: second.diagnostic_path,
    })
}

pub fn send_command_once_unchecked(
    tmux: &Tmux,
    pane: &str,
    file_path: &str,
    harness: &HarnessConfig,
) -> Result<String> {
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
    let flash_msg = format!("⏳ {}", harness.trigger_command(&short_name));
    if let Err(e) = agent_doc_tmux_io::show_message(tmux, pane, "2000", &flash_msg) {
        eprintln!("[route] warning: display-message failed: {}", e);
    }

    let transform = agent_doc_tmux_commands::tmux_submit_transform_for_harness(&harness.binary);
    let submit_key = agent_doc_tmux_commands::tmux_submit_key_for_harness(&harness.binary);
    agent_doc_tmux_io::input_diag::log_text_submit(
        agent_doc_tmux_io::input_diag::InputDiagSink::new(
            Some(Path::new(file_path)),
            agent_doc_ops_log_io::log_op,
        ),
        "route.direct_pane_submit",
        &format!("pane:{pane}"),
        &payload,
        Some(&harness.binary),
        transform,
        submit_key,
    );
    log_dispatch_inject(Path::new(file_path), pane, harness, "direct_pane");
    agent_doc_tmux_io::send_submitted_text_for_harness_logged(
        tmux,
        pane,
        &payload,
        &harness.binary,
        agent_doc_tmux_io::input_diag::InputDiagSink::new(None, agent_doc_ops_log_io::log_op),
        "sessions.send_submitted_text_for_harness",
    )?;
    crate::route_focus::focus_route_pane(tmux, Path::new(file_path), pane, "direct_pane_submit");
    eprintln!("[route] Sent {} → pane {}", trigger, pane);
    Ok(trigger)
}

pub fn try_late_direct_pane_enter_resubmit_after_unproven_dispatch(
    tmux: &Tmux,
    file: &Path,
    pane: &str,
    file_path: &str,
    harness: &HarnessConfig,
    timeout: Duration,
    mut wait_for_dispatch_start: impl FnMut() -> Result<Option<RoutedDispatchStartProof>>,
) -> Result<Option<RoutedDispatchStartProof>> {
    let trigger = harness.trigger_command(file_path);
    if let Some(shell) = agent_doc_tmux_io::target_current_command(tmux, pane)
        .map(|command| command.trim().to_string())
        .filter(|command| pane_current_command_is_bare_shell(command))
    {
        if let Ok(captured) = agent_doc_tmux_io::capture_pane_with_ansi(tmux, pane) {
            preserve_route_pane_snapshot(
                file,
                pane,
                harness,
                "dispatch_start_unproven_late_resubmit_refused_bare_shell",
                &agent_doc_turn_executor_tmux::prompt::strip_ansi(&captured),
            );
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "route_submit_late_resubmit_refused file={} pane={} harness={} pane_current_command={} reason=harness_exited_to_bare_shell",
                file.display(),
                pane,
                harness.binary,
                shell,
            ),
        );
        return Ok(None);
    }
    let visible = match agent_doc_tmux_io::capture_pane_with_ansi(tmux, pane) {
        Ok(captured) => {
            // `#plaincaptureghost`: a ghost suggestion of the trigger is not a
            // late draft; Enter on it would submit the suggestion.
            let content = composer_text_without_ghost_suggestions(&captured);
            let visible = route_trigger_visible_in_current_draft(&content, &trigger, |line| {
                harness.is_prompt_line(line)
            });
            let harness_surface_visible = late_resubmit_harness_surface_visible(&content, harness);
            if visible {
                preserve_route_pane_snapshot(
                    file,
                    pane,
                    harness,
                    "dispatch_start_unproven_late_draft_visible",
                    &content,
                );
            }
            if visible && !harness_surface_visible {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "route_submit_late_resubmit_refused file={} pane={} harness={} reason=harness_surface_not_visible",
                        file.display(),
                        pane,
                        harness.binary,
                    ),
                );
                false
            } else {
                visible
            }
        }
        Err(err) => {
            eprintln!(
                "[route] warning: failed to capture pane {} before late direct-submit retry: {}",
                pane, err
            );
            false
        }
    };
    if !direct_pane_can_enter_existing_draft(DirectPaneExistingDraftSubmitFacts {
        profile_allows_pending_draft_enter_resubmit:
            agent_doc_tmux_commands::tmux_submit_profile_for_harness(&harness.binary)
                .pending_draft_enter_resubmit(),
        trigger_visible: visible,
    }) {
        return Ok(None);
    }

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "route_submit_late_resubmit file={} pane={} harness={} cause=dispatch_start_unproven_prompt_visible",
            file.display(),
            pane,
            harness.binary,
        ),
    );
    let retry = send_direct_pane_enter_resubmit(
        tmux,
        pane,
        file,
        harness,
        &trigger,
        "dispatch_start_unproven_late_draft_acceptance",
        1,
    );
    let proof_start = Instant::now();
    if let Some(proof) = wait_for_dispatch_start()? {
        log_route_latency(
            file,
            "direct_pane_late_resubmit",
            retry.elapsed,
            direct_pane_submit_acceptance_budget(),
            pane,
            harness,
            direct_pane_submit_outcome(retry.status, Some(proof)),
        );
        log_route_latency(
            file,
            "dispatch_start_proof_after_late_resubmit",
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
            phase: "dispatch_start_proof_after_late_resubmit",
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
                "route_dispatch_start_late_resubmit_proven file={} pane={} harness={} dispatch_stage={} timeout_secs={} retry=late_enter",
                file.display(),
                pane,
                harness.binary,
                proof.dispatch_stage_label(),
                timeout.as_secs()
            ),
        );
        return Ok(Some(proof));
    }

    log_route_latency(
        file,
        "direct_pane_late_resubmit",
        retry.elapsed,
        direct_pane_submit_acceptance_budget(),
        pane,
        harness,
        direct_pane_submit_outcome(retry.status, None),
    );
    log_route_latency(
        file,
        "dispatch_start_proof_after_late_resubmit",
        proof_start.elapsed(),
        timeout,
        pane,
        harness,
        "late_resubmit_unproven",
    );
    Ok(None)
}

fn late_resubmit_harness_surface_visible(content: &str, harness: &HarnessConfig) -> bool {
    let recent: Vec<&str> = content
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(12)
        .collect();
    harness.has_busy_cue(content)
        || harness.output_prompt_visible(content)
        || recent.iter().any(|line| harness.is_idle_status_line(line))
        || (harness.binary == "codex"
            && recent.iter().any(|line| {
                let line = line.trim();
                line.starts_with("gpt-") && line.contains('·')
            }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#plaincaptureghost`: after Enter, Grok predicts the next prompt as an
    /// italic grey ghost, often the trigger itself. Read from the ANSI capture
    /// through the ghost-free projection, it is neither the trigger still in
    /// the input (acceptance poll) nor a late draft to Enter-resubmit; the same
    /// text typed at normal intensity still is both.
    #[test]
    fn grok_grey_suggestion_is_not_a_late_draft_but_typed_trigger_is() {
        let harness = HarnessConfig::grok();
        let trigger = "agent-doc tasks/sample.md";
        let composer = |body: &str| {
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
        let ghost = composer(&format!("\x1b[3;38;2;88;88;88m{trigger}\x1b[0m"));
        let typed = composer(&format!("\x1b[38;2;192;202;245m{trigger}\x1b[0m"));

        let ghost_text = composer_text_without_ghost_suggestions(&ghost);
        assert!(!recent_lines_contain_trigger(&ghost_text, trigger));
        assert!(!route_trigger_visible_in_current_draft(
            &ghost_text,
            trigger,
            |line| harness.is_prompt_line(line)
        ));
        assert!(
            late_resubmit_harness_surface_visible(&ghost_text, &harness),
            "masking the ghost keeps the Grok composer frame visible"
        );
        let plain = agent_doc_turn_executor_tmux::prompt::strip_ansi(&ghost);
        assert!(
            recent_lines_contain_trigger(&plain, trigger),
            "the plain capture is what made the ghost read as the trigger"
        );

        let typed_text = composer_text_without_ghost_suggestions(&typed);
        assert!(recent_lines_contain_trigger(&typed_text, trigger));
        assert!(route_trigger_visible_in_current_draft(
            &typed_text,
            trigger,
            |line| harness.is_prompt_line(line)
        ));
    }

    #[test]
    fn supervisor_acceptance_requires_composer_or_active_turn_observation() {
        let stable_empty = DirectPaneAcceptance {
            status: CommandDispatchStatus::Accepted,
            elapsed: Duration::from_millis(900),
            dispatch_observed: false,
            trigger_visible: false,
            diagnostic_path: None,
        };
        assert!(!stable_empty.end_to_end_submitted());

        let consumed = DirectPaneAcceptance {
            dispatch_observed: true,
            ..stable_empty
        };
        assert!(consumed.end_to_end_submitted());
    }

    #[test]
    fn route_pane_snapshot_preserves_redacted_terminal_capture() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let file = tmp.path().join("session.md");
        std::fs::write(&file, "session").unwrap();
        let content = "\
› agent-doc tasks/agent-doc/agent-doc-bugs2.md
OPENAI_API_KEY=sk-proj-aaaaaaaaaaaaaaaaaaaaaaaa
";

        let snapshot = preserve_route_pane_snapshot(
            &file,
            "%7",
            &HarnessConfig::codex(),
            "direct_pane_acceptance",
            content,
        );

        let path = snapshot.path.expect("snapshot path should be preserved");
        assert!(path.starts_with(tmp.path().join(".agent-doc/logs/route-submit")));
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("OPENAI_API_KEY=[REDACTED]"),
            "snapshot should redact named API keys: {saved}"
        );
        assert!(
            !saved.contains("sk-proj-aaaaaaaa"),
            "raw token must not be preserved in snapshot: {saved}"
        );

        let ops = std::fs::read_to_string(tmp.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops.contains("route_pane_snapshot"), "{ops}");
        assert!(ops.contains("phase=direct_pane_acceptance"), "{ops}");
        assert!(ops.contains("capture_hash="), "{ops}");
        assert!(ops.contains("snapshot_path="), "{ops}");
    }

    #[test]
    fn late_resubmit_requires_current_codex_surface() {
        let harness = HarnessConfig::codex();
        let tui = "\
› agent-doc /tmp/session.md

  gpt-5.6-sol xhigh · ~/work · Context 42% used
";
        assert!(late_resubmit_harness_surface_visible(tui, &harness));

        let exited_shell = "\
To continue this session, run codex resume --last
brian@host repo% agent-doc /tmp/session.md
Error: bare agent-doc must run from a supported harness
brian@host repo%
";
        assert!(!late_resubmit_harness_surface_visible(
            exited_shell,
            &harness
        ));
    }

    #[test]
    fn codex_dim_suggestion_is_not_protected_but_identical_operator_draft_is() {
        let harness = HarnessConfig::codex();
        let suggestion = concat!(
            "\x1b[1m›\x1b[0m \x1b[2mSummarize recent commits\x1b[0m\n",
            "gpt-5.6-sol xhigh · ~/work · Context 0% used\n",
        );
        assert_eq!(harness.protected_prompt_input_reason(suggestion), None);

        let draft = concat!(
            "\x1b[1m›\x1b[0m Summarize recent commits\n",
            "gpt-5.6-sol xhigh · ~/work · Context 0% used\n",
        );
        assert_eq!(
            harness.protected_prompt_input_reason(draft).as_deref(),
            Some("drafted prompt input"),
        );
    }

    #[test]
    fn acceptance_poll_counter_is_per_thread() {
        let before = direct_pane_acceptance_poll_count();
        record_direct_pane_acceptance_poll_entry();
        assert_eq!(direct_pane_acceptance_poll_count(), before + 1);
        let other = std::thread::spawn(direct_pane_acceptance_poll_count)
            .join()
            .expect("counter thread");
        assert_eq!(other, 0, "another thread must not see this thread's polls");
    }

    /// `#sendoncepollcounter`: the ignored live test snapshots the counter.
    /// This pins the same fact in the default suite: the poll window records
    /// an entry, and neither once-submit function enters that window.
    #[test]
    fn single_submit_does_not_enter_the_acceptance_poll() {
        let dispatch = include_str!("direct_pane_dispatch.rs");
        let poll = source_fn_body(dispatch, "pub fn poll_direct_pane_acceptance(");
        assert!(
            poll.contains("record_direct_pane_acceptance_poll_entry()"),
            "the acceptance poll window must move the test-visible counter"
        );
        let once = source_fn_body(dispatch, "pub fn send_command_once_unchecked(");
        assert!(
            !once.contains("poll_direct_pane_acceptance("),
            "single-submit must not enter the acceptance poll"
        );
        let checked = source_fn_body(
            include_str!("dispatch.rs"),
            "pub fn send_command_once_checked(",
        );
        assert!(checked.contains("send_command_once_unchecked("));
        assert!(
            !checked.contains("poll_direct_pane_acceptance("),
            "checked single-submit must stay on the once path"
        );
    }

    fn source_fn_body<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("missing {signature}"));
        let after = start + signature.len();
        let rest = &source[after..];
        let end = rest.find("\npub fn ").unwrap_or(rest.len());
        &source[start..after + end]
    }

    /// `#codexfooterrowcomposer`: the last guard before route types drives a real
    /// pane under a status line no row list recognizes. The pane's program
    /// records every key it receives, so a trigger typed onto the draft cannot go
    /// unseen.
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn route_types_nothing_onto_a_codex_draft_above_an_unrecognized_status_line() {
        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("keys");
        let script = dir.path().join("composer.sh");
        std::fs::write(
            &script,
            format!(
                ": > '{keys}'\n\
                 stty -echo -icanon min 1 time 0\n\
                 printf '\\033[2J\\033[H\\342\\200\\272 fix the tests\\n\\n  my own status line\\n'\n\
                 printf '\\033[1;16H'\n\
                 exec cat > '{keys}'\n",
                keys = keys.display()
            ),
        )
        .unwrap();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-codex-draft-status-line");
        let pane = iso.auto_start("codex", dir.path()).unwrap();
        iso.send_keys(&pane, &format!("sh '{}'", script.display()))
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while agent_doc_tmux_io::target_current_command(&iso, &pane).as_deref() != Some("cat") {
            assert!(
                std::time::Instant::now() < deadline,
                "composer never rendered"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "# session\n").unwrap();

        let error = send_command_unchecked(
            &iso,
            &pane,
            &doc.display().to_string(),
            &HarnessConfig::codex(),
        )
        .expect_err("a draft refuses the route");

        assert!(
            error.to_string().contains("drafted prompt input"),
            "{error}"
        );
        assert_eq!(
            std::fs::read(&keys).unwrap(),
            b"",
            "nothing may reach the composer"
        );
    }
}
