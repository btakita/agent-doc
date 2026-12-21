pub mod structure;

use agent_doc_turn::repair::RepairOutcome;
use anyhow::{Context, Result};
use std::path::Path;

/// Durable identity of a binary-owned finalize operation. The response capture
/// and cycle projection already persist these fields, so the supervisor can
/// resume after the originating agent process has returned or crashed without
/// recapturing (and therefore without duplicating) the response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFinalizeResumeKey {
    pub cycle_id: String,
    pub capture_id: String,
    pub response_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapturedFinalizeResumeOutcome {
    Committed {
        repair_outcome: String,
    },
    Superseded,
    /// `#splicectlcommit`: the closeout's commit refused an ignored untracked
    /// path and closed the cycle as `commit_refused_ignored_path`. Terminal: the
    /// response is on disk, nothing was (or ever will be) committed, and every
    /// retry surface must stop instead of awaiting a commit edge.
    ClosedIgnoredPath,
    /// A pre-continuation retained response delivery was replayed from one
    /// uniquely proven ledger checkpoint. The response cell is now projected
    /// through editor authority; a fresh session check owns any later closeout.
    RetainedDeliverySettled,
    /// The effect completed successfully enough to observe that a newer
    /// document-state edge is required. Do not put this on a timer.
    WaitingForSignal {
        reason: String,
    },
    /// A state edge may arrive sooner, but lease expiry is itself a typed time
    /// edge and must re-arm the same capture even when no process releases it.
    RetryAt {
        reason: String,
        retry_at_secs: u64,
    },
    /// The effect itself failed transiently; controller reconnect/backoff may
    /// retry this exact capture without inventing a new response operation.
    RetryableEffect {
        reason: String,
    },
    NeedsOperator {
        reason: String,
    },
    /// GH 90: the captured response BYTES are refused by the landability
    /// validators (`response_landability_refusal`). No controller, editor, or
    /// document state edge can change that, so every retry surface must stop
    /// retrying this capture and surface `recovery` — the exact command that
    /// re-captures it with its marker text escaped.
    Unlandable {
        reason: String,
        recovery: String,
    },
}

pub fn run_write_command_with_empty_response_recovery(
    options: agent_doc_write_command_io::CommandOptions,
    commit_mode: agent_doc_write_command_io::CommitMode,
) -> Result<()> {
    let file = options.file.clone();
    let force_disk = options.force_disk;
    if commit_mode != agent_doc_write_command_io::CommitMode::None {
        recover_orphaned_queue_maintenance_before_closeout(&file, "respond_closeout");
    }
    // `#respondsettle`: remember the cycle this command is closing BEFORE it
    // runs, so a later settle can prove it was THIS cycle that committed.
    let closing_cycle = if commit_mode == agent_doc_write_command_io::CommitMode::None {
        None
    } else {
        agent_doc_cycle_state_io::load(&file)
            .ok()
            .flatten()
            .filter(|cycle| cycle.is_open())
    };
    let outcome = agent_doc_write_runtime_io::run_command_with_empty_response_recovery(
        options,
        commit_mode,
        recover_empty_response_for_strict_closeout,
    );
    match (outcome, closing_cycle) {
        (Err(error), Some(closing)) => {
            settle_failed_strict_closeout(&file, &closing, force_disk, error)
        }
        (outcome, _) => outcome,
    }
}

/// `#respondsettle`: a strict closeout that fails AFTER its response was
/// durably captured is often finished seconds later by the retained worker
/// (a controller recycled mid-cycle by `make install` reseeds its relay model,
/// so the closeout CAS sees a stale expected hash; GH #60 is the zero-replica
/// variant). `respond` then exited nonzero and fired the dogfood "diagnose and
/// fix" prompt for a turn that commits on its own. Watch THIS cycle's durable
/// phase, bounded by the same settle window `session-check` uses, and report
/// success only when it reaches `committed`. A failure before capture
/// (pre-write gate, malformed patchback) leaves the phase at
/// `preflight_started` and returns its error at once. A committed cycle then
/// supersedes the error only if a fresh session check no longer interrupts
/// (GH #275): the closeout commits before its terminal session check, so
/// `committed` alone never proves the error was transient. This reads cycle
/// state and runs the check with only its narrow self-heals (snapshot
/// rebasing, retained projection settlement — `#sessioncheckread`), never
/// general recovery, and prints nothing to stdout.
fn settle_failed_strict_closeout(
    file: &Path,
    closing: &agent_doc_cycle_state_io::CycleState,
    force_disk: bool,
    error: anyhow::Error,
) -> Result<()> {
    let settled = poll_closing_cycle(
        &closing.cycle_id,
        agent_doc_session_check_io::session_check_settle_window(),
        RESPOND_SETTLE_POLL,
        || agent_doc_cycle_state_io::load(file).ok().flatten(),
    );
    if !failed_closeout_settled(closing, settled.as_ref()) {
        return Err(error);
    }
    // GH #275: a committed cycle proves the RESPONSE landed, not that the
    // closeout error was transient. The strict closeout commits BEFORE its
    // terminal session check, so a deterministic session-check refusal (the
    // shadow-backlog guard over `--todo-add` rows) left the cycle `committed`
    // and this path reported "superseded, needs no action" while every later
    // `session-check` failed on the same committed bytes. Only a fresh
    // status-only session check that no longer interrupts supersedes the error.
    //
    // `#resumemaintrace`: the owner that committed this cycle (the route-owned
    // supervisor's captured-finalize resume) can still hold the document apply
    // capability for its post-commit tail. Wait for it within the settle
    // window instead of failing closed at once: that replaced the superseded
    // error with `queue mutation deferred` and failed a committed turn. If it
    // never releases, nothing proves the error was superseded, so the original
    // error stands.
    //
    // `#deadmaintworker`: a maintenance worker that died during this closeout
    // left its request pending; adopt it before taking the guard so the
    // re-check below and every later session-check see it settled.
    recover_orphaned_queue_maintenance_before_closeout(file, "respond_post_commit_recheck");
    let apply_guard =
        match agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire_after_committed_closeout(
            file,
            agent_doc_session_check_io::session_check_settle_window(),
        ) {
            Ok(guard) => guard,
            Err(guard_error) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "strict_closeout_error_not_superseded file={} cycle={} reason=apply_guard_unavailable detail={} (#resumemaintrace)",
                        file.display(),
                        closing.cycle_id,
                        format!("{guard_error:#}").replace('\n', " ")
                    ),
                );
                return Err(error);
            }
        };
    let session_effects =
        agent_doc_closeout_runtime_io::session_check_effects_under_apply_guard(file, &apply_guard)?;
    match recheck_committed_closeout(
        agent_doc_session_check_io::session_check_settle_window(),
        RESPOND_SETTLE_POLL,
        || {
            // `#sessioncheckread`: `respond` owns write intent, so its re-check
            // keeps the narrow self-heals the status-only CLI now only reports.
            agent_doc_session_check_io::inspect_self_healing_under_apply_guard(
                file,
                &session_effects,
                &apply_guard,
            )
        },
    ) {
        CommittedCloseoutRecheck::Clean => {}
        CommittedCloseoutRecheck::StillInterrupted(message)
            if force_disk
                && agent_doc_session_check_io::is_committed_head_response_missing_interruption(
                    &message,
                ) =>
        {
            // The force-disk command committed this response to HEAD. Its
            // controller projection can still show the pre-closeout replica
            // until the VCS-refresh handoff completes; that specific visible
            // lag cannot invalidate the durable closeout.
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "strict_closeout_force_disk_visible_projection_lag_superseded file={} cycle={} session_check={}",
                    file.display(),
                    closing.cycle_id,
                    message.replace('\n', " ")
                ),
            );
        }
        CommittedCloseoutRecheck::StillInterrupted(message) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "strict_closeout_error_not_superseded file={} cycle={} reason=session_check_interrupted error={} session_check={}",
                    file.display(),
                    closing.cycle_id,
                    format!("{error:#}").replace('\n', " "),
                    message.replace('\n', " ")
                ),
            );
            return Err(anyhow::anyhow!(
                "{}",
                still_interrupted_closeout_report(&closing.cycle_id, &message)
            ));
        }
        CommittedCloseoutRecheck::Unverified(reason) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "strict_closeout_error_not_superseded file={} cycle={} reason=session_check_unverified detail={}",
                    file.display(),
                    closing.cycle_id,
                    reason.replace('\n', " ")
                ),
            );
            return Err(error);
        }
    }
    // `#closeoutstrandedmsg`: report the terminal outcome only. The superseded
    // error carries its own remedy ("STRANDED ... Run agent-doc commit"), and
    // quoting it beside "committed" told the agent to repair a turn that had
    // already closed. The full error stays in ops.log below.
    eprintln!("{}", recovered_closeout_report(&closing.cycle_id));
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "strict_closeout_error_settled_committed file={} cycle={} error={}",
            file.display(),
            closing.cycle_id,
            format!("{error:#}").replace('\n', " ")
        ),
    );
    Ok(())
}

/// `#deadmaintworker`: adopt and run an admitted queue-maintenance request
/// whose worker is gone, before a closeout takes the apply guard.
///
/// Only preflight used to redispatch such a request, so a worker that died
/// after claiming it kept every session-check interrupted until the next turn.
/// This is best effort: a live owner is left alone, and a failed recovery is
/// logged and leaves the request recoverable by the next closeout or
/// preflight, as before.
fn recover_orphaned_queue_maintenance_before_closeout(file: &Path, source: &str) {
    if let Err(error) =
        agent_doc_preflight_command_io::recover_orphaned_queue_maintenance(file, source)
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_maintenance_orphan_recovery_failed file={} source={source} error={}",
                file.display(),
                format!("{error:#}").replace('\n', " | "),
            ),
        );
    }
}

fn recovered_closeout_report(cycle_id: &str) -> String {
    format!(
        "[respond] closeout committed: the retained closeout committed cycle `{cycle_id}`; \
         an earlier transient closeout error was superseded and needs no action \
         (detail: strict_closeout_error_settled_committed in ops.log)"
    )
}

/// GH #275: the closeout's own cycle committed but the committed document still
/// fails its session check. Name the commit (so nobody re-commits) and the
/// live refusal (so the agent fixes the document), never the word "superseded".
fn still_interrupted_closeout_report(cycle_id: &str, session_check: &str) -> String {
    format!(
        "[respond] closeout committed cycle `{cycle_id}`, but the committed document still \
         fails its session check, so the closeout error was not superseded: {session_check}"
    )
}

