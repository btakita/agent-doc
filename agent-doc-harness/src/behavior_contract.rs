//! Last-mile delivery of one harness-agnostic behavior-contract prompt.
//!
//! The checker owns the verdict. This module only names how that same prompt
//! reaches a busy agent and an idle agent. Unknown harness names fall back
//! the same way steering does.

use crate::steering_delivery::{BusyDelivery, IdleDelivery, steering_delivery_adapter};

/// The prompt is the checker's text. Busy and idle say how this harness can
/// receive it. They do not change the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BehaviorContractDelivery {
    pub harness: &'static str,
    pub prompt: String,
    pub busy: BusyDelivery,
    pub idle: IdleDelivery,
}

impl BehaviorContractDelivery {
    /// A route-owned pane can be typed into. An IDE-embedded agent cannot.
    pub fn injects_when_idle(&self) -> bool {
        matches!(self.idle, IdleDelivery::SupervisorTrigger)
    }

    pub fn idle_label(&self) -> &'static str {
        match self.idle {
            IdleDelivery::SupervisorTrigger => "supervisor-trigger",
            IdleDelivery::Unavailable { .. } => "unavailable",
        }
    }
}

pub fn deliver_behavior_contract(harness: &str, prompt: &str) -> BehaviorContractDelivery {
    let adapter = steering_delivery_adapter(harness);
    BehaviorContractDelivery {
        harness: adapter.harness,
        prompt: prompt.to_string(),
        busy: adapter.busy,
        idle: adapter.idle,
    }
}

#[cfg(test)]
mod tests {
    use crate::steering_delivery::SUPPORTED_HARNESSES;
    use agent_doc_behavior_contract::{CheckContext, Evaluation};

    use super::*;

    fn stalled_context(harness: &str) -> CheckContext {
        CheckContext {
            harness: harness.to_string(),
            now_secs: 10_000,
            at_boundary: true,
            tool_just_ran: false,
            inflight: 0,
            focus_task_id: Some("beta".to_string()),
            prompt_text: Some("also see #gamma".to_string()),
            queue_text: Some("- [#delta] not the focus".to_string()),
            cycle: Some(agent_doc_behavior_contract::CycleFacts {
                open: true,
                queue_task_id: Some("alpha".to_string()),
                updated_at_secs: 1,
                stalled_before_capture: true,
            }),
            subagents: Vec::new(),
        }
    }

    #[test]
    fn every_supported_harness_gets_the_same_prompt_and_a_delivery_path() {
        let first = agent_doc_behavior_contract::review(&stalled_context("claude"));
        let first_prompt = first.enforcement.clone().expect("enforcement");
        for harness in SUPPORTED_HARNESSES {
            let evaluation = agent_doc_behavior_contract::review(&stalled_context(harness));
            assert_eq!(evaluation.verdicts, first.verdicts, "{harness}");
            assert_eq!(evaluation.enforcement, first.enforcement, "{harness}");
            let delivery =
                deliver_behavior_contract(harness, evaluation.enforcement.as_deref().unwrap());
            assert_eq!(delivery.harness, harness, "{harness}");
            assert_eq!(delivery.prompt, first_prompt, "{harness}");
            assert!(
                !delivery.prompt.contains(harness),
                "{harness} leaked into the prompt"
            );
            let prompt = &delivery.prompt;
            assert!(
                !prompt.contains("gamma") && !prompt.contains("delta"),
                "a hash token in prompt or queue text is not focus: {prompt}"
            );
            match delivery.idle {
                IdleDelivery::Unavailable { gap } => assert!(!gap.trim().is_empty(), "{harness}"),
                IdleDelivery::SupervisorTrigger => {}
            }
            let _busy: BusyDelivery = delivery.busy;
        }
    }

    #[test]
    fn an_unknown_harness_uses_the_claude_delivery_path() {
        let delivery = deliver_behavior_contract("not-a-harness", "resume now");
        let claude = deliver_behavior_contract("claude", "resume now");
        assert_eq!(delivery.harness, claude.harness);
        assert_eq!(delivery.busy, claude.busy);
        assert_eq!(delivery.idle, claude.idle);
        assert_eq!(delivery.prompt, "resume now");
    }

    #[test]
    fn cursor_names_its_idle_gap_and_a_supervised_tui_can_be_woken() {
        assert!(!deliver_behavior_contract("cursor", "resume").injects_when_idle());
        for harness in ["claude", "codex", "opencode", "grok"] {
            assert!(
                deliver_behavior_contract(harness, "resume").injects_when_idle(),
                "{harness}"
            );
        }
    }

    #[test]
    fn delivery_does_not_rewrite_a_holding_evaluation() {
        let evaluation = Evaluation {
            verdicts: Vec::new(),
            enforcement: None,
            delivery_epoch: 0,
        };
        assert!(evaluation.enforcement.is_none());
        let delivery = deliver_behavior_contract("grok", "");
        assert!(delivery.prompt.is_empty());
        assert_eq!(delivery.harness, "grok");
    }
}
