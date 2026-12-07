//! Recover queue dispatch reservations after the coordinator switches harness.
//!
//! The document's resolved harness and the old process lifecycle select the
//! candidates. Durable reservation and optional harness history provide the
//! evidence. The claim ledger compares the exact prior attempt before applying
//! the handoff; unsupported or uncertain evidence leaves the reservation held.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

use agent_doc_queue::queue_claim::{ClaimOwnerLiveness, OwnerSessionEndReason, QueueClaim};
use agent_doc_queue::worker_quota::{WORKER_HARNESS_NAMES, quota_harness_key};
use serde_json::Value;

const MAX_SESSION_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoLaunch {
    ReservationNotIssued,
    ClosedClaudeTranscript,
}

impl NoLaunch {
    pub(crate) fn evidence(self) -> &'static str {
        match self {
            Self::ReservationNotIssued => {
                "The prior coordinator ended before reserving a worker spawn."
            }
            Self::ClosedClaudeTranscript => {
                "The prior Claude coordinator exited and its retained session records cover the claim without a worker launch."
            }
        }
    }
}

pub(crate) fn recover(file: &Path, content: &str) -> anyhow::Result<()> {
    recover_with_history(file, content, locate_claude_history)
}

fn recover_with_history(
    file: &Path,
    content: &str,
    load_history: impl Fn(&str) -> Option<ClaudeSpawnHistory>,
) -> anyhow::Result<()> {
    let Some(next_harness) = agent_doc_frontmatter::frontmatter::parse(content)?
        .0
        .agent
        .map(|harness| quota_harness_key(&harness))
        .filter(|harness| WORKER_HARNESS_NAMES.contains(&harness.as_str()))
    else {
        return Ok(());
    };
    let mut history = HashMap::new();
    let mut evidence = Vec::new();
    for claim in crate::queue_claim::active_claims_for_content(file, content)? {
        let Some(owner) = claim.owner_session.as_ref() else {
            continue;
        };
        let Some(old_harness) = owner.harness.as_deref().map(quota_harness_key) else {
            continue;
        };
        if old_harness == next_harness || !dispatch_is_unbound(&claim) {
            continue;
        }
        let ClaimOwnerLiveness::Ended(reason) =
            crate::queue_claim::claim_owner_liveness(file, &claim)
        else {
            continue;
        };
        let proof = if claim.native_spawn_pending == Some(false) {
            Some(NoLaunch::ReservationNotIssued)
        } else if old_harness == "claude"
            && reason == OwnerSessionEndReason::OwnerProcessExited
            && claim.native_spawn_pending == Some(true)
            && claim
                .dispatch_policy
                .as_ref()
                .and_then(|policy| policy.harness.as_deref())
                .is_none_or(|harness| quota_harness_key(harness) == "claude")
            && let Some(session_id) = owner.session_id.as_deref()
        {
            history
                .entry(session_id.to_string())
                .or_insert_with(|| load_history(session_id))
                .as_ref()
                .filter(|scan| scan.proves_no_launch(claim.claimed_at_secs))
                .map(|_| NoLaunch::ClosedClaudeTranscript)
        } else {
            None
        };
        if let Some(proof) = proof {
            evidence.push((claim, proof));
        }
    }
    crate::queue_claim::apply_dispatch_takeover(file, content, &evidence)?;
    Ok(())
}

pub(crate) fn dispatch_is_unbound(claim: &QueueClaim) -> bool {
    use agent_doc_queue::queue_claim::QueueClaimState::{Claimed, Lost};

    claim.generation != 0
        && claim.worker.is_none()
        && (claim.state == Claimed || (claim.state == Lost && claim.lost_from == Some(Claimed)))
        && !claim.replacement_pending()
}

#[derive(Debug, Default)]
struct ClaudeSpawnHistory {
    first_record_at: Option<u64>,
    last_record_at: Option<u64>,
    last_possible_launch_at: Option<u64>,
}

impl ClaudeSpawnHistory {
    fn proves_no_launch(&self, claimed_at: u64) -> bool {
        self.first_record_at
            .is_some_and(|first| first <= claimed_at)
            && self.last_record_at.is_some_and(|last| last > claimed_at)
            && self
                .last_possible_launch_at
                .is_none_or(|launch| launch < claimed_at)
    }
}

