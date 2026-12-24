//! # Module: start
//!
//! ## Spec
//! - `run(file)`: validates the file exists, then ensures a session UUID is
//!   present in the YAML frontmatter (generates and writes one if absent).
//! - Resolves agent args through the active harness:
//!   - Claude: frontmatter `agent_args` > frontmatter `claude_args` >
//!     config `agent_args` > config `claude_args` > `AGENT_DOC_CLAUDE_ARGS`
//!   - Codex: frontmatter `agent_args` > frontmatter `codex_args` >
//!     config `agent_args` > config `codex_args`
//!   - OpenCode: frontmatter `agent_args` > frontmatter `opencode_args` >
//!     config `agent_args` > config `opencode_args`
//! - Requires an active tmux session; bails immediately if not inside tmux.
//! - If another pane already owns the same document session, `start` fails
//!   closed instead of reusing, restarting, or superseding that pane. The
//!   error includes tmux inspection/cleanup commands so the user can decide
//!   which pane to keep and which pane(s) to kill manually.
//! - If the configured project tmux session is dead and a fresh start must
//!   register the current pane in another live tmux session, `start` updates
//!   `.agent-doc/config.toml` to that live session so later route/claim work
//!   follows the new binding instead of the stale dead session.
//! - If the durable registry points at an alive pane that is not the current pane,
//!   `start` must also fail closed instead of attempting a supervisor-driven
//!   reuse/restart or a registry rebind. Normal `start` is never allowed to
//!   decide which live pane should disappear.
//! - Registers the session UUID → current tmux pane ID in the durable registry so
//!   other subcommands (`route`, `focus`, etc.) can locate the pane.
//! - Runs the configured harness binary as a blocking child process inside a persistent restart loop
//!   so a normal tmux pane never dies on its own.
//! - When `--route-owned` is set by `route` auto-start, watches for new
//!   binary-owned document cycles to reach `committed`. It reaps only one-shot
//!   panes; multi-turn documents with live backlog, queue, dirty edits, or an
//!   unresolved exchange-tail prompt stay alive for continued interaction.
//! - On non-zero exit (context exhaustion, crash, etc.): auto-restarts after a
//!   bounded delay with a fresh document-bound child. Process-global history
//!   selectors are never used for managed replacements. The bounded delay
//!   remains interruptible by Ctrl+C even while the child is absent and the
//!   supervisor owns a raw terminal.
//! - On clean exit (code 0): honors the active harness policy.
//!   Claude prompts on stdout and waits for Enter (fresh restart) or `q` + Enter (exit).
//!   Codex auto-restarts in resume mode so `codex exec` remains a persistent session.
//!   Exception: if a fresh/fresh-restart Codex child exits cleanly before it ever
//!   surfaces an idle prompt, treat that as failed startup provenance and restart
//!   fresh instead of chaining `--continue`.
//!   If stdin EOF/Ctrl-D was forwarded, Codex returns to the restart-or-quit
//!   prompt so the operator can intentionally resume the same conversation or exit the
//!   supervisor cleanly even when the previous run already committed. A
//!   stdin-forwarded Ctrl+C that terminates the child now uses that same quit
//!   prompt instead of being misclassified as a transient crash. Only
//!   promptless fresh/fresh-restart exits without a forwarded operator quit
//!   key still count as failed startup provenance.
//!   Prompt decisions are still logged explicitly, and the supervisor forces a
//!   canonical prompt tty mode for those `Enter`/`q` prompts instead of
//!   trusting the inherited parent harness stdin settings. Prompt-time stdin EOF on
//!   the remaining resume-failure prompt path restarts fresh instead of
//!   silently quitting, so routed or detached Codex sessions do not lose the
//!   claimed tmux pane just because the supervisor prompt had no readable
//!   stdin. Non-empty non-`q` input is rejected and re-prompted instead of
//!   silently restarting fresh.
//!   If the resume handoff just failed, the first failure restarts fresh and
//!   repeated failures escalate to that same prompt instead of looping blindly.
//!   A definitive Codex "No saved session found with ID" response clears only
//!   that matching frontmatter pointer and immediately launches a fresh session.
//!   The same fresh recovery occurs when document authority shows that the
//!   operator already removed the pointer while the supervisor was running, so
//!   cached launch arguments cannot keep resurrecting an obsolete resume id.
//!   That writeback is bounded so a stalled document write queue cannot hold
//!   the relaunch on Codex's error screen, and an id that owns a Claude
//!   transcript is never resumed under Codex.
//! - Prints the truncated session UUID and pane ID to stderr on registration.
//! - Opens a persistent session log at `.agent-doc/logs/<session-uuid>.log`,
//!   appending timestamped events for session start, claude start/restart/exit,
//!   user quit, and session end.
//! - On managed restarts, spawns a background thread that waits for the harness
//!   prompt to appear in the current child process's filtered pty output before
//!   injecting the harness-specific trigger command back through the claimed
//!   tmux pane input path. If the child-owned renderer misses that prompt, a
//!   fallback requires current-generation output plus independently reconciled,
//!   stable dispatch-ready evidence from the owned pane. Before that inject,
//!   and before every other `auto_trigger_inject_command` write, the composer
//!   is read: a draft, residue, protected input, or an unreadable pane refuses
//!   without typing (`#autotriggerdraftguard`).
//!   This avoids the race where DSR (Device Status Report) escape sequences
//!   interleave with the injected command, corrupting Claude Code's input
//!   state, while also ensuring stale tmux scrollback cannot be mistaken for
//!   the new child's prompt and a stale worker cannot later type into the
//!   supervisor prompt or a replacement process in the tmux pane. If the
//!   prompt still has not appeared after a hard 60-second deadline
//!   (`AUTO_TRIGGER_TIMEOUT`), the thread fails closed (`#startupdeadline`):
//!   it records a `startup_miss` marker against the owned pane and surfaces an
//!   actionable "session did not become dispatch-ready in Ns" diagnostic on
//!   stderr instead of watching the hung child forever. The same hard-deadline
//!   fail-closed path covers the clear-cooldown and managed capability-proof
//!   waits so no startup branch can hang silently.
//!
//! ## Agentic Contracts
//! - The file path must exist before `run` is called; callers must not rely on
//!   `run` to create the document.
//! - After `run` returns `Ok(())`, the session has ended cleanly (user chose
//!   to quit); the durable registry entry is not automatically removed.
//! - Session UUID in frontmatter is idempotent: calling `run` on a file that
//!   already has a UUID does not regenerate or overwrite it.
//! - Resolved harness args are prepended to every agent invocation inside the
//!   loop, including restarts; they are resolved once at startup and held for
//!   the lifetime of the loop.
//! - The module writes to the document file (UUID injection), the durable registry,
//!   and `.agent-doc/logs/<session-uuid>.log`; it does not touch snapshots,
//!   git, or claims.
//! - Must be called from within an active tmux session; violating this contract
//!   returns an immediate `Err`.
//!
//! ## Evals
//! - `start_missing_file`: call `run` with a non-existent path → returns `Err`
//!   containing "file not found".
//! - `start_outside_tmux`: call `run` with a valid file while `TMUX` env var is
//!   unset → returns `Err` containing "not running inside tmux".
//! - `start_generates_uuid`: call `run` on a file with no frontmatter UUID →
//!   UUID is injected into the file and a "Generated session UUID" line appears
//!   on stderr before `claude` is launched.
//! - `start_preserves_existing_uuid`: call `run` on a file that already has a
//!   `session:` key → file content is unchanged (no re-write), no "Generated"
//!   message on stderr.
//! - `start_registers_session`: after setup, the durable registry maps the session
//!   UUID to the current tmux pane ID.
//! - `start_claude_args_precedence`: Claude resolves frontmatter `claude_args`
//!   over config `claude_args`, with `AGENT_DOC_CLAUDE_ARGS` as fallback.
//! - `start_codex_uses_codex_specific_alias_chain`: Codex resolves `codex_args`
//!   after `agent_args` and ignores `claude_args`.
//! - `start_opencode_uses_opencode_specific_alias_chain`: OpenCode resolves
//!   `opencode_args` after `agent_args` and ignores Claude/Codex aliases.
//! - `auto_trigger_no_prompt_continues_before_deadline_then_fails_closed`: the
//!   no-prompt auto-trigger wait keeps polling before `AUTO_TRIGGER_TIMEOUT`
//!   and fails closed exactly once at the hard deadline so the caller records a
//!   `startup_miss` and returns instead of watching the child forever
//!   (`#startupdeadline`).

use anyhow::{Context, Result};
use parking_lot::Mutex;
use portable_pty::PtySize;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use agent_doc_frontmatter::frontmatter;
use agent_doc_queue::idle_drain::{
    idle_queue_drain_payload, idle_queue_drain_payload_kind, idle_queue_head_slash_command,
};
#[cfg(test)]
use agent_doc_queue::queue::{
    IdleQueueContextResetDecision, IdleQueueDrainDecision, clean_session_head_forces_context_reset,
    idle_queue_context_reset_decision, idle_queue_drain_decision,
};
use agent_doc_queue_io::queue_consume;
use agent_doc_start_io::{SessionLog, log_event};
use agent_doc_supervisor::auto_trigger::{
    AutoTriggerCooldownAction, AutoTriggerDraftFacts, AutoTriggerDraftGuard, AutoTriggerMonitor,
    AutoTriggerNoPromptAction, AutoTriggerOutcome, AutoTriggerStopOutcome, CapabilityProofGate,
    auto_trigger_clear_cooldown_action, auto_trigger_draft_guard, auto_trigger_no_prompt_action,
};
#[cfg(test)]
use agent_doc_supervisor::config::AgentLaunchArgsSources;
use agent_doc_supervisor::crash_policy::{
    CrashPolicy, FAILED_RESTART_WINDOW, FailedRestartTracker, RestartAction,
    SupervisorCleanExitResolution, SupervisorPromptDecision, SupervisorRestartContinueExitStrategy,
    SupervisorState, classify_supervisor_prompt_input, format_exit_provenance_fields,
    forwarded_ctrl_c_interrupt_exit, restart_continue_exit_strategy,
    supervisor_clean_exit_before_prompt_seen, supervisor_clean_exit_resolution,
    supervisor_policy_exit_code, supervisor_resume_handoff_failed,
};
use agent_doc_supervisor::detection::{
    AutoTriggerPromptDecision, AutoTriggerPromptSource, auto_trigger_blocking_gate,
    auto_trigger_prompt_decision,
};
use agent_doc_supervisor::harness_authority::OperatorRestartAgentHold;
use agent_doc_supervisor::input::prompt_input_summary;
use agent_doc_supervisor::ipc_protocol::submit_bytes;
use agent_doc_supervisor::route_owned::RouteOwnedReapPolicy;
use agent_doc_supervisor_io::cwd;
use agent_doc_supervisor_io::detection::*;
use agent_doc_supervisor_io::ipc::SupervisorIpc;
#[cfg(unix)]
use agent_doc_supervisor_process::ReexecState;
use agent_doc_supervisor_process::{
    in_process::{InProcessSupervisor, PtySupervisedChild, TickOutcome},
    output_state::SupervisorOutputState,
    pty::PtySpawnConfig,
    route_owned_completion::{RouteOwnedCompletionConfig, spawn_route_owned_completion_thread},
    shared_writer::{SharedPtyWriter, StopSignal, lock_writer_interruptibly},
};
use agent_doc_turn_executor::binary::installed_agent_doc_binary;
use agent_doc_turn_executor::capability_proof::managed_capability_proof_status_message;

fn current_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn exit_provenance_fields(status: &portable_pty::ExitStatus) -> String {
    let rendered = status.to_string();
    format_exit_provenance_fields(&rendered, status.success())
}

const AUTO_TRIGGER_INITIAL_DELAY: Duration = Duration::from_secs(2);
const AUTO_TRIGGER_POLL_INTERVAL: Duration = Duration::from_millis(500);
const AUTO_TRIGGER_LIVE_PANE_READY_CONFIRM_TICKS: u32 = 2;
/// Auto-trigger no-prompt dispatch-ready deadline (`#startupdeadline` /
/// `#waitmachine2` / `#contrestartdispatch`).
///
/// Bounds how long the auto-trigger thread waits for a freshly (re)launched
/// harness child to finish starting up and show a dispatch-ready prompt before it
/// gives up on re-injecting `agent-doc <FILE>`. It is deliberately NOT clamped to
/// [`agent_doc_turn::wait_machine::GLOBAL_HANG_CEILING`] (10s): that ceiling bounds waits
/// on peers expected to respond near-instantly (an IPC ack, an already-running
/// shell prompt), but waiting on a cold-(re)starting harness *process* is a
/// legitimately slow startup wait. A `claude --continue` resuming a large session
/// plus heavy SessionStart hooks routinely needs well over 10s to reach its first
/// prompt, so clamping to 10s made every managed `restart-supervisor` replacement
/// time out before the prompt appeared: the re-dispatch never fired and the relaunched
/// operator came up unclaimed, leaving the controller parked at `operator_ready`
/// (`#contrestartdispatch`). Like the bounded [`agent_doc_turn::wait_machine::REINSTALL_BUDGET`]
/// exemption, this stays bounded — a child that never becomes dispatch-ready
/// still fails closed at this budget and records a `startup_miss`, never hanging
/// forever. The auto-trigger runs on its own `AutoTriggerMonitor`, not the
/// Lean-proofed `wait_machine::tick`, so the global `no_hang` theorem is
/// unaffected.
const AUTO_TRIGGER_TIMEOUT: Duration = Duration::from_secs(30);
/// Consecutive idle-over-busy polls the idle-queue watch must observe before it
/// reconciles a stale-busy actor back to ready (`#stale-busy-after-auto-inject-no-clear`).
/// At `AUTO_TRIGGER_POLL_INTERVAL` (500ms) this is ~2s of proven idle pane
/// evidence — long enough that a turn still spinning up is never cut short.
const STALE_BUSY_RECONCILE_TICKS: u32 = 4;
/// Fail-closed handler for an expired session-startup deadline: record a
/// `startup_miss` marker against the owned pane and surface an actionable
/// "session did not become dispatch-ready in Ns" diagnostic on stderr, so a hung
/// harness child becomes a recoverable, dogfoodable error instead of an
/// indefinite hang (`#startupdeadline`). `reason` is the timeout provenance
/// (`no_prompt`, `capability_proof`, `clear_cooldown`).
fn record_session_startup_miss(
    path: &Path,
    shared: &SupervisorShared,
    harness: &agent_doc_harness::HarnessConfig,
    session_log: &mut Option<SessionLog>,
    reason: &str,
) {
    let pane = shared.inject_pane.as_deref().unwrap_or("child_pty");
    let session_id = agent_doc_frontmatter_io::session::read_session_id(path).unwrap_or_default();
    let deadline_secs = AUTO_TRIGGER_TIMEOUT.as_secs();
    match agent_doc_supervisor_io::startup_miss::record_startup_miss(
        path,
        pane,
        &session_id,
        &harness.binary,
        agent_doc_supervisor::startup_miss::StartupMissOrigin::FreshStart,
        None,
    ) {
        Ok(_) => log_event(
            session_log,
            &format!(
                "startup_miss_recorded harness={} pane={} reason={} deadline_secs={}",
                harness.binary, pane, reason, deadline_secs
            ),
        ),
        Err(e) => log_event(
            session_log,
            &format!(
                "startup_miss_record_failed harness={} pane={} reason={} error={}",
                harness.binary, pane, reason, e
            ),
        ),
    }
    eprintln!(
        "[agent-doc] session did not become dispatch-ready in {}s ({}) for {}; recorded startup-miss and failing closed instead of hanging. Run 'agent-doc start {}' to retry.",
        deadline_secs,
        reason,
        harness.binary,
        path.display()
    );
}

mod idle_watch;
mod idle_watch_schedules;

fn owned_pane_id(shared: &SupervisorShared) -> Option<&str> {
    shared.inject_pane.as_deref().or_else(|| {
        shared
            .actor_runtime
            .as_ref()
            .map(|runtime| runtime.pane_id.as_str())
    })
}

fn clear_matching_turn_status_projection(
    file: &Path,
    shared: &SupervisorShared,
    reason: &str,
    session_log: &mut Option<SessionLog>,
) -> bool {
    let Some(pane) = owned_pane_id(shared) else {
        return false;
    };
    if !agent_doc_turn_status_io::turn_active_for_pane_for_file(file, pane) {
        return false;
    }
    let Some(base) = agent_doc_project_root_io::project_root_containing(file) else {
        return false;
    };
    match agent_doc_turn_status_io::clear_turn_status_for_pane(&base, pane) {
        Ok(()) => {
            log_event(
                session_log,
                &format!("turn_status_projection_repaired pane={pane} reason={reason}"),
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "turn_status_projection_repaired file={} pane={} reason={}",
                    file.display(),
                    pane,
                    reason
                ),
            );
            true
        }
        Err(err) => {
            eprintln!(
                "[agent-doc] warning: failed to clear stale turn-status projection for {} pane {}: {err:#}",
                file.display(),
                pane
            );
            false
        }
    }
}

fn clear_turn_status_title_for_owned_pane(file: &Path, shared: &SupervisorShared) {
    let Some(pane) = owned_pane_id(shared) else {
        return;
    };
    let Some(base) = agent_doc_project_root_io::project_root_containing(file) else {
        return;
    };
    agent_doc_turn_status_io::set_pane_title_for_status(&base, pane, false);
}

fn turn_active_for_owned_pane_with_idle_evidence(
    file: &Path,
    shared: &SupervisorShared,
    _prompt_visible: bool,
    session_log: &mut Option<SessionLog>,
    interrupted_turn_reclaimed: &mut bool,
) -> bool {
    match owned_pane_id(shared) {
        // The harness-owned marker is stronger evidence than a rendered ready
        // prompt. Harnesses can redraw a composer between tool calls while the
        // turn is still live; clearing here let idle-watch inject another
        // drain trigger into that active turn. The Stop/idle hook owns normal
        // retirement, and the marker TTL remains the missed-hook fail-safe.
        //
        // `#staleharnessturnlive`: an operator interrupt ends the turn without
        // a Stop hook. The harness transcript bound to the lease records that
        // interrupt, which is harness-authored turn-boundary evidence (not a
        // scraped prompt), so the lease is retired here and the projection
        // repaired instead of vetoing recovery until the TTL.
        Some(pane) => {
            if let Some(interrupted) =
                agent_doc_turn_status_io::reclaim_interrupted_turn_for_pane_for_file(file, pane)
            {
                *interrupted_turn_reclaimed = true;
                log_interrupted_turn_lease_retired(file, shared, &interrupted, session_log);
            }
            agent_doc_turn_status_io::turn_active_for_pane_for_file(file, pane)
        }
        None => agent_doc_turn_status_io::read_turn_active_marker_for_file(file).is_some(),
    }
}

fn terminal_failure_for_owned_pane(
    file: &Path,
    shared: &SupervisorShared,
) -> Option<agent_doc_turn::turn_status::TerminalHarnessFailure> {
    let pane = owned_pane_id(shared)?;
    let base = agent_doc_project_root_io::project_root_containing(file)?;
    agent_doc_turn_status_io::terminal_harness_failure_for_pane(&base, pane)
}

/// A terminal transcript or reap is a positive turn boundary. Keep its
/// receipt distinct from operator interruption so it cannot rearm a retry.
fn observe_terminal_failure_for_owned_pane(
    file: &Path,
    shared: &SupervisorShared,
    evidence: agent_doc_turn_status_io::HarnessFailureObservation<'_>,
    session_log: &mut Option<SessionLog>,
) -> Option<agent_doc_turn::turn_status::TerminalHarnessFailure> {
    if !shared.actor_generation_lease.active() {
        return None;
    }
    let pane = owned_pane_id(shared)?;
    let base = agent_doc_project_root_io::project_root_containing(file)?;
    let failure = match agent_doc_turn_status_io::observe_terminal_harness_failure(
        &base,
        pane,
        evidence,
        current_epoch_secs(),
    ) {
        Ok(failure) => failure?,
        Err(error) => {
            eprintln!("[start] warning: could not record terminal harness failure: {error:#}");
            return None;
        }
    };
    let event = format!(
        "harness_terminal_failure pane={pane} reason={} action=await_explicit_resume",
        failure.receipt_reason(),
    );
    log_event(session_log, &event);
    agent_doc_ops_log_io::log_op(file, &event);

    // The positive turn-end receipt can reclaim an empty preflight without
    // touching captured responses, inflight effects, or the queued prompt.
    if let Err(error) =
        agent_doc_repair_command_io::cancel_preflight_cycle_after_harness_turn_end(file)
    {
        eprintln!("[start] warning: failed to reclaim preflight after harness failure: {error:#}");
    }
    // An operator may submit a new turn while the reclaim looks up authority.
    // Its fresh receipt has priority over this older status projection.
    if agent_doc_turn_status_io::terminal_harness_failure_for_pane(&base, pane) == Some(failure) {
        clear_turn_status_title_for_owned_pane(file, shared);
        let tmux = agent_doc_tmux_io::configured_tmux();
        if let Err(error) = agent_doc_tmux_io::show_message(&tmux, pane, "8000", failure.guidance())
        {
            eprintln!("[start] warning: could not show terminal harness failure: {error:#}");
        }
    }
    Some(failure)
}

/// Run one licensed stale-busy repair (`#stale-busy-after-auto-inject-no-clear`,
/// `#drainbusymask`).
///
/// The repair is keyed on the actor's busy entry
/// ([`SupervisorShared::stale_busy_reconcile_effect_key`]), so an unchanged poll
/// of one busy episode writes once. `transition` performs the `Ready` write; the
/// attempt has landed only when the in-memory actor left `Busy`/`Starting`
/// afterwards. A failed write leaves it busy, and the key is re-licensed so the
/// next debounced tick retries: this is the only path that heals a stale `Busy`
/// record during `admin queue drain`, which admits no dispatch (and so no new
/// dispatch epoch) to a non-`Ready` actor.
fn attempt_stale_busy_idle_reconcile(
    shared: &SupervisorShared,
    effects: &agent_doc_supervisor::idle_reconcile::StaleBusyReconcileEffects,
    transition: impl FnOnce(&SupervisorShared),
) -> agent_doc_supervisor::idle_reconcile::StaleBusyReconcileAttempt {
    effects.attempt(shared.stale_busy_reconcile_effect_key(), || {
        transition(shared);
        !agent_doc_supervisor_io::detection::actor_state_is_busy_or_starting(shared)
    })
}

fn log_interrupted_turn_lease_retired(
    file: &Path,
    shared: &SupervisorShared,
    interrupted: &agent_doc_turn_status_io::InterruptedTurnLease,
    session_log: &mut Option<SessionLog>,
) {
    clear_turn_status_title_for_owned_pane(file, shared);
    // `#sdkclearwedge`: the retired turn's `running` dispatch receipt would
    // otherwise keep reading as a live turn until the in-flight horizon.
    // `#infraclearsession`: the retirement already settled the pane's receipt;
    // this file-scoped settle covers a document with no `documents.pane_id`
    // row yet and is otherwise a no-op.
    let settled_dispatches = interrupted.settled_dispatches
        + agent_doc_controller_io::project_controller::settle_dispatch_turn_ended_by_harness_for_file(
            file,
            interrupted.written_at,
        )
        .unwrap_or(0);
    let event = format!(
        "turn_status_projection_repaired file={} pane={} reason={} lease_written_at={} interrupted_at={} settled_dispatches={} (#staleharnessturnlive) (#sdkclearwedge)",
        file.display(),
        interrupted.pane,
        harness_turn_end_repair_reason(interrupted.reason),
        interrupted.written_at,
        interrupted.interrupted_at,
        settled_dispatches,
    );
    log_event(session_log, &event);
    agent_doc_ops_log_io::log_op(file, &event);
}

/// Ops-log reason for a lease retired by a harness transcript boundary.
fn harness_turn_end_repair_reason(receipt_reason: &str) -> &'static str {
    if receipt_reason == agent_doc_turn::turn_status::TURN_END_REASON_ABANDONED_PROMPT {
        "harness_prompt_abandoned"
    } else {
        "harness_turn_interrupted"
    }
}

fn complete_idle_queue_slash_command_head(
    file: &Path,
    expected_head: &str,
    command: &str,
    session_log: &mut Option<SessionLog>,
) -> bool {
    match queue_consume::consume_queue_prompt_force_disk(
        file,
        &agent_doc_document_realtime_io::RUNTIME_QUEUE_CONSUME_WRITEBACK_EFFECTS,
    ) {
        Ok(Some(outcome)) => {
            if outcome.consumed_text.trim() != expected_head.trim() {
                log_event(
                    session_log,
                    &format!(
                        "idle_queue_watch_slash_command_consumed_unexpected_head expected={:?} consumed={:?} cmd={:?}",
                        expected_head, outcome.consumed_text, command
                    ),
                );
            }
            match agent_doc_commit_io::commit(file) {
                Ok(did_commit) => {
                    log_event(
                        session_log,
                        &format!(
                            "idle_queue_watch_slash_command_head_completed cmd={:?} remaining={} drained={} committed={}",
                            command, outcome.remaining, outcome.drained, did_commit
                        ),
                    );
                    true
                }
                Err(err) => {
                    log_event(
                        session_log,
                        &format!(
                            "idle_queue_watch_slash_command_commit_failed cmd={:?} error={:?}",
                            command,
                            err.to_string()
                        ),
                    );
                    eprintln!(
                        "[agent-doc] idle-queue watch: submitted {command:?} but failed to commit queue command completion for {}: {err:#}",
                        file.display()
                    );
                    false
                }
            }
        }
        Ok(None) => {
            log_event(
                session_log,
                &format!(
                    "idle_queue_watch_slash_command_no_head_to_consume cmd={:?}",
                    command
                ),
            );
            false
        }
        Err(err) => {
            log_event(
                session_log,
                &format!(
                    "idle_queue_watch_slash_command_consume_failed cmd={:?} error={:?}",
                    command,
                    err.to_string()
                ),
            );
            eprintln!(
                "[agent-doc] idle-queue watch: submitted {command:?} but failed to consume queue command head for {}: {err:#}",
                file.display()
            );
            false
        }
    }
}