/// What a fresh status-only session check says about a committed closeout.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CommittedCloseoutRecheck {
    /// `ok` or `steering pending`: the earlier error really was superseded.
    Clean,
    /// The committed bytes still interrupt: the error stands.
    StillInterrupted(String),
    /// The check itself failed, so nothing proves the error was superseded.
    Unverified(String),
}

/// Re-run the status-only session check for a committed closeout. A
/// self-converging interruption (`#scsettlewindow`) is re-sampled until it
/// resolves or `window` elapses, the same way operator `session-check` settles;
/// every other outcome is final at once.
fn recheck_committed_closeout(
    window: std::time::Duration,
    poll: std::time::Duration,
    mut inspect: impl FnMut() -> Result<agent_doc_session_check_io::SessionCheckStatus>,
) -> CommittedCloseoutRecheck {
    use agent_doc_session_check_io::SessionCheckStatus;
    let deadline = std::time::Instant::now() + window;
    loop {
        let verdict = match inspect() {
            Ok(SessionCheckStatus::Ok(_) | SessionCheckStatus::SteeringPending(_)) => {
                CommittedCloseoutRecheck::Clean
            }
            Ok(SessionCheckStatus::Interrupted(message)) => {
                CommittedCloseoutRecheck::StillInterrupted(message)
            }
            Err(error) => CommittedCloseoutRecheck::Unverified(format!("{error:#}")),
        };
        let converging = matches!(
            &verdict,
            CommittedCloseoutRecheck::StillInterrupted(message)
                if agent_doc_session_check_io::is_self_converging_interruption(message)
        );
        if !converging || std::time::Instant::now() + poll > deadline {
            return verdict;
        }
        std::thread::sleep(poll);
    }
}

const RESPOND_SETTLE_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// Re-read the cycle while it is `cycle_id` with a captured response still in
/// flight (`response_captured` / `write_applied`); return the last state seen.
fn poll_closing_cycle(
    cycle_id: &str,
    window: std::time::Duration,
    poll: std::time::Duration,
    load: impl FnMut() -> Option<agent_doc_cycle_state_io::CycleState>,
) -> Option<agent_doc_cycle_state_io::CycleState> {
    let started = std::time::Instant::now();
    poll_closing_cycle_with(
        cycle_id,
        window,
        poll,
        load,
        || started.elapsed(),
        std::thread::sleep,
    )
}

/// [`poll_closing_cycle`] over an injected clock (`elapsed` since the poll
/// began) and `sleep`, so the window logic is testable without wall time: a
/// test asserting "polled more than once before giving up" must not depend on
/// how long a loaded machine takes to run `load`.
fn poll_closing_cycle_with(
    cycle_id: &str,
    window: std::time::Duration,
    poll: std::time::Duration,
    mut load: impl FnMut() -> Option<agent_doc_cycle_state_io::CycleState>,
    mut elapsed: impl FnMut() -> std::time::Duration,
    mut sleep: impl FnMut(std::time::Duration),
) -> Option<agent_doc_cycle_state_io::CycleState> {
    loop {
        let state = load();
        let in_flight = state.as_ref().is_some_and(|state| {
            state.cycle_id == cycle_id
                && matches!(
                    state.phase,
                    agent_doc_turn::CyclePhase::ResponseCaptured
                        | agent_doc_turn::CyclePhase::WriteApplied
                )
        });
        if !in_flight || elapsed() + poll > window {
            return state;
        }
        sleep(poll);
    }
}

/// The failed command's own cycle committed: same cycle id, and it was open
/// before the command ran. A different (older or newer) committed cycle proves
/// nothing about this command's response.
fn failed_closeout_settled(
    closing: &agent_doc_cycle_state_io::CycleState,
    settled: Option<&agent_doc_cycle_state_io::CycleState>,
) -> bool {
    closing.is_open()
        && settled.is_some_and(|settled| {
            settled.cycle_id == closing.cycle_id
                && settled.phase == agent_doc_turn::CyclePhase::Committed
        })
}

pub fn recover_empty_response_for_strict_closeout(
    file: &Path,
    strict_closeout: bool,
    has_pending_mutation: bool,
    force_disk: bool,
    commit_requested: bool,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<bool> {
    let repair_effects =
        agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, apply_guard)?;
    if agent_doc_repair_io::recover_empty_response_for_strict_closeout(
        agent_doc_repair_runtime_io::repair_coordinator_effects(
            &repair_effects,
            &agent_doc_write_runtime_io::REPAIR_REPLAY_WRITE_EFFECTS,
        ),
        file,
        strict_closeout,
        has_pending_mutation,
        Some(force_disk),
    )? {
        return Ok(true);
    }
    // `#visibleresponseabsorb`: the response is already visible in the authority but
    // missing from HEAD, and `agent-doc commit` refuses it by naming this command.
    if commit_requested
        && !force_disk
        && agent_doc_commit_io::commit_visible_uncommitted_response(file)?
    {
        eprintln!("[write] empty response stdin; committed the visible uncommitted response");
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
pub fn run(file: &Path) -> Result<RepairOutcome> {
    let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let repair_effects =
        agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &apply_guard)?;
    agent_doc_repair_io::run(
        agent_doc_repair_runtime_io::repair_coordinator_effects(
            &repair_effects,
            &agent_doc_write_runtime_io::REPAIR_REPLAY_WRITE_EFFECTS,
        ),
        file,
    )
}

pub fn repair(file: &Path) -> Result<RepairOutcome> {
    // GH 91: classify the captured bytes before replaying them. Ordinary repair
    // replayed a GH 90 unlandable capture straight into an append-format
    // document (the template replay guard only covers template documents), and
    // every other retry surface already refuses those bytes.
    // A missing file keeps repair's own "file not found" refusal. This is a
    // read-only, fail-fast classification and therefore belongs before the
    // single apply transaction boundary below; acquiring the document guard
    // first would instead fail on project-root discovery and hide the stable
    // repair error contract.
    if !file.is_file() {
        anyhow::bail!("file not found: {}", file.display());
    }
    if let Some(unlandable) = agent_doc_session_check_io::current_unlandable_capture(file)? {
        anyhow::bail!("{}", unlandable.operator_report(file));
    }
    let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let repair_effects =
        agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &apply_guard)?;
    agent_doc_repair_io::repair(
        agent_doc_repair_runtime_io::repair_coordinator_effects(
            &repair_effects,
            &agent_doc_write_runtime_io::REPAIR_REPLAY_WRITE_EFFECTS,
        ),
        file,
    )
}

pub fn cancel_preflight_cycle(file: &Path) -> Result<agent_doc_turn::repair::CancelOutcome> {
    let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let effects = agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &apply_guard)?;
    agent_doc_repair_io::cancel_preflight_cycle(&effects, file)
}

/// Reclaim the empty preflight owned by a harness run that has already reached
/// a live actor boundary. Callers must establish that boundary before granting
/// the run-cancel authority used here.
pub fn cancel_preflight_cycle_after_run_cancel(
    file: &Path,
) -> Result<agent_doc_turn::repair::CancelOutcome> {
    let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let effects = agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &apply_guard)?;
    agent_doc_repair_io::cancel_preflight_cycle_after_run_cancel(&effects, file)
}

/// Reconcile a released closeout owner after the authoritative harness reports
/// a terminal turn event. The wait for release is independent of that proof.
pub fn cancel_preflight_cycle_after_owner_release(
    file: &Path,
) -> Result<agent_doc_turn::repair::CancelOutcome> {
    let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let effects = agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &apply_guard)?;
    agent_doc_repair_io::cancel_preflight_cycle_after_owner_release(&effects, file)
}

/// Reclaim the empty preflight whose owning pane's harness reported a turn
/// boundary after the cycle was last entered (`#runctrlclaude`).
pub fn cancel_preflight_cycle_after_harness_turn_end(
    file: &Path,
) -> Result<agent_doc_turn::repair::CancelOutcome> {
    let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let effects = agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &apply_guard)?;
    agent_doc_repair_io::cancel_preflight_cycle_after_harness_turn_end(&effects, file)
}

pub fn cancel_preflight_cycle_after_stable_dispatch_ready_pane(
    file: &Path,
) -> Result<agent_doc_turn::repair::CancelOutcome> {
    let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let effects = agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &apply_guard)?;
    agent_doc_repair_io::cancel_preflight_cycle_after_stable_dispatch_ready_pane(&effects, file)
}

/// Return the stable operation key only when the durable cycle contains a
/// non-empty captured response that is eligible for binary-owned closeout.
pub fn captured_finalize_resume_key(file: &Path) -> Result<Option<CapturedFinalizeResumeKey>> {
    Ok(
        agent_doc_cycle_state_io::load_projected_captured_finalize_resume(file)?
            .and_then(|resume| captured_finalize_resume_key_from_capture(&resume.capture)),
    )
}

fn captured_finalize_resume_key_from_capture(
    capture: &agent_doc_cycle_state_io::ProjectedCapturedResponse,
) -> Option<CapturedFinalizeResumeKey> {
    (!capture.response_body.trim().is_empty()).then(|| CapturedFinalizeResumeKey {
        cycle_id: capture.cycle_id.clone(),
        capture_id: capture.capture_id.clone(),
        response_sha256: capture.response_sha256.clone(),
    })
}

fn captured_finalize_projected_phase(
    file: &Path,
    expected: &CapturedFinalizeResumeKey,
) -> Result<Option<agent_doc_turn::CyclePhase>> {
    Ok(
        agent_doc_cycle_state_io::load_with_closeout_projection(file)?
            .filter(|state| {
                state.cycle_id == expected.cycle_id
                    && state.capture_id.as_deref() == Some(expected.capture_id.as_str())
                    && state.response_sha256.as_deref() == Some(expected.response_sha256.as_str())
            })
            .map(|state| state.phase),
    )
}

fn maybe_pause_captured_finalize_resume_before_owner_claim(file: &Path) -> Result<()> {
    let Ok(target) = std::env::var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_FILE") else {
        return Ok(());
    };
    if Path::new(&target) != file {
        return Ok(());
    }
    let Ok(marker) = std::env::var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_MARKER") else {
        return Ok(());
    };
    let release = std::env::var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_RELEASE")
        .context("captured-finalize resume test barrier requires a release path")?;
    std::fs::write(marker, b"ready")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !Path::new(&release).exists() {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "timed out waiting for captured-finalize resume barrier release"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}