fn locate_claude_history(session_id: &str) -> Option<ClaudeSpawnHistory> {
    if session_id.is_empty()
        || !session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".claude")))?;
    let name = format!("{session_id}.jsonl");
    let mut transcript = None;
    for project in fs::read_dir(config.join("projects")).ok()? {
        let project = project.ok()?.path();
        let path = project.join(&name);
        if !path.is_file() {
            continue;
        }
        if transcript.is_some() {
            return None;
        }
        // A side transcript can exist even if the parent was killed before
        // flushing the Agent result or Agent tool call into its main history.
        let children = project.join(session_id).join("subagents");
        match fs::read_dir(children) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    return None;
                }
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return None,
            _ => {}
        }
        transcript = Some(path);
    }
    let transcript = fs::File::open(transcript?).ok()?;
    if transcript.metadata().ok()?.len() > MAX_SESSION_BYTES {
        return None;
    }
    read_claude_history(BufReader::new(transcript), session_id)
}

fn read_claude_history(mut reader: impl BufRead, session_id: &str) -> Option<ClaudeSpawnHistory> {
    let mut history = ClaudeSpawnHistory::default();
    let mut line = String::new();
    while reader.read_line(&mut line).ok()? != 0 {
        // A torn final record cannot provide trustworthy absence evidence.
        if !line.ends_with('\n') {
            return None;
        }
        let entry = serde_json::from_str::<Value>(&line).ok()?;
        line.clear();
        if !entry.is_object() {
            return None;
        }
        if !matches!(entry["type"].as_str(), Some("user" | "assistant"))
            || entry["isSidechain"].as_bool() == Some(true)
        {
            continue;
        }
        if entry["sessionId"].as_str()? != session_id {
            return None;
        }
        let timestamp = entry["timestamp"].as_str()?;
        let whole_seconds = timestamp
            .split_once('.')
            .map_or(timestamp, |(whole, _)| whole);
        let at = agent_doc_log_time::parse_log_timestamp(whole_seconds)?;
        history.first_record_at = Some(history.first_record_at.map_or(at, |first| first.min(at)));
        history.last_record_at = Some(history.last_record_at.map_or(at, |last| last.max(at)));
        if entry["type"].as_str() == Some("assistant")
            && entry["message"]["content"]
                .as_array()?
                .iter()
                .any(is_spawn_call)
        {
            history.last_possible_launch_at = Some(
                history
                    .last_possible_launch_at
                    .map_or(at, |last| last.max(at)),
            );
        }
    }
    Some(history)
}