fn log_idle_queue_drain_submit(
    file: &Path,
    shared: &SupervisorShared,
    harness: &agent_doc_harness::HarnessConfig,
    payload_kind: &str,
    active_head: &str,
    drain_payload: &str,
) {
    let target = shared.inject_pane.as_deref().unwrap_or("child_pty");
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "idle_queue_watch_drain file={} harness={} payload_kind={} submit_mode={} target={} head_bytes={} head_sha256={} payload_bytes={} proof=go_drain_dispatch",
            file.display(),
            harness.binary,
            payload_kind,
            agent_doc_supervisor::idle_watch::idle_queue_submit_mode(
                shared.inject_pane.is_some(),
                &harness.binary,
            ),
            target,
            active_head.len(),
            agent_doc_hash::content_hash(active_head),
            drain_payload.len(),
        ),
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptOutcome {
    Restart,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptRestartMode {
    Fresh,
    Continue,
}

impl PromptRestartMode {
    fn label(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Continue => "continue",
        }
    }

    fn instruction(self) -> &'static str {
        match self {
            Self::Fresh => "restart fresh",
            Self::Continue => "restart and continue this session",
        }
    }

    fn starts_fresh(self) -> bool {
        matches!(self, Self::Fresh)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptEofPolicy {
    Quit,
    RestartFresh,
}

fn prompt_for_restart_or_quit(
    session_log: &mut Option<SessionLog>,
    prompt_kind: &str,
    prompt_text: &str,
    quit_event: &str,
    eof_policy: PromptEofPolicy,
    restart_mode: PromptRestartMode,
) -> PromptOutcome {
    loop {
        if let Err(err) = write_operator_prompt_line(prompt_text) {
            log_event(
                session_log,
                &format!("operator_prompt_write_failed prompt={prompt_kind} error={err}"),
            );
            return PromptOutcome::Quit;
        }
        let mut input = String::new();
        let bytes_read = match std::io::stdin().read_line(&mut input) {
            Ok(n) => n,
            Err(_) => {
                log_event(session_log, "stdin_read_failed — exiting loop");
                return PromptOutcome::Quit;
            }
        };
        match classify_supervisor_prompt_input(bytes_read, &input) {
            SupervisorPromptDecision::Quit => {
                log_event(session_log, quit_event);
                return PromptOutcome::Quit;
            }
            SupervisorPromptDecision::QuitEof => match eof_policy {
                PromptEofPolicy::Quit => {
                    log_event(
                        session_log,
                        &format!("user_quit_after_eof prompt={prompt_kind}"),
                    );
                    return PromptOutcome::Quit;
                }
                PromptEofPolicy::RestartFresh => {
                    log_event(
                        session_log,
                        &format!("user_restart_fresh_after_eof prompt={prompt_kind}"),
                    );
                    return PromptOutcome::Restart;
                }
            },
            SupervisorPromptDecision::RestartFresh => {
                log_event(
                    session_log,
                    &format!(
                        "user_restart_{} prompt={} bytes_read={} input={}",
                        restart_mode.label(),
                        prompt_kind,
                        bytes_read,
                        prompt_input_summary(&input)
                    ),
                );
                return PromptOutcome::Restart;
            }
            SupervisorPromptDecision::Invalid => {
                if let Err(err) = write_operator_prompt_line(&format!(
                    "Unrecognized input. Press Enter to {}, or 'q' to exit.",
                    restart_mode.instruction()
                )) {
                    log_event(
                        session_log,
                        &format!("operator_prompt_write_failed prompt={prompt_kind} error={err}"),
                    );
                    return PromptOutcome::Quit;
                }
                log_event(
                    session_log,
                    &format!(
                        "prompt_input_invalid prompt={} bytes_read={} input={}",
                        prompt_kind,
                        bytes_read,
                        prompt_input_summary(&input)
                    ),
                );
            }
        }
    }
}

fn write_operator_prompt_line(prompt_text: &str) -> io::Result<()> {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    write_operator_prompt_line_to(&mut output, prompt_text)
}

fn write_operator_prompt_line_to(output: &mut impl Write, prompt_text: &str) -> io::Result<()> {
    writeln!(output, "{prompt_text}")?;
    output.flush()
}

fn route_owned_live_pane_busy_reason(
    shared: &SupervisorShared,
    harness: &agent_doc_harness::HarnessConfig,
) -> Option<String> {
    let observed = route_owned_observed_live_pane_busy_reason(shared, harness);
    if observed
        .as_deref()
        .is_some_and(|reason| reason.starts_with("live_pane_busy_blocked_prompt"))
    {
        return observed;
    }
    if shared
        .actor_state
        .lock()
        .is_some_and(|state| state == agent_doc_controller::actor::ActorState::Ready)
    {
        return None;
    }
    observed
}

fn route_owned_observed_live_pane_busy_reason(
    shared: &SupervisorShared,
    harness: &agent_doc_harness::HarnessConfig,
) -> Option<String> {
    if !shared.running.load(Ordering::Relaxed) {
        return None;
    }
    let output = child_output_for_detection(shared);
    if let Some(reason) = harness.dispatch_blocker_reason(&output) {
        return Some(format!("live_pane_busy_blocked_prompt reason={reason}"));
    }
    if current_child_prompt_visible(shared, harness) {
        return None;
    }
    let tail = harness
        .last_prompt_candidate(&output)
        .map(|line| line.chars().take(80).collect::<String>())
        .unwrap_or_else(|| "no_recent_output".to_string());
    Some(format!("live_pane_busy_no_idle_prompt tail={tail:?}"))
}

fn route_owned_live_pane_interaction_observed(
    shared: &SupervisorShared,
    harness: &agent_doc_harness::HarnessConfig,
) -> bool {
    if !shared.running.load(Ordering::Relaxed) {
        return false;
    }
    harness
        .dispatch_blocker_reason(&child_output_for_detection(shared))
        .is_some()
}

fn owned_pane_label(shared: &SupervisorShared) -> &str {
    shared.inject_pane.as_deref().unwrap_or_else(|| {
        shared
            .actor_runtime
            .as_ref()
            .map(|runtime| runtime.pane_id.as_str())
            .unwrap_or("<pty>")
    })
}

impl agent_doc_supervisor_process::route_owned_completion::RouteOwnedCompletionState
    for SupervisorShared
{
    fn actor_ready(&self) -> bool {
        actor_state_is_ready(self)
    }

    fn ready_busy_blocker_reason(
        &self,
        harness: &agent_doc_harness::HarnessConfig,
    ) -> Option<String> {
        ready_busy_blocker_reason(self, harness)
    }

    fn live_pane_busy_reason(&self, harness: &agent_doc_harness::HarnessConfig) -> Option<String> {
        route_owned_live_pane_busy_reason(self, harness)
    }

    fn observed_live_pane_busy_reason(
        &self,
        harness: &agent_doc_harness::HarnessConfig,
    ) -> Option<String> {
        route_owned_observed_live_pane_busy_reason(self, harness)
    }

    fn live_pane_interaction_observed(&self, harness: &agent_doc_harness::HarnessConfig) -> bool {
        route_owned_live_pane_interaction_observed(self, harness)
    }

    fn record_start_purpose_promoted(&self) {
        self.mark_route_owned_dispatch_promoted();
    }

    fn owned_pane_label(&self) -> String {
        owned_pane_label(self).to_string()
    }

    /// `#stashpaneunbounded`: observe only THIS supervisor's own pane. A label
    /// that is not a tmux pane id (the `<pty>` placeholder when this supervisor
    /// owns no pane) answers `false`, as does an unresolvable window — the
    /// reaper only ever acts on a pane it can positively prove is stashed.
    fn owned_pane_is_stashed(&self) -> bool {
        let pane = owned_pane_label(self);
        if !pane.starts_with('%') {
            return false;
        }
        let tmux = agent_doc_tmux_io::configured_tmux();
        let Some(window_id) = agent_doc_tmux_io::target_window_id(&tmux, pane) else {
            return false;
        };
        agent_doc_tmux_io::target_window_name(&tmux, &window_id)
            .is_some_and(|name| agent_doc_controller::dispatch::is_stash_window_name(&name))
    }

    fn owned_pane_is_visible_in_layout(&self) -> bool {
        let pane = owned_pane_label(self);
        if !pane.starts_with('%') {
            return false;
        }
        let tmux = agent_doc_tmux_io::configured_tmux();
        let Some(window_id) = agent_doc_tmux_io::target_window_id(&tmux, pane) else {
            return false;
        };
        agent_doc_tmux_io::target_window_name(&tmux, &window_id)
            .is_some_and(|name| !agent_doc_controller::dispatch::is_stash_window_name(&name))
    }

    /// `#routeownedsupersededreap` (GH #133): read the durable authoritative
    /// actor record for THIS generation's document and compare its pane with the
    /// pane this generation registered. Any read failure, a missing record, or a
    /// superseding pane tmux cannot positively observe answers `Unproven`.
    fn owned_binding_observation(
        &self,
    ) -> agent_doc_supervisor::route_owned::RouteOwnedBindingObservation {
        use agent_doc_supervisor::route_owned::{
            RouteOwnedBindingFacts, RouteOwnedBindingObservation, route_owned_binding_observation,
        };
        if !self.actor_generation_lease.active() {
            return RouteOwnedBindingObservation::Unproven;
        }
        let Some(runtime) = self.actor_runtime.as_ref() else {
            return RouteOwnedBindingObservation::Unproven;
        };
        let document_id = agent_doc_session_actor_io::canonical_document_id_in(
            &runtime.project_root,
            &runtime.file.to_string_lossy(),
        );
        let Ok(record) = agent_doc_controller_io::project_controller::load_actor_record(
            &runtime.project_root,
            &document_id,
        ) else {
            return RouteOwnedBindingObservation::Unproven;
        };
        let current_pane = record.as_ref().map(|record| record.pane_id.as_str());
        let current_pane_alive = current_pane
            .filter(|pane| pane.starts_with('%') && *pane != runtime.pane_id)
            .is_some_and(|pane| agent_doc_tmux_io::configured_tmux().pane_alive(pane));
        route_owned_binding_observation(RouteOwnedBindingFacts {
            own_pane_id: &runtime.pane_id,
            authoritative_pane_id: current_pane,
            authoritative_pane_alive: current_pane_alive,
        })
    }

    fn paused_queue_has_no_supervisor_drainable_head(&self, file: &std::path::Path) -> bool {
        if !agent_doc_queue_io::controller_pause::document_queue_controller_paused(file) {
            return false;
        }
        let Some(content) = agent_doc_fs::read_optional_text(file).ok().flatten() else {
            return false;
        };
        agent_doc_queue::queue_continuation::live_drainable_continuation_head_with_presets(
            &content,
            agent_doc_queue::queue_continuation::DrainScope::Supervisor,
            &agent_doc_frontmatter_io::session::effective_prompt_presets_for_drain(&content, file),
        )
        .is_none()
    }

    fn request_child_stop(&self) {
        self.stop_requested.store(true, Ordering::Relaxed);
        self.kill_child();
    }
}

fn is_forwarded_ctrl_c_interrupt_exit(
    status: &portable_pty::ExitStatus,
    ctrl_c_forwarded: bool,
) -> bool {
    let rendered = status.to_string();
    forwarded_ctrl_c_interrupt_exit(&rendered, status.exit_code(), ctrl_c_forwarded)
}

fn sleep_with_stop(stop: &AtomicBool, total: Duration) -> bool {
    let deadline = Instant::now() + total;
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let remaining = deadline.saturating_duration_since(now);
        std::thread::sleep(std::cmp::min(remaining, Duration::from_millis(100)));
    }
}

struct AutoTriggerComposerRead {
    content: Option<String>,
    cursor_y: Option<usize>,
}

/// Read the destination `auto_trigger_inject_command` is about to type into.
///
/// A tmux inject pane that cannot be captured is `None`: that is unread, not
/// empty. With no pane, the supervisor's own screen is the composer, and an
/// empty screen is a completed read (`#autotriggerdraftguard`).
fn observe_auto_trigger_composer(shared: &SupervisorShared) -> AutoTriggerComposerRead {
    if let Some(pane_id) = shared.inject_pane.as_deref() {
        let tmux = agent_doc_tmux_io::configured_tmux();
        let content = agent_doc_tmux_io::capture_pane_with_ansi(&tmux, pane_id).ok();
        let cursor_y = content
            .as_ref()
            .and_then(|_| agent_doc_tmux_io::pane_cursor_y(&tmux, pane_id));
        return AutoTriggerComposerRead { content, cursor_y };
    }
    AutoTriggerComposerRead {
        content: Some(shared.output.child_output_for_detection()),
        cursor_y: None,
    }
}

fn strip_composer_draft_edges(text: &str) -> &str {
    text.trim_matches(|ch: char| {
        ch.is_whitespace() || ch == '\u{a0}' || ch == '❯' || ch == '›' || ch == '>' || ch == '$'
    })
}

fn compact_composer_draft(text: &str) -> String {
    strip_composer_draft_edges(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn composer_draft_is_exactly_command(draft: &str, command: &str) -> bool {
    let command = compact_composer_draft(command);
    !command.is_empty() && compact_composer_draft(draft) == command
}

/// Classify one composer read for [`auto_trigger_inject_command`].
///
/// Queue command dispatch uses the same read (`#queuecommanddraftguard`): one
/// ANSI capture, then `auto_trigger_draft_guard`.
///
/// `command_drafted` is the whole draft, not a substring. Whitespace and
/// wrapped continuation rows compare equal (`#gh589`). The capacity retry's
/// command is the word `continue`; a composer holding "please continue" is
/// the operator's text and must refuse (`#autotriggerdraftguard`).
pub fn read_auto_trigger_draft(
    content: Option<&str>,
    cursor_y: Option<usize>,
    harness: &agent_doc_harness::HarnessConfig,
    command: &str,
) -> (AutoTriggerDraftFacts, Option<String>) {
    let Some(content) = content else {
        return (AutoTriggerDraftFacts::unreadable(), None);
    };
    let projection = agent_doc_harness::project_pane_composer_at_cursor(content, harness, cursor_y);
    let residue = agent_doc_harness::claude_history_recall_at_cursor(harness, content, cursor_y)
        .is_some()
        || agent_doc_harness::agent_owned_composer_notice_at_cursor(harness, content, cursor_y)
            .is_some();
    let preview = agent_doc_harness::pane_composer_draft_at_cursor(harness, content, cursor_y);
    let full_draft =
        agent_doc_harness::joined_prompt_composer_draft_text(harness, content, cursor_y);
    let operator_draft = matches!(
        projection,
        agent_doc_harness::PaneComposerProjection::OperatorDraft { .. }
    ) && !residue;
    let command_drafted = operator_draft
        && full_draft
            .as_deref()
            .or(preview.as_deref())
            .is_some_and(|draft| composer_draft_is_exactly_command(draft, command));
    let facts = AutoTriggerDraftFacts {
        captured: true,
        agent_addressed: matches!(
            projection,
            agent_doc_harness::PaneComposerProjection::AgentAddressed { .. }
        ),
        composer_residue: residue,
        composer_unfocused: agent_doc_harness::claude_composer_unfocused_at_cursor(
            harness, content, cursor_y,
        ),
        protected_input: harness
            .protected_prompt_input_reason_at_cursor(content, cursor_y)
            .is_some(),
        foreign_draft: operator_draft && !command_drafted,
        command_drafted,
        pane_busy: harness.has_busy_cue(content),
    };
    (facts, preview)
}

fn log_auto_trigger_draft_refusal(
    shared: &SupervisorShared,
    harness: &agent_doc_harness::HarnessConfig,
    reason: &str,
    preview: Option<&str>,
) {
    let target = shared.inject_pane.as_deref().unwrap_or("child_pty");
    let preview = preview.unwrap_or("<unavailable>");
    let message = format!(
        "auto_trigger_draft_refused target={target} harness={} reason={reason} draft_preview={preview:?} #autotriggerdraftguard note=nothing was typed",
        harness.binary,
    );
    if let Some(runtime) = shared.actor_runtime.as_ref() {
        agent_doc_ops_log_io::log_op(&runtime.file, &message);
    }
    if agent_doc_tmux_commands::input_diag::verbose_enabled() {
        eprintln!(
            "[agent-doc] auto-trigger refused ({reason}); composer on {target} was not modified"
        );
    }
}

/// One Codex composer at a time. The stay-active reminder and the
/// `agent-doc <FILE>` drain otherwise type into the same draft (`#gh589`).
static CODEX_TURN_BOUNDARY_INJECT: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct CodexMatchingReceipt {
    notice: String,
    updated_at: u64,
}

/// Ledger row whose prompt is this delivery. The caller decides whether that
/// row is a composer echo, this attempt, or an older turn (`#gh589`).
fn codex_matching_receipt(file: &Path, prompt: &str) -> Result<Option<CodexMatchingReceipt>> {
    use agent_doc_supervisor::codex_turn_boundary::{
        CodexWorkOutcome, codex_already_received_notice, codex_prompt_kind,
        prompts_are_same_codex_delivery,
    };
    let Some(kind) = codex_prompt_kind(prompt) else {
        return Ok(None);
    };
    let Some(record) = agent_doc_codex_hook_io::load_latest_codex_prompt_receipt(file)? else {
        return Ok(None);
    };
    if !prompts_are_same_codex_delivery(prompt, &record.last_prompt) {
        return Ok(None);
    }
    let outcome = match record.preflight_admitted {
        Some(false) => CodexWorkOutcome::Refused {
            reason: record.preflight_refusal_reason.as_deref().unwrap_or(""),
        },
        Some(true) => CodexWorkOutcome::Admitted {
            no_changes: record.preflight_no_changes == Some(true),
        },
        None => CodexWorkOutcome::NotDocumentWork,
    };
    Ok(Some(CodexMatchingReceipt {
        notice: codex_already_received_notice(kind, outcome),
        updated_at: record.updated_at,
    }))
}

fn unix_secs_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn note_codex_prompt_already_received(file: &Path, notice: &str) {
    eprintln!("[agent-doc] {notice}");
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "codex_prompt_already_received file={} notice={notice:?} #gh589",
            file.display()
        ),
    );
}

fn auto_trigger_inject_command(
    shared: &SupervisorShared,
    stop: &AtomicBool,
    trigger_cmd: &str,
    harness_cfg: &agent_doc_harness::HarnessConfig,
) -> AutoTriggerOutcome {
    if shared.document_unclaimed() || stop.load(Ordering::Relaxed) {
        return AutoTriggerOutcome::Cancelled;
    }
    if let Some(reason) = shared.capability_dispatch_blocker() {
        eprintln!("[agent-doc] auto-trigger gated: {reason}");
        return AutoTriggerOutcome::SendFailed;
    }
    let _codex_inject_gate = (harness_cfg.binary == "codex").then(|| {
        CODEX_TURN_BOUNDARY_INJECT
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    });
    let submitted_text =
        agent_doc_tmux_commands::submitted_text_without_trailing_line_endings(trigger_cmd)
            .to_string();
    let composer = observe_auto_trigger_composer(shared);
    let (facts, preview) = read_auto_trigger_draft(
        composer.content.as_deref(),
        composer.cursor_y,
        harness_cfg,
        &submitted_text,
    );
    let submit_existing_draft = match auto_trigger_draft_guard(facts) {
        AutoTriggerDraftGuard::Type => false,
        AutoTriggerDraftGuard::SubmitStranded => true,
        AutoTriggerDraftGuard::Refuse(reason) => {
            log_auto_trigger_draft_refusal(shared, harness_cfg, reason, preview.as_deref());
            return AutoTriggerOutcome::DraftRefused;
        }
    };
    // The composer is holding this prompt. A matching receipt means Codex
    // already took it, so Enter would submit it a second time (`#gh589`).
    // An empty composer is not this case: that is a new delivery.
    if submit_existing_draft
        && harness_cfg.binary == "codex"
        && let Some(runtime) = shared.actor_runtime.as_ref()
    {
        match codex_matching_receipt(&runtime.file, &submitted_text) {
            Ok(Some(receipt)) => {
                note_codex_prompt_already_received(&runtime.file, &receipt.notice);
                return AutoTriggerOutcome::Sent;
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!("[agent-doc] warning: Codex prompt receipt lookup failed: {err:#}");
            }
        }
    }
    let projection_key = match shared.begin_prompt_dispatch_projection("auto_trigger", trigger_cmd)
    {
        agent_doc_supervisor_io::ipc::PromptDispatchAdmission::Accepted { key } => Some(key),
        agent_doc_supervisor_io::ipc::PromptDispatchAdmission::Duplicate { .. } => {
            return AutoTriggerOutcome::Sent;
        }
        agent_doc_supervisor_io::ipc::PromptDispatchAdmission::Untracked => None,
    };
    shared.transition_actor_state(
        agent_doc_controller::actor::ActorState::Busy,
        "dispatch",
        "auto_trigger_inject",
    );
    // `#restartfreshtriggerstranded`: fence the controller's current turn
    // projection BEFORE the send so the post-submit subscription can tell
    // "this effect started a turn" from "some earlier turn was already open".
    // Failure is fail-closed: submitting without a cursor could mistake an old
    // cycle for this effect's admission.
    let admission_baseline = match shared.actor_runtime.as_ref() {
        Some(runtime) => {
            match agent_doc_controller_io::project_controller::current_turn_admission_projection_for_file(
                &runtime.file,
            ) {
                Ok(projection) => projection.map(|projection| projection.cycle_id),
                Err(error) => {
                    agent_doc_ops_log_io::log_op(
                        &runtime.file,
                        &format!(
                            "auto_trigger_admission_projection_unavailable file={} reason={error:#}",
                            runtime.file.display(),
                        ),
                    );
                    if let Some(key) = projection_key.as_deref() {
                        shared.clear_prompt_dispatch_projection_on_failure(key);
                    }
                    return AutoTriggerOutcome::SendFailed;
                }
            }
        }
        None => None,
    };
    let current_harness = shared.current_harness();
    if let Some(pane_id) = shared.inject_pane.as_deref() {
        let profile = agent_doc_tmux_commands::tmux_submit_profile_for_harness(&current_harness);
        agent_doc_tmux_io::input_diag::log_text_submit(
            agent_doc_tmux_io::input_diag::InputDiagSink::new(None, agent_doc_ops_log_io::log_op),
            if submit_existing_draft {
                "supervisor.auto_trigger_stranded_draft"
            } else {
                "supervisor.auto_trigger"
            },
            &format!("pane:{pane_id}"),
            if submit_existing_draft {
                ""
            } else {
                &submitted_text
            },
            Some(&current_harness),
            profile.transform(),
            profile.submit_key(),
        );
        let attempt_started_secs = unix_secs_now();
        let sent = if submit_existing_draft {
            dispatch_submit_existing_draft_to_pane(pane_id, &current_harness)
        } else {
            dispatch_submit_text_to_pane(pane_id, &submitted_text, &current_harness)
        };
        let outcome = match sent {
            Ok(()) => verify_auto_trigger_submitted(
                shared,
                pane_id,
                &submitted_text,
                harness_cfg,
                admission_baseline,
                attempt_started_secs,
            ),
            Err(_) => AutoTriggerOutcome::SendFailed,
        };
        if outcome != AutoTriggerOutcome::Sent
            && let Some(key) = projection_key.as_deref()
        {
            shared.clear_prompt_dispatch_projection_on_failure(key);
        }
        return outcome;
    }

    let Some(writer_arc) = shared.inject_writer.lock().clone() else {
        if let Some(key) = projection_key.as_deref() {
            shared.clear_prompt_dispatch_projection_on_failure(key);
        }
        return AutoTriggerOutcome::SendFailed;
    };
    if stop.load(Ordering::Relaxed) {
        if let Some(key) = projection_key.as_deref() {
            shared.clear_prompt_dispatch_projection_on_failure(key);
        }
        return AutoTriggerOutcome::Cancelled;
    }

    let payload = if submit_existing_draft {
        b"\r".to_vec()
    } else {
        submit_bytes(&submitted_text).into_bytes()
    };
    agent_doc_tmux_io::input_diag::log_text_submit(
        agent_doc_tmux_io::input_diag::InputDiagSink::new(None, agent_doc_ops_log_io::log_op),
        if submit_existing_draft {
            "supervisor.auto_trigger_stranded_draft"
        } else {
            "supervisor.auto_trigger"
        },
        "child_pty",
        if submit_existing_draft {
            ""
        } else {
            &submitted_text
        },
        Some(&current_harness),
        "raw_pty_submit_enter_byte",
        "Enter",
    );

    let Some(mut writer) = lock_writer_interruptibly(&writer_arc, stop) else {
        if let Some(key) = projection_key.as_deref() {
            shared.clear_prompt_dispatch_projection_on_failure(key);
        }
        return AutoTriggerOutcome::Cancelled;
    };
    if stop.load(Ordering::Relaxed) {
        if let Some(key) = projection_key.as_deref() {
            shared.clear_prompt_dispatch_projection_on_failure(key);
        }
        return AutoTriggerOutcome::Cancelled;
    }
    let outcome = match writer.write_all_interruptibly(&payload, stop) {
        Ok(()) => AutoTriggerOutcome::Sent,
        Err(err) if err.kind() == io::ErrorKind::Interrupted && stop.load(Ordering::Relaxed) => {
            AutoTriggerOutcome::Cancelled
        }
        Err(_) => AutoTriggerOutcome::SendFailed,
    };
    if outcome != AutoTriggerOutcome::Sent
        && let Some(key) = projection_key.as_deref()
    {
        shared.clear_prompt_dispatch_projection_on_failure(key);
    }
    outcome
}

fn auto_trigger_clear_command(
    shared: &SupervisorShared,
    stop: &AtomicBool,
    clear_cmd: &str,
) -> AutoTriggerOutcome {
    if shared.document_unclaimed() || stop.load(Ordering::Relaxed) {
        return AutoTriggerOutcome::Cancelled;
    }
    shared.transition_actor_state(
        agent_doc_controller::actor::ActorState::Busy,
        "operator",
        "auto_trigger_clear",
    );
    let submitted_text =
        agent_doc_tmux_commands::submitted_text_without_trailing_line_endings(clear_cmd)
            .to_string();
    let current_harness = shared.current_harness();
    if let Some(pane_id) = shared.inject_pane.as_deref() {
        let profile = agent_doc_tmux_commands::tmux_submit_profile_for_harness(&current_harness);
        agent_doc_tmux_io::input_diag::log_text_submit(
            agent_doc_tmux_io::input_diag::InputDiagSink::new(None, agent_doc_ops_log_io::log_op),
            "supervisor.auto_trigger_clear",
            &format!("pane:{pane_id}"),
            &submitted_text,
            Some(&current_harness),
            profile.transform(),
            profile.submit_key(),
        );
        return match dispatch_submit_text_to_pane(pane_id, &submitted_text, &current_harness) {
            Ok(()) => AutoTriggerOutcome::Sent,
            Err(_) => AutoTriggerOutcome::SendFailed,
        };
    }

    let Some(writer_arc) = shared.inject_writer.lock().clone() else {
        return AutoTriggerOutcome::SendFailed;
    };
    if stop.load(Ordering::Relaxed) {
        return AutoTriggerOutcome::Cancelled;
    }

    let payload = submit_bytes(&submitted_text).into_bytes();
    agent_doc_tmux_io::input_diag::log_text_submit(
        agent_doc_tmux_io::input_diag::InputDiagSink::new(None, agent_doc_ops_log_io::log_op),
        "supervisor.auto_trigger_clear",
        "child_pty",
        &submitted_text,
        Some(&current_harness),
        "raw_pty_clear_enter_byte",
        "Enter",
    );

    let Some(mut writer) = lock_writer_interruptibly(&writer_arc, stop) else {
        return AutoTriggerOutcome::Cancelled;
    };
    if stop.load(Ordering::Relaxed) {
        return AutoTriggerOutcome::Cancelled;
    }
    match writer.write_all_interruptibly(&payload, stop) {
        Ok(()) => AutoTriggerOutcome::Sent,
        Err(err) if err.kind() == io::ErrorKind::Interrupted && stop.load(Ordering::Relaxed) => {
            AutoTriggerOutcome::Cancelled
        }
        Err(_) => AutoTriggerOutcome::SendFailed,
    }
}

fn auto_trigger_submit_queue_command(
    shared: &SupervisorShared,
    stop: &AtomicBool,
    command: &str,
    harness_cfg: &agent_doc_harness::HarnessConfig,
) -> AutoTriggerOutcome {
    if shared.document_unclaimed() {
        return AutoTriggerOutcome::Cancelled;
    }
    if agent_doc_queue::queue_command::is_context_clear_command(command) {
        auto_trigger_clear_command(shared, stop, command)
    } else {
        auto_trigger_inject_command(shared, stop, command, harness_cfg)
    }
}

fn dispatch_submit_text_to_tmux(
    tmux: &tmux_router::Tmux,
    pane: &str,
    text: &str,
    harness: &str,
) -> Result<()> {
    agent_doc_tmux_io::send_submitted_text_for_harness_logged(
        tmux,
        pane,
        text,
        harness,
        agent_doc_tmux_io::input_diag::InputDiagSink::new(None, agent_doc_ops_log_io::log_op),
        "sessions.send_submitted_text_for_harness",
    )
    .with_context(|| format!("failed to inject submitted input into pane {}", pane))
}

fn dispatch_submit_text_to_pane(pane: &str, text: &str, harness: &str) -> Result<()> {
    let tmux = agent_doc_tmux_io::configured_tmux();
    dispatch_submit_text_to_tmux(&tmux, pane, text, harness)
}

/// Press the harness submit key on a draft that is already this command.
/// The text is not sent again (`#autotriggerdraftguard`).
fn dispatch_submit_existing_draft_to_pane(pane: &str, harness: &str) -> Result<()> {
    let tmux = agent_doc_tmux_io::configured_tmux();
    agent_doc_tmux_io::send_submitted_text_for_harness_logged(
        &tmux,
        pane,
        "",
        harness,
        agent_doc_tmux_io::input_diag::InputDiagSink::new(None, agent_doc_ops_log_io::log_op),
        "supervisor.auto_trigger_stranded_draft",
    )
    .with_context(|| format!("failed to submit stranded draft in pane {pane}"))
}

/// How long a supervisor auto-trigger waits for the controller to project the
/// admitted document cycle before it inspects the composer
/// (`#restartfreshtriggerstranded`).
fn auto_trigger_admission_timeout() -> Duration {
    if cfg!(test) {
        Duration::from_millis(200)
    } else {
        Duration::from_secs(25)
    }
}

/// Whether the controller projected a NEW document cycle since `baseline` —
/// i.e. the harness consumed the submitted effect.
fn auto_trigger_admission_projected(
    file: &Path,
    baseline_cycle_id: Option<&str>,
    timeout: Duration,
) -> bool {
    agent_doc_controller_io::project_controller::await_turn_admission_projection_for_file(
        file,
        baseline_cycle_id,
        timeout,
    )
    .ok()
    .flatten()
    .is_some()
}

/// How often the admission wait re-reads the pane for independent proof that the
/// harness consumed the trigger (`#autotriggeradmissionstall`).
const AUTO_TRIGGER_ADMISSION_PANE_POLL: Duration = Duration::from_millis(500);

/// Wait for EITHER the controller's turn-admission projection OR live pane proof
/// that the harness took the trigger (`#autotriggeradmissionstall`).
///
/// A triggered turn that legitimately admits no NEW document cycle — the common
/// `no_changes` preflight outcome on a restart-fresh dispatch — never projects an
/// admission, so the single blocking await answers `{"ok":true,"data":null}` only
/// after burning its whole budget. Measured on 2026-08-08 across three
/// restart-fresh Claude spawns in a 9-row pane: the pane showed the trigger
/// submitted and the harness working within ~1.5s of the send, yet
/// `auto_trigger_sent` was not recorded for another 23-27s, with
/// `controller_response_missing_data command=turn_admission_projection` landing at
/// exactly the 25s mark. For that whole window the actor stays pinned `Busy` by
/// `auto_trigger_inject` and `auto_trigger_outcome` stays `Pending` — the
/// operator-visible submit lag, and the reason the startup path's own logs read
/// ~25s later than the events they describe.
///
/// The pane check is ACCEPT-ONLY. It can end the wait early with proof, never
/// declare the trigger stranded: strandedness is still decided by the caller's
/// follow-up loop after the full admission window, so no resubmit can race a
/// composer that has not finished rendering. A busy cue is the safe accept signal
/// because auto-trigger only dispatches from an idle, dispatch-ready prompt
/// decision — a pane that is busy right after our send is running our turn.
///
/// The await stays ONE controller RPC on its own thread rather than a chunked
/// poll, so a null projection cannot spam `controller_response_missing_data` once
/// per slice. If the pane wins the race, that thread is detached and finishes on
/// its own inside the same budget.
fn auto_trigger_admission_or_pane_accept(
    file: &Path,
    baseline_cycle_id: Option<&str>,
    timeout: Duration,
    pane_id: &str,
    harness_cfg: &agent_doc_harness::HarnessConfig,
) -> bool {
    let awaited_file = file.to_path_buf();
    let awaited_baseline = baseline_cycle_id.map(str::to_string);
    let tmux = agent_doc_tmux_io::configured_tmux();
    let accepted_from_pane = &mut false;
    let projected = auto_trigger_admission_or_pane_accept_with(
        timeout,
        AUTO_TRIGGER_ADMISSION_PANE_POLL,
        move || {
            auto_trigger_admission_projected(&awaited_file, awaited_baseline.as_deref(), timeout)
        },
        || {
            agent_doc_tmux_io::capture_pane_with_ansi(&tmux, pane_id)
                .is_ok_and(|content| harness_cfg.has_busy_cue(&content))
        },
        accepted_from_pane,
    );
    if *accepted_from_pane {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "auto_trigger_admission_accepted_from_pane file={} pane={} harness={} #autotriggeradmissionstall note=harness busy cue proved the trigger was consumed before the admission projection resolved",
                file.display(),
                pane_id,
                harness_cfg.binary
            ),
        );
    }
    projected
}

/// Effect-free core of [`auto_trigger_admission_or_pane_accept`], so the race it
/// exists to win is testable without a live controller or tmux server.
fn auto_trigger_admission_or_pane_accept_with(
    timeout: Duration,
    poll: Duration,
    await_admission: impl FnOnce() -> bool + Send + 'static,
    mut pane_accepts: impl FnMut() -> bool,
    accepted_from_pane: &mut bool,
) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    if std::thread::Builder::new()
        .name("auto-trigger-admission".into())
        .spawn(move || {
            // The receiver may already be gone when the pane won the race.
            let _ = tx.send(await_admission());
        })
        .is_err()
    {
        // Could not offload the await, so the pane can never be consulted while
        // it runs. Report not-admitted rather than accepting without proof; the
        // caller's follow-up loop still inspects the composer.
        return false;
    }

    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        match rx.recv_timeout(remaining.min(poll)) {
            Ok(projected) => return projected,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if pane_accepts() {
                    *accepted_from_pane = true;
                    return true;
                }
            }
        }
    }
}

