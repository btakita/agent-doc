//! Load cycle facts and hand them to the behavior-contract checker.
//!
//! This module does not decide whether an obligation holds. It maps the
//! durable cycle into [`agent_doc_behavior_contract::CycleFacts`] and returns
//! the checker's verdict. A load error is an absent cycle, not a failure of
//! session-check.

use std::path::Path;

use agent_doc_behavior_contract::{
    CHECK_PERIOD_SECS, CheckContext, CycleFacts, Evaluation, SubagentLivenessFact,
};
use agent_doc_cycle_state_io::CycleState;

/// Once-per-period idle notice. `epoch` is the checker's delivery bucket.
pub struct IdleEnforcement {
    pub prompt: String,
    pub epoch: u64,
}

#[allow(clippy::too_many_arguments)] // focus, prompt text, and queue text stay separate arguments
pub fn review_document(
    file: &Path,
    harness: &str,
    at_boundary: bool,
    tool_just_ran: bool,
    inflight: u64,
    focus_task_id: Option<&str>,
    prompt_text: Option<&str>,
    queue_text: Option<&str>,
) -> Evaluation {
    let now_secs = unix_now_secs();
    let cycle = agent_doc_cycle_state_io::load(file)
        .ok()
        .flatten()
        .map(|state| cycle_facts(&state, inflight, now_secs));
    let focus_task_id = agent_doc_behavior_contract::structured_focus_id(
        focus_task_id,
        prompt_text.unwrap_or(""),
        queue_text.unwrap_or(""),
    );
    agent_doc_behavior_contract::review(&CheckContext {
        harness: harness.to_string(),
        now_secs,
        at_boundary,
        tool_just_ran,
        inflight,
        focus_task_id,
        prompt_text: prompt_text.map(str::to_string),
        queue_text: queue_text.map(str::to_string),
        cycle,
        subagents: subagent_liveness_facts(file, now_secs),
    })
}

/// Print enforcement when a check failed. Never changes the session-check
/// exit code: a missing cycle is a hold, and this function returns nothing.
pub fn report(file: &Path) {
    let inflight = agent_doc_ipc_io::inflight_connection_handlers();
    // Session-check has no structured focus id. Do not read `#` tokens out of
    // the document.
    let evaluation = review_document(file, "unspecified", true, false, inflight, None, None, None);
    if let Some(prompt) = evaluation.enforcement.as_deref() {
        eprintln!("[session-check] behavior-contract: {prompt}");
    }
}

/// Catalog plus any enforcement, for the preflight contract. Preflight itself
/// is work, so quiet-at-boundary does not fire here. A stalled open turn still
/// does, because that proof does not require a boundary.
pub fn preflight_view(
    file: &Path,
    harness: &str,
    focus_task_id: Option<&str>,
    prompt_text: Option<&str>,
    queue_text: Option<&str>,
) -> agent_doc_behavior_contract::ContractView {
    let inflight = agent_doc_ipc_io::inflight_connection_handlers();
    let evaluation = review_document(
        file,
        harness,
        false,
        false,
        inflight,
        focus_task_id,
        prompt_text,
        queue_text,
    );
    agent_doc_behavior_contract::contract_view(evaluation.enforcement)
}

/// Idle-supervisor cadence. `at_boundary` is the caller's proven turn boundary.
pub fn idle_enforcement(
    file: &Path,
    at_boundary: bool,
    inflight: u64,
    focus_task_id: Option<&str>,
) -> Option<IdleEnforcement> {
    let evaluation = review_document(
        file,
        "unspecified",
        at_boundary,
        false,
        inflight,
        focus_task_id,
        None,
        None,
    );
    let prompt = evaluation.enforcement?;
    Some(IdleEnforcement {
        prompt,
        epoch: evaluation.delivery_epoch,
    })
}

/// Owner PostToolUse. A tool call is progress, so quiet and stalled-before
/// capture do not fire. A proven other focus still fails `on-task`. A stalled
/// or dead subagent still fails `subagent-liveness`.
pub fn tool_boundary_notice(
    file: &Path,
    cycle: &CycleState,
    focus_task_id: Option<&str>,
    prompt_text: Option<&str>,
    queue_text: Option<&str>,
) -> Option<String> {
    let now_secs = unix_now_secs();
    let inflight = agent_doc_ipc_io::inflight_connection_handlers();
    let focus_task_id = agent_doc_behavior_contract::structured_focus_id(
        focus_task_id,
        prompt_text.unwrap_or(""),
        queue_text.unwrap_or(""),
    );
    let evaluation = agent_doc_behavior_contract::review(&CheckContext {
        harness: "unspecified".to_string(),
        now_secs,
        at_boundary: false,
        tool_just_ran: true,
        inflight,
        focus_task_id,
        prompt_text: prompt_text.map(str::to_string),
        queue_text: queue_text.map(str::to_string),
        cycle: Some(cycle_facts(cycle, inflight, now_secs)),
        subagents: subagent_liveness_facts(file, now_secs),
    });
    evaluation.enforcement
}

