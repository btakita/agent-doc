//! Side effects of a harness subagent-end (`#workerquotaautodetect`).
//!
//! The ledger write is the effect the parent sees on its next read. Hook JSON
//! never uses `decision: "block"`: that would make the exhausted subagent keep
//! going. Quota ends become quota-blocked. A worker that stopped its turn while
//! its own background work still runs is alive (`#waitingfreezelive`): Claude
//! Code tells the parent it "is waiting on its own background work" and
//! resumes it when that work reports, so the stop records a heartbeat and
//! clears an earlier freeze of that generation. No worker turn runs while it
//! waits, so the stop is also recorded as parked (`#parkedworkerstop`): the
//! closeout gate then refuses to end the coordinator's turn until the
//! coordinator continues that worker. A stop while a nested agent the worker
//! started still runs is not a park (`#childagentlive`): that child is a
//! running agent turn, and Claude Code resumes the worker when it stops.
//! Every other bound worker end freezes that exact generation until the
//! coordinator integrates, resumes, or explicitly abandons it. A repeated Grok Stop plus `SubagentStop` is quiet.

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use agent_doc_harness::background_work::{
    OwnBackgroundWork, WorkerBackgroundLaunches, own_background_work,
};
use agent_doc_harness::subagent_end::{
    SubagentEnd, SubagentEndParse, parse_subagent_end, usage_limit_from_end,
};
use agent_doc_harness::usage_limit::HarnessUsageLimit;
use agent_doc_queue::worker_quota::{WorkerQuotaBlock, quota_blocked_next_step};
pub use agent_doc_queue_io::worker_quota_autodetect::SubagentQuotaBlockApplied;
use agent_doc_queue_io::worker_quota_autodetect::{
    SubagentFreezeAutodetect, SubagentLivenessAutodetect, SubagentQuotaAutodetect,
    apply_subagent_freeze_autodetect, apply_subagent_liveness_autodetect,
    apply_subagent_quota_autodetect,
};
use anyhow::Result;
use serde_json::{Value, json};

const TRANSCRIPT_TAIL_BYTES: u64 = 64 * 1024;

pub(crate) fn observe_payload(payload: &str) -> Result<Option<SubagentQuotaBlockApplied>> {
    let value = serde_json::from_str::<Value>(payload).unwrap_or(Value::Null);
    observe_value(&value)
}

pub(crate) fn observe_value(value: &Value) -> Result<Option<SubagentQuotaBlockApplied>> {
    let signal = match parse_subagent_end(value) {
        Ok(signal) => signal,
        Err(SubagentEndParse::NotASubagentEnd) => return Ok(None),
        Err(SubagentEndParse::MissingWorkerId) => {
            eprintln!(
                "[agent-doc] subagent-end hook had no worker id (`subagentId` or `agent_id`); the claim was left unchanged."
            );
            return Ok(None);
        }
    };
    let tail = signal
        .transcript_path
        .as_deref()
        .and_then(|path| read_transcript_tail(Path::new(path)));
    let limit = usage_limit_from_end(
        signal.last_message.as_deref(),
        tail.as_deref(),
        signal.structured_reason.as_deref(),
    );
    if limit.is_none() {
        return observe_normal_end(&signal);
    }
    let limit = limit.expect("checked above");
    let block = worker_block(&signal, &limit);
    let scan_paths = scan_paths(&signal);
    let preferred = preferred_session_doc(&signal, &scan_paths);
    match apply_subagent_quota_autodetect(
        &scan_paths,
        preferred.as_deref(),
        &signal.worker_id,
        block,
    )? {
        SubagentQuotaAutodetect::Applied(applied) if applied.announce => Ok(Some(*applied)),
        SubagentQuotaAutodetect::Applied(_) | SubagentQuotaAutodetect::NoMatch => Ok(None),
        SubagentQuotaAutodetect::Ambiguous => {
            eprintln!(
                "[agent-doc] subagent-end quota autodetect matched worker `{}` on more than one claim with the same start; no claim was changed.",
                signal.worker_id
            );
            Ok(None)
        }
    }
}

fn observe_normal_end(signal: &SubagentEnd) -> Result<Option<SubagentQuotaBlockApplied>> {
    let scan_paths = scan_paths(signal);
    let preferred = preferred_session_doc(signal, &scan_paths);
    if let Some((work, child_agents)) = waiting_on_own_background_work(signal) {
        observe_waiting_end(
            signal,
            &work,
            &child_agents,
            &scan_paths,
            preferred.as_deref(),
        )?;
        return Ok(None);
    }
    let reason = normal_end_reason(signal);
    match apply_subagent_freeze_autodetect(
        &scan_paths,
        preferred.as_deref(),
        &signal.worker_id,
        &reason,
    )? {
        SubagentFreezeAutodetect::Applied(applied) if applied.announce => {
            eprintln!(
                "[agent-doc] froze generation {} for ended worker `{}`; the coordinator may report its handback, resume it, or explicitly abandon it.",
                applied.claim.generation, signal.worker_id
            );
        }
        SubagentFreezeAutodetect::Applied(_) | SubagentFreezeAutodetect::NoMatch => {}
        SubagentFreezeAutodetect::Ambiguous => eprintln!(
            "[agent-doc] subagent-end freeze matched worker `{}` on more than one claim with the same start; no claim was changed.",
            signal.worker_id
        ),
    }
    Ok(None)
}