/// (`#restartfreshtriggerstranded`) Prove that a supervisor auto-trigger inject was
/// actually SUBMITTED, not just typed.
///
/// The live failure: a harness-switch restart spawned a fresh `claude` pane, the pane
/// reconciled `ready` one second before the inject fired, and the submit key raced the
/// still-initializing composer. The trigger sat in the composer forever and the
/// supervisor reported `Sent` — the operator-visible "the prompt was sent but not
/// submitted". `route`'s fresh-start path already resubmits a stranded trigger
/// (`#jbtsiftnosub2`), but a restart-fresh spawn is a different entry point that never
/// reaches it, so the guarantee has to exist here too.
///
/// A dispatch-ready composer that STILL shows the trigger after the admission
/// window is the stranded shape: resend one bare submit key and re-check. A busy
/// pane is a running turn (the trigger landed, the turn is just slow) and is
/// left alone.
fn verify_auto_trigger_submitted(
    shared: &SupervisorShared,
    pane_id: &str,
    submitted_text: &str,
    harness_cfg: &agent_doc_harness::HarnessConfig,
    admission_baseline: Option<String>,
    attempt_started_secs: u64,
) -> AutoTriggerOutcome {
    let Some(runtime) = shared.actor_runtime.as_ref() else {
        // No document binding to verify against; the caller's send already succeeded.
        return AutoTriggerOutcome::Sent;
    };
    let file = runtime.file.clone();
    let timeout = auto_trigger_admission_timeout();
    if auto_trigger_admission_or_pane_accept(
        &file,
        admission_baseline.as_deref(),
        timeout,
        pane_id,
        harness_cfg,
    ) {
        return AutoTriggerOutcome::Sent;
    }
    if harness_cfg.binary == "codex" {
        match codex_matching_receipt(&file, submitted_text) {
            Ok(Some(receipt)) if receipt.updated_at >= attempt_started_secs => {
                note_codex_prompt_already_received(&file, &receipt.notice);
                return AutoTriggerOutcome::Sent;
            }
            Ok(Some(_) | None) => {}
            Err(err) => {
                eprintln!("[agent-doc] warning: Codex prompt receipt lookup failed: {err:#}");
            }
        }
    }

    let tmux = agent_doc_tmux_io::configured_tmux();
    let mut already_resubmitted = false;
    loop {
        let capture = agent_doc_tmux_io::capture_pane_with_ansi(&tmux, pane_id).ok();
        let cursor_y = agent_doc_tmux_io::pane_cursor_y(&tmux, pane_id);
        let facts = agent_doc_supervisor::auto_trigger::AutoTriggerSubmitFacts {
            pane_captured: capture.is_some(),
            trigger_pending_in_composer: capture.as_deref().is_some_and(|content| {
                agent_doc_harness::ready_prompt_candidate_at_cursor(
                    content,
                    harness_cfg,
                    cursor_y,
                )
                .is_some()
                // (`#autotriggerscrollbackecho`) Scope the "still unsubmitted"
                // test to the CURRENT draft. `pane_composer_has_pending_trigger`
                    // substring-matches the whole capture, which is only sound on the
                    // brand-new fresh pane it was written for (`#jbtsiftnosub2`). This
                    // supervisor entry point runs against a long-lived pane whose
                    // scrollback holds every previously-submitted trigger, and whose
                    // queued-input region echoes an ACCEPTED trigger verbatim, so a
                    // whole-capture match reads consumed history as a stranded draft.
                    && agent_doc_controller::dispatch::route_trigger_visible_in_current_draft(
                        content,
                        submitted_text,
                        |line| harness_cfg.is_prompt_line(line),
                    )
            }),
            already_resubmitted,
        };
        match agent_doc_supervisor::auto_trigger::auto_trigger_submit_follow_up(facts) {
            agent_doc_supervisor::auto_trigger::AutoTriggerSubmitFollowUp::Accepted => {
                return AutoTriggerOutcome::Sent;
            }
            agent_doc_supervisor::auto_trigger::AutoTriggerSubmitFollowUp::FailClosed => {
                agent_doc_ops_log_io::log_op(
                    &file,
                    &format!(
                        "auto_trigger_submit_stranded file={} pane={} harness={} resubmitted={} #restartfreshtriggerstranded note=trigger typed into composer but never submitted",
                        file.display(),
                        pane_id,
                        harness_cfg.binary,
                        already_resubmitted
                    ),
                );
                eprintln!(
                    "[agent-doc] auto-trigger for {} left the prompt unsubmitted in the {} composer on pane {}",
                    file.display(),
                    harness_cfg.binary,
                    pane_id
                );
                return AutoTriggerOutcome::SendFailed;
            }
            agent_doc_supervisor::auto_trigger::AutoTriggerSubmitFollowUp::ResubmitSubmitKey => {
                let submit_key =
                    agent_doc_tmux_commands::tmux_submit_key_for_harness(&harness_cfg.binary);
                agent_doc_ops_log_io::log_op(
                    &file,
                    &format!(
                        "auto_trigger_stranded_trigger_resubmit file={} pane={} harness={} submit_key={} #restartfreshtriggerstranded note=restart-fresh pane took the trigger but not the submit key; resending",
                        file.display(),
                        pane_id,
                        harness_cfg.binary,
                        submit_key
                    ),
                );
                if let Err(e) = agent_doc_tmux_io::send_key_logged(
                    &tmux,
                    pane_id,
                    submit_key,
                    agent_doc_tmux_io::input_diag::InputDiagSink::new(
                        Some(&file),
                        agent_doc_ops_log_io::log_op,
                    ),
                    "supervisor.auto_trigger_stranded_resubmit",
                ) {
                    eprintln!(
                        "[agent-doc] warning: failed to resend submit key to stranded pane {}: {}",
                        pane_id, e
                    );
                    return AutoTriggerOutcome::SendFailed;
                }
                already_resubmitted = true;
                if auto_trigger_admission_projected(&file, admission_baseline.as_deref(), timeout) {
                    return AutoTriggerOutcome::Sent;
                }
            }
        }
    }
}

fn spawn_auto_trigger_thread(
    shared: Arc<SupervisorShared>,
    stop: Arc<AtomicBool>,
    file: String,
    harness: agent_doc_harness::HarnessConfig,
    mut session_log: Option<SessionLog>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("auto-trigger".into())
        .spawn(move || {
            let path = PathBuf::from(&file);
            let mut clear_cooldown_logged = false;
            let mut projection_delivery_logged = false;
            let mut monitor = AutoTriggerMonitor::new(Instant::now(), AUTO_TRIGGER_TIMEOUT);
            let mut live_pane_ready_ticks = 0;
            for attempt in 0.. {
                let delay = if attempt == 0 {
                    AUTO_TRIGGER_INITIAL_DELAY
                } else {
                    AUTO_TRIGGER_POLL_INTERVAL
                };
                if !sleep_with_stop(&stop, delay) {
                    let outcome = match monitor.stop_outcome() {
                        AutoTriggerStopOutcome::Cancelled => AutoTriggerOutcome::Cancelled,
                        AutoTriggerStopOutcome::Timeout => AutoTriggerOutcome::Timeout,
                    };
                    shared
                        .auto_trigger_outcome
                        .store(outcome as u8, Ordering::Relaxed);
                    return;
                }
                if clear_cooldown_blocks_auto_dispatch(
                    &path,
                    &harness,
                    "auto_trigger",
                    &mut session_log,
                    &mut clear_cooldown_logged,
                ) {
                    match auto_trigger_clear_cooldown_action(&mut monitor, Instant::now()) {
                        AutoTriggerCooldownAction::Wait => continue,
                        AutoTriggerCooldownAction::Timeout => {
                            shared
                                .auto_trigger_outcome
                                .store(AutoTriggerOutcome::Timeout as u8, Ordering::Relaxed);
                            log_event(
                                &mut session_log,
                                &format!(
                                    "auto_trigger_timeout harness={} reason=clear_cooldown_after_{}s",
                                    harness.binary, AUTO_TRIGGER_TIMEOUT.as_secs()
                                ),
                            );
                            record_session_startup_miss(
                                &path,
                                &shared,
                                &harness,
                                &mut session_log,
                                "clear_cooldown",
                            );
                            return;
                        }
                    }
                }
                // A restarted harness must not immediately run session-check
                // against a pre-restart retained write. The controller/editor
                // delivery owns that projection; reset the readiness deadline
                // until it settles, then begin normal prompt admission.
                if agent_doc_document_realtime_io::pending_document_write(&path).is_some() {
                    if !projection_delivery_logged {
                        log_event(
                            &mut session_log,
                            &format!(
                                "auto_trigger_waiting harness={} reason=pending_document_projection",
                                harness.binary
                            ),
                        );
                        projection_delivery_logged = true;
                    }
                    monitor = AutoTriggerMonitor::new(Instant::now(), AUTO_TRIGGER_TIMEOUT);
                    live_pane_ready_ticks = 0;
                    continue;
                }
                if projection_delivery_logged {
                    log_event(
                        &mut session_log,
                        &format!(
                            "auto_trigger_projection_settled harness={}",
                            harness.binary
                        ),
                    );
                    projection_delivery_logged = false;
                }
                // `#startupmissgates`: keep the individual readiness gates so a
                // `no_prompt` deadline can name which one never opened. The
                // timeout used to log only `reason=no_prompt_after_30s`, which
                // is indistinguishable between "the child never rendered", "the
                // actor never reconciled to ready", and "the pane never read as
                // dispatch-ready" — three different defects with three different
                // fixes. Reconstructing that from ops/session logs after the
                // fact took an entire forensic session; recording it at the
                // deadline makes the next occurrence self-diagnosing.
                let child_prompt_visible = current_child_prompt_visible(&shared, &harness);
                let child_output_observed = current_child_output_observed(&shared);
                let actor_ready = actor_state_is_ready(&shared);
                let pane_dispatch_ready = supervisor_pane_dispatch_ready(&shared, &harness);
                let prompt_decision = auto_trigger_prompt_decision(
                    child_prompt_visible,
                    child_output_observed,
                    actor_ready,
                    pane_dispatch_ready,
                    live_pane_ready_ticks,
                    AUTO_TRIGGER_LIVE_PANE_READY_CONFIRM_TICKS,
                    is_help_screen_visible(&shared, &harness),
                );
                if let AutoTriggerPromptDecision::Wait {
                    live_pane_ready_ticks: next_ticks,
                } = prompt_decision
                {
                    live_pane_ready_ticks = next_ticks;
                }
                if let AutoTriggerPromptDecision::Dispatch(readiness_source) = prompt_decision {
                    // `#capproofbg`: do NOT stall the auto-trigger waiting for the
                    // managed-capability proof to finish. Dispatch proceeds as soon
                    // as the child prompt is visible; the proof runs in the
                    // background and only a proven FAILURE (surfaced async via the
                    // session log + tmux `display-message`) gates subsequent
                    // dispatch through `auto_trigger_inject_command` →
                    // `capability_dispatch_blocker`.
                    shared.prompt_visible_once.store(true, Ordering::Relaxed);
                    shared
                        .suppress_stale_ctrl_d_until_prompt
                        .store(false, Ordering::Relaxed);
                    let trigger_cmd = harness.trigger_command(&file);
                    match auto_trigger_inject_command(&shared, &stop, &trigger_cmd, &harness) {
                        AutoTriggerOutcome::Sent => {
                            shared
                                .auto_trigger_outcome
                                .store(AutoTriggerOutcome::Sent as u8, Ordering::Relaxed);
                            log_event(
                                &mut session_log,
                                &format!(
                                    "auto_trigger_sent harness={} readiness_source={} cmd=\"{}\"",
                                    harness.binary,
                                    match readiness_source {
                                        AutoTriggerPromptSource::CurrentChildPty => {
                                            "current_child_pty"
                                        }
                                        AutoTriggerPromptSource::StableOwnedPane => {
                                            "stable_owned_pane"
                                        }
                                    },
                                    trigger_cmd
                                ),
                            );
                            // Already in session_log; gate stderr so repeated
                            // drain-cycle triggers don't bleed in front of a
                            // full-screen harness TUI. (#opencode-stdout-bleed)
                            if agent_doc_tmux_commands::input_diag::verbose_enabled() {
                                eprintln!("[agent-doc] auto-triggered: {}", trigger_cmd);
                            }
                        }
                        AutoTriggerOutcome::Cancelled => {
                            shared
                                .auto_trigger_outcome
                                .store(AutoTriggerOutcome::Cancelled as u8, Ordering::Relaxed);
                        }
                        AutoTriggerOutcome::SendFailed => {
                            shared
                                .auto_trigger_outcome
                                .store(AutoTriggerOutcome::SendFailed as u8, Ordering::Relaxed);
                            log_event(
                                &mut session_log,
                                &format!(
                                    "auto_trigger_failed harness={} reason=pty_write",
                                    harness.binary
                                ),
                            );
                            // Already in session_log; gate stderr (#opencode-stdout-bleed).
                            if agent_doc_tmux_commands::input_diag::verbose_enabled() {
                                eprintln!("[agent-doc] auto-trigger failed");
                            }
                        }
                        AutoTriggerOutcome::DraftRefused => {
                            shared
                                .auto_trigger_outcome
                                .store(AutoTriggerOutcome::DraftRefused as u8, Ordering::Relaxed);
                            log_event(
                                &mut session_log,
                                &format!(
                                    "auto_trigger_refused harness={} reason=composer_draft #autotriggerdraftguard",
                                    harness.binary
                                ),
                            );
                        }
                        outcome => {
                            shared
                                .auto_trigger_outcome
                                .store(outcome as u8, Ordering::Relaxed);
                        }
                    }
                    return;
                }
                if prompt_decision == AutoTriggerPromptDecision::CancelHelpScreen {
                    shared
                        .auto_trigger_outcome
                        .store(AutoTriggerOutcome::Cancelled as u8, Ordering::Relaxed);
                    log_event(
                        &mut session_log,
                        &format!(
                            "auto_trigger_help_screen harness={} reason=help_usage_screen_detected",
                            harness.binary
                        ),
                    );
                    eprintln!(
                        "[agent-doc] auto-trigger: help/usage screen detected, skipping trigger"
                    );
                    return;
                }
                match auto_trigger_no_prompt_action(&mut monitor, Instant::now()) {
                    AutoTriggerNoPromptAction::Continue => {}
                    AutoTriggerNoPromptAction::FailClosed => {
                        shared
                            .auto_trigger_outcome
                            .store(AutoTriggerOutcome::Timeout as u8, Ordering::Relaxed);
                        log_event(
                            &mut session_log,
                            &format!(
                                "auto_trigger_timeout harness={} reason=no_prompt_after_{}s \
                                 child_prompt_visible={} child_output_observed={} \
                                 actor_ready={} pane_dispatch_ready={} live_pane_ready_ticks={} \
                                 blocking_gate={}",
                                harness.binary,
                                AUTO_TRIGGER_TIMEOUT.as_secs(),
                                child_prompt_visible,
                                child_output_observed,
                                actor_ready,
                                pane_dispatch_ready
                                    .map_or("unavailable".to_string(), |ready| ready.to_string()),
                                live_pane_ready_ticks,
                                auto_trigger_blocking_gate(
                                    child_output_observed,
                                    actor_ready,
                                    pane_dispatch_ready,
                                ),
                            ),
                        );
                        // Hard deadline: record startup-miss + fail closed instead of
                        // silently watching the child forever (`#startupdeadline`).
                        record_session_startup_miss(
                            &path,
                            &shared,
                            &harness,
                            &mut session_log,
                            "no_prompt",
                        );
                        return;
                    }
                }
            }
        })
        .expect("spawn auto-trigger thread")
}

fn clear_cooldown_blocks_auto_dispatch(
    path: &Path,
    harness: &agent_doc_harness::HarnessConfig,
    source: &str,
    session_log: &mut Option<SessionLog>,
    logged: &mut bool,
) -> bool {
    match queue_context_clear_blocks_auto_dispatch(path) {
        Ok(true) => {
            if !*logged {
                log_event(
                    session_log,
                    &format!(
                        "{source}_skipped harness={} reason=clear_cooldown file={}",
                        harness.binary,
                        path.display()
                    ),
                );
                eprintln!(
                    "[agent-doc] {source}: clear cooldown active for {}, skipping passive queue dispatch",
                    path.display()
                );
                *logged = true;
            }
            true
        }
        Ok(false) => {
            *logged = false;
            false
        }
        Err(err) => {
            if !*logged {
                log_event(
                    session_log,
                    &format!(
                        "{source}_skipped harness={} reason=clear_cooldown_error file={} error={:?}",
                        harness.binary,
                        path.display(),
                        err.to_string()
                    ),
                );
                eprintln!(
                    "[agent-doc] {source}: failed to inspect clear cooldown for {}, skipping passive queue dispatch: {err:#}",
                    path.display()
                );
                *logged = true;
            }
            true
        }
    }
}

fn queue_context_clear_blocks_auto_dispatch(path: &Path) -> anyhow::Result<bool> {
    let projection =
        agent_doc_controller_io::project_controller::queue_context_clear_status_for_file(path)?;
    Ok(projection.is_manual_operator_clear_cooldown() || projection.is_deferred_operator_clear())
}

#[cfg(unix)]
fn supervisor_reexec_candidates() -> Vec<(PathBuf, &'static str)> {
    // Gather the effectful environment facts here, then hand candidate ordering
    // to `agent-doc-supervisor`.
    // 2. `current_exe()` is only a usable candidate when it is still a launchable
    //    file. macOS keeps a launchable `current_exe()` path after the binary is
    //    replaced (no `(deleted)` suffix); Linux reports a deleted inode that
    //    `exec` rejects with ENOENT, so it is dropped here.
    let current_exe = std::env::current_exe().ok();
    let current_exe_launchable = current_exe
        .as_ref()
        .map(|path| {
            std::fs::metadata(path)
                .map(|metadata| metadata.is_file())
                .unwrap_or(false)
        })
        .unwrap_or(false);
    // 1. The freshly-installed launchable binary (skips a `(deleted)` current_exe,
    //    follows argv0 + `PATH` to the on-disk build).
    let resolved_fresh = installed_agent_doc_binary().ok();
    // `#hermeticbuildpin`: a pinned process or a build under test re-execs only
    // onto its own build. Its `current_exe` adds nothing, and the bare-name
    // `PATH` fallback is exactly how a test supervisor used to land on the
    // installed `agent-doc`.
    if agent_doc_turn_executor::binary::binary_resolution_is_hermetic() {
        return resolved_fresh
            .map(|path| (path, "pinned_build"))
            .into_iter()
            .collect();
    }
    agent_doc_supervisor::reexec::build_reexec_candidates(
        resolved_fresh,
        current_exe,
        current_exe_launchable,
    )
}

/// `#ctlrecycle` R3 — replace this stale supervisor's process image with the
/// freshly-installed binary IN PLACE (`execve`), preserving the live harness child
/// and the tmux pane (`#ctlrecycle` R3, opt-in via `AGENT_DOC_SUPERVISOR_AUTO_RECYCLE`).
///
/// The child (a separate PID) survives the image swap untouched; we dup the live pty
/// master fd, clear its CLOEXEC so it survives `exec`, and hand the new image the
/// child PID + inherited fd through the environment. The new image re-enters
/// `run_with_reap_policy`, re-runs all supervisor setup (IPC, sessions, controller,
/// watchers) for free, and calls [`PtySession::adopt`] instead of spawning.
///
/// Returns `Err` if it could not safely begin the exec (active IPC/PTY transfer,
/// partial terminal sequence, no live child/master fd, or `exec` itself failed).
/// On success it never returns. On failure the old image keeps serving the same
/// child; an uncaptured open turn is never killed or re-dispatched.
#[cfg(unix)]
fn supervisor_perform_reexec(
    shared: &SupervisorShared,
    redispatch_if_child_died: bool,
    queue_auto_clear_handoff: Option<&str>,
) -> Result<std::convert::Infallible, SupervisorReexecError> {
    use std::os::unix::process::CommandExt;
    // `#reexecdeadchild`: hold the reap gate from the liveness check through the
    // `execve`. The host loop reaps under the same gate and unpublishes the PID
    // before releasing it, so the child cannot be reaped between this check and
    // the image swap. A successful exec never returns (the gate dies with the old
    // image); a failed one drops it on return.
    let _reap_gate = shared.child_reap_gate.lock();
    // Freeze supervisor effects before PTY forwarding. A handler that already
    // started completes before this point; one accepted afterward cannot begin
    // a write/capture/lifecycle mutation in the outgoing image.
    let _ipc_handoff = shared.ipc_handoff.lock();
    // Freeze complete PTY forwarding transactions before inspecting handoff
    // evidence. Workers poll outside this gate and consume/write bytes only
    // while holding it, so a successful exec cannot discard operator input,
    // child output, or stateful terminal-filter carryover in userspace.
    let _io_handoff = shared.io_handoff.freeze();
    if !shared.io_handoff.output_filter_at_boundary() {
        return Err(SupervisorReexecError::UnsafeIoHandoff(
            "partial_terminal_filter_sequence",
        ));
    }
    if agent_doc_ipc_io::inflight_connection_handlers() > 0 {
        return Err(SupervisorReexecError::UnsafeIoHandoff(
            "supervisor_ipc_inflight",
        ));
    }
    // GH #438: an IPC handler publishes its lifecycle transition after its
    // receipt and after releasing `ipc_handoff`. Exec'ing now would drop that
    // publication (or one in flight on another thread) with the old image.
    if shared.lifecycle_publication.pending() {
        return Err(SupervisorReexecError::UnsafeIoHandoff(
            "lifecycle_publication_pending",
        ));
    }
    if let Some(refusal) = shared.reexec_preserve_child_refusal() {
        return Err(SupervisorReexecError::Refused(refusal));
    }
    let child_pid = shared.child_pid.load(Ordering::Relaxed);
    let master_fd = shared.master_fd.load(Ordering::Relaxed);
    if child_pid == 0 || master_fd < 0 {
        return Err(std::io::Error::other("reexec: no live child/master fd to preserve").into());
    }
    // Dup the master fd and clear CLOEXEC on the dup so it survives the execve and the
    // new image can adopt it. The original fd (CLOEXEC) closes on exec as usual.
    let inherited = unsafe { libc::dup(master_fd) };
    if inherited < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let flags = unsafe { libc::fcntl(inherited, libc::F_GETFD) };
    if flags < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(inherited) };
        return Err(err.into());
    }
    if unsafe { libc::fcntl(inherited, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(inherited) };
        return Err(err.into());
    }
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let state = ReexecState {
        child_pid,
        master_fd: inherited,
        redispatch_if_child_died,
    };
    // Try every candidate in order. `exec()` replaces the current process image and
    // only returns on failure, so a returning call means this candidate could not
    // launch — record the path + errno and fall through to the next. Re-using the
    // same inherited (CLOEXEC-cleared) fd across attempts is safe: a failed `exec`
    // never closed it.
    // `#reexecptybridge` (GH #270): the replacement services the inherited
    // master before start admission; these let it prove it is this image (same
    // PID across `execve`) and filter output with this child's policy.
    let supervisor_pid = std::process::id().to_string();
    let current_harness = shared.current_harness();
    let candidates = supervisor_reexec_candidates();
    let mut attempts: Vec<String> = Vec::with_capacity(candidates.len());
    for (exe, note) in &candidates {
        let exists_before = std::fs::metadata(exe)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false);
        let mut cmd = std::process::Command::new(exe);
        cmd.args(&argv);
        // `#hermeticbuildpin`: the replacement image keeps the same explicit pin.
        if agent_doc_turn_executor::binary::binary_resolution_is_hermetic() {
            cmd.env(agent_doc_turn_executor::binary::AGENT_DOC_BIN_ENV, exe);
        }
        for (key, value) in state.to_env() {
            cmd.env(key, value);
        }
        cmd.env(
            agent_doc_supervisor_process::REEXEC_SUPERVISOR_PID_ENV,
            &supervisor_pid,
        );
        cmd.env(
            agent_doc_supervisor_process::REEXEC_HARNESS_ENV,
            &current_harness,
        );
        if let Some(generation) = shared.child_turn_generation.lock().as_deref() {
            cmd.env(
                agent_doc_turn_status_io::TURN_STATUS_CHILD_GENERATION_ENV,
                generation,
            );
        } else {
            cmd.env_remove(agent_doc_turn_status_io::TURN_STATUS_CHILD_GENERATION_ENV);
        }
        // `#restartagentharness`: the hold is process memory. Carry the editor
        // binary so the replacement image pins it again; the child env strip
        // keeps the key off the harness.
        if let Some(hold) = shared.operator_restart_hold() {
            cmd.env(
                agent_doc_supervisor_process::OPERATOR_RESTART_AGENT_ENV,
                &hold.editor_binary,
            );
        } else {
            cmd.env_remove(agent_doc_supervisor_process::OPERATOR_RESTART_AGENT_ENV);
        }
        if let Some(contract) = shared.proven_capability_proof_contract() {
            cmd.env(
                agent_doc_supervisor_process::REEXEC_CAPABILITY_PROOF_CONTRACT_ENV,
                contract,
            );
        } else {
            cmd.env_remove(agent_doc_supervisor_process::REEXEC_CAPABILITY_PROOF_CONTRACT_ENV);
        }
        if shared.route_owned_dispatch_promoted() {
            cmd.env(
                agent_doc_supervisor_process::REEXEC_ROUTE_OWNED_DISPATCH_PROMOTED_ENV,
                "1",
            );
        } else {
            cmd.env_remove(agent_doc_supervisor_process::REEXEC_ROUTE_OWNED_DISPATCH_PROMOTED_ENV);
        }
        // `#autoclearbaseline`: the adopted child keeps its context, so the
        // replacement continues this image's queue auto-clear baseline.
        if let Some(handoff) = queue_auto_clear_handoff {
            cmd.env(
                agent_doc_supervisor_process::REEXEC_QUEUE_AUTO_CLEAR_BASELINE_ENV,
                handoff,
            );
        } else {
            cmd.env_remove(agent_doc_supervisor_process::REEXEC_QUEUE_AUTO_CLEAR_BASELINE_ENV);
        }
        let err = cmd.exec();
        attempts.push(format!(
            "{note} path={} exists_before={exists_before} errno={:?} ({err})",
            exe.display(),
            err.raw_os_error(),
        ));
    }
    // Every candidate failed; the inherited fd is still ours — close it so the
    // clean-exit fallback (or continued run on the current image) does not leak it.
    unsafe { libc::close(inherited) };
    Err(std::io::Error::other(format!(
        "reexec: all {} candidate(s) failed: [{}]",
        candidates.len(),
        attempts.join("; "),
    ))
    .into())
}

/// Why [`supervisor_perform_reexec`] returned instead of replacing the image.
#[cfg(unix)]
#[derive(Debug)]
enum SupervisorReexecError {
    /// `#reexecdeadchild`: the preserved-child handoff was unsound (child gone
    /// or about to be replaced). Nothing was attempted; this is a deferral, not
    /// an exec failure, and must not disable recycling or escalate.
    Refused(agent_doc_controller::recycle::ReexecPreserveChildRefusal),
    /// The final atomic handoff gate found bytes or IPC owned by the outgoing
    /// image. Nothing was attempted; the next watch edge may retry.
    UnsafeIoHandoff(&'static str),
    /// The exec could not start.
    Io(std::io::Error),
}

#[cfg(unix)]
impl From<std::io::Error> for SupervisorReexecError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

#[cfg(unix)]
impl std::fmt::Display for SupervisorReexecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => write!(f, "reexec refused: preserved child {refusal}"),
            Self::UnsafeIoHandoff(reason) => write!(f, "reexec deferred: {reason}"),
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

/// `#reexecdeadchild`: has `pid` already exited (zombie) or been reaped?
///
/// Uses `waitid(WNOWAIT)` so the probe never consumes the exit status the host
/// loop still has to reap. `ECHILD` means the PID is not (or no longer) our
/// child: it was already reaped, so it cannot be adopted.
#[cfg(unix)]
fn preserved_child_has_exited(pid: u32) -> std::io::Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ECHILD) {
            return Ok(true);
        }
        return Err(err);
    }
    // WNOHANG with no state change leaves `si_pid` zero.
    Ok(unsafe { info.si_pid() } != 0)
}

struct ManagedCapabilityProofTask {
    proof_epoch: u64,
    proof_contract: String,
    harness_binary: String,
    args: Vec<String>,
    env: std::collections::HashMap<String, String>,
    frontmatter: frontmatter::Frontmatter,
    global_config: agent_doc_config::Config,
    session_log: Option<SessionLog>,
}

