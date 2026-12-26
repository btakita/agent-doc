//! Extracted from `write.rs` (large-module split). See parent module for context.

use super::*;
use agent_doc_start_io::{
    SessionLog, log_event, prepare_start_runtime_reentry, start_console_status,
};
use agent_doc_supervisor::{
    agent_change::harness_change_forces_fresh_spawn,
    lifecycle::{BootResumeAction, boot_resume_action},
    route_owned::RouteOwnedStartPurpose,
    run_loop::{PostChildExitAction, child_launch_plan, post_child_exit_action},
    session_lineage::{HarnessChildIdentity, HarnessSessionLineage},
};
use agent_doc_supervisor_io::ipc::SupervisorIpcLifecycleState;
use agent_doc_supervisor_process::{
    REEXEC_CAPABILITY_PROOF_CONTRACT_ENV, REEXEC_CHILD_PID_ENV, REEXEC_MASTER_FD_ENV,
    REEXEC_QUEUE_AUTO_CLEAR_BASELINE_ENV, REEXEC_REDISPATCH_IF_CHILD_DIED_ENV,
    REEXEC_ROUTE_OWNED_DISPATCH_PROMOTED_ENV, ReexecState,
    io_threads::{spawn_reader_thread, spawn_writer_thread},
    reentry_route_owned_start_purpose, resize,
};
use agent_doc_supervisor_process_io::{
    HarnessLaunchSpec, SupervisorLaunchLog, build_harness_launch_spec,
};
#[cfg(test)]
use agent_doc_supervisor_process_io::{
    supervisor_stderr_log_path, supervisor_stderr_redirect_needed,
};

/// `#autoclearorphandrain` debug-build seam. While
/// `AGENT_DOC_TEST_HOLD_PRESERVED_CHILD_REENTRY` names a file that EXISTS, a
/// preserved-child re-exec reentry, before it starts its IPC listener and
/// registers with the project controller, writes `<file>.held` and waits until
/// the test removes `<file>`. The outgoing image published the recycle
/// `InFlight` before its `execve`, so for the whole hold the supervisor is
/// restarting: alive, unreachable, and about to resume its idle watch. Bounded;
/// unavailable in optimized production builds.
fn hold_preserved_child_reentry_for_test() {
    if !cfg!(debug_assertions) {
        return;
    }
    let Some(gate) = std::env::var_os("AGENT_DOC_TEST_HOLD_PRESERVED_CHILD_REENTRY")
        .map(std::path::PathBuf::from)
        .filter(|gate| gate.exists())
    else {
        return;
    };
    let _ = std::fs::write(
        format!("{}.held", gate.display()),
        format!("pid={}\n", std::process::id()),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while gate.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn deferred_restart_ready_to_replace_child(
    deferred_until_boundary: bool,
    cycle_open: bool,
    actor_ready: bool,
) -> bool {
    !deferred_until_boundary || (!cycle_open && actor_ready)
}

/// Observe the pending-work facts that decide whether a relaunch serving an
/// operator Clear re-triggers the document (`#idlecleartriggerinject`).
///
/// One-shot at the child-exit boundary, not a poll: the cycle-open fact is the
/// same projection the restart/recycle gates read, and operator intent is the
/// shared closed-cycle `TurnAdmission` verdict, so this cannot disagree with what
/// preflight would admit.
///
/// `#clearsessioncontext`: for an open cycle it also observes whether the
/// response is durably captured — the same fail-closed projection the Clear's
/// restart admission (`#clearcapturedcycle`) read — so a clear that crossed a
/// supervisor-owned closeout does not re-drive the fresh child into it.
fn operator_clear_pending_work(
    shared: &SupervisorShared,
    file: &Path,
) -> agent_doc_supervisor::run_loop::OperatorClearPendingWork {
    let cycle_open = shared.agent_doc_cycle_open();
    if cycle_open {
        return agent_doc_supervisor::run_loop::OperatorClearPendingWork {
            cycle_open,
            cycle_response_captured: shared.agent_doc_cycle_response_captured(),
            ..Default::default()
        };
    }
    match agent_doc_session_check_io::turn_admission(file, false) {
        Ok(verdict) => agent_doc_supervisor::run_loop::OperatorClearPendingWork {
            operator_intent_pending: verdict.continues_with_operator_intent(),
            ..Default::default()
        },
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "operator_clear_pending_work_unobservable file={} error={:?} (#idlecleartriggerinject)",
                    file.display(),
                    format!("{err:#}"),
                ),
            );
            agent_doc_supervisor::run_loop::OperatorClearPendingWork {
                observation_failed: true,
                ..Default::default()
            }
        }
    }
}

pub fn run(file: &Path, force: bool, route_owned: bool) -> Result<()> {
    run_with_reap_policy(file, force, route_owned, RouteOwnedReapPolicy::Auto)
}

/// Resolve an ALREADY-RESOLVED `--resume` request against the ids sibling
/// documents already claim.
///
/// Must run on the frontmatter-resolved value, never on a bare `Latest`:
/// `resume_id_owner` only matches `ResumeRequest::Id`, so calling this before
/// frontmatter resolution silently protects nothing for the common default-resume
/// case.
///
/// `#resumeclaim`: on conflict the OWNER keeps the conversation and this document
/// starts fresh, loudly. Deliberately fail-open on lookup errors — a missing or
/// unreadable `state.db` must not block a start; the worst case is the pre-claim
/// behaviour, not a wedged supervisor.
fn resolve_resume_claim_for_start(
    canonical: &Path,
    resume: Option<agent_doc_harness::ResumeRequest>,
) -> Option<agent_doc_harness::ResumeRequest> {
    let document = canonical.to_string_lossy().to_string();
    let owner = resume
        .as_ref()
        .and_then(|request| resume_id_owner(canonical, request));
    let claim =
        agent_doc_harness::resolve_resume_claim(&document, resume.as_ref(), owner.as_deref());
    if let Some(warning) = claim.warning() {
        eprintln!("[start] warning: {warning}");
        agent_doc_ops_log_io::log_op(
            canonical,
            &format!("start_resume_claim_conflict document={document}"),
        );
    }
    claim.effective_request(resume)
}

/// `#reexecresumeflap`: whether a start may write `resume.<harness>` for `id`.
///
/// A supervisor re-exec that adopts the still-running child is not a launch: the
/// child keeps whatever thread it is on, including a new one it opened with
/// `/clear`, while its argv still names the thread it was launched with. Only the
/// hook ledger observes the live thread, so a re-exec may record an id only when
/// the ledger proves it. Otherwise the fallback is frontmatter read from disk —
/// which lags an unsaved editor — and each stale-binary re-exec rewrote the
/// document back to the pre-`/clear` thread (tasks/api.md, 2026-09-28: 01a0e962
/// and 01a0eaeb alternated across re-execs, each a whole-document write).
fn reentry_may_record_resume_id(
    preserved_child_survived: bool,
    ledger_resume_id: Option<&str>,
    id: &str,
) -> bool {
    !preserved_child_survived || ledger_resume_id.map(str::trim) == Some(id.trim())
}

/// `#frontmattersessionflap`: whether this start launches a harness that needs a
/// freshly minted conversation id.
///
/// A re-exec is transport reentry: a surviving child keeps its own thread, and
/// an adopt-only child lost during the image swap still leaves an open cycle
/// under the existing identity. A minted id is never valid for either case.
/// Minting one previously rewrote `resume.claude:` on every stale-binary re-exec
/// (agent-doc-bugs.md 2026-09-29: 67619911 -> 6408b655 at 00:18:19, right after
/// `supervisor_binary_stale_self_recycled via=execve_preserve_child`, with no
/// transcript for either id), and each rewrite was post-commit drift.
fn launch_mints_session_id(reexec_reentry: bool) -> bool {
    !reexec_reentry
}

fn resolve_resume_request_from_sources(
    requested: Option<&agent_doc_harness::ResumeRequest>,
    frontmatter_resume: Option<&str>,
    controller_resume: Option<&str>,
) -> Option<agent_doc_harness::ResumeRequest> {
    match requested? {
        agent_doc_harness::ResumeRequest::Id(id) => {
            Some(agent_doc_harness::ResumeRequest::Id(id.clone()))
        }
        agent_doc_harness::ResumeRequest::Latest => controller_resume
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .or_else(|| {
                frontmatter_resume
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
            })
            .map(|id| agent_doc_harness::ResumeRequest::Id(id.to_string())),
    }
}

fn latest_codex_session_projection(
    canonical: &Path,
    harness: &agent_doc_harness::HarnessConfig,
) -> Option<agent_doc_codex_hook_io::ActiveSessionState> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    latest_codex_session_projection_in_home(canonical, harness, home.as_deref())
}

/// [`latest_codex_session_projection`] with an explicit home, so tests never
/// race on the process-wide `HOME`.
fn latest_codex_session_projection_in_home(
    canonical: &Path,
    harness: &agent_doc_harness::HarnessConfig,
    home: Option<&Path>,
) -> Option<agent_doc_codex_hook_io::ActiveSessionState> {
    if harness.binary != "codex" {
        return None;
    }
    match agent_doc_codex_hook_io::load_latest_prompt_state_for_file(canonical) {
        Ok(Some(state)) => {
            // an untagged legacy row may still carry a Claude
            // Code session id recorded before the document switched to codex.
            let foreign_owner = home.and_then(|home| {
                let project_root = agent_doc_project_root_io::project_root_containing(canonical)?;
                resume_id_foreign_harness_owner(home, &project_root, harness, &state.session_id)
            });
            if let Some(owner) = foreign_owner {
                agent_doc_ops_log_io::log_op(
                    canonical,
                    &format!(
                        "start_codex_session_projection_rejected id={} reason=foreign_harness_transcript owner={owner}",
                        state.session_id
                    ),
                );
                return None;
            }
            Some(state)
        }
        Ok(None) => None,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                canonical,
                &format!(
                    "start_codex_session_projection_read_failed error={}",
                    format!("{err:#}").replace('\n', "\\n")
                ),
            );
            None
        }
    }
}

/// The other harness that provably owns conversation `id`, if any.
///
/// Claude Code and Codex conversation ids are both UUIDs, so a
/// document whose `agent:` switched from claude to codex could hand its Claude
/// session id to `codex resume <id>`, which hard-fails with "No saved session
/// found with ID" and wedged Restart Agent. Only Claude's transcript layout is
/// verified, so the only provable foreign owner is Claude: an id with a
/// `<home>/.claude/projects/<cwd>/<id>.jsonl` transcript is never another
/// harness's thread.
fn resume_id_foreign_harness_owner(
    home: &Path,
    project_root: &Path,
    harness: &agent_doc_harness::HarnessConfig,
    id: &str,
) -> Option<&'static str> {
    if harness.session_transcript_layout
        == agent_doc_harness::SessionTranscriptLayout::ClaudeProjects
    {
        return None;
    }
    let cwd = project_root.to_string_lossy();
    let dir = agent_doc_harness::session_transcript_dir(
        &agent_doc_harness::SessionTranscriptLayout::ClaudeProjects,
        home,
        &cwd,
    );
    (agent_doc_harness::resume_id_transcript_exists(dir.as_deref(), id) == Some(true))
        .then_some("claude")
}

/// Degrade a resolved `--resume <id>` to fresh when its transcript is verifiably
/// gone, instead of launching a harness that will hard-exit.
///
/// Also degrades an id that provably belongs to a different harness
/// (see [`resume_id_foreign_harness_owner`]).
///
/// `#resumestale`: verified against the real CLI — `claude --resume <bad-id>`
/// exits 1 with "No conversation found", it does not fall back to fresh on its
/// own. An unverified transcript layout (`resume_id_transcript_exists` returning
/// `None`) is not evidence of absence, so it passes the id through unchanged
/// rather than guessing.
fn degrade_resume_if_transcript_missing(
    canonical: &Path,
    project_root: &Path,
    harness: &agent_doc_harness::HarnessConfig,
    resume: Option<agent_doc_harness::ResumeRequest>,
    session_log: &mut Option<SessionLog>,
    route_owned: bool,
) -> Option<agent_doc_harness::ResumeRequest> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    degrade_resume_in_home(
        canonical,
        project_root,
        harness,
        resume,
        session_log,
        route_owned,
        home.as_deref(),
    )
}

/// [`degrade_resume_if_transcript_missing`] with an explicit home, so tests
/// never race on the process-wide `HOME`.
fn degrade_resume_in_home(
    canonical: &Path,
    project_root: &Path,
    harness: &agent_doc_harness::HarnessConfig,
    resume: Option<agent_doc_harness::ResumeRequest>,
    session_log: &mut Option<SessionLog>,
    route_owned: bool,
    home: Option<&Path>,
) -> Option<agent_doc_harness::ResumeRequest> {
    let Some(agent_doc_harness::ResumeRequest::Id(id)) = &resume else {
        return resume;
    };
    let Some(home) = home else {
        return resume;
    };
    if let Some(owner) = resume_id_foreign_harness_owner(home, project_root, harness, id) {
        start_console_status(
            session_log,
            route_owned,
            format!(
                "[start] warning: conversation id {id} belongs to {owner}, not {}; starting a fresh {} conversation instead of a resume that would fail",
                harness.binary, harness.binary
            ),
        );
        log_event(
            session_log,
            &format!(
                "start_resume_foreign_harness id={id} harness={} owner={owner}",
                harness.binary
            ),
        );
        agent_doc_ops_log_io::log_op(
            canonical,
            &format!(
                "start_resume_foreign_harness id={id} harness={} owner={owner}",
                harness.binary
            ),
        );
        return None;
    }
    let cwd = project_root.to_string_lossy().to_string();
    let dir =
        agent_doc_harness::session_transcript_dir(&harness.session_transcript_layout, home, &cwd);
    match agent_doc_harness::resume_id_transcript_exists(dir.as_deref(), id) {
        Some(false) => {
            start_console_status(
                session_log,
                route_owned,
                format!(
                    "[start] warning: no transcript found for conversation id {id}; starting a fresh {} conversation instead of a resume that would fail",
                    harness.binary
                ),
            );
            log_event(
                session_log,
                &format!(
                    "start_resume_transcript_missing id={id} harness={}",
                    harness.binary
                ),
            );
            agent_doc_ops_log_io::log_op(
                canonical,
                &format!("start_resume_transcript_missing id={id}"),
            );
            None
        }
        // `Some(true)`: confirmed present, proceed. `None`: unverified layout —
        // not evidence of absence, proceed rather than guess.
        Some(true) | None => resume,
    }
}

/// The other document that already records this conversation id, if any.
///
/// Checks BOTH `resume` and `agent_doc_session` frontmatter fields: a copied
/// document may carry one without the other, and the controller uses
/// `agent_doc_session` for session association independently of the `resume`
/// flag that drives harness CLI resumption. Also resolves through the realtime
/// authority when the disk read is unavailable (editor buffer is authoritative).
///
/// `#projpassstart`: **a projection pass cannot help this loop — do not wrap
/// it.** The measurement that closed `#preflightprojpass` listed
/// `resume_id_owner` among the top `uninstalled` resolve sources (18 in one
/// window), which reads like a candidate for the same fix. It is not:
///
/// - `resolve_resume_claim_for_start` has exactly one call site, in `run()`, so
///   this loop runs once per `start`.
/// - The loop iterates distinct `canonical_path` rows and `continue`s on self,
///   so within one invocation each candidate is read **exactly once**. A
///   memoizing pass needs a repeated read of the same document to have anything
///   to hit.
/// - Measured 2026-08-09 over the project ops log: 2027 `source=resume_id_owner`
///   resolves spread across only 5 distinct documents, i.e. ~405 separate
///   invocations each reading those 5 once. The same-second repeats of one file
///   are separate `start` invocations (separate processes — separate
///   thread-locals), not repeats inside one loop.
///
/// The residual cost is real but its fix is a different change: materializing a
/// whole attached document to read two frontmatter fields. Note the obvious
/// shortcut is **wrong** — `state.db`'s `documents.session_id` looks like an
/// index for this lookup, but it is a durable sink (`#lzdurablesink`), and a
/// stale row would either invent an owner (silently losing a conversation
/// resume via the `#resumeclaim` start-fresh path) or miss a real one.
fn resume_id_owner(canonical: &Path, request: &agent_doc_harness::ResumeRequest) -> Option<String> {
    let agent_doc_harness::ResumeRequest::Id(id) = request else {
        return None;
    };
    let id = id.trim();
    // `#resumehookclaim`: frontmatter is a projection, not the complete Codex
    // conversation claim. A live/parked hook binding can still own an older id
    // after both documents' frontmatter has advanced. Check the exact cold-start
    // ledger first so two supervisors cannot launch `codex resume <same-id>` and
    // leave one at Codex's "conversation is open in another app" lock screen.
    if let Ok(Some(owner)) = agent_doc_codex_hook_io::resume_id_owner_for_file(canonical, id) {
        return Some(owner);
    }
    let project_root = agent_doc_project_root_io::project_root_containing(canonical)?;
    let conn = agent_doc_sqlite::state_store::open_state_db(&project_root).ok()?;
    let mut stmt = conn
        .prepare("SELECT canonical_path FROM documents WHERE canonical_path IS NOT NULL")
        .ok()?;
    let me = canonical.to_string_lossy().to_string();
    let paths: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .ok()?
        .filter_map(Result::ok)
        .collect();

    // `#resumeownerfmread`: ask the controller ONCE. Every attached candidate's
    // hub already lives in that process, so it answers the whole question with
    // no IPC per candidate; the loop below used to pay two round trips each (a
    // revision probe, then the text). An `Err` — no controller, or one that
    // cannot answer — falls through to that loop rather than reporting "no
    // owner", because a missed claim adopts someone else's conversation.
    let candidates: Vec<std::path::PathBuf> = paths
        .iter()
        .filter(|other| *other != &me)
        .map(std::path::PathBuf::from)
        .collect();
    if !candidates.is_empty()
        && let Ok(owner) = agent_doc_controller_io::project_controller::resume_id_claimant(
            &project_root,
            id,
            &candidates,
        )
    {
        return owner;
    }

    for other in paths {
        if other == me {
            continue;
        }
        // Prefer realtime content (editor buffer is authoritative for open
        // documents); fall back to disk for closed ones.
        //
        // `#preflightprojpass`: probe the cheap revision FIRST. This loop runs
        // over every document in `state.db`, and materializing each one through
        // the realtime authority costs a full CRDT resolution (~186ms) just to
        // read two frontmatter fields — O(documents) of them for a single
        // resume-claim check. A `Detached` document has no live editor, so disk
        // IS its authority and the expensive path would only fall back to the
        // same bytes. Anything attached still resolves through the authority.
        let other_path = Path::new(&other);
        let detached = resume_claim_candidate_reads_disk(
            agent_doc_crdt_relay_io::current_revision_for_file(other_path).as_ref(),
        );
        let content = if detached {
            std::fs::read_to_string(other_path).ok()
        } else {
            agent_doc_document_realtime_io::try_resolve_current_document_content(
                other_path,
                "resume_id_owner",
            )
            .or_else(|_| std::fs::read_to_string(other_path))
            .ok()
        };
        let Some(content) = content else {
            continue;
        };
        let Ok((other_fm, _)) = frontmatter::parse(&content) else {
            continue;
        };
        let claims_id = other_fm.claims_resume_id(id)
            || other_fm
                .session
                .as_deref()
                .map(str::trim)
                .is_some_and(|session_id| session_id == id);
        if claims_id {
            return Some(other);
        }
    }
    None
}

/// Whether a resume-claim candidate's frontmatter may be read straight from disk.
///
/// `#preflightprojpass`: only a `Detached` document — one no live editor owns —
/// has disk as its authority. Everything else, INCLUDING a failed probe, keeps
/// the realtime path: a document we cannot classify must not be silently
/// downgraded to a possibly-stale disk read, because a missed claim adopts
/// someone else's conversation.
fn resume_claim_candidate_reads_disk(
    revision: Result<&agent_doc_crdt_relay_io::CurrentRevision, &anyhow::Error>,
) -> bool {
    matches!(
        revision,
        Ok(agent_doc_crdt_relay_io::CurrentRevision::Detached)
    )
}

/// Mint the conversation id for this launch, put it on the harness command line,
/// and record it on the document.
///
/// `#resumecapture`: a pane-launched harness never reports its id back the way
/// the `run`/`stream` backends do. Assigning it is deterministic — the earlier
/// design discovered it afterwards by scanning the harness transcript directory,
/// which races when two sessions start close together in one project, and
/// adopting the wrong transcript resumes someone else's conversation.
///
/// Returns the assigned id, if this harness accepts one.
fn assign_and_record_session_id(
    file: &Path,
    harness: &agent_doc_harness::HarnessConfig,
    base_args: &mut Vec<String>,
) -> Option<String> {
    let new_id = uuid::Uuid::new_v4().to_string();
    let assigned = agent_doc_harness::apply_session_id_assignment(harness, base_args, &new_id)?;
    // Record it up front: the document must know its own conversation id even if
    // this process dies before the session produces anything.
    match record_document_resume_id_for_harness(file, &harness.binary, &assigned) {
        Ok(_) => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "start_session_id_assigned id={assigned} harness={}",
                harness.binary
            ),
        ),
        Err(err) => agent_doc_ops_log_io::log_op(
            file,
            &format!("start_session_id_record_failed id={assigned} error={err:#}"),
        ),
    }
    Some(assigned)
}

/// Write `resume.<harness>: <id>` through the realtime authority.
///
/// Not a raw disk write: the document may be open in an editor, and the realtime
/// model is the authority for its current text. Returns whether anything changed.
///
/// `#projpassstart`: the other `start`-side resolve source named as a pass
/// candidate (12 in one window). Also not one — this is a single resolve
/// followed by a single write, so there is no second read for a pass to answer.
/// Wrapping a resolve/write pair in a memoizing pass adds a scope and saves
/// nothing.
/// Record the conversation id under the harness that produced it.
///
/// `#frontmatterintentmisclass`: this harness must come from the running launch
/// or an explicit operator argument, never from the document's `agent:` field.
pub fn record_document_resume_id_for_harness(file: &Path, harness: &str, id: &str) -> Result<bool> {
    let current = agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        "start_resume_id_capture",
    )?;
    record_document_resume_id_from_current(file, harness, id, current)
}

