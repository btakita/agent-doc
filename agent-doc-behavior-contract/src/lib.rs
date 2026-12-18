//! Agent behavior contract (`#agentbehaviorcontract`).
//!
//! The catalog is the policy owner. Call sites gather [`CheckContext`] and
//! deliver [`Evaluation::enforcement`]; they do not decide whether an
//! obligation holds. New obligations are new [`catalog`] rows plus a check
//! arm. A row without a check is itself a violation, so the catalog cannot
//! grow silently.

use serde::{Deserialize, Serialize};

/// How often a still-unmoved open turn is old enough to be quiet or stalled.
///
/// Matches the untouched-cycle stall budget (`STALLED_CYCLE_RESOLVE_SECS`):
/// a live first response is not treated as stuck before that budget. The
/// idle supervisor re-reads sooner; this is the silence threshold, not the
/// poll interval.
pub const CHECK_PERIOD_SECS: u64 = 120;

pub const ON_TASK_ID: &str = "on-task";
pub const STAY_ACTIVE_ID: &str = "stay-active";
pub const SUBAGENT_LIVENESS_ID: &str = "subagent-liveness";

pub const GUIDANCE: &str = "\
Agent behavior contract. These obligations apply on every harness. \
Agent-doc checks them on every preflight, every session-check, every owner \
tool boundary, and on the idle-supervisor cadence. When enforcement is \
present, do that before any other work. The catalog grows by adding \
obligations; do not treat this list as closed.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Obligation {
    pub id: &'static str,
    pub statement: &'static str,
}

const CATALOG: &[Obligation] = &[
    Obligation {
        id: ON_TASK_ID,
        statement: "Work the assigned task until it is done or you report a concrete blocker. Do not switch to other work while it is assigned.",
    },
    Obligation {
        id: STAY_ACTIVE_ID,
        statement: "Stay active on the open turn. Do not sit idle, hang, or get stuck for any reason. If you are blocked, name the blocker and the next step in the same turn.",
    },
    Obligation {
        id: SUBAGENT_LIVENESS_ID,
        statement: "When a running subagent is stalled or dead, continue that worker, or release it and dispatch a fresh generation, before any other work.",
    },
];

/// Obligations in catalog order. This is the only list the checker walks.
pub fn catalog() -> &'static [Obligation] {
    CATALOG
}

/// Whether `id` has a check arm. A catalog id that returns false violates.
pub fn check_is_registered(id: &str) -> bool {
    matches!(id, ON_TASK_ID | STAY_ACTIVE_ID | SUBAGENT_LIVENESS_ID)
}

/// True when `now_secs` is at least one period after `last_check_secs`.
/// `None` means this checker has not run yet, so the check is due.
pub fn check_is_due(last_check_secs: Option<u64>, now_secs: u64) -> bool {
    match last_check_secs {
        None => true,
        Some(last) => now_secs.saturating_sub(last) >= CHECK_PERIOD_SECS,
    }
}

/// Clock bucket for once-per-period delivery of the same violation.
pub fn delivery_epoch(now_secs: u64) -> u64 {
    now_secs / CHECK_PERIOD_SECS.max(1)
}

/// Open-cycle facts the caller already proved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleFacts {
    pub open: bool,
    pub queue_task_id: Option<String>,
    pub updated_at_secs: u64,
    /// [`agent_doc_cycle_state_io::CycleState::stalled_before_response_capture_cycle`]
    /// at [`CHECK_PERIOD_SECS`], or an equivalent proof. A tool that just ran
    /// is not this proof.
    pub stalled_before_capture: bool,
}

/// One running worker the stall watch already classified as stalled or dead.
///
/// Progressing and unknown workers are not facts. An empty list holds
/// [`SUBAGENT_LIVENESS_ID`]. The contract does not classify workers and does
/// not release or freeze them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentLivenessFact {
    pub worker_id: String,
    pub generation: u64,
    /// `stalled` or `dead`, from the stall watch.
    pub progress: String,
    /// The stall watch's one next step for this worker.
    pub step: String,
}