/// Resume one exact captured finalize operation through the existing strict
/// repair/write/commit path. Disk fallback is explicitly disabled: a live or
/// reconnecting editor remains authoritative, and convergence failures retain
/// the same durable capture until a later controller state edge.
pub fn resume_captured_finalize(
    file: &Path,
    expected: &CapturedFinalizeResumeKey,
) -> CapturedFinalizeResumeOutcome {
    let observed_key = match captured_finalize_resume_key(file) {
        Ok(current) => current,
        Err(err) => {
            return classify_captured_finalize_resume_error(&format!("{err:#}"));
        }
    };
    if observed_key.as_ref() != Some(expected) {
        return CapturedFinalizeResumeOutcome::Superseded;
    }

    let observed_resolved =
        match agent_doc_cycle_state_io::load_projected_captured_finalize_resume(file) {
            Ok(Some(resolved)) => resolved,
            Ok(None) => return CapturedFinalizeResumeOutcome::Superseded,
            Err(err) => return classify_captured_finalize_resume_error(&format!("{err:#}")),
        };
    let observed_phase = match captured_finalize_projected_phase(file, expected) {
        Ok(phase) => phase,
        Err(err) => return classify_captured_finalize_resume_error(&format!("{err:#}")),
    };
    if let Err(err) = maybe_pause_captured_finalize_resume_before_owner_claim(file) {
        return classify_captured_finalize_resume_error(&format!("{err:#}"));
    }
    // A winner may have landed while this attempt was waiting to enter owner
    // acquisition. Re-read the complete authority cut before even touching
    // the durable closeout-owner ledger so an already-superseded attempt has
    // literally zero write/log effects. This is only a fast retirement check;
    // the same cut is still revalidated under both owners below to close the
    // subsequent TOCTOU window.
    let preclaim_key = match captured_finalize_resume_key(file) {
        Ok(key) => key,
        Err(err) => return classify_captured_finalize_resume_error(&format!("{err:#}")),
    };
    let preclaim_resolved =
        match agent_doc_cycle_state_io::load_projected_captured_finalize_resume(file) {
            Ok(Some(resolved)) => resolved,
            Ok(None) => return CapturedFinalizeResumeOutcome::Superseded,
            Err(err) => return classify_captured_finalize_resume_error(&format!("{err:#}")),
        };
    let preclaim_phase = match captured_finalize_projected_phase(file, expected) {
        Ok(phase) => phase,
        Err(err) => return classify_captured_finalize_resume_error(&format!("{err:#}")),
    };
    if preclaim_key.as_ref() != Some(expected)
        || preclaim_resolved != observed_resolved
        || preclaim_phase != observed_phase
    {
        return CapturedFinalizeResumeOutcome::Superseded;
    }
    // Preserve the global closeout transaction order: the controller lease is
    // always claimed before the per-document apply guard. Nested strict-write
    // calls see this matching lease as covered instead of trying to acquire it
    // in the reverse order.
    let closeout_lease =
        match agent_doc_write_runtime_io::claim_captured_finalize_resume_closeout_lease(
            file,
            &expected.cycle_id,
        ) {
            Ok(agent_doc_write_runtime_io::CapturedFinalizeResumeLeaseClaim::Acquired(lease)) => {
                lease
            }
            Ok(agent_doc_write_runtime_io::CapturedFinalizeResumeLeaseClaim::CycleSuperseded) => {
                return CapturedFinalizeResumeOutcome::Superseded;
            }
            Err(err) => return classify_captured_finalize_resume_error(&format!("{err:#}")),
        };
    let apply_guard = match agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file) {
        Ok(guard) => guard,
        Err(err) => return classify_captured_finalize_resume_error(&format!("{err:#}")),
    };
    if let Err(err) = closeout_lease.ensure_still_held() {
        return classify_captured_finalize_resume_error(&format!("{err:#}"));
    }
    let locked_key = match captured_finalize_resume_key(file) {
        Ok(key) => key,
        Err(err) => return classify_captured_finalize_resume_error(&format!("{err:#}")),
    };
    let locked_resolved =
        match agent_doc_cycle_state_io::load_projected_captured_finalize_resume(file) {
            Ok(Some(resolved)) => resolved,
            Ok(None) => return CapturedFinalizeResumeOutcome::Superseded,
            Err(err) => return classify_captured_finalize_resume_error(&format!("{err:#}")),
        };
    let locked_phase = match captured_finalize_projected_phase(file, expected) {
        Ok(phase) => phase,
        Err(err) => return classify_captured_finalize_resume_error(&format!("{err:#}")),
    };
    // The unlocked cut is only an admission hint. Intent id/target, capture
    // bytes and hashes (the durable capture generation), origin, key, and
    // projected phase must all still be the exact same cut under both owners.
    if locked_key.as_ref() != Some(expected)
        || locked_resolved != observed_resolved
        || locked_phase != observed_phase
    {
        return CapturedFinalizeResumeOutcome::Superseded;
    }
    let resolved = locked_resolved;

    // GH 90: derive landability from the locked authority cut. A deterministic
    // structural refusal used to surface only after the attempt reached some
    // unrelated effect first (a native-save request to a dead editor pid), so
    // the loop reported that effect's failure and retried forever.
    let unlandable = match agent_doc_session_check_io::current_unlandable_capture(file) {
        Ok(unlandable) => unlandable.filter(|unlandable| {
            unlandable.capture_id == expected.capture_id
                && unlandable.response_sha256 == expected.response_sha256
        }),
        Err(err) => {
            return classify_captured_finalize_resume_error(&format!(
                "captured response landability check failed: {err:#}"
            ));
        }
    };
    if let Some(unlandable) = unlandable {
        let recovery = agent_doc_session_check_io::UnlandableCapture::recovery_command(file);
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "captured_finalize_resume_{} file={} cycle_id={} capture_id={} response_sha256={} action=stop_retrying recovery=\"{recovery}\"",
                agent_doc_session_check_io::UNLANDABLE_CAPTURE_TOKEN,
                file.display(),
                expected.cycle_id,
                expected.capture_id,
                expected.response_sha256,
            ),
        );
        return CapturedFinalizeResumeOutcome::Unlandable {
            reason: unlandable.operator_report(file),
            recovery,
        };
    }

    if matches!(
        resolved.origin,
        agent_doc_cycle_state_io::ProjectedCapturedFinalizeResumeOrigin::LegacyRetainedIntent { .. }
    ) {
        return resume_legacy_retained_delivery(
            file,
            expected,
            resolved,
            &closeout_lease,
            &apply_guard,
        );
    }

    // `#writeappliedcontinuation`: the response command owns capture and
    // materialization only through `write_applied`. Once that durable phase is
    // visible, replaying the command would start capture again after pending
    // response intent has already been cleared. Continue the exact capture
    // through retained delivery/snapshot/commit instead.
    if matches!(
        locked_phase,
        Some(agent_doc_turn::CyclePhase::WriteApplied | agent_doc_turn::CyclePhase::Committed)
    ) {
        return resume_materialized_captured_finalize(
            file,
            expected,
            &closeout_lease,
            &apply_guard,
        );
    }

    let result = resume_captured_finalize_intent(file, expected, &closeout_lease, &apply_guard);
    match result {
        Ok(outcome) => {
            let committed = agent_doc_cycle_state_io::load_with_closeout_projection(file)
                .ok()
                .flatten()
                .is_some_and(|state| {
                    state.cycle_id == expected.cycle_id
                        && matches!(state.phase, agent_doc_turn::CyclePhase::Committed)
                });
            let closed_ignored_path = agent_doc_cycle_state_io::load_with_closeout_projection(file)
                .ok()
                .flatten()
                .is_some_and(|state| {
                    state.cycle_id == expected.cycle_id && state.closed_by_ignored_path_refusal()
                });
            if committed {
                CapturedFinalizeResumeOutcome::Committed {
                    repair_outcome: format!("{outcome:?}"),
                }
            } else if closed_ignored_path {
                CapturedFinalizeResumeOutcome::ClosedIgnoredPath
            } else if captured_finalize_resume_key(file).ok().flatten().as_ref() != Some(expected) {
                CapturedFinalizeResumeOutcome::Superseded
            } else {
                CapturedFinalizeResumeOutcome::WaitingForSignal {
                    reason: format!(
                        "strict repair returned {outcome:?} but the captured cycle is still open"
                    ),
                }
            }
        }
        Err(err) => classify_captured_finalize_resume_error(&format!("{err:#}")),
    }
}