/// Stalled or dead workers from the liveness watch. A fresh claim ledger
/// holds. This does not release, freeze, or free a slot.
fn subagent_liveness_facts(file: &Path, now_secs: u64) -> Vec<SubagentLivenessFact> {
    let Ok(ledger) = agent_doc_queue_io::queue_claim::load_ledger_read_only(file) else {
        return Vec::new();
    };
    if ledger.claims.is_empty() {
        return Vec::new();
    }
    let thresholds = agent_doc_queue_io::worker_stall::stall_thresholds();
    if !agent_doc_queue::worker_stall::stall_may_be_due(&ledger.claims, now_secs, thresholds) {
        return Vec::new();
    }
    let claims = without_external_review_blocks(file, ledger.claims);
    let document = file.display().to_string();
    agent_doc_queue_io::worker_stall::stalled_workers(file, &document, &claims, now_secs)
        .into_iter()
        .map(|worker| {
            let step = worker.render_step();
            SubagentLivenessFact {
                worker_id: worker.worker_id,
                generation: worker.generation,
                progress: worker.progress.as_str().to_string(),
                step,
            }
        })
        .collect()
}

/// The pool's stall list skips an externally blocked prompt. When the
/// document text cannot be read, the ledger stands: a stalled worker is
/// still enforced.
fn without_external_review_blocks(
    file: &Path,
    claims: Vec<agent_doc_queue::queue_claim::QueueClaim>,
) -> Vec<agent_doc_queue::queue_claim::QueueClaim> {
    let Some(text) = document_text(file) else {
        return claims;
    };
    let blocked = agent_doc_queue::prompt_pressure::review_blocked_prompts(&text);
    claims
        .into_iter()
        .filter(|claim| !blocked.holds_external(&claim.item_text))
        .collect()
}

fn document_text(file: &Path) -> Option<String> {
    match agent_doc_crdt_relay_io::current_text_for_file_nonblocking(file).ok()? {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => Some(text),
        agent_doc_crdt_relay_io::CurrentText::Detached => std::fs::read_to_string(file).ok(),
        agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica
        | agent_doc_crdt_relay_io::CurrentText::EditorSyncPending => None,
    }
}

fn cycle_facts(state: &CycleState, inflight: u64, now_secs: u64) -> CycleFacts {
    CycleFacts {
        open: state.is_open(),
        queue_task_id: state.queue_task_id.clone(),
        updated_at_secs: state.updated_at,
        stalled_before_capture: state.stalled_before_response_capture_cycle(
            inflight,
            now_secs,
            CHECK_PERIOD_SECS,
        ),
    }
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_check_period_matches_the_cycle_stall_budget() {
        assert_eq!(
            CHECK_PERIOD_SECS,
            agent_doc_cycle_state_io::STALLED_CYCLE_RESOLVE_SECS
        );
    }

    #[test]
    fn a_missing_document_holds_and_the_harness_label_is_not_a_verdict() {
        let evaluation = review_document(
            Path::new("/tmp/agent-doc-behavior-contract-missing.md"),
            "grok",
            true,
            false,
            0,
            None,
            None,
            None,
        );
        assert!(evaluation.enforcement.is_none(), "{evaluation:?}");
        assert!(evaluation.verdicts.iter().all(|verdict| verdict.holds));
    }

    #[test]
    fn session_check_and_post_tool_use_call_the_checker() {
        let command = include_str!("command.rs");
        let body = command
            .split("fn run_with_options_inner(")
            .nth(1)
            .and_then(|tail| tail.split("\nfn ").next())
            .expect("session-check body");
        assert!(body.contains("behavior_contract::report("));
        assert!(!body.contains("return Err(behavior_contract"));
        let midturn = include_str!("midturn_steering.rs");
        assert!(midturn.contains(
            "crate::behavior_contract::tool_boundary_notice(file, &cycle, focus_task_id, None, None)"
        ));
        assert!(midturn.contains("behavior_contract::tool_boundary_notice(file,"));
        let notice_fn = midturn
            .split("fn post_tool_use_document_response(")
            .nth(1)
            .and_then(|tail| tail.split("\nfn ").next())
            .expect("post tool use document response");
        assert!(!notice_fn.contains("extract_pending_hash_ids"));
        assert!(!notice_fn.contains("do_directive_target_ids"));
        assert!(!notice_fn.contains("extract_bracket_id"));
        assert!(!notice_fn.contains("extract_head_id"));
        let adapter = include_str!("behavior_contract.rs");
        assert!(adapter.contains("stalled_workers("));
        assert!(adapter.contains("stall_may_be_due("));
        assert!(adapter.contains("holds_external("));
        assert!(adapter.contains("does not release, freeze, or free a slot"));
        let owner_only = midturn
            .split("if input.is_subagent()")
            .nth(1)
            .expect("subagent tool calls return before owner checkpoints");
        assert!(owner_only.contains("return Ok(None);"));
    }
}