/// One check. `harness` is a delivery label. Verdicts ignore it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckContext {
    pub harness: String,
    pub now_secs: u64,
    pub at_boundary: bool,
    /// The agent just ran a tool. That is progress, so quiet and
    /// stalled-before-capture do not fire on this check. A proven other
    /// focus still fails `on-task`. It does not clear [`SUBAGENT_LIVENESS_ID`].
    pub tool_just_ran: bool,
    pub inflight: u64,
    /// Proven task the agent is on, when the caller has one. Unknown focus
    /// is not off-task. Free text is not proof; pass a structured id.
    pub focus_task_id: Option<String>,
    /// Prompt text the caller is holding. A `#` token here is not a focus id.
    pub prompt_text: Option<String>,
    /// Queue text the caller is holding. A `#` token here is not a focus id.
    pub queue_text: Option<String>,
    pub cycle: Option<CycleFacts>,
    /// Stalled or dead running workers. Empty holds `subagent-liveness`.
    pub subagents: Vec<SubagentLivenessFact>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub id: &'static str,
    pub holds: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluation {
    pub verdicts: Vec<Verdict>,
    /// Harness-agnostic. Present only when a verdict failed.
    pub enforcement: Option<String>,
    pub delivery_epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObligationView {
    pub id: String,
    pub statement: String,
}

/// What every harness's preflight contract carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractView {
    pub obligations: Vec<ObligationView>,
    pub guidance: String,
    pub check_period_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforcement: Option<String>,
}

pub fn contract_view(enforcement: Option<String>) -> ContractView {
    ContractView {
        obligations: catalog()
            .iter()
            .map(|obligation| ObligationView {
                id: obligation.id.to_string(),
                statement: obligation.statement.to_string(),
            })
            .collect(),
        guidance: GUIDANCE.to_string(),
        check_period_secs: CHECK_PERIOD_SECS,
        enforcement,
    }
}

/// Normalize a task id. Sentences and empty text are not ids.
pub fn normalize_task_id(raw: &str) -> Option<String> {
    let raw = raw.trim().trim_matches('#').trim();
    if raw.is_empty() || raw.contains(char::is_whitespace) {
        return None;
    }
    if raw
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        Some(raw.to_ascii_lowercase())
    } else {
        None
    }
}

/// Focus id the caller already holds as a structured value.
///
/// `prompt_text` and `queue_text` are not evidence. A `#` token in either
/// string is ignored. A missing id, or any value [`normalize_task_id`]
/// rejects, is unknown focus and stays on-task.
pub fn structured_focus_id(
    structured: Option<&str>,
    prompt_text: &str,
    queue_text: &str,
) -> Option<String> {
    let _not_evidence = (prompt_text, queue_text);
    structured.and_then(normalize_task_id)
}

pub fn review(ctx: &CheckContext) -> Evaluation {
    let assignment = assignment_id(ctx);
    let quiet = quiet_violation(ctx);
    let stuck = stuck_violation(ctx);
    let focus_conflict = focus_conflict(ctx, assignment.as_deref());
    let mut verdicts = Vec::with_capacity(catalog().len());
    for obligation in catalog() {
        let verdict = match obligation.id {
            ON_TASK_ID => judge_on_task(
                assignment.as_deref(),
                focus_conflict.as_deref(),
                quiet || stuck,
            ),
            STAY_ACTIVE_ID => judge_stay_active(ctx, quiet, stuck),
            SUBAGENT_LIVENESS_ID => judge_subagent_liveness(&ctx.subagents),
            _ => Verdict {
                id: obligation.id,
                holds: false,
                reason: Some("no check is registered for this obligation".to_string()),
            },
        };
        verdicts.push(verdict);
    }
    let failed: Vec<&Verdict> = verdicts.iter().filter(|verdict| !verdict.holds).collect();
    let enforcement =
        (!failed.is_empty()).then(|| enforcement_prompt(assignment.as_deref(), &failed));
    Evaluation {
        verdicts,
        enforcement,
        delivery_epoch: delivery_epoch(ctx.now_secs),
    }
}