fn resume_legacy_retained_delivery(
    file: &Path,
    expected: &CapturedFinalizeResumeKey,
    resolved: agent_doc_cycle_state_io::ProjectedCapturedFinalizeResume,
    closeout_lease: &agent_doc_write_runtime_io::CapturedFinalizeResumeCloseoutLease,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> CapturedFinalizeResumeOutcome {
    if let Err(err) = apply_guard.ensure_protects(file) {
        return classify_captured_finalize_resume_error(&format!("{err:#}"));
    }
    if let Err(err) = closeout_lease.ensure_still_held() {
        return classify_captured_finalize_resume_error(&format!("{err:#}"));
    }
    let agent_doc_cycle_state_io::ProjectedCapturedFinalizeResumeOrigin::LegacyRetainedIntent {
        intent_id,
        target_hash,
    } = resolved.origin
    else {
        return CapturedFinalizeResumeOutcome::Superseded;
    };
    if captured_finalize_resume_key_from_capture(&resolved.capture).as_ref() != Some(expected) {
        return CapturedFinalizeResumeOutcome::Superseded;
    }
    if let Err(err) = closeout_lease.ensure_still_held() {
        return classify_captured_finalize_resume_error(&format!("{err:#}"));
    }
    match agent_doc_document_realtime_io::settle_retained_captured_projection_through_authority_if_matches(
        file,
        &resolved.capture.response_body,
        "repair_resume_legacy_retained_capture",
        &intent_id,
        &target_hash,
    ) {
        Ok(true) => CapturedFinalizeResumeOutcome::RetainedDeliverySettled,
        Ok(false) => CapturedFinalizeResumeOutcome::WaitingForSignal {
            reason: format!(
                "legacy retained response delivery {intent_id} no longer has exact target {target_hash}, or editor authority has not acknowledged the replay"
            ),
        },
        Err(err) => classify_captured_finalize_resume_error(&format!(
            "legacy retained response delivery replay failed: {err:#}"
        )),
    }
}

/// Load the durable capture that matches `expected`, retained projection first.
fn captured_closeout_for(
    file: &Path,
    expected: &CapturedFinalizeResumeKey,
) -> Result<Option<agent_doc_cycle_state_io::ProjectedCapturedResponse>> {
    let matches_expected = |capture: &agent_doc_cycle_state_io::ProjectedCapturedResponse| {
        capture.cycle_id == expected.cycle_id
            && capture.capture_id == expected.capture_id
            && capture.response_sha256 == expected.response_sha256
    };
    if let Some(capture) =
        agent_doc_cycle_state_io::load_projected_retained_captured_response(file)?
            .filter(matches_expected)
    {
        return Ok(Some(capture));
    }
    Ok(
        agent_doc_cycle_state_io::load_projected_captured_response(file, &expected.capture_id)?
            .filter(|capture| {
                capture.cycle_id == expected.cycle_id
                    && capture.response_sha256 == expected.response_sha256
            }),
    )
}

/// `#resumereplaynotidempotent`: drop the plan entries the document already
/// shows, so a resume cannot replay a mutation that provably landed.
///
/// `recorded_tracked_work_is_unlanded` answers for the cycle as a whole, and its
/// only id witnesses are `--done` ids, explicit add ids, and
/// `requested_mutations && !mutations_applied`. `--review-resolve`,
/// `--review-remove` and `--backlog-ungate` carry no id witness, and
/// `mutations_applied` flips only after the pending-write *transaction* succeeds
/// — so when the mutation content reached the document but its transaction was
/// retained, the flag under-reports and the whole plan is replayed.
///
/// Those three commands are not idempotent: each fails when its target is gone.
/// Observed live 2026-09-20 on `cycle-1789880782658` — the envelope had applied
/// (ops.log showed `review-resolve: archived 1 entry for #fpecompactheal`), the
/// write was retained, and every resume then refused with `review item not
/// found: #fpecompact…`. That retry can never succeed: the id will never return
/// to `agent:review`, so the cycle latched at `write_applied` until a manual
/// `agent-doc commit` cleared it.
///
/// The fix is per-entry, witnessed against the already-resolved current content,
/// and deliberately local to this function so the four guarded
/// `recorded_tracked_work_is_unlanded` call sites are untouched. Both witnesses
/// fail safe toward *keeping* a replay, because a dropped mutation is silent
/// tracked-work loss while a kept one is caught by the write path.
///
/// Returns a `shape:#id` descriptor per dropped entry, for the ops log.
/// The id an ops-log drop descriptor should name.
///
/// Bare-id flags carry the id itself; the `id=text` edit flags carry a pair, and
/// logging the whole pair would put an arbitrary backlog body in the ops log.
fn dropped_entry_id(entry: &str) -> &str {
    let id = entry.split_once('=').map_or(entry, |(id, _)| id);
    id.trim().trim_start_matches('#')
}

pub fn drop_already_applied_mutations(
    options: &mut agent_doc_write_command_io::CommandOptions,
    current_content: &str,
) -> Vec<String> {
    let mut dropped = Vec::new();
    let mut retain_witnessed =
        |shape: &str, entries: &mut Vec<String>, still_pending: &dyn Fn(&str) -> bool| {
            entries.retain(|entry| {
                if still_pending(entry) {
                    return true;
                }
                dropped.push(format!("{shape}:#{}", dropped_entry_id(entry)));
                false
            });
        };
    // Resolve and remove both TAKE the item out of `agent:review`, so presence
    // in that component is the exact "not yet applied" witness. Not
    // `collect_gated_review_ids`: it matches only the untyped `- [/]` prefix, so
    // a typed gate (`- [/release]`) would read as applied and be dropped.
    let review_witness =
        |id: &str| agent_doc_element_review::review_component_contains_id(current_content, id);
    retain_witnessed(
        "review-resolve",
        &mut options.review_resolve,
        &review_witness,
    );
    retain_witnessed("review-remove", &mut options.review_remove, &review_witness);
    // `#tododone`: `--todo-remove` deletes its item, so "the selector still
    // resolves in `agent:todo`" is its exact not-yet-applied witness. The other
    // todo flags are idempotent against a present item (done/reopen set a
    // state, edit sets a text) and stay in the replay.
    retain_witnessed("todo-remove", &mut options.todo_remove, &|selector| {
        agent_doc_element::todo::todo_selector_resolves(current_content, selector)
    });
    // Ungate resolves against `agent:review` first and falls back to the backlog
    // component, so "absent from review" is the WRONG witness for it — an item
    // gated in the backlog would read as already ungated.
    retain_witnessed("backlog-ungate", &mut options.pending_ungate, &|id| {
        agent_doc_element_review::id_is_gated_in_tracked_work(current_content, id)
    });
    // The `id=text` edit family. Each searches exactly ONE component and errors
    // when the id is not in it, so each needs its own scope: an item this cycle
    // gated out of `agent:backlog` into `agent:review` is still plainly present
    // in the document while being unreachable to `--backlog-edit`. Observed live
    // 2026-09-20 on `cycle-1789921516976`, where `#ads-delivery-blackout` moved
    // to review and the replayed edit refused forever with `pending edit: no
    // item with id [#ads-delivery-blackout]`.
    //
    // Re-applying an edit whose target IS still present is idempotent — it sets
    // the text to the same value — so "present" safely keeps the replay.
    for (shape, pairs, scope) in [
        (
            "backlog-edit",
            &mut options.pending_edit,
            agent_doc_element_review::TrackedWorkScope::Backlog,
        ),
        (
            "icebox-edit",
            &mut options.icebox_edit,
            agent_doc_element_review::TrackedWorkScope::Icebox,
        ),
        (
            "review-edit",
            &mut options.review_edit,
            agent_doc_element_review::TrackedWorkScope::Review,
        ),
    ] {
        retain_witnessed(shape, pairs, &|pair| {
            // A pair with no `=` is malformed; leave it for the write path to
            // reject with its own message rather than silently swallowing it.
            let Some((id, _)) = pair.split_once('=') else {
                return true;
            };
            agent_doc_element_review::tracked_work_id_present(current_content, id, scope)
        });
    }
    // `#resumereplayauditrest`: the remaining error-on-missing shapes.
    //
    // `--backlog-gate` refuses only once the id is open NOWHERE: `gate` takes
    // the item from the backlog, else accepts an already-open review item as a
    // NoOp, else falls through to `gate_in_place`, whose `op_gate` is the only
    // step that errors. Re-gating an item that IS still open is a
    // `validate_transition` NoOp, so keeping that replay is free.
    //
    // `--backlog-set-gate-type` and `--backlog-set-verify` resolve through
    // `find_open_tracked_work_component_in_content`, which fails with `id not
    // found in backlog/icebox` on the same condition. Their `id=value` pairs
    // reuse `dropped_entry_id` so the ops log names the id, not the payload.
    let open_witness =
        |id: &str| agent_doc_element_review::id_is_open_in_tracked_work(current_content, id);
    retain_witnessed("backlog-gate", &mut options.pending_gate, &open_witness);
    let open_pair_witness = |pair: &str| {
        // Malformed pairs belong to the write path's own error message.
        let Some((id, _)) = pair.split_once('=') else {
            return true;
        };
        open_witness(id)
    };
    retain_witnessed(
        "backlog-set-gate-type",
        &mut options.pending_set_gate_type,
        &open_pair_witness,
    );
    retain_witnessed(
        "backlog-set-verify",
        &mut options.pending_set_verify,
        &open_pair_witness,
    );
    // `--backlog-reorder` is ONE comma-separated id list, but `op_reorder`
    // validates every id against the backlog component before reordering
    // anything and bails on the first missing one — so a single reaped id kills
    // the whole reorder forever. The witness is therefore per id: drop the ids
    // the backlog no longer lists, keep the reorder for the survivors, and drop
    // the flag entirely when none survive. Any state counts, because
    // `op_reorder` sees `[x]` items that have not been reaped yet.
    // `#respondcloseoutbacklog`: an add whose explicit OR inferred bare-tag id
    // already names an active item with the same text is this mutation, already
    // landed (the retained foreground write absorbed it). Replaying it used to
    // file the same item again under a coined id. Different text under that id
    // is kept, so the add path still owns the collision decision.
    // The descriptor names the landed id, never the item body.
    for (shape, items) in [
        ("backlog-add", &mut options.pending_add),
        ("backlog-add-gated", &mut options.pending_add_gated),
        ("backlog-add-back", &mut options.pending_add_back),
        ("icebox-add", &mut options.icebox_add),
        ("icebox-add-back", &mut options.icebox_add_back),
    ] {
        items.retain(|item| {
            match agent_doc_element_review::add_already_landed(current_content, item) {
                Some(id) => {
                    dropped.push(format!("{shape}:#{id}"));
                    false
                }
                None => true,
            }
        });
    }
    if let Some(order) = options.pending_reorder.take() {
        let mut kept: Vec<String> = Vec::new();
        for id in order.split(',').map(str::trim).filter(|id| !id.is_empty()) {
            if agent_doc_element_review::id_is_in_backlog_any_state(current_content, id) {
                kept.push(id.to_string());
            } else {
                dropped.push(format!("backlog-reorder:#{}", dropped_entry_id(id)));
            }
        }
        // A single surviving id is still a real permutation — `op_reorder`
        // moves it to the head — so keep the flag whenever anything survives.
        if !kept.is_empty() {
            options.pending_reorder = Some(kept.join(","));
        }
    }
    dropped
}

/// `#deferredmutdrop`: replay this closeout's tracked-work half when only its
/// response half materialized.
///
/// A capture reaches `write_applied` as soon as the response cell is durable.
/// The tracked-work half runs AFTER that write and can be retained by the same
/// no-live-editor barrier that retained the response — and the retained document
/// write carries only the response target. Continuing straight to commit from
/// there publishes a half-applied cycle: observed live 2026-09-10 on
/// `cycle-1789080212116`, where `respond --done ... --backlog-gate ...
/// --backlog-add ...` committed its response as `3e61bbb726` while backlog,
/// queue, and review stayed byte-identical to their pre-cycle state, and manual
/// `write --pending-only --commit` + `commit` was the only recovery.
///
/// The capture already carries the validated mutation plan
/// (`capture_closeout_mutation_plan_before_authority_resolution` attaches it to
/// the same capture precisely so recovery cannot commit only the response), so
/// replay it as a tracked-work-only write with NO commit: the materialized
/// continuation below still commits both halves as one transaction.
///
/// The replay is gated on this cycle's own recorded mutations still being
/// unlanded — the same predicate `commit` and `session-check` use — so a
/// closeout whose mutations DID apply is left alone and a resume that runs
/// repeatedly cannot double-apply. An error here is deliberately propagated:
/// a mutation half that cannot land must fail closed rather than let the
/// continuation report a committed cycle.
fn apply_unlanded_captured_mutation_plan(
    file: &Path,
    expected: &CapturedFinalizeResumeKey,
    closeout_lease: &agent_doc_write_runtime_io::CapturedFinalizeResumeCloseoutLease,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<bool> {
    apply_guard.ensure_protects(file)?;
    let Some(capture) = captured_closeout_for(file, expected)? else {
        return Ok(false);
    };
    let Some(plan_json) = capture.mutation_plan_json.as_deref() else {
        return Ok(false);
    };
    let Some(state) = agent_doc_cycle_state_io::load(file)? else {
        return Ok(false);
    };
    if state.cycle_id != expected.cycle_id {
        return Ok(false);
    }
    let current_content =
        agent_doc_document_realtime_io::try_resolve_current_doc_from_file_with_source(
            file,
            "captured_finalize_resume_tracked_work_witness",
        )
        .map(|resolved| resolved.content)?;
    if !agent_doc_turn::write_ownership::recorded_tracked_work_is_unlanded(
        agent_doc_turn::write_ownership::RecordedTrackedWork {
            done_ids: &state.pending_done_ids,
            added_ids: &state.pending_added_ids,
            requested_done_ids: &state.requested_done_ids,
            requested_added_ids: &state.requested_added_ids,
            // `#mutplanwitness`: a captured plan carrying only gates,
            // ungates, edits, reorders, review-edits or a --status change has
            // no id the text witnesses can see, so without this the resume
            // reported "landed" and dropped the tracked-work half.
            requested_mutations: state.requested_tracked_work_mutations,
            mutations_applied: state.tracked_work_mutations_applied,
        },
        &current_content,
    ) {
        return Ok(false);
    }
    let plan: agent_doc_write_command_io::CapturedCloseoutMutationPlan =
        serde_json::from_str(plan_json)
            .map_err(|err| anyhow::anyhow!("decode captured closeout mutation plan: {err}"))?;
    let mut options =
        agent_doc_write_command_io::CommandOptions::recovery_from_captured_closeout_mutation_plan(
            file, plan,
        );
    // A tracked-work-only write rejects the response-shaped transports.
    options.is_template = false;
    options.is_stream = false;
    options.is_ipc = false;
    options.pending_only = true;
    options.origin = Some("captured_finalize_resume_tracked_work".to_string());
    let dropped = drop_already_applied_mutations(&mut options, &current_content);
    if !dropped.is_empty() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "captured_finalize_resume_tracked_work_already_applied file={} cycle_id={} capture_id={} dropped={}",
                file.display(),
                expected.cycle_id,
                expected.capture_id,
                dropped.join(","),
            ),
        );
    }
    if !options.has_pending_mutation() {
        return Ok(false);
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "captured_finalize_resume_tracked_work_replay file={} cycle_id={} capture_id={} plan_hash={} recovery=pending_only_no_commit",
            file.display(),
            expected.cycle_id,
            expected.capture_id,
            agent_doc_hash::content_hash(plan_json),
        ),
    );
    agent_doc_write_runtime_io::run_command_with_response_under_captured_finalize_resume_owners(
        options,
        agent_doc_write_command_io::CommitMode::None,
        String::new(),
        closeout_lease,
        apply_guard,
    )
    .with_context(|| {
        format!(
            "the response half of the captured closeout for {} is materialized but its tracked-work half could not be replayed; refusing to commit a half-applied cycle",
            file.display()
        )
    })?;
    Ok(true)
}