fn record_document_resume_id_from_current(
    file: &Path,
    harness: &str,
    id: &str,
    current: String,
) -> Result<bool> {
    if frontmatter::parse(&current)
        .map(|(fm, _)| fm.has_harness_resume_entry(harness, id))
        .unwrap_or(false)
    {
        return Ok(false);
    }
    let updated = frontmatter::set_resume_id_for_harness(&current, harness, id)?;
    agent_doc_document_realtime_io::atomic_write_if_current_through_authority(
        file,
        &updated,
        &current,
        "start_resume_id_capture",
    )?;
    Ok(true)
}

/// Clear a stale conversation pointer only when the running harness's entry
/// still names the failed id.
///
/// The compare protects a concurrent operator edit: a newer replacement id (or
/// an already-removed pointer) must never be overwritten by late child-exit
/// handling from the failed resume attempt. The harness is explicit because a
/// concurrent or pending `agent:` switch must not redirect this clear into a
/// different harness's history (`#frontmatterintentmisclass`).
fn document_without_matching_resume_id(
    current: &str,
    harness: &str,
    id: &str,
) -> Result<Option<String>> {
    let (mut fm, body) = frontmatter::parse(current)?;
    if fm.resume_for_harness(harness) != Some(id.trim()) {
        return Ok(None);
    }
    fm.clear_resume_for_harness(harness);
    Ok(Some(frontmatter::write_preserving(current, &fm, body)?))
}

/// The stale-resume writeback target plus the replay recovery it folds in, so
/// the applied-recovery warning prints only once the write lands
/// (`#probewarnrestored`).
struct StaleResumeClearTarget {
    content: String,
    replay_recovery: Option<agent_doc_document_realtime_io::ResponseReplayRecoveryCandidate>,
}

fn stale_resume_clear_target(
    file: &Path,
    current: &str,
    harness: &str,
    id: &str,
) -> Result<Option<StaleResumeClearTarget>> {
    let replay_recovery =
        agent_doc_document_realtime_io::prepare_recoverable_response_replay_recovery_for_file(
            file,
            current,
            "start_stale_resume_clear",
        )?;
    let normalized = replay_recovery
        .as_ref()
        .map_or(current, |candidate| candidate.content.as_str());
    Ok(
        document_without_matching_resume_id(normalized, harness, id)?.map(|content| {
            StaleResumeClearTarget {
                content,
                replay_recovery,
            }
        }),
    )
}

fn clear_document_resume_id_if_matches(file: &Path, harness: &str, id: &str) -> Result<bool> {
    let current = agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        "start_stale_resume_clear",
    )?;
    let Some(updated) = stale_resume_clear_target(file, &current, harness, id)? else {
        return Ok(false);
    };
    agent_doc_document_realtime_io::atomic_write_if_current_through_authority(
        file,
        &updated.content,
        &current,
        "start_stale_resume_clear",
    )?;
    if let Some(candidate) = &updated.replay_recovery {
        agent_doc_document_realtime_io::report_applied_response_replay_recovery(file, candidate);
    }
    Ok(true)
}

/// Upper bound on the foreground stale-resume frontmatter writeback before a
/// Codex relaunch.
const STALE_RESUME_CLEAR_BUDGET: Duration = Duration::from_secs(5);

/// `#paneoomrunaway`: start the supervisor's resident-memory ceiling. Growth
/// steps and the ceiling verdict go to the session log, the document's
/// ops.log, and stderr; at the ceiling the supervisor aborts loudly instead of
/// growing until `systemd-oomd` kills the whole pane.
fn spawn_supervisor_memory_guard(
    canonical: &Path,
    pane_id: &str,
    session_log: &mut Option<SessionLog>,
) -> Option<agent_doc_supervisor_process::memory_guard::MemoryGuard> {
    use agent_doc_supervisor_process::memory_guard;
    let Some(policy) = memory_guard::MemoryGuardPolicy::from_env() else {
        log_event(
            session_log,
            &format!(
                "supervisor_memory_guard status=disabled env={}=0",
                memory_guard::SUPERVISOR_RSS_LIMIT_ENV
            ),
        );
        return None;
    };
    log_event(
        session_log,
        &format!(
            "supervisor_memory_guard status=armed limit_mb={} rss_mb={}",
            policy.limit_bytes >> 20,
            memory_guard::current_rss_bytes().unwrap_or(0) >> 20
        ),
    );
    let thread_log = std::sync::Mutex::new(session_log.as_ref().and_then(|f| f.try_clone().ok()));
    let document = canonical.to_path_buf();
    let pane = pane_id.to_string();
    let spawned = memory_guard::spawn_memory_guard(
        policy,
        memory_guard::MEMORY_GUARD_INTERVAL,
        memory_guard::current_rss_bytes,
        move |line| {
            let line = format!("{line} pane={pane}");
            {
                let mut log = thread_log.lock().unwrap_or_else(|p| p.into_inner());
                log_event(&mut log, &line);
            }
            agent_doc_ops_log_io::log_op(&document, &line);
            eprintln!("[agent-doc] {line}");
        },
        |_line| {
            // The line is already in the session log, ops.log and stderr.
            std::process::abort();
        },
    );
    match spawned {
        Ok(guard) => Some(guard),
        Err(err) => {
            log_event(
                session_log,
                &format!("supervisor_memory_guard status=spawn_failed error={err}"),
            );
            None
        }
    }
}

/// Run `job` on a helper thread and wait at most `budget` for its result.
///
/// `None` means the budget elapsed; the job keeps running detached and its late
/// result is discarded. Only for best-effort side effects whose caller already
/// proceeds correctly without them.
fn run_bounded<T: Send + 'static>(
    budget: Duration,
    job: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new()
        .name("bounded-writeback".into())
        .spawn(move || {
            let _ = tx.send(job());
        });
    if spawned.is_err() {
        return None;
    }
    rx.recv_timeout(budget).ok()
}

/// Codex cannot currently be preflighted through a verified transcript layout,
/// so its definitive child error is the authority that a recorded id is stale.
fn codex_reports_missing_resume_id(output: &[u8], attempted_id: &str) -> bool {
    let output = String::from_utf8_lossy(output).to_ascii_lowercase();
    output.contains("no saved session found with id")
        && output.contains(&attempted_id.to_ascii_lowercase())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexResumeRecoveryReason {
    MissingSession,
}

impl CodexResumeRecoveryReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::MissingSession => "missing_session",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestartBackoffOutcome {
    Elapsed,
    StopRequested,
    OperatorInterrupt,
}

fn restart_backoff_input_requests_interrupt(bytes: &[u8]) -> bool {
    bytes.contains(&0x03)
}

/// Wait for a crash-policy backoff without making the raw terminal deaf.
///
/// The child stdin-forwarder is intentionally stopped after child exit. A plain
/// `thread::sleep` here therefore leaves no reader for Ctrl+C, while raw mode
/// prevents the kernel from translating it into SIGINT. Poll stdin in bounded
/// slices so Ctrl+C and controller stop requests can end the supervisor.
fn wait_for_restart_backoff(
    shared: &SupervisorShared,
    route_owned_completion: &AtomicBool,
    total: Duration,
) -> RestartBackoffOutcome {
    let deadline = Instant::now() + total;
    loop {
        if shared.stop_requested.load(Ordering::Relaxed)
            || route_owned_completion.load(Ordering::Relaxed)
        {
            return RestartBackoffOutcome::StopRequested;
        }
        let now = Instant::now();
        if now >= deadline {
            return RestartBackoffOutcome::Elapsed;
        }
        let remaining = deadline.saturating_duration_since(now);
        let slice = std::cmp::min(remaining, Duration::from_millis(100));

        #[cfg(unix)]
        {
            let mut fd = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout_ms = slice.as_millis().min(i32::MAX as u128) as i32;
            let ready = unsafe { libc::poll(&mut fd, 1, timeout_ms) };
            if ready > 0 && fd.revents & libc::POLLIN != 0 {
                let mut bytes = [0u8; 64];
                let read = unsafe {
                    libc::read(
                        libc::STDIN_FILENO,
                        bytes.as_mut_ptr() as *mut libc::c_void,
                        bytes.len(),
                    )
                };
                if read > 0 && restart_backoff_input_requests_interrupt(&bytes[..read as usize]) {
                    return RestartBackoffOutcome::OperatorInterrupt;
                }
            } else if ready > 0 {
                // EOF/HUP can make poll return immediately. Preserve the bounded
                // polling cadence instead of spinning while no input is readable.
                std::thread::sleep(slice);
            }
        }

        #[cfg(not(unix))]
        std::thread::sleep(slice);
    }
}

struct StartRunLaunchLog<'a> {
    session_log: &'a mut Option<SessionLog>,
    route_owned: bool,
}

impl SupervisorLaunchLog for StartRunLaunchLog<'_> {
    fn log_event(&mut self, msg: &str) {
        log_event(self.session_log, msg);
    }

    fn start_console_status(&mut self, message: &str) {
        start_console_status(self.session_log, self.route_owned, message);
    }
}

fn current_text_label(current: &agent_doc_crdt_relay_io::CurrentText) -> &'static str {
    match current {
        agent_doc_crdt_relay_io::CurrentText::Detached => "detached",
        agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica => {
            "editor_attached_model_missing"
        }
        agent_doc_crdt_relay_io::CurrentText::EditorSyncPending => "editor_sync_pending",
        agent_doc_crdt_relay_io::CurrentText::Current { .. } => "current",
    }
}

fn configure_managed_capability_proof_for_spec(
    shared: &Arc<SupervisorShared>,
    spec: &HarnessLaunchSpec,
    fm: &frontmatter::Frontmatter,
    global_config: &agent_doc_config::Config,
    preserved_child_survived: bool,
    preserved_proof_contract: Option<&str>,
    session_log: &mut Option<SessionLog>,
) -> Option<std::thread::JoinHandle<()>> {
    let proof_epoch = shared.next_capability_proof_epoch();
    if !spec.capability_proof_required {
        shared.set_capability_proof_gate(CapabilityProofGate::NotRequired, None);
        return None;
    }

    let proof_contract = agent_doc_agent_io::agent::codex::managed_capability_proof_contract(
        &spec.harness.binary,
        &spec.base_args,
        &spec.resolved_env,
        fm,
        global_config,
        &spec.harness.binary,
    );
    if agent_doc_turn_executor::capability_proof::preserved_proof_decision(
        preserved_child_survived,
        preserved_proof_contract,
        &proof_contract,
    ) == agent_doc_turn_executor::capability_proof::PreservedProofDecision::Reuse
    {
        shared.set_capability_proof_proven(proof_contract);
        let event = agent_doc_agent_io::agent::codex::preserved_managed_capability_proof_event(
            &spec.harness.binary,
            &spec.base_args,
            &spec.resolved_env,
            fm,
            global_config,
            &spec.harness.binary,
        );
        log_event(session_log, &event);
        surface_managed_capability_proof_status(shared, &spec.harness.binary, &event);
        return None;
    }

    shared.set_capability_proof_gate(CapabilityProofGate::Pending, None);
    log_event(
        session_log,
        &format!("{}_capability_proof status=pending", spec.harness.binary),
    );
    Some(spawn_managed_capability_proof_thread(
        shared.clone(),
        ManagedCapabilityProofTask {
            proof_epoch,
            proof_contract,
            harness_binary: spec.harness.binary.clone(),
            args: spec.base_args.clone(),
            env: spec.resolved_env.clone(),
            frontmatter: fm.clone(),
            global_config: global_config.clone(),
            session_log: session_log.as_ref().and_then(|f| f.try_clone().ok()),
        },
    ))
}

pub fn run_with_reap_policy(
    file: &Path,
    force: bool,
    route_owned: bool,
    route_owned_reap_policy: RouteOwnedReapPolicy,
) -> Result<()> {
    run_with_reap_policy_and_resume(file, force, route_owned, route_owned_reap_policy, None)
}

/// [`run_with_reap_policy`] plus an `agent-doc start --resume` request.
///
/// The resume request shapes only the INITIAL launch. A later crash-restart
/// keeps using `RestartBehavior`, which continues whatever conversation the
/// child was actually in — re-applying the original id there would rewind the
/// harness to where it started instead of resuming where it crashed.
pub fn run_with_reap_policy_and_resume(
    file: &Path,
    force: bool,
    route_owned: bool,
    route_owned_reap_policy: RouteOwnedReapPolicy,
    resume: Option<agent_doc_harness::ResumeRequest>,
) -> Result<()> {
    run_with_reap_policy_resume_and_harness(
        file,
        force,
        route_owned,
        route_owned_reap_policy,
        resume,
        None,
        RouteOwnedStartPurpose::Dispatch,
    )
}

/// `#reexecptybridge` (GH #270): the bridge servicing a preserved child's PTY
/// during start admission, tagged with where it started. The CLI entry starts
/// it before anything can wait on `state.db`; this entry point starts one when
/// that did not happen (another caller, or a handoff it could not prove). A
/// bridge for any other master — or any bridge when no live child is being
/// adopted — is stopped here, so it can never compete with this image's I/O.
#[cfg(unix)]
fn reexec_pty_bridge_for_reentry(
    pending_adopt: Option<ReexecState>,
    preserved_child_survived: bool,
) -> Option<(
    agent_doc_supervisor_process::reexec_bridge::ReexecPtyBridge,
    &'static str,
)> {
    use agent_doc_supervisor_process::reexec_bridge::{
        ReexecPtyBridge, ReexecPtyBridgeFds, take_early_reexec_pty_bridge,
    };
    let master_fd = pending_adopt
        .filter(|_| preserved_child_survived)
        .map(|state| state.master_fd);
    if let Some(bridge) = take_early_reexec_pty_bridge(master_fd) {
        return Some((bridge, "cli_entry"));
    }
    let harness = std::env::var(agent_doc_supervisor_process::REEXEC_HARNESS_ENV).ok();
    ReexecPtyBridge::start(
        ReexecPtyBridgeFds {
            master: master_fd?,
            input: libc::STDIN_FILENO,
            output: libc::STDOUT_FILENO,
        },
        harness.as_deref(),
    )
    .ok()
    .map(|bridge| (bridge, "start_entry"))
}

#[cfg(unix)]
fn reexec_pty_bridge_handoff_log(
    origin: &str,
    adopting: bool,
    report: &agent_doc_supervisor_process::reexec_bridge::ReexecPtyBridgeReport,
) -> String {
    format!(
        "supervisor_reexec_pty_bridge_handoff origin={origin} adopting={adopting} serviced_ms={} \
         bytes_to_output={} bytes_to_child={} ctrl_d_dropped={} pending_output={} \
         pending_to_child={} child_output_closed={} input_closed={} output_failed={} \
         (#reexecptybridge)",
        report.serviced.as_millis(),
        report.bytes_to_output,
        report.bytes_to_child,
        report.ctrl_d_dropped,
        report.pending_output.len(),
        report.pending_to_child.len(),
        report.child_output_closed,
        report.input_closed,
        report.output_failed,
    )
}

/// Settle what the bridge still owes the adopted child before this
/// generation's reader/writer threads start: bytes it read but could not
/// write, and the output tail for the terminal-screen model so prompt and
/// readiness detection see the screen the pane already shows.
#[cfg(unix)]
fn apply_reexec_pty_bridge_report<O>(
    report: &agent_doc_supervisor_process::reexec_bridge::ReexecPtyBridgeReport,
    observer: &O,
    harness: &agent_doc_harness::HarnessConfig,
    writer: &Mutex<SharedPtyWriter>,
) where
    O: agent_doc_supervisor_process::io_threads::PtyReaderObserver,
{
    use std::io::Write;
    if !report.pending_output.is_empty() {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout
            .write_all(&report.pending_output)
            .and_then(|()| stdout.flush());
    }
    if !report.pending_to_child.is_empty() {
        let _ = writer.lock().write_all_blocking(&report.pending_to_child);
    }
    if !report.replay.is_empty() {
        observer.on_filtered_pty_output(harness, &report.replay);
    }
}

fn take_operator_restart_agent_env() -> Option<String> {
    let key = agent_doc_supervisor_process::OPERATOR_RESTART_AGENT_ENV;
    let value = std::env::var(key).ok();
    if value.is_some() {
        unsafe { std::env::remove_var(key) };
    }
    value.filter(|agent| !agent.trim().is_empty())
}

/// Pin a cold-started Restart Agent's editor harness. Authority is the
/// document's declared `agent:` with no active-actor fallback, because the
/// process was already started with `--harness` set to the editor binary.
fn install_operator_restart_hold(
    shared: &SupervisorShared,
    file: &Path,
    editor_agent: Option<&str>,
    declared_agent: Option<&str>,
    configured_default_agent: Option<&str>,
) {
    let Some(editor) = editor_agent
        .map(str::trim)
        .filter(|agent| !agent.is_empty())
    else {
        return;
    };
    let authority = agent_doc_supervisor::harness_authority::resolve_harness_authority(
        &agent_doc_supervisor::harness_authority::HarnessAuthorityFacts {
            declared_document_agent: declared_agent.map(str::to_string),
            active_actor_harness: None,
            configured_default_agent: configured_default_agent.map(str::to_string),
        },
    );
    let authority_binary =
        agent_doc_harness::HarnessConfig::from_agent_name(&authority.agent).binary;
    let (launch_binary, hold) =
        agent_doc_supervisor::harness_authority::launch_binary_under_operator_restart(
            Some(editor),
            None,
            &authority_binary,
        );
    let Some(hold) = hold else {
        return;
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "restart_agent_editor_harness file={} editor_agent={} authority_agent={} action=launch_editor_agent #restartagentharness",
            file.display(),
            launch_binary,
            declared_agent.unwrap_or("<unset>"),
        ),
    );
    shared.set_operator_restart_hold(Some(hold));
}