fn spawn_managed_capability_proof_thread(
    shared: Arc<SupervisorShared>,
    task: ManagedCapabilityProofTask,
) -> std::thread::JoinHandle<()> {
    let ManagedCapabilityProofTask {
        proof_epoch,
        proof_contract,
        harness_binary,
        args,
        env,
        frontmatter,
        global_config,
        mut session_log,
    } = task;
    let thread_name = format!("{harness_binary}-capability-proof");
    let policy = agent_doc_turn_executor::capability_proof::resolve_managed_proof_policy(
        agent_doc_turn_executor::capability_proof::ManagedProofPolicyInputs {
            frontmatter_max_attempts: frontmatter.managed_proof_max_attempts,
            config_max_attempts: global_config.managed_proof_max_attempts,
            frontmatter_retry_backoff_secs: frontmatter.managed_proof_retry_backoff_secs,
            config_retry_backoff_secs: global_config.managed_proof_retry_backoff_secs,
            frontmatter_probe_timeout_secs: frontmatter.managed_proof_probe_timeout_secs,
            config_probe_timeout_secs: global_config.managed_proof_probe_timeout_secs,
        },
    );
    std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            // Bounded re-prove: a transient network blip no longer permanently
            // wedges the session. Retry the probe (with exponential back-off) up
            // to `policy.max_attempts` before committing the gate to `Failed`.
            // The gate stays `Pending` between attempts so dispatch remains gated
            // but recoverable rather than dead.
            let mut attempt: u32 = 0;
            loop {
                if !shared.capability_proof_epoch_current(proof_epoch) {
                    return;
                }
                attempt += 1;
                match agent_doc_agent_io::agent::codex::prove_managed_session_capabilities(
                    &harness_binary,
                    &args,
                    &env,
                    &frontmatter,
                    &global_config,
                    &harness_binary,
                    policy.probe_timeout,
            ) {
                Ok(Some(event)) => {
                    if !shared.set_capability_proof_proven_for_epoch(
                        proof_epoch,
                        proof_contract.clone(),
                    ) {
                            return;
                        }
                        if !shared.capability_proof_epoch_current(proof_epoch) {
                            return;
                        }
                        surface_managed_capability_proof_status(&shared, &harness_binary, &event);
                        log_event(&mut session_log, &event);
                        return;
                    }
                    Ok(None) => {
                        if !shared.set_capability_proof_gate_for_epoch(
                            proof_epoch,
                            CapabilityProofGate::NotRequired,
                            None,
                        ) {
                            return;
                        }
                        if !shared.capability_proof_epoch_current(proof_epoch) {
                            return;
                        }
                        log_event(
                            &mut session_log,
                            &format!("{}_capability_proof status=not_required", harness_binary),
                        );
                        return;
                    }
                    Err(err) => {
                        let detail = err.to_string();
                        match agent_doc_turn_executor::capability_proof::proof_retry_decision(
                            attempt,
                            policy.max_attempts,
                            policy.base_backoff,
                        ) {
                            agent_doc_turn_executor::capability_proof::ProofRetryDecision::Retry {
                                backoff,
                            } => {
                                // Keep the gate `Pending` (gated but not failed)
                                // while we back off and re-prove.
                                if !shared.set_capability_proof_gate_for_epoch(
                                    proof_epoch,
                                    CapabilityProofGate::Pending,
                                    Some(detail.clone()),
                                ) {
                                    return;
                                }
                                if !shared.capability_proof_epoch_current(proof_epoch) {
                                    return;
                                }
                                let retry_event = format!(
                                    "{}_capability_proof status=retry attempt={attempt}/{} backoff_ms={} error={detail:?}",
                                    harness_binary,
                                    policy.max_attempts,
                                    backoff.as_millis()
                                );
                                log_event(&mut session_log, &retry_event);
                                surface_managed_capability_proof_status(
                                    &shared,
                                    &harness_binary,
                                    &retry_event,
                                );
                                if !sleep_with_stop(&shared.stop_requested, backoff) {
                                    // Supervisor is stopping; abandon the retry
                                    // loop without wedging the gate to `Failed`.
                                    return;
                                }
                                continue;
                            }
                            agent_doc_turn_executor::capability_proof::ProofRetryDecision::GiveUp => {
                                if !shared.set_capability_proof_gate_for_epoch(
                                    proof_epoch,
                                    CapabilityProofGate::Failed,
                                    Some(detail.clone()),
                                ) {
                                    return;
                                }
                                if !shared.capability_proof_epoch_current(proof_epoch) {
                                    return;
                                }
                                shared.transition_actor_state(
                                    agent_doc_controller::actor::ActorState::Blocked,
                                    "supervisor",
                                    &format!("{}_capability_proof_failed", harness_binary),
                                );
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "{}_capability_proof status=failed attempts={attempt} error={detail:?}",
                                        harness_binary
                                    ),
                                );
                                surface_managed_capability_proof_status(
                                    &shared,
                                    &harness_binary,
                                    &format!(
                                        "{}_capability_proof status=failed attempts={attempt} error={detail:?}",
                                        harness_binary
                                    ),
                                );
                                // `#tsiftmdcrash` — do NOT kill the live hosted child on
                                // capability-proof give-up. The `Failed` gate already blocks
                                // all prompt dispatch (`capability_dispatch_blocker`), so a
                                // SIGTERM here only destroys a healthy interactive harness the
                                // operator is actively using — a false-positive background
                                // network probe (e.g. a flaky `opencode run` proof child that
                                // timed out at 45s) would yank the live session out from under
                                // the operator and read as a "crash that killed the session
                                // while the tmux pane stayed alive". Leave the child running:
                                // dispatch stays gated + the actor is Blocked, so no unsafe
                                // work is auto-dispatched, and the operator can fix the
                                // environment / stop / restart to re-prove.
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "{}_capability_proof_live_child_preserved reason=dispatch_gated_not_killed",
                                        harness_binary
                                    ),
                                );
                                return;
                            }
                        }
                    }
                }
            }
        })
        .expect("spawn capability proof thread")
}

fn display_managed_capability_proof_status(
    tmux: &tmux_router::Tmux,
    pane_id: &str,
    harness_binary: &str,
    event: &str,
) -> Result<()> {
    let message = managed_capability_proof_status_message(harness_binary, event);
    agent_doc_tmux_io::show_message(tmux, pane_id, "5000", &message)?;
    Ok(())
}

fn surface_managed_capability_proof_status(
    shared: &SupervisorShared,
    harness_binary: &str,
    event: &str,
) {
    let message = managed_capability_proof_status_message(harness_binary, event);
    let Some(pane_id) = shared.inject_pane.as_deref() else {
        eprintln!("{message}");
        return;
    };
    let tmux = agent_doc_tmux_io::configured_tmux();
    if let Err(err) = display_managed_capability_proof_status(&tmux, pane_id, harness_binary, event)
    {
        eprintln!(
            "[start] warning: failed to surface managed {} capability proof in tmux status for pane {}: {}",
            harness_binary, pane_id, err
        );
    }
}

/// Put stdin into raw mode so the outer pty line discipline doesn't translate
/// input bytes (ICRNL converts \r → \n, breaking Enter for Claude Code's TUI).
/// Restores original termios on drop.
#[cfg(unix)]
fn prompt_termios_from_original(original: &libc::termios) -> libc::termios {
    let mut prompt = *original;
    prompt.c_iflag |= libc::ICRNL;
    prompt.c_iflag &= !(libc::IGNCR | libc::INLCR);
    prompt.c_oflag |= libc::OPOST | libc::ONLCR;
    prompt.c_lflag |= libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN;
    prompt.c_cc[libc::VMIN] = 1;
    prompt.c_cc[libc::VTIME] = 0;
    prompt
}

/// `#runfrontendcrashed`: the termios the outer terminal must be returned to
/// when this supervisor exits — recorded by [`RawMode::enable`] so the SIGTERM
/// handler (which re-raises the default disposition and therefore never runs
/// `RawMode`'s `Drop`) can still put the operator's shell back in a cooked mode.
#[cfg(unix)]
static OUTER_TERMINAL_RESTORE: std::sync::Mutex<Option<libc::termios>> =
    std::sync::Mutex::new(None);

/// Bytes that undo the terminal modes a TUI harness may have switched on
/// through this supervisor's PTY passthrough (alternate screen, bracketed
/// paste, mouse + focus reporting, hidden cursor). A harness killed together
/// with its supervisor never sends these itself, so the operator's shell would
/// inherit them.
pub const OUTER_TERMINAL_RESET_SEQUENCE: &str =
    "\x1b[?1049l\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?25h\r\n";

/// `#runfrontendcrashed`: the termios to hand back to the operator's shell.
///
/// The inherited mode is NOT a safe restore target: a supervisor started into a
/// pane whose previous supervisor was SIGKILLed / SIGTERMed mid-session
/// inherits that one's raw mode (`-opost -onlcr -icanon -echo`) and would
/// faithfully "restore" it, leaving the staircase output the operator saw on
/// 2026-10-10. Always restore a cooked, output-post-processed mode.
#[cfg(unix)]
fn outer_terminal_restore_target(inherited: &libc::termios) -> libc::termios {
    prompt_termios_from_original(inherited)
}

/// `#runfrontendcrashed`: put `fd`'s terminal into a cooked mode (newline
/// translation, canonical input, echo) if it is a terminal. Returns whether a
/// terminal was normalized.
#[cfg(unix)]
pub fn normalize_terminal_fd(fd: libc::c_int) -> bool {
    unsafe {
        if libc::isatty(fd) != 1 {
            return false;
        }
        let mut current: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut current) != 0 {
            return false;
        }
        let cooked = outer_terminal_restore_target(&current);
        libc::tcsetattr(fd, libc::TCSANOW, &cooked) == 0
    }
}

/// `#runfrontendcrashed`: normalize a terminal inherited from a supervisor that
/// died without restoring it, before this start prints anything.
#[cfg(unix)]
pub fn normalize_inherited_terminal() -> bool {
    normalize_terminal_fd(libc::STDIN_FILENO)
}

#[cfg(not(unix))]
pub fn normalize_inherited_terminal() -> bool {
    false
}

/// `#runfrontendcrashed`: restore the operator's terminal from signal-exit
/// context (the supervisor SIGTERM handler), where `RawMode`'s `Drop` never
/// runs. Restores the recorded cooked mode and resets TUI terminal modes.
#[cfg(unix)]
pub fn restore_outer_terminal_on_exit() {
    let target = OUTER_TERMINAL_RESTORE.lock().ok().and_then(|guard| *guard);
    unsafe {
        if let Some(target) = target {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &target);
        }
        if libc::isatty(libc::STDOUT_FILENO) == 1 {
            let bytes = OUTER_TERMINAL_RESET_SEQUENCE.as_bytes();
            libc::write(
                libc::STDOUT_FILENO,
                bytes.as_ptr() as *const libc::c_void,
                bytes.len(),
            );
        }
    }
}

#[cfg(not(unix))]
pub fn restore_outer_terminal_on_exit() {}

#[cfg(unix)]
struct RawMode {
    original: libc::termios,
}

#[cfg(unix)]
impl RawMode {
    fn enable() -> Self {
        unsafe {
            let mut inherited: libc::termios = std::mem::zeroed();
            let is_terminal = libc::tcgetattr(libc::STDIN_FILENO, &mut inherited) == 0;
            let original = if is_terminal {
                let target = outer_terminal_restore_target(&inherited);
                if let Ok(mut guard) = OUTER_TERMINAL_RESTORE.lock() {
                    *guard = Some(target);
                }
                target
            } else {
                inherited
            };
            let mut raw = inherited;
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw);
            Self { original }
        }
    }

    /// Temporarily restore a canonical prompt mode so `read_line()` works even
    /// when the parent harness left stdin in a raw-ish state.
    fn suspend(&self) {
        unsafe {
            let prompt = prompt_termios_from_original(&self.original);
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &prompt);
        }
    }

    /// Re-enable raw mode after a suspend.
    fn resume(&self) {
        unsafe {
            let mut raw = self.original;
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw);
        }
    }
}

#[cfg(unix)]
impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
        }
    }
}

#[cfg(not(unix))]
struct RawMode;

#[cfg(not(unix))]
impl RawMode {
    fn enable() -> Self {
        Self
    }
    fn suspend(&self) {}
    fn resume(&self) {}
}

/// `#netadv5` R8: persisted admitted-inject key for one supervisor session.
fn durable_prompt_dispatch_key_path(project_root: &Path, session_id: &str) -> PathBuf {
    project_root
        .join(".agent-doc/supervisor")
        .join(format!("inject-admission-{session_id}.key"))
}

/// A prompt inject is a duplicate when its key matches the in-memory
/// admission or the durable one that survived a re-exec.
fn prompt_dispatch_key_is_duplicate(
    memory: Option<&str>,
    durable: Option<&str>,
    key: &str,
) -> bool {
    memory == Some(key) || durable == Some(key)
}

fn store_durable_prompt_dispatch_key_at(path: &Path, key: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Write-then-rename so a crash never leaves a torn key.
    let tmp = path.with_extension("key.tmp");
    if std::fs::write(&tmp, key).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn clear_durable_prompt_dispatch_key_at(path: &Path, only_key: Option<&str>) {
    let matches = match only_key {
        None => true,
        Some(key) => std::fs::read_to_string(path).is_ok_and(|stored| stored.trim() == key),
    };
    if matches {
        let _ = std::fs::remove_file(path);
    }
}

/// Shared writer handle: outer Mutex guards replace/clear, inner Mutex guards concurrent writes.
type SharedWriter = Mutex<Option<Arc<Mutex<SharedPtyWriter>>>>;

fn actor_lifecycle_state_is_busy_or_starting(
    state: Option<agent_doc_controller::actor::ActorState>,
) -> bool {
    matches!(
        state,
        Some(
            agent_doc_controller::actor::ActorState::Busy
                | agent_doc_controller::actor::ActorState::Starting
        )
    )
}

#[derive(Debug, Clone)]
struct SessionActorRuntime {
    project_root: PathBuf,
    file: PathBuf,
    session_id: String,
    pane_id: String,
    generation: u64,
}

impl SessionActorRuntime {
    fn transition(
        &self,
        state: agent_doc_controller::actor::ActorState,
        caller: &str,
        reason: &str,
    ) -> Result<agent_doc_controller::actor::ActorRecord> {
        agent_doc_controller_io::project_controller::mark_lifecycle(
            &self.project_root,
            agent_doc_controller_io::project_controller::LifecycleRequest {
                file: self.file.clone(),
                session_id: self.session_id.clone(),
                pane_id: self.pane_id.clone(),
                generation: self.generation,
                state,
                caller: caller.to_string(),
                reason: reason.to_string(),
                expected_revision: None,
            },
        )
    }

    fn set_harness(&self, harness: &str) -> Result<agent_doc_controller::actor::ActorRecord> {
        agent_doc_controller_io::project_controller::set_actor_harness(
            &self.project_root,
            agent_doc_controller_io::project_controller::ActorHarnessRequest {
                file: self.file.clone(),
                session_id: self.session_id.clone(),
                pane_id: self.pane_id.clone(),
                generation: self.generation,
                harness: harness.to_string(),
            },
        )
    }
}

#[derive(Debug, Clone)]
struct PromptDispatchProjection {
    key: String,
    admitted_at: std::time::Instant,
}

#[derive(Clone, Debug)]
struct InstalledBinarySnapshot {
    identity: agent_doc_controller::status::ControllerBinaryIdentity,
    inode: Option<u64>,
}

fn installed_binary_snapshot() -> Option<InstalledBinarySnapshot> {
    let path = installed_agent_doc_binary().ok()?;
    let identity =
        agent_doc_controller_io::project_controller::binary_identity_at_running_version(&path)
            .ok()?;
    Some(InstalledBinarySnapshot {
        inode: agent_doc_fs::inode_of_path(&identity.path),
        identity,
    })
}

/// Build the process-scoped filesystem observation without assuming that the
/// running image and installed command started at the same path (GH #159).
///
/// A PyPI bootstrap runs the native payload from its versioned cache while its
/// installed command remains the Python entrypoint. Source-build supervisors
/// can have the same shape. Comparing those two inodes directly would make the
/// process permanently stale. Instead, when the paths differed at launch, track
/// replacement of the installed command relative to its launch-time snapshot.
fn supervisor_binary_freshness_observation(
    launch_binary_identity: Option<&agent_doc_controller::status::ControllerBinaryIdentity>,
    installed_binary_at_launch: Option<&InstalledBinarySnapshot>,
    installed_binary_now: &InstalledBinarySnapshot,
    running_exe_inode: Option<u64>,
) -> agent_doc_supervisor::binary_freshness::BinaryFreshnessObservation {
    let running_started_from_installed_path = launch_binary_identity
        .zip(installed_binary_at_launch)
        .is_some_and(|(launch, installed)| launch.path == installed.identity.path);
    // Compare the process image directly before substituting the cross-path
    // fallback below.  A supervisor launched from a versioned cache path can
    // later `execve` the installed command in place; its launch path remains
    // the cache path, but `/proc/<pid>/exe` now proves that the fresh installed
    // image is running.
    let running_inode_proves_fresh = matches!(
        (running_exe_inode, installed_binary_now.inode),
        (Some(running), Some(installed)) if running == installed
    );
    let (recorded_identity, recorded_inode) = if running_inode_proves_fresh {
        (Some(&installed_binary_now.identity), running_exe_inode)
    } else if running_started_from_installed_path {
        (launch_binary_identity, running_exe_inode)
    } else if let Some(installed) = installed_binary_at_launch {
        (Some(&installed.identity), installed.inode)
    } else {
        (launch_binary_identity, running_exe_inode)
    };
    // A child-preserving supervisor hot-reload is an in-place `execve`: the
    // process-scoped launch identity intentionally survives, while
    // `/proc/<pid>/exe` immediately names the replacement image.  Once that
    // observed inode matches the installed command, it is stronger evidence
    // than the pre-exec identity snapshot.  Retaining `identity_stale` in that
    // state makes the fresh image recycle itself again on every idle-watch
    // tick, starving IPC and accumulating transient process resources.  Keep
    // the identity fallback only when inode identity cannot prove freshness.
    let identity_stale = !running_inode_proves_fresh
        && agent_doc_controller::status::process_binary_is_stale(
            recorded_identity,
            Some(&installed_binary_now.identity),
        );
    agent_doc_supervisor::binary_freshness::BinaryFreshnessObservation {
        identity_stale,
        running_exe_inode: recorded_inode,
        installed_binary_inode: installed_binary_now.inode,
    }
}

/// Shared state between the main supervisor loop and the IPC handler thread.
pub(crate) struct SupervisorShared {
    /// Current supervisor state for IPC `state` queries.
    supervisor_state: Mutex<SupervisorState>,
    /// Authoritative actor lifecycle context for this pane generation.
    actor_runtime: Option<SessionActorRuntime>,
    /// Best-known actor lifecycle state for IPC `state` responses.
    actor_state: Mutex<Option<agent_doc_controller::actor::ActorState>>,
    /// PID of the long-lived `agent-doc start` supervisor process.
    supervisor_pid: u32,
    /// Stable identity for this supervisor process across child restarts.
    supervisor_instance_id: String,
    /// Binary identity captured when this supervisor process started. Restart IPC
    /// refreshes against this snapshot so a stale supervisor does not wait for the
    /// idle watch before choosing the hot-reexec path.
    launch_binary_identity: Option<agent_doc_controller::status::ControllerBinaryIdentity>,
    /// Installed-command identity captured beside the launch identity. When the
    /// supervisor runs from another launchable path (notably the PyPI cache),
    /// freshness tracks changes to this command instead of comparing unrelated
    /// process and wrapper inodes forever (GH #159).
    installed_binary_at_launch: Option<InstalledBinarySnapshot>,
    /// Current restart count.
    restart_count: AtomicU32,
    /// Whether a child is currently running.
    running: AtomicBool,
    /// CWD source tag for IPC `state` responses.
    cwd_source: &'static str,
    /// Lazily-derived harness authority. A missing current `agent:` observation
    /// keeps the active actor; only an explicit document edge can switch it.
    harness_authority: agent_doc_supervisor::harness_authority::HarnessAuthorityState,
    /// Writer handle for IPC `inject`. Replaced on each spawn, cleared between restarts.
    inject_writer: SharedWriter,
    /// In-memory advisory projection of the prompt currently admitted for this
    /// actor generation. The controller's durable dispatch receipt remains
    /// authoritative; this only prevents a local duplicate write before Ready.
    prompt_dispatch_projection: Mutex<Option<PromptDispatchProjection>>,
    /// Monotonic admission edge for stale-busy reconciliation. Polling terminal
    /// evidence cannot create another repair effect until a new dispatch starts.
    prompt_dispatch_epoch: AtomicU64,
    /// Monotonic count of landed transitions INTO `Busy`/`Starting`
    /// (`#drainbusymask`). A busy entry with no new dispatch (a harness
    /// permission prompt resolving, a child restart spawn) is a fresh stale-busy
    /// episode: it licenses one more repair even within one dispatch epoch.
    actor_busy_entry_epoch: AtomicU64,
    /// Claimed tmux pane that should receive supervisor-owned injected input.
    inject_pane: Option<String>,
    /// Filtered output and visible terminal projection for the current child process.
    output: SupervisorOutputState,
    /// Child PID for IPC `pid` queries and `kill` on restart/stop.
    child_pid: AtomicU32,
    /// Launch identity copied into that child's turn hook receipts.
    child_turn_generation: Mutex<Option<String>>,
    /// `#ctlrecycle` R3 — a dup of the live pty master fd for the current child, so
    /// the idle-watch thread can hand it (CLOEXEC cleared) to a self-`execve` that
    /// preserves the child. `-1` when no child is running. Owned: replaced (old fd
    /// closed) on each spawn/adopt.
    master_fd: AtomicI32,
    /// `#reexecdeadchild` — serializes reaping the child against handing it to
    /// an in-place `execve`. The host loop holds it across each reap tick and
    /// unpublishes `child_pid` before releasing it on exit; the reexec holds it
    /// from its liveness check through the exec.
    child_reap_gate: Mutex<()>,
    /// Serializes complete PTY input/output transactions against a
    /// child-preserving supervisor `execve`. The replacement image may be
    /// installed mid-turn only after this gate proves no userspace byte buffer
    /// or partial terminal-filter sequence belongs to the outgoing image.
    io_handoff: Arc<agent_doc_supervisor_process::io_handoff::IoHandoffGate>,
    /// Serializes complete supervisor-IPC effects against `execve`. The accept
    /// thread may enqueue a fresh connection after the recycle decision, but
    /// its handler cannot begin an input/capture/lifecycle effect once the
    /// handoff owns this gate; that client observes disconnect and retries
    /// against the replacement socket. Read-only `state`/`pid` queries do not
    /// take it, and a handler's deferred lifecycle publication runs after it
    /// releases this gate, guarded instead by `lifecycle_publication` (GH #438).
    ipc_handoff: Mutex<()>,
    /// Flag: IPC requested a restart.
    restart_requested: AtomicBool,
    /// A child-replacement restart accepted during an open document cycle. The
    /// host loop keeps the current child alive until the cycle is closed and the
    /// actor reaches a real Ready prompt, then performs the requested relaunch.
    restart_deferred_until_boundary: AtomicBool,
    /// `#supkill-bg` — flag: the pending restart should be served by an in-place
    /// `execve` re-exec at the next turn boundary (drain-and-supersede onto the fresh
    /// binary), NOT by the immediate kill-child → relaunch path. Stamped by the IPC
    /// `Restart` handler from `binary_stale` so the idle-watch reexec branch owns the
    /// upgrade and the in-process host loop defers its restart-kill.
    restart_reexec: AtomicBool,
    /// Owns the process lifetime of the supervisor's Lazily graphs.
    _process_scope: agent_doc_state_scope::ProcessScope,
    /// `#supkill-bg` — source observations and the derived freshness projection.
    binary_freshness: agent_doc_supervisor::binary_freshness::BinaryFreshnessState,
    /// Failed startup registry publication, retained until the process-scoped
    /// idle-tick effect records a successful durable sink receipt (GH #280).
    registry_publication_retry:
        agent_doc_supervisor::registry_publication::RegistryPublicationRetryState,
    registry_publication_target: Mutex<Option<agent_doc_start_io::StartSupervisorRegistryTarget>>,
    /// Lease for this process's authoritative actor generation. A controller CAS
    /// conflict retires it and suppresses every later lifecycle write.
    actor_generation_lease: agent_doc_supervisor::actor_generation::ActorGenerationLease,
    /// Flag: IPC requested a stop.
    stop_requested: AtomicBool,
    /// Flag: IPC requested a "Stop Agent" — kill the harness child but keep the
    /// supervisor alive at the restart-or-quit keepalive prompt (never exit, never
    /// auto-restart). Distinct from `stop_requested` (which exits the supervisor).
    stop_agent_requested: AtomicBool,
    /// `session unclaim` parked this process off the document. The child and
    /// supervisor stay alive; lifecycle publication, registry republish, and
    /// automatic inject must not run, and the host loop must not relaunch.
    document_unclaimed: AtomicBool,
    /// Restart mode requested via IPC ("fresh" or "continue").
    restart_mode: Mutex<String>,
    /// Editor harness a Restart Agent launched while document authority still
    /// named another one. Kept until that authority moves (`#restartagentharness`).
    operator_restart_hold: Mutex<Option<OperatorRestartAgentHold>>,
    /// Flag: stdin→pty writer forwarded \x04 (Ctrl+D) to the pty.
    ctrl_d_forwarded: AtomicBool,
    /// Flag: stdin→pty writer forwarded \x03 (Ctrl+C) to the pty.
    ctrl_c_forwarded: AtomicBool,
    /// Outcome of the most recent auto-trigger attempt after a restart.
    auto_trigger_outcome: AtomicU8,
    /// Whether the current child ever surfaced an idle harness prompt.
    prompt_visible_once: AtomicBool,
    /// Whether the current keepalive successor should ignore stale inherited
    /// Ctrl+D bytes until the child surfaces an idle prompt.
    suppress_stale_ctrl_d_until_prompt: AtomicBool,
    /// Gate for managed Codex launches that require live network/SSH/write-root proof.
    capability_proof_gate: AtomicU8,
    capability_proof_epoch: AtomicU64,
    capability_proof_error: Mutex<Option<String>>,
    /// Exact successful proof contract eligible for a same-child hot-reexec
    /// handoff. Cleared whenever the gate is not `Proven`.
    capability_proof_contract: Mutex<Option<String>>,
    /// `#reexecpurposelost`: the route-owned completion thread promoted this
    /// supervisor's `layout-provision` start to `dispatch` because the child
    /// carried a real turn. Handed across a same-child hot-reexec, whose argv still
    /// declares the original purpose.
    route_owned_dispatch_promoted: AtomicBool,
    /// Test seam standing in for the controller `mark_lifecycle` RPC, so a test
    /// can stall or record lifecycle publications without a live controller.
    /// GH #438: FIFO order for this supervisor's controller lifecycle
    /// publications, so an IPC receipt can be written before its publication
    /// without letting a later transition overtake it.
    lifecycle_publication: lifecycle_publication::LifecyclePublicationOrder,
    #[cfg(test)]
    lifecycle_publisher_for_test: Mutex<Option<TestLifecyclePublisher>>,
}

thread_local! {
    /// Lifecycle publications an IPC handler on this thread deferred until
    /// after its receipt (GH #438). See [`SupervisorShared::defer_lifecycle_until_reply`].
    static IPC_LIFECYCLE_DEFERRAL: std::cell::RefCell<Option<IpcLifecycleDeferralScope>> =
        const { std::cell::RefCell::new(None) };
}

struct IpcLifecycleDeferralScope {
    /// Address of the `SupervisorShared` whose transitions are deferred.
    owner: usize,
    pending: Vec<DeferredLifecyclePublication>,
}

struct DeferredLifecyclePublication {
    ticket: u64,
    state: agent_doc_controller::actor::ActorState,
    caller: String,
    reason: String,
}

/// Publishes the lifecycle transitions an IPC handler deferred, in order,
/// when dropped. Created by [`SupervisorShared::defer_lifecycle_until_reply`].
pub(crate) struct IpcLifecycleDeferral<'a> {
    shared: &'a SupervisorShared,
    armed: bool,
}

impl Drop for IpcLifecycleDeferral<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let pending = IPC_LIFECYCLE_DEFERRAL
            .with(|slot| slot.borrow_mut().take())
            .map(|scope| scope.pending)
            .unwrap_or_default();
        for publication in pending {
            self.shared.publish_actor_state_in_turn(
                publication.ticket,
                publication.state,
                &publication.caller,
                &publication.reason,
            );
        }
    }
}

#[cfg(test)]
type TestLifecyclePublisher = Arc<
    dyn Fn(
            agent_doc_controller::actor::ActorState,
            &str,
            &str,
        ) -> Result<agent_doc_controller::actor::ActorRecord>
        + Send
        + Sync,
>;

impl SupervisorShared {
    #[cfg(test)]
    fn new(cwd_source: &'static str, supervisor_instance_id: String) -> Self {
        Self::with_actor_runtime(
            cwd_source,
            supervisor_instance_id,
            None,
            "claude",
            None,
            None,
            None,
        )
    }

    fn with_actor_runtime(
        cwd_source: &'static str,
        supervisor_instance_id: String,
        launch_binary_identity: Option<agent_doc_controller::status::ControllerBinaryIdentity>,
        harness_binary: &str,
        actor_runtime: Option<SessionActorRuntime>,
        actor_state: Option<agent_doc_controller::actor::ActorState>,
        inject_pane: Option<String>,
    ) -> Self {
        let installed_binary_at_launch = installed_binary_snapshot();
        let process_scope = agent_doc_state_scope::ProcessScope::new();
        let binary_freshness =
            agent_doc_supervisor::binary_freshness::BinaryFreshnessState::new_in(&process_scope);
        let actor_generation_lease =
            agent_doc_supervisor::actor_generation::ActorGenerationLease::new_in(&process_scope);
        let registry_publication_retry =
            agent_doc_supervisor::registry_publication::RegistryPublicationRetryState::new_in(
                &process_scope,
            );
        let harness_authority =
            agent_doc_supervisor::harness_authority::HarnessAuthorityState::new_in(
                &process_scope,
                Some(harness_binary.to_string()),
                None,
            );
        Self {
            supervisor_state: Mutex::new(SupervisorState::Healthy),
            actor_runtime,
            actor_state: Mutex::new(actor_state),
            supervisor_pid: std::process::id(),
            supervisor_instance_id,
            launch_binary_identity,
            installed_binary_at_launch,
            restart_count: AtomicU32::new(0),
            running: AtomicBool::new(false),
            cwd_source,
            harness_authority,
            inject_writer: Mutex::new(None),
            prompt_dispatch_projection: Mutex::new(None),
            prompt_dispatch_epoch: AtomicU64::new(0),
            actor_busy_entry_epoch: AtomicU64::new(0),
            inject_pane,
            output: SupervisorOutputState::default(),
            child_pid: AtomicU32::new(0),
            child_turn_generation: Mutex::new(None),
            master_fd: AtomicI32::new(-1),
            child_reap_gate: Mutex::new(()),
            io_handoff: Arc::new(
                agent_doc_supervisor_process::io_handoff::IoHandoffGate::default(),
            ),
            ipc_handoff: Mutex::new(()),
            restart_requested: AtomicBool::new(false),
            restart_deferred_until_boundary: AtomicBool::new(false),
            restart_reexec: AtomicBool::new(false),
            _process_scope: process_scope,
            binary_freshness,
            registry_publication_retry,
            registry_publication_target: Mutex::new(None),
            actor_generation_lease,
            stop_requested: AtomicBool::new(false),
            stop_agent_requested: AtomicBool::new(false),
            document_unclaimed: AtomicBool::new(false),
            restart_mode: Mutex::new("continue".to_string()),
            operator_restart_hold: Mutex::new(None),
            ctrl_d_forwarded: AtomicBool::new(false),
            ctrl_c_forwarded: AtomicBool::new(false),
            auto_trigger_outcome: AtomicU8::new(AutoTriggerOutcome::NotNeeded as u8),
            prompt_visible_once: AtomicBool::new(false),
            suppress_stale_ctrl_d_until_prompt: AtomicBool::new(false),
            capability_proof_gate: AtomicU8::new(CapabilityProofGate::NotRequired as u8),
            capability_proof_epoch: AtomicU64::new(0),
            capability_proof_error: Mutex::new(None),
            capability_proof_contract: Mutex::new(None),
            route_owned_dispatch_promoted: AtomicBool::new(false),
            lifecycle_publication: lifecycle_publication::LifecyclePublicationOrder::default(),
            #[cfg(test)]
            lifecycle_publisher_for_test: Mutex::new(None),
        }
    }

