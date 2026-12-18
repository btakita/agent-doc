//! Load cycle facts and hand them to the behavior-contract checker.
//!
//! This module does not decide whether an obligation holds. It maps the
//! durable cycle into [`agent_doc_behavior_contract::CycleFacts`] and returns
//! the checker's verdict. A load error is an absent cycle, not a failure of
//! session-check.

use std::path::Path;

use agent_doc_behavior_contract::{CHECK_PERIOD_SECS, CheckContext, CycleFacts, Evaluation};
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
/// capture do not fire. A proven other focus still fails `on-task`.
pub fn tool_boundary_notice(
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
    });
    evaluation.enforcement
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
            "crate::behavior_contract::tool_boundary_notice(&cycle, focus_task_id, None, None)"
        ));
        let notice_fn = midturn
            .split("fn post_tool_use_document_response(")
            .nth(1)
            .and_then(|tail| tail.split("\nfn ").next())
            .expect("post tool use document response");
        assert!(!notice_fn.contains("extract_pending_hash_ids"));
        assert!(!notice_fn.contains("do_directive_target_ids"));
        assert!(!notice_fn.contains("extract_bracket_id"));
        assert!(!notice_fn.contains("extract_head_id"));
        let owner_only = midturn
            .split("if input.is_subagent()")
            .nth(1)
            .expect("subagent tool calls return before owner checkpoints");
        assert!(owner_only.contains("return Ok(None);"));
    }
}