pub fn run_with_reap_policy_resume_and_harness(
    file: &Path,
    force: bool,
    route_owned: bool,
    route_owned_reap_policy: RouteOwnedReapPolicy,
    resume: Option<agent_doc_harness::ResumeRequest>,
    harness_override: Option<String>,
    route_owned_start_purpose: RouteOwnedStartPurpose,
) -> Result<()> {
    // A live child handed across `execve` means this invocation replaces only
    // the supervisor transport. Detect it before start admission so that
    // admission cannot publish a false session start or advance actor generation.
    let mut pending_adopt = ReexecState::from_env();
    let reexec_reentry = pending_adopt.is_some();
    let preserved_child_survived = pending_adopt
        .as_ref()
        .is_some_and(|state| state.child_survived());
    // `#reexecptybridge` (GH #270): keep the preserved child's PTY serviced
    // through start admission, which can wait on `state.db` for whole
    // busy-timeout steps. Declared before any such step; finished at adoption.
    #[cfg(unix)]
    let mut reexec_bridge = reexec_pty_bridge_for_reentry(pending_adopt, preserved_child_survived);
    // `#reexecrenameadopt`: execve necessarily replays the outgoing argv, but
    // the document may have been renamed while its child remained live. Only a
    // genuine preserved-child reentry may consult the durable same-PID lease;
    // ordinary starts keep the requested path and therefore cannot be redirected
    // by a stale/reused PID row. The lease lookup additionally requires one
    // non-closed, existing document in this project.
    let reentry_file = if reexec_reentry && !file.exists() {
        match agent_doc_controller_io::project_controller::authoritative_reentry_document_for_pid(
            file,
            std::process::id(),
        )? {
            Some(authoritative) => {
                agent_doc_ops_log_io::log_op(
                    &authoritative,
                    &format!(
                        "supervisor_reexec_document_adopted stale_startup_path={} authoritative_document={} supervisor_pid={}",
                        file.display(),
                        authoritative.display(),
                        std::process::id(),
                    ),
                );
                authoritative
            }
            None => file.to_path_buf(),
        }
    } else {
        file.to_path_buf()
    };
    // `#perfpanebleed`: an execve hot-reload adopts a child whose TUI is
    // already live on the pane, so fd2 must leave the pane before this image
    // writes anything — not only once start admission reaches the harness-aware
    // redirect. Declared first so it is dropped last.
    let _reexec_stderr_redirect = if preserved_child_survived {
        agent_doc_project_root_io::project_root_containing(&reentry_file)
            .map(|root| {
                agent_doc_supervisor_process_io::SupervisorStderrRedirect::start_for_surviving_child_reexec(
                    &root,
                )
            })
            .unwrap_or_else(agent_doc_supervisor_process_io::SupervisorStderrRedirect::inactive)
    } else {
        agent_doc_supervisor_process_io::SupervisorStderrRedirect::inactive()
    };
    if !preserved_child_survived {
        // `#runfrontendcrashed`: a predecessor killed mid-session leaves the
        // pane raw; normalize before the first status line so it doesn't stair-step.
        crate::normalize_inherited_terminal();
    }
    let agent_doc_start_io::StartRuntime {
        session_id,
        fm,
        global_config,
        canonical,
        project_root,
        mut session_log,
        stderr_redirect,
        harness,
        pane_id,
        supervisor_instance_id,
        registry_publication_retry,
        actor_record,
        post_start_document_model_ensure,
    } = if reexec_reentry {
        prepare_start_runtime_reentry(&reentry_file, force, route_owned)?
    } else {
        if let Some(harness_override) = harness_override.as_deref() {
            agent_doc_start_io::prepare_start_runtime_with_harness_and_purpose(
                file,
                force,
                route_owned,
                route_owned_start_purpose,
                Some(harness_override),
            )?
        } else {
            agent_doc_start_io::prepare_start_runtime_with_harness_and_purpose(
                file,
                force,
                route_owned,
                route_owned_start_purpose,
                None,
            )?
        }
    };
    let _stderr_redirect = stderr_redirect;

    // `#resumeclaim` / `#resumestale`: resolve what this launch will actually
    // resume BEFORE building the launch spec, in three steps that must run in
    // THIS order:
    //   1. Controller projection lookup — bare `--resume` means this document's
    //      newest exact Codex hook binding, with frontmatter only as a durable
    //      cold-recovery seed. It must never fall back to process-global latest
    //      (`#resumenocontinue`).
    //   2. Claim check — on a document whose own id, this DOES nothing to
    //      explicit `--resume <id>` (checking before resolution left the common
    //      default-resume case unprotected: `Latest` never matches the `Id`
    //      pattern the claim check keys on, so it silently did nothing for it).
    //   3. Transcript existence — `claude --resume <id>` hard-exits 1 when the
    //      transcript is gone (pruned, cleared `~/.claude`, moved machine),
    //      verified against the real CLI. Checking first degrades to fresh
    //      silently instead of the start command failing outright.
    let initial_codex_projection = latest_codex_session_projection(&canonical, &harness);
    let resume = resolve_resume_request_from_sources(
        resume.as_ref(),
        fm.resume_for_harness(&harness.binary),
        initial_codex_projection
            .as_ref()
            .map(|state| state.session_id.as_str()),
    );
    let resume = resolve_resume_claim_for_start(&canonical, resume);
    let resume = degrade_resume_if_transcript_missing(
        &canonical,
        &project_root,
        &harness,
        resume,
        &mut session_log,
        route_owned,
    );

    // --- Snapshot integrity validation ---
    // If file was moved (JB plugin respawn after rename), the old path hash
    // won't match — migrate state files or bootstrap a fresh snapshot before
    // the IPC listener starts. Prevents CRDT corruption from stale state.
    match agent_doc_workflow_io::document_init::ensure_initialized(
        &reentry_file,
        agent_doc_document_realtime_io::session_identity::ensure_session_uuid_for_formatted_document,
        agent_doc_commit_io::commit,
        agent_doc_ops_log_io::log_op,
    ) {
        Ok(true) => {
            log_event(&mut session_log, "snapshot_validated action=initialized");
            start_console_status(
                &mut session_log,
                route_owned,
                "[start] snapshot integrity validated (initialized)",
            );
        }
        Ok(false) => {
            log_event(&mut session_log, "snapshot_validated action=already_valid");
        }
        Err(e) => {
            log_event(
                &mut session_log,
                &format!("snapshot_validation_failed error={}", e),
            );
            start_console_status(
                &mut session_log,
                route_owned,
                format!("[start] warning: snapshot validation failed: {e}"),
            );
        }
    }

    // --- Supervisor setup ---

    // Resolve CWD deterministically
    let resolved_cwd = cwd::resolve(None, fm.cwd.as_deref(), &canonical)?;
    log_event(
        &mut session_log,
        &format!(
            "cwd_resolved path={} source={}",
            resolved_cwd.path.display(),
            resolved_cwd.source.as_str()
        ),
    );

    // Consume hot-reexec handoff facts before resolving the child environment.
    // These supervisor-only transport values must never reach the harness child or
    // perturb the exact capability-proof contract.
    let preserved_proof_contract = std::env::var(REEXEC_CAPABILITY_PROOF_CONTRACT_ENV).ok();
    let mut adopted_turn_generation =
        std::env::var(agent_doc_turn_status_io::TURN_STATUS_CHILD_GENERATION_ENV).ok();
    unsafe { std::env::remove_var(agent_doc_turn_status_io::TURN_STATUS_CHILD_GENERATION_ENV) };
    // `#reexecpurposelost`: argv still declares the original start purpose; the
    // outgoing image's sticky dispatch promotion arrives through the environment.
    let declared_route_owned_start_purpose = route_owned_start_purpose;
    let route_owned_start_purpose = reentry_route_owned_start_purpose(
        declared_route_owned_start_purpose,
        preserved_child_survived,
        std::env::var(REEXEC_ROUTE_OWNED_DISPATCH_PROMOTED_ENV)
            .ok()
            .as_deref(),
    );
    unsafe { std::env::remove_var(REEXEC_ROUTE_OWNED_DISPATCH_PROMOTED_ENV) };
    // `#autoclearbaseline`: the outgoing image's queue auto-clear baseline. It
    // is continued only if the preserved child is actually adopted (below), and
    // is consumed here on every start so it never reaches a harness child.
    let carried_auto_clear_env = std::env::var(REEXEC_QUEUE_AUTO_CLEAR_BASELINE_ENV).ok();
    unsafe { std::env::remove_var(REEXEC_QUEUE_AUTO_CLEAR_BASELINE_ENV) };
    let mut carried_auto_clear_baseline = carried_auto_clear_env.as_deref().and_then(|value| {
        let decoded =
            agent_doc_queue::queue_auto_clear::QueueAutoClearGenerationBaseline::decode_reexec_handoff(
                value,
            );
        if decoded.is_none() {
            agent_doc_ops_log_io::log_op(
                &reentry_file,
                &format!(
                    "queue_auto_clear_baseline_not_carried file={} reason=handoff_unreadable bytes={} (#autoclearbaseline)",
                    reentry_file.display(),
                    value.len(),
                ),
            );
        }
        decoded
    });
    // `#restartagentharness`: consume the editor harness before the launch spec
    // snapshots the child environment. The hold is installed once shared state
    // exists, so a crash or the idle watch cannot switch back to the lagging
    // authority. The harness child must not inherit the key.
    let operator_restart_agent = take_operator_restart_agent_env();
    if pending_adopt.is_some() {
        unsafe {
            std::env::remove_var(REEXEC_CHILD_PID_ENV);
            std::env::remove_var(REEXEC_MASTER_FD_ENV);
            std::env::remove_var(REEXEC_REDISPATCH_IF_CHILD_DIED_ENV);
            std::env::remove_var(REEXEC_CAPABILITY_PROOF_CONTRACT_ENV);
            std::env::remove_var(agent_doc_supervisor_process::REEXEC_HARNESS_ENV);
            std::env::remove_var(agent_doc_supervisor_process::REEXEC_SUPERVISOR_PID_ENV);
        }
        log_event(&mut session_log, "supervisor_reexec_reentry detected");
    }

    // `#agentreloadrestart` Phase 1b — assemble the harness launch spec from
    // current frontmatter. Built once here; re-built at the top of a restart
    // iteration to bring up a freshly-resolved harness on an `agent:` change.
    // `harness` was already resolved above for the early recursive-guard / shared
    // state; the spec re-resolves it (identical inputs ⇒ identical harness) and
    // also carries `base_args`/`resolved_env`/`capability_proof_required`.
    let mut initial_launch_fm = fm.clone();
    if initial_launch_fm
        .agent
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
    {
        // Start admission already resolved the active actor. Preserve that
        // authority through launch-spec construction when the live document
        // projection temporarily omits `agent:`.
        initial_launch_fm.agent = Some(harness.binary.clone());
    }
    let initial_launch_spec = {
        let mut launch_log = StartRunLaunchLog {
            session_log: &mut session_log,
            route_owned,
        };
        agent_doc_supervisor_process_io::build_harness_launch_spec_with_resume(
            &initial_launch_fm,
            &global_config,
            &canonical,
            &mut launch_log,
            resume.as_ref(),
        )?
    };
    let mut harness = initial_launch_spec.harness.clone();
    let mut initial_launch_args = initial_launch_spec.base_args.clone();
    let mut base_args = initial_launch_spec.fresh_base_args.clone();
    let mut resolved_env = initial_launch_spec.resolved_env.clone();
    let mut capability_proof_frontmatter = initial_launch_fm;
    let mut active_resume_id = resume.as_ref().and_then(|request| match request {
        agent_doc_harness::ResumeRequest::Id(id) => Some(id.clone()),
        agent_doc_harness::ResumeRequest::Latest => None,
    });

    // `#resumecapture`: mint this launch's conversation id, hand it to the
    // harness, and record it on the document — so the NEXT restart can resume
    // precisely instead of starting fresh. No-op when already resuming.
    if launch_mints_session_id(reexec_reentry)
        && let Some(assigned) =
            assign_and_record_session_id(&canonical, &harness, &mut initial_launch_args)
    {
        base_args = initial_launch_args.clone();
        active_resume_id.get_or_insert(assigned);
    }
    let ledger_resume_id = initial_codex_projection
        .as_ref()
        .map(|state| state.session_id.clone());
    let mut session_lineage = HarnessSessionLineage::new(
        active_resume_id,
        initial_codex_projection.map(|state| state.session_id),
    );
    if let Some(id) = session_lineage.active_id()
        && !fm.has_harness_resume_entry(&harness.binary, id)
        && !reentry_may_record_resume_id(preserved_child_survived, ledger_resume_id.as_deref(), id)
    {
        log_event(
            &mut session_log,
            &format!(
                "start_resume_projection_skipped id={id} reason=reexec_unproven_by_hook_ledger ledger_id={}",
                ledger_resume_id.as_deref().unwrap_or("none")
            ),
        );
    } else if let Some(id) = session_lineage.active_id()
        && !fm.has_harness_resume_entry(&harness.binary, id)
    {
        match record_document_resume_id_for_harness(&canonical, &harness.binary, id) {
            Ok(changed) => log_event(
                &mut session_log,
                &format!(
                    "start_resume_projection id={id} changed={changed} source=controller_lineage"
                ),
            ),
            Err(err) => log_event(
                &mut session_log,
                &format!(
                    "start_resume_projection_failed id={id} error={}",
                    format!("{err:#}").replace('\n', "\\n")
                ),
            ),
        }
    }

    // `#restartjournal`: hydrate the previous process/boot projection before
    // publishing this launch. For Codex, the existing session-lineage launch
    // args perform the actual main-agent resume; the journal makes that edge
    // visible and joins any worker claims/artifact receipts without replaying
    // their effects.
    let restart_now = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
    let restart_owner = format!("supervisor:{}", std::process::id());
    let restart_projection =
        agent_doc_queue_io::restart_journal::reconcile(&canonical, restart_now)?;
    if let Some(status) =
        agent_doc_queue_io::restart_journal::recovery_status_line(&restart_projection)
    {
        eprintln!("[recovery] {status}");
        log_event(
            &mut session_log,
            &format!("restart_recovery {}", status.replace('\n', "\\n")),
        );
    }
    agent_doc_queue_io::restart_journal::record_main_phase(
        &canonical,
        &harness.binary,
        &restart_owner,
        session_lineage.active_id(),
        agent_doc_queue::restart_recovery::MainAgentPhase::Starting,
        restart_now,
    )?;

    // Query initial terminal size
    let initial_size = {
        #[cfg(unix)]
        {
            resize::query_terminal_size(libc::STDIN_FILENO)
                .map(|(rows, cols)| PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap_or(PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
        }
        #[cfg(not(unix))]
        {
            PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            }
        }
    };

    let actor_runtime = SessionActorRuntime {
        project_root: project_root.clone(),
        file: canonical.clone(),
        session_id: session_id.clone(),
        pane_id: pane_id.clone(),
        generation: actor_record.generation,
    };

    // Create shared state for IPC handler
    let launch_binary_identity =
        agent_doc_controller_io::project_controller::current_binary_identity().ok();
    let shared = Arc::new(SupervisorShared::with_actor_runtime(
        resolved_cwd.source.as_str(),
        supervisor_instance_id,
        launch_binary_identity,
        &harness.binary,
        Some(actor_runtime),
        Some(actor_record.state),
        Some(pane_id.clone()),
    ));
    install_operator_restart_hold(
        &shared,
        file,
        operator_restart_agent.as_deref(),
        fm.agent.as_deref(),
        global_config.default_agent.as_deref(),
    );
    if let Some(target) = registry_publication_retry {
        shared.arm_registry_publication_retry(target);
    }
    if route_owned_start_purpose != declared_route_owned_start_purpose {
        shared.mark_route_owned_dispatch_promoted();
        log_event(
            &mut session_log,
            &format!(
                "route_owned_start_purpose_inherited declared={} effective={} reason=reexec_adopted_promoted_child (#reexecpurposelost)",
                declared_route_owned_start_purpose.as_str(),
                route_owned_start_purpose.as_str(),
            ),
        );
    }
    let mut capability_proof_thread = configure_managed_capability_proof_for_spec(
        &shared,
        &initial_launch_spec,
        &capability_proof_frontmatter,
        &global_config,
        preserved_child_survived,
        preserved_proof_contract.as_deref(),
        &mut session_log,
    );

    // `#autoclearorphandrain` debug-build seam: hold a preserved-child reentry
    // in its re-exec window (`InFlight` published, no IPC listener, not yet
    // registered) so the live suite can run the controller orphan drain against
    // a restarting supervisor by handshake.
    if preserved_child_survived {
        hold_preserved_child_reentry_for_test();
    }

    // Start IPC listener
    let mut ipc = supervisor_io::start_supervisor_ipc(&project_root, &session_id, shared.clone())?;
    log_event(
        &mut session_log,
        &format!("ipc_started project_root={}", project_root.display()),
    );
    let supervisor_socket = agent_doc_supervisor_io::ipc::socket_path(&project_root, &session_id)
        .to_string_lossy()
        .to_string();
    agent_doc_controller_io::project_controller::register_supervisor(
        &project_root,
        agent_doc_controller_io::project_controller::SupervisorRegistration {
            file: canonical.clone(),
            session_id: session_id.clone(),
            pane_id: pane_id.clone(),
            generation: actor_record.generation,
            supervisor_pid: std::process::id(),
            supervisor_socket,
            runtime_state: actor_record.state.as_str().to_string(),
        },
    )?;
    log_event(
        &mut session_log,
        &format!(
            "controller_supervisor_registered state={}",
            actor_record.state.as_str()
        ),
    );
    install_intentional_exit_handler(
        &project_root,
        &canonical,
        &session_id,
        &pane_id,
        actor_record.generation,
        &mut session_log,
    );
    let _memory_guard = spawn_supervisor_memory_guard(&canonical, &pane_id, &mut session_log);
    if post_start_document_model_ensure {
        log_event(
            &mut session_log,
            "post_start_document_model_ensure status=started reason=start_admission_disk_metadata_bootstrap",
        );
        start_console_status(
            &mut session_log,
            route_owned,
            "[start] live editor model unavailable during admission; rechecking after supervisor registration",
        );
        match agent_doc_controller_io::project_controller::current_text_via_controller_model_read_for_doc(
            &canonical,
            "start_post_supervisor_registered",
        ) {
            Ok(Some(agent_doc_crdt_relay_io::CurrentText::Current {
                live_editors,
                delivery_converged,
                ..
            })) => {
                log_event(
                    &mut session_log,
                    &format!(
                        "post_start_document_model_ensure status=ready live_editors={} delivery_converged={}",
                        live_editors, delivery_converged
                    ),
                );
            }
            Ok(Some(agent_doc_crdt_relay_io::CurrentText::Detached)) => {
                log_event(
                    &mut session_log,
                    "post_start_document_model_ensure status=detached",
                );
            }
            Ok(Some(
                current @ (agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica
                | agent_doc_crdt_relay_io::CurrentText::EditorSyncPending),
            )) => {
                log_event(
                    &mut session_log,
                    &format!(
                        "post_start_document_model_ensure status=deferred state={} recovery=continue_disk_metadata_bootstrap",
                        current_text_label(&current),
                    ),
                );
            }
            Ok(None) => {
                log_event(
                    &mut session_log,
                    "post_start_document_model_ensure status=deferred state=unavailable recovery=continue_disk_metadata_bootstrap",
                );
            }
            Err(err) => {
                log_event(
                    &mut session_log,
                    &format!(
                        "post_start_document_model_ensure status=deferred state=controller_read_unavailable error={} recovery=continue_disk_metadata_bootstrap",
                        format!("{err:#}").replace('\n', "\\n"),
                    ),
                );
            }
        }
    }

    // Crash policy state machine
    let mut policy = CrashPolicy::new();
    let route_owned_cycle_baseline = if route_owned {
        agent_doc_cycle_state_io::load_with_closeout_projection(file).unwrap_or(None)
    } else {
        None
    };
    let route_owned_completion = Arc::new(AtomicBool::new(false));
    let route_owned_completion_stop = Arc::new(AtomicBool::new(false));
    let route_owned_completion_thread = if route_owned {
        log_event(&mut session_log, "route_owned_start enabled=true");
        Some(spawn_route_owned_completion_thread(
            shared.clone(),
            RouteOwnedCompletionConfig::with_start_purpose(
                canonical.clone(),
                route_owned_cycle_baseline,
                route_owned_reap_policy,
                route_owned_start_purpose,
                harness.clone(),
            ),
            route_owned_completion.clone(),
            route_owned_completion_stop.clone(),
            session_log.as_ref().and_then(|f| f.try_clone().ok()),
            log_event,
        ))
    } else {
        None
    };

    // Put stdin into raw mode so the outer pty's line discipline doesn't
    // mangle input bytes (e.g. ICRNL converting \r→\n). Claude Code sets
    // the inner pty slave to raw mode and expects \r for Enter — without
    // this, the outer pty's cooked mode silently converts \r to \n before
    // we even read it, breaking Enter for Claude Code's TUI.
    let raw_mode = RawMode::enable();

    // --- Supervisor restart loop ---
    // `#ctlrecycle` R3 — if this process was launched by a stale supervisor's
    // self-`execve`, adopt the preserved harness child on the first iteration instead
    // of spawning a new one. Consume the handoff env immediately so a later in-process
    // (continue) restart never re-adopts a now-dead fd.
    let mut first_run = true;
    let mut auto_trigger_next_launch = false;
    // Set only by an explicit `Restart Agent` IPC request. A normal crash or
    // controller recycle must keep the supervisor's already-observed lineage
    // authoritative even if editor/frontmatter projection lags.
    let mut refresh_resume_from_frontmatter = false;
    // Editor harness from this Restart Agent's wire. Taken on the next
    // frontmatter-readable iteration; later crashes consult the hold.
    let mut pending_editor_agent: Option<String> = None;

    // `#midturn-recycle-resume` Phase B — resume according to the handoff mode.
    // Legacy/capture-backed recovery may re-dispatch once when the child died,
    // using the durable checkpoint keyed by `queue_task_id` / `prompt_targets`.
    // An uncaptured live-child transition is adopt-only: the child keeps running
    // without a trigger, and even unexpected child loss cannot authorize replay.
    // A committed/abandoned checkpoint, an already-consumed legacy checkpoint,
    // or a non-recycle boot resumes nothing.
    {
        let is_recycle_boot = pending_adopt.is_some();
        let cycle_checkpoint = agent_doc_cycle_state_io::load_with_closeout_projection(file)
            .ok()
            .flatten();
        let cycle_open = cycle_checkpoint
            .as_ref()
            .map(|state| state.is_open())
            .unwrap_or(false);
        let already_consumed = cycle_checkpoint
            .as_ref()
            .map(|state| state.recycle_resume_consumed)
            .unwrap_or(false);
        let child_survived = pending_adopt
            .map(|state| state.child_survived())
            .unwrap_or(false);
        let resume_action = boot_resume_action(
            is_recycle_boot,
            cycle_open,
            child_survived,
            already_consumed,
            pending_adopt
                .map(|state| state.redispatch_if_child_died)
                .unwrap_or(true),
        );
        match resume_action {
            BootResumeAction::RedispatchInterruptedTurn => {
                // The harness child died across the recycle — the interrupted turn
                // has no surviving owner. Spawn a FRESH child (drop the dead-pid
                // adopt) and re-trigger the same turn on the first iteration. Mark the
                // checkpoint consumed so a second boot reading the same still-open
                // checkpoint cannot re-dispatch the turn again (idempotency).
                let checkpoint = cycle_checkpoint;
                let target = checkpoint
                    .as_ref()
                    .and_then(|s| {
                        s.queue_task_id
                            .as_deref()
                            .or_else(|| s.prompt_targets.first().map(String::as_str))
                    })
                    .unwrap_or("<none>")
                    .to_string();
                let cycle_id = checkpoint
                    .as_ref()
                    .map(|s| s.cycle_id.clone())
                    .unwrap_or_default();
                pending_adopt = None;
                auto_trigger_next_launch = true;
                if let Err(err) = agent_doc_cycle_state_io::mark_recycle_resume_consumed(file) {
                    eprintln!(
                        "[agent-doc] warning: failed to mark #durablerecycle checkpoint consumed for {} ({err:#}) — continuing; the re-dispatch may repeat on a second boot",
                        file.display()
                    );
                }
                log_event(
                    &mut session_log,
                    &format!(
                        "supervisor_recycle_resume_redispatch cycle={cycle_id} target={target} reason=harness_child_died_across_recycle"
                    ),
                );
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "supervisor_recycle_resume_redispatch file={} cycle={cycle_id} target={target} reason=harness_child_died_across_recycle action=spawn_fresh_and_retrigger (#midturn-recycle-resume)",
                        file.display(),
                    ),
                );
            }
            BootResumeAction::AdoptSurvivingChild => {
                // The common Phase-A steady state: the adopted child is still running
                // the interrupted turn. Adopt it as-is (the existing `#ctlrecycle`
                // path below) without re-triggering — re-dispatching would double-run
                // the turn.
                log_event(
                    &mut session_log,
                    "supervisor_recycle_resume_adopt_surviving_child reason=child_alive_owns_resume",
                );
            }
            BootResumeAction::SpawnWithoutRedispatch => {
                // The outgoing image authorized only adoption of the exact
                // in-flight child. If that child disappeared during exec, start
                // a replacement composer but do not inject the document turn:
                // replaying could duplicate arbitrary side effects from the
                // lost child. The open cycle remains durable and diagnosable.
                pending_adopt = None;
                log_event(
                    &mut session_log,
                    "supervisor_recycle_resume_child_lost action=spawn_without_redispatch reason=adopt_only_handoff",
                );
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "supervisor_recycle_resume_child_lost file={} action=spawn_without_redispatch reason=adopt_only_handoff (#midturn-live-child-recycle)",
                        file.display(),
                    ),
                );
            }
            BootResumeAction::None => {}
        }
    }
    let mut restart_count: u32 = 0;
    let mut resize_watcher: Option<resize::ResizeWatcher> = None;
    let mut failed_restart_tracker = FailedRestartTracker::default();
    let mut child_launch_count: u32 = 0;
    // `#claudecrashresumeafterclear`: the kernel identity of the harness child
    // currently (or most recently) hosted, sampled while it lived, and the
    // controller document id its `SessionStart` capture is keyed by.
    let mut hosted_harness_child: Option<HarnessChildIdentity> = None;
    let session_start_document_id = actor_record.document_id.clone();
    let _actor_context = agent_doc_run_context_io::actor_context(canonical.clone());
    let supervisor_exit_reason = loop {
        // An operator Restart Agent re-resolves `resume.<harness>` from current
        // frontmatter below; every other continue restart keeps lineage.
        let operator_restart_refresh = refresh_resume_from_frontmatter;
        if let Some(open_file_descriptors) = agent_doc_fs::open_file_descriptor_count() {
            log_event(
                &mut session_log,
                &format!(
                    "supervisor_resource_pressure open_file_descriptors={open_file_descriptors} \
                     child_launch_count={child_launch_count} restart_count={restart_count}"
                ),
            );
        }
        let mut fresh_harness_switch = false;
        if child_launch_count > 0 {
            if shared.document_unclaimed() {
                log_event(
                    &mut session_log,
                    "document_unclaimed action=do_not_relaunch",
                );
                break "document_unclaimed";
            }
            let restart_reason = if first_run {
                "restart_fresh_spawn"
            } else {
                "restart_continue_spawn"
            };
            // GH #438 review: this publication waits behind an IPC handler's
            // deferred one. If that publication retired this generation (a
            // newer one owns the document), stop here: the spawn below clears
            // `stop_requested`, and the retired generation would host a live
            // harness beside the new owner.
            if !shared.transition_actor_state_owning_generation(
                agent_doc_controller::actor::ActorState::Busy,
                "supervisor",
                restart_reason,
            ) {
                log_event(
                    &mut session_log,
                    &format!(
                        "actor_generation_retired action=skip_relaunch reason={restart_reason}"
                    ),
                );
                break "actor_generation_retired";
            }

            // `#agentreloadrestart` Phase 1b — this iteration is serving a restart.
            // Re-read CURRENT frontmatter and re-resolve the harness launch spec. If
            // the operator changed `agent:` (e.g. claude→opencode) the resolved
            // binary now DIFFERS from the running one: swap in the new spec and force
            // a FRESH spawn (a harness change must never adopt the old child).
            // An unchanged harness still adopts the newly resolved args and
            // environment so model/config edits take effect at this explicit child
            // replacement boundary.
            let restart_fm = agent_doc_document_realtime_io::try_resolve_current_document_content(
                file,
                "start_runtime_restart_frontmatter",
            )
            .ok()
            .and_then(|content| {
                agent_doc_frontmatter_io::session::parse_for_file(&content, file)
                    .ok()
                    .map(|(fm, _)| fm)
            });
            match restart_fm {
                Some(mut restart_fm) => {
                    // `#restartagentharness`: keep the value the authority text
                    // actually declared. `restart_fm.agent` is overwritten below
                    // with the resolved actor, and logging that overwritten value
                    // as `resolved_from=frontmatter:<x>` hid whether the document
                    // named the harness at all.
                    let declared_agent = restart_fm.agent.clone();
                    let authority_harness = shared.resolve_document_harness(
                        restart_fm.agent.as_deref(),
                        global_config.default_agent.as_deref(),
                    );
                    // `#restartagentharness`: a pending editor agent, or a hold
                    // left by one, launches that binary while authority still
                    // names the harness the operator restarted away from.
                    // `declared_agent` stays the authority text for
                    // `resolved_from=frontmatter:`. Take the pending agent only
                    // in this readable branch so an unreadable frontmatter
                    // retries. A crash with no new wire consults the hold.
                    let pending = pending_editor_agent.take();
                    let existing_hold = shared.operator_restart_hold();
                    let (launch_binary, next_hold) = agent_doc_supervisor::harness_authority::launch_binary_under_operator_restart(
                        pending.as_deref(),
                        existing_hold.as_ref(),
                        &authority_harness.binary,
                    );
                    if launch_binary != authority_harness.binary {
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "restart_agent_editor_harness file={} editor_agent={} authority_agent={} action=launch_editor_agent #restartagentharness",
                                file.display(),
                                launch_binary,
                                declared_agent.as_deref().unwrap_or("<unset>"),
                            ),
                        );
                    }
                    shared.set_operator_restart_hold(next_hold);
                    // `HarnessConfig::from_context` treats a missing `agent:` as
                    // the global/built-in default. For a live supervisor that is
                    // not a switch edge: retain the actor selected by the reactive
                    // authority graph and materialize it only for launch-spec
                    // construction.
                    restart_fm.agent = Some(launch_binary);
                    let mut launch_log = StartRunLaunchLog {
                        session_log: &mut session_log,
                        route_owned,
                    };
                    match build_harness_launch_spec(
                        &restart_fm,
                        &global_config,
                        &canonical,
                        &mut launch_log,
                    ) {
                        Ok(restart_spec)
                            if harness_change_forces_fresh_spawn(
                                &harness.binary,
                                &restart_spec.harness.binary,
                            ) =>
                        {
                            fresh_harness_switch = true;
                            let old_harness = harness.binary.clone();
                            let new_harness = restart_spec.harness.binary.clone();
                            harness = restart_spec.harness.clone();
                            // `#actor-harness-switch-writeback`: update the harness
                            // identity in shared state NOW so IPC `state` reports the
                            // switched harness to the authoritative actor record
                            // immediately, instead of leaving it reading the old
                            // harness (and route emitting a stale harness-mismatch
                            // defer) until an unrelated reconcile catches up.
                            shared.set_current_harness(&new_harness);
                            base_args = restart_spec.fresh_base_args.clone();
                            resolved_env = restart_spec.resolved_env.clone();
                            capability_proof_frontmatter = restart_fm.clone();
                            session_lineage.begin_fresh(
                                latest_codex_session_projection(&canonical, &harness)
                                    .map(|state| state.session_id),
                            );
                            // Retire the old harness proof before the restart marker lands in
                            // the session log, so stale proof events cannot satisfy post-restart
                            // route checks.
                            let _ = shared.next_capability_proof_epoch();
                            shared.set_capability_proof_gate(
                                if restart_spec.capability_proof_required {
                                    CapabilityProofGate::Pending
                                } else {
                                    CapabilityProofGate::NotRequired
                                },
                                None,
                            );
                            // A harness change must spawn the NEW harness fresh — never
                            // adopt the OLD harness child preserved across a reexec.
                            pending_adopt = None;
                            agent_doc_ops_log_io::log_op(
                                file,
                                &format!(
                                    "agent_restart_performed file={} old_harness={} new_harness={} action=spawn_fresh_harness",
                                    file.display(),
                                    old_harness,
                                    new_harness
                                ),
                            );
                            log_event(
                                &mut session_log,
                                &format!(
                                    "agent_restart_performed old_harness={} new_harness={} action=spawn_fresh_harness",
                                    old_harness, new_harness
                                ),
                            );
                            if let Some(handle) = capability_proof_thread.take()
                                && handle.is_finished()
                            {
                                let _ = handle.join();
                            }
                            capability_proof_thread = configure_managed_capability_proof_for_spec(
                                &shared,
                                &restart_spec,
                                &capability_proof_frontmatter,
                                &global_config,
                                false,
                                None,
                                &mut session_log,
                            );
                        }
                        // Unchanged harness (the common case): preserve compatible
                        // conversation lineage, but adopt the current launch config.
                        Ok(restart_spec) => {
                            harness = restart_spec.harness.clone();
                            base_args = restart_spec.fresh_base_args.clone();
                            resolved_env = restart_spec.resolved_env.clone();
                            capability_proof_frontmatter = restart_fm.clone();
                            let _ = shared.next_capability_proof_epoch();
                            shared.set_capability_proof_gate(
                                if restart_spec.capability_proof_required {
                                    CapabilityProofGate::Pending
                                } else {
                                    CapabilityProofGate::NotRequired
                                },
                                None,
                            );
                            if let Some(handle) = capability_proof_thread.take()
                                && handle.is_finished()
                            {
                                let _ = handle.join();
                            }
                            capability_proof_thread = configure_managed_capability_proof_for_spec(
                                &shared,
                                &restart_spec,
                                &capability_proof_frontmatter,
                                &global_config,
                                false,
                                None,
                                &mut session_log,
                            );

                            if refresh_resume_from_frontmatter
                                && !first_run
                                && let Some(id) = restart_fm.resume_for_harness(&harness.binary)
                            {
                                let requested_id = id.to_string();
                                let requested = Some(agent_doc_harness::ResumeRequest::Id(
                                    requested_id.clone(),
                                ));
                                let claimed = resolve_resume_claim_for_start(&canonical, requested);
                                let claim_admitted = claimed.is_some();
                                let validated = degrade_resume_if_transcript_missing(
                                    &canonical,
                                    &project_root,
                                    &harness,
                                    claimed,
                                    &mut session_log,
                                    route_owned,
                                );
                                match validated {
                                    Some(agent_doc_harness::ResumeRequest::Id(id)) => {
                                        let changed = session_lineage
                                            .replace_from_operator_restart(id.clone());
                                        log_event(
                                            &mut session_log,
                                            &format!(
                                                "agent_restart_resume_refresh id={id} changed={changed} source=current_frontmatter"
                                            ),
                                        );
                                        agent_doc_ops_log_io::log_op(
                                            file,
                                            &format!(
                                                "agent_restart_resume_refresh file={} id={id} changed={changed} source=current_frontmatter",
                                                file.display()
                                            ),
                                        );
                                    }
                                    None if claim_admitted => {
                                        let cleared =
                                            session_lineage.clear_proven_missing(&requested_id);
                                        first_run = true;
                                        auto_trigger_next_launch = true;
                                        policy.reset();
                                        failed_restart_tracker.reset();
                                        log_event(
                                            &mut session_log,
                                            &format!(
                                                "agent_restart_resume_missing id={requested_id} cleared={cleared} action=spawn_fresh_and_trigger"
                                            ),
                                        );
                                        agent_doc_ops_log_io::log_op(
                                            file,
                                            &format!(
                                                "agent_restart_resume_missing file={} id={requested_id} cleared={cleared} action=spawn_fresh_and_trigger",
                                                file.display(),
                                            ),
                                        );
                                    }
                                    None | Some(agent_doc_harness::ResumeRequest::Latest) => {
                                        log_event(
                                            &mut session_log,
                                            "agent_restart_resume_refresh_rejected reason=claim_conflict note=keeping_running_lineage",
                                        );
                                        agent_doc_ops_log_io::log_op(
                                            file,
                                            &format!(
                                                "agent_restart_resume_refresh_rejected file={} reason=claim_conflict note=keeping_running_lineage",
                                                file.display()
                                            ),
                                        );
                                    }
                                }
                            }
                            agent_doc_ops_log_io::log_op(
                                file,
                                &format!(
                                    "agent_restart_respec_refreshed file={} running_harness={} resolved_harness={} resolved_from={} note=launch_config_adopted",
                                    file.display(),
                                    harness.binary,
                                    restart_spec.harness.binary,
                                    declared_agent
                                        .as_deref()
                                        .map(|agent| format!("frontmatter:{agent}"))
                                        .unwrap_or_else(|| "frontmatter:<unset>".to_string()),
                                ),
                            );
                        }
                        Err(e) => {
                            log_event(
                                &mut session_log,
                                &format!(
                                    "agent_restart_respec_failed error={} note=keeping_running_harness",
                                    e
                                ),
                            );
                            agent_doc_ops_log_io::log_op(
                                file,
                                &format!(
                                    "agent_restart_respec_failed file={} running_harness={} error={} note=keeping_running_harness",
                                    file.display(),
                                    harness.binary,
                                    format!("{e:#}").replace('\n', "\\n"),
                                ),
                            );
                        }
                    }
                }
                None => {
                    log_event(
                        &mut session_log,
                        "agent_restart_respec_skipped reason=frontmatter_unreadable note=keeping_running_harness",
                    );
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "agent_restart_respec_skipped file={} running_harness={} reason=frontmatter_unreadable note=keeping_running_harness",
                            file.display(),
                            harness.binary,
                        ),
                    );
                }
            }
            refresh_resume_from_frontmatter = false;
        }
        // Build args for this iteration from the document's exact conversation
        // lineage. The hook/controller projection is observed once at this child
        // lifecycle edge; there is no polling and no global "latest" selector.
        let launch_plan =
            child_launch_plan(first_run, auto_trigger_next_launch, fresh_harness_switch);
        auto_trigger_next_launch = false;
        let auto_trigger = launch_plan.auto_trigger;
        let mut attempted_exact_resume_id = None;
        let args = if launch_plan.restart_requested {
            // `#claudecrashresumeafterclear`: a `/clear` inside the exited child
            // started a conversation this supervisor's lineage never saw. Adopt
            // the id that child itself reported through `SessionStart`, but only
            // when the hook's recorded provenance names exactly that child and
            // this supervisor still owns the document's current lease. An
            // operator Restart Agent already took current frontmatter above.
            if harness.binary == "claude" && !operator_restart_refresh {
                adopt_exited_claude_child_session_start(
                    &project_root,
                    file,
                    &session_start_document_id,
                    hosted_harness_child,
                    &mut session_lineage,
                    &mut session_log,
                );
            }
            // `#grokresumeafterclear`: Clear Session Context restarts Grok fresh,
            // and an in-process `/clear` (`/new`) also starts a new session id.
            // Adopt the id that child reported when the capture names it. An
            // operator Restart Agent already took current frontmatter above.
            if harness.binary == "grok" && !operator_restart_refresh {
                adopt_exited_grok_child_session_start(
                    &project_root,
                    file,
                    &session_start_document_id,
                    hosted_harness_child,
                    &mut session_lineage,
                    &mut session_log,
                );
            }
            if session_lineage.active_id().is_none()
                && let Some(projected) = latest_codex_session_projection(&canonical, &harness)
                && session_lineage.observe_projected_id(Some(&projected.session_id))
            {
                let id = session_lineage
                    .active_id()
                    .expect("projection just captured");
                match record_document_resume_id_for_harness(&canonical, &harness.binary, id) {
                    Ok(changed) => log_event(
                        &mut session_log,
                        &format!(
                            "restart_resume_projection id={id} changed={changed} source=controller_lineage"
                        ),
                    ),
                    Err(err) => log_event(
                        &mut session_log,
                        &format!(
                            "restart_resume_projection_failed id={id} error={}",
                            format!("{err:#}").replace('\n', "\\n")
                        ),
                    ),
                }
            }

            if let Some(id) = session_lineage.active_id()
                && let Some(restart_args) = harness.exact_resume_args(&base_args, id)?
            {
                attempted_exact_resume_id = Some(id.to_string());
                start_console_status(
                    &mut session_log,
                    route_owned,
                    format!("Restarting {} (exact session {id})...", harness.binary),
                );
                log_event(
                    &mut session_log,
                    &format!(
                        "{}_restart requested_mode=continue effective_mode=exact_resume resume_id={} restart_count={}",
                        harness.binary, id, restart_count
                    ),
                );
                restart_args
            } else {
                start_console_status(
                    &mut session_log,
                    route_owned,
                    format!(
                        "Cannot resume {}: exact document session id is unavailable",
                        harness.binary
                    ),
                );
                log_event(
                    &mut session_log,
                    &format!(
                        "{}_restart requested_mode=continue effective_mode=blocked reason=exact_session_id_unavailable restart_count={}",
                        harness.binary, restart_count
                    ),
                );
                if harness.binary == "codex" {
                    shared.transition_actor_state(
                        agent_doc_controller::actor::ActorState::WaitingInput,
                        "supervisor",
                        "exact_session_id_unavailable",
                    );
                    raw_mode.suspend();
                    eprintln!(
                        "\nCodex restart is blocked because this document has no exact thread id."
                    );
                    match prompt_for_restart_or_quit(
                        &mut session_log,
                        "exact_session_id_unavailable",
                        "Press Enter to explicitly start fresh, or 'q' to exit.",
                        "user_quit_without_exact_session_id",
                        PromptEofPolicy::Quit,
                        PromptRestartMode::Fresh,
                    ) {
                        PromptOutcome::Quit => {
                            break "exact_session_id_unavailable";
                        }
                        PromptOutcome::Restart => {
                            raw_mode.resume();
                            first_run = true;
                            auto_trigger_next_launch = true;
                            restart_count += 1;
                            continue;
                        }
                    }
                }
                base_args.clone()
            }
        } else {
            if restart_count > 0 {
                session_lineage.begin_fresh(
                    latest_codex_session_projection(&canonical, &harness)
                        .map(|state| state.session_id),
                );
            }
            let args = if restart_count == 0 {
                initial_launch_args.clone()
            } else {
                base_args.clone()
            };
            start_console_status(
                &mut session_log,
                route_owned,
                format!("Starting {}...", harness.binary),
            );
            // On an `execve` reentry this line precedes `REEXEC_ADOPTED_CHILD_EVENT`;
            // the session-log classifier then carries the adopted run's facts
            // forward instead of reading a fresh, still-booting run (GH #321).
            log_event(
                &mut session_log,
                &format!(
                    "{}_start mode={} restart_count={}",
                    harness.binary,
                    if restart_count == 0 {
                        if session_lineage.active_id().is_some() {
                            "exact_resume"
                        } else {
                            "fresh"
                        }
                    } else {
                        "fresh_restart"
                    },
                    restart_count
                ),
            );
            args
        };

        let adopting_preserved_child = pending_adopt
            .as_ref()
            .is_some_and(|state| state.child_survived());
        if !adopting_preserved_child {
            clear_matching_turn_status_projection(
                &canonical,
                &shared,
                "supervisor_child_spawn",
                &mut session_log,
            );
            clear_turn_status_title_for_owned_pane(&canonical, &shared);
        }

        // `#autoclearbaseline`: record the queue auto-clear baseline before the
        // child exists, so an item dispatched to this generation (Run Agent
        // Doc, an operator prompt) cannot complete before it is taken.
        // On a preserved-child reentry the adopted child is the same context, so
        // the outgoing image's baseline continues instead.
        let (generation_auto_clear_baseline, auto_clear_baseline_source) =
            idle_watch::queue_auto_clear_generation_start(
                file,
                carried_auto_clear_baseline.take(),
                adopting_preserved_child,
            );
        if auto_clear_baseline_source
            != idle_watch::QueueAutoClearGenerationBaselineSource::Recorded
        {
            let event = format!(
                "queue_auto_clear_generation_baseline file={} source={} refined={} committed_cycle={} head_sha256={} (#autoclearbaseline)",
                file.display(),
                auto_clear_baseline_source.as_str(),
                generation_auto_clear_baseline.refined,
                generation_auto_clear_baseline
                    .baseline
                    .committed_cycle_id
                    .as_deref()
                    .unwrap_or("<none>"),
                generation_auto_clear_baseline
                    .baseline
                    .head
                    .as_deref()
                    .map(agent_doc_hash::content_hash)
                    .unwrap_or_else(|| "<none>".to_string()),
            );
            log_event(&mut session_log, &event);
            agent_doc_ops_log_io::log_op(file, &event);
        }

        // Hook state belongs to the admitted document even if the harness
        // works in another directory. Set this on every actual child launch,
        // after resolving its inherited and frontmatter environment.
        let mut child_env = resolved_env.clone();
        child_env.insert(
            agent_doc_turn_status_io::TURN_STATUS_ROOT_ENV.into(),
            project_root.to_string_lossy().into_owned(),
        );
        let child_turn_generation = if adopting_preserved_child {
            adopted_turn_generation.take()
        } else {
            Some(format!(
                "{}:{}",
                shared.supervisor_instance_id,
                child_launch_count + 1
            ))
        };
        if let Some(generation) = child_turn_generation.as_ref() {
            child_env.insert(
                agent_doc_turn_status_io::TURN_STATUS_CHILD_GENERATION_ENV.into(),
                generation.clone(),
            );
        }
        *shared.child_turn_generation.lock() = child_turn_generation.clone();
        let cfg = PtySpawnConfig {
            program: harness.binary.clone(),
            args,
            cwd: resolved_cwd.path.clone(),
            env: child_env,
            size: initial_size,
        };
        child_launch_count += 1;
        // `#reexecptybridge`: the bridge must stop before this generation's
        // reader/writer threads exist, on every path (adopt or fresh spawn), so
        // two pumps never compete for the pane's bytes. Only an adoption of the
        // bridged child applies what the bridge still owes it.
        #[cfg(unix)]
        let reexec_bridge_report = reexec_bridge.take().and_then(|(bridge, origin)| {
            let report = bridge.finish();
            log_event(
                &mut session_log,
                &reexec_pty_bridge_handoff_log(origin, pending_adopt.is_some(), &report),
            );
            pending_adopt.is_some().then_some(report)
        });
        let mut session = if let Some(state) = pending_adopt.take() {
            // `#ctlrecycle` R3 re-entry: adopt the harness child preserved across the
            // supervisor's self-`execve` rather than spawning a fresh one. `first_run`
            // is still true here, so `auto_trigger` is false — the adopted child is
            // mid-session and must not be re-triggered.
            #[cfg(unix)]
            {
                log_event(
                    &mut session_log,
                    &format!(
                        "{} pid={} master_fd={}",
                        agent_doc_supervisor::startup_miss::REEXEC_ADOPTED_CHILD_EVENT,
                        state.child_pid,
                        state.master_fd
                    ),
                );
                let adopted = agent_doc_supervisor_process::pty::PtySession::adopt(
                    state.master_fd,
                    state.child_pid,
                )
                .with_context(|| "failed to adopt harness child across supervisor reexec")?;
                // Cold adoption is the completion receipt for an older host
                // whose count-based clear could not cross the retained epoch
                // fence. Settle only the observed request, after successful
                // adoption and proof that this image is current.
                if !shared.refresh_binary_stale() {
                    agent_doc_supervisor_io::recycle_request::clear_recycle_request(
                        &canonical.to_string_lossy(),
                    );
                }
                adopted
            }

            #[cfg(not(unix))]
            {
                let _ = state;
                log_event(
                    &mut session_log,
                    "supervisor_reexec_adopt_skipped reason=unsupported_platform",
                );
                agent_doc_supervisor_process::pty::PtySession::spawn(cfg)
                    .with_context(|| format!("failed to spawn {}", harness.binary))?
            }
        } else {
            agent_doc_supervisor_process::pty::PtySession::spawn(cfg)
                .with_context(|| format!("failed to spawn {}", harness.binary))?
        };

        // A successful spawn/adoption is the durable phase edge. Fence it by
        // this supervisor owner so an outgoing process cannot overwrite a
        // replacement process that already published its own checkpoint.
        let _ = agent_doc_queue_io::restart_journal::record_main_phase_if_owner(
            &canonical,
            &harness.binary,
            &restart_owner,
            session_lineage.active_id(),
            agent_doc_queue::restart_recovery::MainAgentPhase::Running,
            agent_doc_queue_io::queue_claim::claim_clock_now_secs(),
        )?;

        // The selected child is now the actual transport authority. Persist that
        // fact after every successful spawn/adoption, including the initial child:
        // documents without an explicit `agent:` otherwise leave the actor record
        // at the launch-time `default` guess and route the live Claude/Codex/OpenCode
        // pane with the wrong protocol (`#actorharnessinitialwriteback`).
        shared.set_current_harness(&harness.binary);
        // GH #380: record when the bare harness name was missing from the
        // child PATH and was spawned from a well-known install directory.
        if let Some(resolved) = session.spawn_program().filter(|resolved| {
            resolved.source
                == agent_doc_supervisor_process::spawn_program::SpawnProgramSource::InstallDirFallback
        }) {
            log_event(
                &mut session_log,
                &format!(
                    "harness_program_resolved harness={} source={} program={} path_dir_appended={}",
                    harness.binary,
                    resolved.source.as_str(),
                    resolved.program,
                    resolved
                        .path_dir_appended
                        .as_deref()
                        .map(|dir| dir.display().to_string())
                        .unwrap_or_else(|| "<none>".to_string()),
                ),
            );
        }

        // Extract writer and reader for shared I/O
        #[cfg(unix)]
        let pty_write_fd = session.dup_write_fd()?;
        let pty_writer = session.take_writer()?;
        let pty_reader = session.clone_reader()?;
        #[cfg(unix)]
        let pty_read_poll_fd = session.dup_read_poll_fd()?;
        #[cfg(unix)]
        let writer_arc = Arc::new(Mutex::new(SharedPtyWriter::with_raw_fd_and_handoff(
            pty_writer,
            pty_write_fd,
            shared.io_handoff.clone(),
        )));
        #[cfg(not(unix))]
        let writer_arc = Arc::new(Mutex::new(SharedPtyWriter::new(pty_writer)));

        // Update shared state
        *shared.inject_writer.lock() = Some(writer_arc.clone());
        shared
            .child_pid
            .store(session.process_id().unwrap_or(0), Ordering::Relaxed);
        // `#ctlrecycle` R3 — publish a dedicated dup of the live master fd so the
        // idle-watch thread can hand it to a self-`execve`. Close the previous
        // generation's dup so restarts do not leak fds.
        #[cfg(unix)]
        {
            let master_dup = session.dup_write_fd().unwrap_or(-1);
            let prev = shared.master_fd.swap(master_dup, Ordering::Relaxed);
            if prev >= 0 {
                unsafe { libc::close(prev) };
            }
        }
        shared.running.store(true, Ordering::Relaxed);
        shared.restart_count.store(restart_count, Ordering::Relaxed);
        shared.restart_requested.store(false, Ordering::Relaxed);
        shared
            .restart_deferred_until_boundary
            .store(false, Ordering::Relaxed);
        shared.restart_reexec.store(false, Ordering::Relaxed);
        shared.stop_requested.store(false, Ordering::Relaxed);
        shared.stop_agent_requested.store(false, Ordering::Relaxed);
        shared.ctrl_d_forwarded.store(false, Ordering::Relaxed);
        shared.ctrl_c_forwarded.store(false, Ordering::Relaxed);
        shared
            .auto_trigger_outcome
            .store(AutoTriggerOutcome::NotNeeded as u8, Ordering::Relaxed);
        shared.prompt_visible_once.store(false, Ordering::Relaxed);
        // `#stale-ctrl-d-arm` — arm stale-Ctrl+D suppression for this fresh child until
        // it prints its first prompt (`prompt_visible_once` was just reset above). A
        // Ctrl+D buffered in the inherited stdin fd across an `execve` recycle would
        // otherwise reach the freshly-adopted child as EOF and drop the interrupted turn
        // to the restart-or-quit prompt. Self-disarms once the prompt is seen, so an
        // intentional operator Ctrl+D at a live prompt still reaches the child.
        let suppress_stale_ctrl_d_until_prompt = launch_plan.arm_stale_ctrl_d_suppression;
        shared
            .suppress_stale_ctrl_d_until_prompt
            .store(suppress_stale_ctrl_d_until_prompt, Ordering::Relaxed);
        shared.output.clear_recent_output();
        reset_terminal_screen(&shared, initial_size);

        // Spawn I/O forwarding threads
        let process_io_observer = Arc::new(
            agent_doc_supervisor_process_io::SupervisorProcessIoObserver::new(shared.clone()),
        );
        #[cfg(unix)]
        if let Some(report) = reexec_bridge_report.as_ref() {
            apply_reexec_pty_bridge_report(
                report,
                process_io_observer.as_ref(),
                &harness,
                &writer_arc,
            );
        }
        let reader_thread = spawn_reader_thread(
            process_io_observer.clone(),
            harness.clone(),
            pty_reader,
            #[cfg(unix)]
            Some(pty_read_poll_fd),
            shared.io_handoff.clone(),
        );
        let writer_stop = StopSignal::new().context("failed to create writer stop signal")?;
        let writer_stop_flag = Arc::new(AtomicBool::new(false));
        let ctrl_c_flag = Arc::new(AtomicBool::new(false));
        let ctrl_d_flag = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let writer_thread = spawn_writer_thread(
            process_io_observer.clone(),
            harness.clone(),
            writer_arc.clone(),
            writer_stop.read_fd(),
            writer_stop_flag.clone(),
            Some(ctrl_c_flag.clone()),
            Some(ctrl_d_flag.clone()),
        );
        #[cfg(not(unix))]
        let writer_thread = spawn_writer_thread(
            process_io_observer.clone(),
            harness.clone(),
            writer_arc.clone(),
            (),
            writer_stop_flag.clone(),
            Some(ctrl_c_flag.clone()),
            Some(ctrl_d_flag.clone()),
        );

        // Start resize watcher (stop previous one first)
        if let Some(mut rw) = resize_watcher.take() {
            rw.stop();
        }
        let resize_handle = session.resize_handle()?;
        let resize_shared = shared.clone();
        // `#paneoomrunaway`: the child PTY gets the real size FIRST. The
        // detection screen model sits behind a lock the reader thread also
        // takes; when its resize could not finish, the PTY resize queued
        // behind it never ran and the harness kept drawing at the stale width.
        resize_watcher = resize::ResizeWatcher::spawn(move |size| {
            if let Err(e) = resize_handle.resize(size) {
                eprintln!("[supervisor::resize] resize error: {e}");
            }
            resize_shared.output.resize_terminal_screen(size);
        })
        .ok();

        // For restarts, poll for agent prompt then re-send trigger command
        let mut auto_trigger_thread: Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)> = None;
        if auto_trigger {
            shared
                .auto_trigger_outcome
                .store(AutoTriggerOutcome::Pending as u8, Ordering::Relaxed);
            let trigger_stop = Arc::new(AtomicBool::new(false));
            let trigger_log = session_log.as_ref().and_then(|f| f.try_clone().ok());
            let handle = spawn_auto_trigger_thread(
                shared.clone(),
                trigger_stop.clone(),
                file.to_string_lossy().to_string(),
                harness.clone(),
                trigger_log,
            );
            auto_trigger_thread = Some((trigger_stop, handle));
        }

        // Idle-queue watch (#jb-run-agent-doc-busy-queue-dispatch-deadlock):
        // a long-lived sibling of the one-shot auto-trigger that drains a live
        // go-mode `agent:queue` head on each busy→idle transition, so the queued
        // prompt is never stranded waiting for a harness-delegated drain that
        // never comes.
        let idle_watch_stop = Arc::new(AtomicBool::new(false));
        let idle_watch_thread = {
            let watch_log = session_log.as_ref().and_then(|f| f.try_clone().ok());
            idle_watch::spawn_idle_queue_watch_thread(
                shared.clone(),
                idle_watch_stop.clone(),
                file.to_string_lossy().to_string(),
                harness.clone(),
                watch_log,
                generation_auto_clear_baseline,
            )
        };

        // Block until child exits.
        //
        // 08b end state: hand the child to the in-process supervisor adapter
        // (`PtySession::take_child`) and drive its tick loop for non-blocking exit
        // reaping + heartbeat + crash policy. `start.rs` keeps the
        // reader/writer/resize/auto-trigger/idle-watch plumbing (set up above) and
        // the Unix-socket IPC boundary; only *who reaps the child* lives in the
        // adapter. The outer restart loop still owns respawn (it rebuilds the I/O
        // plumbing per generation), so the adapter's factory refuses an in-adapter
        // respawn. The old out-of-process `session.wait()` host path was removed
        // at the removal rung.
        let status = {
            let child_pid = session.process_id();
            hosted_harness_child = child_pid.and_then(|pid| {
                agent_doc_turn_status_io::process_start_ticks(pid)
                    .map(|start_ticks| HarnessChildIdentity { pid, start_ticks })
            });
            let pty_child = PtySupervisedChild::monitor(
                session
                    .take_child()
                    .context("take child for in-process supervisor hosting")?,
                child_pid,
            );
            let mut sup = InProcessSupervisor::adopt(Box::new(pty_child));
            log_event(
                &mut session_log,
                &format!(
                    "supervisor_host_inprocess_attach pane={} harness={} pid={} generation={}",
                    pane_id,
                    harness.binary,
                    child_pid.unwrap_or(0),
                    sup.generation()
                ),
            );
            let poll = Duration::from_millis(40);
            // Honor an external stop/restart/route-complete request by killing the
            // child once, so the next tick observes its exit (the out-of-process
            // host path is killed via the IPC handler's `libc::kill` by PID).
            let mut kill_requested = false;
            let exit_code = loop {
                // The request is the release/acquire publication edge for its
                // deferral latch. Read it first, then inspect the latch.
                let restart_requested = shared.restart_requested.load(Ordering::Acquire);
                let restart_deferred = restart_requested
                    && shared
                        .restart_deferred_until_boundary
                        .load(Ordering::Relaxed);
                let deferred_restart_ready = !restart_deferred
                    || deferred_restart_ready_to_replace_child(
                        true,
                        shared.agent_doc_cycle_open(),
                        shared.actor_ready(),
                    );
                // `#supkill-bg` — a stale restart routed to the idle-watch in-place
                // reexec (`restart_reexec`) must NOT have its child killed here: the
                // reexec preserves the live child across `execve`, so the host loop
                // defers to the idle watch and only kills for stop / fresh-binary
                // restart / route-complete.
                if !kill_requested
                    && (shared.stop_requested.load(Ordering::Relaxed)
                        || shared.stop_agent_requested.load(Ordering::Relaxed)
                        || (restart_requested
                            && !shared.restart_reexec.load(Ordering::Relaxed)
                            && deferred_restart_ready)
                        || route_owned_completion.load(Ordering::Relaxed))
                {
                    kill_requested = true;
                    shared.kill_child();
                }
                // `#reexecdeadchild`: reap under the gate and unpublish the PID
                // before releasing it, so the idle watch's in-place reexec can
                // never hand an already-reaped child to the replacement image
                // (the window between this exit and the idle-watch join below).
                let outcome = {
                    let _reap_gate = shared.child_reap_gate.lock();
                    let outcome = sup.tick();
                    if !matches!(outcome, TickOutcome::Running) {
                        shared.child_pid.store(0, Ordering::Relaxed);
                    }
                    outcome
                };
                match outcome {
                    TickOutcome::Running => std::thread::sleep(poll),
                    TickOutcome::PromptOperator { exit_code }
                    | TickOutcome::Halted { exit_code }
                    | TickOutcome::RestartFailed { exit_code, .. }
                    | TickOutcome::Restarted { exit_code, .. } => break exit_code,
                    TickOutcome::Stopped => break 0,
                }
            };
            log_event(
                &mut session_log,
                &format!(
                    "supervisor_host_inprocess_exit pane={} harness={} exit_code={} heartbeat={}",
                    pane_id,
                    harness.binary,
                    exit_code,
                    sup.heartbeat()
                ),
            );
            portable_pty::ExitStatus::with_exit_code(exit_code as u32)
        };
        first_run = false;

        if let Some((stop, _)) = auto_trigger_thread.as_ref() {
            stop.store(true, Ordering::Relaxed);
        }
        idle_watch_stop.store(true, Ordering::Relaxed);
        writer_stop_flag.store(true, Ordering::Relaxed);

        // Stop the stdin→pty writer thread so stdin is free for the restart
        // prompt (or for the next iteration's fresh writer thread).
        writer_stop.signal();
        let _ = writer_thread.join();
        if let Some((_, handle)) = auto_trigger_thread.take() {
            let _ = handle.join();
        }
        let _ = idle_watch_thread.join();
        if ctrl_d_flag.load(Ordering::Relaxed) {
            shared.ctrl_d_forwarded.store(true, Ordering::Relaxed);
        }
        if ctrl_c_flag.load(Ordering::Relaxed) {
            shared.ctrl_c_forwarded.store(true, Ordering::Relaxed);
        }

        // Clean up shared state (must happen before dropping session so the
        // inject_writer Arc is released before the pty master closes).
        shared.running.store(false, Ordering::Relaxed);
        *shared.inject_writer.lock() = None;
        shared.child_pid.store(0, Ordering::Relaxed);

        // Drop the session to close the pty master. The reader thread holds a
        // cloned reader fd — closing the master causes its read() to return
        // EOF so the thread can exit cleanly.
        drop(session);
        let _ = reader_thread.join();

        let missing_resume_id = session_lineage
            .active_id()
            .filter(|id| {
                harness.binary == "codex"
                    && shared
                        .output
                        .with_recent_output(|output| codex_reports_missing_resume_id(output, id))
            })
            .map(str::to_string);
        let codex_resume_recovery =
            missing_resume_id.map(|id| (id, CodexResumeRecoveryReason::MissingSession));

        // Flush any stale stdin bytes that the writer thread consumed from the
        // kernel but couldn't forward (e.g., user pressed Enter during the
        // tiny race window between session.wait() and writer_stop.signal()).
        #[cfg(unix)]
        unsafe {
            libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
        }

        // Post-child-exit flag dispatch. The priority order (route-owned →
        // stop → stop-agent → restart → normal classification) is modeled by the
        // pure `post_child_exit_action` so the "Stop Agent" keepalive contract is
        // unit-testable without a live PTY.
        match post_child_exit_action(
            route_owned_completion.load(Ordering::Relaxed),
            shared.stop_requested.load(Ordering::Relaxed),
            shared.stop_agent_requested.load(Ordering::Relaxed),
            shared.restart_requested.load(Ordering::Relaxed),
        ) {
            PostChildExitAction::RouteOwnedComplete => {
                log_event(&mut session_log, "route_owned_cycle_complete_stop");
                break "route_owned_cycle_complete";
            }
            PostChildExitAction::ExitSupervisor => {
                log_event(&mut session_log, "ipc_stop");
                break "ipc_stop";
            }
            PostChildExitAction::StopAgentKeepalive => {
                // "Stop Agent": the harness child was killed, but the supervisor must
                // STAY alive at the restart-or-quit keepalive prompt — never exit
                // (unlike `stop_requested`) and never auto-restart (unlike
                // `restart_requested` or the normal clean-exit classification, which
                // would auto-restart codex/opencode whose `clean_exit_behavior` is
                // RestartContinue). The operator presses Enter to restart manually.
                //
                // Clear the flag so a later natural child exit re-enters normal handling.
                shared.stop_agent_requested.store(false, Ordering::Relaxed);
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "stop_agent_performed file={} action=kill_child_keep_supervisor",
                        file.display()
                    ),
                );
                log_event(
                    &mut session_log,
                    &format!("ipc_stop_agent restart_count={}", restart_count),
                );
                // GH #438 review: the Stop Agent request's deferred publication
                // lands before this one. A generation it retired must not offer
                // the operator a relaunch.
                if !shared.transition_actor_state_owning_generation(
                    agent_doc_controller::actor::ActorState::WaitingInput,
                    "supervisor",
                    "stop_agent_prompt",
                ) {
                    log_event(
                        &mut session_log,
                        "actor_generation_retired action=skip_stop_agent_prompt",
                    );
                    break "actor_generation_retired";
                }
                raw_mode.suspend();
                eprintln!("\nAgent stopped. Supervisor is still running.");
                match prompt_for_restart_or_quit(
                    &mut session_log,
                    "stop_agent",
                    "Press Enter to restart the agent, or 'q' to exit.",
                    "user_quit_after_stop_agent",
                    PromptEofPolicy::Quit,
                    PromptRestartMode::Continue,
                ) {
                    PromptOutcome::Quit => {
                        break "user_quit_after_stop_agent";
                    }
                    PromptOutcome::Restart => {
                        raw_mode.resume();
                        // "Stop Agent" terminates the child, not its document-bound
                        // conversation. Replacement must use the exact lineage.
                        first_run = false;
                        auto_trigger_next_launch = auto_trigger;
                        restart_count += 1;
                        continue;
                    }
                }
            }
            PostChildExitAction::AutoRestart => {
                let encoded_mode = shared.restart_mode.lock().clone();
                let intent = agent_doc_supervisor_io::ipc::RestartIntent::decode(encoded_mode);
                // A crash re-reads this mode. Leaving `@grok` on it would
                // re-pin the editor harness after authority had moved on.
                if intent.editor_agent.is_some() {
                    let mut stripped = intent.clone();
                    stripped.editor_agent = None;
                    *shared.restart_mode.lock() = stripped.encode();
                }
                let agent_doc_supervisor_io::ipc::RestartIntent {
                    mode,
                    restart_agent,
                    operator_clear,
                    editor_agent,
                } = intent;
                pending_editor_agent = editor_agent;
                first_run = mode == "fresh";
                refresh_resume_from_frontmatter = restart_agent && !first_run;
                if first_run {
                    session_lineage.begin_fresh(
                        latest_codex_session_projection(&canonical, &harness)
                            .map(|state| state.session_id),
                    );
                }
                // `#idlecleartriggerinject`: an operator Clear at an idle prompt
                // re-triggers the document only when pending work exists; every
                // other restart request keeps the historical re-trigger.
                // `#clearsessioncontext`: an open cycle whose response is
                // durably captured is supervisor-owned closeout, not pending
                // harness work, so it does not re-trigger either.
                let trigger = agent_doc_supervisor::run_loop::requested_restart_trigger(
                    operator_clear,
                    if operator_clear {
                        operator_clear_pending_work(&shared, file)
                    } else {
                        agent_doc_supervisor::run_loop::OperatorClearPendingWork::default()
                    },
                );
                auto_trigger_next_launch = trigger.auto_trigger();
                if operator_clear {
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "operator_clear_restart_trigger file={} auto_trigger={} reason={} (#idlecleartriggerinject)",
                            file.display(),
                            trigger.auto_trigger(),
                            trigger.as_str(),
                        ),
                    );
                }
                restart_count += 1;
                log_event(
                    &mut session_log,
                    &format!(
                        "ipc_restart mode={} restart_count={} operator_clear={} auto_trigger={} trigger_reason={}",
                        mode,
                        restart_count,
                        operator_clear,
                        trigger.auto_trigger(),
                        trigger.as_str()
                    ),
                );
                continue;
            }
            PostChildExitAction::NormalExitClassification => {}
        }

        if let Some((stale_id, recovery_reason)) = codex_resume_recovery {
            // the frontmatter writeback goes through the
            // document's serialized write queue, which can stall behind a
            // concurrent compaction projection. Observed on tasks/tools.md
            // (2026-10-12): the write never returned, so the supervisor sat on
            // Codex's "No saved session found" screen forever. The relaunch
            // below forces resume off regardless, so bound the wait and let a
            // late writeback finish in the background.
            let clear_result = {
                let canonical = canonical.clone();
                let harness_binary = harness.binary.clone();
                let stale_id = stale_id.clone();
                run_bounded(STALE_RESUME_CLEAR_BUDGET, move || {
                    clear_document_resume_id_if_matches(&canonical, &harness_binary, &stale_id)
                })
            };
            let cleared = match clear_result {
                None => {
                    log_event(
                        &mut session_log,
                        &format!(
                            "codex_stale_resume_clear_deferred id={stale_id} reason=writeback_budget_exceeded budget_ms={} action=relaunch_fresh",
                            STALE_RESUME_CLEAR_BUDGET.as_millis()
                        ),
                    );
                    false
                }
                Some(Ok(cleared)) => cleared,
                Some(Err(err)) => {
                    eprintln!(
                        "[start] warning: failed to clear stale Codex resume id {stale_id} from {}: {err:#}",
                        canonical.display()
                    );
                    log_event(
                        &mut session_log,
                        &format!(
                            "codex_stale_resume_clear_failed id={stale_id} error={}",
                            format!("{err:#}").replace('\n', "\\n")
                        ),
                    );
                    false
                }
            };
            if let Err(err) =
                agent_doc_codex_hook_io::clear_session_state_for_file(&canonical, &stale_id)
            {
                log_event(
                    &mut session_log,
                    &format!(
                        "codex_stale_controller_lineage_clear_failed id={stale_id} error={}",
                        format!("{err:#}").replace('\n', "\\n")
                    ),
                );
            }

            // Rebuild from the admitted frontmatter with resume forced off. The
            // writeback above is best-effort because a live editor may race it;
            // the next launch must still never reuse the proven-bad id.
            let mut fresh_fm = capability_proof_frontmatter.clone();
            fresh_fm.clear_resume_for_harness(&harness.binary);
            let mut launch_log = StartRunLaunchLog {
                session_log: &mut session_log,
                route_owned,
            };
            let fresh_spec =
                build_harness_launch_spec(&fresh_fm, &global_config, &canonical, &mut launch_log)?;
            base_args = fresh_spec.fresh_base_args;
            resolved_env = fresh_spec.resolved_env;
            capability_proof_frontmatter = fresh_fm;
            session_lineage.clear_proven_missing(&stale_id);
            session_lineage.begin_fresh(None);
            policy.reset();
            failed_restart_tracker.reset();
            first_run = true;
            // A resumed conversation already owns its document context. A new
            // Codex conversation does not, so submit the document trigger once
            // the fresh prompt becomes dispatch-ready.
            auto_trigger_next_launch = true;
            restart_count += 1;
            let recovery_message = format!(
                "[start] Codex session {stale_id} does not exist; cleared={} and starting a fresh document-bound session",
                cleared
            );
            start_console_status(&mut session_log, route_owned, recovery_message);
            log_event(
                &mut session_log,
                &format!(
                    "codex_stale_resume_recovered id={stale_id} reason={} cleared={} action=spawn_fresh_and_trigger restart_count={restart_count}",
                    recovery_reason.as_str(),
                    cleared
                ),
            );
            continue;
        }

        // Normal exit classification via CrashPolicy
        let code = status.exit_code() as i32;
        let exit_provenance = exit_provenance_fields(&status);
        log_event(
            &mut session_log,
            &format!(
                "{}_exit code={} restart_count={} {}",
                harness.binary, code, restart_count, exit_provenance
            ),
        );
        let auto_trigger_outcome =
            AutoTriggerOutcome::from_u8(shared.auto_trigger_outcome.load(Ordering::Relaxed));
        let prompt_visible_once = shared.prompt_visible_once.load(Ordering::Relaxed);

        let ctrl_c_forwarded_interrupt = is_forwarded_ctrl_c_interrupt_exit(
            &status,
            shared.ctrl_c_forwarded.load(Ordering::Relaxed),
        );
        let ctrl_d_forwarded = shared.ctrl_d_forwarded.load(Ordering::Relaxed);
        // A natural child exit while a turn is still bound is a terminal
        // failure, including an exit code of zero without closeout. An
        // intentional Stop/Restart or operator keystroke has its own policy.
        if !ctrl_c_forwarded_interrupt && !ctrl_d_forwarded {
            let observed_failure = if harness.binary == "codex" {
                observe_terminal_failure_for_owned_pane(
                    file,
                    &shared,
                    agent_doc_turn_status_io::HarnessFailureObservation::CodexTranscript {
                        generation: child_turn_generation.as_deref(),
                    },
                    &mut session_log,
                )
            } else {
                None
            };
            let failure = observed_failure.or_else(|| {
                let generation = child_turn_generation.as_deref()?;
                observe_terminal_failure_for_owned_pane(
                    file,
                    &shared,
                    agent_doc_turn_status_io::HarnessFailureObservation::ChildExit { generation },
                    &mut session_log,
                )
            });
            if let Some(failure) = failure {
                if !shared.transition_actor_state_owning_generation(
                    agent_doc_controller::actor::ActorState::WaitingInput,
                    "supervisor",
                    failure.receipt_reason(),
                ) {
                    break "actor_generation_retired";
                }
                raw_mode.suspend();
                eprintln!("\n{}", failure.guidance());
                match prompt_for_restart_or_quit(
                    &mut session_log,
                    failure.receipt_reason(),
                    "Press Enter to restart the harness, or 'q' to exit.",
                    "user_quit_after_harness_failure",
                    PromptEofPolicy::Quit,
                    PromptRestartMode::Continue,
                ) {
                    PromptOutcome::Quit => break "user_quit_after_harness_failure",
                    PromptOutcome::Restart => {
                        raw_mode.resume();
                        auto_trigger_next_launch = false;
                        restart_count += 1;
                        continue;
                    }
                }
            }
        }
        let failed_resume = supervisor_resume_handoff_failed(
            auto_trigger && attempted_exact_resume_id.is_some(),
            ctrl_d_forwarded,
            matches!(
                auto_trigger_outcome,
                AutoTriggerOutcome::Pending
                    | AutoTriggerOutcome::Timeout
                    | AutoTriggerOutcome::SendFailed
                    | AutoTriggerOutcome::Cancelled
                    | AutoTriggerOutcome::DraftRefused
            ),
        );
        let clean_exit_before_prompt =
            supervisor_clean_exit_before_prompt_seen(auto_trigger, prompt_visible_once);
        if prompt_visible_once {
            // A visible prompt proves this launch established a usable child.
            // Merely deciding that no auto-trigger was needed is not success:
            // argument/configuration errors can exit cleanly before any prompt.
            failed_restart_tracker.reset();
        }

        // Forwarded operator Ctrl+C is an intentional shutdown request, not a
        // supervisor crash signal, so keep the policy state on the clean-exit
        // path and surface the same restart/quit prompt as Ctrl+D.
        let policy_exit_code = supervisor_policy_exit_code(code, ctrl_c_forwarded_interrupt);
        let action = policy.on_exit(policy_exit_code);
        *shared.supervisor_state.lock() = policy.state;
        let action_name = match &action {
            RestartAction::PromptUser => "prompt_user",
            RestartAction::RestartAfter { .. } => "restart_after",
            RestartAction::Halt => "halt",
        };
        log_event(
            &mut session_log,
            &format!(
                "restart_eval pane={} harness={} exit_code={} {} auto_trigger_outcome={} ctrl_d={} state={} action={}",
                pane_id,
                harness.binary,
                code,
                exit_provenance,
                auto_trigger_outcome.as_str(),
                ctrl_d_forwarded,
                policy.state.as_str(),
                action_name
            ),
        );

        match action {
            RestartAction::PromptUser => {
                match supervisor_clean_exit_resolution(matches!(
                    harness.clean_exit_behavior,
                    agent_doc_harness::CleanExitBehavior::RestartContinue
                )) {
                    SupervisorCleanExitResolution::PromptUser => {
                        shared.transition_actor_state(
                            agent_doc_controller::actor::ActorState::WaitingInput,
                            "supervisor",
                            "clean_exit_prompt",
                        );
                        // Temporarily restore cooked mode so read_line() works with
                        // normal line editing (echo, backspace, etc.)
                        raw_mode.suspend();
                        eprintln!("\n{} exited cleanly.", harness.binary);
                        match prompt_for_restart_or_quit(
                            &mut session_log,
                            "clean_exit",
                            "Press Enter to restart, or 'q' to exit.",
                            "user_quit",
                            PromptEofPolicy::Quit,
                            PromptRestartMode::Continue,
                        ) {
                            PromptOutcome::Quit => {
                                break "user_quit_clean_exit";
                            }
                            PromptOutcome::Restart => {
                                raw_mode.resume();
                                first_run = false;
                                restart_count += 1;
                            }
                        }
                    }
                    SupervisorCleanExitResolution::RestartContinue => {
                        let recent_failures = if failed_resume || clean_exit_before_prompt {
                            let now = Instant::now();
                            let recent_failures = failed_restart_tracker.record(now);
                            log_event(
                                &mut session_log,
                                &format!(
                                    "restart_handoff_failed pane={} harness={} kind={} outcome={} recent_failures={} window_secs={} restart_count={}",
                                    pane_id,
                                    harness.binary,
                                    if clean_exit_before_prompt {
                                        "clean_exit_before_prompt"
                                    } else {
                                        "resume_handoff"
                                    },
                                    auto_trigger_outcome.as_str(),
                                    recent_failures,
                                    FAILED_RESTART_WINDOW.as_secs(),
                                    restart_count
                                ),
                            );
                            recent_failures
                        } else {
                            0
                        };

                        match restart_continue_exit_strategy(
                            ctrl_c_forwarded_interrupt,
                            failed_resume,
                            ctrl_d_forwarded,
                            recent_failures,
                            clean_exit_before_prompt,
                        ) {
                            SupervisorRestartContinueExitStrategy::CtrlCPromptUser => {
                                shared.transition_actor_state(
                                    agent_doc_controller::actor::ActorState::WaitingInput,
                                    "supervisor",
                                    "ctrl_c_prompt",
                                );
                                raw_mode.suspend();
                                eprintln!("\n{} exited after stdin Ctrl+C.", harness.binary);
                                log_event(
                                    &mut session_log,
                                    &format!("ctrl_c_prompt_user restart_count={}", restart_count),
                                );
                                match prompt_for_restart_or_quit(
                                    &mut session_log,
                                    "ctrl_c",
                                    "Press Enter to restart fresh, or 'q' to exit.",
                                    "user_quit_after_ctrl_c",
                                    PromptEofPolicy::Quit,
                                    PromptRestartMode::Fresh,
                                ) {
                                    PromptOutcome::Quit => {
                                        break "user_quit_after_ctrl_c";
                                    }
                                    PromptOutcome::Restart => {
                                        raw_mode.resume();
                                        first_run = true;
                                        restart_count += 1;
                                    }
                                }
                            }
                            SupervisorRestartContinueExitStrategy::CtrlDPromptUser => {
                                let restart_mode = PromptRestartMode::Continue;
                                shared.transition_actor_state(
                                    agent_doc_controller::actor::ActorState::WaitingInput,
                                    "supervisor",
                                    "ctrl_d_prompt",
                                );
                                raw_mode.suspend();
                                eprintln!("\n{} exited after stdin EOF/Ctrl-D.", harness.binary);
                                log_event(
                                    &mut session_log,
                                    &format!("ctrl_d_prompt_user restart_count={}", restart_count),
                                );
                                match prompt_for_restart_or_quit(
                                    &mut session_log,
                                    "ctrl_d",
                                    "Press Enter to restart and continue this session, or 'q' to exit.",
                                    "user_quit_after_ctrl_d",
                                    PromptEofPolicy::Quit,
                                    restart_mode,
                                ) {
                                    PromptOutcome::Quit => {
                                        break "user_quit_after_ctrl_d";
                                    }
                                    PromptOutcome::Restart => {
                                        raw_mode.resume();
                                        first_run = restart_mode.starts_fresh();
                                        restart_count += 1;
                                    }
                                }
                            }
                            SupervisorRestartContinueExitStrategy::PromptUser => {
                                shared.transition_actor_state(
                                    agent_doc_controller::actor::ActorState::WaitingInput,
                                    "supervisor",
                                    "resume_failure_prompt",
                                );
                                raw_mode.suspend();
                                if clean_exit_before_prompt {
                                    eprintln!(
                                        "\n{} exited before establishing a prompt {} times in the last {}s.",
                                        harness.binary,
                                        recent_failures,
                                        FAILED_RESTART_WINDOW.as_secs()
                                    );
                                } else {
                                    eprintln!(
                                        "\n{} failed to re-establish a prompt after resume {} times in the last {}s.",
                                        harness.binary,
                                        recent_failures,
                                        FAILED_RESTART_WINDOW.as_secs()
                                    );
                                }
                                match prompt_for_restart_or_quit(
                                    &mut session_log,
                                    "resume_failure",
                                    "Press Enter to restart fresh, or 'q' to exit.",
                                    "user_quit_after_resume_failure",
                                    PromptEofPolicy::RestartFresh,
                                    PromptRestartMode::Fresh,
                                ) {
                                    PromptOutcome::Quit => {
                                        break "user_quit_after_resume_failure";
                                    }
                                    PromptOutcome::Restart => {
                                        raw_mode.resume();
                                        first_run = true;
                                        restart_count += 1;
                                    }
                                }
                            }
                            SupervisorRestartContinueExitStrategy::RestartFresh => {
                                if clean_exit_before_prompt {
                                    eprintln!(
                                        "\n{} exited cleanly before ever surfacing a prompt. Restarting fresh instead of resuming...",
                                        harness.binary
                                    );
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "fresh_restart_before_prompt restart_count={}",
                                            restart_count + 1
                                        ),
                                    );
                                } else {
                                    eprintln!(
                                        "\n{} exited after a failed resume handoff ({}). Restarting fresh instead of resuming...",
                                        harness.binary,
                                        auto_trigger_outcome.as_str()
                                    );
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "resume_restart_fresh outcome={} restart_count={}",
                                            auto_trigger_outcome.as_str(),
                                            restart_count + 1
                                        ),
                                    );
                                }
                                first_run = true;
                                auto_trigger_next_launch = auto_trigger;
                                restart_count += 1;
                            }
                            SupervisorRestartContinueExitStrategy::Resume => {
                                eprintln!(
                                    "\n{} exited cleanly. Restarting in resume mode to keep the session attached...",
                                    harness.binary
                                );
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "auto_restart_clean with_continue=true restart_count={}",
                                        restart_count + 1
                                    ),
                                );
                                restart_count += 1;
                                continue;
                            }
                        }
                    }
                }
            }
            RestartAction::RestartAfter {
                delay,
                with_continue,
            } => {
                eprintln!(
                    "\n{} exited with code {}. Restarting in {:?}...",
                    harness.binary, code, delay
                );
                log_event(
                    &mut session_log,
                    &format!(
                        "auto_restart delay={:?} with_continue={} restart_count={}",
                        delay,
                        with_continue,
                        restart_count + 1
                    ),
                );
                match wait_for_restart_backoff(&shared, &route_owned_completion, delay) {
                    RestartBackoffOutcome::Elapsed => {}
                    RestartBackoffOutcome::StopRequested => {
                        log_event(&mut session_log, "restart_backoff_stop_requested");
                        break "restart_backoff_stop_requested";
                    }
                    RestartBackoffOutcome::OperatorInterrupt => {
                        eprintln!("\nSupervisor interrupted during restart backoff.");
                        log_event(&mut session_log, "restart_backoff_ctrl_c");
                        break "user_interrupt_restart_backoff";
                    }
                }
                if !with_continue {
                    first_run = true;
                } else if failed_resume {
                    let cleared = attempted_exact_resume_id
                        .as_deref()
                        .is_some_and(|id| session_lineage.clear_proven_missing(id));
                    first_run = true;
                    auto_trigger_next_launch = auto_trigger;
                    policy.reset();
                    log_event(
                        &mut session_log,
                        &format!(
                            "resume_restart_fresh_after_nonzero outcome={} cleared={} restart_count={}",
                            auto_trigger_outcome.as_str(),
                            cleared,
                            restart_count + 1
                        ),
                    );
                }
                restart_count += 1;
            }
            RestartAction::Halt => {
                shared.transition_actor_state(
                    agent_doc_controller::actor::ActorState::Blocked,
                    "supervisor",
                    "supervisor_halted",
                );
                eprintln!(
                    "\nSupervisor halted after {} restarts (flapping detected).",
                    restart_count
                );
                log_event(&mut session_log, "supervisor_halted");
                break "supervisor_halted";
            }
        }
    };

    // Restore terminal to original mode before cleanup
    drop(raw_mode);
    route_owned_completion_stop.store(true, Ordering::Relaxed);
    if let Some(handle) = route_owned_completion_thread {
        let _ = handle.join();
    }
    if let Some(handle) = capability_proof_thread {
        let _ = handle.join();
    }

    // Cleanup
    if let Some(mut rw) = resize_watcher.take() {
        rw.stop();
    }
    ipc.stop();
    shared.transition_actor_state(
        agent_doc_controller::actor::ActorState::Closed,
        "supervisor",
        supervisor_exit_reason,
    );
    log_event(
        &mut session_log,
        &format!(
            "supervisor_exit reason={} pane={} restart_count={}",
            supervisor_exit_reason, pane_id, restart_count
        ),
    );
    log_event(&mut session_log, "session_end");
    let _ = agent_doc_queue_io::restart_journal::record_main_phase_if_owner(
        &canonical,
        &harness.binary,
        &restart_owner,
        session_lineage.active_id(),
        agent_doc_queue::restart_recovery::MainAgentPhase::Completed,
        agent_doc_queue_io::queue_claim::claim_clock_now_secs(),
    )?;
    start_console_status(
        &mut session_log,
        route_owned,
        format!("Session ended for {}", file.display()),
    );
    if route_owned && route_owned_completion.load(Ordering::Relaxed) {
        log_event(
            &mut session_log,
            &format!("route_owned_reap_pane pane={}", pane_id),
        );
        start_console_status(
            &mut session_log,
            route_owned,
            format!(
                "[start] route-owned cycle committed for {}; reaping pane {}",
                file.display(),
                pane_id
            ),
        );
        let tmux = agent_doc_tmux_io::configured_tmux();
        let _ = agent_doc_tmux_io::kill_pane(&tmux, &pane_id);
    }
    Ok(())
}