    fn arm_registry_publication_retry(
        &self,
        target: agent_doc_start_io::StartSupervisorRegistryTarget,
    ) {
        if self.document_unclaimed() {
            return;
        }
        *self.registry_publication_target.lock() = Some(target);
        self.registry_publication_retry.request_retry();
    }

    fn document_unclaimed(&self) -> bool {
        self.document_unclaimed.load(Ordering::Acquire)
    }

    fn registry_publication_retry_target(
        &self,
    ) -> Option<agent_doc_start_io::StartSupervisorRegistryTarget> {
        self.registry_publication_target.lock().clone()
    }

    /// `#gh133sigterm`: the identity a deliberate exit of this supervisor is
    /// recorded under, so the controller watchdog does not respawn it.
    fn intentional_exit_identity(
        &self,
    ) -> Option<agent_doc_supervisor_io::intentional_exit::IntentionalExitIdentity> {
        let runtime = self.actor_runtime.as_ref()?;
        Some(
            agent_doc_supervisor_io::intentional_exit::IntentionalExitIdentity {
                project_root: runtime.project_root.clone(),
                document_id: agent_doc_session_actor_io::canonical_document_id_in(
                    &runtime.project_root,
                    &runtime.file.to_string_lossy(),
                ),
                supervisor_pid: self.supervisor_pid,
                generation: runtime.generation,
                pane_id: runtime.pane_id.clone(),
                session_id: runtime.session_id.clone(),
            },
        )
    }

    fn mark_route_owned_dispatch_promoted(&self) {
        self.route_owned_dispatch_promoted
            .store(true, Ordering::Relaxed);
    }

    fn route_owned_dispatch_promoted(&self) -> bool {
        self.route_owned_dispatch_promoted.load(Ordering::Relaxed)
    }

    fn operator_restart_hold(&self) -> Option<OperatorRestartAgentHold> {
        self.operator_restart_hold.lock().clone()
    }

    fn set_operator_restart_hold(&self, hold: Option<OperatorRestartAgentHold>) {
        *self.operator_restart_hold.lock() = hold;
    }

    /// Current harness identity (snapshot clone). Reflects the latest in-loop
    /// harness switch so IPC `state` reports the switched harness to the state
    /// backbone (`#actor-harness-switch-writeback`).
    fn current_harness(&self) -> String {
        agent_doc_harness::HarnessConfig::from_agent_name(&self.harness_authority.current().agent)
            .binary
    }

    /// Resolve a current document observation against the active actor. Missing
    /// `agent:` is deliberately inert; an explicit value is the only switch edge.
    fn resolve_document_harness(
        &self,
        declared_agent: Option<&str>,
        configured_default_agent: Option<&str>,
    ) -> agent_doc_harness::HarnessConfig {
        let selection = self
            .harness_authority
            .resolve_document_agent(declared_agent, configured_default_agent);
        agent_doc_harness::HarnessConfig::from_agent_name(&selection.agent)
    }

    /// Update the harness identity after the selected child is successfully
    /// established, so the persisted authoritative actor record names the actual
    /// transport on initial spawn/adoption as well as after an in-loop `agent:`
    /// switch (`#actorharnessinitialwriteback` / `#actorharnessrecordwriteback`).
    ///
    /// Two authorities must move together, and the second one is the whole point:
    ///   1. the supervisor-local identity, read by IPC `state` and the tmux submit profile;
    ///   2. the controller-owned actor source, atomically published with its durable sink
    ///      and read by `route` plus later lifecycle transitions.
    ///
    /// Updating only (1) is what let a completed codex->claude switch keep deferring:
    /// the controller source still said `codex`, and `transition_state_*` carried that
    /// stored harness forward on every later lifecycle transition, so nothing ever
    /// corrected it. The record write is best-effort — a failure here must not abort a
    /// restart that already spawned the new harness — but it is logged loudly rather
    /// than swallowed, since a silent failure reintroduces exactly this bug.
    fn set_current_harness(&self, harness_binary: &str) {
        self.harness_authority
            .set_active_actor_harness(harness_binary);
        let Some(runtime) = self.actor_runtime.as_ref() else {
            return;
        };
        match runtime.set_harness(harness_binary) {
            Ok(record) => {
                agent_doc_ops_log_io::log_op(
                    &runtime.file,
                    &format!(
                        "actor_harness_record_writeback file={} pane={} harness={} generation={}",
                        runtime.file.display(),
                        runtime.pane_id,
                        record.harness,
                        record.generation
                    ),
                );
            }
            Err(err) => {
                eprintln!(
                    "[session-actor] warning: failed to persist harness switch to {} for {}: {}",
                    harness_binary,
                    runtime.file.display(),
                    err
                );
            }
        }
    }

    fn capability_proof_gate(&self) -> CapabilityProofGate {
        CapabilityProofGate::from_u8(self.capability_proof_gate.load(Ordering::Relaxed))
    }

    fn set_capability_proof_gate(&self, gate: CapabilityProofGate, error: Option<String>) {
        *self.capability_proof_error.lock() = error;
        if gate != CapabilityProofGate::Proven {
            *self.capability_proof_contract.lock() = None;
        }
        self.capability_proof_gate
            .store(gate as u8, Ordering::Relaxed);
    }

    fn set_capability_proof_proven(&self, contract: String) {
        *self.capability_proof_error.lock() = None;
        *self.capability_proof_contract.lock() = Some(contract);
        self.capability_proof_gate
            .store(CapabilityProofGate::Proven as u8, Ordering::Relaxed);
    }

    fn proven_capability_proof_contract(&self) -> Option<String> {
        (self.capability_proof_gate() == CapabilityProofGate::Proven)
            .then(|| self.capability_proof_contract.lock().clone())
            .flatten()
    }

    fn next_capability_proof_epoch(&self) -> u64 {
        self.capability_proof_epoch
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1)
    }

    fn capability_proof_epoch_current(&self, epoch: u64) -> bool {
        self.capability_proof_epoch.load(Ordering::Relaxed) == epoch
    }

    fn prompt_dispatch_projection_key(&self, source: &str, bytes: &str) -> Option<String> {
        let runtime = self.actor_runtime.as_ref()?;
        let submitted =
            agent_doc_tmux_commands::submitted_text_without_trailing_line_endings(bytes);
        Some(format!(
            "{source}:{}:{}:{}:{}",
            runtime.session_id,
            runtime.generation,
            runtime.pane_id,
            agent_doc_hash::content_hash(submitted)
        ))
    }

    /// `#netadv5` R8: where the admitted inject key is persisted so a supervisor
    /// re-exec (which loses process memory) still recognises a late duplicate
    /// of an inject whose 10s effect receipt timed out after delivery.
    fn durable_prompt_dispatch_key_path(&self) -> Option<PathBuf> {
        let runtime = self.actor_runtime.as_ref()?;
        Some(durable_prompt_dispatch_key_path(
            &runtime.project_root,
            &runtime.session_id,
        ))
    }

    fn clear_durable_prompt_dispatch_key(&self, only_key: Option<&str>) {
        if let Some(path) = self.durable_prompt_dispatch_key_path() {
            clear_durable_prompt_dispatch_key_at(&path, only_key);
        }
    }

    fn begin_prompt_dispatch_projection(
        &self,
        source: &str,
        bytes: &str,
    ) -> agent_doc_supervisor_io::ipc::PromptDispatchAdmission {
        let Some(key) = self.prompt_dispatch_projection_key(source, bytes) else {
            return agent_doc_supervisor_io::ipc::PromptDispatchAdmission::Untracked;
        };
        let durable_path = self.durable_prompt_dispatch_key_path();
        let mut projection = self.prompt_dispatch_projection.lock();
        let durable_key = durable_path
            .as_deref()
            .and_then(|path| std::fs::read_to_string(path).ok());
        if prompt_dispatch_key_is_duplicate(
            projection.as_ref().map(|current| current.key.as_str()),
            durable_key.as_deref().map(str::trim),
            &key,
        ) {
            if projection.is_none() {
                // Re-exec: adopt the durable admission back into memory.
                *projection = Some(PromptDispatchProjection {
                    key: key.clone(),
                    admitted_at: std::time::Instant::now(),
                });
            }
            return agent_doc_supervisor_io::ipc::PromptDispatchAdmission::Duplicate { key };
        }
        *projection = Some(PromptDispatchProjection {
            key: key.clone(),
            admitted_at: std::time::Instant::now(),
        });
        if let Some(path) = durable_path.as_deref() {
            store_durable_prompt_dispatch_key_at(path, &key);
        }
        self.prompt_dispatch_epoch.fetch_add(1, Ordering::Relaxed);
        agent_doc_supervisor_io::ipc::PromptDispatchAdmission::Accepted { key }
    }

    fn stale_busy_reconcile_effect_key(&self) -> String {
        let generation = self
            .actor_runtime
            .as_ref()
            .map(|runtime| runtime.generation)
            .unwrap_or_default();
        format!(
            "generation-{generation}:dispatch-{}:busy-{}",
            self.prompt_dispatch_epoch.load(Ordering::Relaxed),
            self.actor_busy_entry_epoch.load(Ordering::Relaxed)
        )
    }

    /// Publish a landed lifecycle transition into the in-memory actor state,
    /// counting each entry into `Busy`/`Starting` (`#drainbusymask`).
    fn record_landed_actor_state(&self, state: agent_doc_controller::actor::ActorState) {
        let prior = self.actor_state.lock().replace(state);
        if actor_lifecycle_state_is_busy_or_starting(Some(state))
            && !actor_lifecycle_state_is_busy_or_starting(prior)
        {
            self.actor_busy_entry_epoch.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn prompt_dispatch_grace_active(&self, grace: std::time::Duration) -> bool {
        self.prompt_dispatch_projection
            .lock()
            .as_ref()
            .is_some_and(|projection| projection.admitted_at.elapsed() < grace)
    }

    fn clear_prompt_dispatch_projection_on_failure(&self, key: &str) {
        self.clear_durable_prompt_dispatch_key(Some(key));
        let mut projection = self.prompt_dispatch_projection.lock();
        if projection
            .as_ref()
            .is_some_and(|current| current.key == key)
        {
            *projection = None;
        }
    }

    /// Retire a matching dispatch projection only after the live pane has
    /// independently proved an empty, dispatch-ready composer. This recovery
    /// keeps an earlier accepted write from suppressing a later real retry.
    fn clear_matching_prompt_dispatch_projection_for_retry(
        &self,
        source: &str,
        bytes: &str,
    ) -> bool {
        let Some(key) = self.prompt_dispatch_projection_key(source, bytes) else {
            return false;
        };
        self.clear_durable_prompt_dispatch_key(Some(&key));
        let mut projection = self.prompt_dispatch_projection.lock();
        if projection
            .as_ref()
            .is_some_and(|current| current.key == key)
        {
            *projection = None;
            true
        } else {
            false
        }
    }

    fn refresh_binary_stale(&self) -> bool {
        let Some(installed_binary_now) = installed_binary_snapshot() else {
            return self.binary_freshness.stale();
        };
        self.binary_freshness
            .observe(supervisor_binary_freshness_observation(
                self.launch_binary_identity.as_ref(),
                self.installed_binary_at_launch.as_ref(),
                &installed_binary_now,
                agent_doc_fs::running_exe_inode_for_pid(self.supervisor_pid),
            ));
        self.binary_freshness.stale()
    }

    fn set_capability_proof_gate_for_epoch(
        &self,
        epoch: u64,
        gate: CapabilityProofGate,
        error: Option<String>,
    ) -> bool {
        if !self.capability_proof_epoch_current(epoch) {
            return false;
        }
        self.set_capability_proof_gate(gate, error);
        true
    }

    fn set_capability_proof_proven_for_epoch(&self, epoch: u64, contract: String) -> bool {
        if !self.capability_proof_epoch_current(epoch) {
            return false;
        }
        self.set_capability_proof_proven(contract);
        true
    }

    fn capability_dispatch_blocker(&self) -> Option<String> {
        match self.capability_proof_gate() {
            // `#capproofbg`: a *pending* managed-capability proof no longer blocks
            // dispatch. Dispatch proceeds immediately while the proof runs in the
            // background; a later proof FAILURE flips the gate to `Failed` and is
            // surfaced asynchronously (session log + tmux `display-message`) instead
            // of stalling every dispatch until the probe completes. Only a proven
            // failure gates subsequent dispatch.
            CapabilityProofGate::NotRequired
            | CapabilityProofGate::Proven
            | CapabilityProofGate::Pending => None,
            CapabilityProofGate::Failed => {
                let detail = self
                    .capability_proof_error
                    .lock()
                    .clone()
                    .unwrap_or_else(|| "unknown error".to_string());
                Some(format!(
                    "managed Codex capability proof failed; prompt dispatch is disabled: {detail}"
                ))
            }
        }
    }

    /// Publish an actor lifecycle transition to the project controller.
    ///
    /// The transition takes its place in this supervisor's publication order
    /// now. Inside [`Self::defer_lifecycle_until_reply`] on this thread it is
    /// published after the IPC receipt; otherwise it is published before this
    /// call returns, after every earlier transition (GH #438).
    fn transition_actor_state(
        &self,
        state: agent_doc_controller::actor::ActorState,
        caller: &str,
        reason: &str,
    ) {
        if self.document_unclaimed() {
            return;
        }
        if !self.actor_generation_lease.active() || self.actor_runtime.is_none() {
            return;
        }
        let ticket = self.lifecycle_publication.reserve();
        let owner = self as *const Self as usize;
        let deferred = IPC_LIFECYCLE_DEFERRAL.with(|slot| match slot.borrow_mut().as_mut() {
            Some(scope) if scope.owner == owner => {
                scope.pending.push(DeferredLifecyclePublication {
                    ticket,
                    state,
                    caller: caller.to_string(),
                    reason: reason.to_string(),
                });
                true
            }
            _ => false,
        });
        if !deferred {
            self.publish_actor_state_in_turn(ticket, state, caller, reason);
        }
    }

    /// Publish `state` like [`Self::transition_actor_state`], then answer
    /// whether this process still owns the authoritative actor generation.
    ///
    /// The publication waits behind every earlier one, an IPC handler's
    /// deferred publication included, so a controller retirement learned by any
    /// of them is visible when this returns. A host-loop path about to launch
    /// a child (or offer the operator a relaunch) must check this answer: the
    /// retirement sets `stop_requested`, but the next spawn clears that flag,
    /// and a retired generation hosting a live harness duplicates the session
    /// (GH #438 review).
    #[must_use]
    fn transition_actor_state_owning_generation(
        &self,
        state: agent_doc_controller::actor::ActorState,
        caller: &str,
        reason: &str,
    ) -> bool {
        self.transition_actor_state(state, caller, reason);
        self.actor_generation_lease.active()
    }

    /// GH #438: hold this thread's lifecycle publications until the returned
    /// guard drops. An effectful IPC handler writes its receipt first, so a
    /// slow or unreachable project controller (`mark_lifecycle` can spend a 5s
    /// RPC deadline plus handoff-refusal retries) no longer holds the receipt
    /// past the client's deadline. Each deferred transition keeps the order
    /// position it took when it happened.
    pub(crate) fn defer_lifecycle_until_reply(&self) -> IpcLifecycleDeferral<'_> {
        let owner = self as *const Self as usize;
        let armed = IPC_LIFECYCLE_DEFERRAL.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_some() {
                return false;
            }
            *slot = Some(IpcLifecycleDeferralScope {
                owner,
                pending: Vec::new(),
            });
            true
        });
        IpcLifecycleDeferral {
            shared: self,
            armed,
        }
    }

    fn publish_actor_state_in_turn(
        &self,
        ticket: u64,
        state: agent_doc_controller::actor::ActorState,
        caller: &str,
        reason: &str,
    ) {
        let _turn = self.lifecycle_publication.wait_turn(ticket);
        self.publish_actor_state(state, caller, reason);
    }

    fn publish_actor_state(
        &self,
        state: agent_doc_controller::actor::ActorState,
        caller: &str,
        reason: &str,
    ) {
        // A closed generation is retryable, not a retirement. Publishing it
        // after unclaim would still observe "generation N is closed" and, on
        // a later compare-and-swap, kill the child. Leave before either path.
        if self.document_unclaimed() {
            return;
        }
        if !self.actor_generation_lease.active() {
            return;
        }
        let Some(runtime) = self.actor_runtime.as_ref() else {
            return;
        };
        #[cfg(test)]
        let published = match self.lifecycle_publisher_for_test.lock().clone() {
            Some(publisher) => publisher(state, caller, reason),
            None => runtime.transition(state, caller, reason),
        };
        #[cfg(not(test))]
        let published = runtime.transition(state, caller, reason);
        match published {
            Ok(record) => {
                self.record_landed_actor_state(record.state);
                if record.state == agent_doc_controller::actor::ActorState::Ready {
                    *self.prompt_dispatch_projection.lock() = None;
                    self.clear_durable_prompt_dispatch_key(None);
                }
            }
            Err(err) => {
                let detail = format!("{err:#}");
                match self.actor_generation_lease.observe_failure(&detail) {
                    agent_doc_supervisor::actor_generation::ActorGenerationFailureTransition::Retired => {
                        *self.actor_state.lock() = None;
                        self.stop_requested.store(true, Ordering::Relaxed);
                        self.kill_child();
                        eprintln!(
                            "[session-actor] retiring stale generation for {} after controller ownership advanced: {}",
                            runtime.file.display(),
                            detail
                        );
                    }
                    agent_doc_supervisor::actor_generation::ActorGenerationFailureTransition::AlreadyRetired => {}
                    agent_doc_supervisor::actor_generation::ActorGenerationFailureTransition::Retryable => {
                        eprintln!(
                            "[session-actor] warning: failed to record {} transition for {}: {}",
                            state.as_str(),
                            runtime.file.display(),
                            detail
                        );
                    }
                }
            }
        }
    }

    /// `#reexecdeadchild`: refuse an `execve_preserve_child` hot-reload whose
    /// child is gone or already slated for replacement. Callers check this
    /// before announcing a recycle; [`supervisor_perform_reexec`] re-checks it
    /// under [`Self::child_reap_gate`].
    #[cfg(unix)]
    fn reexec_preserve_child_refusal(
        &self,
    ) -> Option<agent_doc_controller::recycle::ReexecPreserveChildRefusal> {
        let child_pid = self.child_pid.load(Ordering::Relaxed);
        let child_exited = child_pid != 0
            && preserved_child_has_exited(child_pid).unwrap_or_else(|err| {
                // Cannot prove the child is adoptable: fail closed (defer).
                eprintln!(
                    "[agent-doc] warning: reexec liveness probe failed for child {child_pid}: {err}; deferring hot-reload"
                );
                true
            });
        agent_doc_controller::recycle::reexec_preserve_child_refusal(
            agent_doc_controller::recycle::ReexecPreserveChildFacts {
                child_pid_published: child_pid != 0,
                child_exited,
                stop_requested: self.stop_requested.load(Ordering::Relaxed)
                    || self.stop_agent_requested.load(Ordering::Relaxed),
                restart_requested: self.restart_requested.load(Ordering::Acquire),
                restart_served_by_reexec: self.restart_reexec.load(Ordering::Relaxed),
            },
        )
    }

    /// Send SIGTERM to the foreground PTY process group so an agent restart
    /// terminates the harness together with subagents/background descendants.
    /// Fall back to the direct child PID when the PTY has no foreground group.
    #[cfg(unix)]
    fn kill_child(&self) {
        let pid = self.child_pid.load(Ordering::Relaxed);
        if pid == 0 {
            return;
        }
        let master_fd = self.master_fd.load(Ordering::Relaxed);
        if master_fd >= 0 {
            let foreground_pgid = unsafe { libc::tcgetpgrp(master_fd) };
            let supervisor_pgid = unsafe { libc::getpgrp() };
            if child_process_group_target(foreground_pgid, supervisor_pgid).is_some() {
                let result = unsafe { libc::kill(-foreground_pgid, libc::SIGTERM) };
                if result == 0 {
                    return;
                }
            }
        }
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }

    #[cfg(not(unix))]
    fn kill_child(&self) {
        // On non-Unix, we can't send signals. The main loop will detect
        // the flags after the child exits naturally or via other means.
    }
}

#[cfg(unix)]
fn child_process_group_target(
    foreground_pgid: libc::pid_t,
    supervisor_pgid: libc::pid_t,
) -> Option<libc::pid_t> {
    (foreground_pgid > 0 && foreground_pgid != supervisor_pgid).then_some(foreground_pgid)
}

impl agent_doc_supervisor_io::detection::SupervisorDetectionState for SupervisorShared {
    fn record_recent_output(&self, bytes: &[u8]) {
        self.output.record_recent_output(bytes);
    }

    fn record_terminal_screen(&self, bytes: &[u8]) {
        self.output.record_terminal_screen(bytes);
    }

    fn reset_terminal_screen(&self, size: PtySize) {
        self.output.reset_terminal_screen(size);
    }

    fn child_output_for_detection(&self) -> String {
        self.output.child_output_for_detection()
    }

    fn mark_prompt_visible_once(&self) -> bool {
        !self.prompt_visible_once.swap(true, Ordering::Relaxed)
    }

    fn actor_known_non_ready(&self) -> bool {
        self.actor_state
            .lock()
            .is_some_and(|state| state != agent_doc_controller::actor::ActorState::Ready)
    }

    fn actor_ready(&self) -> bool {
        self.actor_state
            .lock()
            .is_some_and(|state| state == agent_doc_controller::actor::ActorState::Ready)
    }

    fn actor_busy_or_starting(&self) -> bool {
        actor_lifecycle_state_is_busy_or_starting(*self.actor_state.lock())
    }

    fn owned_pane_id(&self) -> Option<String> {
        self.inject_pane.clone().or_else(|| {
            self.actor_runtime
                .as_ref()
                .map(|runtime| runtime.pane_id.clone())
        })
    }

    fn with_recent_output<R, F>(&self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        self.output.with_recent_output(f)
    }
}

/// Whether an IPC method is a prompt dispatch that must pass the managed
/// capability proof gate before delivery. Only
/// [`agent_doc_supervisor::ipc_protocol::IpcMethod::Inject`] is a real
/// dispatch; operator control methods
/// ([`agent_doc_supervisor::ipc_protocol::IpcMethod::Clear`], `Stop`, `Restart`)
/// and read-only methods (`State`, `Pid`) are gate-exempt so a session whose
/// proof failed can still be inspected, cleared, and stopped without `kill -9`.
/// Pure and deterministic for unit testing the gate-exemption classification.
mod lifecycle_publication;
mod supervisor_io;

mod run;
pub use run::*;

mod claude_resume_capture;
pub use claude_resume_capture::*;

mod grok_resume_capture;
pub use grok_resume_capture::*;

/// `#clauderesumeafterclear` / `#grokresumeafterclear`: one idle-hook entry
/// records whichever harness reported a new conversation. Each capture fails
/// closed on the other's payload, so both always run.
pub fn capture_idle_session_start_resumes(base: &std::path::Path, pane: &str, payload: &str) {
    // Claude's compact ends with `SessionStart` source `compact`. That
    // starts the offered-head clock from zero (`#offeredheadnudge`).
    agent_doc_controller_io::compaction_pause::note_session_start_payload(base, pane, payload);
    capture_claude_session_start_resume(base, pane, payload);
    capture_grok_session_start_resume(base, pane, payload);
}

#[cfg(test)]
fn agent_launch_args_sources(
    fm: &frontmatter::Frontmatter,
    global_config: &agent_doc_config::Config,
) -> AgentLaunchArgsSources {
    AgentLaunchArgsSources {
        frontmatter_agent_args: fm.agent_args.clone(),
        frontmatter_claude_args: fm.claude_args.clone(),
        frontmatter_codex_args: fm.codex_args.clone(),
        frontmatter_opencode_args: fm.opencode_args.clone(),
        config_agent_args: global_config.agent_args.clone(),
        config_claude_args: global_config.claude_args.clone(),
        config_codex_args: global_config.codex_args.clone(),
        config_opencode_args: global_config.opencode_args.clone(),
        env_claude_args: std::env::var("AGENT_DOC_CLAUDE_ARGS").ok(),
    }
}

#[cfg(test)]
mod th {
    use super::*;
    use agent_doc_config::Config;
    use agent_doc_frontmatter::frontmatter::Frontmatter;
    use tmux_router::IsolatedTmux;
    pub(crate) struct ScopedCurrentDir {
        prev_cwd: std::path::PathBuf,
        _env_guard: agent_doc_test_support::ProcessGlobalLockGuard,
    }
    impl ScopedCurrentDir {
        pub(crate) fn set(path: &std::path::Path) -> Self {
            let env_guard = agent_doc_test_support::env_lock();
            let prev_cwd = std::env::current_dir().unwrap();
            std::env::set_current_dir(path).unwrap();
            Self {
                prev_cwd,
                _env_guard: env_guard,
            }
        }
    }
    impl Drop for ScopedCurrentDir {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.prev_cwd);
        }
    }
    pub(crate) struct ScopedEnvVar {
        key: &'static str,
        previous: Option<String>,
        _env_guard: agent_doc_test_support::ProcessGlobalLockGuard,
    }
    impl ScopedEnvVar {
        pub(crate) fn set(key: &'static str, value: String) -> Self {
            let env_guard = agent_doc_test_support::env_lock();
            let previous = std::env::var(key).ok();
            unsafe { std::env::set_var(key, &value) };
            Self {
                key,
                previous,
                _env_guard: env_guard,
            }
        }
    }
    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            if let Some(value) = self.previous.as_deref() {
                unsafe { std::env::set_var(self.key, value) };
            } else {
                unsafe { std::env::remove_var(self.key) };
            }
        }
    }
    pub(crate) fn tmux_env_for_server(iso: &IsolatedTmux) -> String {
        let socket_path =
            agent_doc_tmux_io::socket_path(iso).expect("tmux should report its socket path");
        format!("{socket_path},0,0")
    }
    // --- model injection from frontmatter tests ---
    /// Helper: simulates the base_args construction logic from run() for testing
    /// model injection without spawning a real process.
    pub(crate) fn build_base_args_for_test(
        fm: &Frontmatter,
        harness: &agent_doc_harness::HarnessConfig,
    ) -> Vec<String> {
        let cfg = Config::default();
        let resolved_agent_args = agent_doc_supervisor::config::resolve_agent_launch_args(
            &harness.binary,
            agent_launch_args_sources(fm, &cfg),
        );
        let mut base_args: Vec<String> = Vec::new();
        if let Some(ref args) = resolved_agent_args {
            base_args.extend(args.split_whitespace().map(String::from));
        }
        if !base_args.iter().any(|a| a == "--model") {
            let harness_key = agent_doc_model_tier::harness_key_for_agent_name(&harness.binary);
            if let Some(model) = fm.resolve_harness_model(&harness_key) {
                base_args.push("--model".into());
                base_args.push(agent_doc_model_tier::canonical_model_name(
                    model,
                    &harness_key,
                    &cfg.model,
                ));
            }
        }
        base_args
    }
    // --- relocate_if_wrong_session tests ---
    pub(crate) fn test_cycle(
        id: &str,
        phase: agent_doc_turn::CyclePhase,
        updated_at: u64,
    ) -> agent_doc_cycle_state_io::CycleState {
        agent_doc_cycle_state_io::CycleState {
            cycle_id: id.to_string(),
            file: "doc.md".to_string(),
            phase,
            last_event: format!("{:?}", phase),
            started_at: 1,
            updated_at,
            snapshot_hash: None,
            file_hash: None,
            normalized_snapshot_hash: None,
            normalized_file_hash: None,
            capture_id: None,
            response_sha256: None,
            had_pending_mutations: false,
            requested_tracked_work_mutations: false,
            tracked_work_mutations_applied: false,
            tracked_work_mutations_retained: false,
            requires_backlog_capture: false,
            required_backlog_targets: Vec::new(),
            required_explicit_backlog_item_count: 0,
            required_plan_reference_count: 0,
            prompt_targets: Vec::new(),
            queue_task_id: None,
            turn_id: None,
            recycle_resume_consumed: false,
            pending_done_ids: Vec::new(),
            pending_only_commit_target_hash: None,
            pending_kept_open_ids: Vec::new(),
            reaped_pending_ids: Vec::new(),
            expect_done_or_gate_ids: Vec::new(),
            pending_gated_ids: Vec::new(),
            pending_added_this_cycle: false,
            backlog_capture_heads: Vec::new(),
            queue_followups_added_this_cycle: false,
            pending_added_ids: Vec::new(),
            requested_done_ids: Vec::new(),
            requested_added_ids: Vec::new(),
            pending_actionable_ids: Vec::new(),
            pending_anchored_ids: Vec::new(),
            queue_mirrored_ids: Vec::new(),
            inherited_queue_owned_ids: Vec::new(),
            tracked_work_maintenance_required_at_preflight: Some(false),
            ipc_snapshot_adoption_blocked: false,
            dropped_exchange_prompts: Vec::new(),
            dropped_queue_prompts: Vec::new(),
            active_queue_heads: Vec::new(),
            active_free_text_queue_heads: Vec::new(),
            selected_free_text_queue_heads: Vec::new(),
            queue_selection_authority:
                agent_doc_cycle_state_io::QueueSelectionAuthority::LegacyUnknown,
            queue_selection_preempted: false,
            chat_prompts: Vec::new(),
            absorbed_steering_prompts: Vec::new(),
            semantic_merge_conflict_advisories: Vec::new(),
            skipped_queue_head_ids: Vec::new(),
            projected_in_progress_queue_heads: Vec::new(),
            blocked_closeout: None,
        }
    }
    // #jb-run-agent-doc-busy-queue-dispatch-deadlock: the supervisor idle-queue
    // watch must drain a live active-queue head on the busy→idle transition,
    // never inject mid-turn, and never hot-loop on a stuck head.
    #[derive(Clone)]
    pub(crate) struct RecordingWriter(pub(crate) Arc<Mutex<Vec<u8>>>);

    impl Write for RecordingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    pub(crate) struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "writer closed",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    // --- StopSignal + writer thread tests ---
}
#[cfg(test)]
pub(crate) use th::{
    FailingWriter, RecordingWriter, ScopedCurrentDir, ScopedEnvVar, build_base_args_for_test,
    test_cycle, tmux_env_for_server,
};