fn assignment_id(ctx: &CheckContext) -> Option<String> {
    let cycle = ctx.cycle.as_ref()?;
    if !cycle.open {
        return None;
    }
    cycle.queue_task_id.as_deref().and_then(normalize_task_id)
}

fn focus_conflict(ctx: &CheckContext, assignment: Option<&str>) -> Option<String> {
    let assignment = assignment?;
    let focus = structured_focus_id(
        ctx.focus_task_id.as_deref(),
        ctx.prompt_text.as_deref().unwrap_or(""),
        ctx.queue_text.as_deref().unwrap_or(""),
    )?;
    (focus != assignment).then_some(focus)
}

/// Idle at a boundary with an open turn and no in-flight work, past the period.
fn quiet_violation(ctx: &CheckContext) -> bool {
    if ctx.tool_just_ran || !ctx.at_boundary || ctx.inflight > 0 {
        return false;
    }
    let Some(cycle) = ctx.cycle.as_ref() else {
        return false;
    };
    if !cycle.open || cycle.updated_at_secs == 0 {
        return false;
    }
    ctx.now_secs.saturating_sub(cycle.updated_at_secs) > CHECK_PERIOD_SECS
}

fn stuck_violation(ctx: &CheckContext) -> bool {
    if ctx.tool_just_ran {
        return false;
    }
    ctx.cycle
        .as_ref()
        .is_some_and(|cycle| cycle.open && cycle.stalled_before_capture)
}

fn judge_on_task(
    assignment: Option<&str>,
    focus_conflict: Option<&str>,
    not_working: bool,
) -> Verdict {
    if let Some(focus) = focus_conflict {
        let assigned = assignment.unwrap_or("the assigned task");
        return Verdict {
            id: ON_TASK_ID,
            holds: false,
            reason: Some(format!(
                "the agent is on {focus} but {assigned} is assigned"
            )),
        };
    }
    if assignment.is_some() && not_working {
        return Verdict {
            id: ON_TASK_ID,
            holds: false,
            reason: Some("the assigned task is not being worked".to_string()),
        };
    }
    Verdict {
        id: ON_TASK_ID,
        holds: true,
        reason: None,
    }
}

fn judge_subagent_liveness(facts: &[SubagentLivenessFact]) -> Verdict {
    if facts.is_empty() {
        return Verdict {
            id: SUBAGENT_LIVENESS_ID,
            holds: true,
            reason: None,
        };
    }
    let steps: Vec<&str> = facts
        .iter()
        .map(|fact| fact.step.trim())
        .filter(|step| !step.is_empty())
        .collect();
    let reason = if steps.is_empty() {
        format!(
            "{} running subagent(s) are stalled or dead and owe a next step",
            facts.len()
        )
    } else {
        steps.join(" ")
    };
    Verdict {
        id: SUBAGENT_LIVENESS_ID,
        holds: false,
        reason: Some(reason),
    }
}

fn judge_stay_active(ctx: &CheckContext, quiet: bool, stuck: bool) -> Verdict {
    if stuck {
        return Verdict {
            id: STAY_ACTIVE_ID,
            holds: false,
            reason: Some(
                "the open turn has no captured response and has not progressed".to_string(),
            ),
        };
    }
    if quiet {
        let age = ctx
            .cycle
            .as_ref()
            .map(|cycle| ctx.now_secs.saturating_sub(cycle.updated_at_secs))
            .unwrap_or(0);
        return Verdict {
            id: STAY_ACTIVE_ID,
            holds: false,
            reason: Some(format!(
                "the open turn has had no progress for {age}s at a turn boundary"
            )),
        };
    }
    Verdict {
        id: STAY_ACTIVE_ID,
        holds: true,
        reason: None,
    }
}