/// `#claudecrashresumeafterclear`: respawn-edge adoption of the exited Claude
/// child's own `SessionStart` capture, logged to the session log and ops.log.
fn adopt_exited_claude_child_session_start(
    project_root: &std::path::Path,
    file: &std::path::Path,
    document_id: &str,
    exited_child: Option<HarnessChildIdentity>,
    lineage: &mut HarnessSessionLineage,
    session_log: &mut Option<SessionLog>,
) {
    let line = match crate::claude_respawn_session_start(
        project_root,
        document_id,
        std::process::id(),
        exited_child,
        lineage,
    ) {
        crate::ClaudeRespawnSessionStart::NoCapture => return,
        crate::ClaudeRespawnSessionStart::Adopted { changed: false, .. } => return,
        crate::ClaudeRespawnSessionStart::Adopted { id, prior, .. } => format!(
            "claude_respawn_resume_adopted id={id} prior={} source=session_start_capture",
            prior.as_deref().unwrap_or("none")
        ),
        crate::ClaudeRespawnSessionStart::Refused { reason, capture_id } => format!(
            "claude_respawn_resume_refused capture_id={capture_id} reason={reason} note=keeping_running_lineage"
        ),
        crate::ClaudeRespawnSessionStart::Unreadable(error) => format!(
            "claude_respawn_resume_refused reason=state_db_unreadable error={error} note=keeping_running_lineage"
        ),
    };
    log_event(session_log, &line);
    agent_doc_ops_log_io::log_op(file, &format!("{line} file={}", file.display()));
}