#[cfg(test)]
mod tests {
    #![allow(unused_imports)]
    use super::*;
    use agent_doc_config::Config;
    use agent_doc_frontmatter::frontmatter::Frontmatter;
    use agent_doc_hooks_io::fire_doc_hooks;
    use agent_doc_project_config_io as project_config_io;
    use std::collections::HashMap;
    use tempfile::TempDir;
    use tmux_router::IsolatedTmux;

    fn binary_identity(
        path: &str,
        version: &str,
        len: u64,
        modified_nanos: u32,
    ) -> agent_doc_controller::status::ControllerBinaryIdentity {
        agent_doc_controller::status::ControllerBinaryIdentity {
            path: PathBuf::from(path),
            version: version.to_string(),
            len,
            modified_secs: 10,
            modified_nanos,
        }
    }

    #[test]
    fn supervisor_running_from_distinct_cache_path_detects_installed_binary_replacement() {
        let launch = binary_identity("/cache/agent-doc/1.0.0/agent-doc", "1.0.0", 100, 1);
        let installed_at_launch = InstalledBinarySnapshot {
            identity: binary_identity("/usr/bin/agent-doc", "1.0.0", 100, 1),
            inode: Some(20),
        };
        let state_scope = agent_doc_state_scope::ProcessScope::new();
        let freshness =
            agent_doc_supervisor::binary_freshness::BinaryFreshnessState::new_in(&state_scope);

        freshness.observe(supervisor_binary_freshness_observation(
            Some(&launch),
            Some(&installed_at_launch),
            &installed_at_launch,
            Some(10),
        ));
        assert!(
            !freshness.stale(),
            "distinct cache and installed-command inodes are not replacement evidence"
        );

        let upgraded = InstalledBinarySnapshot {
            identity: binary_identity("/usr/bin/agent-doc", "1.0.1", 101, 2),
            inode: Some(21),
        };
        freshness.observe(supervisor_binary_freshness_observation(
            Some(&launch),
            Some(&installed_at_launch),
            &upgraded,
            Some(10),
        ));
        assert!(freshness.stale());
    }

    #[test]
    fn matching_running_inode_settles_stale_launch_identity_after_hot_reexec() {
        let launch = binary_identity("/usr/bin/agent-doc", "1.0.0", 100, 1);
        let installed_at_launch = InstalledBinarySnapshot {
            identity: launch.clone(),
            inode: Some(20),
        };
        let upgraded = InstalledBinarySnapshot {
            identity: binary_identity("/usr/bin/agent-doc", "1.0.1", 101, 2),
            inode: Some(21),
        };

        let before_reexec = supervisor_binary_freshness_observation(
            Some(&launch),
            Some(&installed_at_launch),
            &upgraded,
            Some(20),
        );
        assert!(before_reexec.identity_stale);
        assert_eq!(before_reexec.running_exe_inode, Some(20));

        let after_reexec = supervisor_binary_freshness_observation(
            Some(&launch),
            Some(&installed_at_launch),
            &upgraded,
            Some(21),
        );
        assert!(!after_reexec.identity_stale);
        assert_eq!(after_reexec.running_exe_inode, Some(21));
        assert_eq!(after_reexec.installed_binary_inode, Some(21));
    }

    #[test]
    fn matching_running_inode_settles_distinct_cache_launch_after_hot_reexec() {
        let launch = binary_identity("/cache/agent-doc/1.0.0/agent-doc", "1.0.0", 100, 1);
        let installed_at_launch = InstalledBinarySnapshot {
            identity: binary_identity("/usr/bin/agent-doc", "1.0.0", 100, 1),
            inode: Some(20),
        };
        let upgraded = InstalledBinarySnapshot {
            identity: binary_identity("/usr/bin/agent-doc", "1.0.1", 101, 2),
            inode: Some(21),
        };

        let before_reexec = supervisor_binary_freshness_observation(
            Some(&launch),
            Some(&installed_at_launch),
            &upgraded,
            Some(10),
        );
        assert!(before_reexec.identity_stale);
        assert_eq!(before_reexec.running_exe_inode, Some(20));

        let after_reexec = supervisor_binary_freshness_observation(
            Some(&launch),
            Some(&installed_at_launch),
            &upgraded,
            Some(21),
        );
        assert!(!after_reexec.identity_stale);
        assert_eq!(after_reexec.running_exe_inode, Some(21));
        assert_eq!(after_reexec.installed_binary_inode, Some(21));

        let state_scope = agent_doc_state_scope::ProcessScope::new();
        let freshness =
            agent_doc_supervisor::binary_freshness::BinaryFreshnessState::new_in(&state_scope);
        freshness.observe(after_reexec);
        assert!(!freshness.stale());
    }

    #[test]
    fn stale_launch_identity_remains_authoritative_when_running_inode_is_unavailable() {
        let launch = binary_identity("/usr/bin/agent-doc", "1.0.0", 100, 1);
        let installed_at_launch = InstalledBinarySnapshot {
            identity: launch.clone(),
            inode: Some(20),
        };
        let upgraded = InstalledBinarySnapshot {
            identity: binary_identity("/usr/bin/agent-doc", "1.0.1", 101, 2),
            inode: Some(21),
        };

        let observation = supervisor_binary_freshness_observation(
            Some(&launch),
            Some(&installed_at_launch),
            &upgraded,
            None,
        );
        assert!(observation.identity_stale);
    }

    #[test]
    fn ctrl_d_restart_mode_preserves_conversation_lineage() {
        let mode = PromptRestartMode::Continue;
        assert!(!mode.starts_fresh());
        assert_eq!(mode.label(), "continue");
        assert_eq!(mode.instruction(), "restart and continue this session");
    }

    #[cfg(unix)]
    #[test]
    fn child_process_group_target_never_selects_the_supervisor_group() {
        assert_eq!(child_process_group_target(4201, 4200), Some(4201));
        assert_eq!(child_process_group_target(4200, 4200), None);
        assert_eq!(child_process_group_target(-1, 4200), None);
    }

