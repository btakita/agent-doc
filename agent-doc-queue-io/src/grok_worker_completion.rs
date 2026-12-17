//! Read exact native Grok worker history through the coordinator's retained
//! subagent store. The claim remains the lifecycle authority; a native result
//! is an observation for the existing response-evidence projection.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use agent_doc_harness::usage_limit::worker_handback_usage_limit;

use agent_doc_queue::queue_claim::{
    QueueClaim, QueueClaimState, SUBAGENT_END_HANDBACK_REASON_PREFIX, hand_back_defers_result,
    hand_back_matches_recorded_end, subagent_end_freeze_reason,
};
use agent_doc_queue::subagent_brief::SUBAGENT_PREAMBLE_MARKER;
use agent_doc_queue::worker_quota::WorkerQuotaBlock;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::HistoryResponse;

const MAX_ARTIFACT_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Deserialize)]
struct NativeWorker {
    subagent_id: String,
    parent_session_id: String,
    child_session_id: String,
    prompt: String,
    status: String,
    started_at: String,
    completed_at: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct NativeOutput {
    schema_version: u32,
    output: String,
}

pub(super) fn recover(
    sessions: &Path,
    claim: &QueueClaim,
    parent_id: &str,
    worker_id: &str,
) -> HistoryResponse {
    use HistoryResponse::{Ambiguous, Missing, Recovered, ScopeMismatch, Unsupported};

    if claim.generation == 0
        || !super::codex_thread_id_is_safe(parent_id)
        || !super::codex_thread_id_is_safe(worker_id)
    {
        return Unsupported;
    }
    let Some(mut candidates) = native_worker_dirs(sessions, parent_id, worker_id) else {
        return Missing;
    };
    let Some(path) = candidates.next() else {
        return Missing;
    };
    let terminal = |path: &Path| {
        let (meta, bytes) = read_json::<NativeWorker>(&path.join("meta.json"))?;
        (meta.parent_session_id == parent_id
            && meta.subagent_id == worker_id
            && meta.child_session_id == worker_id
            && meta.status == "completed"
            && terminal_for_attempt(&meta, claim.claimed_at_secs))
        .then_some((meta, bytes))
    };
    let retained = terminal(&path);
    if let Some(other) = candidates.next() {
        let has_terminal = retained.is_some()
            || terminal(&other).is_some()
            || candidates.any(|path| terminal(&path).is_some());
        return if has_terminal { Ambiguous } else { Missing };
    }
    let Some((meta, metadata_bytes)) = retained else {
        return Missing;
    };
    let Some(item) = dispatched_item(&meta.prompt) else {
        // A prose summary or a reference to a detached prompt file is not a
        // durable attestation of the prompt Grok actually received.
        return Unsupported;
    };
    if item != claim.item_text.trim_end() {
        return ScopeMismatch;
    }
    let Some((output, _)) = read_json::<NativeOutput>(&path.join("output.json")) else {
        return Missing;
    };
    if output.schema_version != 1
        || output.output.trim().is_empty()
        || hand_back_defers_result(&output.output)
        || !subagent_end_freeze_reason(Some(&output.output))
            .starts_with(SUBAGENT_END_HANDBACK_REASON_PREFIX)
        || claim
            .ended_hand_back_owed()
            .is_some_and(|excerpt| !hand_back_matches_recorded_end(excerpt, &output.output))
        || read_artifact(&path.join("meta.json")).as_deref() != Some(metadata_bytes.as_slice())
    {
        return Missing;
    }
    Recovered(output.output)
}

fn native_worker_dirs(
    sessions: &Path,
    parent_id: &str,
    worker_id: &str,
) -> Option<impl Iterator<Item = PathBuf>> {
    let workspaces = fs::read_dir(sessions).ok()?;
    // Grok partitions sessions by workspace. Look only under the bound parent.
    Some(workspaces.filter_map(move |workspace| {
        let workspace = workspace.ok()?;
        if !workspace.file_type().ok()?.is_dir() {
            return None;
        }
        let parent = workspace.path().join(parent_id);
        let subagents = parent.join("subagents");
        let worker = subagents.join(worker_id);
        (is_directory(&parent) && is_directory(&subagents) && is_directory(&worker))
            .then_some(worker)
    }))
}

/// Recover an exact quota failure from Grok's own terminal metadata. The
/// worker may have stopped before its Stop or SubagentStop hook reached us.
fn quota_failure(sessions: &Path, claim: &QueueClaim) -> Option<WorkerQuotaBlock> {
    if claim.generation == 0
        || !matches!(
            claim.state,
            QueueClaimState::Running | QueueClaimState::Lost
        )
        || claim.frozen.is_some()
        || claim.ended_hand_back_owed().is_some()
    {
        return None;
    }
    let owner = claim.owner_session.as_ref()?;
    if !matches!(owner.harness.as_deref(), Some("grok" | "grok-build")) {
        return None;
    }
    let parent_id = owner.session_id.as_deref()?;
    let worker = claim.worker.as_ref()?;
    let worker_id = &worker.worker_id;
    if !super::codex_thread_id_is_safe(parent_id) || !super::codex_thread_id_is_safe(worker_id) {
        return None;
    }
    let mut candidates = native_worker_dirs(sessions, parent_id, worker_id)?;
    let path = candidates.next()?.join("meta.json");
    if candidates.next().is_some() {
        return None;
    }
    let (meta, _) = read_json::<NativeWorker>(&path)?;
    let ended = meta.completed_at.as_deref().and_then(grok_timestamp)?;
    if meta.parent_session_id != parent_id
        || meta.child_session_id != *worker_id
        || meta.subagent_id != *worker_id
        || meta.status != "failed"
        || !terminal_for_attempt(&meta, claim.claimed_at_secs)
        || ended
            < claim
                .heartbeat_at_secs
                .unwrap_or(worker.started_at_secs)
                .max(worker.started_at_secs)
    {
        return None;
    }
    let item = dispatched_item(&meta.prompt)?;
    let known_item = item == claim.item_text.trim_end()
        || (claim.followed_generation == claim.generation
            && claim
                .followed_from
                .iter()
                .any(|text| item == text.trim_end()));
    if !known_item {
        return None;
    }
    let error = meta.error.as_deref()?;
    let payload = error.strip_prefix("Session error: Internal error: ")?;
    let payload: serde_json::Value = serde_json::from_str(payload).ok()?;
    let status = payload.get("http_status")?.as_u64()?;
    if !matches!(status, 402 | 429) {
        return None;
    }
    let message = payload.get("message")?.as_str()?;
    let status_prefix = format!("API error (status {status} ");
    let (_, notice) = message
        .strip_prefix(&status_prefix)?
        .split_once("): Grok Build ")?;
    let limit = worker_handback_usage_limit(&format!("Grok Build: {notice}"))?;
    Some(WorkerQuotaBlock {
        harness: limit.harness,
        limit: limit.limit,
        evidence: limit.evidence,
        reset_hint: limit.reset_hint,
        worktree: None,
        branch: None,
        blocked_at_secs: ended,
    })
}

/// Settle recovered quota evidence at the existing pool-maintenance boundary,
/// before lost-attempt recovery or another Grok dispatch can take the slot.
pub(crate) fn reconcile_quota_failures(file: &Path, content: &str) -> anyhow::Result<()> {
    let Some(home) = std::env::var_os("GROK_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".grok")))
    else {
        return Ok(());
    };
    reconcile_quota_failures_in(&home.join("sessions"), file, content)
}

fn reconcile_quota_failures_in(sessions: &Path, file: &Path, content: &str) -> anyhow::Result<()> {
    let claims = crate::queue_claim::claim_states_for_content(file, content)?;
    for claim in claims {
        let Some(block) = quota_failure(sessions, &claim) else {
            continue;
        };
        let applied = crate::queue_claim::mutate_ledger(file, |ledger| {
            // A resumed or replacement worker may have advanced while the
            // native artifact was being read. Fence the effect on the same
            // claim, worker, and heartbeat as the observation.
            let mut matches = ledger
                .claims
                .iter()
                .filter(|current| current.identity == claim.identity);
            let Some(current) = matches.next().filter(|_| matches.next().is_none()) else {
                return Ok(None);
            };
            if current.generation != claim.generation
                || current.owner != claim.owner
                || current.worker != claim.worker
                || current.owner_session != claim.owner_session
                || current.heartbeat_at_secs != claim.heartbeat_at_secs
                || !matches!(
                    current.state,
                    QueueClaimState::Running | QueueClaimState::Lost
                )
                || current.frozen.is_some()
                || current.identity
                    != agent_doc_queue::queue_claim::claim_identity(&current.item_text)
            {
                return Ok(None);
            }
            let item = current.item_text.clone();
            Ok(Some(ledger.block_on_quota(
                &item,
                Some(claim.generation),
                block,
            )?))
        })?;
        if let Some(applied) = applied {
            crate::lifecycle_projection::project_after_transition(
                file,
                &applied.item_text,
                "grok_retained_quota_failure",
                crate::lifecycle_projection::LifecycleProjectionFallback::NextCycle,
            );
        }
    }
    Ok(())
}

fn is_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

fn read_artifact(path: &Path) -> Option<Vec<u8>> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_ARTIFACT_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_ARTIFACT_BYTES).then_some(bytes)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Option<(T, Vec<u8>)> {
    let bytes = read_artifact(path)?;
    let result = serde_json::from_slice(&bytes).ok()?;
    Some((result, bytes))
}

fn terminal_for_attempt(meta: &NativeWorker, claimed_at_secs: u64) -> bool {
    let Some(started_at) = grok_timestamp(&meta.started_at) else {
        return false;
    };
    meta.completed_at
        .as_deref()
        .and_then(grok_timestamp)
        .is_some_and(|completed_at| claimed_at_secs <= started_at && started_at <= completed_at)
}

fn grok_timestamp(timestamp: &str) -> Option<u64> {
    let utc = timestamp.strip_suffix('Z')?;
    let seconds = if let Some((seconds, fractional)) = utc.split_once('.') {
        if fractional.is_empty() || !fractional.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        seconds
    } else {
        utc
    };
    agent_doc_log_time::parse_log_timestamp(seconds)
}

fn dispatched_item(prompt: &str) -> Option<String> {
    let preamble = prompt.trim_start().strip_prefix(SUBAGENT_PREAMBLE_MARKER)?;
    // `#promptvector`: a nested leaf's work text uses the vector header. An
    // in-flight prompt that still says `verbatim` recovers the same way.
    let quoted = [
        "\nQueue item (full prompt vector):\n",
        "\nQueue item (verbatim):\n",
    ]
    .iter()
    .find_map(|header| preamble.split_once(header).map(|(_, rest)| rest))?;
    let item = quoted
        .lines()
        .map_while(|line| {
            if line == ">" {
                Some("")
            } else {
                line.strip_prefix("> ")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!item.trim().is_empty()).then_some(item)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_doc_queue::queue_claim::QueueClaimLedger;
    use serde_json::{Value, json};

    const PARENT: &str = "parent-session";
    const WORKER: &str = "worker-session";
    const ITEM: &str = "Review feature 12: #review";
    const RESPONSE: &str = "Reviewed the exact head.\n\nVerification is complete.";

    fn fixture(workspace: &Path, output: &str) -> (std::path::PathBuf, Value) {
        let dir = workspace.join(PARENT).join("subagents").join(WORKER);
        fs::create_dir_all(&dir).unwrap();
        let meta = json!({
            "subagent_id": WORKER,
            "parent_session_id": PARENT,
            "child_session_id": WORKER,
            "status": "completed",
            "started_at": "1970-01-01T00:00:12.412Z",
            "completed_at": "1970-01-01T00:00:20.509Z",
            "prompt": format!("{SUBAGENT_PREAMBLE_MARKER}\n\nQueue item (verbatim):\n> {ITEM}\n\nScope."),
        });
        fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
        fs::write(
            dir.join("output.json"),
            json!({"schema_version": 1, "output": output}).to_string(),
        )
        .unwrap();
        (dir, meta)
    }

    fn claim() -> QueueClaim {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(ITEM, "subagent:review", 10, 600);
        ledger.claims.remove(0)
    }

    #[test]
    fn a_retained_failed_grok_worker_reconciles_quota_without_the_stop_hook() {
        use agent_doc_queue::queue_claim::{ClaimOwnerSession, QueueWorkerBinding};

        let project = tempfile::tempdir().unwrap();
        fs::create_dir(project.path().join(".agent-doc")).unwrap();
        let file = project.path().join("work.md");
        let content =
            format!("<!-- agent:run id=main subagents -->\n- {ITEM}\n<!-- /agent:run -->\n");
        fs::write(&file, &content).unwrap();
        let mut claim = claim();
        claim.state = QueueClaimState::Running;
        claim.owner_session = Some(ClaimOwnerSession {
            harness: Some("grok".to_string()),
            session_id: Some(PARENT.to_string()),
            ..ClaimOwnerSession::default()
        });
        claim.worker = Some(QueueWorkerBinding {
            worker_id: WORKER.to_string(),
            started_at_secs: 13,
        });
        claim.heartbeat_at_secs = Some(13);
        // Admission later added an id, but Grok still holds the worker's
        // original dispatch text. The same generation owns that provenance.
        claim.item_text = format!("{ITEM} [#q-123456789abc]");
        claim.identity = agent_doc_queue::queue_claim::claim_identity(&claim.item_text);
        claim.followed_from = vec![ITEM.to_string()];
        claim.followed_generation = claim.generation;
        let content = content.replace(ITEM, &claim.item_text);
        fs::write(&file, &content).unwrap();
        crate::queue_claim::mutate_ledger(&file, |ledger| {
            ledger.claims.push(claim.clone());
            Ok(())
        })
        .unwrap();
        let sessions = tempfile::tempdir().unwrap();
        let (path, mut meta) = fixture(&sessions.path().join("workspace"), RESPONSE);
        meta["status"] = json!("failed");
        meta["error"] = json!(format!(
            "Session error: Internal error: {}",
            json!({"message":"API error (status 402 Payment Required): Grok Build usage balance exhausted", "http_status":402})
        ));
        fs::write(path.join("meta.json"), meta.to_string()).unwrap();
        assert!(quota_failure(sessions.path(), &claim).is_some());
        let mut later_heartbeat = claim.clone();
        later_heartbeat.heartbeat_at_secs = Some(21);
        assert!(quota_failure(sessions.path(), &later_heartbeat).is_none());
        let mut unrelated = claim.clone();
        unrelated.followed_from.clear();
        assert!(quota_failure(sessions.path(), &unrelated).is_none());

        reconcile_quota_failures_in(sessions.path(), &file, &content).unwrap();
        let ledger = crate::queue_claim::load_ledger(&file).unwrap();
        let persisted = &ledger.claims[0];
        assert_eq!(persisted.state, QueueClaimState::QuotaBlocked);
        assert_eq!(persisted.generation, claim.generation);
        assert_eq!(persisted.worker, claim.worker);
        let block = persisted.quota_block.as_ref().unwrap();
        assert_eq!(block.harness.as_deref(), Some("grok"));
        assert_eq!(block.limit, "usage balance");
        assert_eq!(block.blocked_at_secs, 20);
        reconcile_quota_failures_in(sessions.path(), &file, &content).unwrap();
        assert_eq!(crate::queue_claim::load_ledger(&file).unwrap(), ledger);
    }

    #[test]
    fn accepts_exact_completed_worker_from_the_claiming_grok_session() {
        let sessions = tempfile::tempdir().unwrap();
        let (path, mut meta) = fixture(&sessions.path().join("workspace"), RESPONSE);
        let claim = claim();
        let observe = || recover(sessions.path(), &claim, PARENT, WORKER);
        assert_eq!(observe(), HistoryResponse::Recovered(RESPONSE.to_string()));

        // The same native worker can be mistakenly registered against a leaf
        // with the same name under another parent.
        meta["prompt"] = json!(format!(
            "{SUBAGENT_PREAMBLE_MARKER}\n\nQueue item (verbatim):\n> Review feature 99: #review\n"
        ));
        fs::write(path.join("meta.json"), meta.to_string()).unwrap();
        assert_eq!(observe(), HistoryResponse::ScopeMismatch);

        meta["prompt"] = json!("Read the prompt from /tmp/brief.md.");
        fs::write(path.join("meta.json"), meta.to_string()).unwrap();
        assert_eq!(observe(), HistoryResponse::Unsupported);
    }

    /// `#promptvector`: the vector header is the work text. The same leaf under
    /// another parent is still a different claim.
    #[test]
    fn accepts_the_full_prompt_vector_header_and_rejects_another_parent() {
        let sessions = tempfile::tempdir().unwrap();
        let (path, mut meta) = fixture(&sessions.path().join("workspace"), RESPONSE);
        let claim = claim();
        let observe = || recover(sessions.path(), &claim, PARENT, WORKER);
        meta["prompt"] = json!(format!(
            "{SUBAGENT_PREAMBLE_MARKER}\n\nQueue item (full prompt vector):\n> {ITEM}\nThis text is the work for every harness.\n"
        ));
        fs::write(path.join("meta.json"), meta.to_string()).unwrap();
        assert_eq!(observe(), HistoryResponse::Recovered(RESPONSE.to_string()));

        meta["prompt"] = json!(format!(
            "{SUBAGENT_PREAMBLE_MARKER}\n\nQueue item (full prompt vector):\n> Review feature 99: #review\n"
        ));
        fs::write(path.join("meta.json"), meta.to_string()).unwrap();
        assert_eq!(observe(), HistoryResponse::ScopeMismatch);
    }

    #[test]
    fn refuses_nonterminal_stale_foreign_or_ambiguous_artifacts() {
        let sessions = tempfile::tempdir().unwrap();
        let (path, terminal) = fixture(&sessions.path().join("workspace-one"), RESPONSE);
        let claim = claim();
        let observe = || recover(sessions.path(), &claim, PARENT, WORKER);
        for (field, value) in [
            ("status", json!("running")),
            ("completed_at", Value::Null),
            ("started_at", json!("1970-01-01T00:00:09.423Z")),
            ("parent_session_id", json!("other-parent")),
            ("child_session_id", json!("other-worker")),
        ] {
            let mut wrong = terminal.clone();
            wrong[field] = value;
            fs::write(path.join("meta.json"), wrong.to_string()).unwrap();
            assert_eq!(observe(), HistoryResponse::Missing, "{field}");
        }
        fs::write(path.join("meta.json"), terminal.to_string()).unwrap();
        fixture(&sessions.path().join("workspace-two"), RESPONSE);
        assert_eq!(observe(), HistoryResponse::Ambiguous);
    }

    #[test]
    fn a_waiting_wrapper_is_not_a_worker_result() {
        let sessions = tempfile::tempdir().unwrap();
        fixture(
            &sessions.path().join("workspace"),
            "Task child-task is still running. Use /codex:status before continuing it.",
        );
        assert_eq!(
            recover(sessions.path(), &claim(), PARENT, WORKER),
            HistoryResponse::Missing
        );
    }
}