fn resume_materialized_captured_finalize(
    file: &Path,
    expected: &CapturedFinalizeResumeKey,
    closeout_lease: &agent_doc_write_runtime_io::CapturedFinalizeResumeCloseoutLease,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> CapturedFinalizeResumeOutcome {
    use agent_doc_session_check_io::SessionCheckEffects;

    // `#deferredmutdrop`: continue the SAME closeout, not just its response half.
    if let Err(err) = closeout_lease.ensure_still_held() {
        return classify_captured_finalize_resume_error(&format!("{err:#}"));
    }
    if let Err(err) =
        apply_unlanded_captured_mutation_plan(file, expected, closeout_lease, apply_guard)
    {
        return classify_captured_finalize_resume_error(&format!("{err:#}"));
    }

    let session_effects = match closeout_lease.applying_session_check_effects(file, apply_guard) {
        Ok(effects) => effects,
        Err(err) => return classify_captured_finalize_resume_error(&format!("{err:#}")),
    };
    if let Err(err) = closeout_lease.ensure_still_held() {
        return classify_captured_finalize_resume_error(&format!("{err:#}"));
    }
    match session_effects.resume_captured_finalize(file) {
        Ok(agent_doc_session_check_io::CapturedFinalizeResumeOutcome::Committed) => {
            CapturedFinalizeResumeOutcome::Committed {
                repair_outcome: "ContinuedWriteAppliedCapture".to_string(),
            }
        }
        Ok(agent_doc_session_check_io::CapturedFinalizeResumeOutcome::Superseded) => {
            CapturedFinalizeResumeOutcome::Superseded
        }
        Ok(agent_doc_session_check_io::CapturedFinalizeResumeOutcome::ClosedIgnoredPath) => {
            CapturedFinalizeResumeOutcome::ClosedIgnoredPath
        }
        Ok(agent_doc_session_check_io::CapturedFinalizeResumeOutcome::Retained { reason }) => {
            CapturedFinalizeResumeOutcome::WaitingForSignal { reason }
        }
        Ok(agent_doc_session_check_io::CapturedFinalizeResumeOutcome::RetryAt {
            reason,
            retry_at_secs,
        }) => CapturedFinalizeResumeOutcome::RetryAt {
            reason,
            retry_at_secs,
        },
        Ok(agent_doc_session_check_io::CapturedFinalizeResumeOutcome::NotApplicable) => {
            CapturedFinalizeResumeOutcome::WaitingForSignal {
                reason: "the materialized captured closeout continuation is not yet applicable"
                    .to_string(),
            }
        }
        Err(err) => classify_captured_finalize_resume_error(&format!("{err:#}")),
    }
}

/// Run the operator-facing status-only session check. Durable capture replay is
/// owned by finalize/write/preflight and the route supervisor; observing status
/// must never manufacture a second document mutation. `#sessioncheckread`: it
/// never writes the document, its archive/index, the snapshot, the git index,
/// `HEAD`, or a submodule pointer either — each self-heal it finds is reported
/// with `agent-doc repair <FILE> --session-check-heal`.
pub fn run_session_check(file: &Path, codex_final_gate: bool) -> Result<()> {
    agent_doc_session_check_io::with_status_only_transaction(|| {
        // `#scsettlewindow` (GH #60): the harness runs this exactly once after a
        // deferred closeout, so it waits out a self-converging state rather than
        // reporting whatever it sampled at entry.
        agent_doc_session_check_io::run_read_only_settling(
            file,
            codex_final_gate,
            &agent_doc_closeout_runtime_io::session_check_effects(),
            agent_doc_session_check_io::session_check_settle_window(),
        )?;
        // `#closeout-steering`: the post-commit check also carries operator
        // steering the closeout report has not surfaced yet (same agent-channel
        // watermark, so nothing repeats). `#sessioncheckread`: status-only, so a
        // claimed-row cancellation is reported, not applied.
        agent_doc_session_check_io::midturn_steering::emit_closeout_steering_status_only(
            file,
            &mut std::io::stdout().lock(),
        );
        Ok(())
    })
}

/// `agent-doc repair <FILE> --session-check-heal` (`#sessioncheckread`): apply
/// exactly the self-heals the read-only `session-check` reports, through the
/// same check, then report its terminal status. Rerun `session-check` after.
pub fn run_session_check_heal(file: &Path) -> Result<()> {
    run_session_check_heal_waiting_for_owner(
        file,
        agent_doc_queue_io::queue_edit_owner::OPERATOR_REPAIR_OWNER_WAIT,
    )
}

/// [`run_session_check_heal`] with an explicit bound on how long it waits for
/// a live queue apply owner before deferring. Every heal effect runs after
/// that wait, under the acquired guard.
pub fn run_session_check_heal_waiting_for_owner(
    file: &Path,
    owner_wait: std::time::Duration,
) -> Result<()> {
    // Removed-claim settlement has its own completion-feedback transaction.
    // It must finish before this repair owns QueueEditGuard so the global lock
    // order remains completion -> queue apply and cannot ABBA with reporters.
    agent_doc_session_check_io::midturn_steering::apply_pending_claim_cancellations(file)?;
    // `#deadmaintworker`: the read-only check names this command for a
    // maintenance request whose worker is gone; adopt and run it before the
    // guard, since the worker body takes the apply flock itself.
    recover_orphaned_queue_maintenance_before_closeout(file, "session_check_heal");
    {
        // Wait out a live closeout instead of failing
        // the heal `session-check` named while that closeout holds the flock.
        let apply_guard =
            agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire_for_operator_repair(
                file, owner_wait,
            )?;
        let session_effects =
            agent_doc_closeout_runtime_io::session_check_effects_under_apply_guard(
                file,
                &apply_guard,
            )?;
        agent_doc_session_check_io::run_self_heal_under_apply_guard(
            file,
            &session_effects,
            &apply_guard,
        )?;
    }
    // The applying twin advances the report only after the cancellation
    // transaction above and the remaining guarded self-heals both succeeded.
    agent_doc_session_check_io::midturn_steering::emit_closeout_steering(
        file,
        &mut std::io::stdout().lock(),
    );
    Ok(())
}

fn resume_captured_finalize_intent(
    file: &Path,
    expected: &CapturedFinalizeResumeKey,
    closeout_lease: &agent_doc_write_runtime_io::CapturedFinalizeResumeCloseoutLease,
    apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
) -> Result<RepairOutcome> {
    apply_guard.ensure_protects(file)?;
    closeout_lease.ensure_still_held()?;
    let retained = agent_doc_cycle_state_io::load_projected_retained_captured_response(file)?
        .filter(|capture| {
            capture.cycle_id == expected.cycle_id
                && capture.capture_id == expected.capture_id
                && capture.response_sha256 == expected.response_sha256
        });
    let capture = match retained {
        Some(capture) => Some(capture),
        None => {
            agent_doc_cycle_state_io::load_projected_captured_response(file, &expected.capture_id)?
                .filter(|capture| {
                    capture.cycle_id == expected.cycle_id
                        && capture.response_sha256 == expected.response_sha256
                })
        }
    };
    if let Some(capture) = capture
        && let Some(plan_json) = capture.mutation_plan_json.as_deref()
    {
        let plan: agent_doc_write_command_io::CapturedCloseoutMutationPlan =
            serde_json::from_str(plan_json)
                .map_err(|err| anyhow::anyhow!("decode captured closeout mutation plan: {err}"))?;
        let options =
            agent_doc_write_command_io::CommandOptions::recovery_from_captured_closeout_mutation_plan(
                file, plan,
            );
        let mut response = capture.intent_body.unwrap_or(capture.response_body);
        if let Some(normalized) =
            agent_doc_template::response_materialization::normalize_retained_legacy_patch_markers(
                &response,
            )
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "captured_finalize_legacy_patch_markers_normalized file={} cycle_id={} capture_id={} strategy=transient_replay_only",
                    file.display(),
                    expected.cycle_id,
                    expected.capture_id,
                ),
            );
            response = normalized;
        }
        closeout_lease.ensure_still_held()?;
        agent_doc_write_runtime_io::run_command_with_response_under_captured_finalize_resume_owners(
            options,
            agent_doc_write_command_io::CommitMode::Required,
            response,
            closeout_lease,
            apply_guard,
        )?;
        return Ok(RepairOutcome::ReplayedResponse);
    }

    // Backward-compatible recovery for captures written before the typed
    // mutation plan became part of the Lazily intent.
    closeout_lease.ensure_still_held()?;
    RuntimeLegacyResumeRepair.repair(file, apply_guard)
}