/// The worker's own background work still in flight at this stop
/// (`#waitingfreezelive`). The payload's `background_tasks` is session-wide,
/// so only the worker's own `agent_transcript_path` attributes it; without
/// that transcript the stop is not proof of life. The second value is the
/// in-flight ids that are nested agents the worker started
/// (`#childagentlive`).
fn waiting_on_own_background_work(
    signal: &SubagentEnd,
) -> Option<(OwnBackgroundWork, Vec<String>)> {
    let mut launches = signal
        .agent_transcript_path
        .as_deref()
        .and_then(|path| read_background_launches(Path::new(path)))?;
    launches.launched.retain(|id| *id != signal.worker_id);
    let work = own_background_work(signal.background_tasks.as_deref(), Some(&launches))?;
    let child_agents = work.child_agent_ids(&launches);
    Some((work, child_agents))
}

/// Stream the whole transcript: a launch can sit far above the tail, and only
/// the few lines that can name a background task are parsed.
fn read_background_launches(path: &Path) -> Option<WorkerBackgroundLaunches> {
    let file = std::fs::File::open(path).ok()?;
    let mut launches = WorkerBackgroundLaunches::default();
    for line in BufReader::new(file).split(b'\n') {
        let line = line.ok()?;
        let line = String::from_utf8_lossy(&line);
        launches.observe_line(&line);
    }
    Some(launches)
}

fn observe_waiting_end(
    signal: &SubagentEnd,
    work: &OwnBackgroundWork,
    child_agents: &[String],
    scan_paths: &[PathBuf],
    preferred: Option<&Path>,
) -> Result<()> {
    let ids = work.task_ids().join(", ");
    match apply_subagent_liveness_autodetect(
        scan_paths,
        preferred,
        &signal.worker_id,
        work.task_ids(),
        child_agents,
    ) {
        Ok(SubagentLivenessAutodetect::Applied(applied)) if !child_agents.is_empty() => eprintln!(
            "[agent-doc] worker `{}` stopped its turn while a nested agent it started ({}) is still running; that agent's turn owns the work and Claude Code resumes the worker when it stops, so generation {} keeps its claim and slot{} and is not parked (#waitingfreezelive, #childagentlive). No continue is owed.",
            signal.worker_id,
            child_agents.join(", "),
            applied.claim.generation,
            if applied.cleared_freeze {
                " and the earlier freeze of it was cleared"
            } else {
                ""
            },
        ),
        Ok(SubagentLivenessAutodetect::Applied(applied)) => eprintln!(
            "[agent-doc] worker `{}` stopped its turn while its own background work ({ids}) is still running; that is proof of life, so generation {} keeps its claim and slot{} (#waitingfreezelive). No worker turn is running now: the coordinator must continue worker `{}` so it waits for that work in the foreground before its own turn ends (#parkedworkerstop).",
            signal.worker_id,
            applied.claim.generation,
            if applied.cleared_freeze {
                " and the earlier freeze of it was cleared"
            } else {
                ""
            },
            signal.worker_id,
        ),
        Ok(SubagentLivenessAutodetect::NoMatch) => {}
        Ok(SubagentLivenessAutodetect::Ambiguous) => eprintln!(
            "[agent-doc] subagent-end proof of life matched worker `{}` on more than one claim with the same start; no claim was changed.",
            signal.worker_id
        ),
        // A refused heartbeat (stale generation, abandoned or reported
        // attempt) leaves the ledger as it was. It must not fall through to a
        // freeze: the worker is still running.
        Err(err) => eprintln!(
            "[agent-doc] worker `{}` is waiting on its own background work ({ids}); its claim was left unchanged: {err:#}",
            signal.worker_id
        ),
    }
    Ok(())
}

/// `#lostrowreportreopen`: the format is shared with the report path, which
/// reads the recorded hand-back back out of this freeze.
fn normal_end_reason(signal: &SubagentEnd) -> String {
    agent_doc_queue::queue_claim::subagent_end_freeze_reason(
        signal
            .last_message
            .as_deref()
            .or(signal.structured_reason.as_deref()),
    )
}

pub(crate) fn subagent_stop_from_payload(
    payload: &str,
) -> Result<(Value, Option<SubagentQuotaBlockApplied>)> {
    let value = match serde_json::from_str::<Value>(payload) {
        Ok(value) => value,
        Err(err) => {
            eprintln!(
                "[agent-doc] subagent-end hook payload is not JSON ({err}); allowing the stop."
            );
            return Ok((json!({}), None));
        }
    };
    let applied = observe_value(&value)?;
    let output = match &applied {
        Some(applied) => announced_hook_output(applied),
        None => json!({}),
    };
    Ok((output, applied))
}