fn enforcement_prompt(assignment: Option<&str>, failed: &[&Verdict]) -> String {
    let mut parts = Vec::with_capacity(failed.len() + 2);
    parts.push("Agent behavior contract: resume now.".to_string());
    if let Some(task) = assignment {
        parts.push(format!("Assigned task: {task}."));
    }
    for verdict in failed {
        if let Some(reason) = verdict.reason.as_deref() {
            parts.push(format!("{}: {reason}.", verdict.id));
        }
    }
    parts.push(
        "Stay on that task and keep working until it is done or you report a concrete blocker. Do not switch tasks, do not sit idle, and do not ask to be reminded."
            .to_string(),
    );
    if failed
        .iter()
        .any(|verdict| verdict.id == SUBAGENT_LIVENESS_ID)
    {
        parts.push(
            "Do each subagent liveness step now, before any other work. Do not ask the operator."
                .to_string(),
        );
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_cycle(task: &str, updated_at_secs: u64, stalled: bool) -> CycleFacts {
        CycleFacts {
            open: true,
            queue_task_id: Some(task.to_string()),
            updated_at_secs,
            stalled_before_capture: stalled,
        }
    }

    fn ctx(harness: &str, cycle: Option<CycleFacts>) -> CheckContext {
        CheckContext {
            harness: harness.to_string(),
            now_secs: 10_000,
            at_boundary: false,
            tool_just_ran: false,
            inflight: 0,
            focus_task_id: None,
            prompt_text: None,
            queue_text: None,
            cycle,
            subagents: Vec::new(),
        }
    }

    fn failed_ids(evaluation: &Evaluation) -> Vec<&str> {
        evaluation
            .verdicts
            .iter()
            .filter(|verdict| !verdict.holds)
            .map(|verdict| verdict.id)
            .collect()
    }

    #[test]
    fn catalog_ids_are_unique_and_each_has_a_check() {
        let mut seen = Vec::new();
        for obligation in catalog() {
            assert!(!obligation.id.is_empty());
            assert!(!obligation.statement.is_empty());
            assert!(check_is_registered(obligation.id), "{}", obligation.id);
            assert!(
                !seen.contains(&obligation.id),
                "duplicate {}",
                obligation.id
            );
            seen.push(obligation.id);
        }
        assert_eq!(seen, vec![ON_TASK_ID, STAY_ACTIVE_ID, SUBAGENT_LIVENESS_ID]);
    }

    #[test]
    fn an_unregistered_id_fails_closed() {
        let evaluation = review(&ctx("claude", None));
        assert!(evaluation.verdicts.iter().all(|verdict| verdict.holds));
        let rogue = Verdict {
            id: "not-registered",
            holds: check_is_registered("not-registered"),
            reason: None,
        };
        assert!(!rogue.holds);
    }

    #[test]
    fn a_closed_turn_holds_both_obligations() {
        let mut facts = open_cycle("alpha", 1, true);
        facts.open = false;
        let evaluation = review(&ctx("grok", Some(facts)));
        assert!(evaluation.enforcement.is_none(), "{evaluation:?}");
        assert!(failed_ids(&evaluation).is_empty());
    }

    #[test]
    fn recent_progress_on_the_assignment_holds() {
        let evaluation = review(&ctx("codex", Some(open_cycle("#Alpha", 9_990, false))));
        assert!(evaluation.enforcement.is_none(), "{evaluation:?}");
    }

    #[test]
    fn a_proven_other_focus_fails_on_task_only() {
        let mut context = ctx("opencode", Some(open_cycle("alpha", 9_990, false)));
        context.focus_task_id = Some("beta".to_string());
        let evaluation = review(&context);
        assert_eq!(failed_ids(&evaluation), vec![ON_TASK_ID]);
        let prompt = evaluation.enforcement.expect("enforcement");
        assert!(prompt.contains("on-task:"));
        assert!(prompt.contains("beta"));
        assert!(prompt.contains("alpha"));
        assert!(!prompt.contains("opencode"));
    }

    #[test]
    fn unknown_focus_is_not_off_task() {
        let mut context = ctx("cursor", Some(open_cycle("alpha", 9_990, false)));
        context.focus_task_id = Some("not an id".to_string());
        assert!(review(&context).enforcement.is_none());
    }

    #[test]
    fn a_hash_token_in_prompt_or_queue_text_is_not_focus_and_unknown_focus_stays_on_task() {
        let prompt = "work #beta before #gamma";
        let queue = "- [#delta] do the other thing\n- do #epsilon";
        assert_eq!(structured_focus_id(None, prompt, queue), None);
        assert_eq!(
            structured_focus_id(Some("see #beta in the note"), prompt, queue),
            None
        );
        assert_eq!(
            structured_focus_id(Some("#BETA"), prompt, queue).as_deref(),
            Some("beta")
        );

        let mut context = ctx("claude", Some(open_cycle("alpha", 9_990, false)));
        context.prompt_text = Some(prompt.to_string());
        context.queue_text = Some(queue.to_string());
        assert!(
            review(&context).enforcement.is_none(),
            "unknown focus stays on-task"
        );

        context.focus_task_id = Some("see #beta in the note".to_string());
        assert!(
            review(&context).enforcement.is_none(),
            "a non-id focus stays on-task even when the text names #beta"
        );

        context.focus_task_id = Some("beta".to_string());
        let evaluation = review(&context);
        assert_eq!(failed_ids(&evaluation), vec![ON_TASK_ID]);
        let enforcement = evaluation.enforcement.expect("enforcement");
        assert!(enforcement.contains("beta"), "{enforcement}");
        assert!(!enforcement.contains("gamma"), "{enforcement}");
        assert!(!enforcement.contains("delta"), "{enforcement}");
        assert!(!enforcement.contains("epsilon"), "{enforcement}");
    }

    #[test]
    fn quiet_at_a_boundary_fails_both_when_a_task_is_assigned() {
        let mut context = ctx("claude", Some(open_cycle("alpha", 10_000 - 121, false)));
        context.at_boundary = true;
        let evaluation = review(&context);
        assert_eq!(failed_ids(&evaluation), vec![ON_TASK_ID, STAY_ACTIVE_ID]);
        assert!(evaluation.enforcement.unwrap().contains("121s"));
    }

    #[test]
    fn quiet_inside_the_period_or_mid_turn_holds() {
        let mut inside = ctx("claude", Some(open_cycle("alpha", 10_000 - 120, false)));
        inside.at_boundary = true;
        assert!(review(&inside).enforcement.is_none());

        let mut mid_turn = ctx("claude", Some(open_cycle("alpha", 1, false)));
        mid_turn.at_boundary = false;
        assert!(review(&mid_turn).enforcement.is_none());
    }

    #[test]
    fn inflight_work_and_a_tool_call_are_progress() {
        let mut inflight = ctx("claude", Some(open_cycle("alpha", 1, false)));
        inflight.at_boundary = true;
        inflight.inflight = 1;
        assert!(review(&inflight).enforcement.is_none());

        let mut tool = ctx("claude", Some(open_cycle("alpha", 1, true)));
        tool.at_boundary = true;
        tool.tool_just_ran = true;
        assert!(review(&tool).enforcement.is_none());
    }

    #[test]
    fn a_tool_call_still_catches_a_different_focus() {
        let mut tool = ctx("grok", Some(open_cycle("alpha", 1, true)));
        tool.tool_just_ran = true;
        tool.focus_task_id = Some("#BETA".to_string());
        assert_eq!(failed_ids(&review(&tool)), vec![ON_TASK_ID]);
    }

    #[test]
    fn stalled_before_capture_fails_stay_active_without_an_assignment() {
        let evaluation = review(&ctx(
            "claude",
            Some(CycleFacts {
                open: true,
                queue_task_id: None,
                updated_at_secs: 1,
                stalled_before_capture: true,
            }),
        ));
        assert_eq!(failed_ids(&evaluation), vec![STAY_ACTIVE_ID]);
        assert!(!evaluation.enforcement.unwrap().contains("Assigned task"));
    }

    #[test]
    fn the_same_facts_produce_the_same_prompt_on_every_harness_label() {
        let mut sample = ctx("claude", Some(open_cycle("alpha", 1, true)));
        sample.focus_task_id = Some("beta".to_string());
        let first = review(&sample);
        for harness in ["claude", "codex", "opencode", "grok", "cursor"] {
            let mut other = sample.clone();
            other.harness = harness.to_string();
            let evaluation = review(&other);
            assert_eq!(evaluation.enforcement, first.enforcement, "{harness}");
            assert_eq!(evaluation.verdicts, first.verdicts, "{harness}");
        }
    }

    #[test]
    fn the_contract_view_lists_the_catalog_and_omits_an_empty_enforcement() {
        let view = contract_view(None);
        let json = serde_json::to_value(&view).unwrap();
        let text = json.to_string();
        assert!(text.contains("on-task"));
        assert!(text.contains("stay-active"));
        assert!(text.contains("subagent-liveness"));
        assert!(json.get("enforcement").is_none(), "{text}");
        assert_eq!(view.check_period_secs, CHECK_PERIOD_SECS);
        let enforced = contract_view(Some("resume".to_string()));
        assert_eq!(enforced.enforcement.as_deref(), Some("resume"));
    }

    #[test]
    fn a_stalled_subagent_is_enforced_even_when_the_coordinator_just_worked() {
        let mut context = ctx("grok", Some(open_cycle("alpha", 9_990, false)));
        context.tool_just_ran = true;
        context.at_boundary = true;
        context.inflight = 1;
        context.subagents.push(SubagentLivenessFact {
            worker_id: "w1".to_string(),
            generation: 2,
            progress: "stalled".to_string(),
            step: "STALLED worker (#subagentstallwatch): continue w1".to_string(),
        });
        let evaluation = review(&context);
        assert_eq!(failed_ids(&evaluation), vec![SUBAGENT_LIVENESS_ID]);
        let prompt = evaluation.enforcement.expect("enforcement");
        assert!(prompt.contains("subagent-liveness:"));
        assert!(prompt.contains("continue w1"));
        assert!(prompt.contains("before any other work"));
        assert!(!prompt.contains("grok"));
        for harness in ["claude", "codex", "opencode", "grok", "cursor"] {
            let mut other = context.clone();
            other.harness = harness.to_string();
            assert_eq!(review(&other).enforcement.as_deref(), Some(prompt.as_str()));
        }
    }

    #[test]
    fn no_subagent_facts_hold_subagent_liveness() {
        let evaluation = review(&ctx("claude", None));
        assert!(evaluation.verdicts.iter().any(|verdict| {
            verdict.id == SUBAGENT_LIVENESS_ID && verdict.holds && verdict.reason.is_none()
        }));
    }

    #[test]
    fn an_empty_subagent_step_still_fails_closed() {
        let mut context = ctx("codex", None);
        context.subagents.push(SubagentLivenessFact {
            worker_id: "w".to_string(),
            generation: 1,
            progress: "dead".to_string(),
            step: "  ".to_string(),
        });
        let evaluation = review(&context);
        assert_eq!(failed_ids(&evaluation), vec![SUBAGENT_LIVENESS_ID]);
        let prompt = evaluation.enforcement.expect("enforcement");
        assert!(prompt.contains("1 running subagent"));
        assert!(!prompt.contains("codex"));
    }

    #[test]
    fn check_period_gates_a_repeat_look() {
        assert!(check_is_due(None, 0));
        assert!(!check_is_due(Some(1_000), 1_000 + CHECK_PERIOD_SECS - 1));
        assert!(check_is_due(Some(1_000), 1_000 + CHECK_PERIOD_SECS));
        assert_eq!(delivery_epoch(CHECK_PERIOD_SECS), 1);
        assert_eq!(delivery_epoch(CHECK_PERIOD_SECS * 2 + 5), 2);
    }
}