/// Effects of the legacy captured-finalize repair fallback, split so the lease
/// ordering is testable without a controller (`#closeoutleaseresume`).
trait LegacyResumeRepairEffects {
    #[cfg(test)]
    type Lease;
    /// Claim the closeout lease for `cycle_id`. `Ok(None)` means the cycle was
    /// superseded; a lease held by another closeout is an `Err` carrying the
    /// retry deadline.
    #[cfg(test)]
    fn claim_closeout_lease(&self, file: &Path, cycle_id: &str) -> Result<Option<Self::Lease>>;
    #[cfg(test)]
    fn ensure_lease_still_held(&self, lease: &Self::Lease) -> Result<()>;
    fn repair(
        &self,
        file: &Path,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<RepairOutcome>;
}

struct RuntimeLegacyResumeRepair;

impl LegacyResumeRepairEffects for RuntimeLegacyResumeRepair {
    #[cfg(test)]
    type Lease = agent_doc_write_runtime_io::CapturedFinalizeResumeCloseoutLease;

    #[cfg(test)]
    fn claim_closeout_lease(&self, file: &Path, cycle_id: &str) -> Result<Option<Self::Lease>> {
        Ok(
            match agent_doc_write_runtime_io::claim_captured_finalize_resume_closeout_lease(
                file, cycle_id,
            )? {
                agent_doc_write_runtime_io::CapturedFinalizeResumeLeaseClaim::Acquired(lease) => {
                    Some(*lease)
                }
                agent_doc_write_runtime_io::CapturedFinalizeResumeLeaseClaim::CycleSuperseded => {
                    None
                }
            },
        )
    }

    #[cfg(test)]
    fn ensure_lease_still_held(&self, lease: &Self::Lease) -> Result<()> {
        lease.ensure_still_held()
    }

    fn repair(
        &self,
        file: &Path,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<RepairOutcome> {
        let repair_effects =
            agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, apply_guard)?;
        agent_doc_repair_io::repair_preserving_live_authority(
            agent_doc_repair_runtime_io::repair_coordinator_effects(
                &repair_effects,
                &agent_doc_write_runtime_io::REPAIR_REPLAY_WRITE_EFFECTS,
            ),
            file,
        )
    }
}

/// `#closeoutleaseresume` (GH #240 follow-up): the legacy repair coordinator
/// strikes answered queue heads, advances the snapshot and commits. It runs
/// only while this resume holds the cycle's closeout lease, acquired through
/// the same controller actor CAS a live `respond` closeout holds — so the two
/// can never drive one closeout at once.
///
/// A lease held by another closeout propagates as an error with the lease
/// deadline (`CLOSEOUT_OWNER_RETRY_AT_MARKER`), which the resume classifies
/// as `RetryAt`: one bounded timer edge that any earlier document edge
/// preempts, never a poll loop. A superseded cycle mutates nothing.
#[cfg(test)]
fn run_legacy_resume_repair_under_closeout_lease<E: LegacyResumeRepairEffects>(
    effects: &E,
    file: &Path,
    expected: &CapturedFinalizeResumeKey,
) -> Result<RepairOutcome> {
    let Some(lease) = effects.claim_closeout_lease(file, &expected.cycle_id)? else {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "captured_finalize_resume_legacy_repair_skipped file={} cycle_id={} capture_id={} reason=cycle_superseded",
                file.display(),
                expected.cycle_id,
                expected.capture_id,
            ),
        );
        return Ok(RepairOutcome::Noop);
    };
    let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    effects.ensure_lease_still_held(&lease)?;
    let outcome = effects.repair(file, &apply_guard);
    drop(lease);
    outcome
}

/// The `refusing structurally invalid canonical target for <file> (<reason>)`
/// clause of an error chain, if one is present (GH 90).
fn structural_target_refusal_clause(reason: &str) -> Option<&str> {
    const NEEDLE: &str = "refusing structurally invalid canonical target";
    let start = reason.find(NEEDLE)?;
    let clause = &reason[start..];
    let end = clause.find("; ").unwrap_or(clause.len());
    Some(&clause[..end])
}

/// GH 90 escape hatch: re-capture a deterministically unlandable response with
/// its marker text escaped, then land it through the normal strict closeout.
///
/// Fails closed, mutating nothing, unless every precondition is proven:
/// - there is a captured response a resume would replay, and its bytes are
///   refused by `response_landability_refusal` (a landable capture is never
///   rewritten — that is `--resume-capture`'s job);
/// - escaping ONLY the marker-shaped bytes (`requote_unlandable_marker_text`)
///   makes the same validator accept it;
/// - the cycle can still accept a re-capture (`preflight_started` /
///   `response_captured`), and every retained document-write intent is itself
///   a structurally invalid target, so discarding it can never discard
///   landable text. Operator text lives in the editor authority, not in those
///   targets, and is untouched.
///
/// After the re-capture the operation is the ordinary captured-finalize resume
/// of the new capture, so closeout stays one atomic response/mutation/commit
/// transaction; if that resume is deferred, the new — landable — capture is
/// what the loop retries.
pub fn requote_unlandable_capture(file: &Path) -> Result<CapturedFinalizeResumeOutcome> {
    let capture =
        agent_doc_session_check_io::current_replayable_capture(file)?.with_context(|| {
            format!(
                "{} has no unmaterialized captured response to re-capture",
                file.display()
            )
        })?;
    let Some(unlandable) = agent_doc_session_check_io::unlandable_capture_reason(&capture) else {
        anyhow::bail!(
            "captured response {} for {} is landable; refusing to rewrite it. Resume it unchanged with `agent-doc repair {} --resume-capture`.",
            capture.capture_id,
            file.display(),
            file.display(),
        );
    };
    let body = agent_doc_session_check_io::captured_replay_body(&capture);
    let requoted =
        agent_doc_template::response_materialization::requote_unlandable_marker_text(body);
    if let Some(still) =
        agent_doc_template::response_materialization::response_landability_refusal(&requoted)
    {
        anyhow::bail!(
            "escaping the component-marker text of captured response {} for {} did not make it landable ({still}); the capture is retained unchanged. Original refusal: {}",
            capture.capture_id,
            file.display(),
            unlandable.reason,
        );
    }
    if let Some(state) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? {
        anyhow::ensure!(
            matches!(
                state.phase,
                agent_doc_turn::CyclePhase::PreflightStarted
                    | agent_doc_turn::CyclePhase::ResponseCaptured
            ),
            "cycle {} for {} is `{:?}` and cannot accept a re-capture; the capture is retained unchanged",
            state.cycle_id,
            file.display(),
            state.phase,
        );
    }
    let journal = agent_doc_document_realtime_io::pending_document_write_journal(file);
    for intent in &journal {
        anyhow::ensure!(
            agent_doc_element::element::structural_corruption_reason(&intent.target_content)
                .is_some(),
            "retained document write {} for {} is a structurally valid target; refusing to discard it while re-capturing. The capture is retained unchanged.",
            intent.intent_id,
            file.display(),
        );
    }
    if !journal.is_empty() {
        agent_doc_document_realtime_io::clear_all_deferred_document_write_intents(
            file,
            "repair_requote_unlandable_capture",
        )?;
    }
    let baseline = match capture.baseline_content.clone() {
        Some(baseline) => baseline,
        None => agent_doc_document_realtime_io::try_resolve_current_document_content(
            file,
            "repair_requote_unlandable_capture",
        )?,
    };
    agent_doc_capture_io::capture_response_with_current_content_and_intent_and_plan(
        file,
        &requoted,
        &baseline,
        Some(&requoted),
        capture.mutation_plan_json.as_deref(),
    )?;
    let requoted_sha256 = agent_doc_hash::content_hash(&requoted);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "captured_response_requoted file={} cycle_id={} capture_id={} old_response_sha256={} new_response_sha256={} cleared_retained_intents={} reason_bytes={}",
            file.display(),
            capture.cycle_id,
            capture.capture_id,
            capture.response_sha256,
            requoted_sha256,
            journal.len(),
            unlandable.reason.len(),
        ),
    );
    let key = captured_finalize_resume_key(file)?
        .filter(|key| key.response_sha256 == requoted_sha256)
        .with_context(|| {
            format!(
                "re-captured the requoted response for {} but no resume key names it",
                file.display()
            )
        })?;
    Ok(resume_captured_finalize(file, &key))
}