/// `#grokresumeafterclear`: respawn-edge adoption of the exited Grok child's
/// own `SessionStart` capture, logged to the session log and ops.log.
fn adopt_exited_grok_child_session_start(
    project_root: &std::path::Path,
    file: &std::path::Path,
    document_id: &str,
    exited_child: Option<HarnessChildIdentity>,
    lineage: &mut HarnessSessionLineage,
    session_log: &mut Option<SessionLog>,
) {
    let line = match crate::grok_respawn_session_start(
        project_root,
        document_id,
        std::process::id(),
        exited_child,
        lineage,
    ) {
        crate::GrokRespawnSessionStart::NoCapture => return,
        crate::GrokRespawnSessionStart::Adopted { changed: false, .. } => return,
        crate::GrokRespawnSessionStart::Adopted { id, prior, .. } => format!(
            "grok_respawn_resume_adopted id={id} prior={} source=session_start_capture",
            prior.as_deref().unwrap_or("none")
        ),
        crate::GrokRespawnSessionStart::Refused { reason, capture_id } => format!(
            "grok_respawn_resume_refused capture_id={capture_id} reason={reason} note=keeping_running_lineage"
        ),
        crate::GrokRespawnSessionStart::Unreadable(error) => format!(
            "grok_respawn_resume_refused reason=state_db_unreadable error={error} note=keeping_running_lineage"
        ),
    };
    log_event(session_log, &line);
    agent_doc_ops_log_io::log_op(file, &format!("{line} file={}", file.display()));
}