pub fn handle_subagent_stop() -> Result<Option<SubagentQuotaBlockApplied>> {
    let payload = match super::read_stdin_payload() {
        Ok(payload) => payload,
        Err(err) => {
            eprintln!(
                "[agent-doc] subagent-end hook could not read its payload: {err:#}. Allowing the stop."
            );
            println!("{{}}");
            return Ok(None);
        }
    };
    let (output, applied) = match subagent_stop_from_payload(&payload) {
        Ok(result) => result,
        Err(err) => {
            eprintln!(
                "[agent-doc] subagent-end claim preservation failed: {err:#}. Allowing the stop."
            );
            (json!({}), None)
        }
    };
    println!("{}", serde_json::to_string(&output)?);
    Ok(applied)
}

/// `#subagentworkpool`: a coordinator that kills its own bound worker
/// (`kill_command_or_subagent`, `TaskStop`) stops it as surely as a
/// `SubagentStop` does, and Grok fires no `SubagentStop` for a kill. Freeze
/// that exact generation so the row stops reading 🚧 running and failed-
/// continue recovery owns it. Returns the frozen claim, or `None` when the
/// payload is not a worker kill or no bound attempt matches.
pub(crate) fn observe_worker_kill(
    value: &Value,
) -> Result<Option<agent_doc_queue::queue_claim::QueueClaim>> {
    let Some(kill) = agent_doc_harness::subagent_end::parse_worker_kill(value) else {
        return Ok(None);
    };
    let mut scan_paths = [kill.cwd.as_deref(), kill.workspace_root.as_deref()]
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    if let Ok(cwd) = std::env::current_dir() {
        scan_paths.push(cwd);
    }
    let preferred = kill
        .session_id
        .as_deref()
        .and_then(|session| session_doc(session, &scan_paths));
    let reason = format!(
        "the coordinator stopped worker `{}` with `{}` before it reported; no hand-back was captured",
        kill.worker_id, kill.tool
    );
    match apply_subagent_freeze_autodetect(
        &scan_paths,
        preferred.as_deref(),
        &kill.worker_id,
        &reason,
    )? {
        SubagentFreezeAutodetect::Applied(applied) => {
            if applied.announce {
                eprintln!(
                    "[agent-doc] froze generation {} of killed worker `{}`; its row is no longer running. Strike or release the row if its work moved elsewhere, or let the pool offer a fresh generation (#subagentworkpool).",
                    applied.claim.generation, kill.worker_id
                );
            }
            Ok(Some(applied.claim))
        }
        SubagentFreezeAutodetect::NoMatch => Ok(None),
        SubagentFreezeAutodetect::Ambiguous => {
            eprintln!(
                "[agent-doc] worker kill matched `{}` on more than one claim with the same start; no claim was changed.",
                kill.worker_id
            );
            Ok(None)
        }
    }
}

/// `agent-doc hook steering-post-tool-use`: record a worker kill, then run
/// mid-turn steering on the same payload. Never fails the tool call.
pub fn handle_post_tool_use() -> Result<()> {
    let payload = match super::read_stdin_payload() {
        Ok(payload) => payload,
        Err(err) => {
            eprintln!("[agent-doc] steering hook payload read failed: {err:#}");
            return Ok(());
        }
    };
    if let Ok(value) = serde_json::from_str::<Value>(&payload)
        && let Err(err) = observe_worker_kill(&value)
    {
        eprintln!("[agent-doc] worker-kill freeze failed: {err:#}. The claim was left unchanged.");
    }
    agent_doc_session_check_io::midturn_steering::handle_post_tool_use_payload(&payload)
}

pub(crate) fn announced_hook_output(applied: &SubagentQuotaBlockApplied) -> Value {
    subagent_stop_output(&quota_blocked_next_step(
        &applied.file.display().to_string(),
        &applied.claim,
    ))
}

fn subagent_stop_output(step: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "SubagentStop",
            "additionalContext": step,
        }
    })
}

fn worker_block(signal: &SubagentEnd, limit: &HarnessUsageLimit) -> WorkerQuotaBlock {
    WorkerQuotaBlock {
        harness: limit.harness.clone(),
        limit: limit.limit.clone(),
        evidence: limit.evidence.clone(),
        reset_hint: limit.reset_hint.clone(),
        worktree: signal.worktree.clone(),
        branch: signal.branch.clone(),
        blocked_at_secs: 0,
    }
}

fn scan_paths(signal: &SubagentEnd) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for path in [
        signal.cwd.as_deref(),
        signal.workspace_root.as_deref(),
        signal.transcript_path.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        paths.push(PathBuf::from(path));
    }
    if let Ok(cwd) = std::env::current_dir() {
        paths.push(cwd);
    }
    paths
}

fn preferred_session_doc(signal: &SubagentEnd, scan_paths: &[PathBuf]) -> Option<PathBuf> {
    let session = signal
        .parent_session_id
        .as_deref()
        .or(signal.session_id.as_deref())?;
    session_doc(session, scan_paths)
}

