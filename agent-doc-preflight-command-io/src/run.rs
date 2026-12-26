//! Extracted from `write.rs` (large-module split). See parent module for context.

use super::*;
use agent_doc_diff as diff;
use agent_doc_diff::semantic::semantic_diff_summary;
use agent_doc_frontmatter::frontmatter;
#[cfg(test)]
use agent_doc_preflight_io::checkpoint_baseline_content;
use agent_doc_preflight_io::{
    PendingMaintenanceReport, PreflightResponseContract, QueueState, check_linked_docs,
    enforce_no_dropped_backlog, explicit_backlog_target_requirements, inspect_queue_state,
    inspect_queue_state_from_content_with_skipped, read_and_truncate_claims, read_claims,
    resolve_pipeline_state, run_gate_verify, shadow_open_backlog_admission,
    sweep::{
        current_sweep_budget, current_sweep_owner, load_sweep_cursor,
        log_and_skip_foreign_owned_sweep_if_needed, order_from_cursor, run_bounded_sweep,
        store_sweep_cursor, sweep_deadline_exhausted, sweep_owner_for_doc,
    },
};
use agent_doc_preflight_runtime_io::{
    relocate_out_of_exchange_prompt_before_diff,
    remove_duplicate_answered_exchange_prompt_tail_for_preflight,
    remove_post_exchange_duplicate_prompt_comments_for_preflight,
    resolve_admission_preflight_document, resolve_current_preflight_document,
};
use agent_doc_prompt_contract::{push_unique_prompt_bearing_changes, push_unique_strings};
use agent_doc_queue::no_changes_explanation::{
    NoChangesFacts, NoChangesReadSource, explain_no_changes,
};
use agent_doc_queue::queue_convergence::queue_body_diff_is_non_selected_future_state;
#[cfg(test)]
use agent_doc_queue::queue_convergence::realign_baseline_to_converged_queue;
use agent_doc_run_context_io::AgentDocContextExt;
use agent_doc_state_backbone::DocumentScope;
use agent_doc_state_backbone::preflight::{
    PreflightEffect, PreflightEffectState, PreflightQueueProjection, PreflightReadFacts,
    PreflightReadState, PreflightRelatedDocumentProjection, PreflightTierProjection,
};
use agent_doc_turn::drain_stall::{StallFacts, StallVerdict, classify_stall};
use agent_doc_turn::op_log::OpsLogEvent;
use agent_doc_workflow::session_cycle::{compute_user_intent_prompt_changes, derive_turn_scope};
use anyhow::Context;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// Injects the lazily reactive CRDT model as the diff's `current` source
/// (#preflight-lazily-diff-feed). Lives here (not in `agent-doc-diff-io`)
/// because the diff crate is a leaf beneath the relay crate and cannot depend
/// on the reactive model without a dependency cycle.
struct ReactiveLiveCurrentSource;

fn resolve_preset_runbook(file: &Path, relative: &str) -> anyhow::Result<String> {
    let relative_path = Path::new(relative);
    if relative_path.is_absolute()
        || relative_path.components().any(|part| {
            matches!(
                part,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        anyhow::bail!(
            "macro runbook must be project-relative and may not traverse parents: {relative}"
        );
    }
    if !(relative_path.starts_with("runbooks")
        || relative_path.starts_with(Path::new(".agent-doc/runbooks")))
        || relative_path.extension().and_then(|value| value.to_str()) != Some("md")
    {
        anyhow::bail!(
            "macro runbook must be a Markdown file under runbooks/ or .agent-doc/runbooks/: {relative}"
        );
    }
    let canonical_file = file
        .canonicalize()
        .with_context(|| format!("canonicalize session document {}", file.display()))?;
    let root = agent_doc_project_root_io::project_root_containing(&canonical_file)
        .with_context(|| format!("find project root for {}", canonical_file.display()))?
        .canonicalize()?;
    let runbook = root
        .join(relative_path)
        .canonicalize()
        .with_context(|| format!("resolve macro runbook {relative}"))?;
    if !runbook.starts_with(&root) {
        anyhow::bail!("macro runbook escapes project root through a symlink: {relative}");
    }
    Ok(runbook
        .strip_prefix(&root)
        .unwrap_or(&runbook)
        .to_string_lossy()
        .replace('\\', "/"))
}

fn prompt_preset_expansion(
    file: &Path,
    name: &str,
    body: &str,
    presets: &frontmatter::PromptPresets,
) -> anyhow::Result<agent_doc_preflight_io::PromptPresetExpansion> {
    let (runbook, runbook_load_instruction) = match presets.runbook(name) {
        Some(relative) => {
            let resolved = resolve_preset_runbook(file, relative)?;
            let instruction = format!(
                "Required: load the runbook for macro {name} before acting: `agent-doc runbook show '{}' {name}` (resolved `{resolved}`).",
                file.display()
            );
            (Some(resolved), Some(instruction))
        }
        None => (None, None),
    };
    Ok(agent_doc_preflight_io::PromptPresetExpansion {
        name: name.to_string(),
        body: body.to_string(),
        runbook,
        runbook_load_instruction,
    })
}

impl agent_doc_diff_io::LiveCurrentSource for ReactiveLiveCurrentSource {
    fn live_current(&self, doc: &Path, disk: &str) -> Option<String> {
        // `durable_buffer_state` returns `Some` only when a live editor buffer
        // (CRDT relay / controller model) has diverged from disk. That read is
        // already quiescence-gated by the commit barrier (#preflight-lazily-diff-feed
        // Phase 3): the relay surfaces `CurrentText::Current` only once the
        // canonical replica *covers every live editor's ops*, so the returned
        // text is prompt-complete by construction — not a mid-typing partial.
        // (`delivery_converged` is a downstream-ACK signal, a different
        // direction, and is intentionally NOT gated on: it would reject complete
        // canonical text over a pending fan-out ACK.) Otherwise `None`, so the
        // diff keeps its disk-sourced content.
        agent_doc_document_realtime_io::durable_buffer_state(doc, disk).map(|state| state.content)
    }
}

/// Options controlling a `preflight` invocation.
#[derive(Debug, Clone, Default)]
pub struct PreflightOptions {
    /// Pure inspection probe (`#preflight-probe-side-effect-free`): compute and
    /// emit the same JSON, but do NOT open a `preflight_started` cycle. A
    /// diagnostic preflight is not dispatch/response-bound, so opening a cycle
    /// only leaves open state that later wedges `session-check`.
    pub probe: bool,
    /// Admission transport that invoked preflight. Harness hooks carry explicit
    /// provenance because their subprocess environment need not include the
    /// model harness's ambient detection variables.
    pub invocation: PreflightInvocation,
    /// `#chatprompt` (GH #125): operator prompts the harness hook saw in chat
    /// since the session's last trigger that the document does not record.
    /// The hook hands them in on the request itself because preflight's reads
    /// may be served by the project controller, which has no view of harness
    /// session state. A cycle that carries any is a real turn: the contract
    /// reports them as `chat_prompts` and `user_intent_prompt_changes`, never
    /// as `no_changes`, and the cycle opens so its closeout is a turn.
    pub chat_prompts: Vec<String>,
}

/// Provenance for a preflight invocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PreflightInvocation {
    /// Direct CLI invocation; ambient harness detection remains authoritative.
    #[default]
    Direct,
    /// Claude Code `UserPromptSubmit` hook.
    ClaudeCodeHook,
    /// Codex `UserPromptSubmit` hook.
    CodexHook,
}

#[cfg(test)]
thread_local! {
    static TEST_PANE_AUTHORITY_OBSERVATIONS: std::cell::RefCell<Option<(
        agent_doc_state_backbone::pane_execution_authority::InvocationIdentity,
        agent_doc_state_backbone::pane_execution_authority::OwnerObservation,
    )>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn with_test_pane_authority_observations<T>(
    invocation: agent_doc_state_backbone::pane_execution_authority::InvocationIdentity,
    owner: agent_doc_state_backbone::pane_execution_authority::OwnerObservation,
    run: impl FnOnce() -> T,
) -> T {
    TEST_PANE_AUTHORITY_OBSERVATIONS.with(|observations| {
        let prior = observations.replace(Some((invocation, owner)));
        let result = run();
        observations.replace(prior);
        result
    })
}

fn require_pane_authority_in(
    scope: &DocumentScope,
    file: &Path,
) -> Result<agent_doc_state_backbone::pane_execution_authority::AuthorityVerdict> {
    #[cfg(test)]
    if let Some((invocation, owner)) =
        TEST_PANE_AUTHORITY_OBSERVATIONS.with(|observations| observations.borrow().clone())
    {
        let authority =
            agent_doc_state_backbone::pane_execution_authority::PaneExecutionAuthority::new_in(
                scope,
            );
        authority.observe_operation(
            agent_doc_state_backbone::pane_execution_authority::AuthorityOperation::Mutation,
        );
        authority.observe_invocation(invocation);
        authority.observe_owner(owner);
        let verdict = authority.verdict();
        anyhow::ensure!(verdict.permits(), "test pane authority must admit mutation");
        return Ok(verdict);
    }
    agent_doc_run_io::pane_execution_authority::require_in(scope, file)
}

impl PreflightInvocation {
    fn explicit_harness(self) -> Option<&'static str> {
        match self {
            Self::Direct => None,
            Self::ClaudeCodeHook => Some("claude-code"),
            Self::CodexHook => Some("codex"),
        }
    }
}

/// Whether this pass is the existing harness event for an explicit agent-doc
/// trigger against a live editor-owned document (`#explicitrouteadmission`).
///
/// The hook invocation is already the typed event emitted by `Run Agent Doc`;
/// the preflight document resolve above reads the controller-owned CRDT cut.
/// Feeding that event directly into turn admission avoids inventing a second
/// receipt store or polling loop. Direct/background preflight remains false.
fn explicit_live_editor_route_pending(file: &Path, invocation: PreflightInvocation) -> bool {
    invocation.explicit_harness().is_some()
        && agent_doc_session_check_io::live_editor_authority(file)
}

pub(crate) fn response_contract_for_content(content: &str) -> Option<PreflightResponseContract> {
    frontmatter::parse(content)
        .ok()
        .filter(|(fm, _)| fm.resolve_mode().is_template())
        .map(|_| PreflightResponseContract::strict_template())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActivePromptMarkerProjection {
    Unchanged,
    Applied { delivery_converged: bool },
    SkippedDetached,
    SkippedError(String),
}

/// Publish the cosmetic active-prompt marker without entering the durable
/// serialized-write pipeline. A delayed editor ACK must not turn a transient UI
/// hint into a closeout-blocking document-write intent.
fn project_active_prompt_marker_with(
    authoritative: &str,
    marked: &str,
    project: impl FnOnce(&str, &str) -> Result<Option<bool>>,
) -> ActivePromptMarkerProjection {
    if authoritative == marked {
        return ActivePromptMarkerProjection::Unchanged;
    }
    match project(authoritative, marked) {
        Ok(Some(delivery_converged)) => {
            ActivePromptMarkerProjection::Applied { delivery_converged }
        }
        Ok(None) => ActivePromptMarkerProjection::SkippedDetached,
        Err(err) => ActivePromptMarkerProjection::SkippedError(err.to_string()),
    }
}

/// Record every admission verdict so a refusal can be compared against the
/// `session-check` verdict for the same document (`#admissionsteeringagree`;
/// GH #118 could not be reconstructed from the ops log because neither the
/// steering observation nor the verdict was recorded).
fn log_turn_admission(
    file: &Path,
    stage: &str,
    verdict: &agent_doc_session_check_io::TurnAdmissionVerdict,
) {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "preflight_turn_admission file={} stage={} admission={} steering_pending={} explicit_route={}",
            file.display(),
            stage,
            verdict.admission.as_str(),
            verdict.steering.is_some(),
            verdict.explicit_route,
        ),
    );
}

fn closeout_cycle_is_open(file: &Path) -> Result<bool> {
    let projection = agent_doc_cycle_state_io::load_closeout_projection(file)?;
    if let Some(state) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? {
        if let Some(projection) = projection.as_ref()
            && !projection.matches_cycle(&state.cycle_id)
            && projection.phase_is_open().unwrap_or(false)
        {
            return Ok(true);
        }
        return Ok(state.is_open());
    }
    Ok(projection
        .and_then(|projection| projection.phase_is_open())
        .unwrap_or(false))
}

/// Run preflight with default (dispatch/response-bound) options.
pub fn run(file: &Path) -> Result<()> {
    run_with_options(file, PreflightOptions::default())
}

/// Rebase an editor-only queue convergence onto the admitted baseline.
///
/// Queue maintenance checkpoints its full authoritative content. In a detached
/// session it also writes that exact content to disk, so replacing the fresh
/// checkpoint with a projection built from an older baseline would discard
/// unrelated maintenance performed earlier in the same preflight (for example
/// todo-id backfill). A live editor listener is the exceptional case: the
/// converged snapshot advances while disk remains behind, and only that mismatch
/// needs the queue-only baseline realignment. `maintenance_baseline` is the safe
/// checkpoint captured immediately before queue maintenance.
#[cfg(test)]
fn maybe_realign_baseline_to_editor_queue_convergence(
    file: &Path,
    maintenance_baseline: &str,
) -> bool {
    let Ok(Some(converged_snapshot)) = agent_doc_snapshot_io::load_document_baseline(file) else {
        return false;
    };
    let Ok(disk_content) = std::fs::read_to_string(file) else {
        return false;
    };
    if disk_content == converged_snapshot {
        return false;
    }
    let Some(realigned) =
        realign_baseline_to_converged_queue(maintenance_baseline, &converged_snapshot)
    else {
        return false;
    };
    checkpoint_baseline_content(file, &realigned);
    true
}

fn maybe_record_preflight_terminal_closeout_proof(file: &Path, did_commit: bool) {
    if let Err(err) = record_preflight_terminal_closeout_proof(file, did_commit) {
        eprintln!("[preflight] terminal proof warning: {err}");
    }
}

fn record_preflight_terminal_closeout_proof(file: &Path, did_commit: bool) -> Result<()> {
    let agent_doc_session_check_io::SessionCheckStatus::Ok(_) =
        agent_doc_ops_log_io::with_ops_log_suppressed(|| {
            agent_doc_session_check_io::inspect_read_only(
                file,
                &agent_doc_closeout_runtime_io::session_check_effects(),
            )
        })?
    else {
        return Ok(());
    };
    maybe_pause_terminal_proof_after_inspection()?;
    let apply_guard = crate::acquire_preflight_apply_guard(file)?;
    agent_doc_controller_io::project_controller::persist_session_actor_closeout(file).and_then(
        |_| {
            agent_doc_closeout_runtime_io::record_terminal_closeout_proof_under_apply_guard(
                file,
                did_commit,
                agent_doc_flow_io::closeout::CompleteRequiredCloseoutOptions::default(),
                &apply_guard,
            )
        },
    )
}

fn maybe_pause_terminal_proof_after_inspection() -> Result<()> {
    let Ok(marker) = std::env::var("AGENT_DOC_TEST_TERMINAL_PROOF_AFTER_INSPECTION_MARKER") else {
        return Ok(());
    };
    let release = std::env::var("AGENT_DOC_TEST_TERMINAL_PROOF_AFTER_INSPECTION_RELEASE")
        .context("terminal proof test barrier requires a release path")?;
    std::fs::write(marker, b"ready")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !Path::new(&release).exists() {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "timed out waiting for terminal proof inspection barrier release"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}

pub fn run_with_options(file: &Path, options: PreflightOptions) -> Result<()> {
    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    run_with_options_to_writer(file, options, &mut stdout)
}

/// Run preflight while directing its single JSON result to `output`.
///
/// Hook adapters use this boundary to wrap the preflight contract in their
/// harness-specific JSON envelope without ever writing a partial or second JSON
/// document to process stdout. The ordinary CLI path above still writes the
/// exact same preflight JSON directly to stdout.
pub fn run_with_options_to_writer(
    file: &Path,
    options: PreflightOptions,
    writer: &mut dyn Write,
) -> Result<()> {
    // `#preflightdeadline`: one turn-scoped current-document projection pass
    // for the whole preflight run. Preflight reaches the session-check guard
    // suite, commit, and closeout through many entry points; each opened (and
    // dropped) its own pass, so the same unchanged document was re-resolved
    // once per entry point — ops.log showed `session-check:*` guards reached
    // from preflight resolving with `pass=uninstalled`. Nested passes reuse
    // this graph, which is keyed by the live CRDT revision (or the detached
    // disk hash), so an operator or agent edit mid-run still invalidates it.
    let state_db_io_before = agent_doc_sqlite::state_store::state_db_io_counters();
    let probe = options.probe;
    let retry_options = options.clone();
    let mut opened_cycle_id = None;
    let retry_skipped_queue_head_ids = HashSet::new();
    let result = agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
        run_with_options_to_writer_in_pass(
            file,
            options,
            writer,
            &mut opened_cycle_id,
            &retry_skipped_queue_head_ids,
        )
    });
    let reconciled_queue_head_ids = result
        .as_ref()
        .err()
        .and_then(agent_doc_queue_io::address_effect::reconciled_effect_queue_head_ids)
        .unwrap_or_default()
        .into_iter()
        .collect::<HashSet<_>>();
    let (result, refused_cycle_released) =
        close_cycle_after_refused_admission(file, opened_cycle_id.as_deref(), result);
    let result = if !reconciled_queue_head_ids.is_empty() && refused_cycle_released {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "preflight_address_effect_reconciled_retry file={} attempts=1 skipped_ids={} duplicate_execution=false",
                file.display(),
                reconciled_queue_head_ids.len(),
            ),
        );
        let mut retry_cycle_id = None;
        let retry = agent_doc_document_realtime_io::with_current_document_projection_pass(|| {
            run_with_options_to_writer_in_pass(
                file,
                retry_options,
                writer,
                &mut retry_cycle_id,
                &reconciled_queue_head_ids,
            )
        });
        close_cycle_after_refused_admission(file, retry_cycle_id.as_deref(), retry).0
    } else {
        result
    };
    if !probe {
        log_admission_state_db_io(file, state_db_io_before, result.is_ok());
    }
    result
}

fn close_cycle_after_refused_admission(
    file: &Path,
    opened_cycle_id: Option<&str>,
    result: Result<()>,
) -> (Result<()>, bool) {
    if let Some(cycle_id) = opened_cycle_id {
        // `#admissionrefusalclose`: once preflight opens its cycle, any later
        // error means no prompt contract reached the harness and therefore no
        // model response can legitimately target that newly-opened cycle. Do
        // not leave it looking like a live model turn for the generic
        // supervisor to protect forever. The repair is exact-cycle and
        // turn-fenced; a capture, phase advance, rebind, or replacement cycle
        // wins and leaves the original error untouched.
        match result {
            Ok(()) => (Ok(()), false),
            Err(error) => match cancel_cycle_opened_by_refused_admission(file, cycle_id) {
                Ok(agent_doc_turn::repair::CancelOutcome::Abandoned) => {
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "preflight_admission_refusal_cycle_closed file={} cycle_id={cycle_id}",
                            file.display()
                        ),
                    );
                    (Err(error), true)
                }
                Ok(agent_doc_turn::repair::CancelOutcome::NoOpenCycle) => (Err(error), true),
                Ok(agent_doc_turn::repair::CancelOutcome::Protected) => (Err(error), false),
                Err(cleanup_error) => (
                    Err(error.context(format!(
                        "preflight admission opened cycle `{cycle_id}`, and automatic exact-cycle cleanup failed: {cleanup_error:#}"
                    ))),
                    false,
                ),
            },
        }
    } else {
        (result, false)
    }
}

fn cancel_cycle_opened_by_refused_admission(
    file: &Path,
    cycle_id: &str,
) -> Result<agent_doc_turn::repair::CancelOutcome> {
    let apply_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let effects = agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &apply_guard)?;
    agent_doc_repair_io::cancel_preflight_cycle_after_admission_refusal(&effects, file, cycle_id)
}

/// `#admissionleasechurn`: record how many state.db round trips this
/// admission made, so a slow-disk SLA miss can be read against its IO count
/// (`#releasegateflake` found admission wall time tracks fsync latency) and a
/// regression in lease churn shows up as a number instead of a timing flake.
fn log_admission_state_db_io(
    file: &Path,
    before: agent_doc_sqlite::state_store::StateDbIoCounters,
    admitted: bool,
) {
    let io = agent_doc_sqlite::state_store::state_db_io_counters().since(before);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "preflight_admission_state_db_io file={} admitted={admitted} writable_opens={} lease_writes={}",
            file.display(),
            io.writable_opens,
            io.lease_writes,
        ),
    );
}

/// Hold `state.db` open for the rest of this admission so the many
/// short-lived connections it opens and closes never pay SQLite's
/// last-connection checkpoint (`#admissionleasechurn`). Best effort: a failure
/// only forgoes the optimization.
fn defer_admission_state_db_close_checkpoints(
    file: &Path,
) -> Option<agent_doc_sqlite::state_store::StateDbCloseCheckpointDeferral> {
    let project_root = agent_doc_fs::find_project_root_canonical(file)?;
    match agent_doc_sqlite::state_store::defer_state_db_close_checkpoints(&project_root) {
        Ok(Some(deferral)) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "preflight_state_db_close_checkpoints_deferred file={}",
                    file.display()
                ),
            );
            Some(deferral)
        }
        Ok(None) => None,
        Err(error) => {
            eprintln!(
                "[preflight] warning: state.db close checkpoints not deferred for {}: {error:#}",
                file.display()
            );
            None
        }
    }
}

fn run_with_options_to_writer_in_pass(
    file: &Path,
    options: PreflightOptions,
    writer: &mut dyn Write,
    opened_cycle_id: &mut Option<String>,
    retry_skipped_queue_head_ids: &HashSet<String>,
) -> Result<()> {
    if !file.exists() {
        anyhow::bail!("file not found: {}", file.display());
    }
    crate::progress::enter("pane_authority")?;
    // `#preflightreactive`: establish one document graph before any operation
    // that can recycle a process, start a controller, repair a projection, or
    // mutate cycle state. A rejected invocation must have no side effects.
    let preflight_scope = DocumentScope::new();
    let preflight_reads = PreflightReadState::new_in(&preflight_scope);
    let preflight_effects = PreflightEffectState::new_in(&preflight_scope);
    let pane_authority = if options.probe {
        agent_doc_run_io::pane_execution_authority::verdict_in(
            &preflight_scope,
            file,
            agent_doc_state_backbone::pane_execution_authority::AuthorityOperation::ReadOnly,
        )?
    } else {
        require_pane_authority_in(&preflight_scope, file)?
    };
    // Admitted (or about to report a rejection) with state.db already
    // initialized by the authority read. Held until this function returns.
    let _state_db_close_checkpoint_deferral = if options.probe {
        None
    } else {
        defer_admission_state_db_close_checkpoints(file)
    };
    preflight_effects.observe_execution_authority_admitted(pane_authority.permits());
    preflight_effects.observe_authority_current(true);

    crate::progress::enter("supervisor_recycle_check")?;
    // Schedule a known-stale supervisor before any document resolution or
    // integrity gate can abort this stage. The request is idempotent and is
    // honored only at the supervisor's safe idle boundary.
    let _ = agent_doc_controller_io::project_controller::recycle_stale_supervisor_for_turn_stage(
        file,
        "preflight_entry",
    );

    crate::progress::enter("initial_controller_ensure")?;
    // A normal preflight already requires the project controller for its
    // derived-read projection below. Establish that actor boundary before the
    // first current-document read as well: immediately after `admin recycle`,
    // Lazily can still prove an editor endpoint is attached while the old
    // controller socket is gone. Reading through the existing-controller-only
    // path in that window spends the replica retry budget against ENOENT and
    // fails closed before the later controller ensure can run.
    //
    // Probes remain actorless, and unit tests continue to use their in-process
    // projection just as they do at the later derived-read boundary.
    let controller_projection_enabled = !options.probe && !cfg!(test);
    if controller_projection_enabled {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "preflight_initial_controller_ensure_start file={} source=initial reason=current_document_actor_boundary",
                file.display(),
            ),
        );
        agent_doc_controller_io::project_controller::ensure_controller_running_for_file(file)
            .context("preflight initial current-document controller ensure")?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "preflight_initial_controller_ensure_ready file={} source=initial",
                file.display(),
            ),
        );
    }

    crate::progress::enter("resolve_initial_document")?;
    let rc = agent_doc_run_context_io::cycle_context(file.to_path_buf());
    // #rtwwire (rung 3): classify against the realtime document model. When an
    // editor is active, the CRDT relay is the authority and disk is not read as
    // a substitute; with no editor attached, disk is the fallback replica.
    //
    // GH #272 (`#runtypingadmit`): a `Run Agent Doc` pressed while the editor's
    // replica is briefly unavailable (a rebuild in flight after a controller
    // recycle, a plugin re-registration racing the operator's keystrokes) is
    // held for that replica instead of refused outright. The hold observes
    // only; the content still comes from the editor tier once it answers.
    // Probes stay read-only and never wait.
    let (mut content, admission_replica_hold) = if options.probe {
        (resolve_current_preflight_document(file, "initial")?, None)
    } else {
        let admitted = resolve_admission_preflight_document(file, "initial")?;
        (admitted.content, admitted.replica_hold)
    };
    if !options.probe {
        repair_trailing_component_markers_before_admission(file, &mut content)?;
    }
    // A retained response replay may transiently duplicate only response cells
    // and/or protocol boundary markers. Normalize that evidence-backed shape
    // through Lazily before the generic integrity gate; otherwise the gate
    // blocks the recovery that can safely collapse it.
    if let Some(candidate) =
        agent_doc_document_realtime_io::prepare_recoverable_response_replay_recovery_for_file(
            file,
            &content,
            "preflight_response_replay_dedup",
        )?
    {
        let normalized = candidate.content.clone();
        let disk = agent_doc_document_realtime_io::resolve_disk_current_document_content(
            file,
            "preflight_response_replay_dedup_trusted_disk",
        )?;
        let exact_doubled_disk_projection = normalized == disk
            && !disk.is_empty()
            && content.len() == disk.len() * 2
            && content
                .strip_prefix(&disk)
                .is_some_and(|suffix| suffix == disk);
        if exact_doubled_disk_projection {
            agent_doc_document_realtime_io::retire_redundant_doubled_document_write_intents(
                file,
                &content,
                &disk,
                "preflight_response_replay_dedup",
            )?;
        }
        let retained = retain_preflight_controller_projection(
            file,
            &normalized,
            &content,
            "preflight_response_replay_dedup",
        )?;
        content = resolve_current_preflight_document(file, "after_response_replay_dedup")?;
        let settlement =
            agent_doc_document_realtime_io::classify_response_replay_repair_settlement_for_file(
                file,
                &normalized,
                &content,
                "preflight_response_replay_settlement",
            )?;
        anyhow::ensure!(
            matches!(
                settlement,
                agent_doc_document_realtime::write_policy::SemanticRepairSettlement::ExactTarget
                    | agent_doc_document_realtime::write_policy::SemanticRepairSettlement::AdvancedCanonicalAuthority
            ),
            "response-replay semantic recovery remains pending in live authority (target_hash={}, observed_hash={})",
            agent_doc_hash::content_hash(&normalized),
            agent_doc_hash::content_hash(&content),
        );
        if settlement
            == agent_doc_document_realtime::write_policy::SemanticRepairSettlement::AdvancedCanonicalAuthority
        {
            agent_doc_document_realtime_io::reconcile_deferred_write_to_canonical_cut_if_needed(
                file,
                &content,
                "preflight_response_replay_advanced_authority",
            )?;
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "preflight_response_replay_duplication_self_healed file={} content_hash={} settlement={settlement:?} projection_retained={retained}",
                file.display(),
                agent_doc_hash::content_hash(&content),
            ),
        );
        agent_doc_document_realtime_io::report_applied_response_replay_recovery(file, &candidate);
    }
    // A retired retained intent can still have one already-queued editor effect.
    // If that effect concatenates two complete committed projections, there is no
    // pending intent left for the file-aware recovery above to use. HEAD is still
    // an exact safe proof, so restore it before singleton-component validation.
    if let Some(head) = rc.head_content()
        && agent_doc_turn::response_replay::classify_late_ipc_response_overapplication(
            &content, &head,
        )
        .is_some()
    {
        retain_preflight_controller_projection(
            file,
            &head,
            &content,
            "preflight_committed_overapplication_repair",
        )?;
        content =
            resolve_current_preflight_document(file, "after_committed_overapplication_repair")?;
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &head,
            agent_doc_ops_log_io::log_op,
        )?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "preflight_committed_overapplication_self_healed file={} content_hash={}",
                file.display(),
                agent_doc_hash::content_hash(&content),
            ),
        );
    }
    crate::progress::enter("integrity_validation")?;
    // Remaining structural errors must fail before queue/backlog maintenance.
    agent_doc_lint_io::validate_integrity_on_content_with_logger(
        file,
        &content,
        agent_doc_ops_log_io::log_op,
    )?;
    // A status sync marker is a persistent operator instruction, not ordinary
    // status prose. Validate it before opening or mutating the response cycle so
    // unknown modes and malformed/duplicate managed blocks fail closed.
    // Preflight stays fail-closed (it never normalizes structure into a new
    // baseline), but a nested/duplicated managed block has a binary-owned
    // repair, so the refusal names it instead of leaving a hand edit.
    crate::progress::enter("integrity_status_sync")?;
    let status_sync = match agent_doc_document::status_projection::status_sync_directive(&content) {
        Ok(directive) => directive,
        Err(err)
            if matches!(
                agent_doc_document::status_projection::normalize_status_sync_content(&content),
                Ok(Some(_))
            ) =>
        {
            return Err(anyhow::anyhow!(
                "invalid agent:status sync contract: {err:#}\n\
                 Recovery [status_sync_structure]: agent-doc status repair {} \
                 (folds the managed status:sync blocks into one, keeping the latest sync \
                 payload; editor-aware, safe while the document is open)",
                file.display()
            ));
        }
        Err(err) => return Err(err.context("invalid agent:status sync contract")),
    };
    // `#statussyncrevert`: an editor change (an IDE undo, a hand edit) that
    // moved the managed block off its latest synced value is reported so this
    // cycle re-syncs it; the operator's change to derived state does not stick.
    let status_sync_revert = status_sync.as_ref().and_then(|_| {
        let synced = agent_doc_snapshot_io::load_status_sync_synced_payload(file)
            .ok()
            .flatten();
        agent_doc_document::status_projection::status_sync_revert(&content, synced.as_deref())
    });
    if let Some(revert) = &status_sync_revert
        && !options.probe
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "status_sync_operator_revert_detected file={} source=preflight document_payload_hash={} synced_payload_hash={} action=demand_resync (#statussyncrevert)",
                file.display(),
                revert.document_payload_hash,
                revert.synced_payload_hash,
            ),
        );
    }
    // An `agent:place` contract is fail-closed before recovery or queue
    // maintenance can rewrite the document. A malformed `place:out` names
    // `place repair`; a bad id or mode does not.
    crate::progress::enter("integrity_places_and_shadow_audit")?;
    if let Err(fault) = assess_document_places(file, &content) {
        return Err(place_fault(file, fault));
    }
    // Phase 1 lossless-tree shadow projection (#lzlosstree): build the lossless
    // tree from the authoritative current text, render it, and log whether it
    // round-trips. Pure and non-blocking — the flat CRDT stays the authority and
    // this never influences any closeout decision. A `match=false` line is the
    // signal to investigate the adapter before later phases can trust the tree.
    // `#q-e9483473162d`: rendering the whole tree is a second full pass over the
    // document, so production admission leaves it to the detached reconcile,
    // which audits the admitted cut.
    if !options.probe && !DEFER_ADMISSION_RECONCILE {
        agent_doc_ops_log_io::log_op(
            file,
            &agent_doc_markdown_lossless::shadow_audit_ops_log_line(&content, "preflight_initial"),
        );
    }
    crate::progress::enter("integrity_frontmatter_and_warnings")?;
    let (initial_frontmatter, _) = agent_doc_frontmatter_io::session::parse_for_file_with_context(
        &content,
        file,
        &rc.ssh_context(),
    )?;
    let active_harness = rc.harness();
    let mut warnings = Vec::new();
    for warning in agent_doc_preflight_io::warnings::initial_warnings(
        file,
        initial_frontmatter.agent.as_deref(),
        &active_harness,
        initial_frontmatter.codex_network_access.is_some(),
    ) {
        eprintln!("[preflight] warning: {}", warning.message);
        warnings.push(warning);
    }
    if let Some(report) = &admission_replica_hold {
        let warning = PreflightWarning {
            code: "admitted_after_replica_hold".to_string(),
            message: format!(
                "Run Agent Doc arrived while this document's editor replica was unavailable;                  preflight held admission {}ms until it answered ({}) and read the editor's                  current text. The operator may still have been editing the prompt: later                  edits reach this turn as mid-turn steering snapshots under the typing gate,                  so treat a prompt that looks unfinished as still in progress (GH #272).",
                report.waited.as_millis(),
                report.final_state,
            ),
            document_agent: None,
            active_harness: None,
        };
        eprintln!("[preflight] warning: {}", warning.message);
        warnings.push(warning);
    }

    crate::progress::enter("auto_gc")?;
    // Step 0a: Auto-GC (at most once per day, tracked in state.db).
    if !options.probe {
        agent_doc_preflight_io::gc::run_preflight_auto_gc(file);
    }

    crate::progress::enter("pre_mutation_debounce")?;
    // Pre-mutation debounce: recovery, pending maintenance, commit, and
    // duplicate-residue cleanup all mutate authoritative or recovery state.
    // Do not let those paths race an editor buffer that is still publishing a
    // prompt.
    if !options.probe {
        agent_doc_preflight_io::debounce::wait_for_lazily_current_before_mutation(file)?;
        if agent_doc_document_realtime::write_policy::coalesce_exact_document_replay(&content)
            .is_some()
        {
            let (settled_content, replay_copies) =
                converge_exact_document_replay_before_preflight(file)?;
            content = settled_content;
            if let Some(copies) = replay_copies {
                warnings.push(PreflightWarning {
                        code: "exact_document_replay_coalesced".to_string(),
                        message: format!(
                            "coalesced {copies} whole-document replay projections through the CRDT authority before preflight while retaining monotonic live additions"
                        ),
                    document_agent: None,
                    active_harness: None,
                });
            }
        }
    }
    // Re-read after the document settles. Writing `place:out` is not a prompt;
    // an unanswered prompt, a prompt edit, or a sync revert still opens a turn
    // when the stripped diff is empty. Probe does not record seeds.
    let place_assessment = match assess_document_places(file, &content) {
        Ok(assessment) => assessment,
        Err(fault) => return Err(place_fault(file, fault)),
    };
    if !options.probe {
        remember_place_seeds(file, &place_assessment);
    }
    let pre_mutation_unresolved_exchange_prompt =
        agent_doc_turn::exchange_tail::unresolved_exchange_prompt_in_content(&content);
    // Observe owner-turn liveness before repair can close the prior cycle. This
    // is a derived input to later affectedness classification; using the
    // post-repair lifecycle would forget that a sibling queue edit arrived
    // during an already-open owner turn.
    let entry_cycle_was_open = closeout_cycle_is_open(file).unwrap_or(false);
    // `#preflightinbinary`: recovery must not destroy the very cycle that a
    // same-owner recursive preflight is designed to reuse. The actor record is
    // transport authority, so pane + harness must both match this process.
    // The cycle-state layer additionally requires a fresh PreflightStarted
    // phase with no captured response before it honors this mode.
    let authoritative_actor_owns_current_pane = match options.invocation.explicit_harness() {
        Some(harness) => {
            agent_doc_run_io::authoritative_actor_owns_current_pane_for_harness(file, harness)
        }
        None => agent_doc_run_io::authoritative_actor_owns_current_pane(file),
    }
    .unwrap_or(false);
    let preserve_fresh_owned_pane_reentry =
        !options.probe && entry_cycle_was_open && authoritative_actor_owns_current_pane;

    crate::progress::enter("repair")?;
    // Repair is the first signal-gated effect. Everything through pending
    // maintenance belongs to this effect boundary; commit cannot start until
    // this boundary is settled.
    preflight_effects
        .require(PreflightEffect::Repair)
        .context("preflight repair effect gate")?;
    // Interrupted-cycle guard (#cyc1). Use exact persisted cycle state instead
    // of inferring solely from `ops.log`.
    // `#q-1d2a127f32aa`: the controller's per-revision verdict answers the
    // common case (the prior cycle closed cleanly) with one memory read
    // instead of the recovery's projection reads.
    let repair_served_by_cache = !options.probe
        && crate::revision_cache::repair_served_by_cache(
            file,
            crate::revision_cache::fetch_verdicts(file, "repair").as_ref(),
        );
    let (recovered_prior, committed_prior) = if options.probe || repair_served_by_cache {
        (false, false)
    } else {
        enforce_cycle_completion(file, preserve_fresh_owned_pane_reentry)?
    };

    let response_contract = response_contract_for_content(&content);
    if response_contract.is_some() {
        eprintln!(
            "[preflight] response contract: strict template; persist with `agent-doc finalize --template <FILE>` (or `write --template --commit`) and wrap stdin in matching `<!-- patch:exchange -->` / `<!-- /patch:exchange -->` markers, followed by a required non-blank `<!-- patch:recap -->` / `<!-- /patch:recap -->` block (format: runbooks/recap.md). A missing or blank recap is refused before capture, and so is a recap bullet that counts queue rows (`4 decisions`, `3 blocked`) without naming each row's `[#…]` id. Binary-owned replay of an already captured response stays exempt. Format nits stay advisory."
        );
    }

    crate::progress::enter("layout_health")?;
    // Step 0: Check tmux layout health.
    eprintln!("[preflight] step 0: layout check");
    let mut layout_issues = check_layout();
    for issue in &layout_issues {
        eprintln!("[preflight] layout issue: {}", issue);
    }

    // Step 0b (#a014): Session drift auto-resync — when drift is detected on
    // consecutive preflights, auto-run `resync --fix` to clean the registry.
    // State lives in the project `state.db` so we only auto-fix after
    // the second consecutive detection (one false positive is tolerated).
    if !options.probe {
        maybe_auto_resync_on_drift(file, &layout_issues);
    }

    // Step 0c: Auto-repair base-index compliance — when window index 0 is
    // missing, run repair_layout immediately so this preflight reports the
    // post-repair layout state.
    if !options.probe && maybe_auto_repair_base_index(file, &layout_issues) {
        layout_issues = check_layout();
        if layout_issues.is_empty() {
            eprintln!("[preflight] layout repair cleared base-index issues");
        } else {
            for issue in &layout_issues {
                eprintln!("[preflight] layout issue after repair: {}", issue);
            }
        }
    }

    crate::progress::enter("closeout_drift_check")?;
    // Step 0d: Fail closed on out-of-band closeout drift before transcript
    // repair can normalize a dirty response body into prompt-looking lines.
    // Open cycles still go through repair first so interrupted write/commit
    // boundaries can recover normally. A proven route/queue snapshot commit
    // boundary is safe recovery and must run before the fresh-prompt exemption;
    // the live prompt belongs to the next cycle, while the queued dispatch
    // snapshot belongs to the prior boundary.
    if !options.probe {
        agent_doc_preflight_runtime_io::recover_route_queue_snapshot_commit_boundary(file, &rc)?;
    }
    let open_cycle = closeout_cycle_is_open(file)?;
    // `#admissionsteeringagree` (GH #118): admission is the same predicate
    // `session-check` answers its committed-cycle verdict with. A fresh operator
    // prompt after a closed cycle is the next turn's input: admit, and let this
    // turn's commit carry any closeout drift, instead of refusing and naming a
    // recovery that would fold the prompt into the baseline.
    let entry_admission = if options.probe {
        None
    } else {
        let explicit_route =
            !open_cycle && explicit_live_editor_route_pending(file, options.invocation);
        let verdict = agent_doc_session_check_io::turn_admission_with_explicit_route(
            file,
            open_cycle,
            explicit_route,
        )?;
        log_turn_admission(file, "closeout_drift_check", &verdict);
        Some(verdict)
    };
    if entry_admission
        .as_ref()
        .is_some_and(agent_doc_session_check_io::TurnAdmissionVerdict::requires_clean_closeout)
    {
        let apply_guard = crate::acquire_preflight_apply_guard(file)?;
        let session_effects =
            agent_doc_closeout_runtime_io::session_check_effects_under_apply_guard(
                file,
                &apply_guard,
            )?;
        agent_doc_preflight_runtime_io::enforce_no_uncommitted_closeout_drift(
            file,
            &rc,
            &session_effects,
        )?;
    }

    crate::progress::enter("recover_orphaned_pending")?;
    // Step 1: Recover orphaned pending responses.
    eprintln!("[preflight] step 1: repair");
    // #queue-active-deprecated-line-stuck: drop a legacy `queue_active:` line that
    // is stuck in the document because the diff layer classifies it as managed
    // state (so its removal never reads as a diff and is never committed) and the
    // byte-precise hot path never re-serializes frontmatter through `write()`
    // (which would drop it). Strip it directly on disk + snapshot, but ONLY when
    // the canonical `queue:` control is present so no queue state is lost. Idempotent.
    if !options.probe {
        let migrated = frontmatter::strip_deprecated_queue_active_line(&content);
        if migrated != content {
            match agent_doc_document_realtime_io::atomic_write_through_authority(file, &migrated) {
                Ok(()) => {
                    // `#admissionsteeringagree`: strip the line from the EXISTING
                    // baseline, never re-baseline from the visible document — that
                    // would fold any unanswered operator prompt into history and
                    // make the next diff (and admission) miss it.
                    let stripped_baseline = agent_doc_snapshot_io::load_document_baseline(file)
                        .map(|baseline| {
                            baseline.map(|baseline| {
                                frontmatter::strip_deprecated_queue_active_line(&baseline)
                            })
                        });
                    if let Err(err) = stripped_baseline.and_then(|baseline| match baseline {
                        Some(baseline) => agent_doc_snapshot_io::checkpoint_document_baseline(
                            file,
                            &baseline,
                            agent_doc_ops_log_io::log_op,
                        ),
                        None => Ok(()),
                    }) {
                        eprintln!(
                            "[preflight] warning: dropped deprecated queue_active line but failed to update snapshot for {}: {err}",
                            file.display()
                        );
                    }
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "deprecated_queue_active_line_dropped file={}",
                            file.display()
                        ),
                    );
                    eprintln!(
                        "[preflight] dropped deprecated `queue_active:` line (canonical `queue:` retained) for {}",
                        file.display()
                    );
                }
                Err(err) => {
                    eprintln!(
                        "[preflight] warning: failed to drop deprecated queue_active line for {}: {err}",
                        file.display()
                    );
                }
            }
        }
    }
    crate::progress::enter("stuck_cycle_detection")?;
    // Detect the stuck-captured-cycle wedge: cycle_state advanced to Committed
    // while the active capture body never landed in HEAD. Emit as a non-blocking
    // warning so the harness can take a recovery path (e.g. force write --commit)
    // instead of silently retrying the same finalize.
    // See tasks/agent-doc/plan-stuck-cycle-causes-duplicated-uncommitted-response.md.
    // #stuck-capture-compact-false-positive: first durably settle any
    // committed-cycle capture whose response is absent from HEAD only because
    // `compact` archived it. This converts the per-pass archive-suppression into
    // a one-time terminal `Discarded`, so a later archive GC cannot resurface the
    // false-positive stuck warning. After this, `stuck_captured_cycle` sees a
    // discarded capture and returns None for the same case.
    // `#q-8383c546c6ca`: one read of the cycle state, closeout projection and
    // committed document serves both the settle and the detection.
    // `#q-1d2a127f32aa`: a quiet verdict the controller recorded for the
    // current closeout revision and HEAD means the sweep has nothing to do.
    let stuck_sweep = if crate::revision_cache::stuck_served_by_cache(
        file,
        crate::revision_cache::fetch_verdicts(file, "stuck_cycle_detection").as_ref(),
    ) {
        agent_doc_flow_io::closeout::StuckCaptureSweep {
            reconciled: Ok(false),
            stuck: None,
        }
    } else {
        agent_doc_flow_io::closeout::settle_compacted_capture_and_detect_stuck(file, !options.probe)
    };
    match stuck_sweep.reconciled {
        Ok(true) => {
            eprintln!(
                "[preflight] reconciled compacted committed capture for {}",
                file.display()
            );
        }
        Ok(false) => {}
        Err(err) => {
            eprintln!(
                "[preflight] warning: failed to reconcile compacted committed capture or detect a stuck captured cycle for {}: {err}",
                file.display()
            );
        }
    }
    if let Some(info) = stuck_sweep.stuck {
        warnings.push(PreflightWarning {
            code: "stuck_captured_cycle".to_string(),
            message: format!(
                "Cycle {} reached state `committed` but the captured response body ({} bytes, capture {}, state `{}`) is not present in HEAD for {}. Recover via `agent-doc write --commit {}` once the visible response body is final.",
                info.cycle_id,
                info.response_body_len,
                info.capture_id,
                info.capture_state,
                file.display(),
                file.display()
            ),
            document_agent: None,
            active_harness: None,
        });
    }
    let mut recovered = recovered_prior
        || if options.probe {
            false
        } else {
            let apply_guard =
                match agent_doc_queue_io::queue_edit_owner::QueueEditGuard::try_acquire(file)? {
                    Some(guard) => Some(guard),
                    None if !crate::preflight_repair_may_mutate(file)? => None,
                    None => Some(crate::acquire_preflight_apply_guard(file)?),
                };
            match apply_guard {
                None => false,
                Some(apply_guard) => {
                    let repair_effects =
                        agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(
                            file,
                            &apply_guard,
                        )?;
                    match agent_doc_repair_io::run(
                        agent_doc_repair_runtime_io::repair_coordinator_effects(
                            &repair_effects,
                            &agent_doc_write_runtime_io::REPAIR_REPLAY_WRITE_EFFECTS,
                        ),
                        file,
                    ) {
                        Ok(outcome) => outcome.repaired(),
                        // A failed response recovery is never advisory. Continuing into the
                        // generic commit stage can commit the stale pre-response projection
                        // that caused the recovery attempt, permanently rolling back an
                        // already-committed answer. Abort before any commit or queue mutation.
                        Err(e) => {
                            return Err(e.context("preflight response recovery failed closed"));
                        }
                    }
                }
            }
        };

    crate::progress::enter("ensure_initialized")?;
    // Step 1b: Ensure document is initialized (snapshot + git baseline).
    // If no snapshot exists, creates one and commits the file.
    if !options.probe
        && let Err(e) = agent_doc_workflow_io::document_init::ensure_initialized(
            file,
            agent_doc_document_realtime_io::session_identity::ensure_session_uuid_for_formatted_document,
            agent_doc_commit_io::commit,
            agent_doc_ops_log_io::log_op,
        )
    {
        eprintln!("[preflight] warning: auto-init failed: {}", e);
    }

    // Step 1b2: Fail closed on out-of-band closeout drift before this preflight
    // mutates backlog state or runs the generic commit path. Otherwise a
    // snapshot/file pair that already contains a visible response could be
    // normalized into a misleading `no_changes` result. Preserve the same
    // fresh-prompt exemption as step 0d: repair may have reaped completed
    // backlog state into the snapshot while leaving the operator's live prompt
    // only in the visible document. That binary-owned maintenance is committed
    // with the response cycle; it is not orphaned response drift.
    //
    // `#admissionsteeringagree`: the same predicate as step 0d. Steering observed
    // at entry stays admitted — a repair between the two gates cannot answer an
    // operator prompt, so a later "no steering" reading means the prompt was moved
    // or folded, and refusing would strand it exactly as GH #118 did.
    if !options.probe {
        let verdict = agent_doc_session_check_io::turn_admission(file, false)?;
        log_turn_admission(file, "post_repair_closeout_drift_check", &verdict);
        let operator_intent_at_entry = entry_admission.as_ref().is_some_and(
            agent_doc_session_check_io::TurnAdmissionVerdict::continues_with_operator_intent,
        );
        if verdict.requires_clean_closeout() && !operator_intent_at_entry {
            let apply_guard = crate::acquire_preflight_apply_guard(file)?;
            let session_effects =
                agent_doc_closeout_runtime_io::session_check_effects_under_apply_guard(
                    file,
                    &apply_guard,
                )?;
            agent_doc_preflight_runtime_io::enforce_no_uncommitted_closeout_drift(
                file,
                &rc,
                &session_effects,
            )?;
        }
    }

    crate::progress::enter("pending_maintenance")?;
    // Preserve the command-entry cut. Pending maintenance runs below, so only
    // this cached observation can prove a backlog deletion predated binary work.
    let operator_entry_content = rc.doc_content();
    // Step 1c: derive the pending-component report without performing editor,
    // snapshot, or commit convergence on the admission lane.  The detached
    // maintenance owner re-observes authority and persists the same projection
    // after this command emits JSON.  Keeping the pure report here preserves
    // review/todo/reorder guidance while a slow editor-native save can no longer
    // consume the hook budget.
    let pending_report = if options.probe {
        PendingMaintenanceReport::default()
    } else if cfg!(test) {
        // Unit tests exercise downstream admission invariants in-process and do
        // not launch the detached CLI worker (`spawn` is also cfg-gated below).
        // Keep their fixture projection synchronous; CLI integration tests cover
        // the production inspect-then-background boundary.
        agent_doc_preflight_io::run_pending_maintenance(file, &PREFLIGHT_MAINTENANCE_WRITE_EFFECTS)?
    } else {
        agent_doc_preflight_io::inspect_pending_maintenance(
            file,
            &PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
        )?
    };
    let backlog_reordered = pending_report.reordered;
    let backlog_gated_count = pending_report.backlog_gated_count;

    crate::progress::enter("review_auto_verify")?;
    // `#optverify`: opportunistic gated-review auto-verification. Runs before the
    // step-2 commit so any opt-in `[/]→[x]` flip is staged atomically (the
    // mutation touches both the working-tree file and the snapshot). Default off
    // — without the opt-in the gate status is only surfaced, never flipped.
    let gate_autoverify_optin = initial_frontmatter
        .gate_autoverify
        .or(rc.project_config().agent_doc_gate_autoverify)
        .unwrap_or(false);
    let gate_verify_results = if options.probe {
        Vec::new()
    } else {
        match run_gate_verify(
            file,
            gate_autoverify_optin,
            &PREFLIGHT_MAINTENANCE_WRITE_EFFECTS,
        ) {
            Ok(results) => results,
            Err(e) => {
                eprintln!("[preflight] optverify: scan skipped: {}", e);
                Vec::new()
            }
        }
    };
    if pending_report.legacy_gated_in_backlog_count > 0 {
        warnings.push(PreflightWarning {
            code: "legacy_gated_in_backlog".to_string(),
            message: legacy_gated_in_backlog_message(
                pending_report.legacy_gated_in_backlog_count,
                pending_report.review_count,
                &file.display().to_string(),
            ),
            document_agent: None,
            active_harness: None,
        });
    }
    // `#rundocsstop`: a shadow-only open backlog row is a placement finding the
    // admitted turn can repair. With the operator's edit or explicit route as this
    // turn's prompt (the entry verdict, as at step 1b2), admit and carry it as a
    // repair directive; refusing here ended the operator's Run Agent Doc with the
    // edit unread. No operator intent keeps the refusal.
    if let Some(warning) = shadow_open_backlog_admission(
        file,
        entry_admission.as_ref().map(|verdict| verdict.admission),
    )? {
        warnings.push(warning);
    }
    enforce_no_dropped_backlog(
        file,
        rc.head_content().as_deref().map(String::as_str),
        &operator_entry_content,
    )?;
    if !options.probe && remove_duplicate_answered_exchange_prompt_tail_for_preflight(file)? {
        recovered = true;
    }
    if !options.probe && remove_post_exchange_duplicate_prompt_comments_for_preflight(file, &rc)? {
        recovered = true;
    }

    preflight_effects
        .settle(PreflightEffect::Repair)
        .context("preflight repair effect settlement")?;

    crate::progress::enter("commit_previous_cycle")?;
    // Commit of the previous cycle is ready because the repair/maintenance
    // signal settled, not because this call happens to be below it.
    preflight_effects
        .require(PreflightEffect::PriorCycleCommit)
        .context("preflight prior-cycle commit effect gate")?;
    eprintln!("[preflight] step 2: commit");
    let mut did_commit_this_preflight = committed_prior;
    let committed = committed_prior
        || if options.probe {
            false
        } else {
            match commit_previous_cycle_for_preflight(file) {
                Ok(did_commit) => {
                    if did_commit {
                        rc.invalidate_head_content();
                        did_commit_this_preflight = true;
                    }
                    did_commit
                }
                Err(e) => {
                    eprintln!("[preflight] commit warning: {}", e);
                    false
                }
            }
        };
    if !options.probe && committed {
        maybe_record_preflight_terminal_closeout_proof(
            file,
            did_commit_this_preflight || committed_prior,
        );
    }
    preflight_effects
        .settle(PreflightEffect::PriorCycleCommit)
        .context("preflight prior-cycle commit effect settlement")?;

    if !options.probe && relocate_out_of_exchange_prompt_before_diff(file)? {
        recovered = true;
    }
    if !options.probe && remove_duplicate_answered_exchange_prompt_tail_for_preflight(file)? {
        recovered = true;
    }
    if !options.probe && remove_post_exchange_duplicate_prompt_comments_for_preflight(file, &rc)? {
        recovered = true;
    }

    crate::progress::enter("cross_document_sweep")?;
    // Step 2d: Cross-document sweep (Fix 5) — commit any other tracked docs in the same
    // project that have uncommitted snapshot content. Turns preflight into a catch-all
    // backstop: even if a previous session's commit was skipped, the next preflight
    // from any document in the project will pick it up.
    //
    // GH #127: the sweep is maintenance for OTHER documents, so it runs under its
    // own small budget and never consumes the admitting document's deadline.
    // Siblings it does not reach are deferred to the next preflight's sweep via
    // a persisted cursor (see `agent_doc_preflight_io::sweep`).
    if !options.probe {
        cross_document_sweep(file);
    }
    if !options.probe {
        let canonical = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
        if let Some(root) = agent_doc_project_root_io::project_root_containing(&canonical) {
            match agent_doc_controller_io::project_controller::close_stale_dead_pane_actors_with_tmux_for_caller(
                &root,
                false,
                "preflight",
                "stale_dead_pane_actor",
            ) {
                Ok((closed, kept)) if closed > 0 => {
                    eprintln!(
                        "[preflight] actors: {} stale dead-pane closed, {} still active",
                        closed, kept
                    );
                }
                Ok(_) => {}
                Err(e) => eprintln!("[preflight] dead-pane actor gc warning: {}", e),
            }
        }
    }

    crate::progress::enter("claims_log")?;
    // Step 3: Read and truncate the claims log.
    eprintln!("[preflight] step 3: claims");
    let claims = if options.probe {
        read_claims(file)
    } else {
        read_and_truncate_claims(file)
    };

    crate::progress::enter("settle_debounce")?;
    // Step 3b: Wait for file to settle (mtime + typing indicator debounce).
    // Check both file mtime (disk-level) and cross-process typing indicator
    // (buffer-level) to avoid picking up mid-typing edits.
    // Default: 2000ms (configurable via `agent_doc_debounce` frontmatter field).
    let mut operator_edit_evidence = None;
    if !options.probe {
        agent_doc_preflight_io::debounce::wait_for_lazily_current_observation(file);
        // `#qheadcomposing`: a converged cut is not a finished prompt. When an
        // edit landed since preflight's initial read, wait for the operator to
        // pause so the diff does not admit a half-typed queue item.
        // `#halftypedcoin`: keep what the wait saw so queue maintenance does not
        // coin a backlog id from a line the operator is still typing.
        let (quiescence, evidence) =
            agent_doc_preflight_io::debounce::wait_for_operator_edit_quiescence_with_evidence(
                file, &content,
            );
        operator_edit_evidence = evidence;
        // GH #272 (`#runtypingadmit`): the operator was still typing when the
        // quiescence ceiling ran out. Admit the turn, but say so in the
        // contract instead of presenting the text as final.
        if let agent_doc_preflight_io::debounce::OperatorEditQuiescence::CeilingReached {
            waited,
            changes,
        } = quiescence
        {
            let warning = PreflightWarning {
                code: "operator_still_editing".to_string(),
                message: format!(
                    "the operator was still editing this document when preflight admitted the                      turn ({changes} change(s) over {}ms without a settled pause): the prompt                      text in this cycle may be a partial snapshot. Later edits arrive as                      mid-turn steering under the typing gate; answer the settled intent and                      re-read a prompt that looks unfinished before acting on it (GH #272).",
                    waited.as_millis(),
                ),
                document_agent: None,
                active_harness: None,
            };
            eprintln!("[preflight] warning: {}", warning.message);
            warnings.push(warning);
        }
    }

    crate::progress::enter("related_documents")?;
    // Step 3c: Check related documents for changes.
    eprintln!("[preflight] step 3c: related docs");
    let linked_changes = if options.probe {
        Vec::new()
    } else {
        check_linked_docs(file)
    };
    for change in &linked_changes {
        eprintln!(
            "[preflight] related doc change: {} — {}",
            change.path, change.summary
        );
    }

    crate::progress::enter("tree_status_query")?;
    // Step 3d (`#treestatusquery`): answer the operator's `status?` queue
    // queries from the queue tree before the diff is computed, so a query is
    // replaced by binary-owned Status rows (carried into the snapshot) and
    // never reaches the agent as a prompt. Best-effort: a failure answers
    // nothing and never blocks admission.
    if !options.probe {
        let coin_gate = operator_edit_evidence
            .as_ref()
            .map(agent_doc_preflight_io::debounce::OperatorEditEvidence::coin_gate)
            .unwrap_or_default();
        if let Err(err) =
            agent_doc_preflight_io::tree_status_query::run_tree_status_query_maintenance(
                file, &coin_gate,
            )
        {
            eprintln!("[preflight] status query: not answered this pass: {err:#}");
        }
    }

    crate::progress::enter("blocker_disregard")?;
    // `#blockerdisregard`: consume `disregard` / `[disregard]` / `disregard
    // blockers` before the diff, so an invented blocker the operator named
    // never reaches the agent as a prompt. Best-effort, same as `status?`.
    if !options.probe
        && let Err(err) =
            agent_doc_preflight_io::blocker_disregard::run_blocker_disregard_maintenance(file)
    {
        eprintln!("[preflight] blocker disregard: not applied this pass: {err:#}");
    }

    // A blocker clause that cites only bare pull request or issue numbers never
    // holds its row back. The deferred reconcile links each number whose
    // repository is unambiguous (`blocker_citation`, one bounded `gh` lookup
    // per new number); admission only reports, from the document and the
    // lookup cache, the numbers that need the operator: one question each.
    if !options.probe
        && let Ok(text) = std::fs::read_to_string(file)
    {
        for question in agent_doc_preflight_io::blocker_citation::pending_questions(file, &text) {
            eprintln!("[preflight] warning: {question}");
            warnings.push(PreflightWarning {
                code: "blocker_citation_unresolved".to_string(),
                message: question,
                document_agent: None,
                active_harness: None,
            });
        }
    }
    // External blocker ids settle when a linked pull request closes or a
    // decision names the id. Best-effort, same as disregard: a failure leaves
    // the gate in place. `#q-e9483473162d`: each unsettled upstream is a `gh`
    // lookup of up to 15s, so production admission leaves settlement to the
    // detached reconcile.
    if !options.probe
        && !DEFER_ADMISSION_RECONCILE
        && let Err(err) =
            agent_doc_preflight_io::blocker_settlement::run_blocker_settlement_maintenance(file)
    {
        eprintln!("[preflight] blocker settlement: not applied this pass: {err:#}");
    }

    crate::progress::enter("compute_diff")?;
    // Step 4: Compute diff between snapshot and current document.
    eprintln!("[preflight] step 4: diff");
    // Lazily reactive state-diff feed (#preflight-lazily-diff-feed): after the
    // diff settles on the disk buffer for prompt-completeness, source the
    // coherent `current` from the reactive CRDT model when the operator's live
    // edits have not yet reached disk. `durable_buffer_state` returns `Some`
    // only when a live editor buffer has diverged from disk; otherwise the diff
    // keeps its disk-sourced content. This is the seam that lets the realtime
    // document model — not a disk read race — own concurrent typing.
    let live_current_source = ReactiveLiveCurrentSource;
    let diff_result_with_current = agent_doc_diff_io::compute_with_current(
        &agent_doc_snapshot_io::DiffBaselineStore::new(agent_doc_ops_log_io::log_op),
        file,
        Some(&live_current_source),
    )?;
    // Do not advance the durable merge baseline here. `current` can contain the
    // operator prompt that opened this cycle; checkpointing it before closeout
    // makes an interrupted cycle forget that prompt. Cycle state records the
    // exact diff/current cut, while the durable baseline advances only after a
    // canonical write or a narrowly scoped maintenance convergence below.
    let raw_diff = diff_result_with_current.diff;
    let harness_diff = agent_doc_harness::prompt_source::synthetic_diff_for_file(
        file,
        agent_doc_codex_hook_io::load_prompt_for_current_session,
    )?;
    let initial_diff = raw_diff.clone().or(harness_diff.clone());

    // Step 4a: Scan diff for inline `/model <x>` command and strip the matching
    // line(s) before downstream classification. The strip prevents `/model` from
    // double-emitting in `builtin_commands`.
    let global_config = agent_doc_config::load().unwrap_or_default();
    let harness = rc.harness();
    let model_scan = initial_diff
        .as_ref()
        .map(|d| agent_doc_model_tier::scan_model_switch(d, &harness, &global_config.model));
    let mut diff_result: Option<String> = if let Some(scan) = model_scan.as_ref() {
        // Use the stripped diff for downstream consumers.
        Some(scan.stripped_diff.clone())
    } else {
        initial_diff.clone()
    };

    // Step 4b: Classify the diff for skill routing.
    let mut classification = diff_result.as_ref().map(|d| diff::classify_diff(d));
    let boundary_artifact_only = classification
        .as_ref()
        .is_some_and(|c| c.diff_type == diff::DiffType::BoundaryArtifact);
    if boundary_artifact_only {
        if raw_diff.is_some() {
            diff_result = harness_diff.clone();
            classification = diff_result.as_ref().map(|d| diff::classify_diff(d));
        } else {
            diff_result = None;
            classification = None;
        }
    }

    crate::progress::enter("queue_admission")?;
    // Step 4b2: bounded queue admission — resolve activation and emit queue
    // prompts for the skill without waiting for comprehensive maintenance. If
    // the document/harness diff
    // is otherwise empty, an active queue head item becomes the prompt diff for
    // this cycle. This preserves bare no-op invocations while letting persisted
    // `queue_active: true` advance without requiring a fresh document edit.
    let mut answer_ledger_report =
        agent_doc_preflight_io::answer_ledger::AnswerLedgerReport::default();
    // `#q-1c3d8ce047cd`: admission inspection, the queue sync payload, the
    // tier capture scope and the owner dispatch projection all derive the
    // claim holds, worker ownership, dispatch candidates and reported
    // releases of the same admitted cut. One read scope derives each once
    // per (text, claim-steer view, this thread's ledger write epoch) instead
    // of once per phase; a write this pass makes still invalidates it. It
    // ends after the owner dispatch projection.
    let admission_read_scope = agent_doc_queue_io::state_read_scope::enter_state_read_scope();
    let queue_state = if options.probe {
        // `#decisionidstamp`: a probe reports the same answered facts the
        // real pass would, from a read-only simulation (no document write, no
        // index write, no history rebuild).
        match agent_doc_preflight_io::answer_ledger::probe_answer_ledger(file) {
            Ok(report) => answer_ledger_report = report,
            Err(err) => eprintln!("[preflight] answer ledger probe warning: {err:#}"),
        }
        inspect_queue_state(file, diff_result.as_deref()).unwrap_or_else(|e| {
            eprintln!("[preflight] queue probe warning: {}", e);
            QueueState::default()
        })
    } else {
        let queue_admission_content = if DEFER_ADMISSION_RECONCILE {
            // `#q-e9483473162d`: the todo-id backfill, the answer-ledger closures
            // and stamps, and the moot-decision prune are document reconcile
            // passes; the detached reconcile this admission dispatches applies
            // them to the admitted cut. Admission keeps only what the contract
            // carries: the answered facts, simulated read-only over this cut.
            crate::progress::enter("queue_admission_read")?;
            let content = resolve_current_preflight_document(file, "preflight_queue_admission")?;
            crate::progress::enter("queue_answer_ledger")?;
            match agent_doc_preflight_io::answer_ledger::inspect_answer_ledger_with_recall(
                file, &content,
            ) {
                Ok(report) => answer_ledger_report = report,
                Err(err) => {
                    eprintln!("[preflight] answer ledger: not inspected this pass: {err:#}")
                }
            }
            content
        } else {
            let coin_gate = operator_edit_evidence
                .as_ref()
                .map(agent_doc_preflight_io::debounce::OperatorEditEvidence::coin_gate)
                .unwrap_or_default();
            // `#todoidbackfill`: id-less todo rows get an own id before queue
            // maintenance re-reads the authority. Best-effort: a failure assigns
            // nothing and never blocks admission.
            crate::progress::enter("queue_todo_id_backfill")?;
            if let Err(err) = agent_doc_preflight_io::run_todo_id_maintenance(file, &coin_gate) {
                eprintln!("[preflight] todo: id backfill not applied this pass: {err:#}");
            }
            // `#answerbyrequestid`: capture every operator answer, close duplicate
            // todo copies of answered questions, and collect the "already
            // answered" facts this cycle contract carries. Best-effort: a failure
            // closes nothing and never blocks admission.
            crate::progress::enter("queue_answer_ledger")?;
            match agent_doc_preflight_io::answer_ledger::run_answer_ledger_maintenance_with_recall(
                file,
            ) {
                Ok(report) => answer_ledger_report = report,
                Err(err) => eprintln!("[preflight] answer ledger: not applied this pass: {err:#}"),
            }
            // `#mootdecision`: a reported-closeout request whose attempt no longer
            // needs the operator is removed before queue maintenance rebuilds the
            // waiting tree from the remaining open todos. Best-effort.
            crate::progress::enter("queue_moot_decision")?;
            if let Err(err) =
                agent_doc_preflight_io::moot_decision::run_moot_decision_maintenance(file)
            {
                eprintln!("[preflight] moot decision: not applied this pass: {err:#}");
            }
            // The best-effort maintenance immediately above can change the live
            // projection after the diff cut, so take one final authoritative read.
            // This read remains fail-closed for an attached editor without a current
            // replica, but does not wait for a native save or disk convergence.
            crate::progress::enter("queue_admission_read")?;
            resolve_current_preflight_document(file, "preflight_queue_admission")?
        };
        // Claim filtering and current candidate relevance remain synchronous;
        // backlog mirroring, lifecycle painting, auto-strike and editor-native
        // persistence are a detached Effect.
        crate::progress::enter("queue_admission_inspect")?;
        inspect_queue_state_from_content_with_skipped(
            file,
            diff_result.as_deref(),
            queue_admission_content,
            retry_skipped_queue_head_ids,
        )
        .unwrap_or_else(|error| {
            eprintln!(
                "[preflight] queue admission inspection failed; reporting the admitted queue as inactive: {error:#}"
            );
            QueueState::default()
        })
    };
    crate::progress::enter("queue_admission_payload")?;
    // Every downstream queue decision consumes the exact admitted queue cut;
    // comprehensive background maintenance publishes a later authority event
    // and never changes the facts of this already-opened turn.
    let queue_authoritative_content = queue_state
        .authoritative_content
        .as_deref()
        .unwrap_or(&diff_result_with_current.current);
    let queue_relations = agent_doc_queue::prompt_identity::project(
        queue_authoritative_content,
        &agent_doc_hash::document_id_for_path(file),
    )
    .relations;
    warnings.extend(
        queue_relations
            .diagnostics
            .iter()
            .map(|diagnostic| PreflightWarning {
                code: diagnostic.code.clone(),
                message: diagnostic.message.clone(),
                document_agent: None,
                active_harness: None,
            }),
    );
    // `#queuesyncpayload`: inspect the admitted cut before normal
    // selection/dispatch and retain
    // every unresolved item -- including inactive components and sibling
    // session documents -- as typed coordinator action debt.
    let queue_sync = agent_doc_queue_io::sync_payload::build_project_queue_sync_payload(
        file,
        queue_authoritative_content,
        Some(&diff_result_with_current.previous),
    )?;
    warnings.extend(queue_state.warnings.clone());
    warnings.extend(agent_doc_preflight_io::warnings::harness_usage_limit_warnings(file));
    if diff_result.is_some()
        && queue_state.queue_active == Some(true)
        && let Some(selected_head) = queue_state
            .selected_queue_prompts
            .first()
            .or_else(|| queue_state.queue_prompts.first())
        && queue_body_diff_is_non_selected_future_state(
            &diff_result_with_current.previous,
            &diff_result_with_current.current,
            selected_head,
        )
    {
        diff_result = None;
        classification = None;
        eprintln!("[preflight] queue: absorbed non-selected queue edit into future queue state");
    }
    let diff_has_prompt_bearing_changes = diff_result.as_deref().is_some_and(|d| {
        diff::classify_prompt_bearing_changes(d)
            .iter()
            .any(|change| {
                matches!(
                    change.kind,
                    agent_doc_diff::PromptBearingChangeKind::PromptTarget
                        | agent_doc_diff::PromptBearingChangeKind::ContentEdit
                )
            })
    });
    if !diff_has_prompt_bearing_changes {
        let unresolved_exchange_prompt = match pre_mutation_unresolved_exchange_prompt.clone() {
            Some(prompt) => Some(prompt),
            None => match agent_doc_session_check_io::unresolved_exchange_prompt(file) {
                Ok(prompt) => prompt,
                Err(err) => {
                    warnings.push(PreflightWarning {
                        code: "unresolved_exchange_prompt_unavailable".to_string(),
                        message: format!(
                            "could not inspect unresolved exchange prompt before queue selection: {err}"
                        ),
                        document_agent: None,
                        active_harness: None,
                    });
                    None
                }
            },
        };
        if let Some(unresolved) = unresolved_exchange_prompt
            && !unresolved.trim().is_empty()
        {
            let unresolved = unresolved.trim();
            let prompt_source = if unresolved.starts_with('❯') {
                unresolved.to_string()
            } else {
                format!("❯ {unresolved}")
            };
            diff_result = Some(diff::synthetic_added_lines_diff(&prompt_source, "exchange"));
            classification = diff_result.as_ref().map(|d| diff::classify_diff(d));
            eprintln!(
                "[preflight] queue: deferred active queue for unresolved exchange prompt \
                 (#prompt-preempts-auto-queue)"
            );
        }
    }
    // `#agent-doc-bug` auto-queue stall: when there is no real user/document diff
    // this cycle, an active queue head is synthesized as the cycle's prompt diff.
    // That synthetic head is queue *continuation*, not user intent — so it must
    // NOT populate `user_intent_prompt_changes`, or the skill's auto-loop
    // precondition (`user_intent_prompt_changes` empty) never holds and the
    // `auto` queue stalls after every item. A real user prompt typed mid-queue
    // keeps `diff_result` non-None here, so this flag stays false and the
    // prompt is surfaced normally.
    // `#rt83`: only synthesize the queue head as a prompt diff when queue
    // projection selected coordinator work or the supervisor found a drainable
    // head (`[operator-verify]`/noise heads are excluded from both). An
    // operator-verify-only queue previously synthesized a phantom
    // `+:pushpin: do [#id]` add every preflight, keeping `no_changes:false` and
    // sustaining the qchurn flood even though no head was actionable. The supervisor
    // idle-watch dispatches `[focused-cycle]`/`[clean-session]` heads via its own
    // `live_drainable_continuation_head` check, so suppressing the synthetic diff for
    // non-drainable heads does not strand legitimate supervisor-driven continuation.
    //
    // `#explicitrunqueue`: a head a live worker claim holds is never the
    // synthetic continuation head. It used to be the `queue_prompts.first()`
    // fallback (and `queue_supervisor_drainable` ignored claims), so an explicit
    // Run Agent Doc on a queue whose only head a subagent had claimed
    // synthesized `+do [#id]` on every press and opened a no-op cycle; the
    // claimed/running-only head now yields `no_changes` naming its owner and
    // expiry. A Reported/Lost/pending coordinator-selected head is different:
    // even when fresh/supervisor drainability is zero, it is lifecycle work the
    // coordinator must integrate or recover (`#nochangepausephantom`).
    let mut diff_from_queue_head_only = false;
    if diff_result.is_none()
        && let Some(head_prompt) = queue_state.continuation_head()
    {
        let slash_command = agent_doc_queue::queue_command::slash_command_text(head_prompt);
        // `#nestsubmit`: slash stays the command. A nested leaf is submitted as
        // its lineage plus the entire prompt tree; a selected group parent is
        // submitted with that tree so nested operator answers remain in scope.
        // `selected_queue_prompts` stays the leaf/parent work identity.
        let prompt_source = if let Some(command) = slash_command.as_deref() {
            command.to_string()
        } else {
            agent_doc_queue::queue_response::submitted_continuation_prompt_with_context(
                queue_authoritative_content,
                head_prompt,
                |row| queue_state.head_is_claimed(row),
            )
        };
        diff_result = Some(diff::synthetic_added_lines_diff(&prompt_source, "queue"));
        classification = diff_result.as_ref().map(|d| diff::classify_diff(d));
        diff_from_queue_head_only = true;
    }

    let slash_command_only_diff_commands = diff_result
        .as_deref()
        .and_then(diff::parse_slash_command_only_added_diff);
    let no_changes = diff_result.is_none();
    // `#chatprompt` (GH #125): chat prompts are this cycle's work even when the
    // document did not change. `document_no_changes` keeps the document-only
    // meaning for the steps that are about the document diff itself.
    let chat_prompts = options
        .chat_prompts
        .iter()
        .map(|prompt| prompt.trim().to_string())
        .filter(|prompt| !prompt.is_empty())
        .fold(Vec::<String>::new(), |mut acc, prompt| {
            if !acc.contains(&prompt) {
                acc.push(prompt);
            }
            acc
        });
    let chat_turn = !chat_prompts.is_empty();
    // `#steerbaselineabsorb`: steering a turn-boundary report announced for
    // this cycle, but whose text an earlier closeout commit absorbed into the
    // committed baseline, is invisible to the document diff. Carry it like a
    // chat prompt.
    let absorbed_steering_prompts: Vec<String> =
        match agent_doc_session_check_io::absorbed_steering::unanswered_prompts(file) {
            Ok(prompts) => prompts
                .into_iter()
                .map(|prompt| prompt.trim().to_string())
                .filter(|prompt| !prompt.is_empty() && !chat_prompts.contains(prompt))
                .fold(Vec::<String>::new(), |mut acc, prompt| {
                    if !acc.contains(&prompt) {
                        acc.push(prompt);
                    }
                    acc
                }),
            Err(err) => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "preflight_absorbed_steering_read_failed file={} error={err:#} (#steerbaselineabsorb)",
                        file.display()
                    ),
                );
                Vec::new()
            }
        };
    let absorbed_turn = !absorbed_steering_prompts.is_empty();
    let place_turn = place_assessment.needs_turn();
    let document_no_changes = no_changes;
    let no_changes = document_no_changes && !chat_turn && !absorbed_turn && !place_turn;

    crate::progress::enter("prompt_classification")?;
    // Step 4c: Annotate the diff with content-source markers.
    let annotated_diff = diff_result.as_ref().and_then(|d| diff::annotate_diff(d));

    // Step 4c2: Classify user-authored prompt-bearing changes across prompts, edits,
    // and response/boundary artifacts.
    let queue_active_for_prompt_extraction =
        queue_state.queue_active == Some(true) || !queue_state.queue_prompts.is_empty();
    let command_diff_result = diff_result.as_ref().map(|d| {
        if queue_active_for_prompt_extraction {
            d.clone()
        } else {
            diff::suppress_inactive_queue_additions(d, &diff_result_with_current.current)
        }
    });
    let prompt_diff_result = if slash_command_only_diff_commands.is_some() {
        None
    } else {
        command_diff_result.clone()
    };
    let mut semantic_prompt_bearing_changes = diff_result
        .as_ref()
        .map(|_| {
            prompt_diff_result
                .as_deref()
                .map(diff::classify_prompt_bearing_changes)
                .unwrap_or_default()
        })
        .unwrap_or_default();
    if raw_diff.is_some()
        && let Some(harness_only_diff) = harness_diff.as_ref()
    {
        push_unique_prompt_bearing_changes(
            &mut semantic_prompt_bearing_changes,
            diff::classify_prompt_bearing_changes(harness_only_diff),
        );
    }
    // User work requires current-document adjacency evidence. The broad
    // semantic classifier intentionally retains artifacts for diagnostics,
    // while this actionable projection drops managed prefix chrome and prompt
    // envelopes already followed by their existing response.
    let mut prompt_bearing_changes = diff_result
        .as_ref()
        .map(|_| {
            prompt_diff_result
                .as_deref()
                .map(|diff_text| {
                    diff::classify_contextual_prompt_bearing_changes(
                        diff_text,
                        &diff_result_with_current.current,
                    )
                })
                .unwrap_or_default()
        })
        .unwrap_or_default();
    if raw_diff.is_some()
        && let Some(harness_only_diff) = harness_diff.as_ref()
    {
        push_unique_prompt_bearing_changes(
            &mut prompt_bearing_changes,
            diff::classify_contextual_prompt_bearing_changes(
                harness_only_diff,
                &diff_result_with_current.current,
            ),
        );
    }
    let prompt_targets =
        agent_doc_workflow::session_cycle::prompt_targets_from_changes(&prompt_bearing_changes);
    let directive_target_ids =
        agent_doc_queue::queue_directive::do_directive_target_ids(&prompt_targets);
    let mut added_diff_lines = prompt_diff_result
        .as_ref()
        .map(|d| agent_doc_prompt_contract::collect_added_diff_lines(d))
        .unwrap_or_default();
    if raw_diff.is_some()
        && let Some(harness_only_diff) = harness_diff.as_ref()
    {
        push_unique_strings(
            &mut added_diff_lines,
            agent_doc_prompt_contract::collect_added_diff_lines(harness_only_diff),
        );
    }

    // Surface inline annotations separately from prompt-intent routing.
    let inline_annotations = annotated_diff
        .as_ref()
        .map(|a| diff::extract_inline_annotations(a))
        .unwrap_or_default();
    let semantic_diff = semantic_diff_summary(
        &diff_result_with_current.previous,
        &diff_result_with_current.current,
        &semantic_prompt_bearing_changes,
    );

    // #op-scoped-drift-1: persist this cycle's node ops to the durable op log,
    // tagged with actor + causal (Lamport / session-origin) clock. Best effort:
    // the durable substrate must never block or fail a preflight cycle.
    // `#pcc1`: persist the snapshot-to-authority cut as the operator batch, then
    // any bounded pre-admission repair cut separately as an agent batch. The
    // detached comprehensive worker records its own later authority event.
    //
    // Deliberately scoped to the op log: `semantic_diff` still feeds the
    // preflight contract from the original cut, so this changes what is
    // DURABLY RECORDED without moving contract semantics.
    if !options.probe
        && let Some(project_root) = rc.project_root()
    {
        let post_admission_current =
            agent_doc_document_realtime_io::try_resolve_current_document_content(
                file,
                "preflight_op_log_post_admission",
            )
            .ok();
        let document_path = file.to_string_lossy().to_string();
        if let Some(summary) = semantic_diff.as_ref()
            && let Err(err) = agent_doc_sqlite::op_log::append_semantic_diff_ops(
                &project_root,
                &document_path,
                initial_frontmatter.session.as_deref(),
                agent_doc_turn::op_log::OpSource::SnapshotDiff,
                summary,
            )
        {
            eprintln!("[preflight] operator op-log persist skipped: {err}");
        }
        if let Some(current) = post_admission_current.as_deref()
            && current != diff_result_with_current.current
            && let Some(summary) =
                semantic_diff_summary(&diff_result_with_current.current, current, &[])
            && let Err(err) = agent_doc_sqlite::op_log::append_semantic_diff_ops(
                &project_root,
                &document_path,
                initial_frontmatter.session.as_deref(),
                agent_doc_turn::op_log::OpSource::AgentWrite,
                &summary,
            )
        {
            eprintln!("[preflight] maintenance op-log persist skipped: {err}");
        }
    }

    crate::progress::enter("turn_scope")?;
    // #op-scoped-drift-2: emit the TurnScope manifest (read/write set + driver)
    // for the prompts this turn is answering.
    let turn_scope = derive_turn_scope(&diff_result_with_current.current, &prompt_targets);

    // Capture the previously persisted owner-turn scope before this preflight
    // considers writing a new scope. A same-owner recursive preflight caused by
    // a sibling queue edit must compare against, and preserve, the active
    // owner's original turn scope (#cwsp).
    let persisted_turn_scope = agent_doc_turn_scope_io::load(file);

    // #op-scoped-drift-3: classify this cycle's node ops against the TurnScope so
    // independent / provenance-spoofed edits integrate without affecting the turn.
    let op_affectedness = match (semantic_diff.as_ref(), turn_scope.as_ref()) {
        (Some(summary), Some(scope)) => {
            let document_path = file.to_string_lossy().to_string();
            let ops = agent_doc_turn::op_log::build_ops_from_semantic_diff(
                &document_path,
                initial_frontmatter.session.as_deref(),
                "",
                agent_doc_turn::op_log::OpSource::SnapshotDiff,
                summary,
            );
            Some(agent_doc_turn::turn_scope::classify_cycle(&ops, scope))
        }
        _ => None,
    };
    let active_scope_cycle_is_open = entry_cycle_was_open;
    let active_turn_affectedness = match (
        active_scope_cycle_is_open,
        semantic_diff.as_ref(),
        persisted_turn_scope.as_ref(),
    ) {
        (true, Some(summary), Some(scope)) => {
            let document_path = file.to_string_lossy().to_string();
            let ops = agent_doc_turn::op_log::build_ops_from_semantic_diff(
                &document_path,
                initial_frontmatter.session.as_deref(),
                "",
                agent_doc_turn::op_log::OpSource::SnapshotDiff,
                summary,
            );
            Some(agent_doc_turn::turn_scope::classify_cycle(&ops, scope))
        }
        _ => None,
    };
    let prompt_edit_independent_of_active_turn =
        active_turn_affectedness
            .as_ref()
            .is_some_and(|affectedness| {
                !affectedness.turn_affected && !affectedness.classified.is_empty()
            });

    // Queue selection is a projection of the same turn inputs as the contract.
    // Compute it before persisting the cycle checkpoint so a prompt that
    // preempts this drain cannot leave queue-task closeout obligations behind
    // for a head the contract deliberately did not select (GH #139).
    let mut user_intent_prompt_changes = compute_user_intent_prompt_changes(
        &prompt_bearing_changes,
        diff_from_queue_head_only,
        op_affectedness.as_ref(),
    );
    if prompt_edit_independent_of_active_turn {
        user_intent_prompt_changes.clear();
    }
    let document_user_intent_prompt_changes = user_intent_prompt_changes.clone();
    for prompt in chat_prompts.iter().chain(absorbed_steering_prompts.iter()) {
        if !user_intent_prompt_changes
            .iter()
            .any(|change| change.text.trim() == prompt)
        {
            user_intent_prompt_changes.push(agent_doc_diff::PromptBearingChange {
                kind: agent_doc_diff::PromptBearingChangeKind::PromptTarget,
                text: prompt.clone(),
            });
        }
    }
    let exchange_prompt_preempts_queue =
        agent_doc_workflow::session_cycle::prompt_changes_preempt_queue(
            &user_intent_prompt_changes,
            queue_state.queue_active == Some(true),
            &queue_state.queue_prompts,
        );
    let selected_directive_target_ids = if exchange_prompt_preempts_queue {
        Vec::new()
    } else {
        directive_target_ids
    };

    // #nm1x: persist the scope so the later finalize-path drift gate (a separate
    // process invocation) can intersect incoming document ops against the same
    // scope. Best effort — a write failure must never block a preflight cycle, and
    // a stale scope is cleared so the gate falls back to its coarse behavior.
    //
    // #cwsp: when the diff is independent of an already-open active owner turn,
    // do not replace that owner's persisted scope with the sibling queue edit's
    // derived scope. The edit must stay as document state until the current
    // closeout merges it.
    if !options.probe && !prompt_edit_independent_of_active_turn {
        match turn_scope.as_ref() {
            Some(scope) => {
                if let Err(err) = agent_doc_turn_scope_io::save(file, scope) {
                    eprintln!("[preflight] turn-scope persist skipped: {err}");
                }
            }
            None => {
                if let Err(err) = agent_doc_turn_scope_io::delete(file) {
                    eprintln!("[preflight] turn-scope clear skipped: {err}");
                }
            }
        }
    }

    crate::progress::enter("slash_commands_and_tier")?;
    // Step 4d: Extract slash commands from user-added diff lines (classified into skill vs built-in).
    let mut parsed_commands = command_diff_result
        .as_ref()
        .map(|d| diff::parse_slash_commands_classified(d))
        .unwrap_or_else(|| diff::ParsedSlashCommands {
            skill_commands: vec![],
            builtin_commands: vec![],
        });
    if raw_diff.is_some()
        && let Some(harness_only_diff) = harness_diff.as_ref()
    {
        let harness_commands = diff::parse_slash_commands_classified(harness_only_diff);
        push_unique_strings(
            &mut parsed_commands.skill_commands,
            harness_commands.skill_commands,
        );
        push_unique_strings(
            &mut parsed_commands.builtin_commands,
            harness_commands.builtin_commands,
        );
    }
    let slash_commands = parsed_commands.skill_commands;
    let builtin_commands = parsed_commands.builtin_commands;
    let orchestration_request = prompt_diff_result
        .as_ref()
        .and_then(|d| diff::detect_orchestration_request(d))
        .or_else(|| {
            raw_diff
                .as_ref()
                .and(harness_diff.as_ref())
                .and_then(|d| diff::detect_orchestration_request(d))
        });

    // Step 4e: Resolve model tier sources and compose effective_tier.
    // Sources (highest precedence first): inline /model command, <!-- agent:model --> component,
    // agent_doc_model_tier frontmatter, diff heuristic.
    crate::progress::enter("tier_model_sources")?;
    let (
        source_frontmatter,
        frontmatter_tier,
        component_tier_value,
        frontmatter_env,
        frontmatter_model,
        frontmatter_prompt_presets,
        model_source_content,
    ) = {
        let content = resolve_current_preflight_document(file, "model_tier_sources")?;
        let (source_fm, fm_tier, env_map, fm_model) = frontmatter::parse(&content)
            .ok()
            .map(|(fm, _)| {
                let resolved = fm.resolve_harness_model(&harness).map(|s| s.to_string());
                let fm_tier = fm.model_tier;
                let env_map = fm.env.clone();
                (fm, fm_tier, env_map, resolved)
            })
            .unwrap_or_default();
        let prompt_presets =
            agent_doc_frontmatter_io::session::effective_prompt_presets_for_file(&content, file)?;
        let comp_value = agent_doc_model_tier::extract_model_component(&content);
        (
            source_fm,
            fm_tier,
            comp_value,
            env_map,
            fm_model,
            prompt_presets,
            content,
        )
    };
    let component_tier = component_tier_value.as_deref().and_then(|v| {
        agent_doc_model_tier::component_value_to_tier(v, &harness, &global_config.model)
    });

    let exchange_prompt_attrs = agent_doc_queue::prompt_component_attrs::prompt_component_attrs(
        &model_source_content,
        "exchange",
    );
    let has_exchange_prompt_target = document_user_intent_prompt_changes
        .iter()
        .any(|change| change.kind == agent_doc_diff::PromptBearingChangeKind::PromptTarget);
    let mut prompt_preset_resolution = agent_doc_prompt_contract::resolve_prompt_preset_requests(
        prompt_diff_result.as_deref(),
        raw_diff
            .as_ref()
            .and(harness_diff.as_ref())
            .map(String::as_str),
        &prompt_targets,
        &added_diff_lines,
        &frontmatter_prompt_presets,
    );
    // `#runpresetunresolved`: an inline `preset="#name: body"` exchange
    // definition resolves exactly like a frontmatter entry for the exchange
    // defaults, so it is neither reported missing nor dropped from expansion.
    let exchange_prompt_presets = if has_exchange_prompt_target {
        exchange_prompt_attrs.overlay_inline_presets(&frontmatter_prompt_presets)
    } else {
        frontmatter_prompt_presets.clone()
    };
    if has_exchange_prompt_target {
        agent_doc_prompt_contract::extend_prompt_preset_resolution(
            &mut prompt_preset_resolution,
            exchange_prompt_attrs
                .preset_names(&frontmatter_prompt_presets)
                .map(str::to_string),
            &exchange_prompt_presets,
        );
    }
    if !prompt_preset_resolution.missing.is_empty() {
        anyhow::bail!(
            "document references missing macro(s): {}",
            prompt_preset_resolution.missing.join(", ")
        );
    }
    let prompt_presets_requested = prompt_preset_resolution.requested;
    let midturn_session_presets = prompt_presets_requested.clone();
    // `#orchestratepresetexpand`: ship the preset BODIES with the request so the
    // agent never needs a second command to expand them. The names are already
    // canonicalized and proven present by the `missing` bail above.
    let mut prompt_preset_expansions = Vec::new();
    for name in &prompt_presets_requested {
        let Some(body) = exchange_prompt_presets.get(name.as_str()) else {
            continue;
        };
        prompt_preset_expansions.push(prompt_preset_expansion(
            file,
            name,
            body,
            &exchange_prompt_presets,
        )?);
    }
    crate::progress::enter("tier_staleness_warnings")?;
    for warning in agent_doc_preflight_io::warnings::content_and_staleness_warnings(
        file,
        &model_source_content,
        &frontmatter_prompt_presets,
    ) {
        eprintln!("[preflight] warning: {}", warning.message);
        warnings.push(warning);
    }
    // `#closeout-steering`: new subagent-intent queue lines the cycle must
    // dispatch (claimed ones excluded). Computed before the steering seed below
    // so it is judged against the previous cycle's steering seed.
    crate::progress::enter("tier_capture_scope")?;
    let pending_queue_subagent_dispatch =
        agent_doc_queue_io::subagent_dispatch::pending_subagent_dispatch_or_warn(
            file,
            queue_authoritative_content,
        );
    // `#unclaimedprompt` (GH #595): a prompt enqueued while a `queue: go` turn
    // finishes is already in the baseline, so this check stays `no_changes`.
    // The dispatch list still names each free-slot claim, and the skill runs
    // those commands before it stops. Clearing `no_changes` would open an empty
    // `preflight_started` cycle; the next admission of operator text then
    // refuses because that cycle has no response to replay. Held heads stay on
    // the no-changes explanation.
    // `#capturegatedispatched`: the backlog-capture requirement covers only the
    // queue heads this cycle drains. A struck head (closed by the cycle that
    // answered it), a head a worker claim or subagents hold owns, and a head this
    // cycle dispatches to a subagent all carry their text in this diff, but
    // their capture belongs to the cycle that closes them. A worker's
    // binary-authored completion cell quotes such a head in the exchange and is
    // scoped out with it. Scoping is fail-closed: see
    // `agent_doc_queue::capture_scope`.
    //
    // The drainable heads the armed requirement rests on are recorded with it:
    // the coordinator may claim one of them and start a worker mid-cycle, and
    // the closeout gates then release the requirement once every such head is
    // worker-owned. Text that is not a drainable head keeps it armed.
    let (backlog_capture_required, backlog_capture_heads) = {
        let mut not_drained = agent_doc_queue_io::queue_claim::claimed_items_for_content(
            file,
            queue_authoritative_content,
        )
        .with_heads(&pending_queue_subagent_dispatch);
        // Stable-id admission happens after the diff cut is captured. When a
        // legacy head was already claimed, classify both the old source line
        // in that cut and the admitted q-id line in authority as the same
        // undrained work for this cycle.
        let admission_projection = agent_doc_queue::prompt_identity::project(
            &diff_result_with_current.current,
            &agent_doc_hash::document_id_for_path(file),
        );
        let admission_aliases = admission_projection
            .assignments
            .iter()
            .filter(|assignment| not_drained.claims(&assignment.target_text))
            .map(|assignment| assignment.source_text.clone())
            .collect::<Vec<_>>();
        not_drained = not_drained.with_heads(&admission_aliases);
        // Compare the admitted diff cut with the virtual candidate-identity
        // projection; comprehensive maintenance has not run on this lane.
        let mut scope = agent_doc_queue::capture_scope::capture_scope(
            &[
                diff_result_with_current.current.as_str(),
                queue_authoritative_content,
            ],
            &not_drained,
        );
        // A line the operator typed in the harness prompt is a live request,
        // whatever queue entry shares its text.
        if let Some(harness_only_diff) = harness_diff.as_ref() {
            for line in agent_doc_prompt_contract::collect_added_diff_lines(harness_only_diff) {
                scope.keep_in_scope(
                    &agent_doc_queue::document_queue::normalized_queue_line_for_match(&line),
                );
            }
        }
        let undrained_queue_lines = &scope.undrained;
        let unscoped = agent_doc_prompt_contract::prompt_requests_backlog_work(
            &prompt_targets,
            &added_diff_lines,
            &frontmatter_prompt_presets,
        );
        let scoped = unscoped
            && agent_doc_prompt_contract::prompt_requests_backlog_work(
                &agent_doc_queue::capture_scope::without_undrained_queue_lines(
                    &prompt_targets,
                    undrained_queue_lines,
                ),
                &agent_doc_queue::capture_scope::without_undrained_queue_lines(
                    &added_diff_lines,
                    undrained_queue_lines,
                ),
                &frontmatter_prompt_presets,
            );
        if unscoped && !scoped {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "preflight_backlog_capture_scoped_out file={} undrained_queue_lines={} reason=undrained_queue_heads_only (#capturegatedispatched)",
                    file.display(),
                    undrained_queue_lines.len()
                ),
            );
        }
        let heads = if scoped {
            // Name each head as the live head a mid-cycle claim will hold: queue
            // maintenance may have promoted a free-text head into `do [#id]`.
            let heads = agent_doc_queue::capture_scope::promoted_head_texts(
                &scope.heads_behind_requirement(
                    &prompt_targets,
                    &added_diff_lines,
                    |targets, lines| {
                        agent_doc_prompt_contract::prompt_requests_backlog_work(
                            targets,
                            lines,
                            &frontmatter_prompt_presets,
                        )
                    },
                ),
                &queue_state.free_text_promotions,
            );
            heads
                .into_iter()
                .map(|head| {
                    admission_projection
                        .assignments
                        .iter()
                        .find(|assignment| {
                            agent_doc_queue::queue_claim::claim_identity(&assignment.source_text)
                                == agent_doc_queue::queue_claim::claim_identity(&head)
                        })
                        .map(|assignment| assignment.target_text.clone())
                        .unwrap_or(head)
                })
                .collect()
        } else {
            Vec::new()
        };
        (scoped, heads)
    };
    let explicit_backlog_targets = agent_doc_prompt_contract::explicit_backlog_targets(
        file,
        &prompt_targets,
        &added_diff_lines,
        &frontmatter_prompt_presets,
    )?;
    let explicit_backlog_target_paths = explicit_backlog_targets
        .iter()
        .map(|path| {
            std::fs::canonicalize(path)
                .unwrap_or_else(|_| path.to_path_buf())
                .display()
                .to_string()
        })
        .collect::<Vec<_>>();
    let explicit_backlog_requirements =
        explicit_backlog_target_requirements(file, &source_frontmatter, &explicit_backlog_targets)?;
    let required_explicit_backlog_item_count = if explicit_backlog_requirements.is_empty() {
        0
    } else {
        agent_doc_prompt_contract::required_explicit_backlog_item_count(
            &prompt_targets,
            &added_diff_lines,
            &frontmatter_prompt_presets,
            &prompt_bearing_changes,
        )
    };
    let required_plan_reference_count = agent_doc_prompt_contract::required_plan_reference_count(
        &prompt_targets,
        &added_diff_lines,
        &frontmatter_prompt_presets,
        &prompt_bearing_changes,
    );
    // `#do-id-closeout-open-backlog`: tracked-work ids named by an explicit
    // `do [#id]` directive that are still open in the live backlog must reach a
    // lifecycle outcome before closeout. Record them so `session-check` can fail
    // closed when a directive clears the queue but leaves its target `[ ]`.
    let expect_done_or_gate_ids = {
        if selected_directive_target_ids.is_empty() {
            Vec::new()
        } else {
            let open_backlog: std::collections::HashSet<String> =
                agent_doc_element_backlog::backlog::open_backlog_ids_in_content(
                    &model_source_content,
                )
                .into_iter()
                .collect();
            let synced_queue_ids = queue_state
                .synced_queue_ids
                .iter()
                .cloned()
                .collect::<std::collections::HashSet<String>>();
            agent_doc_queue::queue_directive::filter_expect_done_or_gate_ids(
                &selected_directive_target_ids,
                &open_backlog,
                &synced_queue_ids,
            )
        }
    };
    // Diff heuristic — counts user-added lines (excluding +++ headers).
    let lines_added = diff_result
        .as_ref()
        .map(|d| {
            d.lines()
                .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
                .count()
        })
        .unwrap_or(0);
    let diff_type_str: Option<String> = classification.as_ref().and_then(|c| {
        serde_json::to_value(&c.diff_type)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
    });
    let suggested =
        agent_doc_model_tier::suggested_tier(diff_type_str.as_deref(), lines_added, file);

    let model_switch_name = model_scan.as_ref().and_then(|s| s.model_switch.clone());
    let model_switch_tier = model_scan.as_ref().and_then(|s| s.model_switch_tier);
    let required_tier_value = component_tier.or(frontmatter_tier);
    let effective_tier_value = agent_doc_model_tier::compose_effective_tier(
        model_switch_tier,
        component_tier,
        frontmatter_tier,
        suggested,
    );

    crate::progress::enter("callbacks_and_accretion")?;
    // Step 5: Scan for pending callback requests from other processes.
    // `#preflightcallbackroot`: scan the DOCUMENT's project, never the
    // process cwd's. With the cwd fallback, a preflight run from another
    // checkout (a test harness in the agent-doc worktree, or an agent shell in
    // a sibling repo) opened that checkout's state.db.
    let pending_callbacks = agent_doc_project_root_io::project_root_containing(file)
        .map(|root| {
            agent_doc_callback_io::scan_pending_callbacks(Some(&root.to_string_lossy()))
                .unwrap_or_default()
        })
        .unwrap_or_default();
    if !pending_callbacks.is_empty() {
        eprintln!(
            "[preflight] found {} pending callback(s)",
            pending_callbacks.len()
        );
    }
    warnings.extend(agent_doc_preflight_io::warnings::semantic_completion_warnings(file));

    let agent_model = agent_doc_model_tier::resolve_agent_model(
        frontmatter_model.as_deref(),
        &harness,
        &global_config.model,
    );
    let session_accretion = agent_doc_session_accretion_io::inspect(file)
        .ok()
        .filter(|report| !report.is_healthy());

    crate::progress::enter("read_cut_and_cycle_open")?;
    // Publish one document-scoped read cut before opening a cycle. The hashes
    // identify the exact document/baseline/config observations; every
    // agent-facing field below is read back from this Computed projection.
    let config_cut = format!(
        "harness={harness};effective={effective_tier_value};required={};suggested={suggested};agent_model={}",
        required_tier_value
            .map(|tier| tier.to_string())
            .unwrap_or_default(),
        agent_model.as_deref().unwrap_or_default(),
    );
    let mut preflight_read_facts = PreflightReadFacts {
        document_hash: agent_doc_hash::content_hash(&diff_result_with_current.current),
        baseline_hash: agent_doc_hash::content_hash(&diff_result_with_current.previous),
        config_hash: agent_doc_hash::content_hash(&config_cut),
        diff: diff_result.clone(),
        queue: PreflightQueueProjection {
            prompts: queue_state.queue_prompts.clone(),
            selected_prompts: queue_state.selected_queue_prompts.clone(),
            active: queue_state.queue_active,
            deferred: queue_state.queue_deferred,
            start_at: queue_state.queue_start_at.clone(),
            trigger: queue_state
                .queue_trigger
                .as_ref()
                .and_then(|trigger| serde_json::to_value(trigger).ok()),
            halted: queue_state.queue_halted.clone(),
            paused: queue_state.queue_paused,
            pause_reason: queue_state.queue_pause_reason.clone(),
            drainable_head_count: queue_state.queue_drainable_head_count,
            continuation_required: queue_state.queue_continuation_required,
            continuation_guidance: None,
        },
        tiers: PreflightTierProjection {
            effective: Some(effective_tier_value.to_string()),
            required: required_tier_value.map(|tier| tier.to_string()),
            suggested: Some(suggested.to_string()),
            agent_model: agent_model.clone(),
        },
        claims: claims.clone(),
        related_documents: linked_changes
            .iter()
            .map(|change| PreflightRelatedDocumentProjection {
                path: change.path.clone(),
                summary: change.summary.clone(),
                exists: change.exists,
            })
            .collect(),
        session_accretion: session_accretion
            .as_ref()
            .and_then(|report| serde_json::to_value(report).ok()),
    };
    preflight_reads.observe(preflight_read_facts.clone());
    let controller_project_root = agent_doc_project_root_io::project_root_containing(file)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "preflight reactive projection requires a project root for {}",
                file.display()
            )
        })?;
    // Unit tests run many temporary projects concurrently and intentionally do
    // not launch a separately-installed controller binary. Production normal
    // preflight always takes the controller branch; probes remain actorless.
    let cycle_read_projection = if !controller_projection_enabled {
        preflight_reads.projection()
    } else {
        agent_doc_controller_io::project_controller::ensure_controller_running_for_file(file)?;
        agent_doc_controller_io::project_controller::preflight_read_projection(
            &controller_project_root,
            file,
            &preflight_read_facts,
        )?
    };
    if !cycle_read_projection.current {
        anyhow::bail!(
            "preflight derived read projection is not current for {}",
            file.display()
        );
    }
    preflight_effects.observe_derived_reads_current(true);
    preflight_effects
        .settle(PreflightEffect::BaselineCheckpoint)
        .context("preflight baseline checkpoint effect gate")?;

    // Cycle-open remains exactly-once durable state. It is enabled only after
    // the complete derived read cut and baseline checkpoint signal exist.
    let cycle_open_required =
        !options.probe && !no_changes && slash_command_only_diff_commands.is_none();
    preflight_effects.observe_cycle_open_required(cycle_open_required);
    if !no_changes {
        if let Some(commands) = slash_command_only_diff_commands.as_ref() {
            if !options.probe {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "preflight_slash_command_only_handoff file={} commands={:?}",
                        file.display(),
                        commands
                    ),
                );
            }
            eprintln!(
                "[preflight] slash command diff {:?} is command-only; skipping preflight_started so the harness/supervisor can submit it without an agent-doc response cycle",
                commands
            );
        } else if options.probe {
            // `#preflight-probe-side-effect-free`: a pure inspection probe must
            // not open a `preflight_started` cycle.
            eprintln!("[preflight] probe: skipping preflight_started cycle (inspection only)");
        } else {
            preflight_effects
                .require(PreflightEffect::CycleOpen)
                .context("preflight cycle-open effect gate")?;
            let snap = agent_doc_snapshot_io::load_document_baseline(file).unwrap_or(None);
            let file_content = resolve_current_preflight_document(file, "start_preflight")?;
            let snap_len = snap.as_ref().map(|s| s.len()).unwrap_or(0);
            let file_len = file_content.len();
            agent_doc_controller_io::project_controller::ensure_controller_running_for_file(file)?;
            let preexisting_open_cycle_id =
                agent_doc_cycle_state_io::load_with_closeout_projection(file)?
                    .filter(|state| state.is_open())
                    .map(|state| state.cycle_id);
            let snapshot = snap.as_deref();
            let current = Some(file_content.as_str());
            let opened = agent_doc_cycle_state_io::start_preflight(file, snapshot, current)?;
            if preexisting_open_cycle_id.as_deref() != Some(opened.cycle_id.as_str()) {
                *opened_cycle_id = Some(opened.cycle_id.clone());
            }
            // `#dispatchturnstartreceipt`: this cycle IS a dispatched turn starting,
            // whatever harness or route submitted the trigger. Promote the document's
            // open dispatch receipts from that fact instead of leaving them to the
            // supervisor-only `caller=dispatch` lifecycle edge, which the route
            // dispatch paths never emit — their receipts used to sit unpromoted for the
            // whole 120s pre-turn grace. Non-fatal: a promotion failure must not refuse
            // a turn that is already admitted, and the grace still bounds the receipt.
            match agent_doc_controller_io::project_controller::mark_dispatch_turn_started_for_file(
                file,
            ) {
                Ok(promoted) if promoted > 0 => agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "dispatch_turn_started file={} count={} reason=preflight_started",
                        file.display(),
                        promoted
                    ),
                ),
                Ok(_) => {}
                Err(error) => eprintln!(
                    "[preflight] #dispatchturnstartreceipt turn-start record failed (non-fatal): {error:#}"
                ),
            }
            // The cycle is open. Until this turn's recap is written, keep the
            // previous turn and show that the turn is in progress. Non-fatal:
            // a projection failure must not refuse a turn that is already open.
            if let Err(error) =
                agent_doc_session_check_io::midturn_steering::publish_in_progress_recap_status(
                    file,
                    &file_content,
                    agent_doc_element::recap::IN_PROGRESS_TURN_STATUS,
                )
            {
                eprintln!("[preflight] in-progress recap status skipped (non-fatal): {error:#}");
            }
            // The detached comprehensive worker records newly mirrored ids on
            // this cycle after its authority-checked write lands.
            preflight_effects
                .settle(PreflightEffect::CycleOpen)
                .context("preflight cycle-open effect settlement")?;
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{} file={} snap_len={} file_len={}",
                    OpsLogEvent::PreflightDiffStart,
                    file.display(),
                    snap_len,
                    file_len
                ),
            );
        }
    }
    preflight_effects
        .require_complete()
        .context("preflight effect graph did not reach its terminal projection")?;

    if !options.probe {
        let mut checkpoint_prompt_targets =
            if exchange_prompt_preempts_queue && diff_from_queue_head_only {
                Vec::new()
            } else {
                prompt_targets.clone()
            };
        push_unique_strings(&mut checkpoint_prompt_targets, chat_prompts.clone());
        push_unique_strings(
            &mut checkpoint_prompt_targets,
            absorbed_steering_prompts.clone(),
        );
        let checkpoint_queue_task_id = selected_directive_target_ids.first().map(String::as_str);
        agent_doc_cycle_state_io::record_turn_checkpoint(
            file,
            &checkpoint_prompt_targets,
            checkpoint_queue_task_id,
            checkpoint_queue_task_id,
        )?;
        if chat_turn {
            agent_doc_cycle_state_io::record_chat_prompts(file, &chat_prompts)?;
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "preflight_chat_prompts_carried file={} count={} document_no_changes={} (#chatprompt)",
                    file.display(),
                    chat_prompts.len(),
                    document_no_changes
                ),
            );
        }
        if absorbed_turn
            && let Some(state) = agent_doc_cycle_state_io::record_absorbed_steering_prompts(
                file,
                &absorbed_steering_prompts,
            )?
            && state.is_open()
        {
            // Carried by an admitted cycle: consumed, never carried again.
            agent_doc_session_check_io::absorbed_steering::mark_carried(
                file,
                &absorbed_steering_prompts,
                &state.cycle_id,
            )?;
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "preflight_absorbed_steering_carried file={} cycle={} count={} document_no_changes={} (#steerbaselineabsorb)",
                    file.display(),
                    state.cycle_id,
                    absorbed_steering_prompts.len(),
                    document_no_changes
                ),
            );
        }
    }
    if !options.probe && !no_changes {
        agent_doc_cycle_state_io::record_backlog_capture_requirement(
            file,
            backlog_capture_required,
        )?;
        agent_doc_cycle_state_io::record_backlog_capture_heads(file, &backlog_capture_heads)?;
        agent_doc_cycle_state_io::record_backlog_target_requirements(
            file,
            &explicit_backlog_requirements,
        )?;
        agent_doc_cycle_state_io::record_expect_done_or_gate_ids(file, &expect_done_or_gate_ids)?;
        agent_doc_cycle_state_io::record_required_explicit_backlog_item_count(
            file,
            required_explicit_backlog_item_count,
        )?;
        agent_doc_cycle_state_io::record_required_plan_reference_count(
            file,
            required_plan_reference_count,
        )?;
    }

    crate::progress::enter("owner_pane_detection")?;
    // `#queue-no-stop-unrelated-edit`: compute before owner-pane detection so
    // same-pane recursion signals use only prompt changes that affect this turn.
    // #exchange-active-prompt-marker: once preflight has selected the exact
    // prompt targets for this turn, publish that working state into the live
    // exchange tail. The pure exchange transformation preserves Markdown
    // structure: prose is `❯`-prefixed, headings keep their `#` syntax and
    // carry `❯ 🚧` inside the heading text, and list/fenced regions are never
    // decorated. Probe mode remains side-effect-free.
    let active_exchange_prompt_targets = document_user_intent_prompt_changes
        .iter()
        .filter(|change| change.kind == agent_doc_diff::PromptBearingChangeKind::PromptTarget)
        .map(|change| change.text.clone())
        .collect::<Vec<_>>();
    if !options.probe && !active_exchange_prompt_targets.is_empty() {
        let projection =
            match resolve_current_preflight_document(file, "active_exchange_prompt_marker") {
                Ok(authoritative) => {
                    let marked =
                        agent_doc_element_exchange::mark_active_exchange_prompts_in_progress(
                            &authoritative,
                            &active_exchange_prompt_targets,
                        );
                    project_active_prompt_marker_with(
                        &authoritative,
                        &marked,
                        |expected_current, content| {
                            agent_doc_document_realtime_io::apply_cp_write_through_relay_authority(
                                file,
                                expected_current,
                                content,
                                "active_exchange_prompt_marker",
                            )
                            .map(|write| write.map(|write| write.delivery_converged))
                        },
                    )
                }
                Err(err) => ActivePromptMarkerProjection::SkippedError(err.to_string()),
            };
        let status = match &projection {
            ActivePromptMarkerProjection::Unchanged => "unchanged",
            ActivePromptMarkerProjection::Applied {
                delivery_converged: true,
            } => "applied_acknowledged",
            ActivePromptMarkerProjection::Applied {
                delivery_converged: false,
            } => "applied_ack_pending",
            ActivePromptMarkerProjection::SkippedDetached => "skipped_detached",
            ActivePromptMarkerProjection::SkippedError(_) => "skipped_error",
        };
        let error = match &projection {
            ActivePromptMarkerProjection::SkippedError(error) => {
                format!(" error={error:?}")
            }
            _ => String::new(),
        };
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "active_exchange_prompt_marker_projection file={} targets={} marker=🚧 prefix=❯ status={status} durable_intent=false{error}",
                file.display(),
                active_exchange_prompt_targets.len()
            ),
        );
        if matches!(
            projection,
            ActivePromptMarkerProjection::SkippedDetached
                | ActivePromptMarkerProjection::SkippedError(_)
        ) {
            eprintln!(
                "[preflight] warning: active exchange prompt marker projection {status}; continuing because the marker is transient"
            );
        }
    }
    // `#qgoalstall`: only a prompt authored OUTSIDE the active queue preempts the
    // drain. An operator adding a directive to `agent:queue` under go mode is
    // queueing work, not competing with the queue, and must not stall it.
    // `#chatprompt` (GH #125): a chat prompt is operator intent for this turn.
    // It participates in the queue-preemption decision above, but not the
    // active-prompt marker projection because it is not in the document.
    if !options.probe {
        let selected_free_text_queue_heads = if exchange_prompt_preempts_queue {
            Vec::new()
        } else {
            queue_state
                .selected_queue_prompts
                .iter()
                .filter(|prompt| {
                    agent_doc_queue::queue_response::queue_prompt_text_is_free_text(
                        queue_authoritative_content,
                        prompt,
                    )
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        agent_doc_cycle_state_io::record_selected_free_text_queue_heads(
            file,
            &selected_free_text_queue_heads,
        )?;
        agent_doc_cycle_state_io::record_queue_selection_preempted(
            file,
            exchange_prompt_preempts_queue,
        )?;
    }
    crate::progress::enter("owner_queue_dispatch_projection")?;
    let queue_subagent_dispatch = agent_doc_preflight_io::queue_subagent_dispatch_entries(
        file,
        queue_authoritative_content,
        &pending_queue_subagent_dispatch,
    )?;
    // `#subagentworkpool`: the pool status and, ahead of everything else,
    // claimed heads still owed their spawn + start. Diagnostic projection: a
    // failure is logged and never fails preflight.
    let queue_subagent_pool =
        agent_doc_queue_io::subagent_dispatch::queue_subagent_dispatch_enabled_for_content(
            file,
            queue_authoritative_content,
        )
        .unwrap_or(false)
        .then(|| {
            // `#typingrow`: this text passed preflight's operator-edit
            // quiescence wait, so its free-text heads are already settled.
            agent_doc_queue_io::subagent_pool::pool_refill_for_admitted_content(
                file,
                queue_authoritative_content,
                agent_doc_queue::subagent_pool::PoolRefillTrigger::Plan,
            )
            .map_err(|err| {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "subagent_pool_projection_error file={} error={err:#}",
                        file.display()
                    ),
                );
            })
            .ok()
        })
        .flatten();
    drop(admission_read_scope);
    let exchange_subagent_dispatch = if exchange_prompt_attrs.subagents {
        agent_doc_preflight_io::exchange_subagent_dispatch_entries(&active_exchange_prompt_targets)
    } else {
        Vec::new()
    };
    if !queue_subagent_dispatch.is_empty() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_subagent_dispatch_listed file={} count={}",
                file.display(),
                queue_subagent_dispatch.len()
            ),
        );
    }
    // `#midturn-steering`: seed the cycle-scoped steering watermark from the
    // document this cycle admitted, so the PostToolUse hook can hand the
    // running turn any operator edits made after this point. Best-effort: a
    // seed failure must not refuse an admitted turn, and closeout
    // `session-check` still surfaces exchange steering without it.
    if !options.probe {
        let current_item = if exchange_prompt_preempts_queue {
            None
        } else {
            queue_state.selected_queue_prompts.first().cloned()
        };
        if let Err(err) = seed_midturn_steering(
            file,
            &diff_result_with_current.current,
            current_item.as_deref(),
            midturn_session_presets.clone(),
        ) {
            eprintln!("[preflight] warning: mid-turn steering seed failed (non-fatal): {err:#}");
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "midturn_steering_seed_failed file={} error={err:#}",
                    file.display()
                ),
            );
        }
    }

    // #codex-owned-pane-prompt-miss-followups: surface a structured owner-pane
    // self-invocation contract so Codex guidance can drive an in-pane response
    // cycle. Non-null only under a Codex owner-pane self-invocation with
    // unresolved exchange work (an unanswered prompt or a ready auto-queue head).
    crate::progress::enter("owner_pane_self_invocation")?;
    let owned_pane_self_invocation = {
        // Derive the unresolved prompt from this cycle's diff (prompt-target
        // change) rather than the boundary-keyed exchange detector: preflight's
        // commit has already inserted a trailing boundary, which would hide a
        // freshly-committed prompt from `unresolved_exchange_prompt`.
        // A chat prompt is not an unresolved document prompt: it already
        // reached this very turn through the harness chat.
        let unresolved_prompt = document_user_intent_prompt_changes
            .iter()
            .find(|change| {
                matches!(
                    change.kind,
                    agent_doc_diff::PromptBearingChangeKind::PromptTarget
                )
            })
            .map(|change| change.text.clone());
        let suppress_active_queue_head = exchange_prompt_preempts_queue
            || (!diff_from_queue_head_only
                // Preserve the broad semantic signal here: an independent
                // managed queue edit still suppresses recursive dispatch even
                // though it is intentionally absent from actionable intent.
                && !semantic_prompt_bearing_changes.is_empty()
                && document_user_intent_prompt_changes.is_empty()
                && (prompt_edit_independent_of_active_turn
                    || op_affectedness.as_ref().is_some_and(|affectedness| {
                        !affectedness.turn_affected && !affectedness.classified.is_empty()
                    })));
        match agent_doc_frontmatter_io::session::parse_for_file_with_context(
            &model_source_content,
            file,
            &rc.ssh_context(),
        ) {
            Ok((owner_fm, _)) => match owner_fm.session.as_deref() {
                Some(session_id) => {
                    let agent_name = owner_fm.agent.as_deref().unwrap_or("claude");
                    agent_doc_run_io::detect_owned_pane_self_invocation_with_options(
                        file,
                        session_id,
                        agent_name,
                        unresolved_prompt,
                        agent_doc_workflow::owner_pane_self_invocation::OwnedPaneSelfInvocationOptions {
                            suppress_active_queue_head,
                        },
                    )
                    .unwrap_or(None)
                }
                None => None,
            },
            Err(_) => None,
        }
    };

    crate::progress::enter("pipeline_state")?;
    let pipeline = resolve_pipeline_state(file)?;

    // `#wd40` / `#staleloop-recycle-restart`: a stale route-owned supervisor that
    // can never reach its own recycle boundary during a continuously self-draining
    // session asks the in-session loop to yield. While that request is live, drop
    // `queue_continuation_required` so the loop ends its turn (the idle boundary
    // lets the `execve` recycle fire), and surface the recycle-yield guidance so
    // the agent understands the yield is intentional and resumes after recycle.
    let recycle_yield_pending =
        agent_doc_controller_io::project_controller::supervisor_recycle_yield_pending_for_file(
            file,
        );
    // `#queueblockquoteintent`: do NOT pre-fold the preemption into
    // `raw_required` — a stop with heads remaining must name its reason instead
    // of looking identical to a drained queue.
    // `#focusedfallback`: only a `[focused-cycle]` head is left, which the
    // in-session loop yields to the supervisor. When that supervisor cannot
    // drain it, keep the drain in-session instead of reporting no drainable work
    // (which stopped the loop and handed the head back to the operator). A
    // pending recycle-yield keeps precedence: that recycle is what makes the
    // supervisor ready again.
    let supervisor_fallback = if !options.probe
        && !queue_state.queue_continuation_required
        && queue_state.queue_active == Some(true)
        && !recycle_yield_pending
        && !exchange_prompt_preempts_queue
    {
        agent_doc_queue::queue_continuation::supervisor_only_head_prompt_text_with_presets(
            &model_source_content,
            &agent_doc_frontmatter_io::session::effective_prompt_presets_for_drain(&model_source_content, file),
        )
        .and_then(|head| {
            let readiness =
                agent_doc_controller_io::project_controller::supervisor_drain_readiness_for_doc(
                    file,
                );
            (!readiness.is_ready()).then(|| {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "queue_supervisor_unavailable_fallback source=preflight head_bytes={} supervisor_drain_readiness={} (#focusedfallback)",
                        head.len(),
                        readiness.reason()
                    ),
                );
                readiness
            })
        })
    } else {
        None
    };
    let effective_continuation =
        agent_doc_queue::queue_continuation::effective_continuation_output_with_preemption(
            queue_state.queue_continuation_required || supervisor_fallback.is_some(),
            exchange_prompt_preempts_queue,
            // `#consolepromptdispatch`: the dispatch list is independent of
            // inline preemption. A console prompt must not park it.
            !queue_subagent_dispatch.is_empty(),
            recycle_yield_pending,
            queue_state.queue_pause_reason.as_deref(),
        );
    // `#bgclearpolicy`: queue auto-clear (on by default) hands each item
    // boundary to a ready supervisor, which resets the agent context before it
    // dispatches the next head. The in-session drain therefore ends its turn
    // instead of looping in the same context. Never during a probe, and never
    // when the supervisor cannot take the hand-off (the drain then continues
    // in-session, exactly as with `disable-auto-clear`).
    let queue_auto_clear =
        agent_doc_queue::queue_auto_clear::queue_auto_clear_setting(&model_source_content);
    let auto_clear_yield = if options.probe {
        None
    } else {
        Some(
            agent_doc_queue_io::queue_auto_clear::in_session_auto_clear_yield(
                file,
                &model_source_content,
                effective_continuation.required && supervisor_fallback.is_none(),
            ),
        )
    };
    let queue_auto_clear_yield = auto_clear_yield.is_some_and(|decision| decision.yields);
    if let Some(decision) = auto_clear_yield.filter(|decision| decision.yields) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_auto_clear_yield source=preflight file={} supervisor_drain_readiness={} (#bgclearpolicy)",
                file.display(),
                decision.readiness_reason(),
            ),
        );
    }
    let effective_continuation = agent_doc_queue::queue_continuation::apply_auto_clear_yield(
        effective_continuation,
        queue_auto_clear_yield,
    );
    let queue_continuation_required = effective_continuation.required;
    let queue_continuation_guidance = match supervisor_fallback {
        Some(readiness) => Some(
            agent_doc_queue::queue_continuation::supervisor_unavailable_fallback_guidance(
                readiness.reason(),
            ),
        ),
        None => effective_continuation.guidance,
    }
    .or_else(|| {
        agent_doc_queue::queue_continuation::supervisor_scoped_activation_guidance(
            &model_source_content,
        )
    });
    if supervisor_fallback.is_some() {
        preflight_read_facts.queue.drainable_head_count =
            preflight_read_facts.queue.drainable_head_count.max(1);
    }
    preflight_read_facts.queue.continuation_required = queue_continuation_required;
    preflight_read_facts.queue.continuation_guidance = queue_continuation_guidance.clone();
    preflight_reads.observe(preflight_read_facts.clone());
    let preflight_read_projection = if !controller_projection_enabled {
        preflight_reads.projection()
    } else {
        agent_doc_controller_io::project_controller::preflight_read_projection(
            &controller_project_root,
            file,
            &preflight_read_facts,
        )?
    };

    // `#qstallguard` Layer B: reconcile the continuation-pending projection recorded by
    // the prior clean closeout (session-check). If drainable work remained, the
    // loop did not continue (no fresh drain-owner lease), and no valid stop reason
    // applies, the previous turn STALLED the queue — emit a hard diagnostic instead
    // of letting the silent stall pass. The projection is one-shot: every branch
    // clears it so the diagnostic fires once per stall, not every preflight.
    {
        let file_str = file.to_string_lossy().to_string();
        if let Some(stall_projection) = agent_doc_controller_io::project_controller::queue_drain_stall_continuation_pending_for_file(file)
            .ok()
            .flatten()
        {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let facts = StallFacts {
                continuation_pending_projection: true,
                continuation_required_now: queue_continuation_required,
                recorded_head_in_committed_snapshot:
                    recorded_stall_head_is_in_snapshot(
                        &stall_projection,
                        &diff_result_with_current.previous,
                    ),
                recorded_drainable_head_count: stall_projection.drainable_head_count,
                user_prompt_preempts: !user_intent_prompt_changes.is_empty(),
                queue_stopped: queue_state.queue_active != Some(true)
                    || queue_state.queue_halted.is_some(),
                // `#queuestallloopfalsepositive`: the STALL grace, not the
                // ownership TTL. A healthy self-paced cycle outlives the 90s
                // ownership window, so asking `fresh_loop_drain_owner_lease` here
                // reported every normal drain as a stall.
                loop_is_continuing:
                    agent_doc_queue_io::drain_owner::loop_drain_owner_lease_within_stall_grace(
                        &file_str, now,
                    )
                    .is_some(),
            };
            if let StallVerdict::Stalled(message) = classify_stall(&facts) {
                if !options.probe {
                    agent_doc_ops_log_io::log_op(file, &message);
                }
                warnings.push(PreflightWarning {
                    code: "queue_stall_detected".to_string(),
                    message,
                    document_agent: None,
                    active_harness: None,
                });
            }
            // One-shot: clear the projection on every reconciliation outcome.
            if !options.probe {
                let _ = agent_doc_controller_io::project_controller::clear_queue_drain_stall_continuation_pending_for_file(
                    file,
                    "preflight_reconciled",
                );
            }
        }
    }

    let projected_linked_changes = preflight_read_projection
        .related_documents
        .iter()
        .map(|change| agent_doc_preflight_io::RelatedDocChange {
            path: change.path.clone(),
            summary: change.summary.clone(),
            exists: change.exists,
        })
        .collect();
    let projected_queue_trigger = preflight_read_projection
        .queue
        .trigger
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .context("failed to decode derived preflight queue trigger")?;
    let projected_session_accretion = preflight_read_projection
        .session_accretion
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .context("failed to decode derived preflight session accretion")?;
    let selected_queue_heads = if exchange_prompt_preempts_queue {
        Vec::new()
    } else {
        preflight_read_projection.queue.selected_prompts.clone()
    };
    if !options.probe && !no_changes {
        // `#promptconservation`: never deliver another prompt while an earlier
        // harness-owned operation still lacks its exact adapter result.
        agent_doc_cycle_state_io::inline_effect::ensure_no_unresolved_before_prompt(file)?;
        // Bind the before observation to the same ordered submissions the
        // harness receives, including the ancestry of repeated nested rows.
        agent_doc_queue_io::address_effect::capture_before_execution(
            file,
            agent_doc_queue::queue_response::submitted_prompts_for_heads(
                queue_authoritative_content,
                &selected_queue_heads,
            ),
        )?;
    }
    // `#qheadannotation`: surface operator text appended to a selected `do [#id]`
    // head as a typed directive instead of leaving it buried in the head string.
    let queue_head_annotations =
        agent_doc_queue::queue_head_annotation::queue_head_annotations(&selected_queue_heads);
    let selected_queue_prompts =
        agent_doc_queue::queue_response::submitted_prompts_with_context_for_heads(
            queue_authoritative_content,
            &selected_queue_heads,
        );
    // `#noopnamefault`: a bare `no_changes: true` left the agent to guess why
    // nothing ran, and it told an operator with a live, synced editor to "save
    // the file". Name the source preflight read and any stopped-queue items.
    let mut no_changes_explanation = no_changes.then(|| {
        let read_source =
            match agent_doc_document_realtime_io::try_resolve_current_doc_from_file_with_source(
                file,
                "no_changes_explanation",
            ) {
                Ok(read) => NoChangesReadSource::from_read(
                    read.authority == agent_doc_document_realtime::DocAuthority::EditorBuffer,
                    read.reason,
                ),
                Err(_) => NoChangesReadSource::Disk,
            };
        explain_no_changes(NoChangesFacts {
            read_source,
            content: &diff_result_with_current.current,
            queue_active: preflight_read_projection.queue.active,
            queue_deferred: preflight_read_projection.queue.deferred,
            queue_halted: preflight_read_projection.queue.halted.as_deref(),
            queue_controller_paused: preflight_read_projection.queue.paused,
            claimed_queue_items: &queue_state.claimed_queue_heads,
        })
    });
    if let Some(explanation) = no_changes_explanation.as_mut()
        && let Ok(Some(plan)) = agent_doc_queue_io::subagent_dispatch::queue_attr_subagent_plan(
            file,
            queue_authoritative_content,
        )
        && !plan.held.is_empty()
    {
        let listed = plan
            .held
            .iter()
            .map(|item| format!("`{item}`"))
            .collect::<Vec<_>>()
            .join(", ");
        explanation.guidance.push_str(&format!(
            " Subagent prompts waiting for a worker (#unclaimedprompt): {listed}. Each waits \
             because its pool has no free slot, an `after=` predecessor is still open, or a \
             second release-class follow-up is already in flight. The next check offers a head \
             when a slot frees. Do not answer them inline."
        ));
    }
    let rule_layers = rule_layers(file, queue_authoritative_content);
    let agent_doc_principles::Composition {
        rules: agent_rules,
        principles,
        // `#firstprinciplesfactlist`: premise_rederive reads the facts from
        // the same layers through the same `rederive::compose_facts`; their
        // issues are in `issues` and become preflight warnings below.
        facts: _,
        issues: principle_issues,
    } = agent_doc_principles::compose(&rule_layers);
    let agent_rules_guidance = agent_doc_element::rules::agent_rules_guidance(&agent_rules);
    let principles_guidance = agent_doc_principles::principles_guidance(&principles);
    // `#firstprinciplesrederive`: the stored premise digests advance only
    // when a turn starts, so a principle edited on its own (which starts no
    // turn) is still reported on the next turn that runs.
    let premise_rederive = agent_doc_preflight_io::premise_rederive::premise_rederive(
        file,
        &principles,
        &rule_layers,
        agent_doc_preflight_io::premise_rederive::stored_derivations(
            file,
            queue_authoritative_content,
        ),
        !options.probe && (!no_changes || !selected_queue_heads.is_empty()),
    );
    warnings.extend(principle_issues.into_iter().map(|issue| PreflightWarning {
        code: issue.code.to_string(),
        message: format!("{} ({})", issue.message, issue.source),
        document_agent: None,
        active_harness: None,
    }));
    // `#decisionsearchmenu`: when this turn is about to ask the operator
    // something, hand the agent the lookup commands so it searches the
    // recorded answers instead of re-asking.
    let decision_lookup_menu = {
        let prompts: Vec<&str> = selected_queue_prompts
            .iter()
            .map(String::as_str)
            .chain(
                user_intent_prompt_changes
                    .iter()
                    .map(|change| change.text.as_str()),
            )
            .collect();
        answer_ledger_report.lookup_menu(&file.display().to_string(), &prompts)
    };
    let places: Vec<_> = place_assessment
        .visible()
        .into_iter()
        .filter(|contract| !contract.prompt.trim().is_empty())
        .collect();
    // No structured focus id is in hand here. Prompt text and queue lines are
    // not scanned for `#` tokens; unknown focus stays on-task.
    let behavior_contract = Some(
        agent_doc_session_check_io::behavior_contract::preflight_view(
            file,
            initial_frontmatter
                .agent
                .as_deref()
                .unwrap_or("unspecified"),
            None,
            None,
            None,
        ),
    );
    let output = PreflightOutput {
        warnings,
        layout_issues,
        recovered,
        committed,
        response_contract,
        claims: preflight_read_projection.claims.clone(),
        diff: preflight_read_projection.diff.clone(),
        no_changes,
        no_changes_explanation,
        linked_changes: projected_linked_changes,
        diff_type: diff_type_str.clone().or_else(|| {
            if !document_no_changes {
                None
            } else if chat_turn {
                Some(agent_doc_prompt_contract::chat_prompt::CHAT_PROMPT_DIFF_TYPE.to_string())
            } else if absorbed_turn {
                Some(
                    agent_doc_session_check_io::absorbed_steering::ABSORBED_STEERING_DIFF_TYPE
                        .to_string(),
                )
            } else if place_turn {
                Some(agent_doc_document::place::PLACE_DIFF_TYPE.to_string())
            } else {
                None
            }
        }),
        diff_type_reason: classification.map(|c| c.diff_type_reason),
        annotated_diff,
        semantic_diff,
        turn_scope,
        op_affectedness,
        user_intent_prompt_changes,
        chat_prompts,
        absorbed_steering_prompts,
        inline_annotations,
        slash_commands,
        builtin_commands,
        orchestration_request,
        prompt_presets_requested,
        prompt_preset_expansions,
        explicit_backlog_targets: explicit_backlog_target_paths,
        effective_tier: preflight_read_projection.tiers.effective.clone(),
        required_tier: preflight_read_projection.tiers.required.clone(),
        suggested_tier: preflight_read_projection.tiers.suggested.clone(),
        model_switch: model_switch_name,
        model_switch_tier: model_switch_tier.map(|t| t.to_string()),
        pending_callbacks,
        owned_pane_self_invocation,
        env: frontmatter_env,
        backlog_reordered,
        backlog_gated_count,
        review_count: pending_report.review_count,
        review_gated_count: pending_report.review_gated_count,
        gate_verify: gate_verify_results,
        todo_signals: answer_ledger_report.without_closed_todos(&pending_report.todo_signals),
        status_sync,
        status_sync_revert_guidance: status_sync_revert
            .as_ref()
            .map(agent_doc_document::status_projection::render_status_sync_revert),
        status_sync_revert,
        places_guidance: (!places.is_empty())
            .then(|| agent_doc_document::place::PLACES_GUIDANCE.to_string()),
        places,
        agent_rules,
        agent_rules_guidance,
        principles,
        principles_guidance,
        premise_changes_guidance: premise_rederive.guidance(),
        premise_changes: premise_rederive.premise_changes,
        derivation_contradictions: premise_rederive.contradictions,
        agent_model: preflight_read_projection.tiers.agent_model.clone(),
        queue_prompts: preflight_read_projection.queue.prompts.clone(),
        selected_queue_prompts,
        queue_relations,
        queue_sync_guidance: (!queue_sync.is_empty())
            .then(|| agent_doc_queue::queue_sync_payload::QUEUE_SYNC_GUIDANCE.to_string()),
        queue_sync,
        exchange_subagent_dispatch_guidance: (!exchange_subagent_dispatch.is_empty())
            .then(|| agent_doc_preflight_io::EXCHANGE_SUBAGENT_DISPATCH_GUIDANCE.to_string()),
        exchange_subagent_dispatch,
        queue_subagent_dispatch_guidance: (!queue_subagent_dispatch.is_empty())
            .then(|| agent_doc_preflight_io::QUEUE_SUBAGENT_DISPATCH_GUIDANCE.to_string()),
        queue_subagent_dispatch,
        queue_subagent_pool,
        queue_head_annotation_guidance:
            agent_doc_queue::queue_head_annotation::queue_head_annotation_guidance(
                &queue_head_annotations,
            ),
        queue_head_annotations,
        answered_decisions_guidance: answer_ledger_report.guidance(),
        decision_lookup_menu,
        answered_decisions: answer_ledger_report.facts,
        possibly_answered: answer_ledger_report.possible,
        answers_recalled_elsewhere: answer_ledger_report.recalled,
        queue_active: preflight_read_projection.queue.active,
        queue_deferred: preflight_read_projection.queue.deferred,
        queue_start_at: preflight_read_projection.queue.start_at.clone(),
        queue_trigger: projected_queue_trigger,
        queue_halted: preflight_read_projection.queue.halted.clone(),
        queue_paused: preflight_read_projection.queue.paused,
        queue_pause_reason: preflight_read_projection.queue.pause_reason.clone(),
        queue_drainable_head_count: preflight_read_projection.queue.drainable_head_count,
        queue_continuation_required: preflight_read_projection.queue.continuation_required,
        queue_continuation_guidance: preflight_read_projection
            .queue
            .continuation_guidance
            .clone(),
        queue_auto_clear,
        queue_auto_clear_yield,
        session_accretion: projected_session_accretion,
        pipeline,
        behavior_contract,
    };

    let json =
        serde_json::to_string_pretty(&output).context("failed to serialize preflight output")?;
    writeln!(writer, "{}", json)?;

    if !options.probe
        && !cfg!(test)
        && let Err(error) = (|| -> Result<()> {
            // Bind the child to the settled foreground cut, including any
            // bounded pre-admission projection performed after the initial
            // read facts were captured. The child must never reinterpret a
            // later operator edit as work from this admission.
            let admitted_content =
                agent_doc_document_realtime_io::try_resolve_current_document_with_source(
                    file,
                    "background_queue_maintenance_dispatch_cut",
                )?
                .into_content();
            let admitted_hash = agent_doc_hash::content_hash(&admitted_content);
            crate::spawn_background_queue_maintenance(
                file,
                no_changes && !committed,
                &admitted_hash,
            )?;
            Ok(())
        })()
    {
        // Admission is already complete and its exact authoritative cut is in
        // `output`; a launch failure cannot retroactively make that read false.
        // Keep the failure loud and durable so the next controller/preflight
        // tick can retry comprehensive maintenance.
        eprintln!("[preflight] background queue maintenance was not dispatched: {error:#}");
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "queue_maintenance_background_dispatch_failed file={} error={}",
                file.display(),
                format!("{error:#}").replace('\n', " | "),
            ),
        );
    }

    Ok(())
}

/// Composed `agent_rules` and `principles` (`#firstprinciples`) for one turn.
///
/// Layers, farthest first: the global principles file
/// ([`agent_doc_config::global_principles_path`], principles only), every
/// ancestor `.agent-doc/project.md`, farthest first, then `session_content`.
///
/// The project walk matches project frontmatter defaults: from the nearest
/// project root through ceiling-bounded ancestors. A nested `.git` does not
/// stop the walk. When `file` is one of those project files, the session
/// content is the only copy of that file. A missing file contributes nothing.
/// A file that cannot be read, or whose component markers do not parse,
/// contributes nothing and does not fail preflight: preset resolution still
/// fail-closes on its own read of the same file.
fn assess_document_places(
    file: &std::path::Path,
    content: &str,
) -> Result<agent_doc_document::place::PlaceAssessment, agent_doc_document::place::PlaceFault> {
    let answers = match agent_doc_snapshot_io::load_place_answers(file) {
        Ok(answers) => answers,
        Err(error) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "place_answers_read_failed file={} error={error:#}",
                    file.display()
                ),
            );
            std::collections::BTreeMap::new()
        }
    };
    agent_doc_document::place::assess(content, &answers)
}

fn remember_place_seeds(
    file: &std::path::Path,
    assessment: &agent_doc_document::place::PlaceAssessment,
) {
    if assessment.seed.is_empty() {
        return;
    }
    let updates = assessment
        .seed
        .iter()
        .map(|seed| {
            (
                seed.id.clone(),
                agent_doc_document::place::PlaceAnswer {
                    prompt_hash: seed.prompt_hash.clone(),
                    output: seed.output.clone(),
                },
            )
        })
        .collect();
    if let Err(error) = agent_doc_snapshot_io::record_place_answers(file, &updates) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "place_seed_record_failed file={} error={error:#}",
                file.display()
            ),
        );
    }
}

fn place_fault(
    file: &std::path::Path,
    fault: agent_doc_document::place::PlaceFault,
) -> anyhow::Error {
    match fault {
        agent_doc_document::place::PlaceFault::Structure(message) => anyhow::anyhow!(
            "{message}\nRecovery [place_structure]: agent-doc place repair {} \
             (repairs place:out delimiters inside agent:place only; editor-aware, safe while the document is open)",
            file.display()
        ),
        agent_doc_document::place::PlaceFault::Contract(message) => {
            anyhow::anyhow!("invalid agent:place contract: {message}")
        }
    }
}

pub fn composed_rules_and_principles(
    file: &Path,
    session_content: &str,
) -> agent_doc_principles::Composition {
    agent_doc_principles::compose(&rule_layers(file, session_content))
}

/// The rule layers [`composed_rules_and_principles`] composes, farthest first.
/// `#firstprinciplesrederive` also reads fact items from them.
pub fn rule_layers(file: &Path, session_content: &str) -> Vec<agent_doc_principles::Layer> {
    use agent_doc_principles::{Layer, PrincipleScope};
    let mut layers = Vec::new();
    if let Some(global) = global_principles_path()
        && !same_file(file, &global)
        && let Some(rules) = read_rules_file(&global)
    {
        layers.push(Layer {
            scope: PrincipleScope::Global,
            source: global.display().to_string(),
            rules,
        });
    }
    for project_md in project_rule_files(file) {
        if let Some(rules) = read_rules_file(&project_md) {
            layers.push(Layer {
                scope: PrincipleScope::Project,
                source: project_md.display().to_string(),
                rules,
            });
        }
    }
    layers.push(Layer {
        scope: PrincipleScope::Document,
        source: file.display().to_string(),
        rules: agent_doc_element::rules::rules_from_document(session_content),
    });
    layers
}

/// Every existing ancestor `.agent-doc/project.md` other than `file`, farthest first.
fn project_rule_files(file: &Path) -> Vec<PathBuf> {
    let Some(nearest_root) = agent_doc_project_root_io::project_root_containing(file) else {
        return Vec::new();
    };
    agent_doc_fs::ancestors_within_root_ceiling(&nearest_root)
        .into_iter()
        .rev()
        .map(|root| root.join(".agent-doc").join("project.md"))
        .filter(|project_md| !same_file(file, project_md) && project_md.is_file())
        .collect()
}

fn read_rules_file(path: &Path) -> Option<Vec<String>> {
    if !path.is_file() {
        return None;
    }
    match std::fs::read_to_string(path) {
        Ok(text) => Some(agent_doc_element::rules::rules_from_document(&text)),
        Err(error) => {
            eprintln!(
                "[preflight] agent:rules: could not read {}: {error}",
                path.display()
            );
            None
        }
    }
}

#[cfg(not(test))]
fn global_principles_path() -> Option<PathBuf> {
    Some(agent_doc_config::global_principles_path())
}

// Unit tests never read the operator's real global principles file; a test
// that needs one installs it with `with_global_principles_path`.
#[cfg(test)]
thread_local! {
    static GLOBAL_PRINCIPLES_PATH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn global_principles_path() -> Option<PathBuf> {
    GLOBAL_PRINCIPLES_PATH.with(|path| path.borrow().clone())
}

#[cfg(test)]
fn with_global_principles_path<T>(path: &Path, body: impl FnOnce() -> T) -> T {
    GLOBAL_PRINCIPLES_PATH.with(|cell| *cell.borrow_mut() = Some(path.to_path_buf()));
    let result = body();
    GLOBAL_PRINCIPLES_PATH.with(|cell| *cell.borrow_mut() = None);
    result
}

fn same_file(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn recorded_stall_head_is_in_snapshot(
    projection: &agent_doc_state_backbone::QueueDrainStallProjection,
    committed_snapshot: &str,
) -> bool {
    let Some(recorded_head_sha256) = projection.head_sha256.as_deref() else {
        // Legacy projections did not carry head identity. Fail closed: they
        // cannot prove that a newly visible head belonged to the blamed cycle.
        return false;
    };
    agent_doc_queue::queue_continuation::live_queue_head_texts(committed_snapshot)
        .unwrap_or_default()
        .iter()
        .any(|head| agent_doc_hash::content_hash(head) == recorded_head_sha256)
}

/// Item budget that keeps `agent:review` legible, mirrored by the generated
/// instruction surfaces ("keep `agent:review` small (target < 10)").
///
/// The preflight nag below is measured against this number because the migration
/// it recommends only MOVES items: it can satisfy the component-placement rule
/// while breaking the budget rule.
const REVIEW_LEGIBILITY_TARGET: usize = 10;

/// Build the `legacy_gated_in_backlog` warning text.
///
/// `#review-migrate-gated`: a gated `[/]` item living in `agent:backlog` really is
/// misplaced, but `agent-doc migrate` relocates EVERY one of them into
/// `agent:review` — which on a document carrying a long legacy tail pushes review
/// far past its legibility budget. Nagging for that every cycle asks the agent to
/// trade one stated rule for another with no way to satisfy both, so the warning
/// has to name the consequence and the triage-first remedy instead of repeating a
/// bare command. Below the budget the migration is simply correct, and the
/// warning stays short.
/// Seed the `#midturn-steering` watermark for the cycle preflight just opened.
fn seed_midturn_steering(
    file: &Path,
    admitted_document: &str,
    current_item: Option<&str>,
    session_presets: Vec<String>,
) -> Result<()> {
    let Some(cycle) = agent_doc_cycle_state_io::load_with_closeout_projection(file)? else {
        return Ok(());
    };
    if !matches!(cycle.phase, agent_doc_turn::CyclePhase::PreflightStarted) {
        return Ok(());
    }
    agent_doc_session_check_io::midturn_steering::seed_for_cycle(
        file,
        &cycle.cycle_id,
        admitted_document,
        current_item,
        session_presets,
    )
}

fn legacy_gated_in_backlog_message(
    gated_in_backlog: usize,
    review_count: usize,
    file_display: &str,
) -> String {
    let projected_review = review_count.saturating_add(gated_in_backlog);
    if projected_review <= REVIEW_LEGIBILITY_TARGET {
        return format!(
            "{gated_in_backlog} gated item(s) still live in agent:backlog; run \
             `agent-doc migrate {file_display}` to move them into agent:review."
        );
    }
    format!(
        "{gated_in_backlog} gated item(s) still live in agent:backlog. \
         `agent-doc migrate {file_display}` would move all of them into agent:review, taking it \
         from {review_count} to {projected_review} items — past the {REVIEW_LEGIBILITY_TARGET}-item \
         legibility target, so running it now trades one rule for another. Triage the gated items \
         first: `--backlog-ungate <id>` the ones whose blocking condition is stale, `--done <id>` \
         the ones already satisfied, and migrate only what is genuinely blocked."
    )
}

/// `#q-e9483473162d`: production admission leaves the document reconcile passes
/// (todo-id backfill, answer-ledger closures and stamps, moot-decision prune,
/// external blocker settlement, the lossless shadow audit) to the detached
/// maintenance worker it dispatches after the contract
/// (`agent_doc_preflight_io::admission_reconcile`). Unit tests never launch
/// that worker (the dispatch below is cfg-gated), so they keep the passes
/// inline.
const DEFER_ADMISSION_RECONCILE: bool = !cfg!(test);

fn commit_previous_cycle_for_preflight(file: &Path) -> Result<bool> {
    match agent_doc_commit_io::commit(file) {
        Ok(did_commit) => Ok(did_commit),
        Err(err)
            if preflight_commit_error_is_live_editor_pending(&err)
                && !agent_doc_git_io::status::focused_tracked_file_modified(file)? =>
        {
            eprintln!(
                "[preflight] commit: live editor convergence pending but focused file is clean; closing no-op cycle from disk authority"
            );
            agent_doc_commit_io::commit_for_authority(file, true)
        }
        Err(err) => Err(err),
    }
}

fn preflight_commit_error_is_live_editor_pending(err: &anyhow::Error) -> bool {
    let message = format!("{err:#}");
    message.contains("CRDT relay convergence is still pending")
        || message.contains("editor_sync_pending")
        || message.contains("editor_attached_model_missing")
}

fn retain_preflight_controller_projection(
    file: &Path,
    target: &str,
    expected_current: &str,
    source: &str,
) -> Result<bool> {
    match agent_doc_document_realtime_io::canonicalize_projection_if_current_through_authority(
        file,
        target,
        expected_current,
        source,
    ) {
        Ok(()) => Ok(false),
        Err(err)
            if err
                .downcast_ref::<agent_doc_document_realtime_io::AwaitEditorReplicaNoDiskWrite>()
                .is_some() =>
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{source}_retained file={} target_hash={} driver=lazy_projection",
                    file.display(),
                    agent_doc_hash::content_hash(target),
                ),
            );
            Ok(true)
        }
        Err(err) => Err(err.context(format!(
            "{source}: failed to retain controller projection for {}",
            file.display(),
        ))),
    }
}

fn repair_trailing_component_markers_before_admission(
    file: &Path,
    content: &mut String,
) -> Result<()> {
    let Some(repaired) =
        agent_doc_element::element::repair_trailing_text_after_component_marker(content)
    else {
        return Ok(());
    };
    const SOURCE: &str = "preflight_trailing_component_marker_repair";
    // A separator-only repair must preserve the existing retained response
    // lineage. Its exact CRDT CAS uses the same projection and replica
    // delivery path as other binary-authored editor changes.
    if let Some(receipt) = agent_doc_document_realtime_io::apply_cp_write_through_relay_authority(
        file, content, &repaired, SOURCE,
    )? {
        *content = resolve_current_preflight_document(file, SOURCE)?;
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "{SOURCE} file={} repaired_hash={} current_hash={}",
                file.display(),
                receipt.content_hash,
                agent_doc_hash::content_hash(content),
            ),
        );
    }
    Ok(())
}

fn converge_exact_document_replay_before_preflight(file: &Path) -> Result<(String, Option<usize>)> {
    let current = resolve_current_preflight_document(file, "exact_document_replay_check")?;
    let Some(replay) =
        agent_doc_document_realtime::write_policy::coalesce_exact_document_replay(&current)
    else {
        return Ok((current, None));
    };
    let copies = replay.copies;
    let canonical = replay.canonical.to_string();
    eprintln!(
        "[preflight] coalescing {copies} whole-document replay projections through CRDT while retaining monotonic live additions"
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "preflight_exact_document_replay action=coalesce transport=crdt copies={} replay_len={} canonical_len={} replay_hash={} canonical_hash={}",
            copies,
            current.len(),
            canonical.len(),
            agent_doc_hash::content_hash(&current),
            agent_doc_hash::content_hash(&canonical),
        ),
    );
    let retained = retain_preflight_controller_projection(
        file,
        &canonical,
        &current,
        "preflight_exact_document_replay",
    )?;
    let converged = resolve_current_preflight_document(file, "exact_document_replay_converged")?;
    anyhow::ensure!(
        agent_doc_document_realtime::write_policy::coalesce_exact_document_replay(&converged)
            .is_none(),
        "exact whole-document replay remained after CRDT convergence"
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "preflight_exact_document_replay action={} transport=crdt driver=lazy_projection copies={} canonical_len={} canonical_hash={}",
            if retained { "retained" } else { "converged" },
            copies,
            converged.len(),
            agent_doc_hash::content_hash(&converged),
        ),
    );
    Ok((converged, Some(copies)))
}

#[cfg(test)]
mod projection_pass_guard {
    /// `#preflightdeadline`: preflight's session-check, commit and closeout
    /// entry points each opened (and dropped) their own projection pass, so
    /// one unchanged document was re-resolved once per entry point within a
    /// single run (`pass=uninstalled` in ops.log for `session-check:*` guards
    /// reached from preflight). Like `closeout_pass_guard`, this is guarded
    /// structurally: an unwrapped run is merely slower, never wrong, which is
    /// exactly why a behavioural test cannot see it.
    #[test]
    fn the_preflight_run_opens_one_projection_pass_for_every_nested_entry_point() {
        let source = include_str!("run.rs");
        let body = source
            .split_once("\n#[cfg(test)]\nmod projection_pass_guard")
            .map(|(before, _)| before)
            .unwrap_or(source);
        let entry = "pub fn run_with_options_to_writer(";
        let start = body
            .find(entry)
            .unwrap_or_else(|| panic!("entry point `{entry}` moved or was renamed"));
        let window = &body[start..(start + 1400).min(body.len())];
        assert!(
            window.contains("with_current_document_projection_pass(")
                && window.contains("run_with_options_to_writer_in_pass("),
            "`{entry}` must run the whole preflight inside one projection pass"
        );
    }
}

/// GH #127: the bounded cross-document sweep. See `agent_doc_preflight_io::sweep`.
fn cross_document_sweep(file: &Path) {
    let canonical = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let Some(root) = agent_doc_project_root_io::project_root_containing(&canonical) else {
        return;
    };
    let Ok(registry) = agent_doc_session_registry_io::load_in(&root) else {
        return;
    };
    let candidates: Vec<PathBuf> = registry
        .iter()
        .filter_map(|(registry_key, entry)| {
            let tracked_file = if entry.file.trim().is_empty() {
                registry_key.as_str()
            } else {
                entry.file.as_str()
            };
            if tracked_file.trim().is_empty() {
                return None;
            }
            let path = Path::new(tracked_file);
            let joined = if path.is_absolute() {
                path.to_path_buf()
            } else {
                root.join(path)
            };
            let doc_path = std::fs::canonicalize(&joined).unwrap_or(joined);
            // The admitting document was already committed in step 2.
            (doc_path != canonical && doc_path.exists()).then_some(doc_path)
        })
        .collect();
    if candidates.is_empty() {
        return;
    }
    let ordered = order_from_cursor(candidates, load_sweep_cursor(&root).as_deref());
    let budget = current_sweep_budget();
    let current_owner = current_sweep_owner(file, &root, &registry, &canonical);
    let outcome = run_bounded_sweep(ordered, budget, |doc_path| {
        // State.db is the only lifecycle/baseline authority. Commit is
        // idempotent, so inspect every live sibling document instead of
        // consulting a snapshot-sidecar mtime as a hidden phase signal.
        let sibling_owner = sweep_owner_for_doc(file, &root, &registry, doc_path);
        sweep_sibling(file, current_owner.as_ref(), sibling_owner, doc_path)
    });
    store_sweep_cursor(&root, outcome.deferred.first().map(PathBuf::as_path));
    if let Some(next) = outcome.deferred.first() {
        eprintln!(
            "[preflight] sweep: budget {}ms spent after {} sibling(s); deferred {} to the next sweep",
            outcome.budget.as_millis(),
            outcome.visited,
            outcome.deferred.len()
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "preflight_sweep_deferred file={} visited={} deferred={} next={} budget_ms={} elapsed_ms={} (GH #127)",
                file.display(),
                outcome.visited,
                outcome.deferred.len(),
                next.display(),
                outcome.budget.as_millis(),
                outcome.elapsed.as_millis()
            ),
        );
    }
}

/// One sibling of the bounded sweep. Returns `false` when the sweep deadline
/// ran out before the sibling could be decided, so it is deferred.
fn sweep_sibling(
    file: &Path,
    current_owner: Option<&agent_doc_preflight_io::sweep::SweepOwner>,
    sibling_owner: Option<agent_doc_preflight_io::sweep::SweepOwner>,
    doc_path: &Path,
) -> bool {
    // An owner lookup the sweep deadline cut short reads as "unknown"; never
    // commit on it (that would bypass the foreign-owner guard).
    if sweep_deadline_exhausted() {
        return false;
    }
    if log_and_skip_foreign_owned_sweep_if_needed(
        file,
        doc_path,
        current_owner,
        sibling_owner.as_ref(),
    ) {
        return true;
    }
    // Guard: don't sweep-commit if the document has user additions
    // that the agent hasn't responded to yet. For inline mode this
    // checks ## User / ## Assistant blocks; for template mode it
    // falls through to a content-equality check.
    if let (Ok(Some(baseline_content)), Ok(doc_content)) = (
        agent_doc_snapshot_io::load_document_baseline(doc_path),
        std::fs::read_to_string(doc_path),
    ) && !agent_doc_diff::is_stale_snapshot(&baseline_content, &doc_content)
    {
        // Not a stale inline snapshot — check content equality
        // (covers template mode where is_stale_snapshot always returns false)
        let snap_stripped = agent_doc_diff::strip_comments(&baseline_content);
        let doc_stripped = agent_doc_diff::strip_comments(&doc_content);
        if snap_stripped.trim() != doc_stripped.trim() {
            eprintln!(
                "[preflight] sweep: skipping {} (unresponded user content)",
                doc_path.display()
            );
            return true;
        }
    }
    // Freshness gate: skip if another session committed this doc
    // within the last 5s. This is a valid fast-path — a
    // concurrent commit that just ran will have advanced HEAD's
    // commit time, so we avoid re-spawning git (~10ms) for
    // nothing. The gate only closes races when paired with Git's
    // index lock and HEAD update-ref compare-and-swap in
    // git::commit (there is no bespoke commit flock; #lazily-hot-path).
    let fresh = agent_doc_git_io::revision::last_commit_mtime(doc_path)
        .ok()
        .flatten()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|e| e.as_secs() < 5);
    if fresh {
        eprintln!(
            "[preflight] sweep: skipping {} (committed <5s ago)",
            doc_path.display()
        );
        return true;
    }
    match agent_doc_commit_io::commit(doc_path) {
        Ok(true) => {
            eprintln!("[preflight] sweep: committed {}", doc_path.display())
        }
        Ok(false) => {
            eprintln!("[preflight] sweep: clean {}", doc_path.display())
        }
        Err(e) => eprintln!(
            "[preflight] sweep: warning for {}: {}",
            doc_path.display(),
            e
        ),
    }
    true
}

#[cfg(test)]
mod tests {
    #![allow(unused_imports)]
    use super::*;
    use agent_doc_document_realtime::write_policy::ipc_snapshot_would_absorb_live_prompt_drift_after_preflight;
    use agent_doc_preflight_io::run_queue_maintenance;
    use std::io::Write;
    use std::process::Command;
    use tempfile::TempDir;

    fn logical_state_rows(root: &Path) -> Vec<String> {
        let conn = agent_doc_sqlite::state_store::open_state_db(root).unwrap();
        let tables = {
            let mut stmt = conn
                .prepare(
                    "SELECT name FROM sqlite_schema \
                     WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
                )
                .unwrap();
            stmt.query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<_>>()
        };
        let mut rows = Vec::new();
        for table in tables {
            let quoted_table = format!("\"{}\"", table.replace('"', "\"\""));
            let columns = {
                let mut stmt = conn
                    .prepare(&format!("PRAGMA table_info({quoted_table})"))
                    .unwrap();
                stmt.query_map([], |row| row.get::<_, String>(1))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect::<Vec<_>>()
            };
            if columns.is_empty() {
                continue;
            }
            let encoded_columns = columns
                .iter()
                .map(|column| {
                    let quoted = format!("\"{}\"", column.replace('"', "\"\""));
                    format!("typeof({quoted}) || ':' || quote({quoted})")
                })
                .collect::<Vec<_>>()
                .join(" || '|' || ");
            let mut stmt = conn
                .prepare(&format!("SELECT {encoded_columns} FROM {quoted_table}"))
                .unwrap();
            rows.extend(
                stmt.query_map([], |row| row.get::<_, String>(0))
                    .unwrap()
                    .map(Result::unwrap)
                    .map(|row| format!("{table}|{row}")),
            );
        }
        rows.sort();
        rows
    }

    fn await_controller_bootstrap_receipt(root: &Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if agent_doc_controller_io::project_controller::read_foreign_bootstrap(root)
                .unwrap()
                .is_some()
            {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "controller bootstrap receipt did not settle"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn terminal_proof_contention_precedes_actor_projection_cycle_and_document_effects() {
        let _env_lock = agent_doc_test_support::env_lock();
        let temp = setup_project();
        let content = "---\nagent_doc_format: template\n---\n\n<!-- agent:exchange -->\n### Re: Prompt — test\n\nAnswer.\n<!-- /agent:exchange -->\n";
        let file = write_committed_doc(temp.path(), "session.md", content, "response", None);
        agent_doc_cycle_state_io::start_preflight(&file, Some(content), Some(content)).unwrap();
        agent_doc_capture_io::capture_response(
            &file,
            "<!-- patch:exchange -->\n### Re: Prompt — test\n\nAnswer.\n<!-- /patch:exchange -->",
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &file,
            "commit_success",
            Some(content),
            Some(content),
        )
        .unwrap();
        assert!(matches!(
            agent_doc_session_check_io::inspect(
                &file,
                &agent_doc_closeout_runtime_io::session_check_effects(),
            )
            .unwrap(),
            agent_doc_session_check_io::SessionCheckStatus::Ok(_)
        ));
        let before_document = std::fs::read_to_string(&file).unwrap();
        let before_snapshot = agent_doc_snapshot_io::load_document_baseline(&file).unwrap();
        let before_cycle = agent_doc_cycle_state_io::load_with_closeout_projection(&file).unwrap();
        let before_capture = agent_doc_capture_io::load_active(&file).unwrap();

        let marker = temp.path().join("terminal-proof-inspected.marker");
        let release = temp.path().join("terminal-proof-inspected.release");
        unsafe {
            std::env::set_var(
                "AGENT_DOC_TEST_TERMINAL_PROOF_AFTER_INSPECTION_MARKER",
                &marker,
            );
            std::env::set_var(
                "AGENT_DOC_TEST_TERMINAL_PROOF_AFTER_INSPECTION_RELEASE",
                &release,
            );
        }
        let proof_file = file.clone();
        let proof =
            std::thread::spawn(move || record_preflight_terminal_closeout_proof(&proof_file, true));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for terminal proof inspection barrier"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _incumbent =
            agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&file).unwrap();
        std::fs::write(&release, b"release").unwrap();
        let error = proof.join().unwrap().unwrap_err();
        unsafe {
            std::env::remove_var("AGENT_DOC_TEST_TERMINAL_PROOF_AFTER_INSPECTION_MARKER");
            std::env::remove_var("AGENT_DOC_TEST_TERMINAL_PROOF_AFTER_INSPECTION_RELEASE");
        }
        assert!(error.to_string().contains("queue mutation deferred"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before_document);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&file).unwrap(),
            before_snapshot
        );
        assert_eq!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&file).unwrap(),
            before_cycle
        );
        assert_eq!(
            agent_doc_capture_io::load_active(&file).unwrap(),
            before_capture
        );
    }

    #[test]
    fn terminal_proof_read_only_cut_does_not_tombstone_a_removed_claim() {
        let temp = setup_project();
        let claimed = "release claimed work";
        let baseline = format!(
            "---\nagent_doc_format: template\nagent_doc_steering_debounce_ms: 0\n---\n\n<!-- agent:exchange -->\nPrompt.\n\n### Re: prior\n\nAnswer.\n<!-- /agent:exchange -->\n\n<!-- agent:queue go -->\n- current work\n- {claimed}\n<!-- /agent:queue -->\n"
        );
        let file = write_committed_doc(temp.path(), "session.md", &baseline, "initial", None);
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&file, Some(&baseline), Some(&baseline))
                .unwrap();
        agent_doc_session_check_io::midturn_steering::seed_for_cycle(
            &file,
            &cycle.cycle_id,
            &baseline,
            Some("current work"),
            Vec::new(),
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &file,
            "commit_success",
            Some(&baseline),
            Some(&baseline),
        )
        .unwrap();
        // Stage the exact durable claim state directly. The public claim/start
        // transaction also launches a controller projection refresh; letting
        // that unrelated asynchronous setup write race this read-only assertion
        // makes the byte-for-byte ops proof nondeterministic. The pure ledger
        // transitions plus one SQLite upsert are the authoritative state this
        // inspection consumes, and the read-back below is its explicit receipt.
        let now = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let mut seeded_claims = agent_doc_queue::queue_claim::QueueClaimLedger::default();
        assert_eq!(
            seeded_claims.claim(claimed, "subagent:terminal-proof", now, 3600),
            agent_doc_queue::queue_claim::ClaimOutcome::Created,
        );
        let generation = seeded_claims.claims[0].generation;
        seeded_claims
            .start(
                claimed,
                "subagent:terminal-proof",
                "/root/terminal_proof",
                now,
                3600,
                Some(generation),
            )
            .unwrap();
        let document_hash = agent_doc_hash::path_hash(&file).unwrap();
        let conn = agent_doc_sqlite::state_store::open_state_db(temp.path()).unwrap();
        agent_doc_sqlite::state_store::upsert_queue_document_state_in_db(
            &conn,
            &agent_doc_sqlite::state_store::QueueDocumentStateRecord {
                document_hash,
                state_kind: agent_doc_queue::queue_claim::QUEUE_CLAIMS_STATE_KIND.to_string(),
                canonical_path: file.canonicalize().unwrap().to_string_lossy().into_owned(),
                payload_json: serde_json::to_string(&seeded_claims).unwrap(),
                updated_at_secs: now,
            },
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap(),
            seeded_claims,
            "the durable ledger read-back is the claim setup receipt",
        );
        // Keep the committed cycle clean, then publish one real next-turn
        // queue prompt together with the claimed-row removal. The new row
        // makes session-check enter its committed steering classifier; that
        // same classifier must surface the removal as `cancel_claimed_pending` without
        // the read-only pre-guard cut applying its tombstone.
        let deleted = baseline
            .replace("- current work\n", "- current work\n- operator follow-up\n")
            .replace(&format!("- {claimed}\n"), "");
        std::fs::write(&file, &deleted).unwrap();
        let before_claims = agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap();
        let before_receipts = agent_doc_queue_io::claim_release_receipt::load(&file).unwrap();
        let before_document = std::fs::read_to_string(&file).unwrap();
        let ops_path = temp.path().join(".agent-doc/logs/ops.log");
        // Establish the in-process controller and wait for its durable
        // bootstrap receipt before taking the purity cut, so the assertion
        // below compares the session-check transaction rather than an
        // outstanding setup effect.
        agent_doc_controller_io::project_controller::ensure_controller_running_for_file(&file)
            .unwrap();
        await_controller_bootstrap_receipt(temp.path());
        let before_ops = std::fs::read_to_string(&ops_path).unwrap_or_default();
        let before_authority =
            agent_doc_cycle_state_io::load_latest_document_authority(&file).unwrap();
        let before_state = logical_state_rows(temp.path());

        let status = agent_doc_session_check_io::inspect_read_only(
            &file,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap();
        let agent_doc_session_check_io::SessionCheckStatus::SteeringPending(message) = status
        else {
            panic!("committed removed claim must reach steering classification: {status:?}");
        };
        assert!(
            message.contains("dispatch=cancel_claimed_pending "),
            "{message}"
        );
        assert!(message.contains(claimed), "{message}");

        agent_doc_controller_io::project_controller::drain_state_actor_document_authority_handoffs_for_tests(
            temp.path(),
        )
        .unwrap();

        assert_eq!(
            agent_doc_queue_io::queue_claim::load_ledger(&file).unwrap(),
            before_claims,
            "pre-guard terminal proof inspection must not tombstone the claim",
        );
        assert_eq!(
            agent_doc_queue_io::claim_release_receipt::load(&file).unwrap(),
            before_receipts,
            "pre-guard inspection must not create completion/cancellation receipts",
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before_document);
        assert_eq!(
            agent_doc_cycle_state_io::load_latest_document_authority(&file).unwrap(),
            before_authority,
            "terminal steering's explicit disk comparison must not advance authority"
        );
        assert_eq!(
            logical_state_rows(temp.path()),
            before_state,
            "terminal steering's explicit disk comparison must not mutate logical state.db rows"
        );
        assert_eq!(
            std::fs::read_to_string(&ops_path).unwrap_or_default(),
            before_ops,
            "read-only terminal proof inspection must not append ops",
        );
    }

    #[test]
    fn stall_projection_ignores_head_added_after_committed_snapshot() {
        let committed = "<!-- agent:queue go -->\n- ~~do [#old]~~\n<!-- /agent:queue -->\n";
        let projection = agent_doc_state_backbone::QueueDrainStallProjection {
            head_sha256: Some(agent_doc_hash::content_hash("#upgrade")),
            drainable_head_count: 1,
            ..Default::default()
        };

        assert!(!recorded_stall_head_is_in_snapshot(&projection, committed));
    }

    #[test]
    fn stall_projection_recognizes_its_exact_committed_head() {
        let committed = "<!-- agent:queue go -->\n- #upgrade\n<!-- /agent:queue -->\n";
        let projection = agent_doc_state_backbone::QueueDrainStallProjection {
            head_sha256: Some(agent_doc_hash::content_hash("#upgrade")),
            drainable_head_count: 1,
            ..Default::default()
        };

        assert!(recorded_stall_head_is_in_snapshot(&projection, committed));
    }

    /// `#hook-owned-cycle-reentry`: hook provenance must not depend on the
    /// subprocess inheriting a model-specific ambient environment marker.
    #[test]
    fn hook_preflight_carries_explicit_harness_provenance() {
        assert_eq!(
            PreflightInvocation::CodexHook.explicit_harness(),
            Some("codex")
        );
        assert_eq!(
            PreflightInvocation::ClaudeCodeHook.explicit_harness(),
            Some("claude-code")
        );
        assert_eq!(PreflightInvocation::Direct.explicit_harness(), None);
    }

    #[test]
    fn only_hook_event_plus_live_editor_authority_projects_explicit_route() {
        let _lock = agent_doc_test_support::env_lock();
        let temp = TempDir::new().unwrap();
        Command::new("git")
            .current_dir(temp.path())
            .args(["init", "-q"])
            .output()
            .unwrap();
        std::fs::create_dir(temp.path().join(".agent-doc")).unwrap();
        let file = temp.path().join("session.md");
        let content = "live operator cut\n";
        std::fs::write(&file, content).unwrap();

        assert!(!explicit_live_editor_route_pending(
            &file,
            PreflightInvocation::CodexHook
        ));
        agent_doc_test_support::publish_editor_text_via_crdt_relay(
            &file,
            "explicit-route-preflight-test",
            content,
        );
        assert!(explicit_live_editor_route_pending(
            &file,
            PreflightInvocation::CodexHook
        ));
        assert!(explicit_live_editor_route_pending(
            &file,
            PreflightInvocation::ClaudeCodeHook
        ));
        assert!(!explicit_live_editor_route_pending(
            &file,
            PreflightInvocation::Direct
        ));
    }

    #[test]
    fn invoked_structured_preset_emits_required_safe_runbook_load() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir(temp.path().join(".agent-doc")).unwrap();
        std::fs::create_dir(temp.path().join("runbooks")).unwrap();
        std::fs::write(temp.path().join("runbooks/release.md"), "# Release\n").unwrap();
        let file = temp.path().join("session.md");
        let content = "---\npresets:\n  '#release':\n    prompt: release + publish\n    runbook: runbooks/release.md\n---\nBody\n";
        std::fs::write(&file, content).unwrap();
        let (fm, _) = frontmatter::parse(content).unwrap();

        let expansion = prompt_preset_expansion(
            &file,
            "#release",
            fm.prompt_presets.get("#release").unwrap(),
            &fm.prompt_presets,
        )
        .unwrap();
        assert_eq!(expansion.runbook.as_deref(), Some("runbooks/release.md"));
        let instruction = expansion.runbook_load_instruction.unwrap();
        assert!(
            instruction.starts_with("Required: load the runbook"),
            "{instruction}"
        );
        assert!(
            instruction.contains("agent-doc runbook show"),
            "{instruction}"
        );
    }

    #[test]
    fn invoked_preset_rejects_runbook_parent_traversal() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir(temp.path().join(".agent-doc")).unwrap();
        let file = temp.path().join("session.md");
        std::fs::write(&file, "Body\n").unwrap();
        let content = "---\npresets:\n  '#bad':\n    prompt: no\n    runbook: runbooks/../secret.md\n---\nBody\n";
        let (fm, _) = frontmatter::parse(content).unwrap();
        assert!(prompt_preset_expansion(&file, "#bad", "no", &fm.prompt_presets).is_err());
    }

    /// `#review-migrate-gated`: the nag must not push `agent:review` past its own
    /// stated budget. Below the budget it stays the short "just migrate" form.
    #[test]
    fn legacy_gated_nag_recommends_migrate_while_review_stays_legible() {
        let message = legacy_gated_in_backlog_message(3, 4, "plan.md");
        assert!(
            message.contains("run `agent-doc migrate plan.md`"),
            "a migration that keeps review legible is simply correct: {message}"
        );
        assert!(
            !message.contains("legibility target"),
            "no tradeoff to report below the budget: {message}"
        );
    }

    #[test]
    fn legacy_gated_nag_names_the_review_budget_tradeoff_instead_of_repeating_the_command() {
        // The sampleorders shape: 20 legacy gated backlog items against 11
        // review items. Migrating takes review to 31, so the bare nag asks for a
        // state the same instruction surface forbids.
        let message = legacy_gated_in_backlog_message(20, 11, "sampleorders.md");
        assert!(
            message.contains("from 11 to 31"),
            "the warning must state the review count it would produce: {message}"
        );
        assert!(
            message.contains("10-item legibility target"),
            "the warning must name the budget it would break: {message}"
        );
        assert!(
            message.contains("--backlog-ungate <id>") && message.contains("--done <id>"),
            "the warning must name the triage-first remedy: {message}"
        );
        assert!(
            !message.contains("run `agent-doc migrate"),
            "the warning must stop recommending the bare migration: {message}"
        );
    }

    #[test]
    fn legacy_gated_nag_switches_form_exactly_at_the_budget() {
        let at_budget = legacy_gated_in_backlog_message(1, REVIEW_LEGIBILITY_TARGET - 1, "plan.md");
        let over_budget =
            legacy_gated_in_backlog_message(2, REVIEW_LEGIBILITY_TARGET - 1, "plan.md");
        assert!(
            at_budget.contains("run `agent-doc migrate"),
            "landing exactly on the target is still legible: {at_budget}"
        );
        assert!(
            over_budget.contains("legibility target"),
            "one item past the target must report the tradeoff: {over_budget}"
        );
    }

    #[test]
    fn active_prompt_marker_ack_delay_is_non_fatal_and_non_durable() {
        let authoritative =
            "<!-- agent:exchange patch=append -->\nPrompt\n<!-- /agent:exchange -->\n";
        let marked =
            "<!-- agent:exchange patch=append -->\n❯ 🚧 Prompt\n<!-- /agent:exchange -->\n";
        let mut projections = 0usize;
        let outcome = project_active_prompt_marker_with(authoritative, marked, |expected, next| {
            projections += 1;
            assert_eq!(expected, authoritative);
            assert_eq!(next, marked);
            Ok(Some(false))
        });

        assert_eq!(
            projections, 1,
            "the cosmetic path must make one projection only"
        );
        assert_eq!(
            outcome,
            ActivePromptMarkerProjection::Applied {
                delivery_converged: false
            }
        );
    }

    #[test]
    fn active_prompt_marker_projection_error_is_a_skip() {
        let outcome = project_active_prompt_marker_with("Prompt", "❯ 🚧 Prompt", |_, _| {
            anyhow::bail!("editor unavailable")
        });
        assert_eq!(
            outcome,
            ActivePromptMarkerProjection::SkippedError("editor unavailable".to_string())
        );
    }

    #[test]
    fn closeout_cycle_is_open_uses_terminal_projection() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let content = "---\nsession: test-session\n---\n\ncontent";
        std::fs::write(&doc, content).unwrap();

        let opened =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(content),
            Some(content),
        )
        .unwrap();
        assert_eq!(
            agent_doc_cycle_state_io::load(&doc).unwrap().unwrap().phase,
            agent_doc_turn::CyclePhase::Committed
        );
        assert_eq!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .unwrap()
                .cycle_id,
            opened.cycle_id
        );
        assert!(
            !closeout_cycle_is_open(&doc).unwrap(),
            "preflight should trust the terminal closeout projection"
        );
    }

    #[test]
    fn preflight_produces_valid_json() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "---\nsession: test\n---\n\n## User\n\nHello\n").unwrap();

        // Snapshot matches document → no_changes = true.
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &std::fs::read_to_string(&doc).unwrap(),
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();
        // If run() returns Ok(()), the JSON was printed to stdout without error.
        // The test verifies no panic and no error return.
    }

    /// `#admissionrefusalclose`: sdk-dev.md opened a fresh cycle, then a
    /// late admission failure prevented the prompt contract from reaching the
    /// harness. The empty cycle remained `preflight_started`, so every retry
    /// was refused as though a model still owned it. A writer failure is the
    /// smallest deterministic late refusal: it occurs after cycle-open but
    /// before the caller can receive the contract.
    #[test]
    fn failed_admission_retires_its_exact_empty_cycle_and_allows_retry() {
        struct RefuseOutput;

        impl Write for RefuseOutput {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("simulated prompt contract refusal"))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let baseline = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let edited = baseline.replace(
            "<!-- /agent:exchange -->",
            "❯ reconcile the earlier operation receipt\n<!-- /agent:exchange -->",
        );
        std::fs::write(&doc, &edited).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let error =
            run_with_options_to_writer(&doc, PreflightOptions::default(), &mut RefuseOutput)
                .unwrap_err();
        assert!(
            format!("{error:#}").contains("simulated prompt contract refusal"),
            "{error:#}"
        );
        let refused = agent_doc_cycle_state_io::load(&doc)
            .unwrap()
            .expect("refused cycle state");
        assert_eq!(refused.phase, agent_doc_turn::CyclePhase::Abandoned);

        let mut output = Vec::new();
        run_with_options_to_writer(&doc, PreflightOptions::default(), &mut output)
            .expect("the next invocation must admit immediately");
        let contract: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(contract["no_changes"], false, "{contract:#}");
        let retry = agent_doc_cycle_state_io::load(&doc)
            .unwrap()
            .expect("retry cycle state");
        assert_eq!(retry.phase, agent_doc_turn::CyclePhase::PreflightStarted);
        assert_ne!(retry.cycle_id, refused.cycle_id);
    }

    #[test]
    fn no_changes_preflight_names_the_stopped_queue_item_instead_of_staying_silent() {
        // `#noopnamefault`: tasks/software/lazily.md, 2026-10-03. The operator
        // re-ran the document four times in 30 minutes; every preflight returned
        // a bare `no_changes: true`, `queue_active: false`,
        // `queue_drainable_head_count: 0`, and the agent guessed "save the file
        // in the editor". The document matched HEAD everywhere (editor buffer,
        // relay, disk); what the operator was waiting on was `do [#lzwiremodel]`
        // in a stopped queue. The no-changes contract must name that item.
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "queue: pause\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — test\n\n",
            "Answered.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue priority -->\n",
            "- do [#lzwiremodel]\n",
            "<!-- /agent:queue -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog priority queue -->\n",
            "- [ ] [#lzwiremodel] [recommended] Shared wire model\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let mut output = Vec::new();
        run_with_options_to_writer(&doc, PreflightOptions::default(), &mut output).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&output).unwrap();

        assert_eq!(parsed["no_changes"], true, "{parsed:#}");
        let explanation = &parsed["no_changes_explanation"];
        assert_eq!(explanation["read_source"], "disk", "{parsed:#}");
        assert_eq!(
            explanation["queue_lifecycle"], "explicitly_paused",
            "{parsed:#}"
        );
        assert_eq!(
            explanation["waiting_queue_items"],
            serde_json::json!(["do [#lzwiremodel]"]),
            "{parsed:#}"
        );
        let guidance = explanation["guidance"].as_str().unwrap();
        assert!(
            guidance.contains("`do [#lzwiremodel]`") && guidance.contains("`go`"),
            "{guidance}"
        );
    }

    /// `#explicitrunqueue`: the 2026-10-10 17:34Z `agent-doc-bugs.md` shape. The
    /// only live queue head `do [#runctrlclaude]` was claimed by
    /// `subagent:runctrlclaude`; every explicit Run Agent Doc still
    /// synthesized `+do [#runctrlclaude]` as the cycle diff (with
    /// `queue_drainable_head_count: 0`), opened a cycle, and forced a no-op
    /// response that tripped `expect_done_or_gate_guard`.
    const CLAIMED_HEAD_DOC: &str = concat!(
        "---\n",
        "agent_doc_session: test\n",
        "agent_doc_format: template\n",
        "queue: go\n",
        "---\n\n",
        "## Exchange\n\n",
        "<!-- agent:exchange patch=append -->\n",
        "### Re: earlier — test\n\n",
        "Answered.\n",
        "<!-- /agent:exchange -->\n\n",
        "## Queue\n\n",
        "<!-- agent:queue -->\n",
        "- do [#runctrlclaude]\n",
        "<!-- /agent:queue -->\n\n",
        "## Backlog\n\n",
        "<!-- agent:backlog queue -->\n",
        "- [ ] [#runctrlclaude] Fix background supervisor thrash\n",
        "<!-- /agent:backlog -->\n",
    );

    fn claimed_head_preflight(doc: &Path) -> serde_json::Value {
        // These claim-shape tests do not exercise detached queue maintenance.
        // Serialize their observations after any fixture-triggered worker
        // releases its durable edit-owner lease so expected apply-lock
        // contention cannot leak into the assertion.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            while agent_doc_queue_io::queue_edit_owner::read_queue_edit_owner_lease(
                &doc.to_string_lossy(),
            )
            .is_some()
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for detached queue maintenance before claim preflight"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let mut output = Vec::new();
            match run_with_options_to_writer(doc, PreflightOptions::default(), &mut output) {
                Ok(()) => return serde_json::from_slice(&output).unwrap(),
                Err(error)
                    if error.to_string().contains("queue mutation deferred")
                        && std::time::Instant::now() < deadline =>
                {
                    // A controller projection can begin after the lease probe.
                    // Retrying the read-only claim observation is the public
                    // preflight contract for this transient owner handoff.
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("claim preflight failed: {error:#}"),
            }
        }
    }

    fn seed_claimed_head_doc(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, CLAIMED_HEAD_DOC).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            CLAIMED_HEAD_DOC,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    /// `#regressionawaitingoperat`: the 2026-10-11 `agent-doc-bugs.md` shape.
    /// A `subagents` queue whose first head `do [#verify]` is `[operator-verify]`
    /// (projected `⏳`) above a dispatchable head. Every preflight reported
    /// `+do [#verify]` as the cycle diff (`[user+]`, `prompt_target`, turn driver,
    /// `pipeline.queue_task_id`), listed it under `queue_subagent_dispatch`, and
    /// the closeout guard then demanded `--done` for it. The synthetic
    /// continuation head was the first unclaimed head regardless of
    /// drainability, while its gate (`queue_supervisor_drainable`) was true
    /// because of the head BELOW it.
    fn awaiting_operator_doc(queue_attrs: &str, extra_heads: &str, extra_backlog: &str) -> String {
        format!(
            concat!(
                "---\n",
                "agent_doc_session: test\n",
                "agent_doc_format: template\n",
                "queue: go\n",
                "---\n\n",
                "## Exchange\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: earlier — test\n\n",
                "Answered.\n",
                "<!-- /agent:exchange -->\n\n",
                "## Queue\n\n",
                "<!-- agent:queue{queue_attrs} -->\n",
                "- do [#verify]\n",
                "{extra_heads}",
                "<!-- /agent:queue -->\n\n",
                "## Backlog\n\n",
                "<!-- agent:backlog queue -->\n",
                "- [ ] [#verify] [operator-verify] Live proof that needs real keystrokes\n",
                "{extra_backlog}",
                "<!-- /agent:backlog -->\n",
            ),
            queue_attrs = queue_attrs,
            extra_heads = extra_heads,
            extra_backlog = extra_backlog,
        )
    }

    fn dispatch_items(parsed: &serde_json::Value) -> Vec<String> {
        parsed["queue_subagent_dispatch"]
            .as_array()
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| entry["item"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn awaiting_operator_head_is_never_the_continuation_diff_or_dispatch_work() {
        let dir = setup_project();
        let content = awaiting_operator_doc(
            " subagents",
            "- do [#work]\n",
            "- [ ] [#work] Fix the flaky supervisor test\n",
        );
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        for press in 1..=3 {
            let parsed = claimed_head_preflight(&doc);
            let diff = parsed["diff"].as_str().unwrap_or_default();
            assert!(
                !diff.contains("#verify"),
                "press {press}: the operator-verify head must never be the cycle diff: {parsed:#}"
            );
            assert!(
                !parsed["annotated_diff"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("#verify"),
                "press {press}: {parsed:#}"
            );
            assert_ne!(
                parsed["pipeline"]["queue_task_id"], "#verify",
                "press {press}: the operator-verify head must not drive the turn: {parsed:#}"
            );
            assert_eq!(
                dispatch_items(&parsed),
                vec!["do [#work]".to_string()],
                "press {press}: only the agent-workable head is dispatch work: {parsed:#}"
            );
            let state = agent_doc_cycle_state_io::load(&doc).unwrap();
            assert!(
                state.as_ref().is_none_or(|state| !state
                    .expect_done_or_gate_ids
                    .iter()
                    .any(|id| id.trim_start_matches('#') == "verify")),
                "press {press}: no `--done` obligation for the operator-verify head: {state:?}"
            );
            crate::run_background_queue_maintenance(&doc, false).unwrap();
            let on_disk = std::fs::read_to_string(&doc).unwrap();
            assert!(
                on_disk.contains("- ### ⏳ do [#verify]\n"),
                "press {press}: the head still projects the awaiting-operator marker:\n{on_disk}"
            );
        }
    }

    /// Repeated preflights over an unchanged document whose only head waits on
    /// the operator: nothing changed, nothing is dispatched, no cycle opens.
    #[test]
    fn repeated_preflight_over_an_awaiting_operator_only_queue_reports_no_changes() {
        let dir = setup_project();
        let content = awaiting_operator_doc(" subagents", "", "");
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        for press in 1..=3 {
            let parsed = claimed_head_preflight(&doc);
            assert_eq!(parsed["no_changes"], true, "press {press}: {parsed:#}");
            assert!(parsed["diff"].is_null(), "press {press}: {parsed:#}");
            assert!(
                dispatch_items(&parsed).is_empty(),
                "press {press}: an operator-verify head is never subagent dispatch work: {parsed:#}"
            );
            assert!(
                !closeout_cycle_is_open(&doc).unwrap(),
                "press {press}: an awaiting-operator-only queue must not open a cycle"
            );
        }
    }

    #[test]
    fn explicit_run_on_a_claimed_only_queue_head_opens_no_cycle_and_names_the_claim() {
        let dir = setup_project();
        let doc = seed_claimed_head_doc(&dir);
        agent_doc_queue_io::queue_claim::claim(
            &doc,
            "do [#runctrlclaude]",
            "subagent:runctrlclaude",
            3600,
        )
        .unwrap();

        // Two presses: the claimed head must not reappear as the cycle diff
        // on either, and neither may open a response cycle.
        for press in 1..=2 {
            let parsed = claimed_head_preflight(&doc);
            assert_eq!(parsed["no_changes"], true, "press {press}: {parsed:#}");
            assert!(parsed["diff"].is_null(), "press {press}: {parsed:#}");
            assert_eq!(parsed["queue_drainable_head_count"], 0, "{parsed:#}");
            assert!(
                !closeout_cycle_is_open(&doc).unwrap(),
                "press {press}: a claimed-only queue must not open a cycle"
            );
            let explanation = &parsed["no_changes_explanation"];
            assert_eq!(
                explanation["queue_lifecycle"], "active_no_drainable_head",
                "{parsed:#}"
            );
            assert_eq!(
                explanation["claimed_queue_items"][0]["item"], "do [#runctrlclaude]",
                "{parsed:#}"
            );
            assert_eq!(
                explanation["claimed_queue_items"][0]["owner"], "subagent:runctrlclaude",
                "{parsed:#}"
            );
            assert_eq!(
                explanation["claimed_queue_items"][0]["state"], "claimed",
                "{parsed:#}"
            );
            assert_eq!(
                explanation["claimed_queue_items"][0]["generation"], 1,
                "{parsed:#}"
            );
            assert!(
                explanation["claimed_queue_items"][0]["worker_id"].is_null(),
                "{parsed:#}"
            );
            let guidance = explanation["guidance"].as_str().unwrap();
            assert!(
                guidance.contains(
                    "has durable state `claimed` (dispatching, no worker bound) for subagent:runctrlclaude generation 1"
                ),
                "{guidance}"
            );
            assert!(
                guidance.contains("not a worker heartbeat or proof of progress in an external job"),
                "{guidance}"
            );
            assert!(
                guidance.contains("not an explicit pause")
                    && !guidance.contains("delete the `queue: pause` line"),
                "{guidance}"
            );
            let state = agent_doc_cycle_state_io::load(&doc).unwrap();
            assert!(
                state
                    .as_ref()
                    .is_none_or(|state| state.expect_done_or_gate_ids.is_empty()),
                "press {press}: no directive target may be recorded for a claimed head: {state:?}"
            );
        }

        // The claim is left alone.
        let claims =
            agent_doc_queue_io::queue_claim::active_claims_for_content(&doc, CLAIMED_HEAD_DOC)
                .unwrap();
        assert_eq!(claims.len(), 1, "{claims:?}");
        assert_eq!(claims[0].owner, "subagent:runctrlclaude");
    }

    /// `#nochangepausephantom`: Reported is coordinator integration debt, not
    /// fresh worker dispatch. Its durable claim can therefore make the
    /// supervisor drainability projection zero while queue selection still
    /// names the row the coordinator must close. That selected lifecycle work
    /// must open a turn instead of being collapsed into `no_changes`.
    #[test]
    fn reported_head_opens_a_coordinator_turn_even_with_zero_fresh_drainability() {
        let dir = setup_project();
        let doc = seed_claimed_head_doc(&dir);
        let owner = "subagent:runctrlclaude";
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "do [#runctrlclaude]", owner, 3600)
                .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#runctrlclaude]",
            owner,
            "codex-worker-runctrlclaude",
            3600,
            claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::queue_claim::report_attempt(
            &doc,
            "do [#runctrlclaude]",
            Some(claim.generation),
        )
        .unwrap();

        let parsed = claimed_head_preflight(&doc);
        assert_eq!(
            parsed["queue_drainable_head_count"], 0,
            "the fixture must retain the fresh-dispatch gap: {parsed:#}"
        );
        assert_eq!(parsed["no_changes"], false, "{parsed:#}");
        assert!(
            parsed["diff"]
                .as_str()
                .is_some_and(|diff| diff.contains("#runctrlclaude")),
            "the reported lifecycle row must drive the coordinator turn: {parsed:#}"
        );
        assert!(
            closeout_cycle_is_open(&doc).unwrap(),
            "reported coordinator writeback debt must open a response cycle"
        );
    }

    /// `#claimownerliveness` (haiven-dev tasks/sdk.md, 2026-10-11): the
    /// claim was made by a coordinator session that has since `/clear`ed in
    /// its pane. Preflight still holds the head (a pre-`/clear` subagent may
    /// legitimately be running), but it no longer says the work is in flight
    /// or forbids release: it names a stale claim with the adopt and release
    /// commands, and releasing returns the head to this session.
    #[test]
    fn a_claim_whose_coordinator_session_cleared_is_reported_stale_not_in_flight() {
        let dir = setup_project();
        let doc = seed_claimed_head_doc(&dir);
        let legacy = std::fs::read_to_string(&doc).unwrap().replace(
            "## Exchange\n",
            concat!(
                "## Status\n\n",
                "<!-- agent:status -->\n",
                "<!-- status:open-items -->\n",
                "- **Open items** (1)\n",
                "  - `[#runctrlclaude]` — Fix background supervisor thrash\n",
                "    - **Sources:** queue (open); backlog (open)\n",
                "<!-- /status:open-items -->\n",
                "<!-- /agent:status -->\n\n",
                "## Exchange\n",
            ),
        );
        std::fs::write(&doc, &legacy).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &legacy,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let pane = "%claimlivenesspreflight";
        agent_doc_queue_io::queue_claim::claim_with_session(
            &doc,
            "do [#runctrlclaude]",
            "subagent:cligoshell-then-cligenport",
            3600,
            Some(agent_doc_queue::queue_claim::ClaimOwnerSession {
                harness: Some("claude".to_string()),
                session_id: Some("pre-clear".to_string()),
                pane: Some(pane.to_string()),
                pid: Some(std::process::id()),
            }),
        )
        .unwrap();
        // Record the receipt emitted after a SessionStart hook proves that it
        // came from this document's supervisor's direct harness child.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let conn = agent_doc_sqlite::state_store::open_state_db(dir.path()).unwrap();
        let document_id = doc.canonicalize().unwrap();
        agent_doc_session_actor_io::record_claude_session_start_in_db(
            &conn,
            &document_id.to_string_lossy(),
            &agent_doc_session_actor_io::ClaudeSessionStartCapture {
                session_id: "post-clear".to_string(),
                source: "clear".to_string(),
                supervisor_pid: 1,
                generation: 1,
                pane: Some(pane.to_string()),
                harness_pid: std::process::id(),
                harness_start_ticks: 1,
                recorded_at_ms: (now + 1) * 1000,
            },
        )
        .unwrap();

        let parsed = claimed_head_preflight(&doc);
        assert_eq!(parsed["no_changes"], true, "{parsed:#}");
        assert_eq!(parsed["queue_active"], false, "{parsed:#}");
        assert_eq!(parsed["queue_drainable_head_count"], 0, "{parsed:#}");
        assert!(parsed["queue_sync"]["pending"].is_null(), "{parsed:#}");
        assert!(
            parsed["queue_sync"]["claimed_unstarted"].is_null(),
            "{parsed:#}"
        );
        assert_eq!(
            parsed["queue_sync"]["reconcile_unknown"][0]["lifecycle"], "reconcile_unknown",
            "{parsed:#}"
        );
        assert_eq!(
            parsed["queue_sync"]["reconcile_unknown"][0]["operation"], "reconcile",
            "{parsed:#}"
        );
        assert_eq!(
            parsed["queue_sync"]["reconcile_unknown"][0]["execution_evidence"], "unknown",
            "{parsed:#}"
        );
        let maintained = std::fs::read_to_string(&doc).unwrap();
        assert!(
            maintained.contains("<!-- agent:active priority -->"),
            "the derived active projection must not reactivate the claim: {maintained}"
        );
        // Detailed lifecycle/status painting is comprehensive maintenance and
        // is intentionally not awaited by admission; the contract above is the
        // synchronous stale-claim authority.
        let fact = &parsed["no_changes_explanation"]["claimed_queue_items"][0];
        assert_eq!(
            fact["owner_session_ended"]["reason"], "session_replaced",
            "{parsed:#}"
        );
        let guidance = parsed["no_changes_explanation"]["guidance"]
            .as_str()
            .unwrap();
        assert!(guidance.contains("Stale claim"), "{guidance}");
        assert!(!guidance.contains("in flight elsewhere"), "{guidance}");
        assert!(
            !guidance.contains("do NOT respond to, re-dispatch"),
            "{guidance}"
        );
        let release = fact["owner_session_ended"]["release_command"]
            .as_str()
            .unwrap();
        assert!(
            release.starts_with("agent-doc queue release ")
                && release.ends_with("--item '#runctrlclaude' --generation 1"),
            "{release}"
        );
        assert!(
            fact["owner_session_ended"]["adopt_command"]
                .as_str()
                .unwrap()
                .ends_with(
                    "--owner 'subagent:cligoshell-then-cligenport' --refresh --generation 1"
                ),
            "{parsed:#}"
        );

        // Explicit release removes the stale fence. Only then may the retained
        // row become ordinary pending work again.
        agent_doc_queue_io::queue_claim::release(&doc, "#runctrlclaude")
            .unwrap()
            .expect("the stale claim is released");
        let parsed = claimed_head_preflight(&doc);
        assert!(
            parsed["no_changes_explanation"]["claimed_queue_items"].is_null(),
            "{parsed:#}"
        );
        assert_eq!(parsed["queue_sync"]["pending"][0]["lifecycle"], "pending");
    }

    /// Control for the test above: the same document with NO claim still
    /// synthesizes the queue head as this cycle's work, so the claimed-only
    /// outcome is caused by the claim, not by the fixture.
    #[test]
    fn unclaimed_queue_head_still_synthesizes_the_continuation_diff() {
        let dir = setup_project();
        let doc = seed_claimed_head_doc(&dir);
        let parsed = claimed_head_preflight(&doc);
        assert_eq!(parsed["no_changes"], false, "{parsed:#}");
        assert!(
            parsed["diff"]
                .as_str()
                .is_some_and(|diff| diff.contains("+do [#runctrlclaude]")),
            "{parsed:#}"
        );
        let selected = parsed["selected_queue_prompts"][0]
            .as_str()
            .expect("selected sequential prompt");
        assert!(
            selected.contains("\"item_id\":\"runctrlclaude\""),
            "{selected}"
        );
        assert!(selected.ends_with("\n\ndo [#runctrlclaude]"), "{selected}");
        assert_eq!(selected.matches("<agent-doc-prompt-context>").count(), 1);
    }

    /// A real operator edit still admits a cycle while a head is claimed.
    #[test]
    fn operator_edit_beside_a_claimed_head_still_opens_a_cycle() {
        let dir = setup_project();
        let doc = seed_claimed_head_doc(&dir);
        agent_doc_queue_io::queue_claim::claim(
            &doc,
            "do [#runctrlclaude]",
            "subagent:runctrlclaude",
            3600,
        )
        .unwrap();
        let edited = CLAIMED_HEAD_DOC.replace(
            "Answered.\n",
            "Answered.\n\nWhat is the status of the supervisor cleanup?\n",
        );
        std::fs::write(&doc, &edited).unwrap();
        let parsed = claimed_head_preflight(&doc);
        assert_eq!(parsed["no_changes"], false, "{parsed:#}");
        let diff = parsed["diff"].as_str().unwrap_or_default();
        assert!(
            diff.contains("What is the status of the supervisor cleanup?"),
            "{parsed:#}"
        );
        assert!(!diff.contains("+do [#runctrlclaude]"), "{parsed:#}");
    }

    /// `#backlogiceboxreview`: a session document whose operator has typed into
    /// the exchange since the last baseline. The active mirror of an archived
    /// `agent:done` entry makes the next preflight's pending maintenance mutate
    /// the document (done-mirror reap).
    const ATTRIBUTION_DOC: &str = concat!(
        "---\n",
        "agent_doc_session: test\n",
        "agent_doc_format: template\n",
        "---\n\n",
        "## Exchange\n\n",
        "<!-- agent:exchange patch=append -->\n",
        "### Re: earlier — test\n\n",
        "Answered.\n",
        "<!-- /agent:exchange -->\n\n",
        "## Backlog\n\n",
        "<!-- agent:backlog -->\n",
        "- [ ] [#existing] Keep the existing item\n",
        "- [ ] [#stale] Drop the stale item\n",
        "- [ ] [#mirror] Already finished work\n",
        "<!-- /agent:backlog -->\n\n",
        "## Done\n\n",
        "<!-- agent:done -->\n",
        "- [x] [#mirror] Already finished work\n",
        "<!-- /agent:done -->\n",
    );

    const OPERATOR_QUESTION: &str = "What about the retry path?";

    fn attribution_doc_with_operator_edit(dir: &TempDir) -> std::path::PathBuf {
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, ATTRIBUTION_DOC).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            ATTRIBUTION_DOC,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        commit_all(dir.path(), "add doc", None);
        // The operator edits another component; the baseline has not absorbed it.
        std::fs::write(
            &doc,
            ATTRIBUTION_DOC.replace(
                "Answered.\n",
                &format!("Answered.\n\n{OPERATOR_QUESTION}\n"),
            ),
        )
        .unwrap();
        doc
    }

    fn run_standalone_tracked_work_command(command: impl FnOnce() -> anyhow::Result<()>) {
        agent_doc_element_backlog_io::with_backlog_command_effects(
            &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
            || agent_doc_element_backlog_io::with_agent_write_baseline_attribution(command),
        )
        .unwrap();
    }

    /// Maintenance write effects of a live editor whose delivery projection has
    /// not converged: every maintenance write is retained, so preflight defers
    /// maintenance AND its tracked-surface snapshot resync
    /// (`#retaineddeferisnotafailure`).
    struct RetainedMaintenanceWriteEffects;

    impl agent_doc_preflight_io::PreflightMaintenanceWriteEffects for RetainedMaintenanceWriteEffects {
        fn record_document_write_provenance(&self, _file: &Path, _content: &str) {}

        fn guard_visible_write_expected_current(
            &self,
            _file: &Path,
            _source: &str,
            _expected_current: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn converge_or_disk_write(
            &self,
            file: &Path,
            _current_content: &str,
            _target_content: &str,
            source: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!(
                "{source}: visible document write for {} is retained by the lazy delivery \
                 projection because the editor state projection has not converged; no \
                 secondary snapshot/commit or forced disk write was attempted. [{}] [{}]",
                file.display(),
                agent_doc_turn::write_ownership::AWAIT_EDITOR_REPLICA_NO_DISK_WRITE_TOKEN,
                agent_doc_turn::write_ownership::RETAINED_DELIVERY_PROJECTION_PENDING_TOKEN,
            )
        }
    }

    fn component_body(content: &str, name: &str) -> String {
        let components = agent_doc_element::element::parse(content).unwrap();
        let component = components.iter().find(|c| c.name == name).unwrap();
        component.content(content).to_string()
    }

    /// The baseline the next preflight diffs against, after the live-editor
    /// preflight's pending maintenance deferred its write (and therefore its
    /// tracked-surface snapshot resync).
    fn baseline_after_deferred_maintenance(doc: &Path) -> String {
        agent_doc_preflight_io::run_pending_maintenance(doc, &RetainedMaintenanceWriteEffects)
            .expect("a retained maintenance write defers, it does not fail");
        assert!(
            std::fs::read_to_string(doc.parent().unwrap().join(".agent-doc/logs/ops.log"))
                .unwrap_or_default()
                .contains("pending_maintenance_deferred_"),
            "test setup: maintenance must have mutated and deferred"
        );
        agent_doc_snapshot_io::load_document_baseline(doc)
            .unwrap()
            .expect("baseline")
    }

    /// `#backlogiceboxreview`: `agent-doc backlog <FILE> add` never advanced the
    /// baseline. A detached preflight hid that (pending maintenance resyncs the
    /// tracked surfaces into the baseline), but on a live editor whose delivery
    /// projection is still converging maintenance defers and skips that resync,
    /// so the binary's own item reached the diff as `[user+]`. The write now
    /// advances the baseline by its own delta only: the item is carried, the
    /// operator's concurrent exchange edit is not.
    #[test]
    fn standalone_backlog_add_is_an_agent_edit_and_keeps_concurrent_operator_edits() {
        let dir = setup_project();
        let doc = attribution_doc_with_operator_edit(&dir);
        run_standalone_tracked_work_command(|| {
            agent_doc_element_backlog_io::backlog_cmd::add(
                &doc,
                "Track the attributed follow-up",
                false,
            )
        });
        let current = std::fs::read_to_string(&doc).unwrap();
        assert!(
            current.contains("Track the attributed follow-up"),
            "test setup: the add must land"
        );

        let baseline = baseline_after_deferred_maintenance(&doc);
        assert!(
            component_body(&baseline, "backlog").contains("Track the attributed follow-up"),
            "the binary's own backlog add must be in the baseline, not an operator edit:\n{baseline}"
        );
        assert!(
            !baseline.contains(OPERATOR_QUESTION),
            "the concurrent operator edit must stay out of the baseline (visible as [user+]):\n{baseline}"
        );
        assert_eq!(
            component_body(&baseline, "backlog"),
            component_body(&current, "backlog"),
        );
    }

    /// `#backlogiceboxreview`: removals and in-place edits are attributed the
    /// same way (`backlog remove`, `backlog edit`), and so is `icebox add`.
    #[test]
    fn standalone_backlog_remove_edit_and_icebox_add_are_agent_edits() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let with_icebox = format!(
            "{ATTRIBUTION_DOC}\n## Icebox\n\n<!-- agent:icebox -->\n- [ ] [#parked] Parked work\n<!-- /agent:icebox -->\n"
        );
        std::fs::write(&doc, &with_icebox).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &with_icebox,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        commit_all(dir.path(), "add doc", None);
        std::fs::write(
            &doc,
            with_icebox.replace(
                "Answered.\n",
                &format!("Answered.\n\n{OPERATOR_QUESTION}\n"),
            ),
        )
        .unwrap();
        run_standalone_tracked_work_command(|| {
            agent_doc_element_backlog_io::backlog_cmd::remove(&doc, "stale item", true)?;
            agent_doc_element_backlog_io::backlog_cmd::edit(
                &doc,
                "existing",
                "Keep the existing item, reworded",
            )?;
            agent_doc_element_backlog_io::backlog_cmd::icebox_add(&doc, "Park another idea")
        });
        let current = std::fs::read_to_string(&doc).unwrap();
        let baseline = baseline_after_deferred_maintenance(&doc);
        assert!(!baseline.contains("[#stale]"), "{baseline}");
        assert!(baseline.contains("reworded"), "{baseline}");
        assert!(baseline.contains("Park another idea"), "{baseline}");
        assert!(!baseline.contains(OPERATOR_QUESTION), "{baseline}");
        assert_eq!(
            component_body(&baseline, "icebox"),
            component_body(&current, "icebox")
        );
    }

    /// `#backlogiceboxreview`: outside the standalone-command scope (the
    /// response/closeout path, whose commit owns the cycle's baseline) a
    /// tracked-work write leaves the baseline alone.
    #[test]
    fn tracked_work_writes_outside_the_standalone_scope_leave_the_baseline() {
        let dir = setup_project();
        let doc = attribution_doc_with_operator_edit(&dir);
        agent_doc_element_backlog_io::with_backlog_command_effects(
            &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
            || agent_doc_element_backlog_io::backlog_cmd::add(&doc, "Closeout owned add", false),
        )
        .unwrap();
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(ATTRIBUTION_DOC)
        );
    }

    /// `#backlogiceboxreview` (closeout queue mirror): the 2026-10-11 14:32Z
    /// `agent-doc-bugs.md` closeout appended four same-cycle heads through the
    /// retained tracked-work path (`actionable_backlog_sync` →
    /// `tracked_work_deferral_converged_continue_commit`), and its commit
    /// checkpointed the baseline WITH them (`preflight_diff_start
    /// snap_len=64769 file_len=64769`). The next preflight's `[user+] do [#id]`
    /// was the synthetic queue-continuation diff of a `go` queue, not an
    /// unattributed write: it must not be operator intent.
    #[test]
    fn appended_queue_heads_carried_by_the_baseline_are_continuation_not_operator_intent() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let before_mirror = CLAIMED_HEAD_DOC.replace(
            "- [ ] [#runctrlclaude] Fix background supervisor thrash\n",
            "- [ ] [#runctrlclaude] Fix background supervisor thrash\n- [ ] [#mirrored] Newly filed follow-up\n",
        );
        std::fs::write(&doc, &before_mirror).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &before_mirror,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        // The closeout mirror's tracked-work fallback (no standalone scope).
        agent_doc_element_backlog_io::with_backlog_command_effects(
            &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
            || {
                agent_doc_element_backlog_io::backlog_cmd::apply_document_rewrite(
                    &doc,
                    "actionable_backlog_sync_fallback",
                    |live| {
                        Ok(Some(live.replace(
                            "- do [#runctrlclaude]\n",
                            "- do [#runctrlclaude]\n- do [#mirrored]\n",
                        )))
                    },
                )
            },
        )
        .unwrap();
        let after_mirror = std::fs::read_to_string(&doc).unwrap();
        assert!(after_mirror.contains("- do [#mirrored]\n"));
        // The closeout commit checkpoints the committed document.
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &after_mirror,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let parsed = claimed_head_preflight(&doc);
        assert!(
            parsed["user_intent_prompt_changes"]
                .as_array()
                .is_none_or(|changes| changes.is_empty()),
            "a mirrored head the baseline carries is never operator intent: {parsed:#}"
        );
        let diff = parsed["diff"].as_str().unwrap_or_default();
        assert!(!diff.contains("#mirrored"), "{parsed:#}");
    }

    /// `#capturegatedispatched`: the 2026-10-09/10 `agent-doc-bugs.md` shape.
    /// `#actionable-review` expands to "Add actionable review items into
    /// backlog + queue", so ANY cycle whose diff carried that queue line used to
    /// record `requires_backlog_capture`, and the finalize pre-write gate then
    /// refused a coordinator cycle that only dispatched, or only observed, the
    /// head. The capture belongs to the cycle that closes the head.
    fn capture_scope_doc(queue_attrs: &str, queue_body: &str, exchange_tail: &str) -> String {
        format!(
            concat!(
                "---\n",
                "agent_doc_session: test\n",
                "agent_doc_format: template\n",
                "presets:\n",
                "  '#actionable-review': Add actionable review items into backlog + queue\n",
                "queue: go\n",
                "---\n\n",
                "## Exchange\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: earlier — test\n\n",
                "Answered.\n",
                "{exchange_tail}",
                "<!-- /agent:exchange -->\n\n",
                "## Queue\n\n",
                "<!-- agent:queue{queue_attrs} -->\n",
                "{queue_body}",
                "<!-- /agent:queue -->\n",
            ),
            queue_attrs = queue_attrs,
            queue_body = queue_body,
            exchange_tail = exchange_tail,
        )
    }

    fn capture_scope_preflight(
        dir: &tempfile::TempDir,
        baseline: &str,
        claim: Option<&str>,
        current: &str,
    ) -> (serde_json::Value, bool) {
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        if let Some(item) = claim {
            agent_doc_queue_io::queue_claim::claim(&doc, item, "subagent:review", 3600).unwrap();
        }
        std::fs::write(&doc, current).unwrap();
        let mut output = Vec::new();
        run_with_options_to_writer(&doc, PreflightOptions::default(), &mut output).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(parsed["no_changes"], false, "{parsed:#}");
        let state = agent_doc_cycle_state_io::load(&doc)
            .unwrap()
            .expect("the cycle must open");
        (parsed, state.requires_backlog_capture)
    }

    #[test]
    fn dispatch_only_coordinator_cycle_does_not_require_backlog_capture() {
        let dir = setup_project();
        let baseline = capture_scope_doc(" subagents", "", "");
        let current = capture_scope_doc(" subagents", "- #actionable-review\n", "");
        let (parsed, requires) = capture_scope_preflight(&dir, &baseline, None, &current);
        let dispatched = parsed["queue_subagent_dispatch"][0]["item"]
            .as_str()
            .unwrap();
        assert!(
            dispatched.starts_with("#actionable-review [#q-") && dispatched.ends_with(']'),
            "the admitted head must reach this cycle as stable subagent dispatch work: {parsed:#}"
        );
        assert!(
            !requires,
            "a head this cycle dispatches carries its capture to the cycle that closes it: {parsed:#}"
        );
    }

    #[test]
    fn preflight_expands_project_prompt_preset_for_existing_document() {
        let dir = setup_project();
        std::fs::write(
            dir.path().join(".agent-doc/project.md"),
            "---\npresets:\n  '#project-check': Run project checks.\n---\n",
        )
        .unwrap();
        let doc = dir.path().join("session.md");
        let baseline = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\nqueue: go\n---\n\n",
            "<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n<!-- /agent:queue -->\n"
        );
        let current = baseline.replace(
            "<!-- agent:queue -->\n",
            "<!-- agent:queue -->\n- #project-check\n",
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        std::fs::write(&doc, &current).unwrap();

        let mut output = Vec::new();
        run_with_options_to_writer(&doc, PreflightOptions::default(), &mut output).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(parsed["prompt_presets_requested"][0], "#project-check");
        assert_eq!(
            parsed["prompt_preset_expansions"][0]["body"],
            "Run project checks."
        );
        assert!(
            !std::fs::read_to_string(&doc)
                .unwrap()
                .contains("Run project checks.")
        );
    }

    #[test]
    fn preflight_expands_every_exchange_marker_preset_in_source_order() {
        let dir = setup_project();
        let make_doc = |tail: &str| {
            capture_scope_doc("", "", tail)
                .replace(
                    "  '#actionable-review': Add actionable review items into backlog + queue\n",
                    concat!(
                        "  '#actionable-review': Add actionable review items into backlog + queue\n",
                        "  '#push': Commit and push.\n",
                        "  '#auth': Authenticate before publishing.\n",
                    ),
                )
                .replace(
                    "<!-- agent:exchange patch=append -->",
                    "<!-- agent:exchange patch=append preset=\"#push auth #push\" -->",
                )
        };
        let baseline = make_doc("");
        let current = make_doc("\nPublish the release.\n");
        let (parsed, _) = capture_scope_preflight(&dir, &baseline, None, &current);
        assert_eq!(
            parsed["prompt_presets_requested"],
            serde_json::json!(["#push", "#auth"]),
            "{parsed:#}"
        );
        assert_eq!(
            parsed["prompt_preset_expansions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|expansion| expansion["body"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["Commit and push.", "Authenticate before publishing."]
        );
    }

    #[test]
    fn a_claimed_head_in_the_diff_does_not_require_backlog_capture() {
        let dir = setup_project();
        let baseline = capture_scope_doc("", "- #actionable-review\n", "");
        let current = capture_scope_doc(
            "",
            "- 🚧 #actionable-review\n",
            "\nWhat is the status of the batch?\n",
        );
        let (parsed, requires) =
            capture_scope_preflight(&dir, &baseline, Some("#actionable-review"), &current);
        assert!(
            !requires,
            "a head a worker claim owns is not drained by this cycle: {parsed:#}"
        );
    }

    #[test]
    fn a_struck_head_in_the_diff_does_not_require_backlog_capture() {
        let dir = setup_project();
        let baseline = capture_scope_doc("", "- #actionable-review\n", "");
        let current = capture_scope_doc(
            "",
            "- ~~#actionable-review~~\n",
            "\nWhat is the status of the batch?\n",
        );
        let (parsed, requires) = capture_scope_preflight(&dir, &baseline, None, &current);
        assert!(
            !requires,
            "a head an earlier cycle closed is not drained by this cycle: {parsed:#}"
        );
    }

    /// `#capturegatedispatched` regression (2026-10-20, `cycle-1792527508436`,
    /// 0.35.529): a dispatch-only coordinator cycle whose diff carried a
    /// worker-owned head AND that worker's binary completion cell. The cell's
    /// heading quotes the queue item, and the item mentioned `tasks/fpe.md`, so
    /// the bare `tasks` backlog signal armed `requires_backlog_capture` from
    /// agent-doc's own bookkeeping and the closeout pre-write gate refused
    /// the response with `pending_capture_required`.
    ///
    /// Since signals match whole prose words, a path segment no longer arms
    /// the gate at all, so the fixture item also carries a prose signal
    /// ("next steps"). Without it the scoping test below would pass even with
    /// the cell left in scope.
    const COMPLETION_ITEM: &str = "a session clear queued behind a live Codex turn (haiven-dev tasks/fpe.md) never fired; list the next steps";

    #[test]
    fn a_worker_completion_cell_in_the_diff_does_not_require_backlog_capture() {
        let dir = setup_project();
        let baseline = capture_scope_doc("", &format!("- {COMPLETION_ITEM}\n"), "");
        let cell =
            agent_doc_document::subagent_completion::cell("subagent:review", COMPLETION_ITEM, "k1");
        let current = capture_scope_doc(
            "",
            &format!("- 📥 {COMPLETION_ITEM}\n"),
            &format!("\n{cell}\n"),
        );
        let (parsed, requires) =
            capture_scope_preflight(&dir, &baseline, Some(COMPLETION_ITEM), &current);
        assert!(
            !requires,
            "a worker's completion cell is agent-doc bookkeeping, not a request: {parsed:#}"
        );
    }

    /// Fail-closed control for the test above: an operator line beside the
    /// same cell that carries the backlog signal keeps the requirement, so
    /// only the cell's own lines leave the scope.
    #[test]
    fn an_operator_line_beside_a_completion_cell_still_requires_backlog_capture() {
        let dir = setup_project();
        let baseline = capture_scope_doc("", &format!("- {COMPLETION_ITEM}\n"), "");
        let cell =
            agent_doc_document::subagent_completion::cell("subagent:review", COMPLETION_ITEM, "k1");
        let current = capture_scope_doc(
            "",
            &format!("- 📥 {COMPLETION_ITEM}\n"),
            &format!(
                "\n{cell}\n\nWhy did the clear in haiven-dev tasks/fpe.md never fire? Add a task for it.\n"
            ),
        );
        let (parsed, requires) =
            capture_scope_preflight(&dir, &baseline, Some(COMPLETION_ITEM), &current);
        assert!(requires, "{parsed:#}");
    }

    /// The backlog signals match whole prose words, so a drained
    /// operator line that only names a `tasks/...` path, a `todo_list.rs`
    /// file, a `#todo-id` or a code span does not arm the gate, while the same
    /// line with a real request does.
    #[test]
    fn a_path_or_id_in_a_drained_prompt_does_not_require_backlog_capture() {
        let dir = setup_project();
        let baseline = capture_scope_doc("", "", "");
        let current = capture_scope_doc(
            "",
            "",
            "\nWhy did the clear in haiven-dev tasks/fpe.md, src/todo_list.rs and #todo-id fail? See `tasks`.\n",
        );
        let (parsed, requires) = capture_scope_preflight(&dir, &baseline, None, &current);
        assert!(
            !requires,
            "paths, ids and code spans are not backlog requests: {parsed:#}"
        );
    }

    #[test]
    fn a_real_request_beside_a_path_still_requires_backlog_capture() {
        let dir = setup_project();
        let baseline = capture_scope_doc("", "", "");
        let current = capture_scope_doc(
            "",
            "",
            "\nWhy did the clear in haiven-dev tasks/fpe.md fail? Add these to the backlog.\n",
        );
        let (parsed, requires) = capture_scope_preflight(&dir, &baseline, None, &current);
        assert!(requires, "{parsed:#}");
    }

    /// Fail-closed control: an unclaimed head this cycle drains keeps the
    /// requirement, so the scoping above is caused by claim / dispatch / strike
    /// state and not by the fixture.
    #[test]
    fn a_drained_capture_head_still_requires_backlog_capture() {
        let dir = setup_project();
        let baseline = capture_scope_doc("", "", "");
        let current = capture_scope_doc("", "- #actionable-review\n", "");
        let (parsed, requires) = capture_scope_preflight(&dir, &baseline, None, &current);
        assert!(
            requires,
            "the head this cycle drains owns its capture: {parsed:#}"
        );
    }

    /// `#capturegatedispatched`: claim `item` and start a worker for it, as a
    /// coordinator does mid-cycle after preflight.
    fn start_worker_mid_cycle(doc: &std::path::Path, item: &str, owner: &str) {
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

    /// The finalize pre-write capture gate for a dispatch-only coordinator
    /// response.
    fn prewrite_capture_gate(doc: &std::path::Path) -> anyhow::Result<()> {
        agent_doc_session_check_io::write_pending_checks::prewrite_pending_capture_check(
            doc,
            "### Re: dispatch — test\n\nStarted a worker for the head.\n",
            &agent_doc_session_check_io::write_pending_checks::PendingWriteFlags {
                strict_closeout: true,
                ..Default::default()
            },
        )
    }

    fn assert_capture_gate_armed(doc: &std::path::Path) {
        let err = prewrite_capture_gate(doc).unwrap_err();
        assert!(
            err.to_string().contains("requested backlog capture"),
            "{err:#}"
        );
    }

    /// `#capturegatedispatched`: preflight left `#actionable-review` drainable
    /// (not claimed, not in `queue_subagent_dispatch`), so the head armed the
    /// requirement. The coordinator then claimed it and started a worker
    /// mid-cycle; the head's capture belongs to that worker, so the closeout
    /// gate releases the requirement preflight fixed.
    #[test]
    fn a_head_claimed_for_a_worker_mid_cycle_releases_the_capture_requirement() {
        let dir = setup_project();
        let baseline = capture_scope_doc("", "", "");
        let current = capture_scope_doc("", "- #actionable-review\n", "");
        let (parsed, requires) = capture_scope_preflight(&dir, &baseline, None, &current);
        assert!(requires, "{parsed:#}");
        let doc = dir.path().join("session.md");
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.backlog_capture_heads.len(), 1);
        assert!(state.backlog_capture_heads[0].contains("[#q-"));
        assert_capture_gate_armed(&doc);

        start_worker_mid_cycle(&doc, &state.backlog_capture_heads[0], "subagent:review");
        prewrite_capture_gate(&doc).expect("the head behind the requirement is worker-owned");
    }

    /// Two heads armed the requirement and the coordinator started a worker
    /// for only one of them: the other is still drained by this cycle, so the
    /// requirement stays armed until it is worker-owned too.
    #[test]
    fn a_partly_claimed_set_of_capture_heads_keeps_the_requirement() {
        let dir = setup_project();
        let baseline = capture_scope_doc("", "", "");
        let current = capture_scope_doc(
            "",
            "- #actionable-review\n- add the leftover cleanup to the backlog\n",
            "",
        );
        let (parsed, requires) = capture_scope_preflight(&dir, &baseline, None, &current);
        assert!(requires, "{parsed:#}");
        let doc = dir.path().join("session.md");
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        // Admission records stable virtual identities immediately; the
        // background reconciler persists their document projection later.
        assert_eq!(state.backlog_capture_heads.len(), 2);
        assert!(state.backlog_capture_heads[0].contains("[#q-"));
        assert!(state.backlog_capture_heads[1].contains("[#q-"));

        start_worker_mid_cycle(&doc, &state.backlog_capture_heads[0], "subagent:review");
        assert_capture_gate_armed(&doc);
        start_worker_mid_cycle(&doc, &state.backlog_capture_heads[1], "subagent:cleanup");
        prewrite_capture_gate(&doc).expect("every head behind the requirement is worker-owned");
    }

    /// Fail-closed: operator text that is not a queue head also arms the
    /// requirement, so preflight records no heads behind it and a worker claim
    /// on the queue head never releases it.
    #[test]
    fn an_armed_line_that_is_not_a_queue_head_keeps_the_requirement() {
        let dir = setup_project();
        let baseline = capture_scope_doc("", "", "");
        let current = capture_scope_doc(
            "",
            "- #actionable-review\n",
            "\nAlso put the flaky retry cleanup in the backlog.\n",
        );
        let (parsed, requires) = capture_scope_preflight(&dir, &baseline, None, &current);
        assert!(requires, "{parsed:#}");
        let doc = dir.path().join("session.md");
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert!(state.backlog_capture_heads.is_empty(), "{state:?}");

        let q_head = parsed["queue_prompts"][0]
            .as_str()
            .expect("admission carries the queue head's stable identity")
            .to_string();
        start_worker_mid_cycle(&doc, &q_head, "subagent:review");
        assert_capture_gate_armed(&doc);
    }

    /// Fail-closed control: the same preset typed as an exchange prompt is a
    /// live request even while the queue head that shares its text is claimed.
    #[test]
    fn an_exchange_request_sharing_a_claimed_head_text_still_requires_backlog_capture() {
        let dir = setup_project();
        let baseline = capture_scope_doc("", "- #actionable-review\n", "");
        let current = capture_scope_doc("", "- 🚧 #actionable-review\n", "\n#actionable-review\n");
        let (parsed, requires) =
            capture_scope_preflight(&dir, &baseline, Some("#actionable-review"), &current);
        assert!(requires, "{parsed:#}");
    }

    #[test]
    fn preflight_probe_ignores_answered_restored_prompt_projection() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let baseline = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: resolved prompt — test\n\n",
            "Resolved.\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let restored = baseline
            .replace(
                "agent_doc_write: crdt\n",
                concat!(
                    "agent_doc_write: crdt\n",
                    "resume: 01900000-0000-7000-8000-000000000000\n",
                ),
            )
            .replace(
                "### Re: resolved prompt — test",
                concat!(
                    "❯ >\n",
                    "❯ > **User prompt:**\n",
                    "❯ >\n",
                    "❯ > Please resolve this prompt.\n",
                    "❯ >\n\n",
                    "### Re: resolved prompt — test",
                ),
            );
        std::fs::write(&doc, &restored).unwrap();

        let mut output = Vec::new();
        run_with_options_to_writer(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
            &mut output,
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&output).unwrap();

        assert_eq!(
            parsed["no_changes"], false,
            "the projection diff must remain visible"
        );
        assert!(
            parsed.get("user_intent_prompt_changes").is_none(),
            "an answered restored envelope must not become fresh operator intent: {:?}",
            parsed.get("user_intent_prompt_changes")
        );
        assert!(
            parsed.get("owned_pane_self_invocation").is_none(),
            "projection chrome must not request recursive owner-pane dispatch"
        );
    }

    #[test]
    fn preflight_boundary_coalesces_exact_document_replay_through_crdt() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let canonical = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "operator text\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n",
        );
        let replayed = canonical.repeat(2);
        std::fs::write(&doc, &replayed).unwrap();
        agent_doc_test_support::publish_editor_text_via_crdt_relay(
            &doc,
            "preflight-replay-test",
            &replayed,
        );

        let (settled, copies) = converge_exact_document_replay_before_preflight(&doc).unwrap();

        assert_eq!(copies, Some(2));
        assert_eq!(settled, canonical);
        let disk = std::fs::read_to_string(&doc).unwrap();
        assert!(
            disk == replayed || disk == canonical,
            "disk may trail the retained projection or contain the editor's exact native save",
        );
        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops.contains("preflight_exact_document_replay action="));
        assert!(ops.contains("transport=crdt driver=lazy_projection"));
        if disk == replayed {
            assert!(
                agent_doc_document_realtime_io::pending_document_write(&doc).is_some(),
                "a trailing disk projection must retain the exact controller target",
            );
        }

        std::fs::remove_file(&doc).unwrap();
    }

    #[test]
    fn preflight_persists_durable_turn_checkpoint() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let base = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:abc -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#durablerecycle] Durable recycle\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(dir.path())
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(dir.path())
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let live = base.replace(
            "<!-- agent:boundary:abc -->\n",
            "do [#durablerecycle]\n<!-- agent:boundary:abc -->\n",
        );
        std::fs::write(&doc, &live).unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
        assert_eq!(state.queue_task_id.as_deref(), Some("#durablerecycle"));
        assert_eq!(state.turn_id.as_deref(), Some("#durablerecycle"));
        assert!(
            state
                .prompt_targets
                .iter()
                .any(|target| target.contains("do [#durablerecycle]")),
            "prompt targets should persist the active prompt: {:?}",
            state.prompt_targets
        );
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(base),
            "preflight must not advance the merge baseline across an unclosed prompt"
        );
        assert_eq!(
            state.file_hash.as_deref(),
            Some(agent_doc_hash::content_hash(&live).as_str()),
            "cycle state should checkpoint the exact current projection"
        );
    }

    #[test]
    fn preflight_fails_closed_when_required_ssh_doc_mapping_resolves_no_targets() {
        let dir = setup_project();
        std::fs::create_dir_all(dir.path().join("tasks")).unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "[ssh.docs.\"tasks/sampleorders.md\"]\nprofile = \"missing\"\n",
        )
        .unwrap();
        let doc = dir.path().join("tasks/sampleorders.md");
        std::fs::write(&doc, "---\nagent: codex\n---\n\n## User\n\nHello\n").unwrap();

        let err = run(&doc).unwrap_err();
        assert!(err.to_string().contains("requires SSH profile `missing`"));
    }
    #[test]
    fn preflight_absorbs_a_stranded_visible_response_without_committing_side_effects() {
        let dir = setup_project();
        let root = dir.path();
        std::fs::create_dir_all(root.join("news/2026-05-01")).unwrap();

        let doc = root.join("session.md");
        let news_index = root.join("news/README.md");
        let news_day = root.join("news/2026-05-01/README.md");
        let old_doc = "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n## Exchange\n\n<!-- agent:exchange patch=append -->\nold body\n<!-- /agent:exchange -->\n";
        std::fs::write(&doc, old_doc).unwrap();
        std::fs::write(&news_index, "old news index\n").unwrap();
        std::fs::write(&news_day, "old news day\n").unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            old_doc,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args([
                "add",
                "session.md",
                "news/README.md",
                "news/2026-05-01/README.md",
            ])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let new_doc = "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n## Exchange\n\n<!-- agent:exchange patch=append -->\nold body\n### Re: create today's news — codex\nresponse\n<!-- /agent:exchange -->\n";
        std::fs::write(&doc, new_doc).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            new_doc,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        std::fs::write(&news_index, "new news index\n").unwrap();
        std::fs::write(&news_day, "new news day\n").unwrap();

        // `#preflightvisibleabsorb`: preflight used to bail here naming `write
        // --commit` (haiven-dev fpe.md 2026-09-29 22:53), so the re-dispatched turn
        // never got a contract. It now commits the stranded response itself.
        if let Err(err) = run(&doc) {
            eprintln!("preflight after the absorb reported (not under test): {err:#}");
        }
        let head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&head.stdout).contains("### Re: create today's news"),
            "preflight must absorb the stranded visible response into HEAD"
        );
        let status = Command::new("git")
            .current_dir(root)
            .args(["status", "--porcelain", "--", "news"])
            .output()
            .unwrap();
        let status = String::from_utf8_lossy(&status.stdout);
        assert!(
            status.contains("news/README.md") && status.contains("news/2026-05-01/README.md"),
            "the absorb commits only the session document, never other tracked edits: {status}"
        );
        let log = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("preflight_visible_response_absorb_succeeded"),
            "{log}"
        );
    }
    #[test]
    fn preflight_fails_closed_on_uncommitted_exchange_drift_without_response_heading() {
        let dir = setup_project();
        let root = dir.path();

        let doc = root.join("sampleorders.md");
        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ deploy v0.4.9\n",
            "### Re: shopcozi mobile CSS fix — glm-5.1\n\n",
            "Patched the mobile CSS and deployed v0.4.9.\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "sampleorders.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        let dirty = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ deploy v0.4.9\n",
            "### Re: shopcozi mobile CSS fix — glm-5.1\n\n",
            "Patched the mobile CSS and deployed v0.4.9.\n\n",
            "Verification:\n",
            "- npm test\n",
            "- docker compose run post-deploy\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, dirty).unwrap();

        let err = run(&doc).expect_err("preflight should block uncommitted exchange drift");
        let message = err.to_string();
        assert!(message.contains("uncommitted exchange changes"));
        assert!(message.contains("agent-doc write --commit"));
        assert!(
            !message.contains("snapshot differs from HEAD"),
            "body-only exchange drift should be diagnosed before generic snapshot drift: {message}"
        );
    }
    #[test]
    fn preflight_file_not_found() {
        let err = run(Path::new("/nonexistent/missing.md")).unwrap_err();
        assert!(err.to_string().contains("file not found"));
    }
    #[test]
    fn preflight_closes_stale_starting_actors_even_when_daily_gc_state_is_fresh() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = "---\nagent_doc_session: test\n---\n\n## User\n\nHello\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_preflight_io::gc::record_auto_gc_run(
            dir.path(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();

        let stale_doc = dir.path().join("tasks/stale-starting.md");
        std::fs::create_dir_all(stale_doc.parent().unwrap()).unwrap();
        std::fs::write(&stale_doc, "body").unwrap();
        let stale_record = agent_doc_controller::actor::ActorRecord {
            document_id: stale_doc.to_string_lossy().to_string(),
            session_id: "session-stale-starting".to_string(),
            generation: 1,
            pane_id: "%71".to_string(),
            window_id: "@7".to_string(),
            harness: "codex".to_string(),
            state: agent_doc_controller::actor::ActorState::Starting,
            last_transition: agent_doc_controller::actor::ActorLastTransition {
                caller: "start".to_string(),
                reason: "session_start".to_string(),
                timestamp: 1,
                prior_generation: 0,
                new_generation: 1,
            },
        };
        agent_doc_controller_io::project_controller::store_actor_record(
            dir.path(),
            Some(0),
            &stale_record,
        )
        .unwrap();

        run(&doc).unwrap();

        let updated = agent_doc_controller_io::project_controller::load_actor_record(
            dir.path(),
            &stale_record.document_id,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            updated.state,
            agent_doc_controller::actor::ActorState::Closed
        );
        assert_eq!(updated.last_transition.caller, "preflight");
        assert_eq!(updated.last_transition.reason, "stale_starting_actor");
    }
    #[test]
    fn preflight_opens_cycle_from_harness_prompt_when_document_has_no_diff() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "prompt_presets:\n",
            "  '#code-review': Please review the codebase. '#follow-up-backlog'\n",
            "  '#follow-up-backlog': Any follow-up items to place in the backlog?\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let _prompt = EnvGuard::set(
            "AGENT_DOC_HARNESS_PROMPT",
            &format!("agent-doc {} #code-review", doc.display()),
        );

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
        assert!(
            state.requires_backlog_capture,
            "harness prompt preset expansion should record backlog capture requirement"
        );
    }
    /// GH #125 gap 1: the operator typed `#upgrade` in the harness chat and the
    /// next trigger's contract still said `no_changes: true`. Chat prompts the
    /// hook hands in make the cycle a real turn: `no_changes` false, a distinct
    /// `diff_type`, the prompts in `chat_prompts` and
    /// `user_intent_prompt_changes`, and an open cycle carrying them.
    #[test]
    fn preflight_carries_hook_chat_prompts_as_a_real_turn() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // Control: the same unchanged document with no chat prompt is idle.
        let mut idle = Vec::new();
        run_with_options_to_writer(&doc, PreflightOptions::default(), &mut idle).unwrap();
        let idle: serde_json::Value = serde_json::from_slice(&idle).unwrap();
        assert_eq!(idle["no_changes"], true, "{idle:#}");
        assert!(idle.get("chat_prompts").is_none(), "{idle:#}");

        let mut output = Vec::new();
        run_with_options_to_writer(
            &doc,
            PreflightOptions {
                chat_prompts: vec!["#upgrade".to_string(), " #upgrade ".to_string()],
                ..PreflightOptions::default()
            },
            &mut output,
        )
        .unwrap();
        let contract: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(contract["no_changes"], false, "{contract:#}");
        assert!(
            contract.get("no_changes_explanation").is_none(),
            "{contract:#}"
        );
        assert_eq!(
            contract["diff_type"],
            agent_doc_prompt_contract::chat_prompt::CHAT_PROMPT_DIFF_TYPE
        );
        assert_eq!(contract["chat_prompts"], serde_json::json!(["#upgrade"]));
        let changes = contract["user_intent_prompt_changes"].as_array().unwrap();
        assert!(
            changes
                .iter()
                .any(|change| change["kind"] == "prompt_target" && change["text"] == "#upgrade"),
            "{contract:#}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
        assert_eq!(state.chat_prompts, vec!["#upgrade".to_string()]);
        assert!(state.prompt_targets.contains(&"#upgrade".to_string()));
    }

    /// GH #139: an operator chat prompt preempts a synthesized queue head, and
    /// the persisted checkpoint must use that same selection verdict. Otherwise
    /// `session-check` demands completion of a `do [#id]` target that this cycle
    /// never selected.
    #[test]
    fn preflight_chat_preemption_releases_unselected_queue_head() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue: start\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue priority preset=\"#spec-test-build-install-commit-push\" -->\n",
            "- do [#active]\n",
            "<!-- /agent:queue -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#active] active work\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let mut output = Vec::new();
        run_with_options_to_writer(
            &doc,
            PreflightOptions {
                chat_prompts: vec!["Answer the operator before draining the queue.".to_string()],
                ..PreflightOptions::default()
            },
            &mut output,
        )
        .unwrap();
        let contract: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            contract["queue_continuation_required"], false,
            "{contract:#}"
        );
        assert!(
            contract
                .get("selected_queue_prompts")
                .is_none_or(|prompts| prompts.as_array().is_some_and(Vec::is_empty)),
            "{contract:#}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.queue_task_id, None);
        assert!(
            state.expect_done_or_gate_ids.is_empty(),
            "preempted queue target must not become a closeout obligation: {:?}",
            state.expect_done_or_gate_ids
        );
        assert!(
            !state
                .prompt_targets
                .iter()
                .any(|target| target.contains("do [#active]")),
            "unselected queue head must not remain in the checkpoint: {:?}",
            state.prompt_targets
        );
        assert!(
            state
                .prompt_targets
                .contains(&"Answer the operator before draining the queue.".to_string())
        );
        let guidance = contract["queue_continuation_guidance"]
            .as_str()
            .unwrap_or("");
        assert!(
            !guidance.contains("#consolepromptdispatch"),
            "an inline queue must keep the next-cycle deferral: {guidance}"
        );
        if guidance.contains("preempts") {
            assert!(
                guidance.contains("the queue resumes on the next cycle"),
                "{guidance}"
            );
        }
    }

    /// `#consolepromptdispatch`: a direct console prompt preempts inline drain
    /// and must still list every subagent head for dispatch this turn. The
    /// continuation text is the contract the main agent follows; a non-empty
    /// dispatch list alone still passed while the guidance said to resume the
    /// queue next cycle.
    #[test]
    fn preflight_chat_prompt_still_dispatches_subagent_heads() {
        let prompt = "Answer the operator and keep dispatching.";
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue: go\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — test\n\n",
            "Answered.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue subagents go -->\n",
            "- do [#alpha]\n",
            "<!-- /agent:queue -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog queue -->\n",
            "- [ ] [#alpha] Keep the main agent free\n",
            "<!-- /agent:backlog -->\n",
        );
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let mut output = Vec::new();
        run_with_options_to_writer(
            &doc,
            PreflightOptions {
                chat_prompts: vec![prompt.to_string()],
                ..PreflightOptions::default()
            },
            &mut output,
        )
        .unwrap();
        let contract: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            dispatch_items(&contract),
            vec!["do [#alpha]".to_string()],
            "{contract:#}"
        );
        assert_eq!(
            contract["queue_continuation_required"], false,
            "{contract:#}"
        );
        assert!(
            contract
                .get("selected_queue_prompts")
                .is_none_or(|prompts| prompts.as_array().is_some_and(Vec::is_empty)),
            "{contract:#}"
        );
        let guidance = contract["queue_continuation_guidance"]
            .as_str()
            .expect("a console prompt must name subagent dispatch");
        assert!(guidance.contains("#consolepromptdispatch"), "{guidance}");
        assert!(guidance.contains("background subagent"), "{guidance}");
        assert!(guidance.contains("stays free"), "{guidance}");
        assert!(
            !guidance.contains("Answer that prompt this turn; the queue resumes on the next cycle"),
            "{guidance}"
        );
        let dispatch_guidance = contract["queue_subagent_dispatch_guidance"]
            .as_str()
            .expect("dispatch guidance stays with the list");
        assert!(
            dispatch_guidance.contains("#consolepromptdispatch"),
            "{dispatch_guidance}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert!(
            state.prompt_targets.contains(&prompt.to_string()),
            "the console prompt remains this turn's answer: {:?}",
            state.prompt_targets
        );
        assert!(
            !state
                .prompt_targets
                .iter()
                .any(|target| target.contains("do [#alpha]")),
            "the subagent head must not become inline work: {:?}",
            state.prompt_targets
        );
    }

    /// GH #595: the operator enqueues prompts while a `queue: go` turn finishes.
    /// Closeout commits them into the baseline, so the next check has no
    /// document diff and the prompts are not inline continuation heads. That
    /// check stays `no_changes` and still lists each free-slot claim. It must
    /// not open a cycle: an empty `preflight_started` cycle blocks the next
    /// admission. A head past the cap stays visible as waiting, not as inline
    /// work.
    #[test]
    fn enqueued_subagent_prompts_open_the_next_check_after_the_turn_commits() {
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "agent: claude\n",
            "queue: go\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — test\n\n",
            "Answered.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:run id=workers subagents=1 go -->\n",
            "- #gh-fix https://github.com/example.test/issues/595\n",
            "- do [#held]\n",
            "<!-- /agent:run -->\n\n",
            "<!-- agent:run id=follow subagents go -->\n",
            "- do [#follow]\n",
            "<!-- /agent:run -->\n",
        );
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let mut output = Vec::new();
        run_with_options_to_writer(&doc, PreflightOptions::default(), &mut output).unwrap();
        let contract: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(contract["no_changes"], true, "{contract:#}");
        assert!(
            contract
                .get("diff_type")
                .is_none_or(|value| value.is_null()),
            "dispatch stays on queue_subagent_dispatch and does not start a diff turn: {contract:#}"
        );
        let items = dispatch_items(&contract);
        assert!(
            items.iter().any(|item| item.contains("issues/595")),
            "the prompt enqueued during the finishing turn must be claimed: {items:?} {contract:#}"
        );
        assert!(
            items.iter().any(|item| item.contains("do [#follow]")),
            "a later subagents run with a free slot must be claimed too: {items:?}"
        );
        let dispatch = contract["queue_subagent_dispatch"].as_array().unwrap();
        assert!(
            dispatch.iter().any(|entry| {
                entry["item"]
                    .as_str()
                    .is_some_and(|item| item.contains("issues/595"))
                    && entry["claim_command"]
                        .as_str()
                        .is_some_and(|command| command.contains("queue claim"))
                    && entry["brief_command"]
                        .as_str()
                        .is_some_and(|command| command.contains("queue brief"))
                    && entry["start_command"]
                        .as_str()
                        .is_some_and(|command| command.contains("queue start"))
            }),
            "{dispatch:?}"
        );
        assert!(
            contract
                .get("selected_queue_prompts")
                .is_none_or(|prompts| prompts.as_array().is_some_and(Vec::is_empty)),
            "subagent heads must not become the inline turn: {contract:#}"
        );
        let waiting = contract["queue_subagent_pool"]["waiting_for_slot"]
            .as_u64()
            .unwrap_or(0);
        assert!(
            waiting >= 1,
            "the head past subagents=1 must say why it waits: {contract:#}"
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap();
        assert!(
            state.as_ref().is_none_or(|state| !state.phase.is_open()),
            "a matching document must not leave an open cycle: {state:?}"
        );
        let guidance = contract["no_changes_explanation"]["guidance"]
            .as_str()
            .unwrap_or("");
        assert!(
            guidance.contains("do [#held]"),
            "a head past the cap must be named as waiting: {guidance}"
        );
    }

    /// An inline queue keeps the older preemption: answer now, resume next cycle.
    #[test]
    fn preflight_chat_prompt_still_defers_an_inline_queue() {
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue: go\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — test\n\n",
            "Answered.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue go -->\n",
            "- do [#alpha]\n",
            "<!-- /agent:queue -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog queue -->\n",
            "- [ ] [#alpha] Keep the main agent free\n",
            "<!-- /agent:backlog -->\n",
        );
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let mut output = Vec::new();
        run_with_options_to_writer(
            &doc,
            PreflightOptions {
                chat_prompts: vec!["Answer the operator before draining the queue.".to_string()],
                ..PreflightOptions::default()
            },
            &mut output,
        )
        .unwrap();
        let contract: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert!(dispatch_items(&contract).is_empty(), "{contract:#}");
        assert_eq!(
            contract["queue_continuation_required"], false,
            "{contract:#}"
        );
        let guidance = contract["queue_continuation_guidance"]
            .as_str()
            .expect("inline preemption must name the next cycle");
        assert!(
            guidance.contains("the queue resumes on the next cycle"),
            "{guidance}"
        );
        assert!(!guidance.contains("#consolepromptdispatch"), "{guidance}");
    }

    /// `#steerbaselineabsorb` (agent-doc-bugs.md, 2026-10-04): the operator
    /// finished `testing to see` as `testing to see if you pick this up.` while
    /// `respond` was committing. The commit absorbed the line, the closeout
    /// steering report announced it as a new prompt for the next cycle, and the
    /// next preflight still said `no_changes: true` because the editor matched
    /// the commit. The report persists it; the next contract carries it.
    #[test]
    fn preflight_carries_steering_absorbed_into_the_closeout_commit() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let prompt = "testing to see if you pick this up.";
        let baseline = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "agent_doc_steering_debounce_ms: 0\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "testing to see\n\n",
            "### Re: testing to see — gpt-5\n\n",
            "Seen.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let first = agent_doc_cycle_state_io::start_preflight(&doc, Some(baseline), Some(baseline))
            .unwrap();
        agent_doc_session_check_io::midturn_steering::seed_for_cycle(
            &doc,
            &first.cycle_id,
            baseline,
            None,
            Vec::new(),
        )
        .unwrap();

        // The operator finishes the line while the closeout commits; the
        // commit (snapshot + cycle) absorbs it.
        let absorbed = baseline.replace("Seen.\n", &format!("Seen.\n\n{prompt}\n"));
        std::fs::write(&doc, &absorbed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &absorbed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "test_commit",
            Some(&absorbed),
            Some(&absorbed),
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&doc)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();

        // The turn-boundary report announces it for the next cycle.
        let mut report = Vec::new();
        agent_doc_session_check_io::midturn_steering::emit_closeout_steering(&doc, &mut report);
        let report = String::from_utf8(report).unwrap();
        assert!(
            report.starts_with(
                agent_doc_document_realtime::midturn_steering::CLOSEOUT_STEERING_MARKER
            ),
            "{report}"
        );
        assert!(report.contains("dispatch=address_now"), "{report}");
        assert!(report.contains(&format!("verbatim: {prompt}")), "{report}");
        assert_eq!(
            agent_doc_session_check_io::absorbed_steering::unanswered_prompts(&doc).unwrap(),
            vec![prompt.to_string()]
        );

        let mut output = Vec::new();
        run_with_options_to_writer(&doc, PreflightOptions::default(), &mut output).unwrap();
        let contract: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(contract["no_changes"], false, "{contract:#}");
        assert!(
            contract.get("no_changes_explanation").is_none(),
            "{contract:#}"
        );
        assert_eq!(
            contract["diff_type"],
            agent_doc_session_check_io::absorbed_steering::ABSORBED_STEERING_DIFF_TYPE
        );
        assert_eq!(
            contract["absorbed_steering_prompts"],
            serde_json::json!([prompt])
        );
        let changes = contract["user_intent_prompt_changes"].as_array().unwrap();
        assert!(
            changes
                .iter()
                .any(|change| change["kind"] == "prompt_target" && change["text"] == prompt),
            "{contract:#}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
        assert_ne!(state.cycle_id, first.cycle_id);
        assert_eq!(state.absorbed_steering_prompts, vec![prompt.to_string()]);
        assert!(state.prompt_targets.contains(&prompt.to_string()));
        // Carried by an admitted cycle: consumed, never carried again.
        assert!(
            agent_doc_session_check_io::absorbed_steering::unanswered_prompts(&doc)
                .unwrap()
                .is_empty()
        );
    }

    /// GH-162: seeding from a second document read can absorb an operator edit
    /// that arrived after the contract's admitted cut. The seed must use the
    /// exact text passed through contract construction, even when disk already
    /// contains a later queue item.
    #[test]
    fn midturn_seed_uses_the_admitted_contract_cut() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let admitted = concat!(
            "---\n",
            "agent_doc_steering_debounce_ms: 0\n",
            "---\n\n",
            "<!-- agent:queue -->\n",
            "- current task\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, admitted).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(admitted), Some(admitted)).unwrap();

        let late = admitted.replace("- current task\n", "- current task\n- late sent item\n");
        std::fs::write(&doc, &late).unwrap();
        seed_midturn_steering(&doc, admitted, Some("current task"), Vec::new()).unwrap();

        let report = agent_doc_session_check_io::midturn_steering::observe(
            &doc,
            agent_doc_session_check_io::midturn_steering::CONSUMER_HOOK,
            true,
        )
        .unwrap()
        .expect("late edit remains observable");
        assert_eq!(report.items.len(), 1, "{report:?}");
        assert_eq!(report.items[0].verbatim, "late sent item");
    }

    /// `#steerbacklogsource` (agent-doc-bugs.md, 2026-10-04): the operator
    /// rewrote the backlog stub `- [ ] [#gvqv] Add a ``` into the full
    /// Dashboard request and the closeout commit absorbed it. Steering reported
    /// the backlog line as `source=exchange dispatch=address_now`, the
    /// absorbed-steering ledger recorded it, and the next preflight carried it
    /// as `absorbed_steering_prompts` + a `prompt_target`. A managed-component
    /// edit is component state: never reported, recorded, or carried. A real
    /// exchange prompt absorbed by the same commit still is.
    fn absorbed_backlog_edit_scenario(exchange_prompt: Option<&str>) -> serde_json::Value {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let baseline = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "agent_doc_steering_debounce_ms: 0\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "testing to see\n\n",
            "### Re: testing to see — gpt-5\n\n",
            "Seen.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#gvqv] Add a ``\n",
            "<!-- /agent:backlog -->\n"
        );
        let backlog_line = "- [ ] [#gvqv] Add a `Dashboard` editor prompt + action to show the Agent Doc dashboard. Can we also support a dashboard md file that live updates?";
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let first = agent_doc_cycle_state_io::start_preflight(&doc, Some(baseline), Some(baseline))
            .unwrap();
        agent_doc_session_check_io::midturn_steering::seed_for_cycle(
            &doc,
            &first.cycle_id,
            baseline,
            None,
            Vec::new(),
        )
        .unwrap();

        // The closeout commit absorbs the backlog rewrite (and the prompt).
        let mut absorbed = baseline.replace("- [ ] [#gvqv] Add a ``", backlog_line);
        if let Some(prompt) = exchange_prompt {
            absorbed = absorbed.replace("Seen.\n", &format!("Seen.\n\n{prompt}\n"));
        }
        std::fs::write(&doc, &absorbed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &absorbed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "test_commit",
            Some(&absorbed),
            Some(&absorbed),
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&doc)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();

        let mut report = Vec::new();
        agent_doc_session_check_io::midturn_steering::emit_closeout_steering(&doc, &mut report);
        let report = String::from_utf8(report).unwrap();
        assert!(!report.contains("gvqv"), "{report}");
        let expected: Vec<String> = exchange_prompt.map(str::to_string).into_iter().collect();
        assert_eq!(
            agent_doc_session_check_io::absorbed_steering::unanswered_prompts(&doc).unwrap(),
            expected
        );
        if let Some(prompt) = exchange_prompt {
            assert!(report.contains(&format!("verbatim: {prompt}")), "{report}");
        }

        let mut output = Vec::new();
        run_with_options_to_writer(&doc, PreflightOptions::default(), &mut output).unwrap();
        let contract: serde_json::Value = serde_json::from_slice(&output).unwrap();
        let carried = contract
            .get("absorbed_steering_prompts")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(
            carried
                .iter()
                .all(|prompt| !prompt.as_str().unwrap_or_default().contains("gvqv")),
            "{contract:#}"
        );
        let changes = contract
            .get("user_intent_prompt_changes")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(
            changes
                .iter()
                .all(|change| !change["text"].as_str().unwrap_or_default().contains("gvqv")),
            "{contract:#}"
        );
        contract
    }

    #[test]
    fn absorbed_backlog_edit_is_never_carried_as_steering() {
        let contract = absorbed_backlog_edit_scenario(None);
        assert!(
            contract
                .get("absorbed_steering_prompts")
                .and_then(|value| value.as_array())
                .is_none_or(|prompts| prompts.is_empty()),
            "{contract:#}"
        );
        assert_ne!(
            contract["diff_type"],
            agent_doc_session_check_io::absorbed_steering::ABSORBED_STEERING_DIFF_TYPE,
            "{contract:#}"
        );
    }

    #[test]
    fn absorbed_exchange_prompt_beside_a_backlog_edit_is_still_carried() {
        let prompt = "testing to see if you pick this up.";
        let contract = absorbed_backlog_edit_scenario(Some(prompt));
        assert_eq!(
            contract["absorbed_steering_prompts"],
            serde_json::json!([prompt]),
            "{contract:#}"
        );
        let changes = contract["user_intent_prompt_changes"].as_array().unwrap();
        assert!(
            changes
                .iter()
                .any(|change| change["kind"] == "prompt_target" && change["text"] == prompt),
            "{contract:#}"
        );
    }

    #[test]
    fn preflight_opens_cycle_from_active_queue_when_document_has_no_diff() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue_active: true\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto go -->\n",
            "- do [#oobpmt]\n",
            "<!-- /agent:queue -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#oobpmt] Fix OOB prompt absorption.\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            state.phase,
            agent_doc_turn::CyclePhase::PreflightStarted,
            "active queue prompt should open a cycle even when the file matches the snapshot"
        );
    }

    #[test]
    fn preflight_persists_selected_free_text_queue_head_in_cycle_state() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let head = "Migrate the sample storefront to the replacement host";
        let content = format!(
            "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\nqueue_active: true\n---\n\n## Exchange\n\n<!-- agent:exchange patch=append -->\n### Re: prior — gpt-5\n\nDone.\n<!-- /agent:exchange -->\n\n<!-- agent:queue auto go -->\n- {head}\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.selected_free_text_queue_heads.len(), 1);
        assert!(
            state.selected_free_text_queue_heads[0].starts_with(&format!("{head} [#q-")),
            "cycle state must retain the admitted stable identity: {state:?}"
        );
    }

    #[test]
    fn preflight_non_active_queue_edit_updates_future_state_without_retargeting_turn() {
        // A settled edit to a non-selected queue head must update the future queue
        // state, but it must not become this turn's prompt while the selected
        // head remains unchanged.
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let snapshot_content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue_active: true\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- 🚧 do [#active]\n",
            "- do [#future-old]\n",
            "<!-- /agent:queue -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#active] active work\n",
            "- [ ] [#future-new] future work\n",
            "<!-- /agent:backlog -->\n"
        );
        let current_content = snapshot_content.replace("do [#future-old]", "do [#future-new]");
        std::fs::write(&doc, &current_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.queue_task_id.as_deref(), Some("#active"));
        assert!(
            state
                .prompt_targets
                .iter()
                .all(|target| !target.contains("#future-new")),
            "future queue edit must not retarget the active turn: {:?}",
            state.prompt_targets
        );
        crate::run_background_queue_maintenance(&doc, false).unwrap();
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap.contains("do [#future-new]"),
            "snapshot must adopt the future queue edit for later turns:\n{snap}"
        );
    }

    #[test]
    fn preflight_auto_dag_queue_edit_cannot_preempt_in_progress_head() {
        // GH #162: dependency maintenance may reorder pending work, but a
        // future queue edit cannot preempt the head whose turn is already in
        // progress.
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let snapshot_content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue_active: true\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue priority go -->\n",
            "- 🚧 do [#active] after=#blocker\n",
            "- 📥 do [#old]\n",
            "<!-- /agent:queue -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#active] active work after=#blocker\n",
            "- [ ] [#blocker] blocker work\n",
            "<!-- /agent:backlog -->\n"
        );
        let current_content = snapshot_content.replace("do [#old]", "do [#blocker]");
        std::fs::write(&doc, &current_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();
        crate::run_background_queue_maintenance(&doc, false).unwrap();

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(
            updated.contains("- ### 🚧 do [#active] after=#blocker\n- ### 📥 do [#blocker]"),
            "auto-DAG must preserve the in-progress head and order the new dependency behind it:\n{updated}"
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.queue_task_id.as_deref(), Some("#active"));
    }

    #[test]
    fn preflight_exchange_edit_stays_active_turn_affecting_with_future_queue_edit() {
        // Exchange edits are direct turn input. Even when the same edit also
        // updates a non-selected future queue head, the exchange delta must keep
        // the turn scoped to the operator's latest exchange text instead of being
        // absorbed as future queue state.
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let snapshot_content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue_active: true\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue go -->\n",
            "- 🚧 do [#active]\n",
            "- do [#future-old]\n",
            "<!-- /agent:queue -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#active] active work\n",
            "- [ ] [#future-new] future work\n",
            "<!-- /agent:backlog -->\n"
        );
        let current_content = snapshot_content
            .replace("do [#future-old]", "do [#future-new]")
            .replace(
                "Done.\n<!-- /agent:exchange -->",
                "Done.\n\nOperator follow-up.\n<!-- /agent:exchange -->",
            );
        std::fs::write(&doc, &current_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_ne!(
            state.queue_task_id.as_deref(),
            Some("#active"),
            "exchange edit must not be collapsed into queue-head-only continuation"
        );
        assert!(
            state
                .prompt_targets
                .iter()
                .any(|target| target.contains("Operator follow-up")),
            "exchange edit must remain prompt-bearing: {:?}",
            state.prompt_targets
        );
    }
    #[test]
    fn preflight_unresolved_exchange_tail_preempts_queue_even_when_snapshot_matches() {
        // #prompt-preempts-auto-queue: a live unresolved exchange prompt is
        // authoritative turn input even when it was already mirrored into the
        // snapshot, leaving ordinary diff with no user-prompt delta. Preflight
        // must synthesize the exchange prompt instead of selecting the active
        // queue head.
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue: start\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior - gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:test -->\n",
            "Please answer this exchange prompt before the queue.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue priority preset=\"#spec-test-build-install-commit-push\" -->\n",
            "- do [#active]\n",
            "<!-- /agent:queue -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#active] active work\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_ne!(
            state.queue_task_id.as_deref(),
            Some("#active"),
            "baselined unresolved exchange prompt must preempt active queue head"
        );
        assert!(
            state.expect_done_or_gate_ids.is_empty(),
            "preempted queue target must not become a closeout obligation: {:?}",
            state.expect_done_or_gate_ids
        );
        assert!(
            state
                .prompt_targets
                .iter()
                .any(|target| target
                    .contains("Please answer this exchange prompt before the queue.")),
            "preflight should synthesize the unresolved exchange prompt: {:?}",
            state.prompt_targets
        );
    }

    #[test]
    fn preflight_names_a_supervisor_scoped_start_queue_instead_of_going_silent() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue: start\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue start preset=\"#spec-test-build-install-commit-push\" -->\n",
            "- do [#active]\n",
            "<!-- /agent:queue -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#active] active work\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let mut output = Vec::new();
        run_with_options_to_writer(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
            &mut output,
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&output).unwrap();

        assert_eq!(parsed["queue_drainable_head_count"], 0);
        assert_eq!(parsed["queue_continuation_required"], false);
        let guidance = parsed["queue_continuation_guidance"]
            .as_str()
            .expect("supervisor-scoped activation must emit guidance");
        assert!(guidance.contains("supervisor idle-watch"));
        assert!(guidance.contains("NOT a stalled or drained queue"));
        assert!(guidance.contains("queue: go"));
    }

    /// `#bgclearpolicy`: preflight surfaces the queue's auto-clear setting —
    /// on by default, off with `disable-auto-clear` — and, with no ready
    /// supervisor to receive the boundary, keeps the in-session continuation.
    #[test]
    fn preflight_reports_queue_auto_clear_setting() {
        for (marker, expected) in [
            ("<!-- agent:queue go -->", true),
            ("<!-- agent:queue go disable-auto-clear -->", false),
        ] {
            let dir = setup_project();
            let doc = dir.path().join("session.md");
            let content = format!(
                "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\nqueue: go\n---\n\n## Exchange\n\n<!-- agent:exchange patch=append -->\n### Re: prior — gpt-5\n\nDone.\n<!-- /agent:exchange -->\n\n{marker}\n- review the release notes\n- tidy the changelog\n<!-- /agent:queue -->\n"
            );
            std::fs::write(&doc, &content).unwrap();
            agent_doc_snapshot_io::checkpoint_document_baseline(
                &doc,
                &content,
                agent_doc_ops_log_io::log_op,
            )
            .unwrap();

            let mut output = Vec::new();
            run_with_options_to_writer(
                &doc,
                PreflightOptions {
                    probe: true,
                    ..Default::default()
                },
                &mut output,
            )
            .unwrap();
            let parsed: serde_json::Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(parsed["queue_auto_clear"], expected, "{marker}: {parsed:#}");
            assert!(
                parsed.get("queue_auto_clear_yield").is_none(),
                "{marker}: a probe never yields: {parsed:#}"
            );
        }
    }

    #[test]
    fn preflight_does_not_open_cycle_from_active_queue_slash_command() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue_active: true\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto go -->\n",
            "-   /clear  \n",
            "<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();

        if let Some(state) = agent_doc_cycle_state_io::load(&doc).unwrap() {
            assert!(
                !state.is_open(),
                "slash-only active queue heads must be supervisor handoffs, not response cycles: {:?}",
                state
            );
        }
        assert_eq!(
            agent_doc_queue_io::queue_continuation::detect(&doc)
                .unwrap()
                .map(|continuation| continuation.head_prompt),
            Some("  /clear  ".to_string()),
            "the literal queue head must stay live for the supervisor"
        );
    }
    #[test]
    fn preflight_probe_is_read_only_even_with_dispatchable_queue_work() {
        // #preflight-probe-side-effect-free: the SAME active-queue input that
        // opens a `preflight_started` cycle in the dispatch path (see
        // `preflight_opens_cycle_from_active_queue_when_document_has_no_diff`)
        // must leave no document, snapshot, baseline, claims, or cycle mutation
        // when run as a pure inspection probe, so a diagnostic preflight never
        // wedges a later `session-check`.
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue: go\n",
            "queue_active: true\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n\n",
            "## Backlog\n\n",
            "<!-- agent:backlog priority queue -->\n",
            "- [ ] [#oobpmt] Fix OOB prompt absorption.\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let snapshot_before = agent_doc_snapshot_io::load_document_baseline(&doc).unwrap();
        let claims_log = dir.path().join(".agent-doc/claims.log");
        std::fs::write(&claims_log, "claim-one\n").unwrap();

        run_with_options(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc).unwrap(),
            snapshot_before
        );
        assert_eq!(std::fs::read_to_string(&claims_log).unwrap(), "claim-one\n");
        assert!(
            agent_doc_cycle_state_io::load(&doc).unwrap().is_none(),
            "probe must not create or advance cycle state"
        );
    }
    #[test]
    fn queue_convergence_realigns_baseline_so_finalize_sees_no_false_drift() {
        // #qconvbaseline regression: when queue maintenance converges the live
        // buffer to a corrected queue shape, the baseline saved BEFORE maintenance
        // (pre-convergence) makes every finalize read the converged queue as
        // `live_prompt_drift_after_preflight`. Re-aligning the baseline with the
        // post-maintenance snapshot must clear that false drift while a genuine
        // user edit would still trip the guard.
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let pre = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue: go\n",
            "queue_active: true\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Todo\n\n",
            "- [ ] preserve maintenance identity\n\n",
            "<!-- agent:queue go -->\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog priority queue -->\n",
            "- [ ] [#alpha] run the alpha task\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, pre).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            pre,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // Simulate run.rs:570 — baseline captured from pre-maintenance content.
        checkpoint_baseline_content(&doc, pre);

        // Queue maintenance mirrors the backlog `queue`-attr id into the queue and
        // updates the snapshot to that converged shape.
        let _ = agent_doc_preflight_io::run_queue_maintenance(&doc, None).unwrap();
        let converged = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_ne!(
            converged, pre,
            "precondition: queue maintenance must have converged the queue shape"
        );

        // Detached/no-listener maintenance writes the same authoritative cut to
        // disk and the snapshot. A later binary-owned update (todo-id backfill in
        // production) must not be replaced by a stale queue-only projection.
        let maintained_before_queue = pre.replace(
            "- [ ] preserve maintenance identity",
            "- [ ] [#keep] preserve maintenance identity",
        );
        let maintained = converged.replace(
            "- [ ] preserve maintenance identity",
            "- [ ] [#keep] preserve maintenance identity",
        );
        std::fs::write(&doc, &maintained).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &maintained,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        assert!(
            !maybe_realign_baseline_to_editor_queue_convergence(&doc, &maintained_before_queue),
            "disk/snapshot convergence must retain the fresh complete checkpoint"
        );
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            maintained,
            "queue realignment must not regress intervening binary maintenance"
        );

        // A plugin listener instead advances only the snapshot/editor buffer.
        // Disk and the safe pre-queue checkpoint already carry the todo-id
        // maintenance; only the queue shape is newer in the live snapshot.
        std::fs::write(&doc, &maintained_before_queue).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &maintained,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // Helper: splice an agent response into the exchange (no user edit).
        let with_response = |d: &str| {
            d.replace(
                "<!-- /agent:exchange -->",
                "### Re: do [#alpha] — gpt-5\n\nAnswered.\n<!-- /agent:exchange -->",
            )
        };
        let candidate = with_response(&maintained); // editor buffer + response
        let content_ours_pre = with_response(&maintained_before_queue);

        // The bug: with the pre-maintenance baseline, the converged queue reads as drift.
        assert!(
            ipc_snapshot_would_absorb_live_prompt_drift_after_preflight(
                &maintained_before_queue,
                &candidate,
                &content_ours_pre,
            ),
            "pre-maintenance baseline must (incorrectly) flag the convergence as drift"
        );

        // The fix: re-align the baseline by splicing the converged queue into the
        // pre-maintenance content (preserving exchange/boundary).
        assert!(
            maybe_realign_baseline_to_editor_queue_convergence(&doc, &maintained_before_queue),
            "editor-only convergence must re-align the baseline"
        );
        let baseline_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .expect("re-aligned state.db baseline");
        assert!(
            baseline_after.contains("[#alpha]"),
            "re-aligned baseline must carry the converged queue shape"
        );
        assert!(
            baseline_after.contains("[#keep]"),
            "re-aligned baseline must retain prior binary maintenance"
        );
        let realigned = baseline_after;
        let content_ours_aligned = with_response(&realigned);
        assert!(
            !ipc_snapshot_would_absorb_live_prompt_drift_after_preflight(
                &realigned,
                &candidate,
                &content_ours_aligned,
            ),
            "re-aligned baseline must NOT flag the queue convergence as drift"
        );

        // Guard preserved: a GENUINE concurrent user edit still trips the drift guard.
        let user_edited = candidate.replace(
            "<!-- /agent:exchange -->",
            "❯ a brand new user prompt typed mid-turn\n<!-- /agent:exchange -->",
        );
        assert!(
            ipc_snapshot_would_absorb_live_prompt_drift_after_preflight(
                &realigned,
                &user_edited,
                &content_ours_aligned,
            ),
            "a real concurrent user prompt edit must STILL be detected as drift"
        );
    }

    #[test]
    fn run_queue_maintenance_does_not_sync_icebox_into_empty_queue() {
        // Parked icebox work must not become the next active prompt just because the
        // queue and backlog are drained. Move the item to backlog or mark the item
        // with an explicit enqueue token when it should run.
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue: go\n",
            "queue_active: true\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog queue=append -->\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:icebox queue=append -->\n",
            "- [ ] [#parked] parked follow-up\n",
            "<!-- /agent:icebox -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let state = agent_doc_preflight_io::run_queue_maintenance(&doc, None).unwrap();
        let updated = std::fs::read_to_string(&doc).unwrap();

        assert!(
            !updated.contains("- do [#parked]"),
            "icebox queue attr must not auto-populate a drained queue:\n{updated}"
        );
        assert!(
            state.synced_queue_ids.is_empty(),
            "icebox ids must not be reported as synced queue ids: {:?}",
            state.synced_queue_ids
        );
    }
    #[test]
    fn run_queue_maintenance_normalizes_boolean_true_queue_attrs() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue priority=true preset=\"#spec-test-build-install-commit-push\"=true go=true -->\n",
            "- do [#alpha]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#alpha] run the alpha task\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let state = agent_doc_preflight_io::run_queue_maintenance(&doc, None).unwrap();
        let updated = std::fs::read_to_string(&doc).unwrap();

        assert_eq!(state.queue_active, Some(true));
        assert!(
            updated.contains(
                "<!-- agent:queue priority preset=\"#spec-test-build-install-commit-push\" go -->"
            ),
            "queue tag should be canonical:\n{updated}"
        );
        assert!(
            !updated.contains("=true"),
            "malformed attrs repaired:\n{updated}"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap.contains(
                "<!-- agent:queue priority preset=\"#spec-test-build-install-commit-push\" go -->"
            ),
            "snapshot queue tag should be canonical:\n{snap}"
        );
        assert!(
            !snap.contains("=true"),
            "snapshot malformed attrs repaired:\n{snap}"
        );
    }
    /// GH #227 (operator decision): `preset=""` on the queue marker is the
    /// operator's explicit "no preset". Queue maintenance rewrites the tag each
    /// cycle, so it must leave that marker byte-identical in both the document
    /// and the snapshot.
    #[test]
    fn run_queue_maintenance_preserves_explicit_empty_preset() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let marker = "<!-- agent:queue subagents preset=\"\" priority go -->\n";
        let content = format!(
            "---\n\
             agent_doc_session: test\n\
             agent_doc_format: template\n\
             agent_doc_write: crdt\n\
             queue: go\n\
             ---\n\n\
             <!-- agent:exchange patch=append -->\n\
             ### Re: prior — gpt-5\n\nDone.\n\
             <!-- /agent:exchange -->\n\n\
             {marker}\
             - do [#alpha]\n\
             <!-- /agent:queue -->\n\n\
             <!-- agent:backlog -->\n\
             - [ ] [#alpha] run the alpha task\n\
             <!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_preflight_io::run_queue_maintenance(&doc, None).unwrap();
        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(
            updated.contains(marker),
            "explicit empty preset preserved:\n{updated}"
        );
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(snap.contains(marker), "snapshot preserved too:\n{snap}");
    }
    #[test]
    fn preflight_flags_inactive_queue_when_changed_this_cycle() {
        // Counterpart guard (Scenario B): when the operator adds content to an
        // inactive queue this cycle (snapshot empty queue, file has a new live
        // item), the residue warning must still fire so the user knows the
        // `do [#id]` they added will not run while the queue is inactive.
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let snapshot_content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue: pause\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\nDone.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n"
        );
        let current_content = snapshot_content.replace(
            "<!-- agent:queue -->\n<!-- /agent:queue -->",
            "<!-- agent:queue -->\n- do [#freshly-added]\n<!-- /agent:queue -->",
        );
        std::fs::write(&doc, &current_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let state = agent_doc_preflight_io::run_queue_maintenance(&doc, None).unwrap();

        assert!(
            state
                .warnings
                .iter()
                .any(|w| w.code == "inactive_queue_residue"),
            "inactive queue changed this cycle must warn residue: {:?}",
            state.warnings
        );
    }
    #[test]
    fn preflight_clears_completed_auto_queue_when_no_prompts_remain() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue_active: false\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto -->\n",
            "preset #spec-test-build-install-commit-push\n",
            "- ~do [#crossdocpend]~\n",
            "- ~do [#spfxnorm]~\n",
            "<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();
        crate::run_background_queue_maintenance(&doc, false).unwrap();

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(updated.contains("<!-- agent:queue -->\n<!-- /agent:queue -->"));
        assert!(!updated.contains("agent:queue auto"));
        assert!(!updated.contains("preset #spec-test-build-install-commit-push"));
        assert!(!updated.contains("[#crossdocpend]"));
        assert!(!updated.contains("[#spfxnorm]"));
        // #queuestopretire: the `auto` gesture activated the queue and it
        // drained, so the control is cleared rather than written as `stop`.
        assert!(!updated.contains("queue: stop") && !updated.contains("queue_active:"));

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(snap.contains("<!-- agent:queue -->\n<!-- /agent:queue -->"));
        assert!(!snap.contains("agent:queue auto"));
        assert!(!snap.contains("[#crossdocpend]"));
        assert!(!snap.contains("[#spfxnorm]"));
    }
    #[test]
    fn preflight_clears_completed_non_auto_queue_without_snapshot_proof() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue_active: false\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- ~do [#item-a]~\n",
            "- ~do [#item-b]~\n",
            "<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();
        crate::run_background_queue_maintenance(&doc, false).unwrap();

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(
            updated.contains("<!-- agent:queue -->\n<!-- /agent:queue -->"),
            "completed non-auto queue should be cleared without snapshot proof:\n{updated}"
        );
        assert!(!updated.contains("[#item-a]"));
        assert!(!updated.contains("[#item-b]"));
        assert!(
            !updated.contains("queue:"),
            "a drain clears the control: {updated}"
        );
    }
    #[test]
    fn preflight_does_not_clear_live_inactive_queue_without_snapshot_proof() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue: pause\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- ~do [#done-item]~\n",
            "- 📥 do [#still-live]\n",
            "<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();
        crate::run_background_queue_maintenance(&doc, false).unwrap();

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(
            updated.contains("- ### 📥 do [#still-live]"),
            "queue with live prompts must not be cleared:\n{updated}"
        );
    }
    #[test]
    fn preflight_clears_completed_non_auto_queue_when_snapshot_was_active() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let snapshot_content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "queue_active: true\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "dispatch #spec-test-build-install-commit-push\n",
            "- ~do [#cspe]~\n",
            "<!-- /agent:queue -->\n"
        );
        let current_content = snapshot_content.replace("queue_active: true", "queue_active: false");
        std::fs::write(&doc, &current_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();
        crate::run_background_queue_maintenance(&doc, false).unwrap();

        let updated = std::fs::read_to_string(&doc).unwrap();
        assert!(
            updated.contains("<!-- agent:queue -->\n<!-- /agent:queue -->"),
            "proven drained non-auto queue should be cleared:\n{updated}"
        );
        assert!(!updated.contains("dispatch #spec-test-build-install-commit-push"));
        assert!(!updated.contains("[#cspe]"));
        assert!(
            !updated.contains("queue:"),
            "a drain clears the control: {updated}"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(snap.contains("<!-- agent:queue -->\n<!-- /agent:queue -->"));
        assert!(!snap.contains("dispatch #spec-test-build-install-commit-push"));
        assert!(!snap.contains("[#cspe]"));
        assert!(
            !snap.contains("queue:"),
            "a drain clears the control: {snap}"
        );
    }
    #[test]
    fn preflight_does_not_swallow_user_prose_that_mentions_head() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let baseline = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        let current = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "agent_doc_write: crdt\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "`❯ ` prompt prefix is being stripped away by the uncommitted user affordance that adds the ` (HEAD)` suffix. spec-test-build-install-commit-push\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
    }
    #[test]
    fn preflight_auto_commits_open_write_applied_cycle() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = "---\nsession: test\n---\n\n## User\n\nHello\n\n## Assistant\n\nAnswer\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_template",
            Some(content),
            Some(content),
        )
        .unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert_eq!(state.last_event, "commit_success");
    }
    /// Phase 3 (#jbccc3): the jb_cache_conflict_cancel pattern leaves a cycle
    /// marked `Committed` while the snapshot still has the visible response
    /// and `HEAD` does not — the commit boundary never actually landed (e.g.
    /// the user canceled the JB File Cache Conflict dialog mid-IPC, or a
    /// sibling compact-exchange closed the cycle while a separate `finalize`
    /// race lost its write). Without recovery, `preflight` bails on the next
    /// invocation. With Phase 3, the recoverable pattern triggers an
    /// automatic `git::commit` and the cycle lands cleanly.
    #[test]
    fn preflight_auto_recovers_jb_cache_conflict_cancel_committed_with_snapshot_drift() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");

        let original = "---\nsession: test\n---\n\n## User\n\nHello\n";
        std::fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        // Simulate the post-cancel state: snapshot and working tree both
        // contain the response, HEAD does not, cycle is marked Committed.
        let patched = "---\nsession: test\n---\n\n## User\n\nHello\n\n## Assistant\n\nReply\n";
        std::fs::write(&doc, patched).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            patched,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_template",
            Some(patched),
            Some(patched),
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(patched),
            Some(patched),
        )
        .unwrap();
        let pre_state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(pre_state.phase, agent_doc_turn::CyclePhase::Committed);
        assert!(matches!(
            agent_doc_snapshot_io::verify_snapshot_committed(&doc).unwrap(),
            agent_doc_snapshot_io::SnapshotCommitStatus::SnapshotDiffersFromHead { .. }
        ));
        assert!(
            agent_doc_session_check_io::detect_jb_cache_conflict_cancel_recoverable(&doc).unwrap(),
            "preconditions: cancel pattern should be detected before recovery"
        );

        run(&doc).unwrap();

        assert!(matches!(
            agent_doc_snapshot_io::verify_snapshot_committed(&doc).unwrap(),
            agent_doc_snapshot_io::SnapshotCommitStatus::Committed
        ));
        let show = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&show.stdout).contains("Reply"),
            "HEAD should now contain the response after auto-recovery"
        );
    }
    /// Phase 3 (#jbccc3): the direct Cancel shape can also leave the cycle at
    /// `write_applied` rather than `committed`: the response is visible and
    /// saved in the snapshot, but the post-write commit never landed in HEAD.
    /// The next preflight must treat that as the same recoverable
    /// jb_cache_conflict_cancel pattern and close the missing commit boundary.
    #[test]
    fn preflight_auto_recovers_jb_cache_conflict_cancel_write_applied_with_snapshot_drift() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");

        let original = "---\nsession: test\n---\n\n## User\n\nHello\n";
        std::fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let patched = "---\nsession: test\n---\n\n## User\n\nHello\n\n## Assistant\n\nReply\n";
        std::fs::write(&doc, patched).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            patched,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_template",
            Some(patched),
            Some(patched),
        )
        .unwrap();

        let pre_state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(pre_state.phase, agent_doc_turn::CyclePhase::WriteApplied);
        assert!(matches!(
            agent_doc_snapshot_io::verify_snapshot_committed(&doc).unwrap(),
            agent_doc_snapshot_io::SnapshotCommitStatus::SnapshotDiffersFromHead { .. }
        ));
        assert!(
            agent_doc_session_check_io::detect_jb_cache_conflict_cancel_recoverable(&doc).unwrap(),
            "preconditions: write_applied cancel pattern should be detected before recovery"
        );

        run(&doc).unwrap();

        assert!(matches!(
            agent_doc_snapshot_io::verify_snapshot_committed(&doc).unwrap(),
            agent_doc_snapshot_io::SnapshotCommitStatus::Committed
        ));
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        let show = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&show.stdout).contains("Reply"),
            "HEAD should now contain the response after write_applied auto-recovery"
        );
    }
    /// `#hookcontractlost`: document-only closeout drift used to be a
    /// self-sustaining wedge. Preflight owns recovery *before* diffing, so
    /// `enforce_no_uncommitted_closeout_drift` bailing aborted the
    /// `UserPromptSubmit` hook before it could emit a cycle contract — and the
    /// remedy the error named (`agent-doc commit`) can only be run by the
    /// operator, because the agent is correctly instructed never to shell
    /// preflight itself. Nothing else clears the drift, so every following turn
    /// hit the same bail (observed across three consecutive turns on
    /// 2026-08-09).
    ///
    /// Unlike the jb_cache_conflict_cancel shapes above, there is no response
    /// body in play: the drift is document-only, so the recovery classifier
    /// reports `Clean` and the binary-owned commit boundary closes it
    /// losslessly.
    #[test]
    fn preflight_auto_commits_document_only_closeout_drift_instead_of_wedging() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");

        let original = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            // Held queue: this test is about closeout drift, not about the
            // default-`go` activation a bare queue now gets (`#queuegodefault`).
            "queue: pause\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ hello\n\n",
            "### Re: hello — opus-4-6\n\n",
            "Answered.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:status -->\n",
            "idle\n",
            "<!-- /agent:status -->\n\n",
            "<!-- agent:queue -->\n",
            "- 📥 do [#work]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#work] verify workflow\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        commit_all(root, "add doc", None);

        // Document-only drift: a binary-owned `status` line moved in the
        // snapshot only. The answered exchange is byte-identical and no
        // response body is pending. The working file stays at HEAD, so this is
        // NOT the jb_cache_conflict_cancel shape (which requires
        // document == snapshot) and falls through to the bail this test covers.
        let drifted = original.replace("idle\n", "draining\n").replace(
            "- [ ] [#work] verify workflow",
            "- [ ] 🚧 [#work] verify workflow",
        );
        assert_ne!(drifted, original, "precondition: drift must be real");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &drifted,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(&drifted),
            Some(&drifted),
        )
        .unwrap();

        assert!(
            matches!(
                agent_doc_snapshot_io::verify_snapshot_committed(&doc).unwrap(),
                agent_doc_snapshot_io::SnapshotCommitStatus::SnapshotDiffersFromHead { .. }
            ),
            "precondition: snapshot must differ from HEAD"
        );
        assert!(
            !agent_doc_session_check_io::detect_jb_cache_conflict_cancel_recoverable(&doc).unwrap(),
            "precondition: this must NOT be the jb_cache_conflict_cancel shape, \
             otherwise the pre-existing recovery would handle it and prove nothing"
        );
        assert!(
            agent_doc_closeout_runtime_io::document_only_drift_is_commit_recoverable(&doc),
            "precondition: drift must classify as document-only (recovery state Clean)"
        );

        // Before the fix this bailed, aborting contract emission.
        run(&doc).expect("preflight must recover document-only drift in place");

        assert!(
            matches!(
                agent_doc_snapshot_io::verify_snapshot_committed(&doc).unwrap(),
                agent_doc_snapshot_io::SnapshotCommitStatus::Committed
            ),
            "document-only drift should be committed, clearing the wedge"
        );
    }

    #[test]
    fn preflight_document_only_recovery_commits_current_authority_over_stale_snapshot() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");

        let original = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ hello\n\n",
            "### Re: hello — opus-4-6\n\n",
            "Answered.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:status -->\n",
            "idle\n",
            "<!-- /agent:status -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#base] original work\n",
            "<!-- /agent:backlog -->\n",
        );
        std::fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        commit_all(root, "add doc", None);

        let stale_snapshot = original
            .replace("idle\n", "stale snapshot\n")
            .replace("[#base] original work", "[#stale] stale work");
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &stale_snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let current = original
            .replace("idle\n", "ready\n")
            .replace("[#base] original work", "[#current] current editor work");
        std::fs::write(&doc, &current).unwrap();

        assert!(
            agent_doc_closeout_runtime_io::document_only_drift_is_commit_recoverable(&doc),
            "terminal current-authority drift without a response must be recoverable"
        );
        run(&doc).expect("preflight must commit current authority instead of the stale snapshot");

        let committed = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("preflight recovery must commit the document");
        assert!(
            committed.contains("[#current] current editor work")
                && !committed.contains("[#stale] stale work"),
            "preflight must commit current authority, not the stale recovery snapshot:\n{committed}"
        );
    }

    #[test]
    fn preflight_commits_queue_maintenance_on_a_no_changes_cycle() {
        // `#qmaintorphan`: comprehensive queue maintenance now runs after the
        // bounded admission result is emitted. On a `no_changes` cycle SKILL.md
        // tells the agent to stop without persisting, so the detached worker must
        // commit any maintenance mutation it writes; otherwise it would leave the
        // visible document and snapshot ahead of HEAD — the recoverable
        // `SnapshotDiffersFromHead` split that `doctor` reports and that the next
        // commit path can read as an unanswered typed-component edit.
        //
        // The mutation here is queue-tag attr normalization (the same one
        // `run_queue_maintenance_normalizes_boolean_true_queue_attrs` covers). The
        // only head is `[operator-verify]`, so nothing is drainable and no
        // synthetic queue-head prompt diff is synthesized (`#rt83`) — that is what
        // keeps this a genuine `no_changes` cycle.
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");

        let original = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — opus-5\n\nDone.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue priority=true go=true -->\n",
            "- do [#opv]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#opv] [operator-verify] needs a human eyeball, do not auto-drain\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        commit_all(root, "add doc", None);

        let head_before = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(
            head_before.contains("priority=true"),
            "precondition: the un-normalized queue tag starts out committed:\n{head_before}"
        );

        run(&doc).expect("preflight must run a no-changes cycle");
        crate::run_background_queue_maintenance(&doc, true).unwrap();

        let live_after = std::fs::read_to_string(&doc).unwrap();
        assert!(
            !live_after.contains("priority=true"),
            "precondition: maintenance must have normalized the queue tag in the visible \
             document, otherwise this fixture is not exercising a maintenance mutation:\n{live_after}"
        );

        let head_after = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(
            !head_after.contains("priority=true"),
            "queue maintenance mutated the document but never committed it, leaving the \
             snapshot and working tree ahead of HEAD (#qmaintorphan):\n{head_after}"
        );
    }

    #[test]
    fn preflight_auto_commits_abandoned_prompt_queue_snapshot_and_continues() {
        // #abandonedpromptcommit: a stale preflight can be abandoned after the
        // prompt has already been mirrored into queue/backlog and checkpointed as
        // the snapshot. The next Run Agent Doc invocation must perform the
        // binary-owned commit recovery itself instead of asking for manual
        // `commit` + `session-check` commands.
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");

        let original = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "queue: go\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        commit_all(root, "add doc", None);

        let live = original
            .replace(
                "<!-- agent:queue -->\n<!-- /agent:queue -->",
                "<!-- agent:queue -->\n- 🚧 do [#recover]\n<!-- /agent:queue -->",
            )
            .replace(
                "<!-- agent:backlog -->\n<!-- /agent:backlog -->",
                "<!-- agent:backlog -->\n- [ ] [#recover] answer stranded prompt\n<!-- /agent:backlog -->",
            );
        std::fs::write(&doc, &live).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &live,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&live), Some(&live)).unwrap();
        agent_doc_cycle_state_io::record_turn_checkpoint(
            &doc,
            &["answer stranded prompt".to_string()],
            Some("recover"),
            None,
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_abandoned(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "repair_preflight_stale_prompt_cycle_abandoned",
            Some(&live),
            Some(&live),
        )
        .unwrap();

        let unsafe_response = live.replace(
            "<!-- agent:boundary:abc123 -->",
            "### Re: answer stranded prompt — gpt-5\n\nUncommitted answer.\n<!-- agent:boundary:abc123 -->",
        );
        std::fs::write(&doc, &unsafe_response).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &unsafe_response,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        assert!(
            !agent_doc_closeout_runtime_io::document_only_drift_is_commit_recoverable(&doc),
            "an abandoned cycle with an uncommitted response must still fail closed"
        );

        std::fs::write(&doc, &live).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &live,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        assert!(
            agent_doc_closeout_runtime_io::document_only_drift_is_commit_recoverable(&doc),
            "the exact abandoned/no-response queue snapshot must be safe to commit"
        );
        run(&doc).expect("preflight must recover and continue the queue invocation");

        let committed = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("preflight recovery must create a committed document");
        assert!(
            committed.contains("- 🚧 do [#recover]")
                && committed.contains("- [ ] [#recover] answer stranded prompt"),
            "preflight recovery must commit the stranded prompt bookkeeping:\n{committed}"
        );
        let log = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("preflight_document_only_drift_auto_commit_succeeded file="),
            "the automatic recovery boundary must be auditable:\n{log}"
        );
    }

    #[test]
    fn preflight_recovers_jb_cache_conflict_cancel_orphaned_capture_once() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");

        let original = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ do #0ep7\n",
            "<!-- agent:boundary:test -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: #0ep7 — gpt-5\n\n",
            "Recovered once.\n",
            "<!-- /patch:exchange -->\n"
        );
        agent_doc_repair_io::pending::save_pending(&doc, response).unwrap();
        let capture = agent_doc_capture_io::load_active(&doc).unwrap().unwrap();
        assert!(
            agent_doc_repair_io::load_active_pending_response(&doc)
                .unwrap()
                .is_some(),
            "precondition: retained response intent"
        );

        let materialized = original.replace(
            "<!-- agent:boundary:test -->",
            concat!(
                "### Re: #0ep7 — gpt-5\n\n",
                "Recovered once.\n",
                "<!-- agent:boundary:test -->"
            ),
        );
        std::fs::write(&doc, &materialized).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &materialized,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(&materialized),
            Some(&materialized),
        )
        .unwrap();

        assert!(
            agent_doc_session_check_io::detect_jb_cache_conflict_cancel_recoverable(&doc).unwrap(),
            "preconditions: committed cancel pattern should be recoverable before preflight"
        );

        run(&doc).unwrap();

        let count = Command::new("git")
            .current_dir(root)
            .args(["rev-list", "--count", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&count.stdout).trim(), "2");
        assert!(
            agent_doc_repair_io::load_active_pending_response(&doc)
                .unwrap()
                .is_none(),
            "orphaned response intent should be retired"
        );

        let content = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(
            content.matches("### Re: #0ep7 — gpt-5").count(),
            1,
            "visible response must not be replayed a second time:\n{content}"
        );
        assert_eq!(
            content.matches("<!-- agent:queue -->").count(),
            1,
            "template queue scaffold should stay balanced:\n{content}"
        );
        assert!(matches!(
            agent_doc_session_check_io::inspect(
                &doc,
                &agent_doc_closeout_runtime_io::session_check_effects()
            )
            .unwrap(),
            agent_doc_session_check_io::SessionCheckStatus::Ok(_)
        ));

        let refreshed = agent_doc_capture_io::load_by_id(&doc, &capture.capture_id)
            .unwrap()
            .unwrap();
        let snapshot_content = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            refreshed.state,
            agent_doc_workflow::capture::CaptureState::Committed
        );
        assert_eq!(
            refreshed.file_hash.as_deref(),
            Some(agent_doc_hash::content_hash(&content).as_str()),
            "capture file hash should refresh to the recovered visible file:\n{content}"
        );
        assert_eq!(
            refreshed.snapshot_hash.as_deref(),
            Some(agent_doc_hash::content_hash(&snapshot_content).as_str()),
            "capture snapshot hash should refresh to the recovered snapshot"
        );
    }
    #[test]
    fn preflight_repairs_jb_cache_conflict_accept_duplicate_replay() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");

        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: #gsqlwrite — gpt-5\n\n",
            "Committed response.\n",
            "<!-- agent:boundary:committed -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "committed response", "--no-verify"])
            .output()
            .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(committed), Some(committed)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(committed),
            Some(committed),
        )
        .unwrap();

        let replayed = committed.replace(
            "<!-- agent:boundary:committed -->\n<!-- /agent:exchange -->",
            "### Re: #gsqlwrite — gpt-5 (HEAD)\n\nCommitted response.\n<!-- agent:boundary:replayed -->\n<!-- /agent:exchange -->",
        );
        std::fs::write(&doc, replayed).unwrap();
        assert!(
            agent_doc_session_check_io::detect_jb_cache_conflict_accept_duplicate_replay(&doc)
                .unwrap()
                .is_some(),
            "preconditions: accepted-conflict duplicate replay should be detected"
        );

        run(&doc).unwrap();

        assert_eq!(std::fs::read_to_string(&doc).unwrap(), committed);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            committed
        );
        let diff = Command::new("git")
            .current_dir(root)
            .args(["diff", "--", "session.md"])
            .output()
            .unwrap();
        assert!(
            diff.stdout.is_empty(),
            "preflight repair should restore the working tree to committed HEAD"
        );
    }
    #[test]
    fn preflight_repairs_late_ipc_response_overapplication() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");

        // HEAD has two distinct committed responses, A then B.
        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: first answer — opus-4-8\n\n",
            "Answer A.\n",
            "### Re: second answer — opus-4-8\n\n",
            "Answer B.\n",
            "<!-- agent:boundary:committed -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "committed responses", "--no-verify"])
            .output()
            .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(committed), Some(committed)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(committed),
            Some(committed),
        )
        .unwrap();

        // Late-IPC replay re-inserts an EARLIER committed response (A) at the
        // tail, separated from its original by response B. This is NOT a
        // consecutive duplicate, so the JB-cache-conflict replay detector misses
        // it, but it is still a committed-response over-application.
        let overapplied = committed.replace(
            "<!-- agent:boundary:committed -->\n<!-- /agent:exchange -->",
            "### Re: first answer — opus-4-8\n\nAnswer A.\n<!-- agent:boundary:replayed -->\n<!-- /agent:exchange -->",
        );
        std::fs::write(&doc, overapplied).unwrap();

        assert!(
            agent_doc_session_check_io::detect_jb_cache_conflict_accept_duplicate_replay(&doc)
                .unwrap()
                .is_none(),
            "preconditions: non-adjacent duplicate is missed by the consecutive replay detector"
        );
        assert!(
            agent_doc_session_check_io::detect_late_ipc_response_overapplication(&doc)
                .unwrap()
                .is_some(),
            "preconditions: late-IPC over-application should be detected"
        );

        run(&doc).unwrap();

        assert_eq!(std::fs::read_to_string(&doc).unwrap(), committed);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            committed
        );
        let diff = Command::new("git")
            .current_dir(root)
            .args(["diff", "--", "session.md"])
            .output()
            .unwrap();
        assert!(
            diff.stdout.is_empty(),
            "preflight repair should restore the working tree to committed HEAD"
        );
    }

    #[test]
    fn preflight_repairs_whole_document_late_ipc_overapplication() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: answer — opus-4-8\n\n",
            "Committed answer.\n",
            "<!-- agent:boundary:committed -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "committed response", "--no-verify"])
            .output()
            .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(committed), Some(committed)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(committed),
            Some(committed),
        )
        .unwrap();

        let first = committed.replace("boundary:committed", "boundary:first");
        let second = committed
            .replace("boundary:committed", "boundary:second")
            .replace("\n\n", "\n");
        std::fs::write(&doc, format!("{first}{second}")).unwrap();

        assert!(
            agent_doc_session_check_io::detect_late_ipc_response_overapplication(&doc)
                .unwrap()
                .is_some(),
            "whole-document replay should be classified before singleton integrity checks"
        );

        run(&doc).unwrap();

        assert_eq!(std::fs::read_to_string(&doc).unwrap(), committed);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            committed,
        );
        let diff = Command::new("git")
            .current_dir(root)
            .args(["diff", "--", "session.md"])
            .output()
            .unwrap();
        assert!(
            diff.stdout.is_empty(),
            "preflight repair should restore committed HEAD before structural validation"
        );
    }

    #[test]
    fn preflight_repairs_stale_jb_cache_conflict_accept_replay() {
        // #jb-cache-conflict-stale-accept-replay: a JB File Cache Conflict
        // accepted hours later replayed a STALE queued IPC reposition patch — an
        // earlier draft of a response whose final version is already committed.
        // Disk becomes HEAD plus a surplus block with the same `### Re:` topic
        // (and a `(HEAD)` marker) but a DRIFTED body. The strict over-application
        // detector misses it (bodies differ); the topic-tolerant fallback must
        // still auto-repair to committed HEAD instead of accusing a patchback.
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");

        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: fix thing — opus-4-8\n\n",
            "Final answer.\n",
            "<!-- agent:boundary:committed -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "committed response", "--no-verify"])
            .output()
            .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(committed), Some(committed)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(committed),
            Some(committed),
        )
        .unwrap();

        // Surplus STALE replay of the same topic, body drifted, `(HEAD)` marked.
        let replayed = committed.replace(
            "<!-- agent:boundary:committed -->\n<!-- /agent:exchange -->",
            "### Re: fix thing — opus-4-8 (HEAD)\n\nFinal answer.\nNote: stale draft paragraph the committed copy dropped.\n<!-- agent:boundary:stale -->\n<!-- /agent:exchange -->",
        );
        std::fs::write(&doc, &replayed).unwrap();

        assert!(
            !agent_doc_turn::response_replay::is_committed_response_overapplication(
                &replayed, committed
            ),
            "preconditions: strict over-application must NOT match a drifted-body replay"
        );
        assert!(
            agent_doc_session_check_io::detect_late_ipc_response_overapplication(&doc)
                .unwrap()
                .is_some(),
            "the stale-replay fallback should detect the over-application"
        );

        run(&doc).unwrap();

        assert_eq!(std::fs::read_to_string(&doc).unwrap(), committed);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            committed
        );
        let diff = Command::new("git")
            .current_dir(root)
            .args(["diff", "--", "session.md"])
            .output()
            .unwrap();
        assert!(
            diff.stdout.is_empty(),
            "preflight repair should restore the working tree to committed HEAD"
        );
    }
    #[test]
    fn preflight_refreshes_capture_after_user_committed_baseline_drift() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");

        let original = concat!(
            "---\n",
            "session: test\n",
            "agent_doc_format: template\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ do #bdauc\n",
            "<!-- agent:boundary:test -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#bdauc] Baseline drift task\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: #bdauc — gpt-5\n\n",
            "Implemented and verified.\n",
            "❯ Submodule pointer updated.\n",
            "<!-- /patch:exchange -->\n"
        );
        let capture = agent_doc_capture_io::capture_response(&doc, response).unwrap();

        let current = original
            .replace(
                "<!-- agent:boundary:test -->",
                concat!(
                    "### Re: #bdauc — gpt-5\n\n",
                    "Implemented and verified.\n",
                    "Submodule pointer updated.\n",
                    "<!-- agent:boundary:test -->"
                ),
            )
            .replace(
                "- [ ] [#bdauc] Baseline drift task\n",
                concat!(
                    "- [ ] [#bdauc] Baseline drift task\n",
                    "- [ ] [#manual] User committed unrelated follow-up\n"
                ),
            );
        std::fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &current,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "manual baseline drift", "--no-verify"])
            .output()
            .unwrap();

        run(&doc).unwrap();

        let refreshed = agent_doc_capture_io::load_by_id(&doc, &capture.capture_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            refreshed.file_hash.as_deref(),
            Some(agent_doc_hash::content_hash(&current).as_str()),
            "preflight should refresh the capture file hash before replay"
        );
        assert_eq!(
            refreshed.snapshot_hash.as_deref(),
            Some(agent_doc_hash::content_hash(&current).as_str()),
            "preflight should refresh the capture snapshot hash before replay"
        );
        let log = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("capture_baseline_refreshed_from_materialized_response_intent"),
            "preflight must refresh the baseline from the retained response projection:\n{log}"
        );
    }

    #[test]
    fn preflight_admits_steering_over_a_capture_already_landed_in_head() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let baseline = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please handle the backlog demo\n",
            "<!-- agent:boundary:baseline -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .status()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .status()
            .unwrap();

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: backlog demo — gpt-5\n\n",
            "**Done.** Added the first backlog item.\n\n",
            "> **Queue prompt:** Add the review transition\n\n",
            "Added the review transition.\n",
            "<!-- /patch:exchange -->\n",
        );
        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please handle the backlog demo\n",
            "### Re: backlog demo — gpt-5\n\n",
            "**Done.** Added the first backlog item.\n\n",
            "> **Queue prompt:** Add the review transition\n\n",
            "Added the review transition.\n",
            "<!-- agent:boundary:committed -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let committed_cycle =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(baseline), Some(baseline))
                .unwrap();
        agent_doc_capture_io::capture_response(&doc, response).unwrap();
        std::fs::write(&doc, committed).unwrap();
        agent_doc_capture_io::mark_committed(&doc).unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(committed),
            Some(committed),
        )
        .unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .status()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "committed response", "--no-verify"])
            .status()
            .unwrap();

        let operator_edited = committed
            .replace(
                "**Done.** Added the first backlog item.\n\n> **Queue prompt:**",
                "**Done.** Added the first backlog item.\nDid you pick up the inline exchange prompt? What is the context of this prompt from the position in the exchange?\n> **Queue prompt:**",
            )
            .replace(
                "<!-- agent:boundary:committed -->",
                "<!-- agent:boundary:committed -->\nDid you pick up the exchange prompt?",
            );
        std::fs::write(&doc, &operator_edited).unwrap();

        let verdict = agent_doc_session_check_io::turn_admission(&doc, false).unwrap();
        assert!(verdict.continues_with_steering(), "{verdict:?}");

        let mut output = Vec::new();
        run_with_options_to_writer(&doc, PreflightOptions::default(), &mut output)
            .expect("preflight must not replay an already-landed capture");
        let contract: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(contract["no_changes"], false, "{contract:#}");
        let current = std::fs::read_to_string(&doc).unwrap();
        assert!(current.contains("Did you pick up the inline exchange prompt?"));
        assert!(current.contains("Did you pick up the exchange prompt?"));
        let next_cycle = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            next_cycle.phase,
            agent_doc_turn::CyclePhase::PreflightStarted
        );
        assert_ne!(next_cycle.cycle_id, committed_cycle.cycle_id);
    }

    #[test]
    fn stuck_capture_detection_uses_committed_ledger_projection() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");

        let original = concat!(
            "---\n",
            "session: test\n",
            "agent_doc_format: template\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ do #stuckproj\n",
            "<!-- agent:boundary:test -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let opened =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(original), Some(original))
                .unwrap();
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: #stuckproj — gpt-5\n\n",
            "This response never reached HEAD.\n",
            "<!-- /patch:exchange -->\n"
        );
        let capture = agent_doc_capture_io::capture_response(&doc, response).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(original),
            Some(original),
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(original),
            Some(original),
        )
        .unwrap();

        assert_eq!(
            agent_doc_cycle_state_io::load(&doc).unwrap().unwrap().phase,
            agent_doc_turn::CyclePhase::Committed
        );

        let stuck = agent_doc_flow_io::closeout::stuck_captured_cycle(&doc)
            .expect("committed lazily projection should drive stuck-capture detection");
        assert_eq!(stuck.cycle_id, opened.cycle_id);
        assert_eq!(stuck.capture_id, capture.capture_id);
    }

    #[test]
    fn preflight_fails_closed_when_open_backlog_item_exists_only_in_shadow_copy() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Pending / Not Built\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#keep1] Keep me live\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- parked digest\n",
            "- [ ] [#lost1] Drifted out of backlog\n",
            "-->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let err = run(&doc).unwrap_err();
        assert!(
            err.to_string()
                .contains("open backlog item(s) exist only outside")
        );
        assert!(err.to_string().contains("#lost1"));
    }
    #[test]
    fn preflight_allows_shadow_copy_when_live_backlog_entry_still_exists() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Pending / Not Built\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#keep1] Keep me live\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- parked digest\n",
            "- [ ] [#keep1] Duplicate parked copy\n",
            "-->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        run(&doc).unwrap();
    }
    #[test]
    fn preflight_reruns_cleanly_after_open_preflight_started_cycle() {
        let dir = setup_project();
        let root = dir.path();
        let doc = dir.path().join("session.md");
        let content = "---\nsession: test\n---\n\n## User\n\nHello\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_commit_io::commit(&doc).unwrap();
        let prior =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        std::fs::write(&doc, "---\nsession: test\n---\n\n## User\n\nHello again\n").unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
        assert_ne!(
            state.cycle_id, prior.cycle_id,
            "rerun should close the old preflight and open a fresh one"
        );
        let log = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("commit_already_current file="),
            "rerun should close the previous preflight via the no-op commit path:\n{log}"
        );
    }
    #[test]
    fn preflight_abandons_stale_empty_preflight_started_prompt_drift_without_capture() {
        // `#preflightsettleflake`: one convergence mode per test. The two modes
        // used to run in one test (six sequential preflights), which overran
        // nextest's terminate deadline on a loaded machine.
        assert_failed_launch_prompt_survives_retries(false);
    }

    #[test]
    fn preflight_abandons_stale_empty_preflight_started_prompt_drift_without_capture_per_component()
    {
        assert_failed_launch_prompt_survives_retries(true);
    }

    fn assert_failed_launch_prompt_survives_retries(per_component: bool) {
        let dir = setup_project();
        let root = dir.path();
        std::fs::write(
            root.join(".agent-doc/config.toml"),
            format!("per_component_convergence = {per_component}\n"),
        )
        .unwrap();
        let doc = root.join("session.md");
        // `#preflightsettleflake`: `agent_doc_debounce: 0` turns off the 2000ms
        // operator-quiescence window (and its 3s settle ceiling). This test runs
        // six full preflights; with the default window each one slept on real
        // timers, and at load average ~100 the test overran nextest's
        // terminate deadline. Quiescence is not what this test asserts.
        let snapshot = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\nagent_doc_debounce: 0\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n",
            "old body\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();
        let prior = agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot))
            .unwrap();

        let live = snapshot.replace(
            "<!-- agent:boundary:abc123 -->\n",
            "do [#root-empty-preflight]. spec-test-build-install-commit-push\n<!-- agent:boundary:abc123 -->\n",
        );
        std::fs::write(&doc, &live).unwrap();
        agent_doc_preflight_io::gc::record_auto_gc_run(root, prior.updated_at).unwrap();
        for _ in 0..3 {
            age_cycle_state(
                &doc,
                agent_doc_turn::repair::STALE_EMPTY_PREFLIGHT_TTL_SECS + 1,
            );

            let active = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
            agent_doc_test_support::record_fixture_harness_turn_end(&doc, active.updated_at + 1);
            with_test_pane_authority_observations(
                agent_doc_state_backbone::pane_execution_authority::InvocationIdentity::Headless,
                agent_doc_state_backbone::pane_execution_authority::OwnerObservation::Absent,
                || run(&doc),
            )
            .unwrap();

            let head = Command::new("git")
                .current_dir(root)
                .args(["show", "HEAD:session.md"])
                .output()
                .unwrap();
            assert!(head.status.success());
            assert!(!String::from_utf8_lossy(&head.stdout).contains("root-empty-preflight"));
            assert!(
                std::fs::read_to_string(&doc)
                    .unwrap()
                    .contains("root-empty-preflight")
            );
            let diff = agent_doc_diff_io::compute(
                &agent_doc_snapshot_io::DiffBaselineStore::new(agent_doc_ops_log_io::log_op),
                &doc,
            )
            .unwrap()
            .expect("the unanswered prompt must remain actionable");
            assert!(
                agent_doc_diff::classify_prompt_bearing_changes(&diff)
                    .iter()
                    .any(|change| change.text.contains("root-empty-preflight"))
            );
        }
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
        assert_ne!(
            state.cycle_id, prior.cycle_id,
            "preflight should abandon the stale empty cycle and open a fresh cycle for the prompt"
        );
        assert_eq!(state.last_event, "preflight_started");

        let log = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("repair_preflight_stale_prompt_cycle_abandoned file="),
            "preflight should log the abandoned empty cycle:\n{log}"
        );
    }
    #[test]
    fn preflight_abandoned_stale_next_steps_prompt_stays_actionable() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let snapshot = concat!(
            "---\n",
            "agent_doc_format: template\n",
            "agent_doc_session: test\n",
            "prompt_presets:\n",
            "  '#next-steps': Any follow-up items to place in the backlog?\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n",
            "Compacted.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();
        let prior = agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot))
            .unwrap();

        let prompt = "Left/Right buttons still do not work with agent-doc opencode. #next-steps";
        let live = snapshot.replace(
            "<!-- agent:boundary:abc123 -->\n",
            &format!("{prompt}\n<!-- agent:boundary:abc123 -->\n"),
        );
        std::fs::write(&doc, &live).unwrap();
        agent_doc_preflight_io::gc::record_auto_gc_run(root, prior.updated_at).unwrap();
        age_cycle_state(
            &doc,
            agent_doc_turn::repair::STALE_EMPTY_PREFLIGHT_TTL_SECS + 1,
        );

        let active = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        agent_doc_test_support::record_fixture_harness_turn_end(&doc, active.updated_at + 1);
        with_test_pane_authority_observations(
            agent_doc_state_backbone::pane_execution_authority::InvocationIdentity::Headless,
            agent_doc_state_backbone::pane_execution_authority::OwnerObservation::Absent,
            || run(&doc),
        )
        .unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
        assert_ne!(
            state.cycle_id, prior.cycle_id,
            "preflight should abandon the stale empty cycle and open a fresh cycle for the prompt"
        );
        assert!(
            state.requires_backlog_capture,
            "the inline #next-steps prompt should still require backlog capture"
        );
        let diff = agent_doc_diff_io::compute(
            &agent_doc_snapshot_io::DiffBaselineStore::new(agent_doc_ops_log_io::log_op),
            &doc,
        )
        .unwrap()
        .unwrap();
        let prompt_targets = agent_doc_diff::classify_prompt_bearing_changes(&diff)
            .into_iter()
            .filter(|change| change.kind == agent_doc_diff::PromptBearingChangeKind::PromptTarget)
            .map(|change| change.text)
            .collect::<Vec<_>>();
        assert!(
            prompt_targets.iter().any(|target| target.contains(prompt)),
            "fresh preflight should surface the abandoned #next-steps prompt as actionable, got {prompt_targets:?}"
        );

        let log = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("repair_preflight_stale_prompt_cycle_abandoned file="),
            "preflight should log the abandoned empty cycle:\n{log}"
        );
        assert!(
            log.contains("post_commit_user_follow_up file="),
            "step-2 commit should classify the prompt-bearing drift as a follow-up, not absorb it:\n{log}"
        );
    }
    #[test]
    fn preflight_compact_follow_up_next_steps_is_not_swallowed_by_commit_recovery() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let snapshot = concat!(
            "---\n",
            "agent_doc_format: template\n",
            "agent_doc_session: test\n",
            "prompt_presets:\n",
            "  '#next-steps': Any follow-up items to place in the backlog?\n",
            "---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "Compacted.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n",
            "Compacted content archived.\n",
            "<!-- agent:boundary:deadbeef -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Pending\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "compact exchange", "--no-verify"])
            .output()
            .unwrap();

        let live = snapshot.replace(
            "<!-- agent:boundary:deadbeef -->\n",
            "#next-steps\n<!-- agent:boundary:deadbeef -->\n",
        );
        std::fs::write(&doc, live).unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            state.phase,
            agent_doc_turn::CyclePhase::PreflightStarted,
            "compact follow-up should open a response cycle instead of becoming no_changes"
        );
        assert!(
            state.requires_backlog_capture,
            "compact follow-up #next-steps should carry the backlog-capture contract"
        );
        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snapshot_after.matches("#next-steps").count() == 1,
            "preflight must not absorb the compact follow-up prompt into the snapshot"
        );
        let head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(head.status.success(), "git show HEAD:session.md failed");
        assert!(
            String::from_utf8_lossy(&head.stdout)
                .matches("#next-steps")
                .count()
                == 1,
            "step-2 commit must not silently commit the compact follow-up prompt"
        );
    }
    #[test]
    fn preflight_commits_route_queue_snapshot_before_live_prompt_edit() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let original_prompt =
            "Run Agent Doc queued this prompt. #spec-test-build-install-commit-push";
        let edited_prompt = "Run Agent Doc queued this prompt. Same with this file. #spec-test-build-install-commit-push";
        let head = concat!(
            "---\n",
            "agent_doc_format: template\n",
            "agent_doc_session: test\n",
            "queue_active: false\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n"
        );
        let queued = head
            .replace("queue_active: false", "queue_active: true")
            .replace(
                "<!-- agent:boundary:abc123 -->\n",
                &format!("{original_prompt}\n<!-- agent:boundary:abc123 -->\n"),
            )
            .replace(
                "<!-- agent:queue -->\n<!-- /agent:queue -->",
                &format!("<!-- agent:queue auto -->\n- {original_prompt}\n<!-- /agent:queue -->"),
            );
        let live = queued.replacen(original_prompt, edited_prompt, 1);

        std::fs::write(&doc, head).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            head,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &queued,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        std::fs::write(&doc, &live).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(head), Some(head)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(&queued),
            Some(&queued),
        )
        .unwrap();

        run(&doc).unwrap();

        let committed = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(
            committed.status.success(),
            "git show HEAD:session.md failed"
        );
        let committed = String::from_utf8_lossy(&committed.stdout);
        assert!(
            committed.contains(original_prompt),
            "route queued prompt should be committed from the saved snapshot:\n{committed}"
        );
        assert!(
            !committed.contains("Same with this file"),
            "live prompt edit must not be swallowed into the queue snapshot commit:\n{committed}"
        );
        let working = std::fs::read_to_string(&doc).unwrap();
        assert!(
            working.contains(edited_prompt),
            "later live prompt edit should remain visible for the fresh preflight cycle:\n{working}"
        );
        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snapshot_after.contains(original_prompt),
            "snapshot should stay on the route queued prompt:\n{snapshot_after}"
        );
        assert!(
            !snapshot_after.contains("Same with this file"),
            "preflight must not absorb the live edit into the committed snapshot:\n{snapshot_after}"
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            state.phase,
            agent_doc_turn::CyclePhase::PreflightStarted,
            "after committing the queued snapshot, preflight should open a fresh cycle for the live edit"
        );
        let log = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("route_queue_snapshot_auto_recovery_succeeded file="),
            "route queue commit-boundary recovery should be logged:\n{log}"
        );
    }
    #[test]
    fn preflight_started_cycle_does_not_revert_stale_snapshot_head() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let snapshot = "---\nsession: test\n---\n\n<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let live = "---\nsession: test\n---\n\n<!-- agent:exchange patch=append -->\n### Re: older\nold body\n### Re: newer\nnew body\n❯ follow-up question\n<!-- /agent:exchange -->\n";
        std::fs::write(&doc, live).unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "manual patchback", "--no-verify"])
            .output()
            .unwrap();

        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(live)).unwrap();

        run(&doc).unwrap();

        let show = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(show.status.success(), "git show HEAD:session.md failed");
        let committed = String::from_utf8_lossy(&show.stdout);
        assert!(
            committed.contains("### Re: newer"),
            "HEAD should stay at the newer manual content instead of reverting:\n{committed}"
        );
        assert!(
            committed.contains("❯ follow-up question"),
            "HEAD should keep the live follow-up question instead of reverting:\n{committed}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
    }
    #[test]
    fn preflight_fails_closed_on_ambiguous_preflight_started_patchback_without_artifact() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let snapshot = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();

        let live = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "### Re: topic — gpt-5\n",
            "Recovered body.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, live).unwrap();

        let err = run(&doc).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains(agent_doc_turn::repair::AMBIGUOUS_PREFLIGHT_STARTED_PATCHBACK_ERROR),
            "expected fail-closed ambiguous patchback error, got: {message}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            state.phase,
            agent_doc_turn::CyclePhase::PreflightStarted,
            "ambiguous patchback must not be auto-committed"
        );
    }
    #[test]
    fn preflight_started_repair_fails_when_matching_cycle_file_has_uncommitted_patchback() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let snapshot = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let live = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "### Re: topic — gpt-5\n",
            "Recovered body.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, live).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(live)).unwrap();

        let err = run(&doc).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains(agent_doc_turn::repair::RESPONSE_PATCHBACK_UNCOMMITTED_ERROR),
            "expected uncommitted response patchback error, got: {message}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            state.phase,
            agent_doc_turn::CyclePhase::PreflightStarted,
            "recovery must not mark the stale cycle committed while HEAD lacks the visible response"
        );
    }
    #[test]
    fn preflight_completed_backlog_reap_does_not_swallow_live_prompt() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: do #scopeid — gpt-5\n",
            "Implemented.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [x] [#scopeid] completed item\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let live = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: do #scopeid — gpt-5\n",
            "Implemented.\n",
            "do #statusws. spec-test-build-install-commit-push\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [x] [#scopeid] completed item\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n"
        );
        std::fs::write(&doc, live).unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            state.phase,
            agent_doc_turn::CyclePhase::PreflightStarted,
            "preflight should still open a response cycle for the live prompt"
        );

        let file_after = std::fs::read_to_string(&doc).unwrap();
        assert!(file_after.contains("do #statusws. spec-test-build-install-commit-push"));
        assert!(!file_after.contains("- [x] [#scopeid] completed item"));

        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !snapshot_after.contains("do #statusws. spec-test-build-install-commit-push"),
            "snapshot must not absorb the live prompt during backlog reap"
        );
        assert!(!snapshot_after.contains("- [x] [#scopeid] completed item"));

        let head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(head.status.success(), "git show HEAD:session.md failed");
        let head_text = String::from_utf8_lossy(&head.stdout);
        assert!(
            !head_text.contains("do #statusws. spec-test-build-install-commit-push"),
            "repair/commit must not silently commit the live prompt:\n{head_text}"
        );
    }
    #[test]
    fn preflight_relocates_out_of_exchange_prompt_without_swallowing_live_diff() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n",
            "Done.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n\n",
            "###\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#keepme] keep me\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let live = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n",
            "Done.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n\n",
            "do [#oobprompt]. spec-test-build-install-commit-push\n",
            "###\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#keepme] keep me\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, live).unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            state.phase,
            agent_doc_turn::CyclePhase::PreflightStarted,
            "preflight should still open a response cycle for the relocated prompt"
        );

        let file_after = std::fs::read_to_string(&doc).unwrap();
        let exchange_close = file_after.find("<!-- /agent:exchange -->").unwrap();
        let prompt = file_after
            .find("❯ do [#oobprompt]. spec-test-build-install-commit-push")
            .unwrap();
        let gap_marker = file_after.find("\n###\n\n").unwrap();
        assert!(
            prompt < exchange_close,
            "preflight should move the prompt back inside exchange:\n{file_after}"
        );
        assert!(
            gap_marker > exchange_close,
            "preflight should leave the gap marker outside exchange:\n{file_after}"
        );
        assert!(
            !file_after.contains(
                "\n<!-- /agent:exchange -->\n\ndo [#oobprompt]. spec-test-build-install-commit-push"
            ),
            "out-of-exchange prompt should not remain in the gap:\n{file_after}"
        );

        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !snapshot_after.contains("oobprompt"),
            "snapshot must not absorb the live prompt during preflight relocation:\n{snapshot_after}"
        );
    }
    #[test]
    fn preflight_does_not_relocate_prompt_text_inside_post_exchange_html_comment() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n",
            "Done.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n\n",
            "###\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#keepme] keep me\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let live = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n",
            "Done.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n\n",
            "###\n\n",
            "<!--\n",
            "Content that I added into the html comment below agent:exchange in this doc was deleted by agent-doc.\n",
            "spec-test-build-install-commit-push\n",
            "---\n",
            "older scratch note\n",
            "-->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#keepme] keep me\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, live).unwrap();

        run(&doc).unwrap();

        let file_after = std::fs::read_to_string(&doc).unwrap();
        let exchange_close = file_after.find("<!-- /agent:exchange -->").unwrap();
        let hidden_prompt = file_after
            .find("Content that I added into the html comment below agent:exchange")
            .unwrap();
        let comment_open = file_after.find("\n<!--\n").unwrap();
        let comment_close = file_after.find("\n-->\n\n<!-- agent:backlog -->").unwrap();
        assert!(
            hidden_prompt > exchange_close,
            "scratch-comment prompt text must stay outside exchange:\n{file_after}"
        );
        assert!(
            hidden_prompt > comment_open && hidden_prompt < comment_close,
            "scratch-comment prompt text must remain inside the ordinary HTML comment:\n{file_after}"
        );
        assert!(
            !file_after.contains(
                "\nContent that I added into the html comment below agent:exchange in this doc was deleted by agent-doc.\nspec-test-build-install-commit-push\n<!-- /agent:exchange -->"
            ),
            "preflight must not move scratch-comment text into exchange:\n{file_after}"
        );
    }
    #[test]
    fn post_exchange_comment_with_horizontal_rule_and_prose_is_user_note() {
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "prompt_presets:\n",
            "  '#spec-test-build-install-commit-push': update spec + tests\n",
            "  '#next-steps': Any follow-up items?\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "###\n\n",
            "<!--\n",
            "The last run had a code fence stripped away by agent-doc.\n",
            "#spec-test-build-install-commit-push\n",
            "---\n",
            "What are #next-steps to fix bugs?\n",
            "-->\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n",
        );
        let (fm, _) = agent_doc_frontmatter::frontmatter::parse(content).unwrap();
        let warning =
            agent_doc_workflow::preflight_policy::post_exchange_comment_prompt_preset_warning(
                "session.md",
                content,
                &fm.prompt_presets,
            );
        assert!(
            warning.is_none(),
            "post-exchange comment with horizontal rule and prose is a user note, not a directive: {:?}",
            warning
        );
    }
    #[test]
    fn preflight_preserves_post_exchange_duplicate_prompt_comment_before_diff() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n",
            "Done.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n\n",
            "###\n\n",
            "<!--\n",
            "Keep this unrelated scratch note hidden.\n",
            "-->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#keepme] keep me\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let prompt = "The duplicate content corrupting document and duplicate prompt issues happened yet again. Very tired of playing whack-a-mole. Reproduce bugs with tests first that fail and fix the implementation. #spec-test-build-install-commit-push";
        let live = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: prior — gpt-5\n",
                "Done.\n",
                "<!-- agent:boundary:head -->\n",
                "{prompt}\n",
                "<!-- /agent:exchange -->\n\n",
                "###\n\n",
                "<!--\n",
                "{prompt}\n",
                "-->\n\n",
                "<!--\n",
                "Keep this unrelated scratch note hidden.\n",
                "-->\n\n",
                "<!-- agent:backlog -->\n",
                "- [ ] [#keepme] keep me\n",
                "<!-- /agent:backlog -->\n"
            ),
            prompt = prompt
        );
        std::fs::write(&doc, live).unwrap();

        run(&doc).unwrap();

        let file_after = std::fs::read_to_string(&doc).unwrap();
        let duplicate_comment = format!("\n<!--\n{prompt}\n-->\n");
        assert!(
            file_after.contains(&duplicate_comment),
            "preflight must preserve visible post-exchange scratch comments even when they duplicate prompt text:\n{file_after}"
        );
        assert!(
            file_after.contains("Keep this unrelated scratch note hidden."),
            "unrelated scratch comments must remain outside exchange:\n{file_after}"
        );
        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !snapshot_after.contains(prompt),
            "snapshot must not absorb the live prompt during preflight:\n{snapshot_after}"
        );
    }
    #[test]
    fn preflight_preserves_unrelated_lines_in_mixed_post_exchange_duplicate_prompt_comment() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior - gpt-5\n",
            "Done.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n\n",
            "###\n",
            "<!--\n",
            "-->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#keepme] keep me\n",
            "<!-- /agent:backlog -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let exchange_prompt = "The content of the html comment below this agent:exchange element was deleted after the last agent-doc turn. The duplicate corrupt document bug & the duplicated prompt happened yet again as I was typing in this prompt. Should we diff line by line? Do we still have race conditions?";
        let duplicate_prompt_line = "The duplicate corrupt document bug & the duplicated prompt happened yet again as I was typing in this prompt. Should we diff line by line? Do we still have race conditions?";
        let live = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: prior - gpt-5\n",
                "Done.\n",
                "<!-- agent:boundary:head -->\n",
                "{exchange_prompt}\n",
                "#spec-test-build-install-commit-push\n",
                "<!-- /agent:exchange -->\n\n",
                "###\n",
                "<!--\n",
                "{duplicate_prompt_line}\n",
                "#spec-test-build-install-commit-push\n",
                "---\n",
                "Look through the Claude + Codex + agent-doc session logs for #next-steps to fix bugs.\n",
                "-->\n\n",
                "<!-- agent:backlog -->\n",
                "- [ ] [#keepme] keep me\n",
                "<!-- /agent:backlog -->\n"
            ),
            exchange_prompt = exchange_prompt,
            duplicate_prompt_line = duplicate_prompt_line,
        );
        std::fs::write(&doc, live).unwrap();

        run(&doc).unwrap();

        let file_after = std::fs::read_to_string(&doc).unwrap();
        assert!(
            file_after.contains(&format!("<!--\n{duplicate_prompt_line}")),
            "preflight must preserve visible duplicate-looking lines in post-exchange scratch comments:\n{file_after}"
        );
        assert!(
            file_after.contains("Look through the Claude + Codex + agent-doc session logs"),
            "preflight must preserve unrelated scratch lines in the same ordinary comment:\n{file_after}"
        );
        assert!(
        file_after.contains(&format!(
            "<!--\n{duplicate_prompt_line}\n#spec-test-build-install-commit-push\n---\nLook through"
        )),
        "preflight must keep the full mixed ordinary comment body:\n{file_after}"
    );
        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !snapshot_after.contains(exchange_prompt),
            "snapshot must not absorb the live prompt during preflight:\n{snapshot_after}"
        );
    }
    #[test]
    fn preflight_scrubs_duplicate_answered_prompt_tail_before_diff() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let prompt = "The content of the html comment below this agent:exchange element was deleted after the last agent-doc turn. Should we diff line by line?";
        let snapshot = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "❯ {prompt}\n",
                "❯ #spec-test-build-install-commit-push\n",
                "### Re: mixed scratch comment deletion - gpt-5\n\n",
                "Answered already.\n",
                "<!-- agent:boundary:head -->\n",
                "<!-- /agent:exchange -->\n\n",
                "###\n",
                "<!--\n",
                "Keep this scratch note.\n",
                "-->\n\n",
                "<!-- agent:backlog -->\n",
                "- [ ] [#keepme] keep me\n",
                "<!-- /agent:backlog -->\n"
            ),
            prompt = prompt
        );
        std::fs::write(&doc, &snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        // Genuine replay residue carries the `❯ ` answered-form marker — that is
        // the ownership proof that lets the scrub remove it without eating a live
        // re-typed prompt (#ipcfullprompt-recur).
        let live = snapshot.replace(
            "<!-- agent:boundary:head -->\n<!-- /agent:exchange -->",
            &format!(
                "<!-- agent:boundary:head -->\n❯ {prompt}\n❯ #spec-test-build-install-commit-push\n<!-- /agent:exchange -->"
            ),
        );
        std::fs::write(&doc, live).unwrap();

        run(&doc).unwrap();

        let file_after = std::fs::read_to_string(&doc).unwrap();
        assert!(
            !file_after.contains(&format!(
                "head -->\n❯ {prompt}\n❯ #spec-test-build-install-commit-push"
            )),
            "preflight should scrub duplicate answered-form prompt tails before diffing:\n{file_after}"
        );
        assert!(
            file_after.contains("Keep this scratch note."),
            "preflight cleanup must preserve unrelated scratch comments:\n{file_after}"
        );
        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !snapshot_after.contains(&format!(
                "head -->\n❯ {prompt}\n❯ #spec-test-build-install-commit-push"
            )),
            "snapshot must not absorb the duplicate tail cleanup prompt"
        );
    }
    #[test]
    fn preflight_session_accretion_does_not_auto_compact_exchange() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\nExisting summary.\n\n",
            "### Re: first topic — gpt-5\n\nFirst response.\n\n",
            "### Re: second topic — gpt-5\n\nSecond response.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let relative = doc
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .to_string();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        write_cycles_log(
            &doc,
            &[
                agent_doc_ops_log_io::CycleEntry {
                    timestamp: now.saturating_sub(10).to_string(),
                    file: relative.clone(),
                    op: "commit_noop".to_string(),
                    commit_hash: None,
                    snapshot_hash: None,
                    file_hash: None,
                },
                agent_doc_ops_log_io::CycleEntry {
                    timestamp: now.saturating_sub(5).to_string(),
                    file: relative,
                    op: "commit_noop".to_string(),
                    commit_hash: None,
                    snapshot_hash: None,
                    file_hash: None,
                },
            ],
        );

        let live = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\nExisting summary.\n\n",
            "### Re: first topic — gpt-5\n\nFirst response.\n\n",
            "### Re: second topic — gpt-5\n\nSecond response.\n",
            "<!-- agent:boundary:head -->\n",
            "do #autocmp. spec-test-build-install-commit-push\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, live).unwrap();

        run(&doc).unwrap();

        let file_after = std::fs::read_to_string(&doc).unwrap();
        assert!(!file_after.contains("1 earlier topic(s) archived"));
        assert!(file_after.contains("### Re: second topic — gpt-5"));
        assert!(file_after.contains("### Re: first topic — gpt-5"));
        assert!(file_after.contains("do #autocmp. spec-test-build-install-commit-push"));

        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(snapshot_after, snapshot);
    }
    #[test]
    fn preflight_reaps_flush_left_spill_with_completed_backlog_item() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: do #scopeid — gpt-5\n",
            "Implemented.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [x] [#scopeid] completed item\n",
            "Commands:\n",
            "  cargo test -p agent-doc backlog::\n",
            "Diff:\n",
            "@@ -1 +1 @@\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let live = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: do #scopeid — gpt-5\n",
            "Implemented.\n",
            "do #statusws. spec-test-build-install-commit-push\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [x] [#scopeid] completed item\n",
            "Commands:\n",
            "  cargo test -p agent-doc backlog::\n",
            "Diff:\n",
            "@@ -1 +1 @@\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n"
        );
        std::fs::write(&doc, live).unwrap();

        run(&doc).unwrap();

        let file_after = std::fs::read_to_string(&doc).unwrap();
        let backlog_after = agent_doc_element::element::parse(&file_after).unwrap();
        let backlog_after = backlog_after
            .iter()
            .find(|component| agent_doc_element::element::is_backlog_component(&component.name))
            .map(|component| component.content(&file_after))
            .unwrap();
        assert!(file_after.contains("do #statusws. spec-test-build-install-commit-push"));
        assert!(!backlog_after.contains("- [x] [#scopeid] completed item"));
        assert!(!backlog_after.contains("Commands:"));
        assert!(!backlog_after.contains("@@ -1 +1 @@"));

        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        let snapshot_backlog = agent_doc_element::element::parse(&snapshot_after).unwrap();
        let snapshot_backlog = snapshot_backlog
            .iter()
            .find(|component| agent_doc_element::element::is_backlog_component(&component.name))
            .map(|component| component.content(&snapshot_after))
            .unwrap();
        assert!(!snapshot_backlog.contains("- [x] [#scopeid] completed item"));
        assert!(!snapshot_backlog.contains("Commands:"));
        assert!(!snapshot_backlog.contains("@@ -1 +1 @@"));
        assert!(
            !snapshot_after.contains("do #statusws. spec-test-build-install-commit-push"),
            "snapshot must not absorb the live prompt during backlog reap"
        );
    }
    #[test]
    fn preflight_status_prompt_preset_addition_does_not_swallow_diff() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let snapshot = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "prompt_presets:\n",
            "  '#next-steps': Print the top backlog item.\n",
            "---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "Compacted.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n",
            "Compacted.\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, snapshot).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let live = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "prompt_presets:\n",
            "  '#next-steps': Print the top backlog item.\n",
            "---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "Compacted.\n",
            "#next-steps for calibrating session benchmarks with expected scores\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n",
            "Compacted.\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, live).unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            state.phase,
            agent_doc_turn::CyclePhase::PreflightStarted,
            "preflight should still open a response cycle for the prompt-preset status edit"
        );

        let snapshot_after = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            snapshot_after, snapshot,
            "snapshot must not absorb prompt-bearing status drift"
        );

        let head = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(head.status.success(), "git show HEAD:session.md failed");
        let head_text = String::from_utf8_lossy(&head.stdout);
        assert_eq!(
            head_text.as_ref(),
            snapshot,
            "step 2 commit must not silently commit the prompt-preset status edit:\n{head_text}"
        );
    }
    #[test]
    fn preflight_boundary_artifact_only_diff_does_not_start_cycle() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let tracked = "---\nsession: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: newer\n\
            new body\n\
            <!-- agent:boundary:head -->\n\
            <!-- /agent:exchange -->\n";
        std::fs::write(&doc, tracked).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            tracked,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "session.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add doc", "--no-verify"])
            .output()
            .unwrap();

        let visible = "---\nsession: test\n---\n\n\
            <!-- agent:exchange patch=append -->\n\
            ### Re: older\n\
            old body\n\
            ### Re: newer (HEAD)\n\
            new body\n\
            <!-- agent:boundary:live -->\n\
            <!-- /agent:exchange -->\n";
        std::fs::write(&doc, visible).unwrap();

        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap();
        assert!(
            state.as_ref().is_none_or(|state| !state.is_open()),
            "boundary-artifact-only preflight must not leave an open cycle"
        );

        let log = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            !log.contains("preflight_diff_start file="),
            "boundary-artifact-only diff must not log preflight_diff_start:\n{log}"
        );
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(_) => {}
            status => {
                panic!(
                    "expected clean closeout after boundary-artifact-only preflight, got {status:?}"
                )
            }
        }
    }
    #[test]
    fn preflight_recovers_response_captured_cycle_from_ledger() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = "---\nsession: test\nagent_doc_format: append\nagent_doc_write: merge\n---\n\n## User\n\nHello\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_repair_io::pending::save_pending(&doc, "Recovered answer.").unwrap();
        run(&doc).unwrap();

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("Recovered answer."));
    }
    #[test]
    fn preflight_sweep_commits_other_tracked_docs() {
        use std::fs;
        let dir = setup_project();
        let root = dir.path();

        // Create initial commit so HEAD exists
        let readme = root.join("README.md");
        fs::write(&readme, "# project\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        // Primary doc (the one preflight runs on)
        let primary = root.join("primary.md");
        let primary_content = "---\nagent_doc_session: primary\n---\n\n## User\n\nHello\n\n## Assistant\n\nReply\n\n## User\n\n";
        fs::write(&primary, primary_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &primary,
            primary_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "primary.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add primary", "--no-verify"])
            .output()
            .unwrap();

        // Secondary doc (tracked in the durable registry, snapshot newer than file — needs sweep)
        let secondary = root.join("secondary.md");
        let secondary_content = "---\nagent_doc_session: secondary\n---\n\n## User\n\nHi\n\n## Assistant\n\nResponse\n\n## User\n\n";
        fs::write(&secondary, secondary_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &secondary,
            secondary_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "secondary.md"])
            .output()
            .unwrap();
        // Backdate the commit so the <5s freshness gate in sweep doesn't skip it.
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add secondary", "--no-verify"])
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .output()
            .unwrap();

        // Touch snapshot to make it newer than the file (simulates agent write without commit)
        let new_snap = format!("{}\n<!-- agent updated -->", secondary_content);
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &secondary,
            &new_snap,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        write_session_registry(
            root,
            &[("secondary-session", "%1", &secondary, "@1", "2026-01-01")],
        );

        // Run preflight on primary — sweep should commit secondary
        run(&primary).unwrap();

        // Verify secondary was committed by the sweep
        let log = Command::new("git")
            .current_dir(root)
            .args(["log", "--oneline", "-4"])
            .output()
            .unwrap();
        let log_str = String::from_utf8_lossy(&log.stdout);
        assert!(
            log_str.contains("agent-doc(secondary):"),
            "preflight sweep should have committed secondary.md, got:\n{log_str}"
        );
    }
    /// GH #127 fixture: a committed primary plus a registry-tracked secondary
    /// whose baseline moved past its last (backdated) commit, so it needs a
    /// sweep commit.
    fn setup_primary_with_sibling_needing_sweep(root: &Path) -> (PathBuf, PathBuf) {
        use std::fs;
        let git = |args: &[&str], backdate: bool| {
            let mut cmd = Command::new("git");
            cmd.current_dir(root).args(args);
            if backdate {
                cmd.env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
                    .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z");
            }
            cmd.output().unwrap();
        };
        fs::write(root.join("README.md"), "# project\n").unwrap();
        git(&["add", "README.md"], false);
        git(&["commit", "-m", "initial", "--no-verify"], false);

        let primary = root.join("primary.md");
        let primary_content = "---\nagent_doc_session: primary\n---\n\n## User\n\nHello\n\n## Assistant\n\nReply\n\n## User\n\n";
        fs::write(&primary, primary_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &primary,
            primary_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        git(&["add", "primary.md"], false);
        git(&["commit", "-m", "add primary", "--no-verify"], false);

        let secondary = root.join("secondary.md");
        let secondary_content = "---\nagent_doc_session: secondary\n---\n\n## User\n\nHi\n\n## Assistant\n\nResponse\n\n## User\n\n";
        fs::write(&secondary, secondary_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &secondary,
            secondary_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        git(&["add", "secondary.md"], false);
        git(&["commit", "-m", "add secondary", "--no-verify"], true);
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &secondary,
            &format!("{secondary_content}\n<!-- agent updated -->"),
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        write_session_registry(
            root,
            &[("secondary-session", "%1", &secondary, "@1", "2026-01-01")],
        );
        (primary, secondary)
    }

    fn git_log_oneline(root: &Path) -> String {
        let log = Command::new("git")
            .current_dir(root)
            .args(["log", "--oneline", "-6"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&log.stdout).into_owned()
    }

    /// GH #127: admission succeeds while another document needs sweeping and
    /// the sweep has no budget left; the sibling is deferred (cursor + ops.log),
    /// not dropped, and the next preflight's sweep commits it.
    #[test]
    fn preflight_admits_while_a_sibling_needs_sweeping_and_defers_it_to_the_next_sweep() {
        let dir = setup_project();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (primary, secondary) = setup_primary_with_sibling_needing_sweep(&root);

        {
            let _budget = EnvGuard::set(agent_doc_preflight_io::sweep::SWEEP_BUDGET_ENV, "0");
            let progress = crate::progress::PreflightProgress::with_admission_deadline(
                std::time::Duration::from_secs(120),
            );
            let _phases = crate::progress::install(progress.clone());
            run(&primary).expect("admission must not wait on a sibling's sweep");
            assert!(
                !progress.deadline_passed(),
                "the admission deadline must not be spent"
            );
        }
        assert!(
            !git_log_oneline(&root).contains("agent-doc(secondary):"),
            "a zero sweep budget must defer the sibling, not commit it inside admission"
        );
        let secondary_canonical = std::fs::canonicalize(&secondary).unwrap();
        assert_eq!(
            agent_doc_preflight_io::sweep::load_sweep_cursor(&root),
            Some(secondary_canonical.clone()),
            "the deferred sibling is where the next sweep starts"
        );
        let ops = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            ops.contains("preflight_sweep_deferred")
                && ops.contains(&format!("next={}", secondary_canonical.display())),
            "the deferral is recorded:\n{ops}"
        );

        // The next preflight (default budget) reaches the deferred sibling.
        run(&primary).unwrap();
        assert!(
            git_log_oneline(&root).contains("agent-doc(secondary):"),
            "the deferred sibling must be committed eventually:\n{}",
            git_log_oneline(&root)
        );
        assert_eq!(
            agent_doc_preflight_io::sweep::load_sweep_cursor(&root),
            None,
            "a sweep that reached every sibling clears the cursor"
        );
    }

    #[test]
    fn preflight_sweep_skips_doc_with_unresponded_user_content() {
        use std::fs;
        let dir = setup_project();
        let root = dir.path();

        // Create initial commit so HEAD exists
        let readme = root.join("README.md");
        fs::write(&readme, "# project\n").unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "README.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .unwrap();

        // Primary doc (the one preflight runs on)
        let primary = root.join("primary.md");
        let primary_content = "---\nagent_doc_session: primary\n---\n\n## User\n\nHello\n\n## Assistant\n\nReply\n\n## User\n\n";
        fs::write(&primary, primary_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &primary,
            primary_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "primary.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add primary", "--no-verify"])
            .output()
            .unwrap();

        // Secondary doc with agent response in snapshot but user added new content in document
        let secondary = root.join("secondary.md");
        let snap_content = "---\nagent_doc_session: secondary\n---\n\n## User\n\nHi\n\n## Assistant\n\nResponse\n\n## User\n\n";
        // Document has user additions not in the snapshot
        let doc_content = "---\nagent_doc_session: secondary\n---\n\n## User\n\nHi\n\n## Assistant\n\nResponse\n\n## User\n\nNew question from user\n";
        fs::write(&secondary, doc_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &secondary,
            snap_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["add", "secondary.md"])
            .output()
            .unwrap();
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "add secondary", "--no-verify"])
            .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
            .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
            .output()
            .unwrap();

        // Touch snapshot to make it newer than the file
        std::thread::sleep(std::time::Duration::from_millis(50));
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &secondary,
            snap_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        write_session_registry(
            root,
            &[("secondary-session", "%1", &secondary, "@1", "2026-01-01")],
        );

        // Count commits before sweep
        let log_before = Command::new("git")
            .current_dir(root)
            .args(["log", "--oneline"])
            .output()
            .unwrap();
        let count_before = String::from_utf8_lossy(&log_before.stdout).lines().count();

        // Run preflight on primary — sweep should SKIP secondary due to user additions
        run(&primary).unwrap();

        // Verify secondary was NOT committed
        let log_after = Command::new("git")
            .current_dir(root)
            .args(["log", "--oneline"])
            .output()
            .unwrap();
        let log_str = String::from_utf8_lossy(&log_after.stdout);
        assert!(
            !log_str.contains("agent-doc(secondary):"),
            "preflight sweep should NOT have committed secondary.md (has unresponded user content), got:\n{log_str}"
        );
        // Only primary should have been committed (by step 2, not sweep)
        let count_after = log_str.lines().count();
        assert!(
            count_after <= count_before + 1,
            "expected at most one new commit (primary), got {} new commits",
            count_after - count_before
        );
    }
    #[test]
    fn preflight_sweep_skips_foreign_owned_doc() {
        use std::fs;
        let dir = setup_project();
        let root = dir.path();
        initialize_git_head(root);

        let primary_content = "---\nagent_doc_session: primary\n---\n\n## User\n\nHello\n\n## Assistant\n\nReply\n\n## User\n\n";
        let primary = write_committed_doc(root, "primary.md", primary_content, "add primary", None);

        let secondary_content = "---\nagent_doc_session: secondary\n---\n\n## User\n\nHi\n\n## Assistant\n\nResponse\n\n## User\n\n";
        let secondary = write_committed_doc(
            root,
            "secondary.md",
            secondary_content,
            "add secondary",
            Some("2026-01-01T00:00:00Z"),
        );

        std::thread::sleep(std::time::Duration::from_millis(50));
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &secondary,
            &format!("{}\n<!-- agent updated -->", secondary_content),
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        write_session_registry(
            root,
            &[
                ("primary-session", "%70", &primary, "@1", "2026-01-01"),
                ("secondary-session", "%73", &secondary, "@2", "2026-01-01"),
            ],
        );

        with_test_pane_authority_observations(
            agent_doc_state_backbone::pane_execution_authority::InvocationIdentity::ExplicitActor {
                pane_id: "%70".to_string(),
                generation: Some(1),
                proves_document_owner: true,
            },
            agent_doc_state_backbone::pane_execution_authority::OwnerObservation::Present {
                pane_id: "%70".to_string(),
                generation: Some(1),
                liveness: agent_doc_state_backbone::pane_execution_authority::OwnerLiveness::Live,
            },
            || run(&primary),
        )
        .unwrap();

        let log = Command::new("git")
            .current_dir(root)
            .args(["log", "--oneline", "-4"])
            .output()
            .unwrap();
        let log_str = String::from_utf8_lossy(&log.stdout);
        assert!(
            !log_str.contains("agent-doc(secondary):"),
            "foreign-owned secondary.md must not be sweep-committed, got:\n{log_str}"
        );

        let head_secondary = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:secondary.md"])
            .output()
            .unwrap();
        let head_secondary = String::from_utf8_lossy(&head_secondary.stdout);
        assert!(
            !head_secondary.contains("agent updated"),
            "foreign-owned snapshot drift must stay out of HEAD:\n{head_secondary}"
        );

        let ops_log = fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("foreign_owned_sweep_skip")
                && ops_log.contains("owner_pane=%73")
                && ops_log.contains("current_pane=%70"),
            "foreign-owned skip should be logged for audit:\n{ops_log}"
        );
    }
    #[test]
    fn preflight_sweep_commits_same_owner_doc() {
        use std::fs;
        let dir = setup_project();
        let root = dir.path();
        initialize_git_head(root);

        let primary_content = "---\nagent_doc_session: primary\n---\n\n## User\n\nHello\n\n## Assistant\n\nReply\n\n## User\n\n";
        let primary = write_committed_doc(root, "primary.md", primary_content, "add primary", None);

        let secondary_content = "---\nagent_doc_session: secondary\n---\n\n## User\n\nHi\n\n## Assistant\n\nResponse\n\n## User\n\n";
        let secondary = write_committed_doc(
            root,
            "secondary.md",
            secondary_content,
            "add secondary",
            Some("2026-01-01T00:00:00Z"),
        );

        std::thread::sleep(std::time::Duration::from_millis(50));
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &secondary,
            &format!("{}\n<!-- agent updated -->", secondary_content),
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        write_session_registry(
            root,
            &[
                ("primary-session", "%70", &primary, "@1", "2026-01-01"),
                ("secondary-session", "%70", &secondary, "@1", "2026-01-01"),
            ],
        );
        agent_doc_session_actor_io::project_binding_in(
            root,
            &primary.to_string_lossy(),
            "primary-session",
            "%70",
            "@1",
            "test",
            "primary_owner",
        )
        .unwrap();
        // Leave the sibling owner in the durable registry so this exercises the sweep
        // fallback projection without seeding an invalid two-document actor
        // alias for pane %70.

        with_test_pane_authority_observations(
            agent_doc_state_backbone::pane_execution_authority::InvocationIdentity::ExplicitActor {
                pane_id: "%70".to_string(),
                generation: Some(1),
                proves_document_owner: true,
            },
            agent_doc_state_backbone::pane_execution_authority::OwnerObservation::Present {
                pane_id: "%70".to_string(),
                generation: Some(1),
                liveness: agent_doc_state_backbone::pane_execution_authority::OwnerLiveness::Live,
            },
            || run(&primary),
        )
        .unwrap();

        let log = Command::new("git")
            .current_dir(root)
            .args(["log", "--oneline", "-4"])
            .output()
            .unwrap();
        let log_str = String::from_utf8_lossy(&log.stdout);
        assert!(
            log_str.contains("agent-doc(secondary):"),
            "same-owner secondary.md should still be sweep-committed, got:\n{log_str}"
        );

        let head_secondary = Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:secondary.md"])
            .output()
            .unwrap();
        let head_secondary = String::from_utf8_lossy(&head_secondary.stdout);
        assert!(
            head_secondary.contains("agent updated"),
            "same-owner snapshot drift should land in HEAD:\n{head_secondary}"
        );
    }

    #[test]
    fn preflight_integrity_gate_fails_before_recovery_or_maintenance() {
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("session.md");
        let malformed = concat!(
            "---\nagent_doc_session: test\nagent_doc_lint_dialect: off\n---\n\n",
            "<!-- agent:exchange -->\n",
            "<!-- agent:notes -->\ncorrupted\n",
            "<!-- /agent:exchange -->\n",
            "<!-- /agent:notes -->\n",
        );
        fs::write(&doc, malformed).unwrap();

        let err = run_with_options(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
        )
        .expect_err("preflight must reject malformed component authority");
        assert!(err.to_string().contains("[integrity-gate] INTERRUPTED"));
        assert_eq!(fs::read_to_string(&doc).unwrap(), malformed);
        assert!(!dir.path().join(".agent-doc").exists());
    }

    #[test]
    fn preflight_repairs_joined_run_markers_through_the_current_editor_cut() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let header = "---\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n";
        let welded = format!(
            "{header}## Scratch <!-- agent:run id=\"scratch\" -->- review this\n<!-- /agent:run -->4\n"
        );
        let repaired = format!(
            "{header}## Scratch <!-- agent:run id=\"scratch\" -->\n- review this\n<!-- /agent:run -->\n4\n"
        );
        std::fs::write(&doc, &repaired).unwrap();
        agent_doc_test_support::publish_editor_text_via_crdt_relay(
            &doc,
            "preflight-joined-markers",
            &welded,
        );
        let mut stale = format!("{welded}An older operator edit.\n");
        let err = repair_trailing_component_markers_before_admission(&doc, &mut stale)
            .expect_err("a stale observed cut cannot replace the live CRDT");
        assert!(format!("{err:#}").contains("retry_crdt_merge"));
        let mut current = resolve_current_preflight_document(&doc, "test_joined_markers").unwrap();
        assert_eq!(current, welded);

        repair_trailing_component_markers_before_admission(&doc, &mut current).unwrap();

        assert_eq!(current, repaired);
        agent_doc_lint_io::validate_structure_on_content(&doc, &current).unwrap();
    }

    #[test]
    fn preflight_normalizes_duplicate_response_replay_boundary_before_integrity_gate() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let clean = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n",
            "<!-- agent:boundary:clean -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let duplicated = clean.replace(
            "<!-- agent:boundary:clean -->",
            concat!(
                "<!-- agent:boundary:stale -->\n",
                "### Re: retained — gpt-5\n\nRetained response.\n",
                "<!-- agent:boundary:latest -->",
            ),
        );
        std::fs::write(&doc, clean).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            clean,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_test_support::publish_editor_text_via_crdt_relay(
            &doc,
            "preflight-boundary-dedup",
            &duplicated,
        );

        run_with_options(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
        )
        .unwrap();

        let current = resolve_current_preflight_document(&doc, "test_boundary_dedup").unwrap();
        assert_eq!(current.matches("agent:boundary:").count(), 1);
        assert!(current.contains("agent:boundary:latest"));
        assert!(current.contains("❯ operator prompt"));
        assert!(current.contains("Retained response."));
    }

    #[test]
    fn preflight_restores_captured_interrupted_empty_response_before_integrity_gate() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let baseline = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ reproduce interrupted response\n",
            "<!-- agent:boundary:latest -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(baseline), Some(baseline)).unwrap();
        agent_doc_capture_io::capture_response_with_current_content(
            &doc,
            "### Re: retained response — gpt-5\n\nRecovered body.\n",
            baseline,
        )
        .unwrap();
        let interrupted = baseline.replace(
            "<!-- agent:boundary:latest -->",
            "### Re: retained response — gpt-5 (HEAD)\n\n<!-- agent:boundary:latest -->",
        );
        agent_doc_test_support::publish_editor_text_via_crdt_relay(
            &doc,
            "preflight-empty-response-repair",
            &interrupted,
        );

        run_with_options(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
        )
        .unwrap();

        let current =
            resolve_current_preflight_document(&doc, "test_empty_response_repair").unwrap();
        assert_eq!(current.matches("### Re: retained response").count(), 1);
        assert!(current.contains("Recovered body."));
        assert!(current.contains("❯ reproduce interrupted response"));
        assert!(current.contains("agent:boundary:latest"));
        agent_doc_lint_io::validate_structure_on_content(&doc, &current).unwrap();
    }

    #[test]
    fn preflight_collapses_checkpoint_proven_fourfold_tail_without_losing_edits() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let captured_response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: marker handling — gpt-5\n\n",
            "The artifact is `<!-- agent:boundary:f4405030:frontend --><!-- /agent:exchange -->`.\n",
            "<!-- /patch:exchange -->\n",
        );
        let baseline = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ original operator prompt\n\n",
            "### Re: marker handling — gpt-5\n\n",
            "The artifact is `<!-- agent:boundary:f4405030:frontend --><!-- /agent:exchange -->`.\n",
            "<!-- agent:boundary:old -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- [ ] Existing work.\n",
            "<!-- /agent:queue -->\n",
        );
        let replayed_tail = concat!(
            "\n#subagent: Fix sample-sdk queue replay.\n\n",
            "Preserve this newer operator edit.\n\n",
            "```text\n",
            "sample output\n",
            "```\n",
        );
        let replayed = format!(
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n",
                "<!-- agent:exchange patch=append subagents -->\n",
                "❯ original operator prompt\n\n",
                "### Re: marker handling — gpt-5\n\n",
                "The artifact is `...`.\n",
                "{replayed_tail}{replayed_tail}{replayed_tail}{replayed_tail}",
                "<!-- agent:boundary:new -->\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue -->\n",
                "- [ ] Existing work.\n",
                "- [ ] Add corresponding subagent attributes.\n",
                "<!-- /agent:queue -->\n",
            ),
            replayed_tail = replayed_tail,
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let cycle = agent_doc_cycle_state_io::start_preflight(&doc, Some(baseline), Some(baseline))
            .unwrap();
        let response_sha = agent_doc_hash::content_hash(captured_response);
        agent_doc_cycle_state_io::append_response_captured_body(
            &doc,
            agent_doc_cycle_state_io::CapturedResponseFactInput {
                cycle_id: &cycle.cycle_id,
                capture_id: &cycle.cycle_id,
                response_sha256: &response_sha,
                response_body: captured_response,
                intent_body: Some(captured_response),
                mutation_plan_json: None,
                file_hash: Some(&agent_doc_hash::content_hash(baseline)),
                snapshot_hash: Some(&agent_doc_hash::content_hash(baseline)),
                baseline_content: Some(baseline),
            },
        )
        .unwrap();
        agent_doc_test_support::publish_editor_text_via_crdt_relay(
            &doc,
            "preflight-fourfold-tail-dedup",
            &replayed,
        );

        run_with_options(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
        )
        .unwrap();

        let current = resolve_current_preflight_document(&doc, "test_fourfold_tail_dedup").unwrap();
        assert_eq!(current.matches(replayed_tail).count(), 1);
        assert!(current.contains("The artifact is `...`."));
        assert!(!current.contains("f4405030"));
        assert!(current.contains("<!-- agent:exchange patch=append subagents -->"));
        assert!(current.contains("- [ ] Add corresponding subagent attributes."));
        assert_eq!(current.matches("agent:boundary:").count(), 1);
        assert!(current.contains("agent:boundary:new"));
    }

    #[test]
    fn preflight_retires_redundant_intent_before_retaining_exact_projection() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let clean = concat!(
            "---\nagent_doc_session: exact-doubled-preflight\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n",
            "<!-- agent:boundary:clean -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let doubled = format!("{clean}{clean}");
        std::fs::write(&doc, clean).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            clean,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_document_realtime_io::retain_deferred_document_write_target(
            &doc,
            clean,
            clean,
            "legacy_delivery_failed_to_all",
            agent_doc_state_backbone::DocumentWriteDeferredReason::EditorOwnerWithoutRegisteredReplica,
        )
        .unwrap();
        agent_doc_test_support::publish_editor_text_via_crdt_relay(
            &doc,
            "preflight-exact-doubled-retirement",
            &doubled,
        );

        run_with_options(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
        )
        .unwrap();

        let current =
            resolve_current_preflight_document(&doc, "test_exact_doubled_retirement").unwrap();
        assert_eq!(current, clean);
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), clean);
        let journal = agent_doc_document_realtime_io::pending_document_write_journal(&doc);
        assert!(
            journal
                .iter()
                .all(|intent| intent.source.token() != "legacy_delivery_failed_to_all"),
            "the redundant historical lineage must be retired through state events: {journal:?}",
        );
        assert!(
            journal.iter().all(|intent| intent.target_content == clean),
            "any remaining intent must be only the exact lazy controller projection: {journal:?}",
        );
    }

    /// `#rundocsstop` (haiven-dev `tasks/docs.md`, 2026-10-15 21:39Z): two open
    /// `- [ ] [#id]` rows outside `agent:backlog` made preflight refuse the
    /// operator's Run Agent Doc, so the hook told the agent not to respond and the
    /// operator's edit went unanswered. Operator steering after a closed cycle is
    /// now admitted with the finding as a repair directive in the contract; the
    /// same document with no steering still refuses.
    #[test]
    fn preflight_admits_operator_steering_over_shadow_backlog_rows_as_a_repair() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("session.md");
        let committed = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior\n\nDone.\n",
            "<!-- agent:boundary:committed -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#live1] Real backlog work\n",
            "<!-- /agent:backlog -->\n\n",
            "## Parked\n\n",
            "- [ ] [#todopr49answers] Answer the ADR 0025 questions\n",
            "- [ ] [#todopr49automerge] Disarm squash auto-merge\n",
        );
        std::fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        commit_all(root, "committed", None);

        let refused =
            run_with_options_to_writer(&doc, PreflightOptions::default(), &mut Vec::new())
                .expect_err("no operator steering keeps the shadow-backlog refusal")
                .to_string();
        assert!(
            refused.contains("exist only outside live agent:backlog")
                && refused.contains("#todopr49answers"),
            "{refused}"
        );

        let steered = committed.replace(
            "<!-- agent:boundary:committed -->",
            "<!-- agent:boundary:committed -->\nWhy did the agent suggest int32 in the ADR?",
        );
        std::fs::write(&doc, &steered).unwrap();
        let verdict = agent_doc_session_check_io::turn_admission(&doc, false).unwrap();
        assert!(verdict.continues_with_steering(), "{verdict:?}");

        let mut output = Vec::new();
        run_with_options_to_writer(&doc, PreflightOptions::default(), &mut output)
            .expect("operator steering must be admitted over shadow backlog rows");
        let contract: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(contract["no_changes"], false, "{contract:#}");
        let repair = contract["warnings"]
            .as_array()
            .and_then(|warnings| {
                warnings.iter().find(|warning| {
                    warning["code"] == agent_doc_preflight_io::SHADOW_OPEN_BACKLOG_REPAIR_WARNING
                })
            })
            .unwrap_or_else(|| panic!("contract must carry the repair directive: {contract:#}"));
        let message = repair["message"].as_str().unwrap();
        assert!(
            message.contains("#todopr49answers") && message.contains("#todopr49automerge"),
            "{message}"
        );
        assert!(
            std::fs::read_to_string(&doc)
                .unwrap()
                .contains("Why did the agent suggest int32 in the ADR?"),
            "the operator's edit stays this turn's prompt"
        );
    }

    fn probe_contract(doc: &std::path::Path) -> serde_json::Value {
        let mut output = Vec::new();
        run_with_options_to_writer(
            doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
            &mut output,
        )
        .unwrap_or_else(|error| panic!("preflight probe failed: {error}"));
        serde_json::from_slice(&output).unwrap_or_else(|error| {
            panic!(
                "preflight probe was not JSON ({error}): {}",
                String::from_utf8_lossy(&output)
            )
        })
    }

    #[test]
    fn preflight_composes_ancestor_project_rules_then_nearest_then_session_rules() {
        let dir = setup_project();
        std::fs::write(
            dir.path().join(".agent-doc/project.md"),
            concat!(
                "<!-- agent:rules -->\n",
                "- Ancestor workspace rule.\n",
                "<!-- /agent:rules -->\n",
            ),
        )
        .unwrap();
        let nested = dir.path().join("sample-app");
        std::fs::create_dir_all(nested.join(".agent-doc")).unwrap();
        std::fs::write(
            nested.join(".agent-doc/project.md"),
            concat!(
                "<!-- agent:rules -->\n",
                "- Nearest list rule.\n",
                "- Nearest second list rule.\n",
                "<!-- /agent:rules -->\n",
                "<!-- agent:rules -->\n",
                "Nearest free text.\n",
                "\n",
                "It stays one rule.\n",
                "<!-- /agent:rules -->\n",
            ),
        )
        .unwrap();
        let doc = nested.join("sampleorders.md");
        let baseline = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:rules -->\n",
            "- Session list rule.\n",
            "<!-- /agent:rules -->\n",
            "<!-- agent:rules -->\n",
            "Session free text.\n",
            "<!-- /agent:rules -->\n",
            "<!-- agent:exchange patch=append -->\n",
            "## User\n\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        std::fs::write(
            &doc,
            baseline.replace(
                "## User\n\n",
                "## User\n\nPlease run the focused test for sample-app.\n",
            ),
        )
        .unwrap();

        let contract = probe_contract(&doc);
        assert_eq!(
            contract["agent_rules"],
            serde_json::json!([
                "Ancestor workspace rule.",
                "Nearest list rule.",
                "Nearest second list rule.",
                "Nearest free text.\n\nIt stays one rule.",
                "Session list rule.",
                "Session free text.",
            ]),
            "{contract:#}"
        );
        assert_eq!(
            contract["agent_rules_guidance"],
            agent_doc_element::rules::AGENT_RULES_GUIDANCE
        );
        assert_eq!(contract["no_changes"], false, "{contract:#}");
        let diff = contract["diff"].as_str().unwrap_or_default();
        assert!(
            diff.contains("Please run the focused test for sample-app."),
            "{diff}"
        );
        assert!(!diff.contains("Nearest list rule."), "{diff}");
        assert!(!diff.contains("Session free text."), "{diff}");
        assert!(!diff.contains("Ancestor workspace rule."), "{diff}");
    }

    #[test]
    fn preflight_includes_ancestor_project_rules_when_the_nearest_project_has_no_project_file() {
        let dir = setup_project();
        std::fs::write(
            dir.path().join(".agent-doc/project.md"),
            concat!(
                "<!-- agent:rules -->\n",
                "- Ancestor workspace rule.\n",
                "<!-- /agent:rules -->\n",
            ),
        )
        .unwrap();
        let nested = dir.path().join("sample-app");
        std::fs::create_dir_all(nested.join(".agent-doc")).unwrap();
        let doc = nested.join("sampleorders.md");
        std::fs::write(
            &doc,
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:rules -->\n",
                "Session free text only.\n",
                "<!-- /agent:rules -->\n",
                "<!-- agent:exchange patch=append -->\n",
                "<!-- /agent:exchange -->\n",
            ),
        )
        .unwrap();

        let contract = probe_contract(&doc);
        assert_eq!(
            contract["agent_rules"],
            serde_json::json!(["Ancestor workspace rule.", "Session free text only."]),
            "{contract:#}"
        );
    }

    /// `#firstprinciples`: principle items in the global principles file,
    /// every ancestor project file, and the session compose into
    /// `principles`; a nearer principle with one id replaces a farther one;
    /// principle items leave `agent_rules`; a principle edited in the same
    /// cycle as a real prompt is injected with its current text.
    #[test]
    fn preflight_injects_principles_from_global_projects_and_session_nearest_wins() {
        let dir = setup_project();
        let global = dir.path().join("operator-config/agent-doc/principles.md");
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        std::fs::write(
            &global,
            concat!(
                "<!-- agent:rules -->\n",
                "- principle [#no-reask]: Never re-ask an answered question.\n",
                "  rationale: It spends operator attention twice.\n",
                "- principle [#velocity]: When a release is blocked, velocity over polish.\n",
                "<!-- /agent:rules -->\n",
            ),
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/project.md"),
            concat!(
                "<!-- agent:rules -->\n",
                "- Ancestor workspace rule.\n",
                "- principle [#editor-authority]: Editor-visible operator text is authoritative.\n",
                "  rationale: The operator reads and edits the editor buffer.\n",
                "  scope: project\n",
                "<!-- /agent:rules -->\n",
            ),
        )
        .unwrap();
        let nested = dir.path().join("sample-app");
        std::fs::create_dir_all(nested.join(".agent-doc")).unwrap();
        std::fs::write(
            nested.join(".agent-doc/project.md"),
            concat!(
                "<!-- agent:rules -->\n",
                "- principle [#velocity]: In sample-app, correctness over velocity.\n",
                "<!-- /agent:rules -->\n",
            ),
        )
        .unwrap();
        let doc = nested.join("sampleorders.md");
        let baseline = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:rules -->\n",
            "- Session list rule.\n",
            "- principle [#orders-first]: Order data is never dropped.\n",
            "<!-- /agent:rules -->\n",
            "<!-- agent:exchange patch=append -->\n",
            "## User\n\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        std::fs::write(
            &doc,
            baseline
                .replace(
                    "## User\n\n",
                    "## User\n\nShould we ship without the polish pass?\n",
                )
                .replace(
                    "Order data is never dropped.",
                    "Order data is never dropped or reordered.",
                ),
        )
        .unwrap();

        let contract = with_global_principles_path(&global, || probe_contract(&doc));
        assert_eq!(
            contract["agent_rules"],
            serde_json::json!(["Ancestor workspace rule.", "Session list rule."]),
            "principle items are not also agent_rules: {contract:#}"
        );
        let summary: Vec<(String, String, String, Vec<String>)> = contract["principles"]
            .as_array()
            .unwrap_or_else(|| panic!("principles missing: {contract:#}"))
            .iter()
            .map(|principle| {
                (
                    principle["id"].as_str().unwrap().to_string(),
                    principle["statement"].as_str().unwrap().to_string(),
                    principle["scope"].as_str().unwrap().to_string(),
                    principle["overrides"]
                        .as_array()
                        .map(|values| {
                            values
                                .iter()
                                .map(|value| value.as_str().unwrap().to_string())
                                .collect()
                        })
                        .unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "no-reask".to_string(),
                    "Never re-ask an answered question.".to_string(),
                    "global".to_string(),
                    vec![],
                ),
                (
                    "velocity".to_string(),
                    "In sample-app, correctness over velocity.".to_string(),
                    "project".to_string(),
                    vec![global.display().to_string()],
                ),
                (
                    "editor-authority".to_string(),
                    "Editor-visible operator text is authoritative.".to_string(),
                    "project".to_string(),
                    vec![],
                ),
                (
                    "orders-first".to_string(),
                    "Order data is never dropped or reordered.".to_string(),
                    "document".to_string(),
                    vec![],
                ),
            ],
            "{contract:#}"
        );
        assert_eq!(
            contract["principles"][0]["rationale"],
            "It spends operator attention twice."
        );
        assert_eq!(
            contract["principles"][2]["source"],
            dir.path()
                .join(".agent-doc/project.md")
                .display()
                .to_string()
        );
        assert_eq!(
            contract["principles_guidance"],
            agent_doc_principles::PRINCIPLES_GUIDANCE
        );
        let codes: Vec<&str> = contract["warnings"]
            .as_array()
            .map(|warnings| {
                warnings
                    .iter()
                    .filter_map(|warning| warning["code"].as_str())
                    .filter(|code| code.starts_with("principle_"))
                    .collect()
            })
            .unwrap_or_default();
        assert!(codes.is_empty(), "{contract:#}");
        let diff = contract["diff"].as_str().unwrap_or_default();
        assert!(
            diff.contains("Should we ship without the polish pass?"),
            "{diff}"
        );
    }

    /// A malformed principle stays an ordinary rule, and scope problems are
    /// warnings; neither fails preflight. No principles, no contract keys.
    #[test]
    fn preflight_reports_principle_authoring_problems_as_warnings() {
        let dir = setup_project();
        std::fs::write(
            dir.path().join(".agent-doc/project.md"),
            concat!(
                "<!-- agent:rules -->\n",
                "- principle: forgot the id\n",
                "- fact [#bad id]: not a premise\n",
                "- principle [#everywhere]: Applies everywhere.\n",
                "  scope: global\n",
                "<!-- /agent:rules -->\n",
            ),
        )
        .unwrap();
        let doc = dir.path().join("doc.md");
        std::fs::write(
            &doc,
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "<!-- /agent:exchange -->\n",
            ),
        )
        .unwrap();
        let missing_global = dir.path().join("no-such-config/principles.md");
        let contract = with_global_principles_path(&missing_global, || probe_contract(&doc));
        assert_eq!(
            contract["agent_rules"],
            serde_json::json!(["principle: forgot the id", "fact [#bad id]: not a premise"]),
            "{contract:#}"
        );
        assert_eq!(contract["principles"][0]["id"], "everywhere");
        assert_eq!(contract["principles"][0]["scope"], "project");
        let warnings = contract["warnings"].as_array().cloned().unwrap_or_default();
        let malformed = warnings
            .iter()
            .find(|warning| warning["code"] == agent_doc_principles::ISSUE_MALFORMED)
            .unwrap_or_else(|| panic!("{contract:#}"));
        assert!(
            malformed["message"]
                .as_str()
                .unwrap()
                .contains("needs an id"),
            "{malformed:#}"
        );
        // `#factmalformedwarning`: reaches preflight the same way.
        let malformed_fact = warnings
            .iter()
            .find(|warning| warning["code"] == agent_doc_principles::ISSUE_FACT_MALFORMED)
            .unwrap_or_else(|| panic!("{contract:#}"));
        assert!(
            malformed_fact["message"]
                .as_str()
                .unwrap()
                .contains("fact id \"bad id\""),
            "{malformed_fact:#}"
        );
        let mismatch = warnings
            .iter()
            .find(|warning| warning["code"] == agent_doc_principles::ISSUE_SCOPE_MISMATCH)
            .unwrap_or_else(|| panic!("{contract:#}"));
        assert!(
            mismatch["message"]
                .as_str()
                .unwrap()
                .contains("principles.md"),
            "{mismatch:#}"
        );

        std::fs::write(dir.path().join(".agent-doc/project.md"), "").unwrap();
        let contract = with_global_principles_path(&missing_global, || probe_contract(&doc));
        assert!(contract.get("principles").is_none(), "{contract:#}");
        assert!(
            contract.get("principles_guidance").is_none(),
            "{contract:#}"
        );
    }

    /// `#firstprinciplesrederive`: preflight compares each principle and fact
    /// statement with the digests in state.db. A reworded principle and a
    /// deleted fact reach `premise_changes` with guidance. A probe and a
    /// preflight that starts no turn report them without consuming them; the
    /// turn that starts records the current digests, so they are reported once.
    #[test]
    fn preflight_reports_changed_and_removed_premises_until_a_turn_starts() {
        let dir = setup_project();
        let doc = dir.path().join("doc.md");
        let missing_global = dir.path().join("no-such-config/principles.md");
        let reworded = "Correctness over velocity.";
        let document = |prompt: &str| {
            format!(
                concat!(
                    "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                    "<!-- agent:rules -->\n",
                    "- principle [#velocity]: {reworded}\n",
                    "- fact [#jws]: Credentials are JWS.\n",
                    "<!-- /agent:rules -->\n",
                    "<!-- agent:exchange patch=append -->\n",
                    "{prompt}",
                    "<!-- /agent:exchange -->\n",
                ),
                reworded = reworded,
                prompt = prompt,
            )
        };
        let idle = document("");
        std::fs::write(&doc, &idle).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &idle,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let root = agent_doc_project_root_io::project_root_containing(&doc).unwrap();
        let document_id = agent_doc_hash::document_id_for_path(&doc);
        let stored = |kind: &str, id: &str, statement: &str| {
            agent_doc_sqlite::premise_statement_index::PremiseStatementRow {
                kind: kind.into(),
                premise_id: id.into(),
                digest: agent_doc_hash::content_hash(statement),
                statement: statement.into(),
                source: doc.display().to_string(),
            }
        };
        agent_doc_sqlite::premise_statement_index::replace_for_project(
            &root,
            &document_id,
            &[
                stored(
                    "principle",
                    "velocity",
                    "When a release is blocked, velocity over polish.",
                ),
                stored("fact", "blocked", "The release is blocked on review."),
                stored("fact", "jws", "Credentials are JWS."),
            ],
            1,
        )
        .unwrap();
        let run = |options: PreflightOptions| -> serde_json::Value {
            let mut output = Vec::new();
            with_global_principles_path(&missing_global, || {
                run_with_options_to_writer(&doc, options, &mut output)
            })
            .unwrap_or_else(|error| panic!("preflight failed: {error}"));
            serde_json::from_slice(&output).unwrap()
        };
        let summary = |contract: &serde_json::Value| -> Vec<(String, String, String)> {
            contract["premise_changes"]
                .as_array()
                .map(|changes| {
                    changes
                        .iter()
                        .map(|change| {
                            (
                                change["premise"]["kind"].as_str().unwrap().to_string(),
                                change["premise"]["id"].as_str().unwrap().to_string(),
                                change["change"].as_str().unwrap().to_string(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let expected = vec![
            ("principle".into(), "velocity".into(), "changed".into()),
            ("fact".into(), "blocked".into(), "removed".into()),
        ];

        let probe = run(PreflightOptions {
            probe: true,
            ..Default::default()
        });
        assert_eq!(summary(&probe), expected, "{probe:#}");
        let no_turn = run(PreflightOptions::default());
        assert_eq!(no_turn["no_changes"], true, "{no_turn:#}");
        assert_eq!(
            summary(&no_turn),
            expected,
            "the probe consumed nothing: {no_turn:#}"
        );

        std::fs::write(&doc, document("Ship without the polish pass?\n")).unwrap();
        let contract = run(PreflightOptions::default());
        assert_eq!(contract["no_changes"], false, "{contract:#}");
        assert_eq!(
            summary(&contract),
            expected,
            "a no-turn preflight consumed nothing: {contract:#}"
        );
        let changes = &contract["premise_changes"];
        assert_eq!(
            changes[0]["previous_statement"],
            "When a release is blocked, velocity over polish."
        );
        assert_eq!(changes[0]["statement"], reworded);
        assert!(changes[1].get("statement").is_none(), "{contract:#}");
        assert_eq!(changes[0]["affected"], serde_json::json!([]));
        assert!(
            contract["premise_changes_guidance"]
                .as_str()
                .is_some_and(|guidance| guidance.contains("rederive")),
            "{contract:#}"
        );
        assert!(
            contract.get("derivation_contradictions").is_none(),
            "{contract:#}"
        );
        assert!(
            contract["agent_rules"]
                .as_array()
                .is_some_and(|rules| rules.iter().any(|rule| rule
                    .as_str()
                    .is_some_and(|rule| rule.starts_with("fact [#jws]")))),
            "a fact item stays in agent_rules as written: {contract:#}"
        );

        let rows = agent_doc_sqlite::premise_statement_index::load_for_project(&root, &document_id)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| (
                    row.kind.as_str(),
                    row.premise_id.as_str(),
                    row.statement.as_str()
                ))
                .collect::<Vec<_>>(),
            vec![
                ("fact", "jws", "Credentials are JWS."),
                ("principle", "velocity", reworded),
            ],
            "the turn recorded the current statements"
        );
        let after = run(PreflightOptions {
            probe: true,
            ..Default::default()
        });
        assert!(after.get("premise_changes").is_none(), "{after:#}");
    }

    /// A nested project with its own `.git` still reads that project's
    /// `project.md` and the ancestor workspace `project.md`. Discovery does
    /// not stop at the nested gitdir.
    #[test]
    fn preflight_reads_nested_and_ancestor_project_files_across_a_gitdir() {
        let dir = setup_project();
        std::fs::write(
            dir.path().join(".agent-doc/project.md"),
            concat!(
                "---\npresets:\n",
                "  '#ancestor-only': Ancestor preset body.\n",
                "  '#shared': Ancestor shared body.\n",
                "---\n\n",
                "<!-- agent:rules -->\n",
                "- Ancestor workspace rule.\n",
                "<!-- /agent:rules -->\n",
            ),
        )
        .unwrap();
        let nested = dir.path().join("src/nested-app");
        std::fs::create_dir_all(nested.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(nested.join("tasks")).unwrap();
        std::fs::write(
            nested.join(".git"),
            "gitdir: ../../.git/modules/src/nested-app\n",
        )
        .unwrap();
        std::fs::write(
            nested.join(".agent-doc/project.md"),
            concat!(
                "---\npresets:\n",
                "  '#nested-only': Nested preset body.\n",
                "  '#shared': Nested shared body.\n",
                "---\n\n",
                "<!-- agent:rules -->\n",
                "- Nested project rule.\n",
                "<!-- /agent:rules -->\n",
            ),
        )
        .unwrap();
        let doc = nested.join("tasks/session.md");
        let session = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:rules -->\n",
            "- Session list rule.\n",
            "<!-- /agent:rules -->\n",
            "<!-- agent:exchange patch=append -->\n",
            "## User\n\n",
            "Please honor both project files.\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, session).unwrap();

        let presets =
            agent_doc_frontmatter_io::session::effective_prompt_presets_for_file(session, &doc)
                .unwrap();
        assert_eq!(
            presets.get("#ancestor-only").map(String::as_str),
            Some("Ancestor preset body.")
        );
        assert_eq!(
            presets.get("#nested-only").map(String::as_str),
            Some("Nested preset body.")
        );
        assert_eq!(
            presets.get("#shared").map(String::as_str),
            Some("Nested shared body.")
        );

        let contract = probe_contract(&doc);
        assert_eq!(
            contract["agent_rules"],
            serde_json::json!([
                "Ancestor workspace rule.",
                "Nested project rule.",
                "Session list rule.",
            ]),
            "{contract:#}"
        );
    }

    #[test]
    fn preflight_reads_ancestor_project_rules_once_when_the_session_is_nested_project_md() {
        let dir = setup_project();
        std::fs::write(
            dir.path().join(".agent-doc/project.md"),
            concat!(
                "<!-- agent:rules -->\n",
                "- Ancestor workspace rule.\n",
                "<!-- /agent:rules -->\n",
            ),
        )
        .unwrap();
        let nested = dir.path().join("src/nested-app");
        std::fs::create_dir_all(nested.join(".agent-doc")).unwrap();
        std::fs::write(
            nested.join(".git"),
            "gitdir: ../../.git/modules/src/nested-app\n",
        )
        .unwrap();
        let doc = nested.join(".agent-doc/project.md");
        std::fs::write(
            &doc,
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:rules -->\n",
                "- Nested project rule.\n",
                "<!-- /agent:rules -->\n",
                "<!-- agent:exchange patch=append -->\n",
                "## User\n\n",
                "Please run the focused test for nested-app.\n",
                "<!-- /agent:exchange -->\n",
            ),
        )
        .unwrap();

        let contract = probe_contract(&doc);
        assert_eq!(
            contract["agent_rules"],
            serde_json::json!(["Ancestor workspace rule.", "Nested project rule."]),
            "{contract:#}"
        );
    }

    #[test]
    fn preflight_rules_only_edit_does_not_start_a_turn() {
        let dir = setup_project();
        let doc = dir.path().join("sampleorders.md");
        let baseline = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:rules -->\n",
            "- Old sample rule.\n",
            "<!-- /agent:rules -->\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        std::fs::write(
            &doc,
            baseline.replace(
                "- Old sample rule.",
                "- New sample rule that must not start a turn.",
            ),
        )
        .unwrap();

        let contract = probe_contract(&doc);
        assert_eq!(contract["no_changes"], true, "{contract:#}");
        assert_eq!(
            contract["agent_rules"],
            serde_json::json!(["New sample rule that must not start a turn."]),
            "{contract:#}"
        );
        assert!(contract["diff"].is_null(), "{contract:#}");
    }

    #[test]
    fn preflight_does_not_duplicate_rules_when_the_session_is_project_md() {
        let dir = setup_project();
        let doc = dir.path().join(".agent-doc/project.md");
        std::fs::write(
            &doc,
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:rules -->\n",
                "- Once only.\n",
                "<!-- /agent:rules -->\n",
                "<!-- agent:exchange patch=append -->\n",
                "## User\n\n",
                "Please run the focused test for sample-app.\n",
                "<!-- /agent:exchange -->\n",
            ),
        )
        .unwrap();

        let contract = probe_contract(&doc);
        assert_eq!(
            contract["agent_rules"],
            serde_json::json!(["Once only."]),
            "{contract:#}"
        );
    }

    #[test]
    fn preflight_surfaces_persistent_status_sync_instruction() {
        let dir = setup_project();
        let doc = dir.path().join("status-sync.md");
        std::fs::write(
            &doc,
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:status patch=replace sync=\"Keep the published release current\" interval=5m -->\n",
                "Release not checked.\n",
                "<!-- /agent:status -->\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "<!-- /agent:exchange -->\n",
            ),
        )
        .unwrap();

        let mut output = Vec::new();
        run_with_options_to_writer(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
            &mut output,
        )
        .unwrap();
        let contract: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            contract["status_sync"]["instruction"],
            "Keep the published release current"
        );
        assert_eq!(contract["status_sync"]["mode"], "additive");
        assert_eq!(contract["status_sync"]["interval_ms"], 300_000);
        assert!(contract.get("status_sync_revert").is_none(), "{contract}");
    }

    #[test]
    fn preflight_starts_a_turn_for_an_unanswered_place_and_not_for_its_output() {
        let dir = setup_project();
        let unanswered = dir.path().join("place-due.md");
        let due = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:place id=\"step-1\" -->\n",
            "Rewrite the paragraph above as a numbered runbook.\n",
            "<!-- place:out -->\n",
            "<!-- /place:out -->\n",
            "<!-- /agent:place -->\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&unanswered, due).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &unanswered,
            due,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let contract = probe_contract(&unanswered);
        assert_eq!(contract["no_changes"], false, "{contract:#}");
        assert_eq!(contract["diff_type"], "place", "{contract:#}");
        assert_eq!(contract["places"][0]["id"], "step-1");
        assert_eq!(contract["places"][0]["needs_write"], true);
        assert!(
            contract["places_guidance"]
                .as_str()
                .unwrap()
                .contains("place set"),
            "{contract:#}"
        );

        let answered = dir.path().join("place-answered.md");
        let filled = due.replace(
            "<!-- place:out -->\n",
            "<!-- place:out -->\n1. Keep the service names.\n",
        );
        std::fs::write(&answered, &filled).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &answered,
            &filled,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let contract = probe_contract(&answered);
        assert_eq!(contract["no_changes"], true, "{contract:#}");
        assert!(contract.get("places").is_none(), "{contract:#}");
    }

    #[test]
    fn preflight_names_place_repair_for_a_missing_output_block() {
        let dir = setup_project();
        let doc = dir.path().join("place-broken.md");
        let body = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:place id=\"step-1\" -->\n",
            "Rewrite it.\n",
            "<!-- /agent:place -->\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, body).unwrap();
        let err = run_with_options_to_writer(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
            &mut Vec::new(),
        )
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("place repair"), "{message}");
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), body);
    }

    /// `#statussyncrevert`: an editor change (2026-10-28 12:27Z, an IntelliJ
    /// Ctrl+Z) that moved the managed block off its latest synced value is
    /// reported in the preflight contract so the cycle re-syncs it.
    #[test]
    fn preflight_reports_a_status_sync_payload_reverted_off_its_synced_value() {
        let dir = setup_project();
        let doc = dir.path().join("status-sync-revert.md");
        let synced = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:status patch=replace sync=\"Keep the published release current\" -->\n",
            "<!-- status:sync -->\nLatest release: v0.35.559\n<!-- /status:sync -->\n",
            "<!-- /agent:status -->\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, synced.replace("v0.35.559", "v0.35.558")).unwrap();
        agent_doc_snapshot_io::record_status_sync_synced_payload(&doc, synced).unwrap();

        let mut output = Vec::new();
        run_with_options_to_writer(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
            &mut output,
        )
        .unwrap();
        let contract: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            contract["status_sync_revert"]["synced_payload"],
            "Latest release: v0.35.559"
        );
        let guidance = contract["status_sync_revert_guidance"].as_str().unwrap();
        assert!(guidance.contains("does not stick"), "{guidance}");
    }

    #[test]
    fn preflight_rejects_unknown_status_sync_mode() {
        let dir = setup_project();
        let doc = dir.path().join("status-sync-invalid.md");
        std::fs::write(
            &doc,
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:status sync=\"Keep release current\" sync-mode=clobber -->\n",
                "Release not checked.\n",
                "<!-- /agent:status -->\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "<!-- /agent:exchange -->\n",
            ),
        )
        .unwrap();
        let before = std::fs::read_to_string(&doc).unwrap();

        let err = run_with_options_to_writer(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid agent:status sync contract")
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), before);
    }

    #[test]
    fn preflight_refuses_nested_status_sync_and_names_the_binary_repair() {
        let dir = setup_project();
        let doc = dir.path().join("status-sync-nested.md");
        std::fs::write(
            &doc,
            concat!(
                "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
                "<!-- agent:status sync=\"Keep release current\" -->\n",
                "\nReview pass done.\n\n",
                "<!-- status:sync -->\n",
                "Review pass done.\n\n",
                "<!-- status:sync -->\nPublished: v2\n<!-- /status:sync -->\n",
                "<!-- /status:sync -->\n",
                "<!-- /agent:status -->\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "<!-- /agent:exchange -->\n",
            ),
        )
        .unwrap();
        let before = std::fs::read_to_string(&doc).unwrap();

        let err = run_with_options_to_writer(
            &doc,
            PreflightOptions {
                probe: true,
                ..Default::default()
            },
            &mut Vec::new(),
        )
        .unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("invalid agent:status sync contract"),
            "{message}"
        );
        assert!(
            message.contains("duplicate or nested status:sync blocks"),
            "{message}"
        );
        assert!(
            message.contains(&format!(
                "Recovery [status_sync_structure]: agent-doc status repair {}",
                doc.display()
            )),
            "{message}"
        );
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            before,
            "preflight stays fail-closed and never normalizes the document itself"
        );
    }
}