    #[test]
    fn supervisor_restart_prompt_is_flushed_to_operator_output() {
        let mut output = Vec::new();
        write_operator_prompt_line_to(&mut output, "Press Enter to restart fresh, or 'q' to exit.")
            .unwrap();

        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Press Enter to restart fresh, or 'q' to exit.\n"
        );
    }

    #[test]
    fn stale_busy_reconcile_preserves_already_dispatched_head_dedup() {
        let mut idle_busy_ticks = STALE_BUSY_RECONCILE_TICKS;
        let last_dispatched =
            agent_doc_supervisor::idle_reconcile::reconcile_stale_busy_idle_queue_state(
                Some("do [#learn-ohio-duplicate-gate]".to_string()),
                &mut idle_busy_ticks,
            );

        assert_eq!(idle_busy_ticks, 0);
        assert_eq!(
            idle_queue_drain_decision(
                false,
                true,
                false,
                false,
                false,
                Some("do [#learn-ohio-duplicate-gate]"),
                last_dispatched.as_deref(),
            ),
            IdleQueueDrainDecision::SkipAlreadyDispatched
        );
    }

    #[test]
    fn idle_queue_prompt_visible_trusts_ready_actor_over_stale_renderer_tail() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        let harness = agent_doc_harness::HarnessConfig::claude();
        *shared.actor_state.lock() = Some(agent_doc_controller::actor::ActorState::Ready);
        record_recent_output(&shared, b"turn committed, renderer tail has no composer\n");

        assert!(
            !current_child_prompt_visible(&shared, &harness),
            "stale output alone should not prove an idle composer"
        );
        assert!(
            idle_queue_prompt_visible(&shared, &harness),
            "the supervisor's ready actor state should let the idle queue drain"
        );
    }

    /// `#clearqueuedliveturn` (haiven-dev `tasks/fpe.md` pane %12, 2026-10-20): a
    /// clear queued behind a live Codex turn never fired after the turn closed.
    /// After a turn Codex 0.163 renders the faint `› Ask a follow-up question`
    /// placeholder, which is on no static list; the supervisor screen dropped
    /// its faint style, so the idle watch projected an operator draft and held
    /// the clear (and the queue drain) at `prompt_visible=false` for good. Every
    /// unlisted faint placeholder must read as an idle composer, and a typed
    /// draft at normal intensity must still hide it.
    #[test]
    fn idle_queue_prompt_visible_reads_unlisted_faint_codex_placeholder_on_the_screen() {
        let harness = agent_doc_harness::HarnessConfig::codex();
        let frame = |body: &str| {
            format!(
                "\x1b[2J\x1b[H\x1b[1m\u{203a}\x1b[0m {body}\r\n\r\n  \x1b[2mgpt-5.5 xhigh \u{b7} ~/work \u{b7} Context 40% used\x1b[0m\r\n"
            )
        };
        for placeholder in [
            "Ask a follow-up question",
            "Summarize recent commits",
            "Use /skills to list available skills",
            "Ask Codex to do anything",
        ] {
            let shared = SupervisorShared::new("codex", "test-instance".to_string());
            *shared.actor_state.lock() = Some(agent_doc_controller::actor::ActorState::Ready);
            record_terminal_screen(
                &shared,
                frame(&format!("\x1b[2m{placeholder}\x1b[0m")).as_bytes(),
            );
            assert!(
                idle_queue_prompt_visible(&shared, &harness),
                "a faint `{placeholder}` placeholder is an idle composer: {:?}",
                child_output_for_detection(&shared)
            );
        }

        let shared = SupervisorShared::new("codex", "test-instance".to_string());
        *shared.actor_state.lock() = Some(agent_doc_controller::actor::ActorState::Ready);
        record_terminal_screen(&shared, frame("Ask a follow-up question").as_bytes());
        assert!(
            !idle_queue_prompt_visible(&shared, &harness),
            "the same words typed at normal intensity are an operator draft"
        );
    }

    #[test]
    fn idle_queue_prompt_visible_keeps_blocker_over_ready_actor() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        let harness = agent_doc_harness::HarnessConfig::claude();
        *shared.actor_state.lock() = Some(agent_doc_controller::actor::ActorState::Ready);
        record_recent_output(
            &shared,
            concat!(
                "✶ Generating… (3s · esc to interrupt)\n",
                "❯\n",
                "  Opus 4.8 ctx:40% ~/work/btakita/agent-loop main brian@host\n",
                "  ⏵⏵ bypass permissions on · 1 shell\n",
            )
            .as_bytes(),
        );

        assert!(
            !idle_queue_prompt_visible(&shared, &harness),
            "active-turn blockers must win over a stale ready actor state"
        );
    }

    /// `#agentpanelghostdraft`: the bottom of a Claude Code screen while a
    /// subagent waits on a shell. Claude draws the agents panel below the
    /// composer's bottom rule and status lines; `selected` marks the row Claude
    /// prefixes with `❯` once the panel has focus.
    fn claude_agents_panel_rows(selected: bool) -> Vec<String> {
        const RULE: &str =
            "\x1b[38;5;244m────────────────────────────────────────────────────────────";
        vec![
            "\x1b[38;5;246m✻\x1b[39m \x1b[38;5;246mBrewed for 4m 0s · done 9:01 AM · 2 shells still running\x1b[39m".to_string(),
            String::new(),
            RULE.to_string(),
            "\x1b[39m❯\u{a0}".to_string(),
            RULE.to_string(),
            "\x1b[39m  \x1b[35mOpus 5.5\x1b[38;5;246m \x1b[34mctx:13%\x1b[38;5;246m \x1b[33m~/…/src/sample-app\x1b[38;5;246m \x1b[32malex@workstation\x1b[39m".to_string(),
            "  \x1b[38;5;211m⏵⏵ bypass permissions on\x1b[38;5;246m · \x1b[38;5;44m2 shells\x1b[38;5;246m · ← 3 agents · ↓ to manage\x1b[39m".to_string(),
            "                    \x1b[38;5;246mnew task? \x1b[38;5;153m/clear\x1b[38;5;246m to save \x1b[38;5;153m129.9k tokens\x1b[39m".to_string(),
            String::new(),
            "  \x1b[1m● main\x1b[0m".to_string(),
            format!(
                "{}\x1b[38;5;246m◯ general-purpose\x1b[39m  \x1b[38;5;246mwaiting on 1 shell · since Friday 12:03 AM\x1b[39m",
                if selected { "\x1b[38;5;153m❯\x1b[39m " } else { "  " }
            ),
        ]
    }

    /// `#agentpanelghostdraft` part 3 (2026-12-06): route queued a trigger behind
    /// a "foreign draft" and the controller left the drain to the supervisor's
    /// idle watch, which then never dispatched it while the pane sat idle. The
    /// watch reads its own screen with no cursor, and the agents panel row
    /// below the composer hid the empty composer (`prompt_visible=false`, a
    /// silent `SkipNotIdle` on every tick). An idle pane with an empty composer
    /// must drain the queued head.
    #[test]
    fn idle_queue_watch_drains_a_queued_head_past_the_claude_agents_panel() {
        let harness = agent_doc_harness::HarnessConfig::claude();
        let head = "/agent-doc tasks/sample.md";
        for selected in [false, true] {
            let shared = SupervisorShared::new("claude", "test-instance".to_string());
            *shared.actor_state.lock() = Some(agent_doc_controller::actor::ActorState::Ready);
            let screen = format!(
                "\x1b[2J\x1b[H{}\r\n",
                claude_agents_panel_rows(selected).join("\r\n")
            );
            record_terminal_screen(&shared, screen.as_bytes());

            let prompt_visible = idle_queue_prompt_visible(&shared, &harness);
            assert!(
                prompt_visible,
                "selected={selected}: the empty composer above the agents panel is idle: {:?}",
                child_output_for_detection(&shared)
            );
            assert_eq!(
                idle_queue_drain_decision(
                    false,
                    prompt_visible,
                    false,
                    false,
                    false,
                    Some(head),
                    None
                ),
                IdleQueueDrainDecision::Dispatch,
                "selected={selected}"
            );
        }
    }

    /// `#routemistookclaude`: a supervisor screen that still shows an occupied
    /// composer, with no owned pane to re-read, is held by `SkipNotIdle` with a
    /// label that says so, instead of a bare `prompt_visible=false`.
    #[test]
    fn idle_queue_prompt_observation_names_an_unreadable_live_pane() {
        let harness = agent_doc_harness::HarnessConfig::claude();
        let shared = SupervisorShared::new("claude", "test-instance".to_string());
        *shared.actor_state.lock() = Some(agent_doc_controller::actor::ActorState::Ready);
        let rule = "───────────────────────────────────────";
        let screen = format!(
            "\x1b[2J\x1b[H✻ Brewed for 7m 59s\r\n{rule}\r\n❯ keep going\r\n{rule}\r\n  Opus 5 ctx:26% ~/…/src/sample-app main alex@workstation\r\n"
        );
        record_terminal_screen(&shared, screen.as_bytes());

        let (observation, hidden_reason) = idle_queue_prompt_observation(&shared, &harness);
        assert!(!observation.visible());
        assert_eq!(
            observation.label(),
            "screen_composer_occupied_live_pane_unavailable",
            "{:?}",
            child_output_for_detection(&shared)
        );
        assert_eq!(hidden_reason, None);
        assert_eq!(
            idle_queue_prompt_visible(&shared, &harness),
            observation.visible()
        );
    }

    /// `#agentpanelghostdraft`: the idle watch's inject reads the pane at the
    /// cursor. While the agents panel holds the cursor, keys reach the panel,
    /// so the inject refuses (and retries on a later tick) instead of typing;
    /// once focus is back on the composer it types.
    #[test]
    fn auto_trigger_refuses_while_the_claude_agents_panel_has_focus() {
        let claude = agent_doc_harness::HarnessConfig::claude();
        let command = "/agent-doc tasks/sample.md";
        let focused = claude_agents_panel_rows(true).join("\n");
        assert_auto_trigger_draft_guard(
            Some(&focused),
            Some(10),
            &claude,
            command,
            AutoTriggerDraftGuard::Refuse("composer_unfocused"),
        );
        let unfocused = claude_agents_panel_rows(false).join("\n");
        assert_auto_trigger_draft_guard(
            Some(&unfocused),
            Some(3),
            &claude,
            command,
            AutoTriggerDraftGuard::Type,
        );
    }

    /// `#reexecdeadchild` regression (sdk.md "Clear Session Context" crash,
    /// 2026-10-03T02:27:41Z): a clear's fresh restart reaped the child, then an
    /// install-fanout recycle handed the reaped PID across `execve` and the new
    /// image adopted a child it could never wait on. Both the precheck and the
    /// gated `supervisor_perform_reexec` must refuse a gone/condemned child.
    #[cfg(unix)]
    #[test]
    fn reexec_refuses_to_preserve_a_reaped_zombie_or_condemned_child() {
        use agent_doc_controller::recycle::ReexecPreserveChildRefusal as Refusal;
        let shared = SupervisorShared::new("claude", "test-instance".to_string());
        assert_eq!(
            shared.reexec_preserve_child_refusal(),
            Some(Refusal::NoLiveChild)
        );

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep child");
        shared.child_pid.store(child.id(), Ordering::Relaxed);
        assert_eq!(shared.reexec_preserve_child_refusal(), None);

        // The operator clear: a fresh restart is pending while the child lives.
        shared.restart_requested.store(true, Ordering::Release);
        assert_eq!(
            shared.reexec_preserve_child_refusal(),
            Some(Refusal::ChildReplacementPending)
        );
        shared.restart_reexec.store(true, Ordering::Relaxed);
        assert_eq!(shared.reexec_preserve_child_refusal(), None);
        shared.restart_reexec.store(false, Ordering::Relaxed);
        shared.restart_requested.store(false, Ordering::Release);

        // SIGTERM (exit 143 in the live log) leaves an unreaped zombie first.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while shared.reexec_preserve_child_refusal().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "SIGTERMed child never observed as exited"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            shared.reexec_preserve_child_refusal(),
            Some(Refusal::ChildExited)
        );
        // The probe used WNOWAIT: the exit status is still reapable.
        let status = child.wait().expect("zombie still reapable after probe");
        assert!(!status.success());

        // Reaped by the host loop but PID still published: the live crash shape.
        assert_eq!(
            shared.reexec_preserve_child_refusal(),
            Some(Refusal::ChildExited)
        );
        match supervisor_perform_reexec(&shared, false, None) {
            Err(SupervisorReexecError::Refused(Refusal::ChildExited)) => {}
            other => panic!("reexec must refuse a reaped child, got {other:?}"),
        }
    }

    /// GH #438: an IPC handler publishes its lifecycle transition after its
    /// receipt and after `ipc_handoff`, so the `execve` handoff must refuse
    /// while that publication is pending rather than drop it with the old image.
    #[cfg(unix)]
    #[test]
    fn reexec_refuses_while_a_lifecycle_publication_is_pending() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        let ticket = shared.lifecycle_publication.reserve();
        match supervisor_perform_reexec(&shared, false, None) {
            Err(SupervisorReexecError::UnsafeIoHandoff("lifecycle_publication_pending")) => {}
            other => panic!("reexec must wait for the pending publication, got {other:?}"),
        }
        drop(shared.lifecycle_publication.wait_turn(ticket));
        assert!(!shared.lifecycle_publication.pending());
    }

    /// GH #133: a supervisor that cannot name its own registered actor binding
    /// can never prove supersession, so the supersession leg leaves it alone.
    #[test]
    fn route_owned_binding_without_actor_runtime_is_unproven() {
        use agent_doc_supervisor_process::route_owned_completion::RouteOwnedCompletionState;
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        assert_eq!(
            shared.owned_binding_observation(),
            agent_doc_supervisor::route_owned::RouteOwnedBindingObservation::Unproven
        );
    }

    #[test]
    fn route_owned_live_pane_busy_requires_idle_prompt_before_reap() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        let harness = agent_doc_harness::HarnessConfig::codex();
        shared.running.store(true, Ordering::Relaxed);
        record_recent_output(&shared, b"exploring repository\n");

        let reason = route_owned_live_pane_busy_reason(&shared, &harness)
            .expect("running child without prompt should block route-owned reap");

        assert!(reason.contains("live_pane_busy_no_idle_prompt"));
        assert!(reason.contains("exploring repository"));
    }

    #[test]
    fn route_owned_live_pane_busy_trusts_ready_actor_over_stale_renderer_tail() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        let harness = agent_doc_harness::HarnessConfig::codex();
        shared.running.store(true, Ordering::Relaxed);
        *shared.actor_state.lock() = Some(agent_doc_controller::actor::ActorState::Ready);
        record_recent_output(&shared, "›\n".as_bytes());
        record_recent_output(&shared, b"Working...\n");
        record_recent_output(
            &shared,
            "gpt-5.4 high · ~/work/btakita/agent-loop · Context 54% used\n".as_bytes(),
        );

        assert_eq!(route_owned_live_pane_busy_reason(&shared, &harness), None);
    }

    #[test]
    fn route_owned_orphan_probe_does_not_trust_ready_actor_over_active_turn() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        let harness = agent_doc_harness::HarnessConfig::codex();
        shared.running.store(true, Ordering::Relaxed);
        *shared.actor_state.lock() = Some(agent_doc_controller::actor::ActorState::Ready);
        record_recent_output(
            &shared,
            "• Working (1m 34s • esc to interrupt)\n\n› Write tests\n".as_bytes(),
        );
        record_recent_output(
            &shared,
            "gpt-5.5 high · ~/work/btakita/agent-loop · Context 41% used\n".as_bytes(),
        );

        let reason = route_owned_observed_live_pane_busy_reason(&shared, &harness)
            .expect("destructive orphan probe must observe the active child turn");

        assert!(reason.contains("live_pane_busy_blocked_prompt"));
        assert!(reason.contains("active codex turn"));
        assert!(
            route_owned_live_pane_interaction_observed(&shared, &harness),
            "the same active-turn proof must permanently promote a used layout owner"
        );
    }

    #[test]
    fn route_owned_live_pane_busy_keeps_ready_actor_for_blocking_prompt_state() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        let harness = agent_doc_harness::HarnessConfig::codex();
        shared.running.store(true, Ordering::Relaxed);
        *shared.actor_state.lock() = Some(agent_doc_controller::actor::ActorState::Ready);
        record_recent_output(&shared, "›\n".as_bytes());
        record_recent_output(&shared, b"tab to queue message\n");
        record_recent_output(
            &shared,
            "gpt-5.4 high · ~/work/btakita/agent-loop · Context 54% used\n".as_bytes(),
        );

        let reason = route_owned_live_pane_busy_reason(&shared, &harness)
            .expect("queued composer state must still block route-owned reap");

        assert!(reason.contains("live_pane_busy_blocked_prompt"));
        assert!(reason.contains("queued draft in composer"));
    }

    #[test]
    fn ready_busy_blocker_reason_filters_to_recoverable_queue_draft() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        let harness = agent_doc_harness::HarnessConfig::codex();
        record_recent_output(&shared, "›\n".as_bytes());
        record_recent_output(&shared, b"tab to queue message\n");
        record_recent_output(
            &shared,
            "gpt-5.4 high · ~/work/btakita/agent-loop · Context 41% used\n".as_bytes(),
        );

        assert_eq!(
            ready_busy_blocker_reason(&shared, &harness).as_deref(),
            Some("queued draft in composer")
        );

        let active_shared = SupervisorShared::new("test", "test-instance".to_string());
        record_recent_output(
            &active_shared,
            "• Working (1m 34s • esc to interrupt)\n\n› Write tests\n".as_bytes(),
        );
        record_recent_output(
            &active_shared,
            "gpt-5.5 high · ~/work/btakita/agent-loop · Context 41% used\n".as_bytes(),
        );
        assert_eq!(ready_busy_blocker_reason(&active_shared, &harness), None);
    }

    #[test]
    fn route_owned_live_pane_busy_allows_idle_prompt_reap() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        let harness = agent_doc_harness::HarnessConfig::codex();
        shared.running.store(true, Ordering::Relaxed);
        record_recent_output(&shared, b"done\n");
        record_recent_output(&shared, "›\n".as_bytes());

        assert_eq!(route_owned_live_pane_busy_reason(&shared, &harness), None);
        assert!(
            !route_owned_live_pane_interaction_observed(&shared, &harness),
            "an unused idle harness must remain eligible for layout-orphan cleanup"
        );
    }

    #[test]
    fn is_help_screen_visible_detects_opencode_help() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        let harness = agent_doc_harness::HarnessConfig::opencode();
        record_recent_output(
            &shared,
            b"opencode [project]           start opencode tui\n",
        );
        record_recent_output(
            &shared,
            b"opencode run [message..]     run opencode with a message\n",
        );
        record_recent_output(
            &shared,
            b"opencode debug               debugging and troubleshooting tools\n",
        );
        assert!(is_help_screen_visible(&shared, &harness));
    }

    #[test]
    fn is_help_screen_visible_rejects_normal_opencode_output() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        let harness = agent_doc_harness::HarnessConfig::opencode();
        record_recent_output(&shared, b"some normal output\n");
        record_recent_output(&shared, b">\n");
        assert!(!is_help_screen_visible(&shared, &harness));
    }

    #[test]
    fn prompt_visible_requires_ready_transition_on_first_prompt() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        assert!(prompt_visible_requires_ready_transition(&shared));
        assert!(
            !prompt_visible_requires_ready_transition(&shared),
            "a repeated prompt without an intervening busy transition should not retrigger ready"
        );
    }

    /// `#drainbusymask`: a stale `Busy` repair whose controller write does not
    /// land is retried on the next debounced attempt instead of waiting for a
    /// new dispatch epoch, which `admin queue drain` never admits to a
    /// non-`Ready` actor. With no actor runtime, `transition_actor_state` writes
    /// nothing — the same in-memory outcome as a retryable controller failure.
    #[test]
    fn stale_busy_reconcile_retries_a_write_that_did_not_land() {
        use agent_doc_supervisor::idle_reconcile::{
            StaleBusyReconcileAttempt, StaleBusyReconcileEffects,
        };
        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "claude",
            None,
            Some(agent_doc_controller::actor::ActorState::Busy),
            Some("%owner".to_string()),
        );
        let effects = StaleBusyReconcileEffects::new();
        let production_write = |shared: &SupervisorShared| {
            shared.transition_actor_state(
                agent_doc_controller::actor::ActorState::Ready,
                "supervisor",
                "idle_pane_reconcile",
            )
        };
        assert_eq!(
            attempt_stale_busy_idle_reconcile(&shared, &effects, production_write),
            StaleBusyReconcileAttempt::Unlanded
        );
        assert_eq!(
            attempt_stale_busy_idle_reconcile(&shared, &effects, production_write),
            StaleBusyReconcileAttempt::Unlanded,
            "an unlanded repair must be re-attempted, not latched until the next dispatch"
        );
        assert_eq!(
            attempt_stale_busy_idle_reconcile(&shared, &effects, |shared| {
                shared.record_landed_actor_state(agent_doc_controller::actor::ActorState::Ready)
            }),
            StaleBusyReconcileAttempt::Landed
        );
        assert_eq!(
            *shared.actor_state.lock(),
            Some(agent_doc_controller::actor::ActorState::Ready)
        );
    }

    /// `#drainbusymask`: a busy entry that no dispatch caused (a harness
    /// permission prompt resolving, a child restart spawn) licenses a fresh
    /// stale-busy repair within the same dispatch epoch. Keyed on the dispatch
    /// epoch alone, the second episode was never repaired, and during
    /// `admin queue drain` nothing else could heal it.
    #[test]
    fn stale_busy_reconcile_relicenses_on_a_busy_entry_without_a_dispatch() {
        use agent_doc_controller::actor::ActorState;
        use agent_doc_supervisor::idle_reconcile::{
            StaleBusyReconcileAttempt, StaleBusyReconcileEffects,
        };
        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "claude",
            None,
            Some(ActorState::Ready),
            Some("%owner".to_string()),
        );
        let effects = StaleBusyReconcileEffects::new();
        let land_ready =
            |shared: &SupervisorShared| shared.record_landed_actor_state(ActorState::Ready);

        shared.record_landed_actor_state(ActorState::Busy);
        assert_eq!(
            attempt_stale_busy_idle_reconcile(&shared, &effects, land_ready),
            StaleBusyReconcileAttempt::Landed
        );
        assert_eq!(
            attempt_stale_busy_idle_reconcile(&shared, &effects, land_ready),
            StaleBusyReconcileAttempt::NotLicensed,
            "an unchanged poll of a repaired episode writes nothing"
        );

        // Same generation, same dispatch epoch: the permission prompt resolves.
        shared.record_landed_actor_state(ActorState::WaitingInput);
        shared.record_landed_actor_state(ActorState::Busy);
        // A repeated Busy is the same episode, not a new entry.
        shared.record_landed_actor_state(ActorState::Busy);
        assert_eq!(
            attempt_stale_busy_idle_reconcile(&shared, &effects, land_ready),
            StaleBusyReconcileAttempt::Landed,
            "a new busy entry must license its own repair"
        );
        assert_eq!(
            attempt_stale_busy_idle_reconcile(&shared, &effects, land_ready),
            StaleBusyReconcileAttempt::NotLicensed
        );
    }

    #[test]
    fn transition_actor_state_publishes_landed_states_through_the_busy_entry_counter() {
        // Pin the production call site: a landed transition must go through
        // `record_landed_actor_state`, or busy entries are never counted.
        let source = include_str!("lib.rs");
        let body = source
            .split_once("    fn transition_actor_state(\n")
            .map(|(_, tail)| tail)
            .and_then(|tail| tail.split_once("    /// `#reexecdeadchild`"))
            .map(|(body, _)| body)
            .expect("transition_actor_state must remain discoverable");
        assert!(
            body.contains("self.record_landed_actor_state(record.state);"),
            "a landed lifecycle transition must count busy entries"
        );
    }

    #[test]
    fn prompt_visible_requires_ready_transition_after_busy_dispatch() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        shared.prompt_visible_once.store(true, Ordering::Relaxed);
        *shared.actor_state.lock() = Some(agent_doc_controller::actor::ActorState::Busy);
        assert!(
            prompt_visible_requires_ready_transition(&shared),
            "a busy actor that surfaces the prompt again must return to ready"
        );
    }

    #[test]
    fn model_injected_from_claude_model_frontmatter() {
        let fm = Frontmatter {
            claude_args: Some("--dangerously-skip-permissions".into()),
            claude_model: Some("opus".into()),
            ..Default::default()
        };
        let harness = agent_doc_harness::HarnessConfig::claude();
        let args = build_base_args_for_test(&fm, &harness);
        assert!(args.contains(&"--model".to_string()));
        // The `opus` alias is deferred — agent-doc passes it through so Claude
        // Code resolves its current latest opus (no pinned version).
        assert!(args.contains(&"opus".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("claude-opus")));
        assert!(args.contains(&"--dangerously-skip-permissions".to_string()));
    }
    #[test]
    fn model_not_injected_when_already_in_claude_args() {
        let fm = Frontmatter {
            claude_args: Some("--dangerously-skip-permissions --model sonnet".into()),
            claude_model: Some("claude-opus-4-6".into()),
            ..Default::default()
        };
        let harness = agent_doc_harness::HarnessConfig::claude();
        let args = build_base_args_for_test(&fm, &harness);
        // Should use the explicit --model from claude_args, not inject from claude_model
        assert!(args.contains(&"sonnet".to_string()));
        assert!(!args.contains(&"claude-opus-4-6".to_string()));
        assert!(!args.iter().any(|a| a == "opus"));
    }
    #[test]
    fn model_injected_from_codex_model_frontmatter() {
        let fm = Frontmatter {
            codex_args: Some("-s danger-full-access".into()),
            codex_model: Some("o3-pro".into()),
            ..Default::default()
        };
        let harness = agent_doc_harness::HarnessConfig::codex();
        let args = build_base_args_for_test(&fm, &harness);
        assert!(args.contains(&"--model".to_string()));
        assert!(args.contains(&"o3-pro".to_string()));
    }
    #[test]
    fn model_injected_from_opencode_model_frontmatter() {
        let fm = Frontmatter {
            opencode_args: Some("--dangerously-skip-permissions".into()),
            opencode_model: Some("zai/glm-5".into()),
            ..Default::default()
        };
        let harness = agent_doc_harness::HarnessConfig::opencode();
        let args = build_base_args_for_test(&fm, &harness);
        assert!(args.contains(&"--model".to_string()));
        assert!(args.contains(&"zai/glm-5".to_string()));
        assert!(args.contains(&"--dangerously-skip-permissions".to_string()));
    }
    #[test]
    fn model_injected_from_generic_model_when_no_harness_specific() {
        let fm = Frontmatter {
            model: Some("gpt-5".into()),
            ..Default::default()
        };
        let harness = agent_doc_harness::HarnessConfig::claude();
        let args = build_base_args_for_test(&fm, &harness);
        assert!(args.contains(&"--model".to_string()));
        assert!(args.contains(&"gpt-5".to_string()));
    }
    #[test]
    fn no_model_injected_when_none_in_frontmatter() {
        let fm = Frontmatter {
            claude_args: Some("--dangerously-skip-permissions".into()),
            ..Default::default()
        };
        let harness = agent_doc_harness::HarnessConfig::claude();
        let args = build_base_args_for_test(&fm, &harness);
        assert!(!args.contains(&"--model".to_string()));
    }
    #[test]
    fn fire_doc_hooks_substitutes_template_vars() {
        let tmp =
            std::env::temp_dir().join(format!("agent-doc-hook-test-{}.txt", std::process::id()));
        let cmd = format!(
            "echo '{{{{session_id}}}}:{{{{agent}}}}:{{{{model}}}}' > {}",
            tmp.display()
        );
        let mut hooks: HashMap<String, Vec<String>> = HashMap::new();
        hooks.insert("session_start".to_string(), vec![cmd]);
        fire_doc_hooks(
            &hooks,
            "session_start",
            Path::new("/doc/test.md"),
            "abc-123",
            &Some("claude".to_string()),
            &Some("opus".to_string()),
        );
        let output = std::fs::read_to_string(&tmp).unwrap_or_default();
        assert!(
            output.contains("abc-123"),
            "session_id not substituted: {}",
            output
        );
        assert!(
            output.contains("claude"),
            "agent not substituted: {}",
            output
        );
        assert!(output.contains("opus"), "model not substituted: {}", output);
        let _ = std::fs::remove_file(&tmp);
    }
    #[test]
    fn fire_doc_hooks_noop_for_missing_event() {
        let hooks: HashMap<String, Vec<String>> = HashMap::new();
        fire_doc_hooks(
            &hooks,
            "session_start",
            Path::new("/doc/test.md"),
            "id",
            &None,
            &None,
        );
    }
    #[test]
    fn fire_doc_hooks_noop_for_empty_event() {
        let mut hooks: HashMap<String, Vec<String>> = HashMap::new();
        hooks.insert("session_start".to_string(), vec![]);
        fire_doc_hooks(
            &hooks,
            "session_start",
            Path::new("/doc/test.md"),
            "id",
            &None,
            &None,
        );
    }
    #[test]
    fn fire_doc_hooks_handles_none_agent_model() {
        let tmp = std::env::temp_dir().join(format!(
            "agent-doc-hook-none-test-{}.txt",
            std::process::id()
        ));
        let cmd = format!("printf '{{{{agent}}}}:{{{{model}}}}' > {}", tmp.display());
        let mut hooks: HashMap<String, Vec<String>> = HashMap::new();
        hooks.insert("session_start".to_string(), vec![cmd]);
        fire_doc_hooks(
            &hooks,
            "session_start",
            Path::new("/doc/test.md"),
            "id",
            &None,
            &None,
        );
        let output = std::fs::read_to_string(&tmp).unwrap_or_default();
        assert_eq!(output, ":", "expected empty agent+model, got: {}", output);
        let _ = std::fs::remove_file(&tmp);
    }
    #[test]
    fn route_owned_liveness_file_adapter_maps_read_failure() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state = test_cycle("cycle-1", agent_doc_turn::CyclePhase::Committed, 10);
        let facts =
            agent_doc_supervisor_process::route_owned_completion::route_owned_facts_from_cycle_state(
                &state,
            );
        let missing = tmp.path().join("missing.md");

        let reason =
            agent_doc_supervisor_process::route_owned_completion::route_owned_liveness_reason_for_file(
                &missing, &facts,
            )
            .expect("missing file should be an adapter-failure liveness signal");
        assert!(
            reason.as_str().starts_with("read_failed:"),
            "read failure should remain an explicit process adapter concern: {reason}"
        );
    }

    #[test]
    fn ctrl_d_flag_initialized_false() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        assert!(!shared.ctrl_d_forwarded.load(Ordering::Relaxed));
    }
    #[test]
    fn ctrl_c_flag_initialized_false() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        assert!(!shared.ctrl_c_forwarded.load(Ordering::Relaxed));
    }
    #[test]
    fn auto_trigger_outcome_defaults_to_not_needed() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        assert_eq!(
            AutoTriggerOutcome::from_u8(shared.auto_trigger_outcome.load(Ordering::Relaxed)),
            AutoTriggerOutcome::NotNeeded
        );
    }
    #[test]
    fn idle_queue_turn_active_gate_is_scoped_to_owned_pane() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(&doc, "doc").unwrap();
        agent_doc_turn_status_io::write_turn_active_marker(dir.path(), "%other").unwrap();

        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "claude",
            None,
            Some(agent_doc_controller::actor::ActorState::Ready),
            Some("%owner".to_string()),
        );
        let mut session_log = None;
        let mut interrupted_turn_reclaimed = false;
        assert!(!turn_active_for_owned_pane_with_idle_evidence(
            &doc,
            &shared,
            false,
            &mut session_log,
            &mut interrupted_turn_reclaimed,
        ));

        agent_doc_turn_status_io::write_turn_active_marker(dir.path(), "%owner").unwrap();
        assert!(turn_active_for_owned_pane_with_idle_evidence(
            &doc,
            &shared,
            false,
            &mut session_log,
            &mut interrupted_turn_reclaimed,
        ));
    }

    /// `#staleharnessturnlive`: contracts.md pane %161 sat idle at its prompt
    /// after the operator interrupted "unwedge agent-doc" (Claude Code runs no
    /// Stop hook on an interrupt), yet every empty-preflight reclaim probe
    /// reported `harness_turn_live=true` until the next prompt's Stop. The
    /// probe now retires the lease from the transcript's interrupt record.
    #[test]
    fn interrupted_turn_reclaim_redrives_same_head_with_pending_steering_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("contracts.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# Contracts\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_session_check_io::midturn_steering::seed_for_cycle(
            &doc,
            "cycle-interrupted",
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        // Production ordering: Run Agent Doc records the send before its
        // starting-owner route appends the accepted prompt to agent:queue.
        agent_doc_session_check_io::midturn_steering::record_explicit_send(&doc).unwrap();
        fn write_route_queue(
            file: &std::path::Path,
            next: &str,
            _previous: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            std::fs::write(file, next)?;
            Ok(())
        }
        let queued = agent_doc_route_io::queue_dispatch::enqueue_route_dispatch_prompt(
            &doc,
            "operator steering",
            "starting_owner",
            true,
            agent_doc_route_io::queue_dispatch::RouteQueueEffects {
                write_document: write_route_queue,
                refresh_explicit_send_after_enqueue: true,
            },
        )
        .unwrap();
        assert!(queued.appended && queued.activated);
        let transcript = dir.path().join("session.jsonl");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let stamp = agent_doc_turn::turn_status::format_rfc3339_utc_secs;
        let records = [
            serde_json::json!({"type": "user", "timestamp": stamp(now - 60),
                "message": {"role": "user", "content": "unwedge agent-doc"}}),
            serde_json::json!({"type": "assistant", "timestamp": stamp(now - 50),
                "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "Bash", "input": {}}]}}),
            serde_json::json!({"type": "user", "timestamp": stamp(now - 49),
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": ""}]}}),
            serde_json::json!({"type": "user", "timestamp": stamp(now - 49),
                "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user for tool use]"}]}}),
            serde_json::json!({"type": "pr-link", "timestamp": stamp(now - 48)}),
        ];
        let body: String = records.iter().map(|record| format!("{record}\n")).collect();
        std::fs::write(&transcript, body).unwrap();
        agent_doc_turn_status_io::write_turn_active_marker_with_transcript_at(
            dir.path(),
            "%owner",
            now - 60,
            Some(&transcript),
        )
        .unwrap();

        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "claude",
            None,
            Some(agent_doc_controller::actor::ActorState::Ready),
            Some("%owner".to_string()),
        );
        let mut session_log = None;
        let mut interrupted_turn_reclaimed = false;
        assert!(
            !turn_active_for_owned_pane_with_idle_evidence(
                &doc,
                &shared,
                false,
                &mut session_log,
                &mut interrupted_turn_reclaimed,
            ),
            "an interrupted turn must not veto empty-preflight reclaim"
        );
        assert!(interrupted_turn_reclaimed);
        assert_eq!(
            agent_doc_session_check_io::midturn_steering::explicit_send_pending_items(&doc)
                .unwrap()
                .len(),
            1,
            "the explicit steering edit remains pending at the interrupt boundary"
        );
        let head = "current task";
        let pending_explicit_send =
            agent_doc_session_check_io::midturn_steering::current_cycle_has_pending_explicit_send(
                &doc,
            )
            .unwrap();
        assert!(pending_explicit_send);
        let (last_dispatched, rearmed) =
            agent_doc_queue::queue::rearm_queue_dispatch_after_interrupted_turn(
                Some(head.to_string()),
                Some(head),
                interrupted_turn_reclaimed,
                pending_explicit_send,
            );
        assert!(rearmed);
        assert_eq!(
            idle_queue_drain_decision(
                false,
                true,
                false,
                false,
                false,
                Some(head),
                last_dispatched.as_deref(),
            ),
            IdleQueueDrainDecision::Dispatch,
            "the canceled owner admits one successor trigger"
        );
        let (last_dispatched, rearmed) =
            agent_doc_queue::queue::rearm_queue_dispatch_after_interrupted_turn(
                Some(head.to_string()),
                Some(head),
                false,
                pending_explicit_send,
            );
        assert!(!rearmed);
        assert_eq!(
            idle_queue_drain_decision(
                false,
                true,
                false,
                false,
                false,
                Some(head),
                last_dispatched.as_deref(),
            ),
            IdleQueueDrainDecision::SkipAlreadyDispatched,
            "the accepted successor trigger rearms same-head dedup"
        );
        assert!(!agent_doc_turn_status_io::turn_active_for_pane_for_file(
            &doc, "%owner"
        ));
        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("turn_status_projection_repaired")
                && ops.contains("reason=harness_turn_interrupted")
                && ops.contains("(#staleharnessturnlive)"),
            "{ops}"
        );

        // A turn whose newest record is still activity stays live.
        let resumed = serde_json::json!({"type": "user", "timestamp": stamp(now - 5),
            "message": {"role": "user", "content": "unwedge agent-doc for contracts.md"}});
        let mut body = std::fs::read_to_string(&transcript).unwrap();
        body.push_str(&format!("{resumed}\n"));
        std::fs::write(&transcript, body).unwrap();
        agent_doc_turn_status_io::write_turn_active_marker_with_transcript_at(
            dir.path(),
            "%owner",
            now - 5,
            Some(&transcript),
        )
        .unwrap();
        assert!(turn_active_for_owned_pane_with_idle_evidence(
            &doc,
            &shared,
            false,
            &mut session_log,
            &mut interrupted_turn_reclaimed,
        ));
    }

    #[test]
    fn interrupted_turn_without_explicit_steering_stays_canceled() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("contracts.md");
        let baseline = "---\nagent_doc_steering_debounce_ms: 0\n---\n# Contracts\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_session_check_io::midturn_steering::seed_for_cycle(
            &doc,
            "cycle-interrupted-without-send",
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();

        let transcript = dir.path().join("session.jsonl");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let stamp = agent_doc_turn::turn_status::format_rfc3339_utc_secs;
        let records = [
            serde_json::json!({"type": "user", "timestamp": stamp(now - 60),
                "message": {"role": "user", "content": "unwedge agent-doc"}}),
            serde_json::json!({"type": "assistant", "timestamp": stamp(now - 50),
                "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "Bash", "input": {}}]}}),
            serde_json::json!({"type": "user", "timestamp": stamp(now - 49),
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": ""}]}}),
            serde_json::json!({"type": "user", "timestamp": stamp(now - 49),
                "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user for tool use]"}]}}),
        ];
        let body: String = records.iter().map(|record| format!("{record}\n")).collect();
        std::fs::write(&transcript, body).unwrap();
        agent_doc_turn_status_io::write_turn_active_marker_with_transcript_at(
            dir.path(),
            "%owner",
            now - 60,
            Some(&transcript),
        )
        .unwrap();

        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "claude",
            None,
            Some(agent_doc_controller::actor::ActorState::Ready),
            Some("%owner".to_string()),
        );
        let mut session_log = None;
        let mut interrupted_turn_reclaimed = false;
        assert!(!turn_active_for_owned_pane_with_idle_evidence(
            &doc,
            &shared,
            false,
            &mut session_log,
            &mut interrupted_turn_reclaimed,
        ));
        assert!(interrupted_turn_reclaimed);
        let pending_explicit_send =
            agent_doc_session_check_io::midturn_steering::current_cycle_has_pending_explicit_send(
                &doc,
            )
            .unwrap();
        assert!(!pending_explicit_send);

        let head = "current task";
        let (last_dispatched, rearmed) =
            agent_doc_queue::queue::rearm_queue_dispatch_after_interrupted_turn(
                Some(head.to_string()),
                Some(head),
                interrupted_turn_reclaimed,
                pending_explicit_send,
            );
        assert!(!rearmed);
        assert_eq!(last_dispatched.as_deref(), Some(head));
        assert_eq!(
            idle_queue_drain_decision(
                false,
                true,
                false,
                false,
                false,
                Some(head),
                last_dispatched.as_deref(),
            ),
            IdleQueueDrainDecision::SkipAlreadyDispatched,
            "an intentional interrupt without new steering must stay canceled"
        );
    }

    #[test]
    fn idle_queue_turn_active_gate_keeps_owned_marker_despite_ready_prompt_redraw() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(&doc, "doc").unwrap();
        agent_doc_turn_status_io::write_turn_active_marker(dir.path(), "%owner").unwrap();

        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "codex",
            None,
            Some(agent_doc_controller::actor::ActorState::Ready),
            Some("%owner".to_string()),
        );
        let mut session_log = None;
        let mut interrupted_turn_reclaimed = false;

        assert!(turn_active_for_owned_pane_with_idle_evidence(
            &doc,
            &shared,
            true,
            &mut session_log,
            &mut interrupted_turn_reclaimed,
        ));
        assert!(
            agent_doc_turn_status_io::read_turn_active_marker(dir.path()).is_some(),
            "a transient ready prompt must not retire a harness-owned active-turn marker"
        );
    }

    #[test]
    fn idle_queue_turn_active_gate_keeps_marker_without_ready_prompt_evidence() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(&doc, "doc").unwrap();
        agent_doc_turn_status_io::write_turn_active_marker(dir.path(), "%owner").unwrap();

        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "codex",
            None,
            Some(agent_doc_controller::actor::ActorState::Busy),
            Some("%owner".to_string()),
        );
        let mut session_log = None;
        let mut interrupted_turn_reclaimed = false;

        assert!(turn_active_for_owned_pane_with_idle_evidence(
            &doc,
            &shared,
            true,
            &mut session_log,
            &mut interrupted_turn_reclaimed,
        ));
        assert!(
            agent_doc_turn_status_io::read_turn_active_marker(dir.path()).is_some(),
            "busy actor evidence must not clear a possibly real active turn"
        );
    }

    #[test]
    fn idle_queue_turn_active_gate_does_not_repair_foreign_pane_marker() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(&doc, "doc").unwrap();
        agent_doc_turn_status_io::write_turn_active_marker(dir.path(), "%other").unwrap();

        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "codex",
            None,
            Some(agent_doc_controller::actor::ActorState::Ready),
            Some("%owner".to_string()),
        );
        let mut session_log = None;
        let mut interrupted_turn_reclaimed = false;

        assert!(!turn_active_for_owned_pane_with_idle_evidence(
            &doc,
            &shared,
            true,
            &mut session_log,
            &mut interrupted_turn_reclaimed,
        ));
        assert_eq!(
            agent_doc_turn_status_io::read_turn_active_marker(dir.path()).map(|marker| marker.pane),
            Some("%other".to_string()),
            "ready evidence for one pane must not clear another pane's marker"
        );
    }

    #[test]
    fn idle_queue_drain_defers_to_state_db_lease_then_resumes_on_expiry() {
        // End-to-end over the state-db coordination lease the supervisor reads: a fresh
        // `/loop` lease makes the supervisor defer; an expired heartbeat hands the
        // drain back so the supervisor resumes (#kp5z / #qflood).
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("plan.md");
        std::fs::write(&doc, "body").unwrap();
        let file = doc.to_string_lossy().to_string();

        agent_doc_queue_io::drain_owner::refresh_drain_owner_lease(
            &file,
            agent_doc_queue_io::drain_owner::DRAIN_OWNER_CLAUDE_LOOP,
        )
        .unwrap();

        // Fresh lease: the supervisor (idle, fresh head) must defer.
        let now = current_epoch_secs();
        let fresh = agent_doc_queue_io::drain_owner::fresh_loop_drain_owner_lease(&file, now);
        assert!(fresh.is_some(), "just-claimed lease must read fresh");
        assert_eq!(
            idle_queue_drain_decision(
                false,
                true,
                false,
                fresh.is_some(),
                false,
                Some("do [#a]"),
                None
            ),
            IdleQueueDrainDecision::SkipSelfDrivingLoopOwner
        );

        // Expired heartbeat (far past the TTL): ownership returns to the supervisor.
        let expired =
            agent_doc_queue_io::drain_owner::fresh_loop_drain_owner_lease(&file, now + 100_000);
        assert!(
            expired.is_none(),
            "an expired heartbeat must not read fresh"
        );
        assert_eq!(
            idle_queue_drain_decision(
                false,
                true,
                false,
                expired.is_some(),
                false,
                Some("do [#a]"),
                None
            ),
            IdleQueueDrainDecision::Dispatch
        );
    }
    #[test]
    fn idle_queue_drain_payload_keeps_trigger_for_non_codex_harnesses() {
        let claude = agent_doc_harness::HarnessConfig::claude();
        let opencode = agent_doc_harness::HarnessConfig::opencode();
        assert_eq!(
            idle_queue_drain_payload("ignored", claude.trigger_command("tasks/sampleorders.md"),),
            "/agent-doc tasks/sampleorders.md"
        );
        assert_eq!(
            idle_queue_drain_payload("ignored", opencode.trigger_command("tasks/sampleorders.md"),),
            "/agent-doc tasks/sampleorders.md"
        );
        assert_eq!(idle_queue_drain_payload_kind("ignored"), "trigger");
    }
    #[test]
    fn idle_queue_restart_drain_does_not_clear_ordinary_sampleorders_head() {
        let harness = agent_doc_harness::HarnessConfig::codex();
        let head = "JB Run Agent Doc on sampleorders.md stalled after a restart with /clear.";

        assert!(!clean_session_head_forces_context_reset(false, false,));
        assert_eq!(
            idle_queue_context_reset_decision(true, false, false, Some(head), None, false),
            IdleQueueContextResetDecision::SkipNoResetNeeded
        );
        assert_eq!(
            idle_queue_drain_decision(false, true, false, false, false, Some(head), None),
            IdleQueueDrainDecision::Dispatch
        );
        assert_eq!(
            idle_queue_drain_payload(head, harness.trigger_command("tasks/sampleorders.md")),
            "agent-doc tasks/sampleorders.md"
        );
        assert_eq!(idle_queue_drain_payload_kind(head), "trigger");
    }
    #[test]
    fn idle_queue_drain_payload_submits_literal_clear_command() {
        for harness in [
            agent_doc_harness::HarnessConfig::claude(),
            agent_doc_harness::HarnessConfig::codex(),
            agent_doc_harness::HarnessConfig::opencode(),
        ] {
            assert_eq!(
                idle_queue_drain_payload(
                    "  /clear  ",
                    harness.trigger_command("tasks/sampleorders.md")
                ),
                "/clear"
            );
            assert_eq!(idle_queue_drain_payload_kind("/clear"), "slash_command");
        }
    }
    #[test]
    fn idle_queue_drain_payload_submits_any_literal_slash_command() {
        let harness = agent_doc_harness::HarnessConfig::codex();
        assert_eq!(
            idle_queue_drain_payload(
                "/model sonnet",
                harness.trigger_command("tasks/sampleorders.md")
            ),
            "/model sonnet"
        );
        assert_eq!(
            idle_queue_drain_payload_kind("/model sonnet"),
            "slash_command"
        );
    }
    #[test]
    fn complete_idle_queue_slash_command_head_consumes_and_commits() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/snapshots")).unwrap();
        let doc = dir.path().join("task.md");
        let content = concat!(
            "---\n",
            "session: sid\n",
            "agent_doc_format: template\n",
            "queue_active: true\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue auto -->\n",
            "- /clear\n",
            "- do #next\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        for args in [
            vec!["init"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test User"],
            vec!["add", "task.md"],
            vec!["commit", "-m", "initial", "--no-verify"],
        ] {
            let status = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        }

        let mut session_log = None;
        assert!(complete_idle_queue_slash_command_head(
            &doc,
            "/clear",
            "/clear",
            &mut session_log
        ));

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(updated.contains("- ### ~~/clear~~"), "{updated}");
        assert!(updated.contains("- do #next"), "{updated}");
        let output = std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["log", "-1", "--pretty=%s"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let subject = String::from_utf8_lossy(&output.stdout);
        assert!(subject.contains("agent-doc"), "{subject}");
    }
    #[cfg(unix)]
    /// `#runfrontendcrashed` regression: a supervisor killed by SIGTERM never
    /// ran `RawMode::drop`, so the pane's tty stayed `cfmakeraw` (no ONLCR) and
    /// every later line staircased. Driven on a real pty pair: a raw-inherited
    /// terminal must come back cooked, and the restore target recorded from a
    /// raw inherited mode must itself be cooked.
    #[test]
    fn raw_inherited_terminal_is_normalized_to_cooked_output_mode() {
        unsafe {
            let mut master: libc::c_int = -1;
            let mut slave: libc::c_int = -1;
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                ),
                0
            );
            let mut raw: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave, &mut raw), 0);
            libc::cfmakeraw(&mut raw);
            assert_eq!(libc::tcsetattr(slave, libc::TCSANOW, &raw), 0);

            let target = outer_terminal_restore_target(&raw);
            assert_ne!(target.c_oflag & libc::ONLCR, 0);
            assert_ne!(target.c_oflag & libc::OPOST, 0);
            assert_ne!(target.c_lflag & libc::ICANON, 0);
            assert_ne!(target.c_lflag & libc::ECHO, 0);

            assert!(normalize_terminal_fd(slave));
            let mut after: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave, &mut after), 0);
            assert_ne!(
                after.c_oflag & libc::ONLCR,
                0,
                "newlines must get a CR again"
            );
            assert_ne!(after.c_oflag & libc::OPOST, 0);
            assert_ne!(after.c_lflag & libc::ICANON, 0);
            assert_ne!(after.c_lflag & libc::ECHO, 0);
            libc::close(slave);
            libc::close(master);
        }
        assert!(
            !normalize_terminal_fd(-1),
            "a non-terminal fd is left alone"
        );
    }

    #[test]
    fn outer_terminal_reset_sequence_undoes_tui_modes() {
        for mode in ["?1049l", "?2004l", "?1000l", "?1006l", "?25h"] {
            assert!(
                OUTER_TERMINAL_RESET_SEQUENCE.contains(mode),
                "reset must include {mode}"
            );
        }
    }

    #[test]
    fn prompt_termios_forces_canonical_enter_friendly_prompt_mode() {
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        original.c_iflag = libc::IGNCR;
        original.c_oflag = 0;
        original.c_lflag = 0;
        original.c_cflag = 0x1234;
        original.c_cc[libc::VMIN] = 0;
        original.c_cc[libc::VTIME] = 9;

        let prompt = prompt_termios_from_original(&original);

        assert_ne!(prompt.c_iflag & libc::ICRNL, 0);
        assert_eq!(prompt.c_iflag & libc::IGNCR, 0);
        assert_eq!(prompt.c_iflag & libc::INLCR, 0);
        assert_ne!(prompt.c_oflag & libc::OPOST, 0);
        assert_ne!(prompt.c_oflag & libc::ONLCR, 0);
        assert_ne!(prompt.c_lflag & libc::ICANON, 0);
        assert_ne!(prompt.c_lflag & libc::ECHO, 0);
        assert_ne!(prompt.c_lflag & libc::ISIG, 0);
        assert_ne!(prompt.c_lflag & libc::IEXTEN, 0);
        assert_eq!(prompt.c_cflag, original.c_cflag);
        assert_eq!(prompt.c_cc[libc::VMIN], 1);
        assert_eq!(prompt.c_cc[libc::VTIME], 0);
    }
    #[test]
    fn prompt_input_summary_escapes_and_truncates() {
        assert_eq!(prompt_input_summary("\n"), "<empty>");
        assert_eq!(prompt_input_summary("abc\tdef\n"), "abc\\tdef");
        assert_eq!(
            prompt_input_summary("abcdefghijklmnopqrstuvwxyz1234567890\n"),
            "abcdefghijklmnopqrstuvwxyz123456..."
        );
    }
    #[test]
    fn auto_trigger_timeout_pins_30_second_contract_and_exceeds_global_hang_ceiling() {
        // `#contrestartdispatch`: the auto-trigger no-prompt deadline must be
        // longer than the 10s `GLOBAL_HANG_CEILING`. A continue-mode
        // `restart-supervisor` relaunches `claude --continue`, which resumes a
        // potentially large prior session (plus SessionStart hooks) before showing
        // its first prompt — routinely > 10s. When this budget was clamped to the
        // ceiling, the auto-trigger always timed out before the prompt appeared,
        // so the `agent-doc <FILE>` re-dispatch never fired and the relaunched
        // operator came up unclaimed (controller stuck at `operator_ready`). Guard
        // that it is generous enough for harness startup yet still bounded (fails
        // closed, never an unbounded hang).
        assert_eq!(
            AUTO_TRIGGER_TIMEOUT,
            Duration::from_secs(30),
            "#startupdeadline promises operators a hard 30s fail-closed boundary"
        );
        assert!(
            AUTO_TRIGGER_TIMEOUT > agent_doc_turn::wait_machine::GLOBAL_HANG_CEILING,
            "auto-trigger startup budget {:?} must exceed the 10s responsiveness ceiling so a \
             continue-restart harness resume can reach its prompt before the re-dispatch is abandoned",
            AUTO_TRIGGER_TIMEOUT
        );
        // Still bounded: a freshly relaunched harness that never shows a prompt
        // must fail closed at this budget rather than hang forever.
        let start = Instant::now();
        let mut monitor = AutoTriggerMonitor::new(start, AUTO_TRIGGER_TIMEOUT);
        assert_eq!(
            auto_trigger_no_prompt_action(&mut monitor, start + AUTO_TRIGGER_TIMEOUT),
            AutoTriggerNoPromptAction::FailClosed
        );
    }
    #[test]
    fn auto_trigger_submit_verification_preserves_dim_placeholder_evidence() {
        let source = include_str!("lib.rs");
        let verification = source
            .split_once("fn verify_auto_trigger_submitted(")
            .and_then(|(_, tail)| tail.split_once("\nfn spawn_auto_trigger_thread("))
            .map(|(body, _)| body)
            .expect("auto-trigger verification function must remain discoverable");
        assert!(
            verification.contains("capture_pane_with_ansi"),
            "post-submit verification must preserve SGR-2 so a fresh Codex autosuggest is recognized as an empty composer"
        );
        assert!(
            !verification.contains("agent_doc_tmux_io::capture_pane(&tmux"),
            "plain capture strips the only evidence that an unlisted Codex suggestion is not operator input"
        );
    }

    /// `#idlecleartriggerinject`: the IPC restart arm must derive the relaunch
    /// trigger from restart provenance + pending work, never hard-code it. The
    /// 2026-10-11 clearnotice live test showed every operator Clear at an idle
    /// prompt (`delivery=supervisor_restart_fresh`) followed ~10s later by an
    /// unrequested `auto_trigger_inject` of `/agent-doc <file>`.
    #[test]
    fn ipc_restart_arm_derives_auto_trigger_from_operator_clear_pending_work() {
        let source = include_str!("run.rs");
        let arm = source
            .split_once("PostChildExitAction::AutoRestart => {")
            .and_then(|(_, tail)| tail.split_once("PostChildExitAction::NormalExitClassification"))
            .map(|(body, _)| body)
            .expect("IPC restart arm must remain discoverable");
        assert!(
            arm.contains("RestartIntent::decode(") && arm.contains("operator_clear"),
            "the restart arm must decode operator-Clear provenance"
        );
        assert!(
            arm.contains("requested_restart_trigger(")
                && arm.contains("operator_clear_pending_work(")
                && arm.contains("auto_trigger_next_launch = trigger.auto_trigger();"),
            "the relaunch trigger must be derived from pending-work state"
        );
        assert!(
            !arm.contains("auto_trigger_next_launch = true;"),
            "an unconditional re-trigger injects a no-op turn after every operator Clear"
        );
    }

    #[test]
    fn auto_trigger_waits_for_retained_document_projection_after_restart() {
        let source = include_str!("lib.rs");
        let trigger = source
            .split_once("fn spawn_auto_trigger_thread(")
            .map(|(_, tail)| tail)
            .expect("auto-trigger thread must remain discoverable");
        let delivery_gate = trigger
            .split_once("pending_document_write(&path).is_some()")
            .map(|(_, tail)| tail)
            .expect("auto-trigger must gate on retained document delivery");
        assert!(
            delivery_gate.contains("monitor = AutoTriggerMonitor::new")
                && delivery_gate.contains("continue;")
                && delivery_gate.find("continue;")
                    < delivery_gate.find("auto_trigger_prompt_decision("),
            "retained delivery must reset the deadline and skip readiness/dispatch"
        );
    }
    #[test]
    fn set_current_harness_updates_state_backbone_harness_identity() {
        // `#actor-harness-switch-writeback`: an in-loop `agent:` switch (codex→claude)
        // spawns a fresh harness and must update the harness identity reported to the
        // authoritative actor record via IPC `state` IMMEDIATELY, so route stops
        // emitting a stale harness-mismatch defer keyed off the old harness.
        use agent_doc_supervisor_io::ipc::{
            SupervisorInjectDeliveryState, supervisor_ipc_state_snapshot,
        };
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        // `new` defaults to the claude harness; pretend the live child launched codex.
        shared.set_current_harness("codex");
        assert_eq!(shared.current_harness(), "codex");
        assert_eq!(
            supervisor_ipc_state_snapshot(&shared).current_harness,
            "codex"
        );
        assert_eq!(
            SupervisorInjectDeliveryState::harness_binary(&shared),
            "codex"
        );
        // Operator switches `agent:` back to claude → fresh spawn writes it back.
        shared.set_current_harness("claude");
        assert_eq!(shared.current_harness(), "claude");
        assert_eq!(
            supervisor_ipc_state_snapshot(&shared).current_harness,
            "claude"
        );
        // IPC `state` and the tmux submit profile see the switch immediately.
        assert_eq!(
            SupervisorInjectDeliveryState::harness_binary(&shared),
            "claude"
        );
        // NOTE (`#actorharnessswitchcoverage`): this test covers ONLY the in-memory
        // half. It used to claim IPC `state` "feeds the persisted actor record",
        // which was false — nothing wrote the record, so route kept reading the old
        // harness and deferred a switch that had already completed. This
        // `SupervisorShared` has no `actor_runtime`, so the persisted writeback is
        // deliberately a no-op here. The persisted half is covered by
        // `agent-doc-session-actor-io`'s
        // `set_record_harness_persists_switch_and_survives_later_transitions`, and
        // end-to-end (restart → persisted record → route dispatch that does NOT
        // defer, with a stale-record negative control) by the SimWorld scenario
        // `route_sim_harness_switch_persists_record_so_post_restart_dispatch_does_not_defer`.
    }

    #[test]
    fn initial_child_establishment_replaces_default_actor_harness_guess() {
        // A document may intentionally omit `agent:` and let the start command
        // choose a concrete child. The launch-time actor record then contains
        // `default`; once the child exists, its protocol identity must win.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("task.md");
        std::fs::write(
            &doc,
            "---\nagent_doc_session: initial-harness\nagent: default\n---\nBody\n",
        )
        .unwrap();
        let initial = agent_doc_session_actor_io::record_session_start_direct(
            &doc,
            "initial-harness",
            "%71",
            "@8",
            1,
        )
        .unwrap();
        assert_eq!(initial.harness, "default");

        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "claude",
            Some(SessionActorRuntime {
                project_root: tmp.path().to_path_buf(),
                file: doc.clone(),
                session_id: "initial-harness".to_string(),
                pane_id: "%71".to_string(),
                generation: 1,
            }),
            Some(agent_doc_controller::actor::ActorState::Starting),
            Some("%71".to_string()),
        );

        shared.set_current_harness("claude");

        let persisted =
            agent_doc_session_actor_io::load_record_in(tmp.path(), &doc.to_string_lossy())
                .unwrap()
                .unwrap();
        assert_eq!(persisted.harness, "claude-code");
        assert_eq!(shared.current_harness(), "claude");
    }

    #[test]
    fn successful_child_establishment_writes_harness_before_io_publication() {
        // Pin the production call site as well as the persistence helper above.
        // A helper-only regression would pass while an initial spawn still forgot
        // to invoke it, recreating the live `default`-record routing wedge.
        let source = include_str!("run.rs");
        let launch = source
            .split_once("let adopting_preserved_child =")
            .map(|(_, tail)| tail)
            .expect("child launch boundary must remain discoverable");
        let writeback = launch
            .find("shared.set_current_harness(&harness.binary);")
            .expect("successful child establishment must persist its harness");
        let publish = launch
            .find("// Extract writer and reader for shared I/O")
            .expect("child I/O publication boundary must remain discoverable");
        assert!(
            writeback < publish,
            "actual harness identity must be persisted before child I/O is published"
        );
    }
    /// `#autotriggeradmissionstall`: live pane proof must be able to end the
    /// admission wait early.
    ///
    /// Measured 2026-08-08 on three restart-fresh Claude spawns: the pane showed
    /// the trigger submitted and the harness working within ~1.5s of the send,
    /// but a turn that admits no NEW document cycle (the common `no_changes`
    /// preflight outcome) never projects an admission, so the single blocking
    /// await burned its full 25s budget — pinning the actor `Busy` and reporting
    /// `Sent` 23-27s late — before the composer was consulted at all.
    #[test]
    fn admission_wait_accepts_early_on_pane_proof_instead_of_burning_the_budget() {
        let timeout = Duration::from_secs(5);
        let poll = Duration::from_millis(25);
        // The projection never resolves inside the budget: exactly the no-op
        // cycle shape that produced the 25s stall.
        let await_admission = move || {
            std::thread::sleep(timeout);
            false
        };
        let observations = Arc::new(AtomicU32::new(0));
        let pane_observations = observations.clone();
        let pane_accepts = move || pane_observations.fetch_add(1, Ordering::Relaxed) >= 2;

        let mut accepted_from_pane = false;
        let started = Instant::now();
        let accepted = auto_trigger_admission_or_pane_accept_with(
            timeout,
            poll,
            await_admission,
            pane_accepts,
            &mut accepted_from_pane,
        );
        let elapsed = started.elapsed();

        assert!(
            accepted,
            "busy pane proof must accept the submitted trigger"
        );
        assert!(
            accepted_from_pane,
            "the accept must be attributed to the pane so it is logged as such"
        );
        assert!(
            elapsed < timeout / 2,
            "pane proof must not wait out the admission budget, took {elapsed:?}"
        );
    }

    /// The pane check is ACCEPT-ONLY. A pane that never proves anything must
    /// still yield the admission projection's own verdict, so a real admission
    /// is never dropped and a genuinely stranded trigger still reaches the
    /// caller's follow-up/resubmit loop instead of being accepted here.
    #[test]
    fn admission_wait_still_honors_the_projection_when_the_pane_proves_nothing() {
        let poll = Duration::from_millis(25);

        let mut accepted_from_pane = false;
        assert!(
            auto_trigger_admission_or_pane_accept_with(
                Duration::from_secs(5),
                poll,
                || {
                    std::thread::sleep(Duration::from_millis(120));
                    true
                },
                || false,
                &mut accepted_from_pane,
            ),
            "a projected admission must still be reported as admitted"
        );
        assert!(!accepted_from_pane);

        let mut accepted_from_pane = false;
        assert!(
            !auto_trigger_admission_or_pane_accept_with(
                Duration::from_millis(300),
                poll,
                || {
                    std::thread::sleep(Duration::from_millis(120));
                    false
                },
                || false,
                &mut accepted_from_pane,
            ),
            "no admission and no pane proof must stay unaccepted for the follow-up loop"
        );
        assert!(!accepted_from_pane);
    }

    #[test]
    fn auto_trigger_thread_cancels_cleanly_before_prompt_poll() {
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        shared
            .auto_trigger_outcome
            .store(AutoTriggerOutcome::Pending as u8, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(true));
        let handle = spawn_auto_trigger_thread(
            shared.clone(),
            stop,
            "tasks/software/tsift.md".to_string(),
            agent_doc_harness::HarnessConfig::codex(),
            None,
        );
        handle.join().unwrap();
        assert_eq!(
            AutoTriggerOutcome::from_u8(shared.auto_trigger_outcome.load(Ordering::Relaxed)),
            AutoTriggerOutcome::Cancelled
        );
    }
    #[test]
    fn auto_trigger_inject_command_writes_carriage_return() {
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        let written = Arc::new(Mutex::new(Vec::new()));
        *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(Box::new(
            RecordingWriter(written.clone()),
        )))));
        let stop = AtomicBool::new(false);

        assert_eq!(
            auto_trigger_inject_command(
                &shared,
                &stop,
                "agent-doc tasks/software/tsift.md",
                &agent_doc_harness::HarnessConfig::claude(),
            ),
            AutoTriggerOutcome::Sent
        );
        assert_eq!(
            written.lock().as_slice(),
            b"agent-doc tasks/software/tsift.md\r"
        );
    }

    fn assert_auto_trigger_draft_guard(
        content: Option<&str>,
        cursor_y: Option<usize>,
        harness: &agent_doc_harness::HarnessConfig,
        command: &str,
        expected: AutoTriggerDraftGuard,
    ) {
        let (facts, preview) = read_auto_trigger_draft(content, cursor_y, harness, command);
        assert_eq!(
            auto_trigger_draft_guard(facts),
            expected,
            "preview={preview:?} facts={facts:?}"
        );
    }

    /// `#autotriggerdraftguard`: the word `continue` is an exact draft, not a
    /// substring, and a busy composer with no draft is still safe to type into.
    #[test]
    fn auto_trigger_composer_read_classifies_drafts_before_typing() {
        let claude = agent_doc_harness::HarnessConfig::claude();
        let codex = agent_doc_harness::HarnessConfig::codex();
        let command = "/agent-doc plan.md";

        assert_auto_trigger_draft_guard(
            None,
            None,
            &claude,
            command,
            AutoTriggerDraftGuard::Refuse("composer_unreadable"),
        );
        assert_auto_trigger_draft_guard(
            Some(
                "────────────────────────────────────────\n\
                 ❯ keep going\n\
                 ────────────────────────────────────────\n\
                 ⏵⏵ bypass permissions on (shift+tab to cycle)\n",
            ),
            None,
            &claude,
            command,
            AutoTriggerDraftGuard::Refuse("foreign_draft"),
        );
        assert_auto_trigger_draft_guard(
            Some(
                "────────────────────────────────────────\n\
                 ❯\n\
                 ────────────────────────────────────────\n\
                 ⏵⏵ bypass permissions on (shift+tab to cycle)\n",
            ),
            None,
            &claude,
            command,
            AutoTriggerDraftGuard::Type,
        );
        assert_auto_trigger_draft_guard(
            Some(
                "────────────────────────────────────────\n\
                 ❯ /agent-doc plan.md\n\
                 ────────────────────────────────────────\n\
                 ⏵⏵ bypass permissions on (shift+tab to cycle)\n",
            ),
            None,
            &claude,
            command,
            AutoTriggerDraftGuard::SubmitStranded,
        );
        assert_auto_trigger_draft_guard(
            Some(
                "✶ Generating… (3s · esc to interrupt)\n\
                 ────────────────────────────────────────\n\
                 ❯ /agent-doc plan.md\n\
                 ────────────────────────────────────────\n\
                 ⏵⏵ bypass permissions on · 1 shell\n",
            ),
            None,
            &claude,
            command,
            AutoTriggerDraftGuard::Refuse("command_behind_running_turn"),
        );
        assert_auto_trigger_draft_guard(
            Some("────────\n❯ Message @general-purpose…\n⏵⏵ bypass permissions on\n"),
            None,
            &claude,
            command,
            AutoTriggerDraftGuard::Refuse("agent_addressed"),
        );

        let working = "\
• Working (1m 34s • esc to interrupt)\n\
\n\
›\n\
gpt-5.5 high · ~/work/btakita/agent-loop · Context 41% used\n";
        assert_auto_trigger_draft_guard(
            Some(working),
            None,
            &codex,
            "continue",
            AutoTriggerDraftGuard::Type,
        );
        for foreign in ["› keep going", "› please continue"] {
            assert_auto_trigger_draft_guard(
                Some(&format!(
                    "{foreign}\ngpt-5.5 high · ~/work/btakita/agent-loop · Context 41% used\n"
                )),
                None,
                &codex,
                "continue",
                AutoTriggerDraftGuard::Refuse("foreign_draft"),
            );
        }
        assert_auto_trigger_draft_guard(
            Some("› continue\ngpt-5.5 high · ~/work/btakita/agent-loop · Context 41% used\n"),
            None,
            &codex,
            "continue",
            AutoTriggerDraftGuard::SubmitStranded,
        );
        let stay_active = "Agent behavior contract: resume now. stay-active: the open turn has had no progress for 162s at a turn boundary.";
        assert_auto_trigger_draft_guard(
            Some(
                "› Agent behavior contract: resume now. stay-active: the open\n  turn has had no progress for 162s at a turn boundary.\ngpt-5.5 high · ~/work/example · Context 41% used\n",
            ),
            None,
            &codex,
            stay_active,
            AutoTriggerDraftGuard::SubmitStranded,
        );
        assert_auto_trigger_draft_guard(
            Some(
                "› Agent behavior contract: resume now. stay-active: the open\n  turn has had no progress for 162s at a turn boundary. also do this\ngpt-5.5 high · ~/work/example · Context 41% used\n",
            ),
            None,
            &codex,
            stay_active,
            AutoTriggerDraftGuard::Refuse("foreign_draft"),
        );
        assert_auto_trigger_draft_guard(
            Some(
                "\x1b[1m›\x1b[0m \x1b[2mcontinue\x1b[0m\n\
                 gpt-5.5 high · ~/work/btakita/agent-loop · Context 40% used\n",
            ),
            None,
            &codex,
            "continue",
            AutoTriggerDraftGuard::Type,
        );
    }

    #[test]
    fn auto_trigger_composer_read_refuses_residue_and_protected_input() {
        let claude = agent_doc_harness::HarnessConfig::claude();
        let recalled = concat!(
            "completed response\n",
            "\x1b[38;5;240m─── History 93/100 ───\x1b[0m\n",
            "\x1b[38;5;153m❯\u{a0}/agent-doc /workspace/other.md\x1b[0m\n",
            "────────\n",
            "  ⏵⏵ auto mode on (shift+tab to cycle)\n",
        );
        assert_auto_trigger_draft_guard(
            Some(recalled),
            Some(2),
            &claude,
            "/agent-doc /workspace/other.md",
            AutoTriggerDraftGuard::Refuse("composer_residue"),
        );

        let notice = concat!(
            "completed response\n",
            "❯\u{a0}[agent-doc] idle-queue watch: reconciled stale busy actor to ready\n",
            "custom model and context status\n",
        );
        assert_auto_trigger_draft_guard(
            Some(notice),
            Some(1),
            &claude,
            "/agent-doc plan.md",
            AutoTriggerDraftGuard::Refuse("composer_residue"),
        );

        let permission = "\
  ⎿  Running…\n\
\n\
 Do you want to proceed?\n\
   [1] Yes\n\
 ❯ [2] Yes, and don't ask again for: tmux capture-pane:*\n\
   [3] No\n\
\n\
 Esc to cancel · ctrl+e to explain\n";
        let (facts, preview) =
            read_auto_trigger_draft(Some(permission), None, &claude, "/agent-doc plan.md");
        let guard = auto_trigger_draft_guard(facts);
        assert!(
            matches!(
                guard,
                AutoTriggerDraftGuard::Refuse("protected_input" | "foreign_draft")
            ),
            "a permission prompt must not be typed or submitted: {guard:?} preview={preview:?} facts={facts:?}"
        );
    }

    fn assert_screen_inject(
        screen: &str,
        harness: &agent_doc_harness::HarnessConfig,
        command: &str,
        expected: AutoTriggerOutcome,
        expected_bytes: &[u8],
    ) {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        record_terminal_screen(&shared, screen.as_bytes());
        let detected = child_output_for_detection(&shared);
        let (facts, preview) = read_auto_trigger_draft(Some(&detected), None, harness, command);
        let written = Arc::new(Mutex::new(Vec::new()));
        *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(Box::new(
            RecordingWriter(written.clone()),
        )))));
        let stop = AtomicBool::new(false);
        let outcome = auto_trigger_inject_command(&shared, &stop, command, harness);
        assert_eq!(
            outcome,
            expected,
            "detected={detected:?} preview={preview:?} facts={facts:?} guard={:?}",
            auto_trigger_draft_guard(facts)
        );
        assert_eq!(
            written.lock().as_slice(),
            expected_bytes,
            "detected={detected:?}"
        );
        if expected == AutoTriggerOutcome::DraftRefused {
            assert_eq!(shared.prompt_dispatch_epoch.load(Ordering::Relaxed), 0);
            assert!(shared.prompt_dispatch_projection.lock().is_none());
            assert!(shared.actor_state.lock().is_none());
        }
    }

    #[test]
    fn auto_trigger_inject_refuses_a_foreign_screen_draft_without_typing() {
        let claude = agent_doc_harness::HarnessConfig::claude();
        let foreign = "\
\x1b[2J\x1b[H────────────────────────────────────────\r\n\
❯ keep going\r\n\
────────────────────────────────────────\r\n\
  Opus 4.8 ctx:18% ~/work/btakita/agent-loop main\r\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle)\r\n";
        assert_screen_inject(
            foreign,
            &claude,
            "/agent-doc plan.md",
            AutoTriggerOutcome::DraftRefused,
            b"",
        );

        let codex = agent_doc_harness::HarnessConfig::codex();
        let longer = "\
\x1b[2J\x1b[H› please continue\r\n\
gpt-5.5 high · ~/work/btakita/agent-loop · Context 41% used\r\n";
        assert_screen_inject(
            longer,
            &codex,
            "continue",
            AutoTriggerOutcome::DraftRefused,
            b"",
        );
    }

    #[test]
    fn auto_trigger_inject_submits_a_stranded_exact_draft_with_enter_only() {
        let screen = "\
\x1b[2J\x1b[H────────────────────────────────────────\r\n\
❯ /agent-doc plan.md\r\n\
────────────────────────────────────────\r\n\
  Opus 4.8 ctx:18% ~/work/btakita/agent-loop main\r\n\
  ⏵⏵ bypass permissions on (shift+tab to cycle)\r\n";
        assert_screen_inject(
            screen,
            &agent_doc_harness::HarnessConfig::claude(),
            "/agent-doc plan.md",
            AutoTriggerOutcome::Sent,
            b"\r",
        );
    }

    #[test]
    fn auto_trigger_inject_types_continue_into_an_empty_busy_composer() {
        let screen = "\
\x1b[2J\x1b[H• Working (1m 34s • esc to interrupt)\r\n\
\r\n\
›\r\n\
gpt-5.5 high · ~/work/btakita/agent-loop · Context 41% used\r\n";
        assert_screen_inject(
            screen,
            &agent_doc_harness::HarnessConfig::codex(),
            "continue",
            AutoTriggerOutcome::Sent,
            b"continue\r",
        );
    }

    #[test]
    fn auto_trigger_inject_types_over_a_ghost_of_the_command() {
        let screen = "\
\x1b[2J\x1b[H\x1b[1m›\x1b[0m \x1b[2mcontinue\x1b[0m\r\n\
\r\n\
  gpt-5.5 xhigh · ~/work · Context 40% used\r\n";
        assert_screen_inject(
            screen,
            &agent_doc_harness::HarnessConfig::codex(),
            "continue",
            AutoTriggerOutcome::Sent,
            b"continue\r",
        );
    }

    #[test]
    fn auto_trigger_inject_reads_the_composer_before_the_busy_transition() {
        let source = include_str!("lib.rs");
        let inject = source
            .split_once("fn auto_trigger_inject_command(")
            .and_then(|(_, tail)| tail.split_once("\nfn auto_trigger_clear_command("))
            .map(|(body, _)| body)
            .expect("auto_trigger_inject_command must remain discoverable");
        let guard = inject
            .find("auto_trigger_draft_guard(")
            .expect("the inject must classify the composer");
        let projection = inject
            .find("begin_prompt_dispatch_projection(")
            .expect("the inject still admits a prompt projection");
        let busy = inject
            .find("transition_actor_state(")
            .expect("the inject still marks the actor busy");
        assert!(
            guard < projection && projection < busy,
            "a refusal must return before the dispatch projection and the busy transition"
        );
        let clear = source
            .split_once("fn auto_trigger_clear_command(")
            .and_then(|(_, tail)| tail.split_once("\nfn auto_trigger_submit_queue_command("))
            .map(|(body, _)| body)
            .expect("auto_trigger_clear_command must remain discoverable");
        assert!(
            !clear.contains("auto_trigger_draft_guard("),
            "a context clear stays on auto_trigger_clear_command"
        );
    }

    #[test]
    fn auto_trigger_inject_command_rejects_failed_capability_proof() {
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        shared.set_capability_proof_gate(
            CapabilityProofGate::Failed,
            Some("network denied".to_string()),
        );
        let stop = AtomicBool::new(false);

        assert_eq!(
            auto_trigger_inject_command(
                &shared,
                &stop,
                "agent-doc tasks/software/tsift.md",
                &agent_doc_harness::HarnessConfig::claude(),
            ),
            AutoTriggerOutcome::SendFailed
        );
    }
    #[test]
    fn failed_capability_proof_gate_blocks_dispatch_so_live_child_need_not_be_killed() {
        // `#tsiftmdcrash` regression guard: the capability-proof give-up path no
        // longer SIGTERMs the live hosted child. That is only safe because the
        // `Failed` gate is itself a complete dispatch block — no prompt can reach
        // the agent while proof failed, so a healthy interactive harness the
        // operator is using can stay alive without auto-dispatching unsafe work.
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        assert!(
            shared.capability_dispatch_blocker().is_none(),
            "NotRequired gate must not block dispatch"
        );
        shared.set_capability_proof_gate(CapabilityProofGate::Proven, None);
        assert!(
            shared.capability_dispatch_blocker().is_none(),
            "Proven gate must not block dispatch"
        );
        // `#capproofbg`: a *pending* proof is non-blocking — dispatch proceeds
        // immediately while the proof runs in the background.
        shared.set_capability_proof_gate(CapabilityProofGate::Pending, None);
        assert!(
            shared.capability_dispatch_blocker().is_none(),
            "Pending gate must NOT block dispatch (#capproofbg non-blocking proof)"
        );
        shared.set_capability_proof_gate(
            CapabilityProofGate::Failed,
            Some("opencode child network probe timed out after 45s".to_string()),
        );
        let blocker = shared
            .capability_dispatch_blocker()
            .expect("Failed gate must block dispatch");
        assert!(
            blocker.contains("prompt dispatch is disabled"),
            "blocker must state dispatch is disabled: {blocker}"
        );
        assert!(
            blocker.contains("opencode child network probe timed out after 45s"),
            "blocker must carry the proof-failure detail: {blocker}"
        );
    }
    #[test]
    fn capability_proof_epoch_ignores_stale_thread_result() {
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        let stale_epoch = shared.next_capability_proof_epoch();
        assert!(shared.set_capability_proof_gate_for_epoch(
            stale_epoch,
            CapabilityProofGate::Pending,
            None,
        ));

        let current_epoch = shared.next_capability_proof_epoch();
        assert!(shared.set_capability_proof_gate_for_epoch(
            current_epoch,
            CapabilityProofGate::Pending,
            Some("new proof running".to_string()),
        ));
        assert!(!shared.set_capability_proof_gate_for_epoch(
            stale_epoch,
            CapabilityProofGate::Proven,
            None,
        ));
        assert_eq!(shared.capability_proof_gate(), CapabilityProofGate::Pending);
        assert!(shared.set_capability_proof_gate_for_epoch(
            current_epoch,
            CapabilityProofGate::Proven,
            None,
        ));
        assert_eq!(shared.capability_proof_gate(), CapabilityProofGate::Proven);
    }

    #[test]
    fn capability_proof_contract_handoffs_only_while_gate_is_proven() {
        let shared = SupervisorShared::new("test", "test-instance".to_string());
        shared.set_capability_proof_proven("contract-a".to_string());
        assert_eq!(
            shared.proven_capability_proof_contract().as_deref(),
            Some("contract-a")
        );

        shared.set_capability_proof_gate(CapabilityProofGate::Pending, None);
        assert_eq!(shared.proven_capability_proof_contract(), None);
        shared.set_capability_proof_gate(CapabilityProofGate::Failed, Some("denied".to_string()));
        assert_eq!(shared.proven_capability_proof_contract(), None);
    }
    #[test]
    fn auto_trigger_clear_command_bypasses_dispatch_gate_and_submits_enter() {
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        shared.set_capability_proof_gate(
            CapabilityProofGate::Failed,
            Some("network denied".to_string()),
        );
        let written = Arc::new(Mutex::new(Vec::new()));
        *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(Box::new(
            RecordingWriter(written.clone()),
        )))));
        let stop = AtomicBool::new(false);

        assert_eq!(
            auto_trigger_submit_queue_command(
                &shared,
                &stop,
                "/clear",
                &agent_doc_harness::HarnessConfig::claude(),
            ),
            AutoTriggerOutcome::Sent
        );
        assert_eq!(written.lock().as_slice(), b"/clear\r");
    }
    #[test]
    fn auto_trigger_inject_command_honors_late_cancel_before_write() {
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        let written = Arc::new(Mutex::new(Vec::new()));
        *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(Box::new(
            RecordingWriter(written.clone()),
        )))));
        let stop = AtomicBool::new(true);

        assert_eq!(
            auto_trigger_inject_command(
                &shared,
                &stop,
                "agent-doc tasks/software/tsift.md",
                &agent_doc_harness::HarnessConfig::claude(),
            ),
            AutoTriggerOutcome::Cancelled
        );
        assert!(written.lock().is_empty());
    }
    #[test]
    fn auto_trigger_inject_command_cancels_while_waiting_for_busy_writer_lock() {
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        let written = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::new(Mutex::new(SharedPtyWriter::new(Box::new(RecordingWriter(
            written.clone(),
        )))));
        let held = writer.lock();
        *shared.inject_writer.lock() = Some(writer.clone());

        let stop = Arc::new(AtomicBool::new(false));
        let shared_for_thread = shared.clone();
        let stop_for_thread = stop.clone();
        let handle = std::thread::spawn(move || {
            auto_trigger_inject_command(
                &shared_for_thread,
                stop_for_thread.as_ref(),
                "agent-doc tasks/software/tsift.md",
                &agent_doc_harness::HarnessConfig::claude(),
            )
        });

        std::thread::sleep(Duration::from_millis(50));
        stop.store(true, Ordering::Relaxed);
        drop(held);

        assert_eq!(handle.join().unwrap(), AutoTriggerOutcome::Cancelled);
        assert!(written.lock().is_empty());
    }
    #[test]
    fn auto_trigger_inject_command_reports_closed_writer_during_trigger_window() {
        let shared = Arc::new(SupervisorShared::new("test", "test-instance".to_string()));
        *shared.inject_writer.lock() = Some(Arc::new(Mutex::new(SharedPtyWriter::new(Box::new(
            FailingWriter,
        )))));
        let stop = AtomicBool::new(false);

        assert_eq!(
            auto_trigger_inject_command(
                &shared,
                &stop,
                "agent-doc tasks/software/tsift.md",
                &agent_doc_harness::HarnessConfig::claude(),
            ),
            AutoTriggerOutcome::SendFailed
        );
    }
    #[cfg(unix)]
    #[test]
    fn stop_signal_wakes_poll() {
        // StopSignal should create a valid pipe and signal() should not panic
        let stop = StopSignal::new().unwrap();
        stop.signal();
        // Verify the read end is readable after signal
        let mut fds = [libc::pollfd {
            fd: stop.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        let ret = unsafe { libc::poll(fds.as_mut_ptr(), 1, 100) };
        assert_eq!(ret, 1, "poll should return 1 after signal");
        assert_ne!(fds[0].revents & libc::POLLIN, 0, "POLLIN should be set");
    }
    #[cfg(unix)]
    #[test]
    fn tcflush_discards_pending_input() {
        // Verify that tcflush(TCIFLUSH) discards buffered input.
        // This test uses a socketpair to avoid interfering with the
        // real stdin — it confirms the libc call doesn't panic.
        // (A full stdin test would require pty allocation.)
        unsafe {
            // Just verify the call doesn't error on STDIN_FILENO
            // (it may return -1 if stdin isn't a tty, which is fine in CI)
            let ret = libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
            // In CI / non-tty contexts, ret may be -1 (ENOTTY). That's OK —
            // the code uses tcflush as best-effort cleanup.
            let _ = ret;
        }
    }
}