/// The session document the hook state binds `session` to.
fn session_doc(session: &str, scan_paths: &[PathBuf]) -> Option<PathBuf> {
    let mut roots = Vec::new();
    for path in scan_paths {
        for root in agent_doc_codex_hook_io::project_roots_for(path) {
            agent_doc_codex_hook_io::push_unique_root(&mut roots, root);
        }
    }
    let (_root, state) = agent_doc_codex_hook_io::load_state_any(&roots, session).ok()??;
    let path = PathBuf::from(state.doc_path);
    path.is_file().then_some(path)
}

fn read_transcript_tail(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TRANSCRIPT_TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    if start > 0
        && let Some(split) = buf.iter().position(|byte| *byte == b'\n')
    {
        buf.drain(..=split);
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dual_spelling_payload_without_a_bound_claim_allows_the_stop() {
        let payload = r#"{
            "hookEventName": "subagent_stop",
            "hook_event_name": "SubagentStop",
            "subagentId": "worker-sdk",
            "subagent_id": "worker-sdk",
            "subagentType": "general",
            "lastAssistantMessage": "Done.",
            "last_assistant_message": "Done."
        }"#;
        let (output, applied) = subagent_stop_from_payload(payload).unwrap();
        assert!(applied.is_none());
        assert_eq!(output, json!({}));
        assert!(output.get("decision").is_none());
    }

    #[test]
    fn a_still_running_child_is_recorded_as_a_nonterminal_wrapper_exit() {
        let signal = parse_subagent_end(&json!({
            "hook_event_name": "SubagentStop",
            "agent_id": "worker-sdk",
            "last_assistant_message": "Task task-mwbqehs0-m7oon3 is still running. Use /codex:status before continuing it."
        }))
        .unwrap();
        assert_eq!(
            normal_end_reason(&signal),
            "wrapper exited while a child task was still running: Task task-mwbqehs0-m7oon3 is still running. Use /codex:status before continuing it."
        );
    }

    #[test]
    fn a_subagent_end_freezes_the_bound_claim_before_the_parent_sees_the_handback() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(
            &doc,
            "# task\n\n<!-- agent:queue -->\n- finish sdk\n<!-- /agent:queue -->\n",
        )
        .unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "finish sdk", "subagent:sdk", 600)
                .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "finish sdk",
            "subagent:sdk",
            "worker-sdk",
            600,
            claim.generation,
        )
        .unwrap();

        let payload = json!({
            "hook_event_name": "SubagentStop",
            "agent_id": "worker-sdk",
            "last_assistant_message": "Task task-mwbqehs0-m7oon3 is still running. Use /codex:status before continuing it.",
            "cwd": dir.path(),
        })
        .to_string();
        let (output, quota) = subagent_stop_from_payload(&payload).unwrap();
        assert_eq!(output, json!({}));
        assert!(quota.is_none());

        let stored = agent_doc_queue_io::queue_claim::load_ledger(&doc).unwrap();
        let claim = &stored.claims[0];
        assert_eq!(claim.generation, 1);
        assert_eq!(claim.worker.as_ref().unwrap().worker_id, "worker-sdk");
        assert!(
            claim
                .frozen
                .as_ref()
                .unwrap()
                .reason
                .contains("child task was still running")
        );

        let rebound = agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "finish sdk",
            "subagent:sdk",
            "worker-sdk-resume",
            600,
            claim.generation,
        )
        .unwrap();
        assert_eq!(rebound.generation, claim.generation);
        assert_eq!(
            rebound.worker.as_ref().unwrap().worker_id,
            "worker-sdk-resume"
        );
        assert!(rebound.frozen.is_none());
    }

    /// `#subagentworkpool` (haiven-dev sdk-dev.md, 2026-12-11): the Grok
    /// coordinator killed two bound workers with `kill_command_or_subagent`
    /// after their work moved to another pull request. Grok fired only
    /// `PostToolUse`, never `SubagentStop`, so both rows read 🚧 running for an
    /// hour and survived the switch to Claude. The kill alone must freeze the
    /// killed worker's exact generation and leave every other worker running.
    #[test]
    fn a_grok_kill_of_a_bound_worker_freezes_its_claim() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(
            &doc,
            "# task\n\n<!-- agent:queue -->\n- move sdk-dev into a variable\n- rebase pull 491\n<!-- /agent:queue -->\n",
        )
        .unwrap();
        for (item, owner, worker) in [
            (
                "move sdk-dev into a variable",
                "subagent:promo",
                "01a2635f-ebf1",
            ),
            ("rebase pull 491", "subagent:rebase", "01a26365-a815"),
        ] {
            let (_, claim) =
                agent_doc_queue_io::queue_claim::claim(&doc, item, owner, 600).unwrap();
            agent_doc_queue_io::queue_claim::start_attempt(
                &doc,
                item,
                owner,
                worker,
                600,
                claim.generation,
            )
            .unwrap();
        }
        let kill = |task: &str, outcome: &str| {
            json!({
                "hookEventName": "post_tool_use",
                "hook_event_name": "PostToolUse",
                "sessionId": "grok-coordinator",
                "session_id": "grok-coordinator",
                "cwd": dir.path(),
                "workspaceRoot": dir.path(),
                "toolName": "kill_command_or_subagent",
                "tool_name": "kill_command_or_subagent",
                "toolInput": {"task_id": task},
                "tool_input": {"task_id": task},
                "toolResult": {"type": "KillTask", "Result": {"task_id": task, "outcome": outcome}},
                "tool_response": {"type": "KillTask", "Result": {"task_id": task, "outcome": outcome}},
            })
        };

        // A kill the harness reports as failed changes nothing.
        assert!(
            observe_worker_kill(&kill("01a2635f-ebf1", "not_found"))
                .unwrap()
                .is_none()
        );
        assert!(
            agent_doc_queue_io::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .iter()
                .all(|claim| claim.frozen.is_none())
        );

        let frozen = observe_worker_kill(&kill("01a2635f-ebf1", "killed"))
            .unwrap()
            .expect("the killed worker's claim is frozen");
        assert_eq!(frozen.owner, "subagent:promo");
        let stored = agent_doc_queue_io::queue_claim::load_ledger(&doc).unwrap();
        let by_owner = |owner: &str| {
            stored
                .claims
                .iter()
                .find(|claim| claim.owner == owner)
                .unwrap()
                .clone()
        };
        let killed = by_owner("subagent:promo");
        assert!(
            killed
                .frozen
                .as_ref()
                .expect("killed generation is frozen")
                .reason
                .contains("kill_command_or_subagent")
        );
        assert!(by_owner("subagent:rebase").frozen.is_none());
        // The killed row paints ⚠️, not 🚧; the live sibling keeps 🚧.
        let now = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let live = |_: &agent_doc_queue::queue_claim::QueueClaim| {
            agent_doc_queue::queue_claim::ClaimOwnerLiveness::Live
        };
        assert_eq!(
            killed.lifecycle_projection_marker(now, live),
            agent_doc_document::queue_projection::QueueLifecycleMarker::Lost
        );
        assert_eq!(
            by_owner("subagent:rebase").lifecycle_projection_marker(now, live),
            agent_doc_document::queue_projection::QueueLifecycleMarker::Running
        );

        // A repeated kill of the same worker stays idempotent.
        assert!(
            observe_worker_kill(&kill("01a2635f-ebf1", "killed"))
                .unwrap()
                .is_some()
        );
    }

    /// A started `#gh410`-shaped attempt plus the worker's transcript, in which
    /// it backgrounded `make tmux-ci` (task `b3rik1w2m`) before ending its turn.
    fn waiting_worker_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(
            &doc,
            "# task\n\n<!-- agent:queue -->\n- do [#gh410]\n<!-- /agent:queue -->\n",
        )
        .unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "do [#gh410]", "subagent:gh410", 7200)
                .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#gh410]",
            "subagent:gh410",
            "a5cfda4a2bfde1278",
            7200,
            claim.generation,
        )
        .unwrap();
        let transcript = dir.path().join("agent-a5cfda4a2bfde1278.jsonl");
        let lines = [
            json!({"type": "assistant", "message": {"role": "assistant", "content": [{
                "type": "tool_use", "id": "toolu_01XUSGotTNf2YYQWHiu2YCpW", "name": "Bash",
                "input": {"command": "make tmux-ci", "run_in_background": true}}]}}),
            json!({"type": "user", "message": {"role": "user", "content": [{
                "tool_use_id": "toolu_01XUSGotTNf2YYQWHiu2YCpW", "type": "tool_result",
                "content": "Command running in background with ID: b3rik1w2m."}]},
                "toolUseResult": {"stdout": "", "stderr": "", "interrupted": false,
                                  "backgroundTaskId": "b3rik1w2m"}}),
            json!({"type": "assistant", "message": {"role": "assistant", "content": [{
                "type": "text",
                "text": "The commit is in. Waiting on `make tmux-ci` before I push."}]}}),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&transcript, body + "\n").unwrap();
        (dir, doc, transcript)
    }

    /// The `SubagentStop` Claude Code sent when it told the coordinator
    /// `Agent "Fix agent-doc GH issue 410" is waiting on its own background work`.
    fn waiting_stop_payload(dir: &Path, transcript: &Path, in_flight: &[&str]) -> String {
        let tasks = in_flight
            .iter()
            .map(|id| {
                json!({"id": id, "type": "shell", "status": "running",
                             "description": "Run make tmux-ci in worktree",
                             "command": "make tmux-ci"})
            })
            .chain(std::iter::once(json!({
                "id": "a01da8a28a9c64248", "type": "subagent", "status": "running",
                "description": "a sibling worker", "agent_type": "general-purpose"})))
            .collect::<Vec<_>>();
        json!({
            "hook_event_name": "SubagentStop",
            "stop_hook_active": false,
            "agent_id": "a5cfda4a2bfde1278",
            "agent_type": "general-purpose",
            "agent_transcript_path": transcript,
            "last_assistant_message": "The commit is in. Waiting on `make tmux-ci` before I push.",
            "background_tasks": tasks,
            "session_crons": [],
            "cwd": dir,
        })
        .to_string()
    }

    fn only_claim(doc: &Path) -> agent_doc_queue::queue_claim::QueueClaim {
        agent_doc_queue_io::queue_claim::load_ledger(doc)
            .unwrap()
            .claims
            .into_iter()
            .next()
            .expect("claim")
    }

    /// `#waitingfreezelive`: a worker that ends its turn while its own
    /// background `make tmux-ci` runs is alive. The stop records a heartbeat;
    /// it does not freeze the attempt, fail its continue, or let recovery
    /// offer the row for a duplicate dispatch.
    #[test]
    fn a_stop_waiting_on_its_own_background_work_is_proof_of_life_not_a_freeze() {
        let (dir, doc, transcript) = waiting_worker_fixture();
        let payload = waiting_stop_payload(dir.path(), &transcript, &["b3rik1w2m"]);
        let (output, quota) = subagent_stop_from_payload(&payload).unwrap();
        assert_eq!(output, json!({}));
        assert!(quota.is_none());

        let claim = only_claim(&doc);
        assert!(claim.frozen.is_none(), "{claim:#?}");
        assert_eq!(
            claim.state,
            agent_doc_queue::queue_claim::QueueClaimState::Running
        );
        assert_eq!(claim.generation, 1);
        assert!(claim.heartbeat_at_secs.is_some(), "{claim:#?}");

        let recovered =
            agent_doc_queue_io::lost_running::recover_lost_running_automatically(&doc, true)
                .unwrap();
        assert!(recovered.is_empty(), "{recovered:#?}");
        let claim = only_claim(&doc);
        assert!(claim.lost_continue.is_none(), "{claim:#?}");
        assert!(!agent_doc_queue::lost_running_recovery::retry_authorized(
            &claim
        ));
        assert!(claim.blocks_dispatch(agent_doc_queue_io::queue_claim::claim_clock_now_secs()));
    }

    /// `#parkedworkerstop` (GH #485, 2026-12-03): a worker ended its turn on a
    /// backgrounded CI wait ("Now waiting for the hosted `check` job ...").
    /// The proof of life kept its row `🚧`, and the coordinator's Stop hook
    /// ended the turn three times over it while no worker turn ran for over
    /// an hour. The stop must record the park, and the closeout gate must
    /// refuse with a continue of that exact worker until the coordinator
    /// continues it and refreshes the generation.
    #[test]
    fn a_waiting_stop_parks_the_worker_and_the_closeout_gate_owes_its_continue() {
        let (dir, doc, transcript) = waiting_worker_fixture();
        let payload = waiting_stop_payload(dir.path(), &transcript, &["b3rik1w2m"]);
        subagent_stop_from_payload(&payload).unwrap();

        let claim = only_claim(&doc);
        let parked = claim
            .parked_on_own_background_work()
            .unwrap_or_else(|| panic!("the waiting stop records a park: {claim:#?}"));
        assert_eq!(parked.task_ids, vec!["b3rik1w2m".to_string()]);

        let content = format!(
            "# task\n\n<!-- agent:queue -->\n- 🚧 [#subagent:gh410#{}] do [#gh410]\n<!-- /agent:queue -->\n",
            claim.generation
        );
        std::fs::write(&doc, &content).unwrap();
        let evidence = agent_doc_queue_io::transient_closeout::closeout_evidence(&doc, &content);
        let assessment =
            agent_doc_queue::transient_closeout::assess_transient_closeout(&content, &evidence)
                .unwrap();
        assert_eq!(assessment.debts.len(), 1, "{assessment:#?}");
        assert!(assessment.quiescent.is_empty(), "{assessment:#?}");
        let debt = &assessment.debts[0];
        assert!(debt.holds_turn_through_recursive_stop(), "{debt:#?}");
        assert_eq!(
            debt.continue_worker
                .as_ref()
                .map(|worker| worker.worker_id.as_str()),
            Some("a5cfda4a2bfde1278")
        );
        let failure =
            agent_doc_queue::transient_closeout::normal_closeout_failure_for(&assessment).unwrap();
        assert!(failure.contains("#parkedworkerstop"), "{failure}");
        assert!(
            failure.contains("`SendMessage` to `a5cfda4a2bfde1278`"),
            "{failure}"
        );
        assert!(failure.contains("in the foreground"), "{failure}");

        // The coordinator continued the worker and refreshed its generation:
        // a worker turn runs again, so the row waits on a live claim.
        agent_doc_queue_io::queue_claim::refresh_attempt(
            &doc,
            "do [#gh410]",
            "subagent:gh410",
            7200,
            Some(claim.generation),
        )
        .unwrap();
        assert!(only_claim(&doc).parked.is_none());
        let evidence = agent_doc_queue_io::transient_closeout::closeout_evidence(&doc, &content);
        let assessment =
            agent_doc_queue::transient_closeout::assess_transient_closeout(&content, &evidence)
                .unwrap();
        assert!(assessment.debts.is_empty(), "{assessment:#?}");
        assert_eq!(assessment.quiescent.len(), 1, "{assessment:#?}");
    }

    /// `#childagentlive` (haiven-dev sdk-dev.md, 2026-12-11, #q-00e7f04f1177):
    /// two `#adversarial` workers ran at once. Each started its reviewer or
    /// fixer as a nested `Agent` (always async from a Claude Code subagent),
    /// polled it until the 180s subagent Bash cap moved the poll to the
    /// background, and ended its turn. Claude Code reported both as "waiting
    /// on its own background work", agent-doc parked both, and the closeout
    /// gate refused the coordinator's turn over them, although each nested
    /// agent was still running and Claude Code resumed each worker when its
    /// child stopped. A stop on a running nested agent must not park the
    /// worker, so the gate waits on both live claims instead of owing
    /// continues; it must also clear a park an earlier stop recorded.
    #[test]
    fn two_workers_waiting_on_running_nested_agents_are_live_not_parked() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("sdk-dev.md");
        std::fs::write(
            &doc,
            "# sdk\n\n<!-- agent:queue -->\n- do [#relcut]\n- do [#cliimport]\n<!-- /agent:queue -->\n",
        )
        .unwrap();
        // (item, owner, worker id, nested agent id, moved poll id)
        let workers = [
            (
                "do [#relcut]",
                "subagent:relcut-carryover",
                "a1a2bfdbef3762a54",
                "a6d38c410c5296965",
                "bhhae1xei",
            ),
            (
                "do [#cliimport]",
                "subagent:cli-config-import",
                "aa9f0134c0159b021",
                "a0c1d2e3f4a5b6c7d",
                "bfckkdoyf",
            ),
        ];
        let mut generations = Vec::new();
        for (item, owner, worker, _, _) in workers {
            let (_, claim) =
                agent_doc_queue_io::queue_claim::claim(&doc, item, owner, 7200).unwrap();
            agent_doc_queue_io::queue_claim::start_attempt(
                &doc,
                item,
                owner,
                worker,
                7200,
                claim.generation,
            )
            .unwrap();
            generations.push(claim.generation);
        }
        let stop = |worker: &str, agent: &str, poll: &str, in_flight: &[&str]| {
            let transcript = dir.path().join(format!("agent-{worker}.jsonl"));
            let lines = [
                json!({"type": "user", "toolUseResult": {
                    "isAsync": true, "status": "async_launched", "agentId": agent,
                    "description": "Independent review cycle 2"}}),
                json!({"type": "user", "toolUseResult": {
                    "stdout": "", "stderr": "", "interrupted": false,
                    "backgroundTaskId": poll, "timedOutAfterMs": 180000,
                    "subagentCapApplied": true}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{
                    "type": "text", "text": "Waiting for reviewer cycle 2 to finish."}]}}),
            ];
            let body = lines
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(&transcript, body + "\n").unwrap();
            // Session-wide and unowned: the sibling worker is listed too.
            let tasks = in_flight
                .iter()
                .map(|id| json!({"id": id, "status": "running"}))
                .collect::<Vec<_>>();
            json!({
                "hook_event_name": "SubagentStop",
                "agent_id": worker,
                "agent_type": "general-purpose",
                "agent_transcript_path": transcript,
                "last_assistant_message": "Waiting for reviewer cycle 2 to finish.",
                "background_tasks": tasks,
                "cwd": dir.path(),
            })
            .to_string()
        };
        let claim_of = |owner: &str| {
            agent_doc_queue_io::queue_claim::load_ledger(&doc)
                .unwrap()
                .claims
                .into_iter()
                .find(|claim| claim.owner == owner)
                .expect("claim")
        };

        // An earlier stop of the first worker while only its poll was in
        // flight (no running agent turn) parked it (`#parkedworkerstop`).
        let (_, owner, worker, agent, poll) = workers[0];
        subagent_stop_from_payload(&stop(worker, agent, poll, &[poll, workers[1].2])).unwrap();
        assert!(claim_of(owner).parked_on_own_background_work().is_some());

        for (index, (_, owner, worker, agent, poll)) in workers.into_iter().enumerate() {
            let sibling = workers[1 - index].2;
            let (output, quota) =
                subagent_stop_from_payload(&stop(worker, agent, poll, &[agent, poll, sibling]))
                    .unwrap();
            assert_eq!(output, json!({}));
            assert!(quota.is_none());
            let claim = claim_of(owner);
            assert!(claim.frozen.is_none(), "{claim:#?}");
            assert!(
                claim.parked_on_own_background_work().is_none(),
                "a worker waiting on a running nested agent is live: {claim:#?}"
            );
            assert_eq!(
                claim.state,
                agent_doc_queue::queue_claim::QueueClaimState::Running
            );
            assert!(claim.heartbeat_at_secs.is_some(), "{claim:#?}");
        }

        let content = format!(
            "# sdk\n\n<!-- agent:queue -->\n- 🚧 [#subagent:relcut-carryover#{}] do [#relcut]\n- 🚧 [#subagent:cli-config-import#{}] do [#cliimport]\n<!-- /agent:queue -->\n",
            generations[0], generations[1]
        );
        std::fs::write(&doc, &content).unwrap();
        let evidence = agent_doc_queue_io::transient_closeout::closeout_evidence(&doc, &content);
        let assessment =
            agent_doc_queue::transient_closeout::assess_transient_closeout(&content, &evidence)
                .unwrap();
        assert!(assessment.debts.is_empty(), "{assessment:#?}");
        assert_eq!(assessment.quiescent.len(), 2, "{assessment:#?}");
        assert!(
            agent_doc_queue::transient_closeout::normal_closeout_failure_for(&assessment).is_none()
        );
    }

    /// The 2026-11-13 ledger: an older hook froze the waiting worker and the
    /// next recovery pass failed its continue ("harness freeze worker is
    /// gone"). The worker's next waiting stop is proof of life and clears both.
    #[test]
    fn a_later_waiting_stop_clears_a_freeze_an_earlier_stop_recorded() {
        let (dir, doc, transcript) = waiting_worker_fixture();
        agent_doc_queue_io::queue_claim::freeze_attempt(
            &doc,
            "do [#gh410]",
            Some(1),
            "subagent ended before coordinator integration: The commit is in. Waiting on `make tmux-ci` before I push.",
        )
        .unwrap();
        agent_doc_queue_io::lost_running::recover_lost_running_automatically(&doc, true).unwrap();
        let frozen = only_claim(&doc);
        assert!(frozen.frozen.is_some());
        // `#finishedheadrefill`: the stop recorded a hand-back, so the attempt
        // is report-owed. Recovery neither fails its continue nor authorizes
        // a duplicate generation while the worker may still be running.
        assert!(frozen.lost_continue.is_none(), "{frozen:#?}");
        assert!(agent_doc_queue::lost_running_recovery::report_owed(&frozen));
        assert!(!agent_doc_queue::lost_running_recovery::retry_authorized(
            &frozen
        ));

        let payload = waiting_stop_payload(dir.path(), &transcript, &["b3rik1w2m"]);
        subagent_stop_from_payload(&payload).unwrap();
        let claim = only_claim(&doc);
        assert!(claim.frozen.is_none(), "{claim:#?}");
        assert!(claim.lost_continue.is_none(), "{claim:#?}");
        assert_eq!(claim.generation, 1);
        assert!(!agent_doc_queue::lost_running_recovery::retry_authorized(
            &claim
        ));
    }

    /// Only the worker's own work counts: the payload lists every in-flight
    /// task in the session. With none of its own left, the stop still freezes.
    #[test]
    fn a_stop_with_only_other_workers_background_work_still_freezes() {
        let (dir, doc, transcript) = waiting_worker_fixture();
        let payload = waiting_stop_payload(dir.path(), &transcript, &[]);
        subagent_stop_from_payload(&payload).unwrap();
        let claim = only_claim(&doc);
        assert!(
            claim
                .frozen
                .as_ref()
                .unwrap()
                .reason
                .starts_with("subagent ended before coordinator integration"),
            "{claim:#?}"
        );
    }

    /// The parent's `transcript_path` launched this very worker as an async
    /// agent, and the harness lists that worker in flight. Without the
    /// worker's own transcript nothing attributes background work to it.
    #[test]
    fn the_parent_transcript_never_proves_the_worker_alive() {
        let (dir, doc, _) = waiting_worker_fixture();
        let parent = dir.path().join("parent.jsonl");
        std::fs::write(
            &parent,
            json!({"type": "user", "toolUseResult": {
                "isAsync": true, "status": "async_launched", "agentId": "a5cfda4a2bfde1278"}})
            .to_string()
                + "\n",
        )
        .unwrap();
        let payload = json!({
            "hook_event_name": "SubagentStop",
            "agent_id": "a5cfda4a2bfde1278",
            "agent_transcript_path": "",
            "transcript_path": parent,
            "last_assistant_message": "Done.",
            "background_tasks": [{"id": "a5cfda4a2bfde1278", "type": "subagent",
                                  "status": "running", "description": "Fix #410"}],
            "cwd": dir.path(),
        })
        .to_string();
        subagent_stop_from_payload(&payload).unwrap();
        assert!(only_claim(&doc).frozen.is_some());
    }

    #[test]
    fn a_limit_with_no_matching_claim_still_allows_the_stop() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".agent-doc")).unwrap();
        let payload = serde_json::json!({
            "hook_event_name": "SubagentStop",
            "agent_id": "worker-sdk",
            "last_assistant_message": "You've hit your session limit · resets 9pm",
            "cwd": dir.path(),
        })
        .to_string();
        let (output, applied) = subagent_stop_from_payload(&payload).unwrap();
        assert!(applied.is_none());
        assert_eq!(output, json!({}));
    }
}