fn is_spawn_call(block: &Value) -> bool {
    if block["type"].as_str() != Some("tool_use") {
        return false;
    }
    match block["name"].as_str() {
        Some("Agent" | "Task") => true,
        Some("Bash") => block["input"]["command"]
            .as_str()
            .is_none_or(|command| command.contains("queue") && command.contains("launch")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_doc_queue::queue_claim::{ClaimOwnerSession, QueueClaimState};
    use serde_json::json;
    use std::io::Cursor;

    const SESSION: &str = "claude-session";
    const BEFORE: u64 = 100;
    const CLAIMED_AT: u64 = 101;
    const AFTER: u64 = 102;

    fn record(at: u64, tool: Option<Value>) -> Value {
        json!({
            "type": "assistant", "sessionId": SESSION, "timestamp": format!("{at}"),
            "message": {"content": tool.into_iter().collect::<Vec<_>>()},
        })
    }

    fn history(records: &[Value]) -> String {
        records.iter().map(|record| format!("{record}\n")).collect()
    }

    fn prove(transcript: &str) -> bool {
        read_claude_history(Cursor::new(transcript), SESSION)
            .is_some_and(|history| history.proves_no_launch(CLAIMED_AT))
    }

    #[test]
    fn a_complete_closed_session_spans_the_reservation_without_a_spawn() {
        let old_spawn = json!({"type": "tool_use", "name": "Agent"});
        let reserved = json!({"type": "tool_use", "name": "Bash",
            "input": {"command": "agent-doc queue brief task.md --item demo --reserve-spawn 1"}});
        assert!(prove(&history(&[
            record(BEFORE, Some(old_spawn)),
            record(AFTER, Some(reserved))
        ])));
        assert!(!prove(&history(&[record(AFTER, None)])));
        assert!(!prove(&history(&[record(BEFORE, None)])));
        assert!(!prove(
            history(&[record(BEFORE, None), record(AFTER, None)]).trim_end()
        ));
    }

    #[test]
    fn native_and_headless_dispatches_keep_the_generation_held() {
        for launch in [
            json!({"type": "tool_use", "name": "Agent"}),
            json!({"type": "tool_use", "name": "Task"}),
            json!({"type": "tool_use", "name": "Bash",
                "input": {"command": "agent-doc queue launch task.md --item demo"}}),
        ] {
            assert!(!prove(&history(&[
                record(BEFORE, None),
                record(CLAIMED_AT, Some(launch)),
                record(AFTER, None),
            ])));
        }
    }

    #[test]
    fn a_replacement_harness_can_claim_only_work_proven_unlaunched() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join(".agent-doc")).unwrap();
        let file = directory.path().join("task.md");
        let old_content = "---\nagent: claude\n---\n<!-- agent:run subagents=8 -->\n- reserved\n- ambiguous\n- bound\n- unopened\n- live owner\n<!-- /agent:run -->\n";
        fs::write(&file, old_content).unwrap();
        let old_session = |session_id| {
            Some(ClaimOwnerSession {
                harness: Some("claude".into()),
                session_id: Some(session_id),
                pid: Some(0),
                pane: None,
            })
        };
        let _clock = crate::queue_claim::pin_claim_clock_for_current_thread(CLAIMED_AT);
        let old_claim = |item, session_id: &str| {
            crate::queue_claim::claim_with_session(
                &file,
                item,
                "subagent:claude",
                60,
                old_session(session_id.to_string()),
            )
            .unwrap()
            .1
        };
        for claim in [
            old_claim("reserved", SESSION),
            old_claim("ambiguous", "unknown"),
        ] {
            assert!(crate::queue_claim::reserve_native_spawn(&file, &claim).unwrap());
        }
        let bound = old_claim("bound", SESSION);
        crate::queue_claim::start_attempt_with_owner_session(
            &file,
            "bound",
            &bound.owner,
            "worker-1",
            60,
            bound.generation,
            old_session(SESSION.to_string()),
        )
        .unwrap();
        old_claim("unopened", SESSION);
        crate::queue_claim::claim_with_session(
            &file,
            "live owner",
            "subagent:still-running",
            60,
            Some(ClaimOwnerSession {
                pid: Some(std::process::id()),
                ..old_session(SESSION.to_string()).unwrap()
            }),
        )
        .unwrap();
        let transcript = history(&[record(BEFORE, None), record(AFTER, None)]);
        let load = |session_id: &str| {
            (session_id == SESSION)
                .then(|| read_claude_history(Cursor::new(&transcript), session_id))
                .flatten()
        };
        recover_with_history(&file, old_content, load).unwrap();
        assert_eq!(
            crate::queue_claim::active_claims_for_content(&file, old_content)
                .unwrap()
                .len(),
            5
        );

        let new_content = old_content.replace("agent: claude", "agent: codex");
        fs::write(&file, &new_content).unwrap();
        recover_with_history(&file, &new_content, load).unwrap();
        recover_with_history(&file, &new_content, load).unwrap();
        let active = crate::queue_claim::active_claims_for_content(&file, &new_content).unwrap();
        assert_eq!(active.len(), 3);
        assert!(active.iter().any(|claim| claim.item_text == "live owner"));
        let ambiguous = active
            .iter()
            .find(|claim| claim.item_text == "ambiguous")
            .unwrap();
        assert!(ambiguous.native_spawn_result_required());
        let bound = active
            .iter()
            .find(|claim| claim.item_text == "bound")
            .unwrap();
        assert_eq!(bound.state, QueueClaimState::Running);
        assert_eq!(bound.worker.as_ref().unwrap().worker_id, "worker-1");
        let offered =
            crate::subagent_dispatch::pending_subagent_dispatch_for_content(&file, &new_content)
                .unwrap();
        assert_eq!(offered, ["reserved", "unopened"]);
        for item in ["reserved", "unopened"] {
            let new = crate::queue_claim::claim_with_session(
                &file,
                item,
                "subagent:codex",
                60,
                Some(ClaimOwnerSession {
                    harness: Some("codex".into()),
                    session_id: Some("new-owner".into()),
                    ..ClaimOwnerSession::default()
                }),
            )
            .unwrap()
            .1;
            assert_eq!(new.generation, 2);
        }
    }
}