/// `#gh133sigterm` (GH #133 follow-up): make a deliberate `SIGTERM` durable.
///
/// Without a handler the controller watchdog cannot tell a `kill <pid>` from a
/// crash and respawns the supervisor whenever its pane still fills a visible
/// column. Registration is the point at which this generation's identity is
/// authoritative, so it first clears any earlier generation's marker (a newly
/// started supervisor supersedes a prior exit) and then installs the handler
/// that records this pid's own marker before the default SIGTERM exit.
fn install_intentional_exit_handler(
    project_root: &std::path::Path,
    canonical: &std::path::Path,
    session_id: &str,
    pane_id: &str,
    generation: u64,
    session_log: &mut Option<SessionLog>,
) {
    use agent_doc_supervisor_io::intentional_exit::{
        IntentionalExitIdentity, IntentionalExitRecordOutcome, clear_intentional_exit,
        install_sigterm_intentional_exit_handler,
    };
    let document_id = agent_doc_session_actor_io::canonical_document_id_in(
        project_root,
        &canonical.to_string_lossy(),
    );
    if let Err(err) = clear_intentional_exit(project_root, &document_id) {
        log_event(
            session_log,
            &format!("supervisor_intentional_exit_clear_failed error={err:#}"),
        );
    }
    let identity = IntentionalExitIdentity {
        project_root: project_root.to_path_buf(),
        document_id,
        supervisor_pid: std::process::id(),
        generation,
        pane_id: pane_id.to_string(),
        session_id: session_id.to_string(),
    };
    let ops_file = canonical.to_path_buf();
    let installed = install_sigterm_intentional_exit_handler(
        identity,
        agent_doc_supervisor_io::intentional_exit::HANDLER_WRITE_BUDGET,
        move |identity, outcome| {
            // `#runfrontendcrashed`: the default SIGTERM disposition re-raised
            // after this callback skips `RawMode::drop`; hand the operator's
            // shell back a cooked terminal first.
            crate::restore_outer_terminal_on_exit();
            let (status, detail) = match outcome {
                IntentionalExitRecordOutcome::Recorded => ("recorded", String::new()),
                IntentionalExitRecordOutcome::PreservedReplacementIntent => {
                    ("preserved_replacement_intent", String::new())
                }
                IntentionalExitRecordOutcome::TimedOut => ("timed_out", String::new()),
                IntentionalExitRecordOutcome::Failed(err) => {
                    ("failed", format!(" error={}", err.replace('\n', "\\n")))
                }
            };
            agent_doc_ops_log_io::log_op(
                &ops_file,
                &format!(
                    "supervisor_intentional_exit signal=SIGTERM pid={} session={} pane={} generation={} marker={status}{detail}",
                    identity.supervisor_pid,
                    identity.session_id,
                    identity.pane_id,
                    identity.generation,
                ),
            );
        },
    );
    match installed {
        Ok(()) => log_event(session_log, "supervisor_sigterm_handler_installed"),
        Err(err) => log_event(
            session_log,
            &format!("supervisor_sigterm_handler_install_failed error={err:#}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    #![allow(unused_imports)]
    use super::*;
    use agent_doc_config::Config;
    use agent_doc_frontmatter::frontmatter::Frontmatter;
    use agent_doc_hooks_io::fire_doc_hooks;
    use agent_doc_project_config_io as project_config_io;
    use agent_doc_start_io::{
        StartRelocationOutcome, existing_session_pane_action_from_entry,
        format_existing_pane_conflict_error, rebind_project_tmux_session_if_expected_dead,
        relocate_if_wrong_session, relocate_pane_into_session,
    };
    use agent_doc_supervisor::ipc_protocol::IpcMethod;
    use agent_doc_supervisor::session_owner::ExistingSessionPaneAction;
    use std::collections::HashMap;
    use tempfile::TempDir;
    use tmux_router::IsolatedTmux;

    /// `#clearsessioncontext` production wiring: the relaunch after a
    /// Codex Clear that crossed an open cycle (`#clearcapturedcycle`) reads the
    /// same on-disk projection the Clear's admission read. A durably captured
    /// response is supervisor-owned closeout, so the fresh child is NOT re-run
    /// on the document (it would only restate the retained-closeout blocker);
    /// an uncaptured preflight is still the harness's turn and re-triggers.
    #[test]
    fn operator_clear_relaunch_skips_the_document_over_a_captured_cycle() {
        for captured in [true, false] {
            let dir = TempDir::new().unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
            let doc = dir.path().join("sdk.md");
            std::fs::write(&doc, "# sdk\n").unwrap();
            let opened =
                agent_doc_cycle_state_io::start_preflight(&doc, Some("# sdk\n"), Some("# sdk\n"))
                    .unwrap();
            if captured {
                agent_doc_cycle_state_io::mark_response_captured(
                    &doc,
                    "response_captured",
                    Some("# sdk\n"),
                    Some("# sdk\n"),
                    "response-sha",
                    Some(&opened.cycle_id),
                )
                .unwrap();
            }
            let shared = SupervisorShared::with_actor_runtime(
                "test",
                "clear-relaunch-owned-closeout".to_string(),
                None,
                "codex",
                Some(SessionActorRuntime {
                    project_root: dir.path().to_path_buf(),
                    file: doc.clone(),
                    session_id: "sdk-session".to_string(),
                    pane_id: "%180".to_string(),
                    generation: 72,
                }),
                Some(agent_doc_controller::actor::ActorState::Ready),
                None,
            );

            // Clear IPC first: Codex's `/clear` exits the process, so the
            // supervisor arms a fresh restart. Over the captured cycle it
            // crosses at once (`#clearcapturedcycle`); over the uncaptured one
            // it latches, and the relaunch below is what fires when it releases.
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn stand-in harness child");
            shared.child_pid.store(child.id(), Ordering::Relaxed);
            let clear = agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
                IpcMethod::Clear {
                    bytes: "/clear".to_string(),
                },
                &shared,
            );
            let _ = child.kill();
            let _ = child.wait();
            assert!(clear.ok, "captured={captured}: {clear:?}");
            let data = clear.data.expect("clear data");
            assert_eq!(data["captured_cycle_crossed"], captured);
            let intent = agent_doc_supervisor_io::ipc::RestartIntent::decode(
                shared.restart_mode.lock().clone(),
            );
            assert!(intent.operator_clear && intent.mode == "fresh");

            // The child-exit boundary: the run loop's one-shot observation.
            let pending = operator_clear_pending_work(&shared, &doc);
            assert!(pending.cycle_open, "captured={captured}");
            assert_eq!(pending.cycle_response_captured, captured);
            let trigger = agent_doc_supervisor::run_loop::requested_restart_trigger(
                intent.operator_clear,
                pending,
            );
            assert_eq!(trigger.auto_trigger(), !captured, "captured={captured}");
            assert_eq!(
                trigger.as_str(),
                if captured {
                    "captured_cycle_supervisor_closeout"
                } else {
                    "open_cycle"
                }
            );
            // A non-clear restart (Restart Agent) over the same cycle keeps the
            // historical re-trigger.
            assert!(
                agent_doc_supervisor::run_loop::requested_restart_trigger(false, pending)
                    .auto_trigger()
            );
            // Skipping the re-trigger leaves the cycle open for the
            // supervisor's keyed captured-finalize resume.
            assert!(
                agent_doc_cycle_state_io::load(&doc)
                    .unwrap()
                    .is_some_and(|state| state.is_open()),
                "captured={captured}"
            );
        }
    }

    #[test]
    fn deferred_restart_releases_only_after_cycle_close_and_ready_prompt() {
        assert!(!deferred_restart_ready_to_replace_child(true, true, false));
        assert!(!deferred_restart_ready_to_replace_child(true, true, true));
        assert!(!deferred_restart_ready_to_replace_child(true, false, false));
        assert!(deferred_restart_ready_to_replace_child(true, false, true));
        assert!(deferred_restart_ready_to_replace_child(false, true, false));
    }

    /// `#resumestale`: a resume request for an id with a verified-missing
    /// transcript must degrade to fresh — verified live against the real CLI,
    /// `claude --resume <bad-id>` hard-exits 1 rather than falling back on its
    /// own, so agent-doc must catch this before ever launching the child.
    #[test]
    fn degrade_resume_if_transcript_missing_falls_back_to_fresh() {
        let dir = TempDir::new().unwrap();
        let project_root = dir.path().join("proj");
        std::fs::create_dir_all(&project_root).unwrap();
        let doc = project_root.join("plan.md");
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".claude").join("projects").join(
            agent_doc_harness::claude_project_dir_name(&project_root.to_string_lossy()),
        ))
        .unwrap();
        // SAFETY: single-threaded test-local env mutation.
        unsafe { std::env::set_var("HOME", &home) };

        let mut log: Option<SessionLog> = None;
        let missing = degrade_resume_if_transcript_missing(
            &doc,
            &project_root,
            &agent_doc_harness::HarnessConfig::claude(),
            Some(agent_doc_harness::ResumeRequest::Id("no-such-id".into())),
            &mut log,
            false,
        );
        assert_eq!(
            missing, None,
            "a verified-missing transcript must degrade to fresh"
        );

        // Now create the transcript and confirm the SAME id passes through.
        let transcripts =
            home.join(".claude")
                .join("projects")
                .join(agent_doc_harness::claude_project_dir_name(
                    &project_root.to_string_lossy(),
                ));
        std::fs::write(transcripts.join("real-id.jsonl"), b"{}").unwrap();
        let present = degrade_resume_if_transcript_missing(
            &doc,
            &project_root,
            &agent_doc_harness::HarnessConfig::claude(),
            Some(agent_doc_harness::ResumeRequest::Id("real-id".into())),
            &mut log,
            false,
        );
        assert_eq!(
            present,
            Some(agent_doc_harness::ResumeRequest::Id("real-id".into())),
            "a confirmed-present transcript must pass through unchanged"
        );

        // An unverified harness (codex) must never assert MISSING — proceed.
        let unverified = degrade_resume_if_transcript_missing(
            &doc,
            &project_root,
            &agent_doc_harness::HarnessConfig::codex(),
            Some(agent_doc_harness::ResumeRequest::Id("some-id".into())),
            &mut log,
            false,
        );
        assert_eq!(
            unverified,
            Some(agent_doc_harness::ResumeRequest::Id("some-id".into())),
            "an unverified layout is not evidence of absence"
        );
        unsafe { std::env::remove_var("HOME") };
    }

    #[test]
    fn codex_missing_resume_error_requires_the_attempted_id() {
        let id = "9ebbc95c-25e9-4c7c-abe9-fd96040c3461";
        let output = format!(
            "ERROR: No saved session found with ID {id}. Run `codex resume` without an ID to choose from existing sessions."
        );

        assert!(codex_reports_missing_resume_id(output.as_bytes(), id));
        assert!(!codex_reports_missing_resume_id(
            output.as_bytes(),
            "00000000-0000-0000-0000-000000000000"
        ));
        assert!(!codex_reports_missing_resume_id(
            b"ERROR: transient transport failure while resuming",
            id
        ));
    }

    #[test]
    fn stale_resume_clear_only_removes_the_matching_pointer() {
        let source = "---\nagent: codex\nresume: stale-id\nqueue: stop\n---\n\n# Plan\n";
        let updated = document_without_matching_resume_id(source, "codex", "stale-id")
            .unwrap()
            .expect("matching stale pointer should be removed");
        let (fm, body) = frontmatter::parse(&updated).unwrap();
        assert_eq!(fm.resume, None);
        // `#queuestopremove`: a legacy `queue: stop` reads as no control.
        assert_eq!(fm.queue.as_deref(), None);
        assert_eq!(body, "\n# Plan\n");

        assert_eq!(
            document_without_matching_resume_id(source, "codex", "newer-id").unwrap(),
            None,
            "a different current resume pointer must survive stale recovery"
        );
    }

    #[test]
    fn stale_resume_clear_preserves_other_harness_pointers() {
        let source = concat!(
            "---\n",
            "agent: claude\n",
            "resume:\n",
            "  claude: claude-thread\n",
            "  codex: stale-codex\n",
            "---\n\n# Plan\n",
        );
        let updated = document_without_matching_resume_id(source, "codex", "stale-codex")
            .unwrap()
            .expect("the running harness's stale pointer should be removed");
        let (fm, _) = frontmatter::parse(&updated).unwrap();
        assert_eq!(fm.resume_for_harness("codex"), None);
        assert_eq!(fm.resume_for_harness("claude"), Some("claude-thread"));
        assert_eq!(
            document_without_matching_resume_id(source, "claude", "stale-codex").unwrap(),
            None,
            "a stale id from another harness must not clear the document-active pointer"
        );
    }

    #[test]
    fn stale_resume_clear_repairs_exact_duplicated_tail_in_the_same_target() {
        let file = Path::new("/tmp/stale-resume-suffix-repair.md");
        let sound = concat!(
            "---\nagent: codex\nresume: stale-id\n---\n\n",
            "<!-- agent:review -->\n",
            "- [/] Root cause, even though the editor owns the cut.\n",
            "<!-- /agent:review -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n",
        );
        let tail = &sound[sound.find(", even though").unwrap()..];
        let corrupted = format!("{sound}{tail}");

        let updated = stale_resume_clear_target(file, &corrupted, "codex", "stale-id")
            .unwrap()
            .expect("matching stale pointer and exact suffix are repairable")
            .content;
        let (fm, _) = frontmatter::parse(&updated).unwrap();
        assert_eq!(fm.resume, None);
        assert_eq!(
            agent_doc_element::element::structural_corruption_reason(&updated),
            None
        );
        assert_eq!(updated.matches("Root cause").count(), 1);
    }

    #[test]
    fn controller_lineage_is_authority_and_frontmatter_is_fallback_projection() {
        let latest = agent_doc_harness::ResumeRequest::Latest;
        assert_eq!(
            resolve_resume_request_from_sources(
                Some(&latest),
                Some("stale-frontmatter"),
                Some("controller-thread"),
            ),
            Some(agent_doc_harness::ResumeRequest::Id(
                "controller-thread".into()
            ))
        );
        assert_eq!(
            resolve_resume_request_from_sources(Some(&latest), None, Some("controller-thread")),
            Some(agent_doc_harness::ResumeRequest::Id(
                "controller-thread".into()
            )),
            "missing frontmatter cannot erase controller-owned lineage"
        );
        assert_eq!(
            resolve_resume_request_from_sources(Some(&latest), Some("cold-seed"), None),
            Some(agent_doc_harness::ResumeRequest::Id("cold-seed".into()))
        );
    }

    /// `#reexecptybridge` (GH #270): in the start entry point the bridge is
    /// up before start admission (registry publish, session re-entry: the
    /// `state.db` waits that froze every recycled pane for 31-90 s), and it is
    /// finished before this generation's I/O threads exist, so the two pumps
    /// never compete for the pane's bytes.
    #[test]
    fn reexec_pty_bridge_spans_start_admission_and_ends_before_adoption() {
        let source = include_str!("run.rs");
        let body = &source[source
            .find(concat!(
                "pub fn run_with_reap_policy_resume",
                "_and_harness("
            ))
            .expect("start entry point")..];
        let bridge = body
            .find(concat!("reexec_pty_bridge_for", "_reentry(pending_adopt"))
            .expect("the bridge starts in the start entry point");
        for admission in [
            concat!("authoritative_reentry_document", "_for_pid("),
            concat!("prepare_start_runtime", "_reentry(&reentry_file"),
        ] {
            let at = body.find(admission).expect(admission);
            assert!(bridge < at, "the bridge must start before `{admission}`");
        }
        let finish = body
            .find(concat!("bridge", ".finish()"))
            .expect("the bridge is finished at the spawn site");
        let adopt = body
            .find(concat!("PtySession::", "adopt("))
            .expect("adoption");
        let reader = body
            .find(concat!("spawn_reader", "_thread("))
            .expect("reader thread");
        let writer = body
            .find(concat!("spawn_writer", "_thread("))
            .expect("writer thread");
        assert!(finish < adopt, "stop the bridge before adopting the master");
        let apply = body
            .find(concat!("apply_reexec_pty_bridge", "_report("))
            .expect("the handoff report is applied");
        assert!(adopt < apply && apply < reader && apply < writer);
    }

    /// `#claudecrashresumeafterclear`: the supervisor loop samples each hosted
    /// child's kernel identity while it lives, and every non-operator continue
    /// respawn re-reads the exited child's `SessionStart` capture BEFORE it
    /// builds the exact-resume args from the lineage. An operator Restart Agent
    /// keeps its own current-frontmatter refresh, so the flag is captured
    /// before that refresh clears it.
    #[test]
    fn continue_respawn_adopts_the_exited_claude_childs_session_start_before_resuming() {
        let source = include_str!("run.rs");
        let body = &source[source
            .find(concat!("let supervisor_exit_reason", " = loop {"))
            .expect("supervisor restart loop")..];
        let find = |needle: &str| body.find(needle).unwrap_or_else(|| panic!("{needle}"));
        let captured = find(concat!(
            "let operator_restart_refresh = ",
            "refresh_resume_from_frontmatter;"
        ));
        let cleared = find(concat!("refresh_resume_from_frontmatter", " = false;"));
        assert!(
            captured < cleared,
            "capture the operator flag before it is cleared"
        );
        let branch = find(concat!("let args = if launch_plan", ".restart_requested {"));
        let gate = find(concat!(
            "if harness.binary == \"claude\" && ",
            "!operator_restart_refresh {"
        ));
        let adopt = find(concat!("adopt_exited_claude_child", "_session_start("));
        let grok_gate = find(concat!(
            "if harness.binary == \"grok\" && ",
            "!operator_restart_refresh {"
        ));
        let grok_adopt = find(concat!("adopt_exited_grok_child", "_session_start("));
        let exact = find(concat!("harness.exact_resume_args", "(&base_args"));
        assert!(branch < gate && gate < adopt && adopt < grok_gate);
        assert!(grok_gate < grok_adopt && grok_adopt < exact);
        let sample = find(concat!("hosted_harness_child = ", "child_pid.and_then("));
        let monitor = find(concat!("PtySupervisedChild::", "monitor("));
        assert!(
            sample < monitor,
            "sample the child identity while it is alive"
        );
    }

    #[test]
    fn reexec_records_only_a_hook_ledger_proven_thread() {
        // tasks/api.md shape: the adopted child `/clear`ed onto new-thread, the
        // ledger read came back empty, and frontmatter on disk still named the
        // pre-clear thread. The re-exec must not write that back.
        let latest = agent_doc_harness::ResumeRequest::Latest;
        let resolved = resolve_resume_request_from_sources(Some(&latest), Some("pre-clear"), None);
        let Some(agent_doc_harness::ResumeRequest::Id(id)) = resolved else {
            panic!("frontmatter seed should resolve");
        };
        assert!(!reentry_may_record_resume_id(true, None, &id));
        // `#frontmattersessionflap`: transport reentry preserves the existing
        // session identity even if its adopt-only child disappears.
        assert!(!launch_mints_session_id(true));
        assert!(launch_mints_session_id(false));
        let source = include_str!("run.rs");
        let gate = source
            .find(concat!("if launch_mints_session_id", "(reexec_reentry)"))
            .expect("the launch-args id mint must be gated on transport reentry");
        let mint = source[gate..]
            .find(concat!("assign_and_record_session_id", "(&canonical"))
            .expect("the gated call must be the mint");
        assert!(mint < 200, "the gate must guard the mint directly");
        assert!(!reentry_may_record_resume_id(
            true,
            Some("new-thread"),
            "pre-clear"
        ));
        assert!(reentry_may_record_resume_id(
            true,
            Some("new-thread"),
            "new-thread"
        ));
        assert!(
            reentry_may_record_resume_id(false, None, &id),
            "a real launch still records its resolved id"
        );
    }

    #[test]
    fn bare_codex_resume_recovers_hook_ledger_without_frontmatter() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("orchard-offer.md");
        std::fs::write(&doc, "---\nagent: codex\n---\n").unwrap();
        agent_doc_codex_hook_io::apply_user_prompt_submit(
            &agent_doc_codex_hook_io::UserPromptSubmitInput {
                session_id: "orchard-thread".into(),
                turn_id: "turn-1".into(),
                cwd: dir.path().display().to_string(),
                prompt: format!("agent-doc {}", doc.display()),
            },
        )
        .unwrap();

        let projected =
            latest_codex_session_projection(&doc, &agent_doc_harness::HarnessConfig::codex())
                .expect("Codex hook projection");
        assert_eq!(projected.session_id, "orchard-thread");
        assert_eq!(
            resolve_resume_request_from_sources(
                Some(&agent_doc_harness::ResumeRequest::Latest),
                None,
                Some(&projected.session_id),
            ),
            Some(agent_doc_harness::ResumeRequest::Id(
                "orchard-thread".into()
            ))
        );
    }

    /// tasks/tools.md (2026-10-12) switched `agent:` from
    /// claude to codex and Restart Agent ran `codex resume <claude-session-id>`,
    /// which Codex refused with "No saved session found with ID". The Claude
    /// hook had recorded that id in the shared hook ledger. A Claude-tagged row
    /// must never be a Codex projection, and an untagged legacy row whose id
    /// owns a Claude transcript must be rejected too.
    #[test]
    fn codex_projection_never_adopts_a_claude_session_id() {
        let dir = TempDir::new().unwrap();
        let project_root = dir.path().join("proj");
        std::fs::create_dir_all(project_root.join(".agent-doc")).unwrap();
        let project_root = project_root.canonicalize().unwrap();
        let doc = project_root.join("tools.md");
        std::fs::write(&doc, "---\nagent: codex\n---\n").unwrap();
        let home = dir.path().join("home");
        let claude_dir =
            home.join(".claude")
                .join("projects")
                .join(agent_doc_harness::claude_project_dir_name(
                    &project_root.to_string_lossy(),
                ));
        std::fs::create_dir_all(&claude_dir).unwrap();
        let project = |doc: &Path, harness| {
            latest_codex_session_projection_in_home(doc, harness, Some(home.as_path()))
        };
        let prompt = |session: &str, turn: &str| agent_doc_codex_hook_io::UserPromptSubmitInput {
            session_id: session.into(),
            turn_id: turn.into(),
            cwd: project_root.display().to_string(),
            prompt: format!("agent-doc {}", doc.display()),
        };
        let codex = agent_doc_harness::HarnessConfig::codex();

        // 1. A Claude-tagged binding is invisible to the Codex projection.
        agent_doc_codex_hook_io::apply_user_prompt_submit_for_harness(
            &prompt("claude-session", ""),
            agent_doc_codex_hook_io::HookHarness::Claude,
        )
        .unwrap();
        assert_eq!(project(&doc, &codex), None);

        // 2. An untagged legacy row is rejected when the id owns a Claude
        //    transcript, and adopted when it does not.
        let root = agent_doc_project_root_io::project_root_containing(&doc).unwrap();
        let legacy = agent_doc_codex_hook_io::SessionState {
            session_id: "legacy-claude".into(),
            identity_origin: agent_doc_codex_hook_io::SessionIdentityOrigin::HarnessHook,
            harness: None,
            doc_path: doc.display().to_string(),
            last_turn_id: String::new(),
            last_prompt: format!("agent-doc {}", doc.display()),
            last_auto_queue_head: None,
            last_context_clear_at: None,
            last_prompt_cycle: None,
            preflight_admitted: None,
            preflight_refusal_reason: None,
            preflight_no_changes: None,
            updated_at: 4_000_000_000,
        };
        agent_doc_codex_hook_io::save_state(&root, &legacy).unwrap();
        std::fs::write(claude_dir.join("legacy-claude.jsonl"), b"{}").unwrap();
        assert_eq!(project(&doc, &codex), None);
        std::fs::remove_file(claude_dir.join("legacy-claude.jsonl")).unwrap();
        assert_eq!(
            project(&doc, &codex).map(|state| state.session_id),
            Some("legacy-claude".to_string()),
            "an unproven legacy row keeps its historical Codex meaning"
        );

        // 3. A Codex-tagged binding is projected.
        agent_doc_codex_hook_io::clear_session_state_for_file(&doc, "legacy-claude").unwrap();
        agent_doc_codex_hook_io::apply_user_prompt_submit(&prompt("codex-thread", "turn-1"))
            .unwrap();
        assert_eq!(
            project(&doc, &codex).map(|state| state.session_id),
            Some("codex-thread".to_string())
        );
    }

    /// a frontmatter `resume.codex` that already holds a
    /// Claude session id (projected before the fix) degrades to a fresh Codex
    /// launch instead of `codex resume <claude-id>`. Claude keeps its own id.
    #[test]
    fn resume_id_owned_by_claude_degrades_codex_to_fresh() {
        let dir = TempDir::new().unwrap();
        let project_root = dir.path().join("proj");
        std::fs::create_dir_all(&project_root).unwrap();
        let doc = project_root.join("tools.md");
        let home = dir.path().join("home");
        let claude_dir =
            home.join(".claude")
                .join("projects")
                .join(agent_doc_harness::claude_project_dir_name(
                    &project_root.to_string_lossy(),
                ));
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(claude_dir.join("claude-id.jsonl"), b"{}").unwrap();

        let codex = agent_doc_harness::HarnessConfig::codex();
        let claude = agent_doc_harness::HarnessConfig::claude();
        assert_eq!(
            resume_id_foreign_harness_owner(&home, &project_root, &codex, "claude-id"),
            Some("claude")
        );
        assert_eq!(
            resume_id_foreign_harness_owner(&home, &project_root, &codex, "codex-id"),
            None
        );
        assert_eq!(
            resume_id_foreign_harness_owner(&home, &project_root, &claude, "claude-id"),
            None,
            "an id is never foreign to the harness that owns it"
        );

        let mut log: Option<SessionLog> = None;
        assert_eq!(
            degrade_resume_in_home(
                &doc,
                &project_root,
                &codex,
                Some(agent_doc_harness::ResumeRequest::Id("claude-id".into())),
                &mut log,
                false,
                Some(home.as_path()),
            ),
            None
        );
        assert_eq!(
            degrade_resume_in_home(
                &doc,
                &project_root,
                &claude,
                Some(agent_doc_harness::ResumeRequest::Id("claude-id".into())),
                &mut log,
                false,
                Some(home.as_path()),
            ),
            Some(agent_doc_harness::ResumeRequest::Id("claude-id".into()))
        );
    }

    /// the stale-resume frontmatter writeback must not hold
    /// the Codex relaunch hostage when the document write queue stalls.
    #[test]
    fn bounded_writeback_returns_when_the_job_never_finishes() {
        // `#wallclockassertsweep`: ordering, not elapsed time. The job is
        // released only after `run_bounded` returns, so a `run_bounded` that
        // waited for it would see the job finish at the release's hang ceiling
        // and return `Some(false)` instead of `None`.
        const HANG_CEILING: Duration = Duration::from_secs(30);
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let outcome = run_bounded(Duration::from_millis(50), move || {
            blocked.recv_timeout(HANG_CEILING).is_ok()
        });
        assert_eq!(outcome, None);
        drop(release);

        assert_eq!(run_bounded(HANG_CEILING, || 7), Some(7));
    }

    /// `#preflightprojpass`: the claim scan walks every document in `state.db`
    /// and used to materialize each one through the realtime authority — a full
    /// CRDT resolution (~186ms) to read two frontmatter fields. Only a detached
    /// document may take the cheap disk read; an attached one, or one we failed
    /// to classify, must keep the authoritative path so a claim is never missed.
    #[test]
    fn only_a_detached_resume_claim_candidate_reads_disk() {
        use agent_doc_crdt_relay_io::CurrentRevision;

        assert!(resume_claim_candidate_reads_disk(Ok(
            &CurrentRevision::Detached
        )));
        assert!(!resume_claim_candidate_reads_disk(Ok(
            &CurrentRevision::EditorAttachedMissingReplica
        )));
        assert!(!resume_claim_candidate_reads_disk(Ok(
            &CurrentRevision::Current {
                lineage: "lineage-a".to_string(),
                state_vector: Vec::new(),
                text_revision: 0,
                live_editors: 1,
                delivery_converged: true,
            }
        )));
        let error = anyhow::anyhow!("probe failed");
        assert!(
            !resume_claim_candidate_reads_disk(Err(&error)),
            "an unclassifiable document must not be downgraded to a stale disk read"
        );
    }

    #[test]
    fn restart_backoff_ctrl_c_detection_is_byte_exact() {
        assert!(restart_backoff_input_requests_interrupt(b"\x03"));
        assert!(restart_backoff_input_requests_interrupt(b"noise\x03more"));
        assert!(!restart_backoff_input_requests_interrupt(b"^C"));
        assert!(!restart_backoff_input_requests_interrupt(b"\x1a"));
    }

    /// `#resumeclaim`: the ordering fix. The claim check must run on the
    /// FRONTMATTER-resolved id, not the raw pre-resolution value — checking
    /// before resolution left the common bare-`--resume` case unprotected,
    /// since `resolve_resume_claim_for_start`'s `resume_id_owner` only matches
    /// `ResumeRequest::Id`, never `Latest`.
    #[test]
    fn resolve_resume_claim_for_start_operates_on_resolved_ids_only() {
        // A `Latest` request reaching this function (i.e. NOT pre-resolved) is
        // never protected — this pins the precondition the caller must uphold:
        // resolve frontmatter FIRST, claim-check SECOND.
        let unresolved = resolve_resume_claim_for_start(
            Path::new("/tmp/does-not-matter.md"),
            Some(agent_doc_harness::ResumeRequest::Latest),
        );
        assert_eq!(
            unresolved,
            Some(agent_doc_harness::ResumeRequest::Latest),
            "Latest passes through untouched — it is not this function's job to resolve it"
        );

        // None passes through unchanged (nothing to claim-check).
        assert_eq!(
            resolve_resume_claim_for_start(Path::new("/tmp/x.md"), None),
            None
        );
    }

    #[test]
    fn route_owned_start_status_logs_without_printing_by_default() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("session.log");
        let mut log = Some(SessionLog::open(&log_path).unwrap());

        start_console_status(&mut log, true, "[start] harness resolved: binary=codex");
        drop(log);

        let content = std::fs::read_to_string(log_path).unwrap();
        assert!(
            content.contains("start_console_status route_owned=true printed=false"),
            "route-owned status should be log-only by default: {content}"
        );
        assert!(
            content.contains("[start] harness resolved: binary=codex"),
            "status proof should remain in the session log: {content}"
        );
    }

    #[test]
    fn every_tui_supervisor_stderr_redirect_targets_log() {
        let tmp = TempDir::new().unwrap();
        let codex = agent_doc_harness::HarnessConfig::codex();
        let mut generic = codex.clone();
        generic.binary = "bash".to_string();

        // `#perfpanebleed`: route ownership is not an input. A hand-started
        // TUI supervisor paints diagnostics over its composer just the same.
        assert!(supervisor_stderr_redirect_needed(&codex));
        assert!(supervisor_stderr_redirect_needed(
            &agent_doc_harness::HarnessConfig::claude()
        ));
        assert!(!supervisor_stderr_redirect_needed(&generic));
        assert_eq!(
            supervisor_stderr_log_path(tmp.path()).unwrap(),
            tmp.path()
                .join(".agent-doc")
                .join("logs")
                .join("supervisor-stderr.log")
        );
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn relocate_noop_when_already_correct_session() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-reloc-noop");
        let pane = iso
            .new_session("sess-a", std::path::Path::new("/tmp"))
            .unwrap();
        // pane is already in sess-a; no relocation needed
        let result = relocate_if_wrong_session(&iso, &pane, "sess-a");
        assert!(
            result,
            "should return true (noop — already in correct session)"
        );
        // Verify pane is still in sess-a
        let sess = iso.pane_session(&pane).unwrap();
        assert_eq!(sess, "sess-a");
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn relocate_succeeds_cross_session() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-reloc-cross");
        let _pane_a = iso
            .new_session("sess-a", std::path::Path::new("/tmp"))
            .unwrap();
        let pane_b = iso
            .new_session("sess-b", std::path::Path::new("/tmp"))
            .unwrap();
        // pane_b is in sess-b; expected is sess-a — should auto-relocate
        let result = relocate_if_wrong_session(&iso, &pane_b, "sess-a");
        assert!(result, "should return true after successful relocation");
        let sess = iso.pane_session(&pane_b).unwrap();
        assert_eq!(sess, "sess-a", "pane should be in sess-a after relocation");
    }
    /// Pane-count drift (2026-10-20): a pane parked in another session's
    /// stash is relocated into the expected session's stash, never joined
    /// beside its active pane in the visible window.
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn relocate_keeps_a_stashed_pane_out_of_the_visible_window() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-reloc-stash");
        let visible = iso
            .new_session("sess-a", std::path::Path::new("/tmp"))
            .unwrap();
        let visible_window = iso.pane_window(&visible).unwrap();
        let anchor_b = iso
            .new_session("sess-b", std::path::Path::new("/tmp"))
            .unwrap();
        let parked = iso
            .split_window(&anchor_b, std::path::Path::new("/tmp"), "-h")
            .unwrap();
        iso.stash_pane(&parked, "sess-b").unwrap();
        assert_eq!(
            agent_doc_tmux_io::target_window_name(&iso, &parked).as_deref(),
            Some("stash")
        );

        let outcome = relocate_pane_into_session(&iso, &parked, "sess-a");

        assert_eq!(
            outcome,
            StartRelocationOutcome::Relocated {
                from_session: "sess-b".to_string(),
                placement: agent_doc_start_io::StartRelocationPlacement::ExpectedSessionStash,
            }
        );
        assert_eq!(iso.pane_session(&parked).unwrap(), "sess-a");
        assert_eq!(
            agent_doc_tmux_io::target_window_name(&iso, &parked).as_deref(),
            Some("stash"),
            "the relocated pane stays parked"
        );
        assert_eq!(
            iso.list_window_panes(&visible_window).unwrap(),
            vec![visible],
            "the visible window gains no column the editor did not ask for"
        );
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn relocate_fails_gracefully_when_no_anchor() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-reloc-noanchor");
        let pane = iso
            .new_session("sess-a", std::path::Path::new("/tmp"))
            .unwrap();
        // Expected session "sess-nonexistent" has no active pane — relocation should fail gracefully
        let result = relocate_if_wrong_session(&iso, &pane, "sess-nonexistent");
        assert!(
            !result,
            "should return false when no anchor pane exists in expected session"
        );
        // pane should still be in original session
        let sess = iso.pane_session(&pane).unwrap();
        assert_eq!(
            sess, "sess-a",
            "pane should remain in original session on failure"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn start_rebinds_dead_project_session_to_current_pane_session() {
        let dir = TempDir::new().unwrap();
        // `#startcwdfallback`: the pin lives in the document store's config,
        // never the process cwd's.
        let elsewhere = TempDir::new().unwrap();
        let _cwd_guard = ScopedCurrentDir::set(elsewhere.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "tmux_session = \"0\"\n",
        )
        .unwrap();

        let iso = agent_doc_tmux_io::isolated_test_tmux("start-rebind-dead-session");
        let pane = iso.new_session("14", dir.path()).unwrap();

        let relocated = relocate_if_wrong_session(&iso, &pane, "0");
        assert!(
            !relocated,
            "missing anchor in dead configured session should fall back to current pane session"
        );

        rebind_project_tmux_session_if_expected_dead(&iso, dir.path(), &pane, "0");

        assert_eq!(
            project_config_io::project_tmux_session_for_root(dir.path()).as_deref(),
            Some("14")
        );
        assert!(
            !elsewhere.path().join(".agent-doc").exists(),
            "the rebind writes no config into the process cwd's project"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn start_does_not_rebind_live_project_session_pin() {
        let dir = TempDir::new().unwrap();
        // `#startcwdfallback`: the pin lives in the document store's config,
        // never the process cwd's.
        let elsewhere = TempDir::new().unwrap();
        let _cwd_guard = ScopedCurrentDir::set(elsewhere.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "tmux_session = \"0\"\n",
        )
        .unwrap();

        let iso = agent_doc_tmux_io::isolated_test_tmux("start-rebind-live-session");
        let _expected_pane = iso.new_session("0", dir.path()).unwrap();
        let pane = iso.new_session("14", dir.path()).unwrap();

        rebind_project_tmux_session_if_expected_dead(&iso, dir.path(), &pane, "0");

        assert_eq!(
            project_config_io::project_tmux_session_for_root(dir.path()).as_deref(),
            Some("0")
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn existing_session_pane_action_refuses_proven_live_owner() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-duplicate-live-pane");
        let tmp = tempfile::TempDir::new().unwrap();
        let pane_a = iso.new_session("test", tmp.path()).unwrap();
        let pane_b = iso.split_window(&pane_a, tmp.path(), "-dh").unwrap();
        let entry = tmux_router::RegistryEntry {
            pane: pane_a.clone(),
            pid: 0,
            cwd: tmp.path().display().to_string(),
            started: String::new(),
            session_id: "start-duplicate-live-pane".to_string(),
            file: "tasks/software/corky.md".to_string(),
            window: iso.pane_window(&pane_a).unwrap_or_default(),
            supervisor_instance_id: String::new(),
        };

        let action =
            existing_session_pane_action_from_entry(&iso, &pane_b, Some(&entry), Some(&pane_a));
        assert_eq!(
            action,
            Some(ExistingSessionPaneAction::Refuse(pane_a.clone()))
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn existing_session_refusal_keeps_launcher_pane_in_original_session() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-reuse-keeps-launcher-session");
        let tmp = tempfile::TempDir::new().unwrap();
        let owner_pane = iso.new_session("sess-a", tmp.path()).unwrap();
        let launcher_pane = iso.new_session("sess-b", tmp.path()).unwrap();
        let entry = tmux_router::RegistryEntry {
            pane: owner_pane.clone(),
            pid: 0,
            cwd: tmp.path().display().to_string(),
            started: String::new(),
            session_id: "start-reuse-keeps-launcher-session".to_string(),
            file: "tasks/software/corky.md".to_string(),
            window: iso.pane_window(&owner_pane).unwrap_or_default(),
            supervisor_instance_id: String::new(),
        };

        let action = existing_session_pane_action_from_entry(
            &iso,
            &launcher_pane,
            Some(&entry),
            Some(&owner_pane),
        );
        assert_eq!(
            action,
            Some(ExistingSessionPaneAction::Refuse(owner_pane.clone()))
        );
        assert_eq!(
            iso.pane_session(&launcher_pane).unwrap(),
            "sess-b",
            "refusing an existing live owner must not relocate the launcher pane"
        );
        assert_eq!(iso.pane_session(&owner_pane).unwrap(), "sess-a");
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn existing_session_pane_action_ignores_same_pane() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-duplicate-same-pane");
        let tmp = tempfile::TempDir::new().unwrap();
        let pane = iso.new_session("test", tmp.path()).unwrap();
        let entry = tmux_router::RegistryEntry {
            pane: pane.clone(),
            pid: 0,
            cwd: tmp.path().display().to_string(),
            started: String::new(),
            session_id: "start-duplicate-same-pane".to_string(),
            file: "tasks/software/corky.md".to_string(),
            window: iso.pane_window(&pane).unwrap_or_default(),
            supervisor_instance_id: String::new(),
        };

        let action = existing_session_pane_action_from_entry(&iso, &pane, Some(&entry), None);
        assert_eq!(action, None);
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn existing_session_pane_action_refuses_alive_stale_registration_without_owner() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-stale-alive-pane");
        let tmp = tempfile::TempDir::new().unwrap();
        let pane_a = iso.new_session("test", tmp.path()).unwrap();
        let pane_b = iso.split_window(&pane_a, tmp.path(), "-dh").unwrap();
        let entry = tmux_router::RegistryEntry {
            pane: pane_a.clone(),
            pid: 0,
            cwd: tmp.path().display().to_string(),
            started: String::new(),
            session_id: "start-stale-alive-pane".to_string(),
            file: "tasks/software/corky.md".to_string(),
            window: iso.pane_window(&pane_a).unwrap_or_default(),
            supervisor_instance_id: String::new(),
        };

        let action = existing_session_pane_action_from_entry(&iso, &pane_b, Some(&entry), None);
        assert_eq!(
            action,
            Some(ExistingSessionPaneAction::Refuse(pane_a.clone()))
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn existing_session_pane_action_ignores_dead_registered_pane() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-duplicate-dead-pane");
        let tmp = tempfile::TempDir::new().unwrap();
        let pane = iso.new_session("test", tmp.path()).unwrap();
        let entry = tmux_router::RegistryEntry {
            pane: "%999999".to_string(),
            pid: 0,
            cwd: tmp.path().display().to_string(),
            started: String::new(),
            session_id: "start-duplicate-dead-pane".to_string(),
            file: "tasks/software/corky.md".to_string(),
            window: String::new(),
            supervisor_instance_id: String::new(),
        };

        let action = existing_session_pane_action_from_entry(&iso, &pane, Some(&entry), None);
        assert_eq!(action, None);
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn format_existing_pane_conflict_error_includes_manual_tmux_commands() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-conflict-error");
        let tmp = TempDir::new().unwrap();
        let owner_pane = iso.new_session("test", tmp.path()).unwrap();
        let launcher_pane = iso.split_window(&owner_pane, tmp.path(), "-dh").unwrap();
        let doc = tmp.path().join("tasks/software/corky.md");
        let rendered = format_existing_pane_conflict_error(&iso, &doc, &launcher_pane, &owner_pane);
        assert!(rendered.contains("tmux list-panes -a"));
        assert!(rendered.contains(&format!("tmux kill-pane -t {}", launcher_pane)));
        assert!(rendered.contains(&format!("tmux kill-pane -t {}", owner_pane)));
        assert!(rendered.contains(&owner_pane));
        assert!(rendered.contains(&launcher_pane));
    }
    #[test]
    fn start_invalid_frontmatter_returns_contextual_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("bad.md");
        std::fs::write(&file, "---\nprompt_presets:\n  key: [oops\n---\n").unwrap();

        let err = run(&file, false, false).unwrap_err();
        let message = err.to_string();

        assert!(message.contains("invalid YAML frontmatter in"));
        assert!(message.contains("bad.md"));
        assert!(message.contains("Frontmatter excerpt:"));
        assert!(message.contains("> 2 |   key: [oops"));
        assert!(
            message.contains("Fix the frontmatter between the opening and closing --- markers")
        );
    }
    #[test]
    fn idle_queue_drain_payload_uses_trigger_for_codex() {
        let harness = agent_doc_harness::HarnessConfig::codex();
        let payload = idle_queue_drain_payload(
            "JB Run Agent Doc on sampleorders.md stalled.",
            harness.trigger_command("tasks/sampleorders.md"),
        );

        assert_eq!(payload, "agent-doc tasks/sampleorders.md");
        assert!(!payload.contains("Agent-doc active queue continuation"));
        assert!(!payload.contains("JB Run Agent Doc on sampleorders.md stalled."));
        assert_eq!(
            idle_queue_drain_payload_kind("JB Run Agent Doc on sampleorders.md stalled."),
            "trigger"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn managed_capability_proof_status_uses_tmux_message_not_pane_output() {
        let tmp = TempDir::new().unwrap();
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-capability-proof-status");
        let pane = iso.new_session("test", tmp.path()).unwrap();
        let event = "opencode_capability_proof status=proven network=proven";

        display_managed_capability_proof_status(&iso, &pane, "opencode", event)
            .expect("proof status should be surfaced through tmux display-message");
        std::thread::sleep(Duration::from_millis(150));

        let captured = iso.capture_pane(&pane, Some(20)).unwrap();
        assert!(
            !captured.contains(event),
            "tmux display-message must not write proof diagnostics into pane output: {captured}"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn dispatch_submit_text_to_tmux_uses_pane_submit_path() {
        let tmp = TempDir::new().unwrap();
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-ipc-submit-path");
        let pane = iso.new_session("test", tmp.path()).unwrap();
        let output_path = tmp.path().join("submit.txt");
        let done_path = tmp.path().join("done.txt");

        std::thread::sleep(Duration::from_millis(150));
        iso.send_keys(
            &pane,
            &format!(
                "sh -lc 'IFS= read -r line; printf \"%s\" \"$line\" > \"{}\"; touch \"{}\"'",
                output_path.display(),
                done_path.display()
            ),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(150));

        dispatch_submit_text_to_tmux(&iso, &pane, "agent-doc tasks/software/tsift.md\n", "claude")
            .unwrap();
        for _ in 0..40 {
            if done_path.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        assert!(done_path.exists(), "expected submitted command to complete");
        assert_eq!(
            std::fs::read_to_string(&output_path).unwrap(),
            "agent-doc tasks/software/tsift.md"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn supervisor_ipc_tmux_pipeline_delivers_submit_arrows_and_enter() {
        let tmp = TempDir::new().unwrap();
        let iso = agent_doc_tmux_io::isolated_test_tmux("start-ipc-live-supervisor-input-e2e");
        let pane = iso.new_session("test", tmp.path()).unwrap();
        let output_path = tmp.path().join("input.bin");
        let done_path = tmp.path().join("done.txt");
        let prompt = "agent-doc tasks/software/tsift.md";
        let expected = format!("{prompt}\n\x1b[A\x1b[B\x1b[D\x1b[C\n").into_bytes();

        std::thread::sleep(Duration::from_millis(150));
        iso.send_keys(
            &pane,
            &format!(
                "sh -lc 'stty raw -echo; dd bs=1 count={} of=\"{}\" 2>/dev/null; touch \"{}\"'",
                expected.len(),
                output_path.display(),
                done_path.display()
            ),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(150));

        let _tmux_env = ScopedEnvVar::set("TMUX", tmux_env_for_server(&iso));
        let shared = Arc::new(SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "claude",
            None,
            Some(agent_doc_controller::actor::ActorState::Ready),
            Some(pane.clone()),
        ));
        let shared_for_ipc = shared.clone();
        let mut ipc =
            agent_doc_supervisor_io::ipc::SupervisorIpc::start(tmp.path(), "test-session", {
                move |method| {
                    agent_doc_supervisor_io::ipc::handle_supervisor_ipc(
                        method,
                        shared_for_ipc.as_ref(),
                    )
                }
            })
            .unwrap();

        let response = agent_doc_supervisor_io::ipc::send_command(
            ipc.path(),
            &IpcMethod::Inject {
                bytes: prompt.to_string(),
            },
        )
        .expect("supervisor IPC inject should succeed");
        assert!(response.ok, "supervisor IPC inject should return ok");

        agent_doc_tmux_io::send_key(&iso, &pane, "Up").unwrap();
        agent_doc_tmux_io::send_key(&iso, &pane, "Down").unwrap();
        agent_doc_tmux_io::send_key(&iso, &pane, "Left").unwrap();
        agent_doc_tmux_io::send_key(&iso, &pane, "Right").unwrap();
        agent_doc_tmux_io::send_key(&iso, &pane, "Enter").unwrap();

        for _ in 0..40 {
            if done_path.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        assert!(
            done_path.exists(),
            "expected supervisor IPC inject to submit through the live tmux pane"
        );
        let actual = std::fs::read(&output_path).unwrap();
        let expected_cr = format!("{prompt}\r\x1b[A\x1b[B\x1b[D\x1b[C\r").into_bytes();
        assert!(
            actual == expected || actual == expected_cr,
            "raw harness should receive prompt submit, arrows, and final Enter"
        );

        ipc.stop();
    }
}