/// Extract the durable closeout-owner lease deadline carried across process
/// boundaries by write-runtime errors.
///
/// This is public so every recovery adapter classifies the same owner handoff
/// as retryable instead of treating the rendered error as an unrelated
/// closeout failure.
pub fn captured_finalize_retry_at(reason: &str) -> Option<u64> {
    reason
        .split_once(agent_doc_write_runtime_io::CLOSEOUT_OWNER_RETRY_AT_MARKER)
        .and_then(|(_, suffix)| {
            suffix
                .split(|character: char| !character.is_ascii_digit())
                .next()
        })
        .filter(|digits| !digits.is_empty())
        .and_then(|digits| digits.parse::<u64>().ok())
}

fn classify_captured_finalize_resume_error(reason: &str) -> CapturedFinalizeResumeOutcome {
    if let Some(retry_at_secs) = captured_finalize_retry_at(reason) {
        return CapturedFinalizeResumeOutcome::RetryAt {
            reason: reason.to_string(),
            retry_at_secs,
        };
    }
    let lower = reason.to_ascii_lowercase();
    // GH 90: a structurally invalid canonical target is the TRUE blocker even
    // when a native-save verdict is also in the error chain. Lead with it, so
    // the bounded `reason_head` the loop prints names the structural reason
    // instead of a (possibly stale) editor-endpoint diagnosis.
    if let Some(structural) = structural_target_refusal_clause(reason) {
        return CapturedFinalizeResumeOutcome::NeedsOperator {
            reason: format!("{structural} [structural_target_refusal]; full error: {reason}"),
        };
    }
    // An operator-required native-save verdict can be wrapped by the generic
    // editor-convergence context below. Classify its structural token first so
    // that context cannot demote a permanent plugin/binary generation fence
    // into an automatic state-edge retry.
    if lower.contains(agent_doc_document_realtime_io::EDITOR_NATIVE_SAVE_NEEDS_OPERATOR_TOKEN) {
        return CapturedFinalizeResumeOutcome::NeedsOperator {
            reason: reason.to_string(),
        };
    }
    // Every needle here matches error *prose* except one. `#retainconv`:
    // `await_editor_replica` was written for the name of the typed error the
    // whole retained-write class is built from — but `Display` prints only the
    // message, so nothing ever carried it and the canonical "wait for a state
    // edge" failure took the default `NeedsOperator` arm instead. The emitting
    // constructor now stamps `AWAIT_EDITOR_REPLICA_NO_DISK_WRITE_TOKEN`
    // (`agent-doc-document-realtime-io`) into every such refusal, which is what
    // makes this needle true by construction rather than by coincidence of
    // wording — including across the process boundaries (ops-log `reason_head`,
    // retained-capture reason, Codex stop hook) where a typed downcast cannot
    // reach.
    let waiting_for_signal = [
        "retry_without_disk_write",
        "editor_convergence_required",
        "compare_and_swap_raced",
        "await_editor_replica",
        "no relay replica is registered",
        "editor authority stayed",
        "active recovery attempt",
        "operation is already in progress",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if waiting_for_signal {
        return CapturedFinalizeResumeOutcome::WaitingForSignal {
            reason: reason.to_string(),
        };
    }
    let retryable_effect = [
        "controller_model_backpressure",
        "timed out",
        "timeout",
        "resource temporarily unavailable",
        "connection reset",
        "broken pipe",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    if retryable_effect {
        return CapturedFinalizeResumeOutcome::RetryableEffect {
            reason: reason.to_string(),
        };
    }
    CapturedFinalizeResumeOutcome::NeedsOperator {
        reason: reason.to_string(),
    }
}

#[cfg(test)]
mod captured_finalize_resume_tests {
    use super::*;

    /// `#closeoutleaseresume`: a scripted legacy-repair seam recording the
    /// order of lease and repair effects.
    struct ScriptedLegacyRepair {
        claim: std::cell::RefCell<Option<Result<Option<&'static str>>>>,
        lease_lost: bool,
        events: std::cell::RefCell<Vec<&'static str>>,
    }

    impl ScriptedLegacyRepair {
        fn new(claim: Result<Option<&'static str>>) -> Self {
            Self {
                claim: std::cell::RefCell::new(Some(claim)),
                lease_lost: false,
                events: std::cell::RefCell::new(Vec::new()),
            }
        }
    }

    impl LegacyResumeRepairEffects for ScriptedLegacyRepair {
        type Lease = &'static str;

        fn claim_closeout_lease(
            &self,
            _file: &Path,
            _cycle_id: &str,
        ) -> Result<Option<Self::Lease>> {
            self.events.borrow_mut().push("claim");
            self.claim
                .borrow_mut()
                .take()
                .expect("one claim per resume")
        }

        fn ensure_lease_still_held(&self, _lease: &Self::Lease) -> Result<()> {
            if self.lease_lost {
                anyhow::bail!("closeout owner lease was taken over");
            }
            Ok(())
        }

        fn repair(
            &self,
            _file: &Path,
            _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
        ) -> Result<RepairOutcome> {
            self.events.borrow_mut().push("repair");
            Ok(RepairOutcome::AlreadyApplied)
        }
    }

    fn legacy_key() -> CapturedFinalizeResumeKey {
        CapturedFinalizeResumeKey {
            cycle_id: "cycle-1".to_string(),
            capture_id: "capture-1".to_string(),
            response_sha256: "sha".to_string(),
        }
    }

    fn seed_test_document(file: &Path) {
        std::fs::create_dir_all(file.parent().unwrap().join(".agent-doc/locks")).unwrap();
        std::fs::write(file, "test\n").unwrap();
    }

    #[test]
    fn legacy_resume_repair_runs_only_after_acquiring_the_closeout_lease() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("session.md");
        let effects = ScriptedLegacyRepair::new(Ok(Some("lease")));
        seed_test_document(&file);
        let outcome =
            run_legacy_resume_repair_under_closeout_lease(&effects, &file, &legacy_key()).unwrap();
        assert_eq!(outcome, RepairOutcome::AlreadyApplied);
        assert_eq!(*effects.events.borrow(), vec!["claim", "repair"]);
    }

    #[test]
    fn legacy_resume_repair_defers_without_mutating_when_the_lease_is_held() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("session.md");
        let held = format!(
            "closeout operation is already in progress for cycle cycle-1 by foreground-finalize-1 pid=1 role=foreground_finalize until=1900000000 [{}1900000000]",
            agent_doc_write_runtime_io::CLOSEOUT_OWNER_RETRY_AT_MARKER,
        );
        let effects = ScriptedLegacyRepair::new(Err(anyhow::anyhow!(held)));
        let err = run_legacy_resume_repair_under_closeout_lease(&effects, &file, &legacy_key())
            .expect_err("a held lease must refuse the repair");
        assert_eq!(
            *effects.events.borrow(),
            vec!["claim"],
            "no repair effect may run"
        );
        assert!(matches!(
            classify_captured_finalize_resume_error(&format!("{err:#}")),
            CapturedFinalizeResumeOutcome::RetryAt {
                retry_at_secs: 1_900_000_000,
                ..
            }
        ));
    }

    #[test]
    fn legacy_resume_repair_is_a_no_op_for_a_superseded_cycle() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("session.md");
        let effects = ScriptedLegacyRepair::new(Ok(None));
        let outcome =
            run_legacy_resume_repair_under_closeout_lease(&effects, &file, &legacy_key()).unwrap();
        assert_eq!(outcome, RepairOutcome::Noop);
        assert_eq!(*effects.events.borrow(), vec!["claim"]);
    }

    #[test]
    fn legacy_resume_repair_refuses_once_the_lease_was_taken_over() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("session.md");
        let mut effects = ScriptedLegacyRepair::new(Ok(Some("lease")));
        effects.lease_lost = true;
        seed_test_document(&file);
        run_legacy_resume_repair_under_closeout_lease(&effects, &file, &legacy_key())
            .expect_err("a lost lease must refuse the repair");
        assert_eq!(*effects.events.borrow(), vec!["claim"]);
    }

    /// `#closeoutstrandedmsg`: a settled closeout reports only its terminal
    /// outcome, never the superseded error's STRANDED / `agent-doc commit` remedy.
    #[test]
    fn recovered_closeout_report_states_terminal_outcome_only() {
        let report = recovered_closeout_report("cycle-1");
        assert!(report.contains("committed cycle `cycle-1`"));
        for stale in ["STRANDED", "refusing", "Run agent-doc", "agent-doc commit"] {
            assert!(!report.contains(stale), "{stale} leaked into: {report}");
        }
    }

    #[test]
    fn convergence_failures_wait_for_a_state_edge() {
        for reason in [
            "recovery=retry_without_disk_write",
            "closeout blocked by editor_convergence_required",
            "compare_and_swap_raced",
        ] {
            assert!(matches!(
                classify_captured_finalize_resume_error(reason),
                CapturedFinalizeResumeOutcome::WaitingForSignal { .. }
            ));
        }
    }

    #[test]
    fn native_save_operator_verdict_outranks_generic_convergence_context() {
        let reason = format!(
            "closeout blocked by editor_convergence_required: plugin_generation_mismatch:1 [{}]",
            agent_doc_document_realtime_io::EDITOR_NATIVE_SAVE_NEEDS_OPERATOR_TOKEN,
        );
        assert!(matches!(
            classify_captured_finalize_resume_error(&reason),
            CapturedFinalizeResumeOutcome::NeedsOperator { .. }
        ));
    }

    /// GH 90 ask 4: when the error chain carries a structural target refusal
    /// AND a native-save verdict, the operator-visible reason leads with the
    /// structural refusal, so the bounded `reason_head` the loop prints names
    /// the true blocker instead of an editor-endpoint diagnosis.
    #[test]
    fn gh90_structural_target_refusal_leads_the_operator_reason() {
        let reason = format!(
            "native editor save for tasks/laptop/laptop.md requires operator inspection: diagnosis=plugin_generation_mismatch:1 [{}]: session_check_capture_without_retained_intent_native_save: refusing structurally invalid canonical target for tasks/laptop/laptop.md (non_standalone_component_marker:queue:close:line1740); current Lazily/editor authority is unchanged and pending intents remain retained",
            agent_doc_document_realtime_io::EDITOR_NATIVE_SAVE_NEEDS_OPERATOR_TOKEN,
        );
        match classify_captured_finalize_resume_error(&reason) {
            CapturedFinalizeResumeOutcome::NeedsOperator { reason } => {
                assert!(
                    reason.starts_with(
                        "refusing structurally invalid canonical target for tasks/laptop/laptop.md (non_standalone_component_marker:queue:close:line1740) [structural_target_refusal]"
                    ),
                    "{reason}"
                );
                // The loop prints a bounded head of this reason.
                let head: String = reason.chars().take(160).collect();
                assert!(head.contains("non_standalone_component_marker"), "{head}");
            }
            other => panic!("expected NeedsOperator, got {other:?}"),
        }
    }

    #[test]
    fn closeout_owner_collision_preserves_its_lease_deadline() {
        let reason = format!(
            "tracked-work replay: closeout operation is already in progress [{}123456]",
            agent_doc_write_runtime_io::CLOSEOUT_OWNER_RETRY_AT_MARKER,
        );
        assert!(matches!(
            classify_captured_finalize_resume_error(&reason),
            CapturedFinalizeResumeOutcome::RetryAt {
                retry_at_secs: 123456,
                ..
            }
        ));
    }

    #[test]
    fn transport_and_backpressure_failures_retry_the_effect() {
        for reason in [
            "controller_model_backpressure",
            "controller lookup timed out",
            "connection reset by peer",
        ] {
            assert!(matches!(
                classify_captured_finalize_resume_error(reason),
                CapturedFinalizeResumeOutcome::RetryableEffect { .. }
            ));
        }
    }

    /// `#retainconv` — the 2026-08-23 `agent-doc-bugs.md` latch.
    ///
    /// A retained-delivery refusal is the canonical "wait for a state edge"
    /// failure, yet none of the prose needles matched it, so it took the default
    /// arm and demanded an operator for a write that had already landed on disk.
    /// Bind the assertion to the emitting crate's exported token, not to a copy
    /// of the message, so the two sides cannot drift apart silently.
    #[test]
    fn a_retained_delivery_refusal_waits_for_a_state_edge() {
        let reason = format!(
            "queue consume: failed to write document: visible document write for plan.md is \
             retained by the lazy delivery projection because the editor state projection has not \
             converged; no secondary snapshot/commit or forced disk write was attempted. [{}]",
            agent_doc_document_realtime_io::AWAIT_EDITOR_REPLICA_NO_DISK_WRITE_TOKEN,
        );
        assert!(
            matches!(
                classify_captured_finalize_resume_error(&reason),
                CapturedFinalizeResumeOutcome::WaitingForSignal { .. }
            ),
            "a deferred write must not demand an operator: {reason}"
        );
    }

    #[test]
    fn ambiguous_content_failure_requires_operator_instead_of_retrying() {
        assert!(matches!(
            classify_captured_finalize_resume_error(
                "visible user-authored content diverged from the captured baseline"
            ),
            CapturedFinalizeResumeOutcome::NeedsOperator { .. }
        ));
    }

    #[test]
    fn retained_capture_produces_a_resume_key_without_current_cycle_state() {
        let capture = agent_doc_cycle_state_io::ProjectedCapturedResponse {
            cycle_id: "retained-cycle".to_string(),
            capture_id: "retained-capture".to_string(),
            response_sha256: "retained-response-sha".to_string(),
            response_body: "response body".to_string(),
            intent_body: None,
            mutation_plan_json: None,
            file_hash: None,
            snapshot_hash: None,
            baseline_content: None,
        };

        assert_eq!(
            captured_finalize_resume_key_from_capture(&capture),
            Some(CapturedFinalizeResumeKey {
                cycle_id: "retained-cycle".to_string(),
                capture_id: "retained-capture".to_string(),
                response_sha256: "retained-response-sha".to_string(),
            }),
        );
    }
}

#[cfg(test)]
mod respond_settle_tests {
    use super::*;

    fn cycle(id: &str, phase: &str) -> agent_doc_cycle_state_io::CycleState {
        serde_json::from_value(serde_json::json!({
            "cycle_id": id,
            "file": "/p/doc.md",
            "phase": phase,
            "last_event": "test",
            "started_at": 1,
            "updated_at": 1,
        }))
        .expect("minimal cycle state")
    }

    #[test]
    fn the_same_open_cycle_reaching_committed_settles() {
        assert!(failed_closeout_settled(
            &cycle("c1", "write_applied"),
            Some(&cycle("c1", "committed"))
        ));
    }

    #[test]
    fn a_different_committed_cycle_does_not_settle() {
        assert!(!failed_closeout_settled(
            &cycle("c1", "write_applied"),
            Some(&cycle("c0", "committed"))
        ));
    }

    #[test]
    fn a_still_open_or_missing_cycle_does_not_settle() {
        assert!(!failed_closeout_settled(
            &cycle("c1", "preflight_started"),
            Some(&cycle("c1", "write_applied"))
        ));
        assert!(!failed_closeout_settled(
            &cycle("c1", "write_applied"),
            None
        ));
    }

    #[test]
    fn polling_waits_for_an_in_flight_capture_to_commit() {
        let calls = std::cell::Cell::new(0);
        let settled = poll_closing_cycle(
            "c1",
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(1),
            || {
                calls.set(calls.get() + 1);
                Some(if calls.get() < 3 {
                    cycle("c1", "write_applied")
                } else {
                    cycle("c1", "committed")
                })
            },
        );
        assert_eq!(calls.get(), 3);
        assert!(failed_closeout_settled(
            &cycle("c1", "write_applied"),
            settled.as_ref()
        ));
    }

    #[test]
    fn polling_returns_at_once_before_capture() {
        let calls = std::cell::Cell::new(0);
        let settled = poll_closing_cycle(
            "c1",
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(1),
            || {
                calls.set(calls.get() + 1);
                Some(cycle("c1", "preflight_started"))
            },
        );
        assert_eq!(calls.get(), 1, "a pre-capture failure is not waited on");
        assert!(!failed_closeout_settled(
            &cycle("c1", "preflight_started"),
            settled.as_ref()
        ));
    }

    #[test]
    fn polling_gives_up_when_the_window_closes() {
        // Injected clock: the poll count is a function of window/poll alone,
        // never of how long `load` takes on a loaded machine (the wall-clock
        // version polled once and failed under a shared `make check`).
        let calls = std::cell::Cell::new(0);
        let clock = std::cell::Cell::new(std::time::Duration::ZERO);
        let settled = poll_closing_cycle_with(
            "c1",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_millis(5),
            || {
                calls.set(calls.get() + 1);
                Some(cycle("c1", "write_applied"))
            },
            || clock.get(),
            |step| clock.set(clock.get() + step),
        );
        // Loads at 0, 5, 10, 15 and 20 ms; at 20 ms the next poll would pass
        // the window, so it gives up there.
        assert_eq!(calls.get(), 5);
        assert_eq!(clock.get(), std::time::Duration::from_millis(20));
        assert!(!failed_closeout_settled(
            &cycle("c1", "write_applied"),
            settled.as_ref()
        ));
    }

    /// GH #275: the strict closeout commits, then its terminal session check
    /// interrupts on the committed bytes (shadow-backlog guard). The cycle is
    /// `committed`, but a deterministic refusal is never "superseded".
    #[test]
    fn a_committed_closeout_whose_session_check_still_interrupts_is_not_superseded() {
        use agent_doc_session_check_io::SessionCheckStatus;
        let refusal = "[session-check] INTERRUPTED: open backlog item(s) exist only outside live agent:backlog: #952f (line 138)";
        let calls = std::cell::Cell::new(0);
        let verdict = recheck_committed_closeout(
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(1),
            || {
                calls.set(calls.get() + 1);
                Ok(SessionCheckStatus::Interrupted(refusal.to_string()))
            },
        );
        assert_eq!(
            verdict,
            CommittedCloseoutRecheck::StillInterrupted(refusal.to_string())
        );
        assert_eq!(calls.get(), 1, "a deterministic refusal is not waited on");

        let report = still_interrupted_closeout_report("c1", refusal);
        assert!(report.contains("committed cycle `c1`"), "{report}");
        assert!(report.contains(refusal), "{report}");
        assert!(report.contains("not superseded"), "{report}");
        assert!(!report.contains("needs no action"), "{report}");
    }

    #[test]
    fn a_committed_closeout_with_a_clean_session_check_is_superseded() {
        use agent_doc_session_check_io::SessionCheckStatus;
        for status in [
            SessionCheckStatus::Ok("committed".to_string()),
            SessionCheckStatus::SteeringPending("steering".to_string()),
        ] {
            let verdict = recheck_committed_closeout(
                std::time::Duration::from_secs(5),
                std::time::Duration::from_millis(1),
                || Ok(status.clone()),
            );
            assert_eq!(verdict, CommittedCloseoutRecheck::Clean, "{status:?}");
        }
    }

    #[test]
    fn a_self_converging_recheck_is_resampled_until_clean() {
        use agent_doc_session_check_io::SessionCheckStatus;
        let converging = "[session-check] INTERRUPTED: cycle `c1` is `write_applied`; the retained closeout will resume automatically".to_string();
        assert!(agent_doc_session_check_io::is_self_converging_interruption(
            &converging
        ));
        let calls = std::cell::Cell::new(0);
        let verdict = recheck_committed_closeout(
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(1),
            || {
                calls.set(calls.get() + 1);
                Ok(if calls.get() < 3 {
                    SessionCheckStatus::Interrupted(converging.clone())
                } else {
                    SessionCheckStatus::Ok("committed".to_string())
                })
            },
        );
        assert_eq!(verdict, CommittedCloseoutRecheck::Clean);
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn an_unverifiable_recheck_does_not_supersede() {
        let verdict = recheck_committed_closeout(
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(1),
            || Err(anyhow::anyhow!("authority unavailable")),
        );
        assert!(matches!(verdict, CommittedCloseoutRecheck::Unverified(_)));
    }

    #[test]
    fn a_cycle_already_committed_before_the_command_does_not_settle() {
        // A repair `write --commit` on an already-committed cycle that then
        // fails must keep its error: nothing this command did committed.
        assert!(!failed_closeout_settled(
            &cycle("c1", "committed"),
            Some(&cycle("c1", "committed"))
        ));
    }
}
