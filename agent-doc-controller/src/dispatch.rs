//! Pure controller dispatch admission helpers.

use agent_doc_flow::types::{FlowEvent, FlowName, FlowOutcome, FlowStage};
use agent_doc_supervisor::route_runtime::SupervisorHealth;
use agent_doc_turn::{CyclePhase, op_log::OpsLogEvent};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;

pub const DISPATCH_COALESCED_IN_FLIGHT_MARKER: &str = "failed_stage=coalesced_in_flight";
pub const DISPATCH_STALE_GENERATION_REDIRECT_MARKER: &str = "stale_generation_redirect";
pub const DISPATCH_SUPERVISOR_RESTART_REDIRECT_MARKER: &str = "supervisor_restart_redirect";
pub const STALE_QUEUE_PAUSE_INVARIANT_ID: &str = "stale_queue_pause";
pub const STALE_QUEUE_PAUSE_NEXT_ACTION: &str = "restart_supervisor_once_and_retry";
pub const DISPATCH_RECOVERY_OUTCOME_CONTRACT_VERSION: &str = "binary-outcome-v1";
const DISPATCH_BLOCKED_USER_FACING_OUTCOME_CONTRACT_VERSION: &str = "ui-outcome-v1";
/// `#recoverableautoretry`: the user-facing class + next action the controller
/// stamps on a dispatch it refused WITHOUT delivering anything because it could
/// not observe the owner pane. The producer
/// ([`dispatch_blocked_user_facing_outcome_fields`]) and the client-side
/// classifier ([`dispatch_error_is_recoverable_retry`]) share these constants so
/// the contract cannot drift between them.
pub const DISPATCH_RECOVERABLE_OUTCOME_CLASS: &str = "recoverable";
pub const DISPATCH_RETRY_DISPATCH_NEXT_ACTION: &str = "retry_dispatch";
/// Pause before the single automatic re-dispatch of a recoverable refusal. Long
/// enough for a tmux server stalled by a transient load spike (IDE re-index
/// after a restart) to drain its backlog, short enough to stay well below the
/// human "did my click do anything" threshold.
pub const DISPATCH_RECOVERABLE_RETRY_BACKOFF: Duration = Duration::from_millis(750);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControllerDispatchResultStatus {
    Rejected,
    Accepted,
    Queued,
    Running,
    Completed,
    Blocked,
}

impl ControllerDispatchResultStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rejected => "rejected",
            Self::Accepted => "accepted",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControllerDispatchProofScope {
    AcceptedOnly,
    DispatchStart,
}

impl ControllerDispatchProofScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AcceptedOnly => "accepted_only",
            Self::DispatchStart => "dispatch_start",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerDispatchReceipt {
    pub receipt_id: u64,
    pub command_kind: String,
    pub status: ControllerDispatchResultStatus,
    pub stage: String,
    #[serde(default)]
    pub accepted_stage: Option<String>,
    #[serde(default)]
    pub failed_stage: Option<String>,
    pub proof_scope: ControllerDispatchProofScope,
    pub dispatch_start_proven: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DispatchRecoveryOutcomeClass {
    Recoverable,
}

impl DispatchRecoveryOutcomeClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recoverable => "recoverable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DispatchRecoveryOutcome {
    pub contract_version: &'static str,
    pub class: DispatchRecoveryOutcomeClass,
    pub invariant_id: &'static str,
    pub proof_marker: &'static str,
    pub next_action: &'static str,
}

impl DispatchRecoveryOutcome {
    pub const fn stale_queue_pause() -> Self {
        Self {
            contract_version: DISPATCH_RECOVERY_OUTCOME_CONTRACT_VERSION,
            class: DispatchRecoveryOutcomeClass::Recoverable,
            invariant_id: STALE_QUEUE_PAUSE_INVARIANT_ID,
            proof_marker: DISPATCH_SUPERVISOR_RESTART_REDIRECT_MARKER,
            next_action: STALE_QUEUE_PAUSE_NEXT_ACTION,
        }
    }

    pub fn log_fields(&self) -> String {
        format!(
            "binary_outcome={} invariant={} proof_marker={} next_action={}",
            self.class.as_str(),
            self.invariant_id,
            self.proof_marker,
            self.next_action
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StaleQueuePauseRecovery {
    pub stale_pid: u32,
    pub outcome: DispatchRecoveryOutcome,
}

impl StaleQueuePauseRecovery {
    pub fn new(stale_pid: u32) -> Self {
        Self {
            stale_pid,
            outcome: DispatchRecoveryOutcome::stale_queue_pause(),
        }
    }
}

pub fn dispatch_should_coalesce_in_flight(
    in_flight_same_cycle: bool,
    operator_driven: bool,
) -> bool {
    in_flight_same_cycle && !operator_driven
}

/// `#netadv5` R8 / `#netadv4` SIM-F3: the diagnostic-payload field carrying a
/// dispatch request's idempotency key.
///
/// The caller mints one key per logical dispatch request and re-sends it on
/// every retry (transport drop, stale-binary reconnect, stale-generation
/// redirect). A lost ACK makes the caller re-send a request the controller
/// already applied; without a key, once the first copy is proven nothing is in
/// flight any more and the straggler injects a second trigger.
pub const DISPATCH_REQUEST_KEY_FIELD: &str = "dispatch_request_key";

/// The dispatch request key carried in `payload`, if any.
pub fn dispatch_request_key(payload: &str) -> Option<&str> {
    dispatch_diagnostic_field(payload, DISPATCH_REQUEST_KEY_FIELD)
}

/// `payload` with `key` attached (idempotent: an existing key is kept, so a
/// retry can never re-key its own request).
pub fn with_dispatch_request_key(payload: &str, key: &str) -> String {
    if dispatch_request_key(payload).is_some() {
        return payload.to_string();
    }
    append_dispatch_proof_payload(payload, &format!("{DISPATCH_REQUEST_KEY_FIELD}={key}"))
}

/// How the controller admits a keyed dispatch request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchRequestAdmission {
    /// No applied outcome is recorded for this key: evaluate normally.
    Fresh,
    /// The key was already applied: answer with the recorded original outcome
    /// and inject nothing.
    DuplicateOfApplied,
}

pub fn dispatch_request_admission(applied_outcome_recorded: bool) -> DispatchRequestAdmission {
    if applied_outcome_recorded {
        DispatchRequestAdmission::DuplicateOfApplied
    } else {
        DispatchRequestAdmission::Fresh
    }
}

pub const fn queue_pause_predates_boot(updated_at: u64, boot_timestamp: Option<u64>) -> bool {
    match boot_timestamp {
        Some(boot_timestamp) => updated_at < boot_timestamp,
        None => false,
    }
}

/// Seconds to report in dispatch-only busy / not-ready refusal messages.
/// Prefer the caller's explicit ready-wait override when one was used; otherwise
/// report the harness recovery-timeout default.
pub fn dispatch_only_busy_refusal_wait_secs(
    wait_for_ready_override: Option<Duration>,
    default: Duration,
) -> u64 {
    wait_for_ready_override.unwrap_or(default).as_secs()
}

pub fn dispatch_diagnostic_field<'a>(payload: &'a str, field: &str) -> Option<&'a str> {
    let prefix = format!("{field}=");
    payload
        .split_whitespace()
        .find_map(|token| token.strip_prefix(&prefix))
        .map(|value| value.trim_matches(|ch| matches!(ch, ',' | ';')))
        .filter(|value| !value.is_empty())
}

pub fn append_dispatch_proof_payload(diagnostic_payload: &str, proof_fields: &str) -> String {
    match (diagnostic_payload.is_empty(), proof_fields.is_empty()) {
        (_, true) => diagnostic_payload.to_string(),
        (true, false) => proof_fields.to_string(),
        (false, false) => format!("{diagnostic_payload} {proof_fields}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DispatchBlockedUserFacingOutcome {
    outcome: &'static str,
    class: &'static str,
    next_action: &'static str,
    unblocker: Option<&'static str>,
}

impl DispatchBlockedUserFacingOutcome {
    const fn log_fields(self) -> DispatchBlockedUserFacingOutcomeFields {
        DispatchBlockedUserFacingOutcomeFields(self)
    }
}

struct DispatchBlockedUserFacingOutcomeFields(DispatchBlockedUserFacingOutcome);

impl std::fmt::Display for DispatchBlockedUserFacingOutcomeFields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let outcome = self.0;
        write!(
            f,
            "ui_outcome_contract={} ui_outcome={} ui_outcome_class={} next_action={}",
            DISPATCH_BLOCKED_USER_FACING_OUTCOME_CONTRACT_VERSION,
            outcome.outcome,
            outcome.class,
            outcome.next_action
        )?;
        if let Some(unblocker) = outcome.unblocker {
            write!(f, " unblocker={unblocker}")?;
        }
        Ok(())
    }
}

pub fn dispatch_blocked_user_facing_outcome_fields(stage: &str, reason: &str) -> String {
    dispatch_blocked_user_facing_outcome_fields_disregarded(stage, reason, false)
}

/// [`dispatch_blocked_user_facing_outcome_fields`] with the operator's
/// `#blockerdisregard` of the `actor_turn_busy` catch-all.
///
/// A non-permission busy turn then reports the same fields as
/// `actor_busy_draining` (`queued_behind_owner`, wait). The controller still
/// refuses to inject. Permission prompts, history search, `queue_paused`, and
/// `actor_turn_observation_unavailable` keep their own outcomes.
pub fn dispatch_blocked_user_facing_outcome_fields_disregarded(
    stage: &str,
    reason: &str,
    disregard_actor_turn_busy: bool,
) -> String {
    if dispatch_history_search_recovery_hint(stage, reason).is_some() {
        return agent_doc_flow::outcome::blocked_with_exact_unblocker_fields(
            "cancel_pane_history_search",
        );
    }
    if disregard_actor_turn_busy
        && stage == "actor_turn_busy"
        && !reason.to_ascii_lowercase().contains("permission")
    {
        return DispatchBlockedUserFacingOutcome {
            outcome: "queued_behind_owner",
            class: "ok",
            next_action: "wait_for_owner_turn_to_drain",
            unblocker: None,
        }
        .log_fields()
        .to_string();
    }
    let lower = reason.to_ascii_lowercase();
    let outcome = if stage == "actor_turn_observation_unavailable" {
        // The controller could not read the owner pane (for example a tmux
        // timeout), so it refused to inject blind. Nothing about queue control
        // is involved; the catch-all `resume_or_clear_queue_control` unblocker
        // sent operators to the wrong place. Retrying the run is the remedy.
        DispatchBlockedUserFacingOutcome {
            outcome: "pane_observation_unavailable",
            class: DISPATCH_RECOVERABLE_OUTCOME_CLASS,
            next_action: DISPATCH_RETRY_DISPATCH_NEXT_ACTION,
            unblocker: None,
        }
    } else if stage == "actor_busy_draining" {
        DispatchBlockedUserFacingOutcome {
            outcome: "queued_behind_owner",
            class: "ok",
            next_action: "wait_for_owner_turn_to_drain",
            unblocker: None,
        }
    } else if stage == "queue_paused" && pause_reason_is_stale_supervisor_churn_stop(reason) {
        DispatchBlockedUserFacingOutcome {
            outcome: "recovered_and_retried",
            class: "recoverable",
            next_action: "continue_after_recovery_retry",
            unblocker: None,
        }
    } else if lower.contains("file cache conflict")
        || lower.contains("component conflict")
        || lower.contains("typed_component_drift")
    {
        DispatchBlockedUserFacingOutcome {
            outcome: "real_component_conflict",
            class: "blocked",
            next_action: "resolve_component_conflict",
            unblocker: None,
        }
    } else if lower.contains("zero drainable")
        || lower.contains("no drainable")
        || lower.contains("undrainable")
    {
        DispatchBlockedUserFacingOutcome {
            outcome: "no_drainable_work",
            class: "ok",
            next_action: "no_agent_action",
            unblocker: None,
        }
    } else if lower.contains("operator-verify")
        || lower.contains("operator proof")
        || lower.contains("manual review")
    {
        DispatchBlockedUserFacingOutcome {
            outcome: "deferred_for_operator_proof",
            class: "operator",
            next_action: "operator_proof_required",
            unblocker: None,
        }
    } else {
        DispatchBlockedUserFacingOutcome {
            outcome: "blocked_with_exact_unblocker",
            class: "blocked",
            next_action: "follow_unblocker",
            unblocker: Some("resume_or_clear_queue_control"),
        }
    };

    outcome.log_fields().to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchBlockedProofFacts<'a> {
    pub stage: &'a str,
    pub reason: &'a str,
    pub blocked_head: Option<&'a str>,
    pub trigger: Option<&'a str>,
    /// Document recorded `dispatch=actor_turn_busy` (`#blockerdisregard`).
    pub disregard_actor_turn_busy: bool,
}

pub fn dispatch_blocked_proof_fields(facts: DispatchBlockedProofFacts<'_>) -> String {
    let mut fields = Vec::new();
    fields.push(dispatch_blocked_user_facing_outcome_fields_disregarded(
        facts.stage,
        facts.reason,
        facts.disregard_actor_turn_busy,
    ));
    if let Some(head) = facts.blocked_head {
        fields.push(format!("blocked_head_bytes={}", head.len()));
        fields.push(format!("blocked_head_sha256={}", sha256_hex(head)));
    }
    if let Some(trigger) = facts.trigger {
        fields.push(format!("trigger_bytes={}", trigger.len()));
        fields.push(format!("trigger_sha256={}", sha256_hex(trigger)));
    }
    fields.join(" ")
}

pub fn recent_lines_contain_trigger(content: &str, trigger: &str) -> bool {
    let recent_lines: Vec<String> = content.lines().rev().take(8).map(strip_ansi).collect();
    recent_lines
        .iter()
        .any(|line| line_contains_trigger(line, trigger))
        || recent_lines_contain_wrapped_trigger(&recent_lines, trigger)
}

pub fn line_contains_trigger(line: &str, trigger: &str) -> bool {
    let mut offset = 0usize;
    while let Some(found) = line[offset..].find(trigger) {
        let start = offset + found;
        let end = start + trigger.len();
        let prev_ok = line[..start]
            .chars()
            .next_back()
            .map(|ch| ch.is_whitespace() || matches!(ch, '>' | '\u{276f}' | '\u{23f5}'))
            .unwrap_or(true);
        let next_ok = line[end..]
            .chars()
            .next()
            .map(|ch| ch.is_whitespace())
            .unwrap_or(true);
        if prev_ok && next_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

pub fn compact_trigger_text(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

pub fn strip_leading_prompt_prefix(line: &str) -> &str {
    let trimmed = line.trim_start();
    for prompt in ["\u{276f}", ">", "\u{203a}", "\u{23f5}"] {
        if let Some(rest) = trimmed.strip_prefix(prompt) {
            return rest.trim_start();
        }
    }
    trimmed
}

pub fn shares_trigger_prefix(fragment: &str, trigger: &str) -> bool {
    let mut frag = fragment.chars();
    let mut trig = trigger.chars();
    loop {
        match (frag.next(), trig.next()) {
            (Some(left), Some(right)) if left == right => {}
            (Some(_), Some(_)) => return false,
            (None, _) | (_, None) => return true,
        }
    }
}

pub fn recent_lines_contain_wrapped_trigger(recent_lines_rev: &[String], trigger: &str) -> bool {
    let compact_trigger = compact_trigger_text(trigger);
    if compact_trigger.is_empty() {
        return false;
    }
    let lines: Vec<&String> = recent_lines_rev.iter().rev().collect();
    for start in 0..lines.len() {
        let first = compact_trigger_text(strip_leading_prompt_prefix(lines[start]));
        if first.is_empty() || !shares_trigger_prefix(&first, &compact_trigger) {
            continue;
        }
        let mut joined = first;
        if joined.contains(&compact_trigger) {
            return true;
        }
        for next in lines.iter().skip(start + 1).take(3) {
            joined.push_str(&compact_trigger_text(next));
            if joined.contains(&compact_trigger) {
                return true;
            }
            if joined.len() > compact_trigger.len() + 32 {
                break;
            }
        }
    }
    false
}

/// Pure in-content decision for whether the dispatch payload is already
/// pending in the harness's current input.
pub fn dispatch_payload_pending_in_current_input(
    content: &str,
    payload: &str,
    is_dispatch_ready_prompt_line: impl Fn(&str) -> bool,
    is_prompt_line: impl Fn(&str) -> bool,
) -> bool {
    if agent_doc_queue::queue_command::is_context_clear_command(payload) {
        return agent_doc_turn_executor_tmux::context_clear::context_clear_command_visible_in_active_input(
            content,
            payload,
            is_dispatch_ready_prompt_line,
        );
    }
    // `#ghostsuggestresubmit`: Claude Code (and Codex) render a prompt
    // suggestion — often the last trigger verbatim — dim inside an EMPTY
    // composer. Stripped of ANSI it is byte-identical to a stranded draft, so
    // the idle drain answered `payload_already_pending=true` and sent a bare
    // Enter that an empty composer ignores; the queue head never dispatched.
    // Observed 2026-10-11 on pane %180 (`src/haiven-dev/tasks/sdk.md`). A dim
    // composer body is never pending input: blank it to its prompt glyph before
    // matching, keeping the prompt row itself as "a later prompt line".
    let content = mask_dim_placeholder_prompt_bodies(content);
    recent_lines_contain_trigger(&content, payload)
        || route_trigger_visible_in_current_draft(&content, payload, is_prompt_line)
}

/// Replace each raw prompt line whose body renders dim (a ghost suggestion or
/// placeholder) with its bare prompt glyph, leaving every other line as is.
fn mask_dim_placeholder_prompt_bodies(content: &str) -> std::borrow::Cow<'_, str> {
    if !content
        .lines()
        .any(agent_doc_turn_executor_tmux::prompt::prompt_line_body_is_dim_placeholder)
    {
        return std::borrow::Cow::Borrowed(content);
    }
    let masked = content
        .lines()
        .map(|line| {
            if agent_doc_turn_executor_tmux::prompt::prompt_line_body_is_dim_placeholder(line) {
                let glyph = strip_ansi(line)
                    .chars()
                    .find(|ch| matches!(ch, '>' | '\u{203a}' | '\u{276f}'))
                    .unwrap_or('\u{276f}');
                glyph.to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::borrow::Cow::Owned(masked)
}

pub fn route_trigger_visible_in_current_draft(
    content: &str,
    trigger: &str,
    is_prompt_line: impl Fn(&str) -> bool,
) -> bool {
    let recent_lines: Vec<String> = content
        .lines()
        .rev()
        .map(strip_ansi)
        .filter(|line| !line.trim().is_empty())
        .take(16)
        .collect();
    let lines: Vec<&String> = recent_lines.iter().rev().collect();
    // `#runsubmitfirstmatch`: scan NEWEST-first. The question is only ever about
    // the CURRENT draft, and the same trigger legitimately appears earlier in
    // the window as consumed transcript. Returning on the oldest occurrence
    // answered for that consumed copy instead: a prompt line follows it (the
    // stranded draft itself is one), so the predicate said "not visible" and the
    // pass-through repair logged `outcome=cleared enters_sent=0` over a composer
    // that still held the trigger. Observed 2026-09-20 on pane %19 for
    // `src/haiven-dev/tasks/contracts.md`, where an 11:59 consumed
    // `agent-doc …/contracts.md` sat 12 non-empty lines above the 16:05 draft of
    // the same trigger. Taking the newest occurrence keeps the
    // `#autotriggerscrollbackecho` protection intact — a newest occurrence that
    // really is consumed still has a later prompt line and still answers false.
    for start in (0..lines.len()).rev() {
        if !line_contains_trigger(lines[start], trigger)
            && !line_contains_equivalent_agent_doc_path_trigger(lines[start], trigger)
            && !wrapped_trigger_starts_at_line(&lines, start, trigger)
        {
            continue;
        }
        let later_has_prompt = lines
            .iter()
            .skip(start + 1)
            .any(|line| !is_persistent_status_footer_line(line) && is_prompt_line(line));
        return !later_has_prompt;
    }
    false
}

/// Claude Code renders a persistent permission-mode footer *below* the
/// composer (`⏵⏵ bypass permissions on (shift+tab to cycle)`,
/// `⏵⏵ accept edits on · …`). `HarnessConfig::is_prompt_line` matches that
/// line on purpose — elsewhere it is a legitimate idle/readiness cue — but it
/// is chrome, not a composer prompt: it renders identically under a drafted
/// composer and an empty one.
///
/// `#runfilesubmit`: counting it as "a later prompt line" made
/// [`route_trigger_visible_in_current_draft`] return `false` for *every*
/// stranded Claude draft, which silently disabled the visible-draft `Enter`
/// recovery on the one harness that needed it.
pub fn is_persistent_status_footer_line(line: &str) -> bool {
    strip_ansi(line).trim().starts_with("\u{23f5}\u{23f5} ")
}

fn line_contains_equivalent_agent_doc_path_trigger(line: &str, trigger: &str) -> bool {
    let Some(trigger_path) = single_agent_doc_path_arg(trigger) else {
        return false;
    };
    let stripped = strip_leading_prompt_prefix(line);
    let tokens: Vec<&str> = stripped.split_whitespace().collect();
    for pair in tokens.windows(2) {
        let [command, path_arg] = pair else {
            continue;
        };
        if is_agent_doc_command_token(command)
            && agent_doc_path_args_equivalent(path_arg, trigger_path)
        {
            return true;
        }
    }
    false
}

fn single_agent_doc_path_arg(command_line: &str) -> Option<&str> {
    let stripped = strip_leading_prompt_prefix(command_line);
    let mut tokens = stripped.split_whitespace();
    let command = tokens.next()?;
    if !is_agent_doc_command_token(command) {
        return None;
    }
    let path_arg = tokens.next()?;
    if tokens.next().is_some() {
        return None;
    }
    Some(path_arg)
}

fn is_agent_doc_command_token(token: &str) -> bool {
    let token = token.trim_matches(|ch| matches!(ch, '"' | '\'' | '`'));
    token == "agent-doc" || token == "/agent-doc"
}

#[derive(Debug, PartialEq, Eq)]
struct AgentDocPathArg {
    absolute: bool,
    components: Vec<String>,
}

fn agent_doc_path_arg(token: &str) -> Option<AgentDocPathArg> {
    let trimmed = token.trim_matches(|ch| matches!(ch, '"' | '\'' | '`'));
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    let slash_normalized = trimmed.replace('\\', "/");
    let mut components = Vec::new();
    for component in slash_normalized.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            return None;
        }
        components.push(component.to_string());
    }
    if components.is_empty() {
        return None;
    }
    Some(AgentDocPathArg {
        absolute: slash_normalized.starts_with('/'),
        components,
    })
}

fn agent_doc_path_args_equivalent(visible: &str, trigger: &str) -> bool {
    let Some(visible) = agent_doc_path_arg(visible) else {
        return false;
    };
    let Some(trigger) = agent_doc_path_arg(trigger) else {
        return false;
    };
    if visible.components == trigger.components {
        return true;
    }
    if visible.absolute == trigger.absolute {
        return false;
    }
    let (absolute, relative) = if visible.absolute {
        (&visible, &trigger)
    } else {
        (&trigger, &visible)
    };
    absolute.components.ends_with(&relative.components)
}

fn wrapped_trigger_starts_at_line(lines: &[&String], start: usize, trigger: &str) -> bool {
    let compact_trigger = compact_trigger_text(trigger);
    if compact_trigger.is_empty() {
        return false;
    }
    let first = compact_trigger_text(strip_leading_prompt_prefix(lines[start]));
    if first.is_empty() || !shares_trigger_prefix(&first, &compact_trigger) {
        return false;
    }
    let mut joined = first;
    if joined.contains(&compact_trigger) {
        return true;
    }
    for next in lines.iter().skip(start + 1).take(3) {
        joined.push_str(&compact_trigger_text(next));
        if joined.contains(&compact_trigger) {
            return true;
        }
        if joined.len() > compact_trigger.len() + 32 {
            break;
        }
    }
    false
}

fn strip_ansi(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if let Some(next) = chars.next()
                && next == '['
            {
                for c2 in chars.by_ref() {
                    if c2.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            result.push(c);
        }
    }
    result
}

pub const CODEX_HISTORY_SEARCH_RECOVERY_HINT: &str =
    "Press Escape in the Codex pane to cancel history search, then retry Run Agent Doc.";

pub fn dispatch_history_search_recovery_hint(stage: &str, reason: &str) -> Option<&'static str> {
    (stage == "actor_turn_busy" && is_codex_shell_search_blocker(Some(reason)))
        .then_some(CODEX_HISTORY_SEARCH_RECOVERY_HINT)
}

/// Classify the history-search reasons emitted by Codex pane observation.
pub fn is_codex_shell_search_blocker(blocker_reason: Option<&str>) -> bool {
    matches!(
        blocker_reason,
        Some("interactive shell reverse-i-search") | Some("interactive shell history search")
    )
}

pub fn normalize_context_session(context_session: Option<&str>) -> Option<&str> {
    context_session.and_then(|session| {
        let trimmed = session.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    })
}

pub fn is_stash_window_name(window_name: &str) -> bool {
    window_name == "stash" || window_name.starts_with("stash-")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchActorState {
    Ready,
    Busy,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RouteDecision {
    ReuseReady,
    WaitForReady,
    FreshRestart,
    StartNew,
    FailClosed,
}

impl RouteDecision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReuseReady => "reuse_ready",
            Self::WaitForReady => "wait_for_ready",
            Self::FreshRestart => "fresh_restart",
            Self::StartNew => "start_new",
            Self::FailClosed => "fail_closed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorDispatchState {
    Ready,
    Starting,
    Busy,
    WaitingInput,
    Blocked,
    Closed,
    Missing,
}

impl ActorDispatchState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Starting => "starting",
            Self::Busy => "busy",
            Self::WaitingInput => "waiting_input",
            Self::Blocked => "blocked",
            Self::Closed => "closed",
            Self::Missing => "missing",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReopenMode {
    Managed,
    DispatchOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutedReopenFacts {
    pub actor_state: ActorDispatchState,
    pub prompt_ready: bool,
    pub has_prompt_bearing_work: bool,
    pub mode: ReopenMode,
    pub degraded_authority: bool,
    pub dispatch_eligible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutedReopenOutcome {
    pub decision: RouteDecision,
    pub reason: &'static str,
}

pub fn decide_authoritative_reopen(facts: RoutedReopenFacts) -> RoutedReopenOutcome {
    if facts.degraded_authority || !facts.dispatch_eligible {
        return RoutedReopenOutcome {
            decision: RouteDecision::FailClosed,
            reason: "degraded_authority",
        };
    }

    match facts.actor_state {
        ActorDispatchState::Ready if facts.prompt_ready => RoutedReopenOutcome {
            decision: RouteDecision::ReuseReady,
            reason: "ready_prompt",
        },
        ActorDispatchState::Ready => RoutedReopenOutcome {
            decision: RouteDecision::WaitForReady,
            reason: "ready_without_prompt_proof",
        },
        ActorDispatchState::Starting => RoutedReopenOutcome {
            decision: RouteDecision::WaitForReady,
            reason: "starting_requires_prompt_ready_barrier",
        },
        ActorDispatchState::Busy if facts.mode == ReopenMode::Managed => RoutedReopenOutcome {
            decision: RouteDecision::ReuseReady,
            reason: "managed_busy_actor_can_queue_once",
        },
        ActorDispatchState::Busy => RoutedReopenOutcome {
            decision: RouteDecision::FailClosed,
            reason: "dispatch_only_busy_actor_not_ready",
        },
        ActorDispatchState::WaitingInput
        | ActorDispatchState::Blocked
        | ActorDispatchState::Closed => RoutedReopenOutcome {
            decision: RouteDecision::FailClosed,
            reason: "actor_terminal_or_protected_state",
        },
        ActorDispatchState::Missing if facts.has_prompt_bearing_work => RoutedReopenOutcome {
            decision: RouteDecision::StartNew,
            reason: "missing_actor_with_prompt_work",
        },
        ActorDispatchState::Missing => RoutedReopenOutcome {
            decision: RouteDecision::StartNew,
            reason: "missing_actor",
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthoritativeActorDispatchAction {
    FocusOnly,
    DispatchOnlyBusyQueue,
    RecoverDispatchOnlyWaitingInput,
    ManagedSupervisorQueue,
    FailClosed,
    DispatchOnlyDirectPane,
    ManagedSupervisorIpc,
    /// GH #319: an automated background dispatch found the
    /// authoritative actor mid-turn (`busy`) or awaiting operator input
    /// (`waiting_input`). Submit nothing, preserve focus/layout, and report a
    /// deferral so the automated caller retries after its own backoff.
    DeferAutomatedBehindLiveTurn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthoritativeActorDispatchIntent {
    PromptAware,
    PlainTrigger,
}

/// Who asked for a routed dispatch (GH #319).
///
/// The plain-trigger busy pass-through (`route --dispatch-only --plain-trigger`
/// into a `busy`/`waiting_input` actor) is real-time steering: the operator
/// clicked Run Agent Doc while watching the turn and chose to send. An automated
/// background caller (the controller orphan drain) has no operator watching the
/// pane and no steering intent, so the same transport would type a trigger into
/// a running turn. The origin is therefore part of the dispatch facts, not a
/// property of the trigger text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthoritativeActorDispatchOrigin {
    /// An operator-initiated route (editor Run Agent Doc, CLI `agent-doc route`).
    #[default]
    Operator,
    /// Controller-originated recovery work (orphan drain) with no operator
    /// watching the pane. It must defer behind a live turn, never submit into it.
    AutomatedBackground,
}

impl AuthoritativeActorDispatchOrigin {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::AutomatedBackground => "automated_background",
        }
    }
}

/// GH #319: whether an automated background dispatch must defer instead of
/// submitting because the actor is running a turn or waiting on the operator.
///
/// Only `busy` and `waiting_input` are claimed here: those are exactly the
/// states the operator plain-trigger pass-through would otherwise type into.
/// `starting`, `blocked`, `closed`, and `missing` keep their existing
/// fail-closed/start handling, and `ready` dispatches normally.
pub const fn automated_dispatch_defers_behind_live_turn(
    origin: AuthoritativeActorDispatchOrigin,
    actor_state: ActorDispatchState,
) -> bool {
    matches!(
        origin,
        AuthoritativeActorDispatchOrigin::AutomatedBackground
    ) && matches!(
        actor_state,
        ActorDispatchState::Busy | ActorDispatchState::WaitingInput
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectPaneSubmitPolicy {
    ObserveHarnessAcceptance,
    PassThroughSingleSubmit,
}

pub const fn classify_direct_pane_submit_policy(
    intent: AuthoritativeActorDispatchIntent,
) -> DirectPaneSubmitPolicy {
    match intent {
        AuthoritativeActorDispatchIntent::PromptAware => {
            DirectPaneSubmitPolicy::ObserveHarnessAcceptance
        }
        AuthoritativeActorDispatchIntent::PlainTrigger => {
            DirectPaneSubmitPolicy::PassThroughSingleSubmit
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteCloseoutDrainPolicy {
    DrainBeforeDispatch,
}

/// What an authoritative route does before entering closeout recovery.
///
/// An operator clicking Run Agent Doc while the matching actor is visibly busy
/// is an explicit real-time send. The route must inspect that live composer
/// before it starts the (up to 30 second) closeout drain: when the pane confirms
/// the turn is running, the document diff belongs to that turn and can be
/// delivered immediately. Every other shape keeps the closeout boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteCloseoutEntryPlan {
    ProbeLiveTurnForExplicitSend,
    DrainBeforeDispatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteCloseoutEntryFacts {
    pub mode: ReopenMode,
    pub intent: AuthoritativeActorDispatchIntent,
    pub origin: AuthoritativeActorDispatchOrigin,
    pub actor_state: ActorDispatchState,
    pub open_cycle: bool,
}

/// Pure entry-plan projection for the closeout/explicit-send boundary.
///
/// The probe is deliberately narrower than the later pane dispatch policy. It
/// cannot start a second turn: the I/O adapter may bypass the drain only after
/// the same pane also exposes a harness-specific active-turn cue. Automated
/// recovery has no operator steering intent and therefore never takes it.
pub fn classify_route_closeout_entry_plan(
    facts: RouteCloseoutEntryFacts,
) -> RouteCloseoutEntryPlan {
    if facts.mode == ReopenMode::DispatchOnly
        && facts.intent == AuthoritativeActorDispatchIntent::PlainTrigger
        && matches!(facts.origin, AuthoritativeActorDispatchOrigin::Operator)
        && facts.actor_state == ActorDispatchState::Busy
        && facts.open_cycle
    {
        RouteCloseoutEntryPlan::ProbeLiveTurnForExplicitSend
    } else {
        RouteCloseoutEntryPlan::DrainBeforeDispatch
    }
}

/// Every routed trigger must cross the prior cycle's terminal closeout boundary.
/// Plain triggers remain transport-only after admission, but they may not overtake
/// an unresolved response or retained component write.
pub const fn classify_route_closeout_drain_policy(
    _mode: ReopenMode,
    _intent: AuthoritativeActorDispatchIntent,
) -> RouteCloseoutDrainPolicy {
    RouteCloseoutDrainPolicy::DrainBeforeDispatch
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthoritativeActorDispatchActionFacts {
    pub mode: ReopenMode,
    pub actor_state: ActorDispatchState,
    pub has_prompt_bearing_work: bool,
    pub reopen_decision: RouteDecision,
    pub intent: AuthoritativeActorDispatchIntent,
    pub origin: AuthoritativeActorDispatchOrigin,
}

pub fn classify_authoritative_actor_dispatch_action(
    facts: AuthoritativeActorDispatchActionFacts,
) -> AuthoritativeActorDispatchAction {
    // GH #319: checked before the plain-trigger pass-through,
    // which is operator steering only. An automated caller never inherits it.
    if automated_dispatch_defers_behind_live_turn(facts.origin, facts.actor_state) {
        return AuthoritativeActorDispatchAction::DeferAutomatedBehindLiveTurn;
    }
    if facts.mode == ReopenMode::DispatchOnly
        && facts.intent == AuthoritativeActorDispatchIntent::PlainTrigger
        && matches!(
            facts.actor_state,
            ActorDispatchState::Ready | ActorDispatchState::Busy | ActorDispatchState::WaitingInput
        )
    {
        return AuthoritativeActorDispatchAction::DispatchOnlyDirectPane;
    }
    if actor_dispatch_blocker_reason(facts.actor_state).is_some() {
        if !facts.has_prompt_bearing_work {
            return AuthoritativeActorDispatchAction::FocusOnly;
        }
        if facts.mode == ReopenMode::DispatchOnly
            && actor_can_queue_optimistically(facts.actor_state)
            && facts.reopen_decision == RouteDecision::FailClosed
        {
            return AuthoritativeActorDispatchAction::DispatchOnlyBusyQueue;
        }
        if facts.mode == ReopenMode::DispatchOnly
            && actor_waiting_input_recoverable(facts.actor_state)
        {
            return AuthoritativeActorDispatchAction::RecoverDispatchOnlyWaitingInput;
        }
        if facts.reopen_decision == RouteDecision::ReuseReady
            && actor_can_queue_optimistically(facts.actor_state)
        {
            return AuthoritativeActorDispatchAction::ManagedSupervisorQueue;
        }
        return AuthoritativeActorDispatchAction::FailClosed;
    }

    match facts.mode {
        ReopenMode::DispatchOnly => AuthoritativeActorDispatchAction::DispatchOnlyDirectPane,
        ReopenMode::Managed => AuthoritativeActorDispatchAction::ManagedSupervisorIpc,
    }
}

pub fn dispatch_only_focus_only_should_fail_closed(
    mode: ReopenMode,
    actor_state: ActorDispatchState,
) -> bool {
    mode == ReopenMode::DispatchOnly && actor_state == ActorDispatchState::Busy
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptReadyBarrierFacts {
    pub actor_state: ActorDispatchState,
    pub prompt_ready: bool,
    pub dispatch_eligible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptReadyBarrierDecision {
    Ready,
    Terminal,
    Continue,
}

pub fn classify_prompt_ready_barrier(facts: PromptReadyBarrierFacts) -> PromptReadyBarrierDecision {
    if facts.actor_state == ActorDispatchState::Ready
        && facts.prompt_ready
        && facts.dispatch_eligible
    {
        return PromptReadyBarrierDecision::Ready;
    }
    if busy_projection_repaired_by_ready_prompt(facts.actor_state, facts.prompt_ready)
        && facts.dispatch_eligible
    {
        return PromptReadyBarrierDecision::Ready;
    }
    if actor_start_wait_terminal_state(facts.actor_state) {
        return PromptReadyBarrierDecision::Terminal;
    }
    PromptReadyBarrierDecision::Continue
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthoritativeActorReadyFacts {
    pub pane_id: String,
    pub generation: u64,
    pub actor_state: ActorDispatchState,
    pub supervisor_health: String,
    pub runtime_state: String,
    pub prompt_ready: bool,
    pub last_transition_reason: String,
    pub last_transition_caller: String,
}

impl AuthoritativeActorReadyFacts {
    pub fn log_fields(&self) -> String {
        format!(
            "pane={} generation={} actor_state={} supervisor_health={} runtime_state={} prompt_ready={} last_transition_reason={} last_transition_caller={}",
            self.pane_id,
            self.generation,
            self.actor_state.as_str(),
            self.supervisor_health,
            self.runtime_state,
            self.prompt_ready,
            self.last_transition_reason,
            self.last_transition_caller
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthoritativePromptReadyBarrierFacts<'a> {
    pub ready_facts: &'a AuthoritativeActorReadyFacts,
    pub dispatch_eligible: bool,
}

pub fn classify_authoritative_prompt_ready_barrier(
    facts: AuthoritativePromptReadyBarrierFacts<'_>,
) -> PromptReadyBarrierDecision {
    classify_prompt_ready_barrier(PromptReadyBarrierFacts {
        actor_state: facts.ready_facts.actor_state,
        prompt_ready: facts.ready_facts.prompt_ready,
        dispatch_eligible: facts.dispatch_eligible,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyStartingPaneActorReadyFacts<'a> {
    pub requested_pane: &'a str,
    pub ready_facts: &'a AuthoritativeActorReadyFacts,
    pub dispatch_eligible: bool,
}

pub fn dispatch_only_starting_pane_actor_ready(
    facts: DispatchOnlyStartingPaneActorReadyFacts<'_>,
) -> bool {
    facts.ready_facts.pane_id == facts.requested_pane
        && facts.ready_facts.actor_state == ActorDispatchState::Ready
        && matches!(
            classify_authoritative_prompt_ready_barrier(AuthoritativePromptReadyBarrierFacts {
                ready_facts: facts.ready_facts,
                dispatch_eligible: facts.dispatch_eligible,
            }),
            PromptReadyBarrierDecision::Ready
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartingActorLogFacts<'a> {
    pub file_display: &'a str,
    pub harness_binary: &'a str,
    pub timeout: Duration,
    pub elapsed: Duration,
    pub ready_facts: &'a AuthoritativeActorReadyFacts,
}

pub fn starting_actor_not_ready_log_line(facts: StartingActorLogFacts<'_>) -> String {
    format!(
        "{} file={} harness={} timeout_ms={} elapsed_ms={} {}",
        OpsLogEvent::RouteAuthoritativeActorStartingNotReady,
        facts.file_display,
        facts.harness_binary,
        facts.timeout.as_millis(),
        facts.elapsed.as_millis(),
        facts.ready_facts.log_fields()
    )
}

/// A startup record is also settled when the current authoritative actor owns
/// the requested pane and the pane exposes a recognized busy or interactive
/// blocker. The actor may already have transitioned from `Ready` to `Busy`
/// because a turn started. That state is not safe for direct injection, but it
/// must leave the startup wait so the normal blocker path can queue behind the
/// active turn or return its precise interactive-state recovery instruction.
pub fn dispatch_only_starting_pane_actor_settled(
    facts: DispatchOnlyStartingPaneActorReadyFacts<'_>,
    recognized_pane_blocker: bool,
) -> bool {
    dispatch_only_starting_pane_actor_ready(facts)
        || (facts.ready_facts.pane_id == facts.requested_pane
            && matches!(
                facts.ready_facts.actor_state,
                ActorDispatchState::Ready | ActorDispatchState::Busy
            )
            && facts.dispatch_eligible
            && recognized_pane_blocker)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyReadyProbeResolutionFacts {
    pub historical_probe_required: bool,
    pub authoritative_actor_settled: bool,
}

/// Resolve the startup-log projection against the current authoritative actor.
///
/// The session log is a useful ingress source for an actor that may still be
/// starting, but it is historical. A current-generation actor that is already
/// settled must win so dispatch does not spend the full startup timeout waiting
/// on a state that has already advanced.
pub const fn dispatch_only_effective_ready_probe_required(
    facts: DispatchOnlyReadyProbeResolutionFacts,
) -> bool {
    facts.historical_probe_required && !facts.authoritative_actor_settled
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyRouteCycleStamp<'a> {
    pub cycle_id: Option<&'a str>,
    pub phase: Option<CyclePhase>,
}

/// An open cycle owns the document turn and therefore owns the next pane input.
///
/// Route evaluates this at the actual send edge, not only during its earlier
/// closeout drain. Another ingress path can open a cycle while route waits for
/// supervisor recycle/readiness, and treating that cycle as route's new
/// baseline would otherwise allow a duplicate trigger into the live turn.
pub const fn dispatch_only_route_cycle_owns_input(stamp: DispatchOnlyRouteCycleStamp<'_>) -> bool {
    matches!(
        stamp.phase,
        Some(
            CyclePhase::PreflightStarted | CyclePhase::ResponseCaptured | CyclePhase::WriteApplied
        )
    )
}

/// A newer non-abandoned cycle for this document owns the operator's intent.
///
/// This is evaluated immediately before pane input. It prevents a route that
/// was waiting for readiness from injecting or queueing a duplicate after the
/// operator (or another ingress event) has already started the same document.
pub fn dispatch_only_route_superseded_by_new_cycle(
    baseline: DispatchOnlyRouteCycleStamp<'_>,
    current: DispatchOnlyRouteCycleStamp<'_>,
) -> bool {
    current.cycle_id.is_some()
        && current.cycle_id != baseline.cycle_id
        && current.phase != Some(CyclePhase::Abandoned)
}

pub fn starting_actor_ready_log_line(
    file_display: &str,
    harness_binary: &str,
    elapsed: Duration,
    facts: &AuthoritativeActorReadyFacts,
) -> String {
    format!(
        "route_starting_actor_ready file={} harness={} elapsed_ms={} {}",
        file_display,
        harness_binary,
        elapsed.as_millis(),
        facts.log_fields()
    )
}

pub fn starting_actor_terminal_log_line(
    file_display: &str,
    harness_binary: &str,
    elapsed: Duration,
    facts: &AuthoritativeActorReadyFacts,
) -> String {
    format!(
        "route_authoritative_actor_starting_terminal file={} harness={} elapsed_ms={} {}",
        file_display,
        harness_binary,
        elapsed.as_millis(),
        facts.log_fields()
    )
}

pub fn starting_actor_timeout_coalesced_log_line(
    file_display: &str,
    harness_binary: &str,
    elapsed: Duration,
    facts: &AuthoritativeActorReadyFacts,
) -> String {
    format!(
        "{} file={} harness={} elapsed_ms={} {}",
        OpsLogEvent::RouteStartingActorTimeoutCoalesced,
        file_display,
        harness_binary,
        elapsed.as_millis(),
        facts.log_fields()
    )
}

pub const fn actor_start_wait_terminal_state(state: ActorDispatchState) -> bool {
    matches!(
        state,
        ActorDispatchState::Closed | ActorDispatchState::Blocked
    )
}

pub const fn actor_dispatch_blocker_reason(state: ActorDispatchState) -> Option<&'static str> {
    match state {
        ActorDispatchState::Ready => None,
        ActorDispatchState::Starting => Some("the authoritative actor is still starting"),
        ActorDispatchState::Busy => Some("the authoritative actor is busy"),
        ActorDispatchState::WaitingInput => {
            Some("the authoritative actor is waiting for user input")
        }
        ActorDispatchState::Closed => Some("the authoritative actor is closed"),
        ActorDispatchState::Blocked => Some("the authoritative actor is blocked"),
        ActorDispatchState::Missing => Some("the authoritative actor is missing"),
    }
}

pub const fn actor_can_queue_optimistically(state: ActorDispatchState) -> bool {
    matches!(state, ActorDispatchState::Busy)
}

pub const fn busy_projection_repaired_by_ready_prompt(
    actor_state: ActorDispatchState,
    prompt_ready: bool,
) -> bool {
    matches!(actor_state, ActorDispatchState::Busy) && prompt_ready
}

pub const fn actor_waiting_input_recoverable(state: ActorDispatchState) -> bool {
    matches!(state, ActorDispatchState::WaitingInput)
}

pub fn actor_recovery_hint(state: ActorDispatchState, file_display: &str) -> String {
    match state {
        ActorDispatchState::Starting => format!(
            "Wait for the pane to show a dispatch-ready prompt (`prompt_ready=true`), then rerun `agent-doc {file_display}`. If the pane stays stuck, restart the owner with `agent-doc start {file_display}`."
        ),
        ActorDispatchState::Busy => {
            "Wait for the active turn to finish before rerouting this document.".to_string()
        }
        ActorDispatchState::WaitingInput => format!(
            "Answer the supervisor prompt in the pane, or restart the owner with `agent-doc start {file_display}`."
        ),
        ActorDispatchState::Closed => {
            format!("Start a new owner with `agent-doc start {file_display}` before rerouting.")
        }
        ActorDispatchState::Blocked => format!(
            "Inspect the pane diagnostics, then restart the owner with `agent-doc start {file_display}`."
        ),
        ActorDispatchState::Ready | ActorDispatchState::Missing => String::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyPaneAutoFixOutcome {
    RetryRoute,
    RetryRouteAfterSupervisorRestart,
    RetryRouteAfterFreshRestart,
    FailClosed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusyPaneAutoFixFacts {
    pub test_hook_changed: bool,
    pub fix_made_changes: bool,
    pub supervisor_health: Option<SupervisorHealth>,
    pub restarted_supervisor: bool,
}

pub fn busy_existing_pane_auto_fix_outcome(facts: BusyPaneAutoFixFacts) -> BusyPaneAutoFixOutcome {
    if facts.restarted_supervisor {
        return BusyPaneAutoFixOutcome::RetryRouteAfterSupervisorRestart;
    }
    if facts.test_hook_changed || facts.fix_made_changes {
        return BusyPaneAutoFixOutcome::RetryRoute;
    }
    if matches!(facts.supervisor_health, Some(SupervisorHealth::Healthy)) {
        BusyPaneAutoFixOutcome::RetryRouteAfterFreshRestart
    } else {
        BusyPaneAutoFixOutcome::FailClosed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DegradedAuthoritativeActorFacts<'a> {
    pub actor_pane: &'a str,
    pub transition_caller: &'a str,
    pub transition_reason: &'a str,
    pub registered_pane: Option<&'a str>,
    pub live_owner_pane: Option<&'a str>,
}

pub fn can_use_degraded_authoritative_actor(facts: DegradedAuthoritativeActorFacts<'_>) -> bool {
    if facts.transition_caller == "register" && facts.transition_reason == "register" {
        return false;
    }
    facts.registered_pane == Some(facts.actor_pane)
        || facts.live_owner_pane == Some(facts.actor_pane)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DegradedAuthoritativeActorDirectSubmit<'a> {
    pub file_display: &'a str,
    pub pane_id: &'a str,
    pub harness_binary: &'a str,
    pub generation: u64,
    pub record_state: &'a str,
    pub supervisor_health: &'a str,
    pub runtime_actor_state: &'a str,
    pub reason: &'a str,
}

pub fn degraded_authoritative_actor_direct_submit_log_message(
    facts: DegradedAuthoritativeActorDirectSubmit<'_>,
) -> String {
    format!(
        "route_dispatch_only_authoritative_degraded_direct_pane file={} pane={} harness={} generation={} record_state={} supervisor_health={} runtime_actor_state={} reason={}",
        facts.file_display,
        facts.pane_id,
        facts.harness_binary,
        facts.generation,
        facts.record_state,
        facts.supervisor_health,
        facts.runtime_actor_state,
        facts.reason
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutedReopenGuardReason {
    AcceptedOnlyDispatchStartProof,
    StartingActorNotReady,
    StartingActorNotReadyUnpersisted,
    DispatchOnlyBusyActorNotReady,
    BlockedInInteractiveSubstate,
}

impl RoutedReopenGuardReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AcceptedOnlyDispatchStartProof => "accepted_only_dispatch_start_proof",
            Self::StartingActorNotReady => "starting_actor_not_ready",
            Self::StartingActorNotReadyUnpersisted => "starting_actor_not_ready_unpersisted",
            Self::DispatchOnlyBusyActorNotReady => "dispatch_only_busy_actor_not_ready",
            Self::BlockedInInteractiveSubstate => "blocked_in_interactive_substate",
        }
    }
}

pub fn prompt_ready_barrier_failed_event(reason: RoutedReopenGuardReason) -> FlowEvent {
    FlowEvent::new(
        FlowName::RoutedReopen,
        FlowStage::PromptReadyBarrier,
        FlowOutcome::FailedClosed,
    )
    .with_reason(reason.as_str())
}

pub fn dispatch_proof_failed_event(reason: RoutedReopenGuardReason) -> FlowEvent {
    FlowEvent::new(
        FlowName::RoutedReopen,
        FlowStage::DispatchProof,
        FlowOutcome::FailedClosed,
    )
    .with_reason(reason.as_str())
}

pub fn is_interactive_shell_substate_reason(reason: &str) -> bool {
    reason.trim_start().starts_with("interactive shell")
}

pub fn dispatch_only_blocked_guard_reason(blocker_reason: &str) -> RoutedReopenGuardReason {
    if is_interactive_shell_substate_reason(blocker_reason) {
        RoutedReopenGuardReason::BlockedInInteractiveSubstate
    } else {
        RoutedReopenGuardReason::DispatchOnlyBusyActorNotReady
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorLifecycleState {
    Starting,
    Ready,
    Busy,
    WaitingInput,
    Closed,
    Blocked,
}

pub fn effective_authoritative_actor_state(
    record_state: ActorLifecycleState,
    runtime_state: Option<ActorLifecycleState>,
) -> ActorLifecycleState {
    if matches!(
        record_state,
        ActorLifecycleState::Blocked | ActorLifecycleState::Closed
    ) {
        return record_state;
    }
    runtime_state.unwrap_or(record_state)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupMissRouteFacts {
    pub miss_timestamp: u64,
    pub registered_pane_is_live_owner: bool,
    pub pane_alive: bool,
    pub supervisor_health: DispatchRuntimeHealth,
    pub latest_start_matches_registered_pane: bool,
    pub latest_session_open: bool,
    pub latest_session_closed: bool,
    pub latest_start_timestamp: Option<u64>,
    pub latest_open_run_timestamp: Option<u64>,
}

fn startup_miss_runtime_missing(health: DispatchRuntimeHealth) -> bool {
    matches!(
        health,
        DispatchRuntimeHealth::Unreachable | DispatchRuntimeHealth::NoSocket
    )
}

pub fn startup_miss_requires_fresh_start(facts: StartupMissRouteFacts) -> bool {
    !facts.registered_pane_is_live_owner && startup_miss_runtime_missing(facts.supervisor_health)
}

pub fn startup_miss_superseded_by_later_open_start(facts: StartupMissRouteFacts) -> bool {
    facts.latest_session_open
        && facts.latest_start_matches_registered_pane
        && facts
            .latest_open_run_timestamp
            .is_some_and(|ts| ts > facts.miss_timestamp)
}

pub fn startup_miss_should_restart_live_owner(facts: StartupMissRouteFacts) -> bool {
    facts.registered_pane_is_live_owner
        && facts.latest_session_closed
        && facts.latest_start_matches_registered_pane
        && facts
            .latest_start_timestamp
            .is_some_and(|ts| ts <= facts.miss_timestamp)
}

pub fn startup_miss_should_fail_closed(facts: StartupMissRouteFacts) -> bool {
    facts.pane_alive
        && !facts.registered_pane_is_live_owner
        && startup_miss_runtime_missing(facts.supervisor_health)
        && facts.latest_session_open
}

/// Why a cold-start re-verify refuses an auto-start dispatch. The distinction
/// matters for diagnostics: a starting pane may still become submit-ready, while
/// a dead shell needs operator claim/restart recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoStartDispatchBlock {
    StartingPane,
    DeadShell(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoStartDispatchReadyFacts {
    pub pane_shows_dispatch_ready_prompt: bool,
    pub bare_shell_command: Option<String>,
}

pub fn classify_auto_start_dispatch_ready_block(
    facts: AutoStartDispatchReadyFacts,
) -> Option<AutoStartDispatchBlock> {
    if facts.pane_shows_dispatch_ready_prompt {
        None
    } else if let Some(command) = facts.bare_shell_command {
        Some(AutoStartDispatchBlock::DeadShell(command))
    } else {
        Some(AutoStartDispatchBlock::StartingPane)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadHarnessShellDispatchFacts {
    pub pane_shows_harness_prompt: bool,
    pub bare_shell_command: Option<String>,
}

pub fn classify_dead_harness_shell_dispatch_block(
    facts: DeadHarnessShellDispatchFacts,
) -> Option<String> {
    if facts.pane_shows_harness_prompt {
        None
    } else {
        facts.bare_shell_command
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchTargetBindFacts<'a> {
    pub pane: &'a str,
    pub pane_matches_file: bool,
    pub registered_file_display: Option<&'a str>,
    pub requested_file_display: &'a str,
    pub registered_is_live_owner: bool,
}

pub fn classify_dispatch_target_bind(facts: DispatchTargetBindFacts<'_>) -> Option<String> {
    if facts.pane_matches_file {
        return None;
    }
    if !facts.registered_is_live_owner {
        return None;
    }
    let registered_file_display = facts.registered_file_display?;
    Some(format!(
        "route dispatch target {} is registered for {}, not {}; refusing cross-file dispatch",
        facts.pane, registered_file_display, facts.requested_file_display
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchTargetMatchFacts<'a> {
    pub pane: &'a str,
    pub pane_matches_file: bool,
    pub registered_file_display: Option<&'a str>,
    pub requested_file_display: &'a str,
}

pub fn classify_dispatch_target_match(facts: DispatchTargetMatchFacts<'_>) -> Option<String> {
    if facts.pane_matches_file {
        return None;
    }
    if let Some(registered_file_display) = facts.registered_file_display {
        Some(format!(
            "route dispatch target {} is registered for {}, not {}; refusing cross-file dispatch",
            facts.pane, registered_file_display, facts.requested_file_display
        ))
    } else {
        Some(format!(
            "route dispatch target {} is not registered for {}; refusing unbound dispatch",
            facts.pane, facts.requested_file_display
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FreshDispatchTargetAfterReadyWaitFacts<'a> {
    pub requested_pane: &'a str,
    pub dispatch_file_display: &'a str,
    pub requested_file_display: &'a str,
    pub pane_matches_file: bool,
    pub same_session_rebound_pane: Option<&'a str>,
    pub registered_file_display: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreshDispatchTargetAfterReadyWaitDecision<'a> {
    KeepRequestedPane,
    UseReboundPane { pane: &'a str, log_line: String },
    RejectCrossFile { message: String },
    RegisterRequestedPane,
}

pub fn decide_fresh_dispatch_target_after_ready_wait(
    facts: FreshDispatchTargetAfterReadyWaitFacts<'_>,
) -> FreshDispatchTargetAfterReadyWaitDecision<'_> {
    if facts.pane_matches_file {
        return FreshDispatchTargetAfterReadyWaitDecision::KeepRequestedPane;
    }
    if let Some(registered_file_display) = facts.registered_file_display {
        if let Some(pane) = facts.same_session_rebound_pane {
            return FreshDispatchTargetAfterReadyWaitDecision::UseReboundPane {
                pane,
                log_line: format!(
                    "[route] fresh restart re-bound {} away from pane {} and onto authoritative pane {} before retry",
                    facts.dispatch_file_display, facts.requested_pane, pane
                ),
            };
        }
        return FreshDispatchTargetAfterReadyWaitDecision::RejectCrossFile {
            message: format!(
                "route dispatch target {} is registered for {}, not {}; refusing cross-file dispatch",
                facts.requested_pane, registered_file_display, facts.requested_file_display
            ),
        };
    }
    FreshDispatchTargetAfterReadyWaitDecision::RegisterRequestedPane
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreshStartAdmissionOutcome {
    AdmissionProjected,
    IdleNoOpKeep,
    /// (#jbtsiftnosub2) A no-cycle fresh start whose pane is back at a
    /// dispatch-ready prompt **but still shows the injected trigger sitting
    /// unsubmitted in the composer**. This is the JB-created-fresh-pane
    /// "prompt added but not submitted" drift: `wait_for_agent_ready` proved a
    /// transient ready prompt, the supervisor-IPC inject typed the trigger, but
    /// the submit key never registered against the still-initializing composer.
    /// The trigger must be resubmitted, not silently kept as a healthy idle
    /// no-op (which strands the operator's request forever).
    StrandedTriggerResubmit,
    GenuineMissReap,
}

pub const fn fresh_start_admission_outcome(
    admission_projected: bool,
    pane_dispatch_ready: bool,
    trigger_pending_in_composer: bool,
) -> FreshStartAdmissionOutcome {
    if admission_projected {
        FreshStartAdmissionOutcome::AdmissionProjected
    } else if pane_dispatch_ready && trigger_pending_in_composer {
        FreshStartAdmissionOutcome::StrandedTriggerResubmit
    } else if pane_dispatch_ready {
        FreshStartAdmissionOutcome::IdleNoOpKeep
    } else {
        FreshStartAdmissionOutcome::GenuineMissReap
    }
}

/// (#jbtsiftnosub2) Detect whether a freshly-created pane's capture still shows
/// the injected routed trigger sitting **unsubmitted** in the harness composer.
///
/// The capture is expected to already be ANSI-free AND ghost-free: capture with
/// `capture_pane_with_ansi` and pass the `composer_text_without_ghost_suggestions`
/// projection. A plain `capture_pane` is ANSI-free too, but it has lost the
/// styling that tells a ghost suggestion from typed text, so a ghost of the
/// trigger would match here (`#plaincaptureghost`).
///
/// ALL whitespace is stripped from both sides before the substring test so a
/// trigger wrapped across terminal columns — tmux splits a long token onto the
/// next line with a newline and no space — still matches.
/// On a genuinely-submitted turn the harness clears the composer and the
/// controller projects a document cycle (so this branch is never reached); on a
/// brand-new fresh
/// pane the only way the trigger literal can appear is the just-injected,
/// not-yet-submitted draft, so a whitespace-insensitive match cannot false-fire.
///
/// **Scope limit (`#autotriggerscrollbackecho`):** that "cannot false-fire"
/// premise holds ONLY for a brand-new fresh pane with empty scrollback. On a
/// long-lived pane the same literal appears in consumed transcript history and
/// in the harness's queued-input region, where it means *accepted*, not
/// *stranded*. Callers outside the fresh-pane path must use
/// `route_trigger_visible_in_current_draft`, which requires that no later prompt
/// line follows the match.
pub fn pane_composer_has_pending_trigger(pane_content: &str, trigger: &str) -> bool {
    let stripped_trigger = strip_all_whitespace(trigger);
    if stripped_trigger.is_empty() {
        return false;
    }
    strip_all_whitespace(pane_content).contains(&stripped_trigger)
}

fn strip_all_whitespace(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutedAdmissionFacts {
    pub baseline_cycle_open: bool,
    pub prompt_bearing_marker_present: bool,
}

pub fn should_require_routed_admission_projection(facts: RoutedAdmissionFacts) -> bool {
    facts.prompt_bearing_marker_present && !facts.baseline_cycle_open
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingAdmissionProjectionFacts<'a> {
    pub harness_binary: &'a str,
    pub live_child_for_file: bool,
}

pub fn should_optimistically_accept_missing_admission_projection(
    facts: MissingAdmissionProjectionFacts<'_>,
) -> bool {
    facts.harness_binary == "codex" && facts.live_child_for_file
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteSubmitObservation {
    Accepted,
    TriggerStillVisible,
    CaptureFailed,
    DispatchStartProven,
    AcceptedWithoutDispatchProof,
}

impl RouteSubmitObservation {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::TriggerStillVisible => "trigger_still_visible",
            Self::CaptureFailed => "capture_failed",
            Self::DispatchStartProven => "dispatch_start_proven",
            Self::AcceptedWithoutDispatchProof => "accepted_without_dispatch_start_proof",
        }
    }

    pub const fn issue(self) -> Option<&'static str> {
        match self {
            Self::TriggerStillVisible => Some("prompt_not_submitted"),
            Self::CaptureFailed => Some("submit_unverified_capture_failed"),
            Self::AcceptedWithoutDispatchProof => Some("accepted_without_dispatch_start_proof"),
            Self::Accepted | Self::DispatchStartProven => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteSubmitObservationFacts<'a> {
    pub file_display: &'a str,
    pub pane: &'a str,
    pub harness_binary: &'a str,
    pub phase: &'a str,
    pub observation: RouteSubmitObservation,
    pub trigger_visible: Option<bool>,
    pub elapsed_ms: u128,
    pub capture_len: Option<usize>,
    pub capture_hash: Option<&'a str>,
    pub proof: Option<RoutedDispatchStartProof>,
    pub editor_attempt_id: Option<&'a str>,
}

fn append_route_submit_evidence(message: &mut String, facts: RouteSubmitObservationFacts<'_>) {
    if let Some(trigger_visible) = facts.trigger_visible {
        message.push_str(&format!(" trigger_visible={trigger_visible}"));
    }
    if let Some(capture_len) = facts.capture_len {
        message.push_str(&format!(" capture_len={capture_len}"));
    }
    if let Some(capture_hash) = facts.capture_hash {
        message.push_str(&format!(" capture_hash={capture_hash}"));
    }
    if let Some(proof) = facts.proof {
        message.push_str(&format!(" proof={}", proof.dispatch_stage_label()));
    }
    if let Some(editor_attempt_id) = facts.editor_attempt_id {
        message.push_str(&format!(" editor_attempt_id={editor_attempt_id}"));
    }
}

pub fn route_submit_observation_message(facts: RouteSubmitObservationFacts<'_>) -> String {
    let mut message = format!(
        "route_submit_observation file={} pane={} harness={} phase={} result={} elapsed_ms={}",
        facts.file_display,
        facts.pane,
        facts.harness_binary,
        facts.phase,
        facts.observation.label(),
        facts.elapsed_ms
    );
    append_route_submit_evidence(&mut message, facts);
    if let Some(issue) = facts.observation.issue() {
        message.push_str(&format!(" issue={issue}"));
    }
    message
}

pub fn route_submit_issue_message(facts: RouteSubmitObservationFacts<'_>) -> Option<String> {
    let issue = facts.observation.issue()?;
    let mut message = format!(
        "{} file={} pane={} harness={} phase={} issue={} result={} elapsed_ms={}",
        OpsLogEvent::RouteSubmitIssue,
        facts.file_display,
        facts.pane,
        facts.harness_binary,
        facts.phase,
        issue,
        facts.observation.label(),
        facts.elapsed_ms
    );
    append_route_submit_evidence(&mut message, facts);
    Some(message)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutedTriggerPayloadFacts<'a> {
    pub harness_binary: &'a str,
    pub trigger: &'a str,
    pub payload: &'a str,
}

pub fn routed_trigger_payload_rejection(facts: RoutedTriggerPayloadFacts<'_>) -> Option<String> {
    if facts.harness_binary == "codex"
        && (facts.payload != facts.trigger
            || facts.payload.contains('\n')
            || facts.payload.contains('\r'))
    {
        Some(format!(
            "internal route bug: Codex reroute payload must stay the bare `agent-doc <FILE>` reopen; refusing to inject {:?}",
            facts.payload
        ))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchInjectLogFacts<'a> {
    pub file_display: &'a str,
    pub pane: &'a str,
    pub harness_binary: &'a str,
    pub transport: &'a str,
    pub attempt: usize,
}

pub fn dispatch_inject_log_line(facts: DispatchInjectLogFacts<'_>) -> String {
    format!(
        "dispatch_inject file={} pane={} harness={} transport={} attempt={}",
        facts.file_display, facts.pane, facts.harness_binary, facts.transport, facts.attempt
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectPaneResubmitProofFacts<'a> {
    pub file_display: &'a str,
    pub pane: &'a str,
    pub harness_binary: &'a str,
    pub submit_key: &'a str,
    pub status: DirectPaneSubmitStatus,
    pub elapsed_ms: u128,
    pub attempt: usize,
    pub editor_attempt_id: Option<&'a str>,
}

fn direct_pane_resubmit_result_label(status: DirectPaneSubmitStatus) -> &'static str {
    if status == DirectPaneSubmitStatus::Accepted {
        "accepted"
    } else {
        "still_visible"
    }
}

pub fn direct_pane_resubmit_proof_line(facts: DirectPaneResubmitProofFacts<'_>) -> String {
    let mut message = format!(
        "route_submit_resubmit file={} pane={} harness={} action=submit_key key={} result={} elapsed_ms={} attempt={}",
        facts.file_display,
        facts.pane,
        facts.harness_binary,
        facts.submit_key,
        direct_pane_resubmit_result_label(facts.status),
        facts.elapsed_ms,
        facts.attempt
    );
    if let Some(editor_attempt_id) = facts.editor_attempt_id {
        message.push_str(&format!(" editor_attempt_id={editor_attempt_id}"));
    }
    message
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteLatencyStatus {
    Ok,
    OverBudget,
}

impl RouteLatencyStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::OverBudget => "over_budget",
        }
    }
}

pub fn route_latency_status(elapsed_ms: u128, budget_ms: u128) -> RouteLatencyStatus {
    if elapsed_ms >= budget_ms {
        RouteLatencyStatus::OverBudget
    } else {
        RouteLatencyStatus::Ok
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteLatencyFacts<'a> {
    pub phase: &'a str,
    pub elapsed_ms: u128,
    pub budget_ms: u128,
    pub pane: &'a str,
    pub harness_binary: &'a str,
    pub outcome: &'a str,
    pub editor_attempt_id: Option<&'a str>,
}

pub fn route_latency_message(facts: RouteLatencyFacts<'_>) -> String {
    let mut message = format!(
        "route_latency phase={} elapsed_ms={} budget_ms={} status={} pane={} harness={} outcome={}",
        facts.phase,
        facts.elapsed_ms,
        facts.budget_ms,
        route_latency_status(facts.elapsed_ms, facts.budget_ms).label(),
        facts.pane,
        facts.harness_binary,
        facts.outcome
    );
    if let Some(editor_attempt_id) = facts.editor_attempt_id {
        message.push_str(&format!(" editor_attempt_id={editor_attempt_id}"));
    }
    message
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteStartupMissDiagnosticFacts<'a> {
    pub file_display: &'a str,
    pub reason: &'a str,
}

pub fn route_startup_miss_diagnostic_message(facts: RouteStartupMissDiagnosticFacts<'_>) -> String {
    format!(
        "[agent-doc] startup-miss: {}. Run 'agent-doc start {}' to retry.",
        facts.reason, facts.file_display
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteBusyDiagnosticFacts<'a> {
    pub file_display: &'a str,
    pub harness_binary: &'a str,
}

pub fn route_busy_diagnostic_message(facts: RouteBusyDiagnosticFacts<'_>) -> String {
    format!(
        "[agent-doc] routed follow-up for {} is still pending because the live {} session is busy. Finish or interrupt the current task, then rerun `Run Agent Doc` or `agent-doc route {}`.",
        facts.file_display, facts.harness_binary, facts.file_display
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteBusyQueuedDiagnosticFacts<'a> {
    pub file_display: &'a str,
    pub harness_binary: &'a str,
    pub user_outcome_fields: &'a str,
}

pub fn route_busy_queued_diagnostic_message(facts: RouteBusyQueuedDiagnosticFacts<'_>) -> String {
    format!(
        "[agent-doc] turn in progress — the live {} session is busy, so Run Agent Doc for {} was queued and will run when the current turn finishes. No need to rerun. {}",
        facts.harness_binary, facts.file_display, facts.user_outcome_fields
    )
}

/// #route-busy-vs-starting-wording: word the authoritative-actor `FailClosed`
/// wait context. When the live pane shows a harness busy cue the actor is busy
/// on an active turn, not cold-starting, so the "(waited Ns for X startup)"
/// phrasing is misleading.
pub fn failclosed_wait_context(
    harness_binary: &str,
    busy_cue: Option<&str>,
    startup_secs: u64,
) -> String {
    match busy_cue {
        Some(cue) => format!(
            "the pane is busy on an active {harness_binary} turn ({cue}), not cold-starting"
        ),
        None => format!("waited {startup_secs}s for {harness_binary} startup"),
    }
}

pub fn busy_existing_pane_blocker_detail(reason: &str) -> String {
    let detail = format!("still shows {reason}");
    match dispatch_history_search_recovery_hint("actor_turn_busy", reason) {
        Some(hint) => format!("{detail}. {hint}"),
        None => detail,
    }
}

pub fn format_busy_existing_pane_error(
    file_display: impl std::fmt::Display,
    pane: &str,
    harness_binary: &str,
    provenance: &str,
    detail: Option<&str>,
    auto_fix_attempted: bool,
) -> String {
    let detail_clause = detail
        .map(|detail| format!(" ({detail})"))
        .unwrap_or_default();
    if auto_fix_attempted {
        format!(
            "registered pane {} for {} is still not showing an idle {} prompt{} after automatically applying `agent-doc fix {}` once; refusing to inject a routed trigger into a busy session ({})",
            pane, file_display, harness_binary, detail_clause, file_display, provenance
        )
    } else {
        format!(
            "registered pane {} for {} is not showing an idle {} prompt{}; refusing to inject a routed trigger into a busy session ({})",
            pane, file_display, harness_binary, detail_clause, provenance
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DuplicatePanePolicyErrorFacts<'a> {
    pub session_name: &'a str,
    pub file_path: &'a str,
    pub anchor_pane: Option<&'a str>,
    pub cause: &'a str,
}

pub fn duplicate_pane_policy_error_message(facts: DuplicatePanePolicyErrorFacts<'_>) -> String {
    let mut lines = vec![
        format!(
            "refusing to provision a duplicate tmux pane for {} in session '{}': {}",
            facts.file_path, facts.session_name, facts.cause
        ),
        "Inspect the existing panes first:".to_string(),
        format!(
            "  tmux list-panes -t {}:agent-doc -F '#{{pane_id}} #{{window_name}} #{{pane_current_command}} #{{pane_current_path}}'",
            facts.session_name
        ),
        format!(
            "  tmux list-panes -a -F '#{{session_name}} #{{window_name}} #{{pane_id}} #{{pane_current_command}} #{{pane_current_path}}' | grep ' {}$'",
            facts.file_path
        ),
    ];
    if let Some(anchor_pane) = facts.anchor_pane {
        lines.push(format!(
            "  tmux capture-pane -pt {} | tail -n 80",
            anchor_pane
        ));
        lines.push(format!("  tmux kill-pane -t {}", anchor_pane));
    } else {
        lines.push("  tmux kill-pane -t <pane_id>".to_string());
    }
    lines.push(format!("Then rerun: agent-doc {}", facts.file_path));
    lines.join("\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteDispatchBugReportItemFacts<'a> {
    pub document_display: &'a str,
    pub document_id: &'a str,
    pub pane: &'a str,
    pub phase: &'a str,
    pub issue: &'a str,
    pub result: &'a str,
    pub elapsed_ms: u128,
    pub actor_generation: Option<u64>,
    pub editor_attempt_id: Option<&'a str>,
    pub dispatch_proof_state: Option<&'a str>,
    pub diagnostic_path: Option<&'a str>,
    pub ops_log_path: Option<&'a str>,
}

fn sha256_hex(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hex::encode(hasher.finalize())
}

fn route_dispatch_bug_report_field(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "none".to_string()
    } else {
        out
    }
}

pub fn route_dispatch_bug_report_item(
    facts: RouteDispatchBugReportItemFacts<'_>,
) -> Result<String, String> {
    let component = format!("route/{}", route_dispatch_bug_report_field(facts.phase));
    let content_hash = sha256_hex(&format!(
        "{}:{}:{}",
        facts.document_id, facts.phase, facts.issue
    ));
    let symptom_key = agent_doc_element_backlog::backlog::SymptomDedupeKey::new(
        "run_agent_doc_route_dispatch_failure",
        facts.document_id,
        component,
        format!("sha256:{content_hash}"),
    )
    .map_err(|err| err.to_string())?;
    let generation = facts
        .actor_generation
        .map(|generation| generation.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let editor_attempt = facts.editor_attempt_id.unwrap_or("unknown");
    let proof = facts.dispatch_proof_state.unwrap_or("none");
    let diagnostic_path = facts.diagnostic_path.unwrap_or("none");
    let ops_log_path = facts.ops_log_path.unwrap_or("unknown");
    let marker = format!(
        "route_submit_issue(issue={},phase={},result={})",
        facts.issue,
        route_dispatch_bug_report_field(facts.phase),
        route_dispatch_bug_report_field(facts.result)
    );

    Ok(format!(
        "JetBrains Run Agent Doc route/dispatch failed after bounded submit/start proof retries #jbrunautobug #agent-doc-bug failure_class={} document={} stage={} pane={} actor_generation={} editor_attempt_id={} dispatch_proof_state={} elapsed_ms={} diagnostic_path={} ops_log_path={} ops_log_marker={} {}",
        facts.issue,
        facts.document_display,
        facts.phase,
        facts.pane,
        generation,
        editor_attempt,
        proof,
        facts.elapsed_ms,
        diagnostic_path,
        ops_log_path,
        marker,
        symptom_key.marker()
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOnlyReopenDelivery {
    SupervisorIpcOnce,
    DirectPaneSubmit,
}

impl DispatchOnlyReopenDelivery {
    pub const fn label(self) -> &'static str {
        match self {
            Self::SupervisorIpcOnce => "supervisor_ipc_once",
            Self::DirectPaneSubmit => "direct_pane_submit",
        }
    }

    pub const fn submit_mode_for_harness(self, harness_binary: &str) -> &'static str {
        match self {
            Self::SupervisorIpcOnce => "supervisor_normalized_submit",
            Self::DirectPaneSubmit => {
                agent_doc_tmux_commands::tmux_submit_mode_for_harness(harness_binary)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyProofOutcomeFacts<'a> {
    pub file_display: &'a str,
    pub pane: &'a str,
    pub harness_binary: &'a str,
    pub delivery: DispatchOnlyReopenDelivery,
    pub dispatch_start: RoutedDispatchStartProof,
    pub timeout_secs: u64,
}

pub const fn dispatch_only_should_print_unproven_progress() -> bool {
    true
}

pub fn dispatch_only_sent_log_message(facts: DispatchOnlyProofOutcomeFacts<'_>) -> String {
    format!(
        "{} file={} pane={} harness={} delivery={} submit_mode={} proof={} proof_scope={}",
        OpsLogEvent::RouteDispatchOnlySent,
        facts.file_display,
        facts.pane,
        facts.harness_binary,
        facts.delivery.label(),
        facts.delivery.submit_mode_for_harness(facts.harness_binary),
        facts.dispatch_start.dispatch_stage_label(),
        facts.dispatch_start.proof_scope_label()
    )
}

pub fn dispatch_only_sent_console_message(facts: DispatchOnlyProofOutcomeFacts<'_>) -> String {
    format!(
        "[route] dispatch-only {} reopen for {} was sent to pane {} via {} ({}) with {} proof ({})",
        facts.harness_binary,
        facts.file_display,
        facts.pane,
        facts.delivery.label(),
        facts.delivery.submit_mode_for_harness(facts.harness_binary),
        facts.dispatch_start.dispatch_stage_label(),
        facts.dispatch_start.proof_scope_description()
    )
}

pub fn accepted_only_dispatch_start_log_message(
    facts: DispatchOnlyProofOutcomeFacts<'_>,
) -> String {
    format!(
        "{} file={} pane={} harness={} delivery={} submit_mode={} proof=accepted proof_scope=accepted_only timeout_secs={}",
        OpsLogEvent::RouteDispatchOnlySubmitUnproven,
        facts.file_display,
        facts.pane,
        facts.harness_binary,
        facts.delivery.label(),
        facts.delivery.submit_mode_for_harness(facts.harness_binary),
        facts.timeout_secs
    )
}

pub fn accepted_only_dispatch_start_refusal_message(
    facts: DispatchOnlyProofOutcomeFacts<'_>,
) -> String {
    format!(
        "dispatch-only {} reopen for {} was accepted in pane {} via {} ({}), but only pane-input acceptance proof was available after waiting {}s; treating this as not dispatched because no dispatch-start proof was recorded. Restore an idle {} prompt or restart the session and reroute again",
        facts.harness_binary,
        facts.file_display,
        facts.pane,
        facts.delivery.label(),
        facts.delivery.submit_mode_for_harness(facts.harness_binary),
        facts.timeout_secs,
        facts.harness_binary
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyStartingPaneNotReadyMessageFacts<'a> {
    pub harness_binary: &'a str,
    pub pane: &'a str,
    pub file_display: &'a str,
    pub detail: &'a str,
    pub outcome_fields: &'a str,
}

pub fn dispatch_only_starting_pane_not_ready_message(
    facts: DispatchOnlyStartingPaneNotReadyMessageFacts<'_>,
) -> String {
    format!(
        "dispatch-only {} reopen refused to inject into pane {} for {} because the latest run is still booting and never reached a dispatch-ready prompt ({}); wait for the pane to become ready and reroute again {}",
        facts.harness_binary, facts.pane, facts.file_display, facts.detail, facts.outcome_fields
    )
}

/// Why a starting pane refused dispatch, and therefore which unblocker the
/// operator must actually follow (`#panedraftunblocker`).
///
/// These are not interchangeable waits: a pane whose composer holds an operator
/// draft never satisfies the dispatch-ready predicate (which requires a bare
/// prompt sigil), so "wait for the pane to become ready" is unsatisfiable there
/// — the draft must be submitted or cleared first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartingPaneBlocker {
    /// The run has not yet reached a dispatch-ready prompt. Waiting resolves it.
    Booting,
    /// The composer holds unsent operator input. Waiting never resolves it.
    OperatorDraft,
    /// Claude's composer is empty but addressed to a subagent. Injecting would
    /// silently deliver the session trigger to that subagent.
    AgentAddressed,
    /// The composer holds agent-doc's OWN trigger, never submitted
    /// (`#dispatchonlystrandedtrigger`). Not operator input, so telling the
    /// operator to "submit or clear that draft" asks them to finish agent-doc's
    /// job by hand.
    StrandedTrigger,
    /// The composer holds exactly the harness-native context-clear command.
    /// Run Agent Doc may submit that command once, prove the resulting fresh
    /// prompt, and only then inject its own trigger. Text around the command
    /// remains operator-owned.
    ContextClearDraft,
}

impl StartingPaneBlocker {
    /// Classify from the pane's composer draft, if any.
    ///
    /// Kept for callers with no trigger to compare against; prefer
    /// [`Self::from_composer_draft_for_trigger`], which can tell agent-doc's own
    /// stranded injection from real operator input.
    pub fn from_composer_draft(draft: Option<&str>) -> Self {
        Self::from_composer_draft_for_trigger(draft, None)
    }

    /// Classify a composer draft against the trigger this route would inject
    /// (`#dispatchonlystrandedtrigger`).
    ///
    /// Operator-reported 2026-08-10 on `sdk.md`: a dispatch-only reopen refused
    /// pane `%926` because the composer held
    /// `/agent-doc .../tasks/sdk.md` — agent-doc's own trigger for the very
    /// document being routed, injected by an earlier route and never submitted.
    /// Classifying that as operator input produces
    /// `unblocker=submit_or_clear_pane_draft`, which asks a human to press Enter
    /// on agent-doc's behalf.
    ///
    /// `#jbtsiftnosub2` already established the right answer for the fresh-start
    /// path — resubmit the stranded trigger once — using the
    /// `pane_composer_has_pending_trigger` predicate right here in this module.
    /// The dispatch-only reopen path simply never asked.
    ///
    /// A draft that merely CONTAINS the trigger alongside other text stays
    /// `OperatorDraft`: the operator may have typed around it, and submitting
    /// then sends their words too.
    pub fn from_composer_draft_for_trigger(draft: Option<&str>, trigger: Option<&str>) -> Self {
        Self::from_composer_draft_for_trigger_and_clear(draft, trigger, None)
    }

    pub fn from_composer_draft_for_trigger_and_clear(
        draft: Option<&str>,
        trigger: Option<&str>,
        clear_command: Option<&str>,
    ) -> Self {
        match draft {
            Some(draft) => match trigger {
                Some(trigger) if draft_is_exactly_the_trigger(draft, trigger) => {
                    Self::StrandedTrigger
                }
                _ if clear_command
                    .is_some_and(|clear| draft_is_exactly_the_trigger(draft, clear)) =>
                {
                    Self::ContextClearDraft
                }
                _ => Self::OperatorDraft,
            },
            None => Self::Booting,
        }
    }

    pub fn unblocker(self) -> &'static str {
        match self {
            Self::OperatorDraft => "submit_or_clear_pane_draft",
            Self::AgentAddressed => "clear_pane_agent_addressing",
            Self::StrandedTrigger => "resubmit_stranded_trigger",
            Self::ContextClearDraft => "submit_context_clear_then_reopen",
            Self::Booting => "wait_for_dispatch_ready_prompt",
        }
    }
}

/// `#cancelturnprompt`: what to do with the composer of a Claude pane whose
/// turn agent-doc just cancelled, or which an operator clear is about to
/// target.
///
/// Claude Code puts a submitted prompt back in the composer when the cancel
/// lands before the prompt is persisted (while its `UserPromptSubmit` hooks
/// still run). For a routed turn that prompt is agent-doc's own trigger. Left
/// there, it reads as an operator draft: Clear Session Context would type
/// `/clear` onto it, and the next Enter re-runs the cancelled turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelledTriggerComposerAction {
    /// Nothing restored (yet). Keep watching until the restore window closes.
    WaitForRestore,
    /// The composer holds exactly this document's trigger and the harness is
    /// idle: agent-doc owns that text and withdraws it.
    WithdrawRestoredTrigger,
    /// The composer holds anything else. It is operator input; never touch it.
    KeepOperatorDraft,
    /// A route submit is in flight, or the harness still shows a busy cue:
    /// the trigger may be a fresh injection or the turn may still be running.
    /// Touch nothing now.
    Hold,
}

impl CancelledTriggerComposerAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WaitForRestore => "wait_for_restore",
            Self::WithdrawRestoredTrigger => "withdraw_restored_trigger",
            Self::KeepOperatorDraft => "keep_operator_draft",
            Self::Hold => "hold",
        }
    }
}

/// Decide [`CancelledTriggerComposerAction`] from one composer observation.
///
/// `draft` is the operator-draft preview the composer projection reported
/// (`None` for an empty, busy or absent composer). `triggers` are the trigger
/// spellings agent-doc injects for this document. Only an EXACT trigger draft
/// is agent-owned (`#dispatchonlystrandedtrigger`); text around it keeps the
/// draft operator-owned. Fails closed: a route submit in flight or a busy cue
/// holds even an exact trigger, because a concurrent route may be typing it or
/// the turn may still be running.
pub fn cancelled_trigger_composer_action(
    draft: Option<&str>,
    triggers: &[&str],
    busy_cue: bool,
    route_submit_in_flight: bool,
) -> CancelledTriggerComposerAction {
    let Some(draft) = draft else {
        return CancelledTriggerComposerAction::WaitForRestore;
    };
    let exact_trigger = triggers
        .iter()
        .any(|trigger| draft_is_exactly_the_trigger(draft, trigger));
    if !exact_trigger {
        return CancelledTriggerComposerAction::KeepOperatorDraft;
    }
    if route_submit_in_flight || busy_cue {
        return CancelledTriggerComposerAction::Hold;
    }
    CancelledTriggerComposerAction::WithdrawRestoredTrigger
}

/// Is this composer draft nothing but the trigger agent-doc would inject?
///
/// The captured line carries the harness prompt sigil and its padding, so the
/// comparison strips leading sigils and whitespace — including the non-breaking
/// space seen in the live report — before requiring an EXACT match on the
/// remainder. Exact, not `contains`: extra operator text must keep the draft
/// operator-owned.
fn draft_is_exactly_the_trigger(draft: &str, trigger: &str) -> bool {
    let strip = |text: &str| {
        text.trim_matches(|ch: char| {
            ch.is_whitespace() || ch == '\u{a0}' || ch == '❯' || ch == '›' || ch == '>' || ch == '$'
        })
        .to_string()
    };
    let draft = strip(draft);
    let trigger = strip(trigger);
    !trigger.is_empty() && draft == trigger
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyStartingPaneDraftMessageFacts<'a> {
    pub harness_binary: &'a str,
    pub pane: &'a str,
    pub file_display: &'a str,
    pub draft_preview: &'a str,
    pub outcome_fields: &'a str,
}

pub fn dispatch_only_starting_pane_draft_message(
    facts: DispatchOnlyStartingPaneDraftMessageFacts<'_>,
) -> String {
    format!(
        "dispatch-only {} reopen refused to inject into pane {} for {} because the composer holds unsent operator input ({:?}); waiting will not clear it — submit or clear that draft in the pane, then reroute {}",
        facts.harness_binary,
        facts.pane,
        facts.file_display,
        facts.draft_preview,
        facts.outcome_fields
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentAddressedComposerRefusalFacts<'a> {
    pub harness_binary: &'a str,
    pub pane: &'a str,
    pub file_display: &'a str,
    pub target: &'a str,
    pub outcome_fields: &'a str,
}

pub fn agent_addressed_composer_refusal_message(
    facts: AgentAddressedComposerRefusalFacts<'_>,
) -> String {
    format!(
        "{} route refused to inject into pane {} for {} because the empty composer is addressed to subagent {}; injecting would deliver the session trigger to that subagent instead of the session. Clear the {} addressing so the composer targets the session, then reroute {}",
        facts.harness_binary,
        facts.pane,
        facts.file_display,
        facts.target,
        facts.target,
        facts.outcome_fields,
    )
}

/// Longest a supervisor recycle may legitimately stay `InFlight` before the
/// settle transition is treated as LOST rather than pending.
///
/// `#recycleinflightwedge`: `InFlight` is published by the supervisor just before
/// it `execve`s onto the fresh binary, and cleared by the replacement's watch
/// loop. Nothing bounded that window. A supervisor that dies between those two
/// points — or whose replacement never reaches its watch loop — leaves the
/// document pinned `InFlight` forever, and every dispatch-only reopen is refused
/// with "retry once the supervisor settles onto the fresh binary": an unblocker
/// that can never occur, because the event it names is the one that was lost.
///
/// Observed live 2026-09-11 on `src/haiven-dev/tasks/dev.md`: four documents went
/// `InFlight reason=auto_install_reexec` at 18:50:52; three settled within seven
/// seconds and one never did. Nineteen minutes later the route still waited the
/// full settle budget and refused. The sibling `Requested` phase has carried a
/// TTL all along (`recycle_request_ttl`); this is the same discipline for the
/// phase that actually gates dispatch.
///
/// Generous against a real reexec (observed at 3-7s) and still bounded.
pub const RECYCLE_INFLIGHT_SETTLE_TTL_SECS: u64 = 120;
pub const RECYCLE_INFLIGHT_SETTLE_TTL_SECS_ENV: &str = "AGENT_DOC_RECYCLE_INFLIGHT_TTL_SECS";

/// True when an `InFlight` recycle marked at `marked_secs` is old enough that its
/// settle transition was lost rather than merely pending.
///
/// A zero/absent `marked_secs` is never abandoned: an unstamped projection is
/// unknown, not stale, and must keep failing closed.
pub fn recycle_inflight_is_abandoned(marked_secs: u64, now_secs: u64, ttl_secs: u64) -> bool {
    marked_secs != 0 && now_secs.saturating_sub(marked_secs) > ttl_secs
}

/// What a `supervisor_recycle_settled` handler does after appending one
/// `Settled` fact (`#fixruninfra`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorRecycleSettleFollowUp {
    /// The projection is settled, or nothing newer is outstanding: stop.
    Done,
    /// The minted epoch was below the outstanding recycle's, so the reducer
    /// dropped it as stale. Mint again at the outstanding epoch.
    RemintAtNewerEpoch,
    /// Still unsettled after the mint budget: stop and report loudly rather
    /// than spin.
    GiveUp,
}

/// Classify the projection read back after a settle append.
///
/// A settle minted from a read that lagged a `Started` fact carries the older
/// epoch, and the reducer ignores facts below the projection's epoch, so the
/// recycle would stay `InFlight` forever. Only a strictly newer outstanding
/// epoch re-mints: an unsettled projection at the minted epoch (or below) means
/// the append did not take for some other reason, and re-minting the same
/// event id would only be deduplicated again.
pub fn supervisor_recycle_settle_follow_up(
    minted_epoch: u64,
    settled: bool,
    outstanding_epoch: u64,
    mints: u32,
    max_mints: u32,
) -> SupervisorRecycleSettleFollowUp {
    if settled || outstanding_epoch <= minted_epoch {
        return SupervisorRecycleSettleFollowUp::Done;
    }
    if mints >= max_mints {
        return SupervisorRecycleSettleFollowUp::GiveUp;
    }
    SupervisorRecycleSettleFollowUp::RemintAtNewerEpoch
}

/// What a dispatch-only reopen must do when one settle-wait RPC returned without
/// the `InFlight` recycle having settled.
///
/// `#recyclesettlewaitshort`: the abandonment TTL above and the settle *wait* are
/// two different budgets, and they were incoherent. The controller's blocking
/// `supervisor_recycle_wait_settled` RPC gives up after
/// `SUPERVISOR_RECYCLE_SETTLE_WAIT` (10s), while abandonment is only declared at
/// 120s. Between those two bounds sat a 110-second window in which a recycle was
/// *neither settled nor abandoned*, and a single-shot wait refused the dispatch
/// there — handing the operator `unblocker=wait_for_supervisor_recycle_settle`,
/// which is the very thing the binary had just stopped doing. The named remedy
/// and the action taken contradicted each other, so every refusal inside that
/// window was a false negative.
///
/// The 10s wait was calibrated against a bare `execve` (observed at 3-7s), but
/// the reason that actually gates dispatch here is `auto_install_reexec`, whose
/// `InFlight` phase spans a full `make install` *before* the `execve`. Observed
/// live 2026-09-28 on `src/haiven-dev/tasks/infra.md`: the wait opened at
/// 17:00:48, gave up at 17:00:58 (`waited_ms=10050`, `recycle_epoch=8443`), and
/// the recycle settled and injected normally at 17:01:47 — 49 seconds in, well
/// inside the TTL and long past the wait.
///
/// Raising the 10s constant would only move the window: the fix is to stop
/// treating one RPC timeout as a verdict and re-arm the wait until the *TTL*
/// decides. The two budgets are then coherent by construction rather than by a
/// pair of constants that can drift apart again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecycleInflightUnsettledVerdict {
    /// Still inside the TTL: the recycle is pending, not lost. Re-arm the wait.
    KeepWaiting,
    /// Past the TTL: the settle transition was lost (`#recycleinflightwedge`).
    /// Proceed loudly — the hot-reload boundary this gate protects is long over.
    ProceedAbandoned,
    /// Unstamped projection. Unknown is not stale, and an unbounded wait on an
    /// unknown mark cannot terminate, so this stays fail-closed.
    FailClosed,
    /// `#netadv5` R9: past the TTL, but the document's supervisor process is
    /// still alive. An elapsed TTL is not proof the settle was lost — on a slow
    /// host the `auto_install_reexec` phase spans a whole `make install`. Do not
    /// inject into a pane that may be mid-`execve`; refuse retryably.
    RefuseOwnerStillRecycling,
    /// `#dispatchreadyselfheal`: the document's supervisor *registered* in the
    /// `ready` state strictly after this recycle's start. A registration is only
    /// made by a process that has just started or re-entered after its `execve`,
    /// so the hot-reload boundary is over and the recycle is settled in fact even
    /// though no covering `Settled` fact landed (observed 2026-10-10 on
    /// `frontend.md`: `started-4351` at 02:00:14, ready at 02:00:18, the settle
    /// minted at the stale epoch 4350 and dropped, refused for hours). Proceed,
    /// and have the controller re-mint the settle at the in-flight epoch.
    ProceedReadyAfterStart,
    /// `#runfrontenderror`: the R9 case, except the live supervisor maps a
    /// *superseded* binary (its `/proc/<pid>/exe` is older than the install).
    /// Such a supervisor can never end the refusal by itself: it registered
    /// `ready` under a build that predates the `#dispatchreadyselfheal` stamp
    /// (or its `execve` failed and it kept serving the old bytes), so no
    /// covering settle or readiness evidence will ever arrive for this epoch,
    /// and its own next self-recycle would mint a NEW epoch, not settle this
    /// one. Waiting on it is unbounded (observed 2026-10-10 on `frontend.md`:
    /// pid 1989646 on 0.35.481, `InFlight@4351` from 02:00:14, refused at
    /// 18:15:38). The remedy is replacing that supervisor, so the gate requests
    /// the turn-safe stale-supervisor recycle and waits a bounded
    /// [`RECYCLE_SUPERSEDED_OWNER_REPLACEMENT_WAIT_SECS`] for the owner to go
    /// away or re-register; it still never injects while that owner is alive.
    ReplaceSupersededOwner,
}

/// `#runfrontenderror`: how long the dispatch-only gate waits for a superseded
/// supervisor to be replaced (it exits, or its successor registers `ready`)
/// after requesting the replacement, before refusing with the actionable
/// `restart_stale_supervisor` unblocker. The live replacement on `frontend.md`
/// reaped the stale owner 32s after it was requested; 45s covers that with
/// margin and stays well inside the 120s the gate already spends on a pending
/// recycle.
pub const RECYCLE_SUPERSEDED_OWNER_REPLACEMENT_WAIT_SECS: u64 = 45;
pub const RECYCLE_SUPERSEDED_OWNER_REPLACEMENT_WAIT_SECS_ENV: &str =
    "AGENT_DOC_RECYCLE_SUPERSEDED_OWNER_WAIT_SECS";

/// The unblocker the gate names when a superseded owner was not replaced
/// within the bounded wait. Unlike `wait_for_supervisor_recycle_settle`, it is
/// something the operator can do: the settle the gate was waiting for cannot
/// arrive from that process.
pub const RECYCLE_SUPERSEDED_OWNER_UNBLOCKER: &str = "restart_stale_supervisor";

/// One step of the `#runfrontenderror` superseded-owner wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupersededOwnerReplacementStep {
    /// First observation: request the turn-safe replacement, then wait.
    RequestReplacement,
    /// Replacement requested and still inside the bounded wait: re-arm.
    KeepWaiting,
    /// The bounded wait elapsed with the superseded owner still alive: refuse
    /// with [`RECYCLE_SUPERSEDED_OWNER_UNBLOCKER`].
    RefuseRestartStaleSupervisor,
}

/// `#runfrontenderror` / `#implementlazilyowned`: the replacement request of one
/// superseded owner, retained as a Lazily intent.
///
/// The first [`RecycleInflightUnsettledVerdict::ReplaceSupersededOwner`]
/// observation desires and claims the replacement (the caller sends the
/// turn-safe request) and Lazily records it `Retryable` due `wait_secs` later.
/// Until then a claim is Lazily `Waiting` and the gate keeps waiting; the first
/// claim at or after the due time is the bounded wait's end and is recorded as a
/// Lazily rejection, so every later observation refuses too. The bound is
/// measured from the request (the caller's own elapsed time), never from the
/// recycle mark: a 16-hour-old mark still gets its full replacement window.
#[derive(Debug, Clone)]
pub struct SupersededOwnerReplacement {
    core: lazily::EffectCasCore<(), String, (), String, String>,
}

const SUPERSEDED_OWNER_REPLACEMENT_GENERATION: u64 = 0;
const SUPERSEDED_OWNER_REPLACEMENT_EFFECT: &str = "superseded-owner-replacement";

impl Default for SupersededOwnerReplacement {
    fn default() -> Self {
        Self::new()
    }
}

impl SupersededOwnerReplacement {
    pub fn new() -> Self {
        Self {
            core: lazily::EffectCasCore::new(SUPERSEDED_OWNER_REPLACEMENT_GENERATION),
        }
    }

    /// Classify one observation at the gate's elapsed `now_ms`.
    pub fn step(&mut self, now_ms: u128, wait_secs: u64) -> SupersededOwnerReplacementStep {
        let now = u64::try_from(now_ms).unwrap_or(u64::MAX);
        if self.core.state(&()).is_some_and(|state| {
            matches!(
                state.terminal,
                Some(lazily::EffectTerminal::Rejected { .. })
            )
        }) {
            return SupersededOwnerReplacementStep::RefuseRestartStaleSupervisor;
        }
        match self
            .core
            .claim(&(), SUPERSEDED_OWNER_REPLACEMENT_GENERATION, now)
            .1
        {
            lazily::EffectCasClaim::Empty | lazily::EffectCasClaim::StaleGeneration { .. } => {
                let Some(attempt) = self.request(now) else {
                    return SupersededOwnerReplacementStep::RefuseRestartStaleSupervisor;
                };
                let due = now.saturating_add(wait_secs.saturating_mul(1_000));
                self.core.record_retryable(
                    &(),
                    &attempt.identity,
                    "replacement_requested".to_string(),
                    due,
                );
                SupersededOwnerReplacementStep::RequestReplacement
            }
            lazily::EffectCasClaim::Waiting { .. } | lazily::EffectCasClaim::Busy => {
                SupersededOwnerReplacementStep::KeepWaiting
            }
            lazily::EffectCasClaim::Claimed(attempt) => {
                self.core.record_rejected(
                    &(),
                    &attempt.identity,
                    "superseded_owner_not_replaced".to_string(),
                );
                SupersededOwnerReplacementStep::RefuseRestartStaleSupervisor
            }
        }
    }

    fn request(&mut self, now: u64) -> Option<lazily::EffectAttempt<(), String, (), String>> {
        let intent = lazily::EffectIntent {
            identity: lazily::EffectIdentity::new(format!(
                "{SUPERSEDED_OWNER_REPLACEMENT_EFFECT}#1"
            ))
            .ok()?,
            epoch: 1,
            key: (),
            expected: "superseded_owner_alive".to_string(),
            plan: lazily::EffectPlan::single(()),
        };
        if !matches!(
            self.core.upsert_desired(intent).1,
            lazily::EffectCasUpsert::Accepted
        ) {
            return None;
        }
        match self
            .core
            .claim(&(), SUPERSEDED_OWNER_REPLACEMENT_GENERATION, now)
            .1
        {
            lazily::EffectCasClaim::Claimed(attempt) => Some(attempt),
            _ => None,
        }
    }
}

/// How many times the gated recycle may be replaced by a NEW epoch before the
/// dispatch stops waiting.
///
/// The TTL bounds one recycle. It does not bound a *succession* of them: each
/// new epoch re-stamps `marked_secs`, so a project that recycles continuously
/// would keep the re-arm loop inside the TTL forever and the dispatch would
/// hang instead of refusing — trading the false refusal for a livelock, which
/// is not a fix. Re-keying onto a fresh mark is correct (the new recycle is the
/// one actually gating dispatch), so the bound is on the number of successions,
/// not on total elapsed time.
///
/// Three is generous: a single install fan-out settles in one epoch, and an
/// operator who recycles twice while one dispatch waits is already unusual.
pub const RECYCLE_INFLIGHT_MAX_EPOCH_CHANGES: u32 = 3;

/// Back-off before re-arming the settle wait after BOTH the settle-wait RPC and
/// the status re-read failed (`#netadv3` RSD-1).
///
/// Two lost round trips used to be read as "controller unreachable" and refused
/// a stamped recycle that was still pending, the refusal
/// `StampedRecycleNeverRefuses` forbids
/// (`formal/tla/RecycleSettleDispatchNet.tla`, `Unreachable` wedge). A lost
/// request and a lost reply look the same to the caller, and neither says
/// anything about the recycle, so the gate backs off and re-arms; the loop
/// head's verdict still bounds the wait. 250ms doubling, capped at 5s, so an
/// endpoint that refuses connections immediately cannot spin the loop.
pub fn recycle_settle_unreachable_backoff(consecutive_failures: u32) -> std::time::Duration {
    const INITIAL_MS: u64 = 250;
    const MAX_MS: u64 = 5_000;
    let shift = consecutive_failures.saturating_sub(1).min(16);
    std::time::Duration::from_millis(INITIAL_MS.saturating_mul(1u64 << shift).min(MAX_MS))
}

/// Classify one unsettled settle-wait return.
///
/// Total over the three shapes, so a caller cannot fall through to a refusal it
/// did not intend: a stamped recycle always terminates in a *proceed* — settled
/// or abandoned — and only an unstamped one refuses.
pub fn recycle_inflight_unsettled_verdict(
    marked_secs: u64,
    now_secs: u64,
    ttl_secs: u64,
) -> RecycleInflightUnsettledVerdict {
    if marked_secs == 0 {
        return RecycleInflightUnsettledVerdict::FailClosed;
    }
    if recycle_inflight_is_abandoned(marked_secs, now_secs, ttl_secs) {
        return RecycleInflightUnsettledVerdict::ProceedAbandoned;
    }
    RecycleInflightUnsettledVerdict::KeepWaiting
}

/// `#netadv5` R9: [`recycle_inflight_unsettled_verdict`] with positive
/// evidence. Abandonment ("the settle was lost") additionally requires that no
/// supervisor process for the document is alive; a live one past the TTL is
/// [`RecycleInflightUnsettledVerdict::RefuseOwnerStillRecycling`].
pub fn recycle_inflight_unsettled_verdict_with_owner(
    marked_secs: u64,
    now_secs: u64,
    ttl_secs: u64,
    supervisor_alive: bool,
) -> RecycleInflightUnsettledVerdict {
    match recycle_inflight_unsettled_verdict(marked_secs, now_secs, ttl_secs) {
        RecycleInflightUnsettledVerdict::ProceedAbandoned if supervisor_alive => {
            RecycleInflightUnsettledVerdict::RefuseOwnerStillRecycling
        }
        verdict => verdict,
    }
}

/// `#dispatchreadyselfheal`: true when a supervisor `ready` registration
/// stamped at `ready_registered_secs` happened strictly after the `InFlight`
/// recycle marked at `marked_secs` started.
///
/// Strict: `Started` is published immediately before the `execve`, so a
/// registration in the same second could be the pre-`execve` process's own
/// startup registration. An unstamped mark (`0`) is never covered, matching
/// [`recycle_inflight_unsettled_verdict`]'s fail-closed rule.
pub fn recycle_inflight_ready_after_start(
    marked_secs: u64,
    ready_registered_secs: Option<u64>,
) -> bool {
    marked_secs != 0 && ready_registered_secs.is_some_and(|ready| ready > marked_secs)
}

/// [`recycle_inflight_unsettled_verdict_with_owner`] plus registration
/// evidence (`#dispatchreadyselfheal`).
///
/// A ready registration after the start settles the recycle in fact, whatever
/// the TTL or supervisor liveness say: it is the event the gate was waiting for,
/// observed directly rather than through a `Settled` fact that may have been
/// minted at a stale epoch and dropped. Without that evidence the verdict is
/// unchanged, so a live supervisor that has not re-registered past the TTL still
/// refuses retryably (`#netadv5` R9).
pub fn recycle_inflight_unsettled_verdict_with_readiness(
    marked_secs: u64,
    now_secs: u64,
    ttl_secs: u64,
    supervisor_alive: bool,
    ready_registered_secs: Option<u64>,
) -> RecycleInflightUnsettledVerdict {
    if recycle_inflight_ready_after_start(marked_secs, ready_registered_secs) {
        return RecycleInflightUnsettledVerdict::ProceedReadyAfterStart;
    }
    recycle_inflight_unsettled_verdict_with_owner(marked_secs, now_secs, ttl_secs, supervisor_alive)
}

/// [`recycle_inflight_unsettled_verdict_with_readiness`] plus the live owner's
/// binary freshness (`#runfrontenderror`).
///
/// Only the R9 refusal is refined: past the TTL, alive, no readiness evidence,
/// and `owner_binary_superseded == Some(true)` becomes
/// [`RecycleInflightUnsettledVerdict::ReplaceSupersededOwner`]. Unknown
/// freshness (`None`) or a current binary keeps the R9 refusal; every other
/// verdict is unchanged, so this never turns a wait or refusal into an
/// injection by itself.
pub fn recycle_inflight_unsettled_verdict_with_evidence(
    marked_secs: u64,
    now_secs: u64,
    ttl_secs: u64,
    supervisor_alive: bool,
    ready_registered_secs: Option<u64>,
    owner_binary_superseded: Option<bool>,
) -> RecycleInflightUnsettledVerdict {
    match recycle_inflight_unsettled_verdict_with_readiness(
        marked_secs,
        now_secs,
        ttl_secs,
        supervisor_alive,
        ready_registered_secs,
    ) {
        RecycleInflightUnsettledVerdict::RefuseOwnerStillRecycling
            if owner_binary_superseded == Some(true) =>
        {
            RecycleInflightUnsettledVerdict::ReplaceSupersededOwner
        }
        verdict => verdict,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyRecycleSupersededOwnerMessageFacts<'a> {
    pub harness_binary: &'a str,
    pub pane: &'a str,
    pub file_display: &'a str,
    pub reason: &'a str,
    pub supervisor_pid: u32,
    pub waited_secs: u64,
    pub outcome_fields: &'a str,
}

/// `#runfrontenderror`: the refusal for a superseded owner that was not
/// replaced within the bounded wait. It names the process and the concrete
/// remedy instead of "retry once the supervisor settles", which that process
/// cannot do.
pub fn dispatch_only_recycle_superseded_owner_message(
    facts: DispatchOnlyRecycleSupersededOwnerMessageFacts<'_>,
) -> String {
    format!(
        "dispatch-only {} reopen refused to inject into pane {} for {}: its recycle (reason={}) never settled and the route-owned supervisor (pid {}) is still serving a SUPERSEDED agent-doc binary, so that settle cannot arrive from it. A turn-safe replacement was requested and did not complete within {}s. Restart the stale supervisor (`agent-doc admin recycle`, or close and reopen the session pane), then rerun Run Agent Doc {}",
        facts.harness_binary,
        facts.pane,
        facts.file_display,
        facts.reason,
        facts.supervisor_pid,
        facts.waited_secs,
        facts.outcome_fields
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyRecycleInflightMessageFacts<'a> {
    pub harness_binary: &'a str,
    pub pane: &'a str,
    pub file_display: &'a str,
    pub reason: &'a str,
    pub outcome_fields: &'a str,
}

pub fn dispatch_only_recycle_inflight_message(
    facts: DispatchOnlyRecycleInflightMessageFacts<'_>,
) -> String {
    format!(
        "dispatch-only {} reopen refused to inject into pane {} for {} because the project supervisor is mid-recycle (reason={}); a trigger typed across the hot-reload boundary would be dropped before submit. Retry once the supervisor settles onto the fresh binary {}",
        facts.harness_binary, facts.pane, facts.file_display, facts.reason, facts.outcome_fields
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyBlockerRecoveryHintFacts<'a> {
    pub harness_binary: &'a str,
    pub reason: &'a str,
    pub file_display: &'a str,
}

pub fn dispatch_only_blocker_recovery_hint(
    facts: DispatchOnlyBlockerRecoveryHintFacts<'_>,
) -> String {
    if facts.harness_binary == "claude" && facts.reason == "claude artifact picker open" {
        return "press `Esc` once in that Claude pane to dismiss the online artifact picker; the queued Run Agent Doc prompt will resume automatically".to_string();
    }
    if facts.harness_binary == "codex" && is_codex_shell_search_blocker(Some(facts.reason)) {
        return CODEX_HISTORY_SEARCH_RECOVERY_HINT.to_string();
    }
    if facts.harness_binary == "codex" && facts.reason == "codex hook review prompt" {
        return format!(
            "open `/hooks` in that Codex pane, approve or disable the pending hook change, wait for the idle composer, then rerun `agent-doc route --dispatch-only {}` or the editor Run Agent Doc action",
            facts.file_display
        );
    }
    if facts.harness_binary == "codex" && facts.reason == "codex update-available dialog" {
        return format!(
            "Codex is asking whether to update — choose `Update now` or `Skip` (esc) in that pane yourself (agent-doc never answers it), wait for the idle composer, then rerun `agent-doc route --dispatch-only {}` or the editor Run Agent Doc action",
            facts.file_display
        );
    }

    "restore an idle prompt and retry".to_string()
}

/// Actor-record transition reason the supervisor writes immediately before it
/// types the document's own trigger into its pane (`auto_trigger_inject`).
pub const AUTO_TRIGGER_INJECT_TRANSITION_REASON: &str = "auto_trigger_inject";

/// `#grokreopen`: the pane-surface reason a dispatch-only reopen refuses on
/// names an active harness turn, as opposed to a modal, dialog, draft, or
/// interactive shell substate the operator must clear by hand.
pub fn dispatch_only_blocker_is_active_turn(harness_binary: &str, reason: &str) -> bool {
    matches!(
        (harness_binary, reason),
        ("grok", "active Grok Build turn")
            | ("codex", "active codex turn")
            | ("opencode", "opencode active turn")
            | ("claude", "active claude turn")
    )
}

/// `#grokreopen`: what the authoritative actor record says about the pane a
/// dispatch-only reopen found busy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyActiveTurnActorFacts<'a> {
    pub requested_pane: &'a str,
    pub actor_pane: &'a str,
    pub actor_busy: bool,
    pub transition_reason: &'a str,
    /// Unix seconds of the actor's last lifecycle transition.
    pub transition_timestamp_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOnlyActiveTurnProvenance {
    /// The supervisor already submitted this document's own trigger into the
    /// pane and the pane is still running that turn: a Run Agent Doc request is
    /// already being served, so a second trigger would be a duplicate dispatch.
    DocumentTriggerAlreadyRunning { started_at_secs: u64 },
    /// An active turn the actor record cannot attribute to this document's own
    /// trigger. `busy_since_secs` is set when the record proves when the pane
    /// went busy.
    OtherActiveTurn { busy_since_secs: Option<u64> },
}

/// `#grokreopen`: attribute an active turn on the dispatch pane. Only the
/// conjunction "actor busy on this pane" + "last transition was the
/// supervisor's own trigger inject" proves the run is already in progress; the
/// pane surface alone (spinner / cancel hint) cannot say who started the turn.
pub fn classify_dispatch_only_active_turn_provenance(
    facts: Option<DispatchOnlyActiveTurnActorFacts<'_>>,
) -> DispatchOnlyActiveTurnProvenance {
    let Some(facts) = facts else {
        return DispatchOnlyActiveTurnProvenance::OtherActiveTurn {
            busy_since_secs: None,
        };
    };
    let same_pane_busy = facts.actor_busy && facts.actor_pane == facts.requested_pane;
    let busy_since_secs = (same_pane_busy && facts.transition_timestamp_secs > 0)
        .then_some(facts.transition_timestamp_secs);
    if same_pane_busy && facts.transition_reason == AUTO_TRIGGER_INJECT_TRANSITION_REASON {
        return DispatchOnlyActiveTurnProvenance::DocumentTriggerAlreadyRunning {
            started_at_secs: facts.transition_timestamp_secs,
        };
    }
    DispatchOnlyActiveTurnProvenance::OtherActiveTurn { busy_since_secs }
}

/// `#grokreopen`: what a dispatch-only reopen does when its final pre-submit
/// capture refuses on a pane-surface blocker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOnlyActiveTurnRefusalDecision {
    /// Not an active turn (dialog, modal, draft, shell substate): keep the
    /// blocker-specific refusal and recovery hint.
    NotActiveTurn,
    /// The pane is running the document's own trigger, submitted by the
    /// supervisor; the route succeeds without a second trigger.
    AlreadyRunning { started_at_secs: u64 },
    /// The pane is genuinely busy on a turn this route cannot coalesce into.
    RefuseRunningTurn { busy_since_secs: Option<u64> },
}

/// `#grokreopen`: decide an active-turn refusal. The actor lookup runs only
/// for an active-turn reason. A route that carries its own prompt text never
/// coalesces into a running turn: that prompt would be lost.
pub fn decide_dispatch_only_active_turn_refusal(
    harness_binary: &str,
    reason: &str,
    has_queue_prompt: bool,
    provenance: impl FnOnce() -> DispatchOnlyActiveTurnProvenance,
) -> DispatchOnlyActiveTurnRefusalDecision {
    if !dispatch_only_blocker_is_active_turn(harness_binary, reason) {
        return DispatchOnlyActiveTurnRefusalDecision::NotActiveTurn;
    }
    match provenance() {
        DispatchOnlyActiveTurnProvenance::DocumentTriggerAlreadyRunning { started_at_secs }
            if !has_queue_prompt =>
        {
            DispatchOnlyActiveTurnRefusalDecision::AlreadyRunning { started_at_secs }
        }
        DispatchOnlyActiveTurnProvenance::DocumentTriggerAlreadyRunning { started_at_secs } => {
            DispatchOnlyActiveTurnRefusalDecision::RefuseRunningTurn {
                busy_since_secs: Some(started_at_secs),
            }
        }
        DispatchOnlyActiveTurnProvenance::OtherActiveTurn { busy_since_secs } => {
            DispatchOnlyActiveTurnRefusalDecision::RefuseRunningTurn { busy_since_secs }
        }
    }
}

fn dispatch_only_utc_time(secs: u64) -> String {
    agent_doc_turn::turn_status::format_rfc3339_utc_secs(secs).replace(".000Z", "Z")
}

fn dispatch_only_active_turn_stop_key(harness_binary: &str) -> &'static str {
    match harness_binary {
        "grok" => "`Ctrl+C`",
        "claude" | "codex" | "opencode" => "`Esc`",
        _ => "the harness's stop key",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyAlreadyRunningMessageFacts<'a> {
    pub harness_binary: &'a str,
    pub pane: &'a str,
    pub file_display: &'a str,
    pub started_at_secs: u64,
    pub outcome_fields: &'a str,
}

/// `#grokreopen`: success report for a Run Agent Doc that raced the
/// supervisor's own trigger. Nothing is wrong and nothing is asked of the
/// operator.
pub fn dispatch_only_already_running_message(
    facts: DispatchOnlyAlreadyRunningMessageFacts<'_>,
) -> String {
    format!(
        "[route] Run Agent Doc for {} is already running: the supervisor submitted this document's trigger into {} pane {} at {} and that turn is still in progress; no duplicate trigger was submitted already_running=document_trigger {}",
        facts.file_display,
        facts.harness_binary,
        facts.pane,
        dispatch_only_utc_time(facts.started_at_secs),
        facts.outcome_fields,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyActiveTurnRefusalMessageFacts<'a> {
    pub harness_binary: &'a str,
    pub pane: &'a str,
    pub file_display: &'a str,
    pub reason: &'a str,
    pub busy_since_secs: Option<u64>,
}

/// `#grokreopen`: refusal for a pane that is genuinely running a turn this
/// route cannot attribute to the document's own trigger. The pane will not
/// "restore" itself on request; it returns to an idle prompt when the turn
/// ends, so the message names the running turn and the two real choices.
pub fn dispatch_only_active_turn_refusal_message(
    facts: DispatchOnlyActiveTurnRefusalMessageFacts<'_>,
) -> String {
    let since = facts
        .busy_since_secs
        .map(|secs| format!(", busy since {}", dispatch_only_utc_time(secs)))
        .unwrap_or_default();
    format!(
        "dispatch-only {} reopen did not inject into pane {} for {} because that pane is running an active turn ({}{}); wait for the turn to finish, or stop it with {} in that pane, then rerun Run Agent Doc or `agent-doc route --dispatch-only {}`",
        facts.harness_binary,
        facts.pane,
        facts.file_display,
        facts.reason,
        since,
        dispatch_only_active_turn_stop_key(facts.harness_binary),
        facts.file_display,
    )
}

pub fn routed_dispatch_start_timeout(test_mode: bool) -> Duration {
    routed_dispatch_start_timeout_for_binary(None, test_mode)
}

pub fn routed_dispatch_start_timeout_for_binary(binary: Option<&str>, test_mode: bool) -> Duration {
    if test_mode {
        if matches!(binary, Some("opencode")) {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(1)
        }
    } else if matches!(binary, Some("opencode")) {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(10)
    }
}

/// Short re-probe window used when a routed dispatch finds the target pane
/// already mid-turn. This keeps queued-behind-active-turn detection fast while
/// still giving the harness a brief chance to prove the active turn is the new
/// routed prompt.
pub fn dispatch_start_busy_probe_timeout(test_mode: bool) -> Duration {
    if test_mode {
        Duration::from_millis(50)
    } else {
        Duration::from_millis(600)
    }
}

/// Short proof window before checking whether an accepted direct-pane dispatch
/// actually left the routed trigger drafted and only needs the harness submit key.
pub fn dispatch_start_early_resubmit_probe_timeout(test_mode: bool) -> Duration {
    if test_mode {
        Duration::from_millis(50)
    } else {
        Duration::from_millis(600)
    }
}

pub fn fresh_route_admission_timeout(test_mode: bool) -> Duration {
    if test_mode {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(30)
    }
}

/// The admission-projection wait, capped at the client's own deadline
/// (`#jbroutasync`).
///
/// `submit.deadline_ms` was written (`rpc.rs`, `command_plane.rs`) but never
/// read by dispatch. With a live child the controller waited 30s while the
/// JetBrains client gave up at `waitForReadySeconds * 1000` (observed
/// `timeout_ms=15000`), so the operator saw a timeout while the route was still
/// running — and the controller kept waiting for a projection nobody was
/// listening for. Waiting past the client's deadline cannot produce a useful
/// outcome, so take the smaller of the two.
///
/// A deadline of `None` (no client deadline supplied) keeps the base timeout.
pub fn routed_admission_timeout_with_client_deadline(
    live_child_for_file: bool,
    test_mode: bool,
    client_deadline: Option<Duration>,
) -> Duration {
    let base = routed_admission_timeout(live_child_for_file, test_mode);
    match client_deadline {
        Some(deadline) => base.min(deadline),
        None => base,
    }
}

pub fn routed_admission_timeout(live_child_for_file: bool, test_mode: bool) -> Duration {
    if test_mode {
        if live_child_for_file {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(1)
        }
    } else if live_child_for_file {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(15)
    }
}

pub fn existing_pane_ready_timeout(test_mode: bool) -> Duration {
    if test_mode {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(15)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchOnlyBusyRefusalFacts<'a> {
    pub generation: u64,
    pub file_display: &'a str,
    pub dispatch_pane: &'a str,
    pub harness_binary: &'a str,
    pub reason: &'a str,
    pub wait_secs: u64,
    pub recovery_hint: &'a str,
    pub active_turn_busy_cue: Option<&'a str>,
    pub blocked_outcome_fields: &'a str,
}

/// A busy generation whose ready-wait ended without a verified prompt.
///
/// The turn and its pending prompt stay where they are. The wording is the
/// dispatch-only busy refusal Idea already classifies as still-running, not
/// the unclassified deferral that became a persistent Run Agent Doc error.
pub fn retained_busy_generation_deferral(facts: DispatchOnlyBusyRefusalFacts<'_>) -> String {
    let body = dispatch_only_busy_refusal_message(facts);
    // The no-cue refusal names the actor, not the pane harness. Without this
    // phrase Idea's still-running summary calls a Grok pane Codex.
    let harness_cue = match facts.harness_binary {
        "grok" => "active grok turn",
        "claude" => "active claude turn",
        "opencode" => "opencode active turn",
        _ => "",
    };
    let suffix = if harness_cue.is_empty() || body.to_ascii_lowercase().contains(harness_cue) {
        String::new()
    } else {
        format!(" ({harness_cue})")
    };
    format!(
        "[route] dispatch for {} deferred: {body} Its current turn and the pending prompt are retained{suffix}.",
        facts.file_display,
    )
}

pub fn dispatch_only_busy_refusal_message(facts: DispatchOnlyBusyRefusalFacts<'_>) -> String {
    match facts.active_turn_busy_cue {
        Some(cue) => format!(
            "authoritative actor generation {} for {} owns pane {} but dispatch-only route will not inject a new trigger because the pane is busy on an active {} turn ({}), not at a dispatch-ready prompt. {} {}",
            facts.generation,
            facts.file_display,
            facts.dispatch_pane,
            facts.harness_binary,
            cue,
            facts.recovery_hint,
            facts.blocked_outcome_fields
        ),
        None => format!(
            "authoritative actor generation {} for {} owns pane {} but dispatch-only route will not inject a new trigger because {} did not return to a dispatch-ready prompt in the current generation after waiting {}s. {} {}",
            facts.generation,
            facts.file_display,
            facts.dispatch_pane,
            facts.reason,
            facts.wait_secs,
            facts.recovery_hint,
            facts.blocked_outcome_fields
        ),
    }
}

pub const STARTING_ACTOR_TIMEOUT_REASON: &str = "starting_actor_timeout";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartingTimeoutActorFacts<'a> {
    pub actor_blocked: bool,
    pub last_transition_reason: &'a str,
    pub prompt_ready: bool,
}

pub fn actor_blocked_by_starting_timeout(facts: StartingTimeoutActorFacts<'_>) -> bool {
    facts.actor_blocked && facts.last_transition_reason == STARTING_ACTOR_TIMEOUT_REASON
}

pub fn starting_timeout_blocked_actor_can_recover(facts: StartingTimeoutActorFacts<'_>) -> bool {
    actor_blocked_by_starting_timeout(facts) && facts.prompt_ready
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchRuntimeHealth {
    Healthy,
    Restartable,
    Halted { restart_count: u32 },
    Unreachable,
    NoSocket,
}

impl DispatchRuntimeHealth {
    pub fn label(self) -> String {
        match self {
            Self::Healthy => "healthy".to_string(),
            Self::Restartable => "restartable".to_string(),
            Self::Halted { restart_count } => {
                format!("halted(restart_count={restart_count})")
            }
            Self::Unreachable => "unreachable".to_string(),
            Self::NoSocket => "no_socket".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthoritativeRuntimeFacts {
    pub health: DispatchRuntimeHealth,
    pub actor_state_present: bool,
}

pub fn authoritative_actor_dispatch_guard_reason(
    facts: AuthoritativeRuntimeFacts,
) -> Option<String> {
    if facts.health != DispatchRuntimeHealth::Healthy {
        return Some(format!("supervisor health is {}", facts.health.label()));
    }
    if !facts.actor_state_present {
        return Some("supervisor actor_state is missing".to_string());
    }
    None
}

pub fn dispatch_only_busy_should_wait_for_ready(
    dispatch_only: bool,
    actor_state: DispatchActorState,
    has_queue_fallback: bool,
    pane_active_turn_busy: bool,
) -> bool {
    dispatch_only
        && actor_state == DispatchActorState::Busy
        && !has_queue_fallback
        && !pane_active_turn_busy
}

pub fn dispatch_only_should_probe_active_turn_cue(
    dispatch_only: bool,
    actor_state: DispatchActorState,
    prompt_context_present: bool,
    has_existing_inactive_queue_fallback: bool,
) -> bool {
    if !dispatch_only {
        return false;
    }
    match actor_state {
        DispatchActorState::Ready => true,
        DispatchActorState::Busy => {
            !prompt_context_present && !has_existing_inactive_queue_fallback
        }
        DispatchActorState::Other => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutedDispatchStartProof {
    /// The tmux text-plus-submit operation succeeded. No pane capture or
    /// harness state was observed; this is the terminal success boundary for
    /// explicit plain-trigger steering only.
    TransportSubmittedOnly,
    CommandAcceptedOnly,
    DispatchStartUnproven,
    /// The routed trigger was accepted into a pane that is mid-turn, so it is
    /// queued behind that active turn and dispatches when the turn finishes.
    /// Harness dispatch-start proof cannot arrive within the proof budget in
    /// this case, so the route short-circuits here instead of burning the full
    /// budget and filing a false `accepted_without_dispatch_start_proof` bug
    /// (#kjw0 / #jbrunautobug). Treated as accepted (not fail-closed) because
    /// the dispatch WAS accepted and will run.
    AcceptedQueuedBehindActiveTurn,
    HookPromptMatched,
    HookStateAdvanced,
    PaneStateChanged,
    /// (`#strandeddraftresubmit`) A trigger already stranded unsubmitted in the
    /// composer was submitted by this route instead of having a second trigger
    /// appended to it, and the controller then projected turn admission. That
    /// projection IS dispatch-start proof, so this is a full dispatch-start
    /// outcome, not accepted-only.
    StrandedDraftSubmitted,
}

impl RoutedDispatchStartProof {
    pub const fn dispatch_stage_label(self) -> &'static str {
        match self {
            Self::TransportSubmittedOnly => "transport_submitted",
            Self::CommandAcceptedOnly => "accepted",
            Self::DispatchStartUnproven => "accepted_without_dispatch_start_proof",
            Self::AcceptedQueuedBehindActiveTurn => "queued_behind_active_turn",
            Self::HookPromptMatched => "consumed",
            Self::HookStateAdvanced => "submitted",
            Self::PaneStateChanged => "pane_state_changed",
            Self::StrandedDraftSubmitted => "stranded_draft_submitted",
        }
    }

    pub const fn proof_scope_label(self) -> &'static str {
        match self {
            Self::TransportSubmittedOnly => "transport_only",
            Self::CommandAcceptedOnly
            | Self::DispatchStartUnproven
            | Self::AcceptedQueuedBehindActiveTurn => "accepted_only",
            Self::HookPromptMatched
            | Self::HookStateAdvanced
            | Self::PaneStateChanged
            | Self::StrandedDraftSubmitted => "dispatch_start",
        }
    }

    pub const fn proof_scope_description(self) -> &'static str {
        match self {
            Self::TransportSubmittedOnly => {
                "transport-only; one tmux text-plus-submit operation succeeded"
            }
            Self::CommandAcceptedOnly => {
                "accepted-only; no harness dispatch-start proof was available"
            }
            Self::DispatchStartUnproven => "accepted-only; harness dispatch-start proof timed out",
            Self::AcceptedQueuedBehindActiveTurn => {
                "accepted-only; routed trigger queued behind an active turn and dispatches when it finishes"
            }
            Self::HookPromptMatched => "dispatch-start proof matched the routed prompt",
            Self::HookStateAdvanced => "dispatch-start proof observed newer harness prompt state",
            Self::PaneStateChanged => "dispatch-start proof observed pane state leave idle chrome",
            Self::StrandedDraftSubmitted => {
                "dispatch-start proof projected turn admission after submitting a stranded composer draft"
            }
        }
    }

    pub const fn startup_miss_label(self) -> &'static str {
        match self {
            Self::TransportSubmittedOnly => "transport-submission",
            Self::CommandAcceptedOnly => "acceptance",
            Self::DispatchStartUnproven => "accepted-without-dispatch-proof",
            Self::AcceptedQueuedBehindActiveTurn => "queued-behind-active-turn",
            Self::HookPromptMatched => "consumption",
            Self::HookStateAdvanced => "submission",
            Self::PaneStateChanged => "pane-state-change",
            Self::StrandedDraftSubmitted => "stranded-draft-submission",
        }
    }

    /// True when this proof outcome means the routed trigger was accepted into a
    /// busy pane and queued behind an active turn (no immediate dispatch-start
    /// proof, but not a failure).
    pub const fn is_queued_behind_active_turn(self) -> bool {
        matches!(self, Self::AcceptedQueuedBehindActiveTurn)
    }

    /// Whether the harness proved that the routed trigger left the composer and
    /// began a turn. A slow model may not open its document cycle within the
    /// fresh-start admission window, but this proof means the session is live
    /// and must not be reaped or marked as a startup miss.
    pub const fn confirms_dispatch_start(self) -> bool {
        matches!(
            self,
            Self::HookPromptMatched
                | Self::HookStateAdvanced
                | Self::PaneStateChanged
                | Self::StrandedDraftSubmitted
        )
    }
}

/// Pure decision for the busy dispatch-start short-circuit. When the pane is not
/// mid-turn, returns `None` so the caller runs the normal proof wait. When the
/// pane is mid-turn, returns the short-probe proof if the active turn already
/// proved to be the routed prompt, otherwise `AcceptedQueuedBehindActiveTurn`.
pub fn busy_dispatch_start_outcome(
    pane_busy: bool,
    probe_proof: Option<RoutedDispatchStartProof>,
) -> Option<RoutedDispatchStartProof> {
    if !pane_busy {
        return None;
    }
    Some(probe_proof.unwrap_or(RoutedDispatchStartProof::AcceptedQueuedBehindActiveTurn))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodexRoutedDispatchStartProofFacts<'a> {
    pub trigger: &'a str,
    pub previous_session_id: Option<&'a str>,
    pub previous_turn_id: Option<&'a str>,
    pub previous_updated_at: Option<u64>,
    pub current_session_id: &'a str,
    pub current_turn_id: &'a str,
    pub current_updated_at: u64,
    pub current_prompt: &'a str,
}

pub fn codex_routed_dispatch_state_advanced(
    facts: &CodexRoutedDispatchStartProofFacts<'_>,
) -> bool {
    match (
        facts.previous_session_id,
        facts.previous_turn_id,
        facts.previous_updated_at,
    ) {
        (None, None, None) => true,
        (previous_session_id, previous_turn_id, previous_updated_at) => {
            previous_session_id != Some(facts.current_session_id)
                || previous_turn_id != Some(facts.current_turn_id)
                || previous_updated_at
                    .is_none_or(|updated_at| facts.current_updated_at > updated_at)
        }
    }
}

pub fn classify_codex_routed_dispatch_start_proof(
    facts: CodexRoutedDispatchStartProofFacts<'_>,
) -> Option<RoutedDispatchStartProof> {
    if !codex_routed_dispatch_state_advanced(&facts) {
        return None;
    }

    if facts.current_prompt.trim() == facts.trigger.trim() {
        Some(RoutedDispatchStartProof::HookPromptMatched)
    } else {
        Some(RoutedDispatchStartProof::HookStateAdvanced)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodexPaneDispatchStartProofFacts<'a> {
    pub pre_dispatch_content: &'a str,
    pub current_content: &'a str,
    pub pre_dispatch_has_busy_cue: bool,
    pub current_has_busy_cue: bool,
}

/// A new Codex busy cue after accepted pane input proves that the routed
/// command left the composer and started a turn. The submitted command remains
/// visible in Codex scrollback while the turn runs, so trigger visibility
/// cannot distinguish an active turn from an unsubmitted draft here.
pub fn codex_pane_busy_transition_after_acceptance(
    facts: CodexPaneDispatchStartProofFacts<'_>,
) -> bool {
    facts.current_content != facts.pre_dispatch_content
        && !facts.pre_dispatch_has_busy_cue
        && facts.current_has_busy_cue
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenCodePaneDispatchStartProofFacts<'a> {
    pub trigger: &'a str,
    pub pre_dispatch_content: &'a str,
    pub current_content: &'a str,
    pub current_has_ready_prompt_candidate: bool,
    pub current_is_idle_chrome_only_output: bool,
    pub current_has_busy_cue: bool,
    pub current_has_non_idle_output_line: bool,
}

pub fn opencode_pane_state_changed_from_idle(
    facts: OpenCodePaneDispatchStartProofFacts<'_>,
) -> bool {
    if facts.current_content == facts.pre_dispatch_content
        || recent_lines_contain_trigger(facts.current_content, facts.trigger)
    {
        return false;
    }
    if facts.current_has_ready_prompt_candidate || facts.current_is_idle_chrome_only_output {
        return false;
    }
    facts.current_has_busy_cue || facts.current_has_non_idle_output_line
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchStartProofDecision {
    Accepted,
    FailClosedAcceptedOnly,
}

pub fn decide_dispatch_start_proof(
    proof: RoutedDispatchStartProof,
    dispatch_start_proof_required: bool,
) -> DispatchStartProofDecision {
    if proof == RoutedDispatchStartProof::DispatchStartUnproven
        || matches!(
            proof,
            RoutedDispatchStartProof::TransportSubmittedOnly
                | RoutedDispatchStartProof::CommandAcceptedOnly
        ) && dispatch_start_proof_required
    {
        DispatchStartProofDecision::FailClosedAcceptedOnly
    } else {
        DispatchStartProofDecision::Accepted
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchStartProofFacts {
    pub proof: RoutedDispatchStartProof,
    pub dispatch_start_proof_required: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchStartProofClassification {
    pub decision: DispatchStartProofDecision,
}

pub fn classify_dispatch_start_proof(
    facts: DispatchStartProofFacts,
) -> DispatchStartProofClassification {
    DispatchStartProofClassification {
        decision: decide_dispatch_start_proof(facts.proof, facts.dispatch_start_proof_required),
    }
}

pub fn dispatch_only_dispatch_start_proof_required(_harness_binary: &str) -> bool {
    false
}

pub fn dispatch_only_starting_pane_ready_timeout_for_binary(
    binary: Option<&str>,
    test_mode: bool,
) -> Duration {
    if test_mode {
        Duration::from_millis(250)
    } else if matches!(binary, Some("opencode")) {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(2)
    }
}

pub fn dispatch_only_starting_pane_recovery_timeout_for_binary(
    binary: Option<&str>,
    test_mode: bool,
) -> Duration {
    if test_mode {
        return Duration::from_millis(400);
    }
    match binary {
        Some("opencode") => Duration::from_secs(15),
        Some("claude") => Duration::from_secs(10),
        Some("codex") => Duration::from_secs(8),
        _ => Duration::from_secs(5),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryBudget {
    pub timeout: Duration,
    pub poll_interval: Duration,
}

impl RetryBudget {
    pub const fn new(timeout: Duration, poll_interval: Duration) -> Self {
        Self {
            timeout,
            poll_interval,
        }
    }
}

pub fn authoritative_actor_ready_retry_budget(
    binary: Option<&str>,
    test_mode: bool,
) -> RetryBudget {
    RetryBudget::new(
        dispatch_only_starting_pane_recovery_timeout_for_binary(binary, test_mode),
        Duration::from_millis(100),
    )
}

pub fn dispatch_only_starting_pane_ready_retry_budget(
    binary: Option<&str>,
    test_mode: bool,
) -> RetryBudget {
    RetryBudget::new(
        dispatch_only_starting_pane_ready_timeout_for_binary(binary, test_mode),
        Duration::from_millis(100),
    )
}

pub fn dispatch_only_starting_pane_recovery_retry_budget(
    binary: Option<&str>,
    test_mode: bool,
) -> RetryBudget {
    RetryBudget::new(
        dispatch_only_starting_pane_recovery_timeout_for_binary(binary, test_mode),
        Duration::from_millis(100),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectPaneSubmitStatus {
    Accepted,
    TimedOut,
}

pub const DIRECT_PANE_EMPTY_ACCEPTANCE_STABLE_FOR: Duration = Duration::from_millis(900);
pub const DIRECT_PANE_MAX_ENTER_RESUBMITS_DEFAULT: usize = 30;

pub fn direct_pane_max_enter_resubmits_from_env_value(value: Option<&str>) -> usize {
    value
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DIRECT_PANE_MAX_ENTER_RESUBMITS_DEFAULT)
}

pub fn direct_pane_max_enter_resubmits() -> usize {
    let value = std::env::var("AGENT_DOC_DIRECT_PANE_MAX_ENTER_RESUBMITS").ok();
    direct_pane_max_enter_resubmits_from_env_value(value.as_deref())
}

/// Settle window the pass-through draft check waits out before *any* pane
/// observation counts.
///
/// It is load-bearing in both directions. `tmux send-keys` returns as soon as
/// the bytes reach the pty, long before the harness TUI has read and rendered
/// them, so a capture taken immediately after the send shows the pane as it was
/// *before* the trigger arrived — not the pane after the submit crossed. And
/// once the trigger is drafted, one frame of render lag can still show it after
/// the harness consumed the submit. So the window must elapse before an empty
/// composer may be read as `Cleared` and before a visible draft may be read as
/// stranded.
pub const PASS_THROUGH_STRANDED_DRAFT_SETTLE: Duration = Duration::from_millis(150);
/// `#netadv5` R8: override for [`PASS_THROUGH_STRANDED_DRAFT_SETTLE`]
/// (milliseconds). The window is localhost-tuned; a remote workspace whose TUI
/// renders slower raises it so an empty-looking composer is not read early.
pub const PASS_THROUGH_STRANDED_DRAFT_SETTLE_ENV: &str = "AGENT_DOC_PASS_THROUGH_SETTLE_MS";

pub fn pass_through_stranded_draft_settle_from_env_value(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(PASS_THROUGH_STRANDED_DRAFT_SETTLE)
}

pub fn pass_through_stranded_draft_settle() -> Duration {
    pass_through_stranded_draft_settle_from_env_value(
        std::env::var(PASS_THROUGH_STRANDED_DRAFT_SETTLE_ENV)
            .ok()
            .as_deref(),
    )
}
pub const PASS_THROUGH_STRANDED_DRAFT_MAX_ENTER_RESUBMITS_DEFAULT: usize = 3;

pub fn pass_through_stranded_draft_max_enter_resubmits_from_env_value(
    value: Option<&str>,
) -> usize {
    value
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(PASS_THROUGH_STRANDED_DRAFT_MAX_ENTER_RESUBMITS_DEFAULT)
}

pub fn pass_through_stranded_draft_max_enter_resubmits() -> usize {
    let value = std::env::var("AGENT_DOC_PASS_THROUGH_STRANDED_DRAFT_MAX_ENTER_RESUBMITS").ok();
    pass_through_stranded_draft_max_enter_resubmits_from_env_value(value.as_deref())
}

/// What a pass-through submit should do after observing the pane once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassThroughStrandedDraftAction {
    /// The trigger is no longer the visible draft — the submit crossed.
    Cleared,
    /// The trigger is still drafted but the harness is mid-turn, so the
    /// trigger is queued behind that turn rather than stranded. Pressing a
    /// submit key into an active turn is never the repair.
    DeferredPaneBusy,
    /// The pane has not been observed after a settle window yet, so nothing it
    /// shows is evidence about this submit. Sleep and look again.
    SettleAndReobserve,
    /// The trigger is still sitting unsent in an idle composer and a bare
    /// submit key is still available within budget.
    EnterResubmit,
    /// Still stranded with the resubmit budget spent; report rather than
    /// keep pressing keys into a pane that is not consuming them.
    ExhaustedStillStranded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PassThroughStrandedDraftFacts {
    pub draft_visible: bool,
    pub pane_busy: bool,
    /// Whether a settle window has already elapsed since the last thing this
    /// repair did to the pane — the original text+submit send, or a bare submit
    /// key it pressed. Until it has, the pane shows pre-send state and answers
    /// nothing about this submit.
    pub settled: bool,
    pub enters_sent: usize,
    pub max_enters: usize,
    /// Consecutive settled observations that found an IDLE composer holding no
    /// draft, BEFORE this one (`#runsubmitclaude`).
    pub clear_observations: usize,
    /// How many such observations a `Cleared` verdict needs from an idle pane.
    pub required_clear_observations: usize,
}

/// `#runsubmitclaude`: consecutive idle-and-empty observations required before
/// an idle pane may be called cleared.
///
/// The pass-through repair samples more frequently than the ordinary direct-pane
/// acceptance window so it can repair a visible draft quickly. The empty verdict
/// must nevertheless cover that whole established window: a fixed sample count
/// let two 150ms observations report success while Codex was still rendering the
/// trigger into its composer.
pub fn pass_through_stranded_draft_required_clear_observations(settle: Duration) -> usize {
    let settle_nanos = settle.as_nanos().max(1);
    let stable_nanos = DIRECT_PANE_EMPTY_ACCEPTANCE_STABLE_FOR.as_nanos();
    stable_nanos.div_ceil(settle_nanos).max(1) as usize
}

/// `#runfilesubmit`: the pass-through single-submit path sends text and the
/// submit key in one `tmux send-keys` call and returns transport-only proof
/// without ever looking at the pane. When the harness TUI absorbs that
/// trailing `Enter` into the same input burst, the trigger is left in the
/// composer and no document cycle ever starts — the operator sees "Run Agent
/// Doc did not submit". Absence of proof is not proof of a stranded draft, so
/// only an exact visible draft authorizes a bare submit key.
///
/// `#runsubmitclaude`: the settle window gates the `Cleared` verdict too, not
/// just the resubmit. "I did not look yet" and "I looked and the composer is
/// empty" are different observations, and collapsing them made the check report
/// success on a strand (`#idlerevisionreactive`, applied to a pane instead of a
/// controller probe). Observed 2026-08-08 06:15:08Z on
/// `tasks/agent-doc/agent-doc-bugs2.md` pane `%25`: the check logged
/// `outcome=cleared enters_sent=0 elapsed_ms=1` — one millisecond after
/// `send-keys`, before Claude Code could have rendered a keystroke — and the
/// trigger was still sitting unsubmitted in the composer 44 seconds later.
/// Nothing a pane shows within a millisecond of the send is about that send, so
/// the first observation always waits.
/// `#runsubmitclaude` (second pass): ONE settle window is still not proof. An
/// idle pane showing no draft is ambiguous between "the trigger was submitted
/// and the turn already finished" and "the keystrokes have not rendered yet",
/// and 150ms lands squarely on that boundary — the same
/// `#idlerevisionreactive` collapse, one window later. Observed 2026-08-08
/// 16:23:39Z on `tasks/agent-doc/agent-doc-bugs2.md` pane `%25`:
/// `outcome=cleared enters_sent=0 elapsed_ms=153` while the operator watched
/// the trigger sit unsubmitted in the composer; the same pane at 16:22:28Z saw
/// the draft on its first observation and repaired it (`enters_sent=1
/// elapsed_ms=306`). So an IDLE-and-empty verdict must remain provisional for
/// the same 900ms window as ordinary direct-pane acceptance; counting just two
/// 150ms samples reproduced the strand on Codex in a split pane.
///
/// A BUSY pane showing no draft needs no confirmation: the harness working is
/// positive evidence that the trigger crossed the composer and started a turn.
/// That keeps the fast success path free — only the genuinely ambiguous
/// idle-and-empty case pays the stable-empty acceptance window.
pub const fn classify_pass_through_stranded_draft_action(
    facts: PassThroughStrandedDraftFacts,
) -> PassThroughStrandedDraftAction {
    if !facts.settled {
        PassThroughStrandedDraftAction::SettleAndReobserve
    } else if facts.draft_visible {
        if facts.pane_busy {
            PassThroughStrandedDraftAction::DeferredPaneBusy
        } else if facts.enters_sent < facts.max_enters {
            PassThroughStrandedDraftAction::EnterResubmit
        } else {
            PassThroughStrandedDraftAction::ExhaustedStillStranded
        }
    } else if facts.pane_busy
        // A working harness is positive evidence the trigger crossed the
        // composer, so a busy pane clears on the first settled look. An IDLE
        // empty composer proves nothing on its own and must be confirmed.
        || facts.clear_observations + 1 >= facts.required_clear_observations
    {
        PassThroughStrandedDraftAction::Cleared
    } else {
        PassThroughStrandedDraftAction::SettleAndReobserve
    }
}

/// Terminal actions end the repair; the others ask for another observation.
pub const fn pass_through_stranded_draft_action_is_terminal(
    action: PassThroughStrandedDraftAction,
) -> bool {
    matches!(
        action,
        PassThroughStrandedDraftAction::Cleared
            | PassThroughStrandedDraftAction::DeferredPaneBusy
            | PassThroughStrandedDraftAction::ExhaustedStillStranded
    )
}

pub const fn pass_through_stranded_draft_action_label(
    action: PassThroughStrandedDraftAction,
) -> &'static str {
    match action {
        PassThroughStrandedDraftAction::Cleared => "cleared",
        PassThroughStrandedDraftAction::DeferredPaneBusy => "deferred_pane_busy",
        PassThroughStrandedDraftAction::SettleAndReobserve => "settle_and_reobserve",
        PassThroughStrandedDraftAction::EnterResubmit => "enter_resubmit",
        PassThroughStrandedDraftAction::ExhaustedStillStranded => "exhausted_still_stranded",
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PassThroughStrandedDraftLogFacts<'a> {
    pub file_display: &'a str,
    pub pane: &'a str,
    pub harness_binary: &'a str,
    pub action: PassThroughStrandedDraftAction,
    pub enters_sent: usize,
    pub elapsed_ms: u128,
    pub capture_failed: bool,
}

/// (`#ptsubmitmetric`) Did this repair have to press a bare submit key?
///
/// The load-bearing question for `#passthroughsplitprofile` — "does the initial
/// single-call text+Enter send actually drop for claude?" — has exactly one
/// honest answer in the logs, and it is NOT `outcome=enter_resubmit`.
/// `EnterResubmit` is a NON-terminal action: the repair loop `continue`s on it
/// and only terminal actions reach `log_op`, so that label can never appear in a
/// production ops.log and counting it always yields zero no matter how many
/// submits drop. `enters_sent` is incremented only inside the `EnterResubmit`
/// branch, so a nonzero count on a TERMINAL line is the real signal.
///
/// Deriving it still meant hand-parsing `enters_sent` out of every line and
/// knowing that history, so the terminal line now states the conclusion
/// directly.
pub const fn pass_through_stranded_draft_resubmit_required(enters_sent: usize) -> bool {
    enters_sent > 0
}

pub fn pass_through_stranded_draft_log_line(facts: PassThroughStrandedDraftLogFacts<'_>) -> String {
    format!(
        "route_pass_through_submit_draft file={} pane={} harness={} outcome={} enters_sent={} resubmit_required={} elapsed_ms={} capture_failed={}",
        facts.file_display,
        facts.pane,
        facts.harness_binary,
        pass_through_stranded_draft_action_label(facts.action),
        facts.enters_sent,
        pass_through_stranded_draft_resubmit_required(facts.enters_sent),
        facts.elapsed_ms,
        facts.capture_failed,
    )
}

/// `#netadv5` R8: what a route does when it pressed `Enter` on a stranded
/// draft and the controller did not project admission within the bounded wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrandedDraftUnobservedAdmission {
    /// The composer no longer holds this trigger: the `Enter` was consumed and
    /// the turn is (or will be) admitted. Report submitted-unproven; never
    /// inject a second trigger.
    SubmittedUnproven,
    /// The composer still holds this exact trigger: the `Enter` was not
    /// consumed yet. Retry later (the next route re-presses `Enter` on the same
    /// draft); appending a fresh trigger would duplicate the prompt.
    RetryLater,
}

/// A slow admission projection is not proof of non-admission. Only the pane
/// re-observed still holding the identical draft is evidence the submit did
/// not land, and even then the remedy is a retry, never a second trigger.
pub fn stranded_draft_unobserved_admission_followup(
    after: PreDispatchStrandedDraftAction,
) -> StrandedDraftUnobservedAdmission {
    match after {
        PreDispatchStrandedDraftAction::ResubmitStrandedDraft => {
            StrandedDraftUnobservedAdmission::RetryLater
        }
        _ => StrandedDraftUnobservedAdmission::SubmittedUnproven,
    }
}

/// What a routed dispatch should do about the composer state it observes
/// *before* it injects anything (`#strandeddraftresubmit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreDispatchStrandedDraftAction {
    /// The pane could not be captured. "I did not look" is not "the composer is
    /// empty" and it is certainly not "a draft is stranded"
    /// (`#idlerevisionreactive`): unknown pane state never authorizes pressing a
    /// submit key, and never blocks the normal dispatch path either.
    ObserveUnavailable,
    /// The composer holds no draft of this trigger, so the normal
    /// text-plus-submit dispatch is correct.
    DispatchFresh,
    /// This trigger is visible but the harness is mid-turn. Pressing a submit
    /// key into an active turn is never the repair, and a path that types with
    /// no composer check of its own must refuse rather than append a second
    /// trigger (`#managedipcdraftguard`).
    DeferPaneBusy,
    /// An idle, dispatch-ready composer is still holding this trigger
    /// unsubmitted. Submit that draft instead of appending a second trigger to
    /// it.
    ResubmitStrandedDraft,
    /// The composer holds a draft that is NOT this trigger. Injecting appends to
    /// it with no separator, so the harness receives one concatenated line
    /// (`#concatdraftinject`), and a running turn takes that line as one queued
    /// message (`#managedipcdraftguard`). Nothing here is agent-doc's text to
    /// clear, so the dispatch fails closed and leaves the draft exactly as it is.
    DeferForeignDraft,
    /// The composer does not have focus: the terminal cursor sits below its
    /// bottom rule, on a surface such as Claude's agents panel
    /// (`#agentpanelghostdraft`). Typed text and a submit key go to that
    /// surface, not to the composer, so nothing is typed until focus returns.
    DeferComposerUnfocused,
}

impl PreDispatchStrandedDraftAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ObserveUnavailable => "observe_unavailable",
            Self::DispatchFresh => "dispatch_fresh",
            Self::DeferPaneBusy => "defer_pane_busy",
            Self::ResubmitStrandedDraft => "resubmit_stranded_draft",
            Self::DeferForeignDraft => "defer_foreign_draft",
            Self::DeferComposerUnfocused => "defer_composer_unfocused",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreDispatchStrandedDraftFacts {
    /// Whether the pane capture succeeded at all.
    pub pane_captured: bool,
    /// Whether this trigger is visible in the CURRENT draft of a dispatch-ready
    /// composer. Callers on long-lived panes must derive this from a
    /// cursor-anchored ready prompt plus
    /// [`route_trigger_visible_in_current_draft`], never a whole-capture
    /// substring match — scrollback holds every previously submitted trigger
    /// (`#autotriggerscrollbackecho`).
    pub trigger_drafted: bool,
    /// Whether the harness shows a busy cue.
    pub pane_busy: bool,
    /// Whether the composer holds a draft that is not this trigger
    /// (`#concatdraftinject`). Derive it from the composer projection's
    /// `OperatorDraft` preview, never from raw scrollback.
    pub foreign_draft: bool,
    /// Whether the terminal cursor sits outside the composer, below its bottom
    /// rule (`#agentpanelghostdraft`). Derive it from
    /// `claude_composer_unfocused_at_cursor`.
    pub composer_unfocused: bool,
}

/// (`#strandeddraftresubmit`) Classify the composer BEFORE a routed dispatch
/// injects a trigger into it.
///
/// The live failure, operator-reported 2026-08-09 on `sdk.md` pane `%926`: an
/// earlier injection left `agent-doc <FILE>` sitting unsubmitted in the Claude
/// Code composer. `agent-doc` sent nothing to that pane for 29 seconds (zero
/// `tmux_input_event`), route waited 26.3s on the starting actor, and then
/// injected a SECOND trigger — which appended to the stranded draft and
/// submitted both as one prompt.
///
/// [`repair_pass_through_stranded_draft`]-style repair already existed, but it
/// is wired to the POST-dispatch path: it can only fix a draft the same call
/// created, so a draft stranded BEFORE the ready-wait is never submitted on its
/// own. `#jbtsiftnosub2` implements exactly this pre-check for FRESH route panes;
/// an existing dispatch-only pane needs the same guarantee.
///
/// A press of `Enter` needs a successful capture that proves an idle,
/// dispatch-ready composer still holding this exact trigger. A draft that is not
/// this trigger refuses on an idle or a busy pane alike.
pub const fn classify_pre_dispatch_stranded_draft_action(
    facts: PreDispatchStrandedDraftFacts,
) -> PreDispatchStrandedDraftAction {
    if !facts.pane_captured {
        PreDispatchStrandedDraftAction::ObserveUnavailable
    } else if facts.composer_unfocused && !facts.foreign_draft {
        // Neither typing nor a submit key reaches an unfocused composer, and a
        // submit key on Claude's agents panel opens the selected agent.
        PreDispatchStrandedDraftAction::DeferComposerUnfocused
    } else if !facts.trigger_drafted {
        if facts.foreign_draft {
            PreDispatchStrandedDraftAction::DeferForeignDraft
        } else {
            PreDispatchStrandedDraftAction::DispatchFresh
        }
    } else if facts.pane_busy {
        PreDispatchStrandedDraftAction::DeferPaneBusy
    } else {
        PreDispatchStrandedDraftAction::ResubmitStrandedDraft
    }
}

/// How long a pre-dispatch stranded-draft resubmit waits for the controller to
/// project turn admission before falling through to the normal dispatch.
///
/// Bounded well under the dispatch-start proof budget: this is a repair attempt
/// on an already-typed request, and falling through re-runs the normal path.
pub const fn pre_dispatch_stranded_draft_admission_timeout(is_test: bool) -> Duration {
    if is_test {
        Duration::from_millis(50)
    } else {
        Duration::from_secs(3)
    }
}

pub fn direct_pane_submit_acceptance_timeout() -> Duration {
    Duration::from_secs(1)
}

pub fn direct_pane_submit_acceptance_budget() -> Duration {
    // tmux/control-mode delivery can spend the whole acceptance window plus a
    // final capture poll before pane input disappears. Keep the budget above
    // that window so "over_budget" means slower than the path can observe.
    Duration::from_millis(1500)
}

pub fn direct_pane_submit_outcome(
    status: DirectPaneSubmitStatus,
    dispatch_start_proof: Option<RoutedDispatchStartProof>,
) -> &'static str {
    match (status, dispatch_start_proof) {
        (DirectPaneSubmitStatus::Accepted, _) => "accepted",
        (DirectPaneSubmitStatus::TimedOut, Some(_)) => "acceptance_unobserved_dispatch_proven",
        (DirectPaneSubmitStatus::TimedOut, None) => "acceptance_unobserved",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectPaneDispatchStartProofFacts {
    pub await_start_proof: bool,
    pub submit_status: DirectPaneSubmitStatus,
}

pub fn direct_pane_should_await_dispatch_start_proof(
    facts: DirectPaneDispatchStartProofFacts,
) -> bool {
    facts.await_start_proof || facts.submit_status != DirectPaneSubmitStatus::Accepted
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DirectPaneAcceptancePollState {
    saw_trigger_visible: bool,
    first_empty_capture_at: Option<Duration>,
}

impl DirectPaneAcceptancePollState {
    pub const fn saw_trigger_visible(self) -> bool {
        self.saw_trigger_visible
    }
}

pub fn direct_pane_acceptance_poll_status(
    state: &mut DirectPaneAcceptancePollState,
    elapsed: Duration,
    trigger_visible: bool,
) -> Option<DirectPaneSubmitStatus> {
    if trigger_visible {
        state.saw_trigger_visible = true;
        state.first_empty_capture_at = None;
        return None;
    }

    if state.saw_trigger_visible {
        return Some(DirectPaneSubmitStatus::Accepted);
    }

    let first_empty_at = state.first_empty_capture_at.get_or_insert(elapsed);
    if elapsed.saturating_sub(*first_empty_at) >= DIRECT_PANE_EMPTY_ACCEPTANCE_STABLE_FOR {
        Some(DirectPaneSubmitStatus::Accepted)
    } else {
        None
    }
}

/// `#run-agent-doc-latency`: true when an empty composer can be accepted as a
/// PROVEN dispatch immediately, skipping the `DIRECT_PANE_EMPTY_ACCEPTANCE_STABLE_FOR`
/// (900ms) empty-stable confirmation window.
///
/// Holds only when all three are true: the trigger is no longer in the composer
/// (`!trigger_visible`), we NEVER observed it drafted (`!saw_trigger_visible` — the
/// submit fired faster than the first pane capture), and the pane shows an ACTIVE
/// turn (`pane_busy`, e.g. a working spinner / `esc to interrupt`). A started turn
/// is unambiguous proof that the trigger dispatched, so waiting out the empty-stable
/// window only adds latency to every fast Run Agent Doc dispatch. The idle-empty
/// case (`pane_busy == false`) is a possible no-op send into a not-ready pane and
/// must still serve the empty-stable + non-dispatch path, so this returns false
/// there.
pub fn direct_pane_fast_accept_on_processing(
    trigger_visible: bool,
    saw_trigger_visible: bool,
    pane_busy: bool,
) -> bool {
    !trigger_visible && !saw_trigger_visible && pane_busy
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectPaneEnterResubmitFacts {
    pub profile_allows_pending_draft_enter_resubmit: bool,
    pub status: DirectPaneSubmitStatus,
    pub trigger_visible: bool,
}

pub fn direct_pane_needs_enter_resubmit(facts: DirectPaneEnterResubmitFacts) -> bool {
    direct_pane_post_send_action(DirectPanePostSendFacts {
        profile_allows_pending_draft_enter_resubmit: facts
            .profile_allows_pending_draft_enter_resubmit,
        status: facts.status,
        trigger_visible: facts.trigger_visible,
    }) == DirectPanePostSendAction::SubmitVisibleDraft
}

/// Exhaustive post-send recovery vocabulary for direct-pane dispatch.
///
/// There is deliberately no full-payload resend action. Once the tmux transport
/// accepts a full trigger, absence-only pane polling is ambiguous: a fast harness
/// may consume the draft between captures. Recovery may submit a positively
/// observed exact draft with bare Enter, or await the outer dispatch-start proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectPanePostSendAction {
    AwaitDispatchProof,
    SubmitVisibleDraft,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectPanePostSendFacts {
    pub profile_allows_pending_draft_enter_resubmit: bool,
    pub status: DirectPaneSubmitStatus,
    pub trigger_visible: bool,
}

pub const fn direct_pane_post_send_action(
    facts: DirectPanePostSendFacts,
) -> DirectPanePostSendAction {
    if facts.profile_allows_pending_draft_enter_resubmit
        && matches!(facts.status, DirectPaneSubmitStatus::TimedOut)
        && facts.trigger_visible
    {
        DirectPanePostSendAction::SubmitVisibleDraft
    } else {
        DirectPanePostSendAction::AwaitDispatchProof
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectPaneEnterResubmitAttemptFacts {
    pub profile_allows_pending_draft_enter_resubmit: bool,
    pub status: DirectPaneSubmitStatus,
    pub trigger_visible: bool,
    pub attempts_sent: usize,
    pub max_attempts: usize,
}

pub fn direct_pane_can_continue_enter_resubmit(facts: DirectPaneEnterResubmitAttemptFacts) -> bool {
    facts.attempts_sent < facts.max_attempts
        && direct_pane_needs_enter_resubmit(DirectPaneEnterResubmitFacts {
            profile_allows_pending_draft_enter_resubmit: facts
                .profile_allows_pending_draft_enter_resubmit,
            status: facts.status,
            trigger_visible: facts.trigger_visible,
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectPaneExistingDraftSubmitFacts {
    pub profile_allows_pending_draft_enter_resubmit: bool,
    pub trigger_visible: bool,
}

pub fn direct_pane_can_enter_existing_draft(facts: DirectPaneExistingDraftSubmitFacts) -> bool {
    facts.profile_allows_pending_draft_enter_resubmit && facts.trigger_visible
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteCloseoutDrainOutcome {
    NoOpenCycle,
    Recovered(String),
    Blocked {
        reason: String,
        context: RouteCloseoutBlockContext,
    },
    /// GH 91: the open cycle's durable capture is deterministically
    /// unlandable (GH 90's structural/marker refusal). No retained-write or
    /// commit recovery can clear it, so the route fails closed with the
    /// operator report instead of waiting behind it.
    Unlandable(String),
}

/// Typed context retained when a closeout drain blocks. Route adapters use this
/// instead of parsing operator-facing recovery text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteCloseoutBlockContext {
    OpenEmptyPreflight,
    /// A durable captured response owns closeout. Its retained finalize worker
    /// reacts to controller state/delivery edges; it is not governed by the
    /// stale-empty-preflight cadence.
    CapturedFinalizeRecovery,
    /// GH #228 (`#routeliveturnverdict`): session-check classified the open
    /// cycle as a live owner-scoped `preflight_started` turn (IN PROGRESS) and
    /// the live-turn guards refused to cancel or repair it. The owner is busy
    /// doing the work; this is never a recovery request, so route reports a
    /// benign wait and never surfaces `session cancel-turn`.
    LiveOwnerTurn,
    Other,
}

/// Positive evidence that a route's durable steering has a live turn which can
/// consume it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteOwnerTurnEvidence {
    Live,
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteExplicitSendDecision {
    DeliverToLiveOwner,
    BlockOwnerAbsent,
    DeferNoExplicitItems,
}

pub const fn classify_route_explicit_send(
    explicit_items: usize,
    owner_turn: RouteOwnerTurnEvidence,
) -> RouteExplicitSendDecision {
    if explicit_items == 0 {
        RouteExplicitSendDecision::DeferNoExplicitItems
    } else if matches!(owner_turn, RouteOwnerTurnEvidence::Live) {
        RouteExplicitSendDecision::DeliverToLiveOwner
    } else {
        RouteExplicitSendDecision::BlockOwnerAbsent
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseoutBlockDispatchFacts {
    pub recovery_queues_prompt_for_after_closeout: bool,
    pub active_queue_head: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseoutBlockDispatchDecision {
    EnqueuePromptForAfterCloseout,
    WaitForActiveQueueHead { head: String },
    FailClosed,
}

pub fn classify_closeout_block_dispatch(
    facts: CloseoutBlockDispatchFacts,
) -> CloseoutBlockDispatchDecision {
    if facts.recovery_queues_prompt_for_after_closeout {
        return CloseoutBlockDispatchDecision::EnqueuePromptForAfterCloseout;
    }
    if let Some(head) = facts.active_queue_head {
        return CloseoutBlockDispatchDecision::WaitForActiveQueueHead { head };
    }
    CloseoutBlockDispatchDecision::FailClosed
}

/// A captured or `write_applied` closeout already has an owner: retained
/// commit recovery. With no prompt to enqueue and no drainable queue head,
/// `FailClosed` reports that the route was not queued and reads as a request
/// to resubmit finalize or write. That recovery forbids both. Yield instead.
pub fn retained_recovery_owns_failed_closeout_block(
    context: RouteCloseoutBlockContext,
    decision: &CloseoutBlockDispatchDecision,
) -> bool {
    matches!(context, RouteCloseoutBlockContext::CapturedFinalizeRecovery)
        && matches!(decision, CloseoutBlockDispatchDecision::FailClosed)
}

/// `#routedrainnextaction`: format the user-facing outcome fields for a route
/// closeout block. When route/turn recovery supplied a concrete command for a
/// stuck cycle, surface the exact unblocker instead of the queue-behind-owner
/// wait outcome.
pub fn route_closeout_user_outcome_fields(
    blocked_recovery_command: Option<&str>,
    owner_turn: RouteOwnerTurnEvidence,
) -> String {
    if let Some(command) = blocked_recovery_command {
        return format!(
            "ui_outcome_contract={} ui_outcome=blocked_with_exact_unblocker ui_outcome_class=blocked next_action=follow_unblocker unblocker=run_recovery_command recovery_command={}",
            DISPATCH_BLOCKED_USER_FACING_OUTCOME_CONTRACT_VERSION, command
        );
    }
    if matches!(owner_turn, RouteOwnerTurnEvidence::Absent) {
        return format!(
            "ui_outcome_contract={} ui_outcome=blocked_owner_absent ui_outcome_class=blocked next_action=retry_after_closeout_recovery",
            DISPATCH_BLOCKED_USER_FACING_OUTCOME_CONTRACT_VERSION
        );
    }
    format!(
        "ui_outcome_contract={} ui_outcome=queued_behind_owner ui_outcome_class=ok next_action=wait_for_owner_turn_to_drain",
        DISPATCH_BLOCKED_USER_FACING_OUTCOME_CONTRACT_VERSION
    )
}

/// Controller projection change observed while routed dispatch is waiting for
/// an active closeout to reach a terminal boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseoutProjectionChange {
    Terminal,
    Superseded,
    OwnerReleased,
    TimedOut,
}

/// Next route action derived from the controller-owned closeout projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseoutDrainProjection {
    DispatchReady,
    RecoverAfterOwnerRelease,
    AwaitingTerminal,
}

pub const fn project_closeout_drain(change: CloseoutProjectionChange) -> CloseoutDrainProjection {
    match change {
        CloseoutProjectionChange::Terminal | CloseoutProjectionChange::Superseded => {
            CloseoutDrainProjection::DispatchReady
        }
        CloseoutProjectionChange::OwnerReleased => {
            CloseoutDrainProjection::RecoverAfterOwnerRelease
        }
        CloseoutProjectionChange::TimedOut => CloseoutDrainProjection::AwaitingTerminal,
    }
}

pub fn dispatch_error_is_coalesced(message: &str) -> bool {
    message.contains(DISPATCH_COALESCED_IN_FLIGHT_MARKER)
}

pub fn dispatch_command_kind_is_operator_reopen(command_kind: &str) -> bool {
    matches!(command_kind, "managed_reopen" | "dispatch_only_reopen")
}

/// Accepted-stage of the one open steering request a live-turn Run Agent Doc
/// records (`#steercoalesce`). It is not an injection receipt.
pub const DISPATCH_OPERATOR_STEERING_STAGE: &str = "operator_steering";

/// Accepted-stage returned when another operator reopen folds into that
/// pending steering request. The audit row itself uses
/// [`DISPATCH_STEERING_COALESCED_FAILED_STAGE`] so it does not become a second
/// pending request.
pub const DISPATCH_OPERATOR_STEERING_COALESCED_STAGE: &str = "operator_steering_coalesced";

pub const DISPATCH_STEERING_COALESCED_FAILED_STAGE: &str = "steering_coalesced";

/// A pane blocker that means the owner turn is running, not a permission
/// prompt, dialog, or draft. Only these cues may become steering.
pub fn dispatch_blocker_is_live_owner_turn(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("active") && lower.contains("turn") && !lower.contains("permission")
}

/// What an operator Run Agent Doc does when dispatch admission sees the owner
/// pane (`#steercoalesce`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveTurnOperatorDispatch {
    /// Not an operator reopen against a live owner turn. The existing
    /// admission applies, including `actor_turn_busy` for automated callers
    /// and for non-turn blockers.
    Continue,
    /// First operator reopen while that turn is live. Accept it as steering
    /// and do not authorize a trigger.
    AcceptSteering,
    /// A steering request is already the latest unfailed dispatch. Fold this
    /// reopen into it instead of failing or authorizing another trigger.
    CoalescePendingSteering,
}

pub fn classify_live_turn_operator_dispatch(
    live_owner_turn: bool,
    operator_reopen: bool,
    pending_steering: bool,
) -> LiveTurnOperatorDispatch {
    if !(live_owner_turn && operator_reopen) {
        return LiveTurnOperatorDispatch::Continue;
    }
    if pending_steering {
        LiveTurnOperatorDispatch::CoalescePendingSteering
    } else {
        LiveTurnOperatorDispatch::AcceptSteering
    }
}

pub fn dispatch_error_stale_generation_redirect_target(message: &str) -> Option<u64> {
    if !message.contains(DISPATCH_STALE_GENERATION_REDIRECT_MARKER) {
        return None;
    }
    message.split("retry_generation=").nth(1).and_then(|rest| {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u64>().ok()
    })
}

/// `#recoverableautoretry`: true only for a controller dispatch refusal that
/// provably delivered nothing and names a plain re-dispatch as its remedy.
///
/// The refusal must be a `dispatch blocked for …` bail (the controller recorded a
/// `Blocked` receipt with `dispatch_start_proven=false` and returned before any
/// authorization, so no prompt reached the pane) AND carry the
/// `ui_outcome_class=recoverable next_action=retry_dispatch` contract. Every other
/// recoverable outcome (for example `recovered_and_retried`, which names a
/// supervisor restart) and every blocked/operator outcome stays terminal.
pub fn dispatch_error_is_recoverable_retry(message: &str) -> bool {
    let class = format!("ui_outcome_class={DISPATCH_RECOVERABLE_OUTCOME_CLASS}");
    let next_action = format!("next_action={DISPATCH_RETRY_DISPATCH_NEXT_ACTION}");
    message.contains("dispatch blocked for ")
        && message.split_whitespace().any(|token| token == class)
        && message.split_whitespace().any(|token| token == next_action)
}

/// `#recoverableautoretry`: the tmux capture budget for the `attempt`-th
/// (1-based) controller re-read of the owner pane. Each observed timeout doubles
/// the next budget, capped at `cap`, so a host whose tmux server is answering
/// slowly gets a longer read instead of three identical reads that all lose the
/// same race. The total stays bounded: `base + 2*base + … ≤ attempts * cap`.
pub fn dispatch_pane_capture_attempt_timeout(
    base: Duration,
    cap: Duration,
    attempt: usize,
) -> Duration {
    let doublings = attempt.saturating_sub(1).min(16) as u32;
    base.saturating_mul(1u32 << doublings).min(cap.max(base))
}

/// `#ctlprobeloadbudget`: the largest multiple of the unloaded pane-capture
/// budget a loaded host can earn. Per-core load above this does not buy more
/// time; the total ceiling still bounds the whole observation.
pub const DISPATCH_PANE_CAPTURE_MAX_LOAD_SCALE_PERMILLE: u32 = 4_000;

/// `#ctlprobeloadbudget`: a measured host-load sample (the 1-minute load
/// average and the CPUs this process may run on). It is the only input that
/// scales the controller's dispatch pane-capture budget, so tests inject it
/// instead of reading the machine they run on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HostLoadSample {
    pub load_avg_1m: f64,
    pub online_cpus: usize,
}

impl HostLoadSample {
    /// Runnable load per CPU in thousandths, or `None` when the sample cannot
    /// say anything (no CPUs, or a non-finite / negative load).
    pub fn load_per_core_permille(&self) -> Option<u32> {
        if self.online_cpus == 0 || !self.load_avg_1m.is_finite() || self.load_avg_1m < 0.0 {
            return None;
        }
        let permille = (self.load_avg_1m * 1000.0 / self.online_cpus as f64).round();
        Some(permille.min(u32::MAX as f64) as u32)
    }
}

/// `#ctlprobeloadbudget`: the controller's per-dispatch tmux capture budget
/// after scaling by measured host load.
///
/// `base` / `cap` are the first-read and per-read budgets (they keep the
/// `#recoverableautoretry` doubling shape); `total` is the hard ceiling on the
/// sum of every read's budget, so a heavily loaded host earns longer reads but
/// a wedged tmux server still fails closed well inside the dispatch RPC
/// deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchPaneCaptureBudget {
    pub base: Duration,
    pub cap: Duration,
    pub total: Duration,
    /// Applied scale in thousandths (1000 = unloaded budget).
    pub load_scale_permille: u32,
}

impl DispatchPaneCaptureBudget {
    /// The budget for the `attempt`-th (1-based) read after `spent` has already
    /// been granted to earlier reads that timed out. `None` once the total
    /// ceiling is exhausted: the observation then fails closed.
    pub fn attempt_timeout(&self, attempt: usize, spent: Duration) -> Option<Duration> {
        let remaining = self.total.saturating_sub(spent);
        if remaining.is_zero() {
            return None;
        }
        Some(dispatch_pane_capture_attempt_timeout(self.base, self.cap, attempt).min(remaining))
    }
}

/// `#ctlprobeloadbudget`: scale the dispatch pane-capture budget by measured
/// per-core host load.
///
/// On 2026-11-05 a 20-worker build run drove this 32-core host to load ~100. A
/// budget fixed for an idle host can then time out on a pane that is merely
/// slow to read, and a timeout refuses `Run Agent Doc` with
/// `actor_turn_observation_unavailable` even when the pane is idle. A longer
/// fixed timeout would make every wedged-server refusal slower on an idle host,
/// so the budget scales instead with what the host is measurably doing:
///
/// - per-core load at or below 1.0 (or no sample) keeps the unloaded budget
///   exactly;
/// - above that, `base` and `cap` scale linearly with per-core load, up to
///   [`DISPATCH_PANE_CAPTURE_MAX_LOAD_SCALE_PERMILLE`];
/// - every read stays inside `total_ceiling` (never below the unscaled first
///   read), so the worst case is bounded no matter what load reports.
///
/// The scale changes only how long the controller waits for tmux to answer.
/// It never changes what an answer means: a captured busy cue still refuses
/// with `actor_turn_busy`, and an unreadable pane still fails closed.
pub fn dispatch_pane_capture_budget(
    base: Duration,
    cap: Duration,
    total_ceiling: Duration,
    load: Option<HostLoadSample>,
) -> DispatchPaneCaptureBudget {
    let load_scale_permille = load
        .and_then(|sample| sample.load_per_core_permille())
        .unwrap_or(1_000)
        .clamp(1_000, DISPATCH_PANE_CAPTURE_MAX_LOAD_SCALE_PERMILLE);
    let scale = |budget: Duration| budget.saturating_mul(load_scale_permille) / 1_000;
    let total = total_ceiling.max(base);
    let scaled_base = scale(base).min(total);
    DispatchPaneCaptureBudget {
        base: scaled_base,
        cap: scale(cap.max(base)).clamp(scaled_base, total),
        total,
        load_scale_permille,
    }
}

/// `#ctlprobelatencytelemetry`: what one dispatch pane observation measurably
/// cost. Wall time around each read, so unlike the budget it includes the
/// spawn of the tmux client and the 5ms poll of the bounded capture: reads
/// report a floor near 5ms, and `elapsed` can exceed the granted budgets, which
/// is what the dispatch RPC deadline actually pays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DispatchPaneCaptureTiming {
    /// Reads issued, the timed-out ones included.
    pub reads: u32,
    /// Wall time of the read that ended the observation.
    pub last_read: Duration,
    /// Wall time of every read together.
    pub elapsed: Duration,
}

impl DispatchPaneCaptureTiming {
    pub fn record_read(&mut self, read: Duration) {
        self.reads = self.reads.saturating_add(1);
        self.last_read = read;
        self.elapsed = self.elapsed.saturating_add(read);
    }
}

/// `#ctlprobelatencytelemetry`: the ops-log fields that let the
/// `#ctlprobeloadbudget` limits be tuned from data: the load sample, the budget
/// it earned, and what the reads cost. `total_ms` is the budget's ceiling and
/// `elapsed_ms` the measured wall time.
pub fn dispatch_pane_capture_telemetry_fields(
    load: Option<HostLoadSample>,
    budget: &DispatchPaneCaptureBudget,
    timing: DispatchPaneCaptureTiming,
) -> String {
    format!(
        "load_avg_1m={} online_cpus={} load_scale_permille={} base_ms={} cap_ms={} total_ms={} reads={} last_read_ms={} elapsed_ms={}",
        load.map(|l| format!("{:.2}", l.load_avg_1m))
            .unwrap_or_else(|| "unknown".to_string()),
        load.map(|l| l.online_cpus.to_string())
            .unwrap_or_else(|| "unknown".to_string()),
        budget.load_scale_permille,
        budget.base.as_millis(),
        budget.cap.as_millis(),
        budget.total.as_millis(),
        timing.reads,
        timing.last_read.as_millis(),
        timing.elapsed.as_millis(),
    )
}

pub fn pause_reason_is_stale_supervisor_churn_stop(reason: &str) -> bool {
    let r = reason.to_ascii_lowercase();
    if OpsLogEvent::SupervisorBinaryStale.is_line_or_field_value(&r)
        || r.contains("stale supervisor")
        || r.contains("stale host supervisor")
        || r.contains("stale route-owned supervisor")
    {
        return true;
    }
    let is_churn_stop = r.contains("churn-stop") || r.contains("churn_stop");
    is_churn_stop && r.contains("needs operator recycle")
}

pub fn stale_supervisor_pid_from_pause_reason(reason: &str) -> Option<u32> {
    let lower = reason.to_ascii_lowercase();
    let rest = lower.split("pid").nth(1)?;
    let digits: String = rest
        .trim_start_matches([' ', '=', ':', '#'])
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

pub fn stale_queue_pause_pid_from_dispatch_error(message: &str) -> Option<u32> {
    if message.contains(DISPATCH_SUPERVISOR_RESTART_REDIRECT_MARKER) {
        let pid = message
            .split("stale_pid=")
            .nth(1)
            .map(|rest| {
                rest.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
            })
            .and_then(|digits| digits.parse::<u32>().ok())
            .unwrap_or(0);
        return Some(pid);
    }
    if message.contains("failed_stage=queue_paused")
        && pause_reason_is_stale_supervisor_churn_stop(message)
    {
        return Some(stale_supervisor_pid_from_pause_reason(message).unwrap_or(0));
    }
    None
}

pub fn stale_queue_pause_recovery_from_dispatch_error(
    message: &str,
) -> Option<StaleQueuePauseRecovery> {
    stale_queue_pause_pid_from_dispatch_error(message).map(StaleQueuePauseRecovery::new)
}

pub fn spent_preset_id_from_pause_reason(reason: &str) -> Option<String> {
    let marker = " preset head is spent";
    let lower = reason.to_ascii_lowercase();
    if let Some(idx) = lower.find(marker) {
        let candidate = lower[..idx]
            .rsplit(|ch: char| ch.is_whitespace() || matches!(ch, ':' | ';' | ',' | '(' | '['))
            .next()?
            .trim()
            .trim_start_matches('#');
        if valid_preset_pause_id(candidate) {
            return Some(candidate.to_string());
        }
    }
    preset_token_unserviceable_id_from_pause_reason(&lower)
}

fn preset_token_unserviceable_id_from_pause_reason(lower_reason: &str) -> Option<String> {
    if !lower_reason.contains("preset-token") || !lower_reason.contains("un-drainable") {
        return None;
    }
    let (_, rest) = lower_reason.split_once("(#")?;
    let candidate: String = rest
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .collect();
    if valid_preset_pause_id(&candidate) {
        Some(candidate)
    } else {
        None
    }
}

fn valid_preset_pause_id(candidate: &str) -> bool {
    !candidate.is_empty()
        && candidate
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#jbroutasync`: the controller must not outwait the client that asked.
    /// Observed live — the JetBrains client gave up at 15s while the controller
    /// waited to 30s, so the operator saw a timeout while the route was still
    /// running and the controller waited for a projection nobody would read.
    #[test]
    fn routed_cycle_projection_wait_is_capped_at_the_client_deadline() {
        let base = routed_admission_timeout(true, false);
        assert_eq!(
            base,
            Duration::from_secs(30),
            "base timeout with live child"
        );

        // The live regression: client deadline shorter than the base.
        assert_eq!(
            routed_admission_timeout_with_client_deadline(
                true,
                false,
                Some(Duration::from_secs(15))
            ),
            Duration::from_secs(15),
            "must not wait past the client's own deadline"
        );

        // A longer client deadline must not extend the controller's own bound.
        assert_eq!(
            routed_admission_timeout_with_client_deadline(
                true,
                false,
                Some(Duration::from_secs(120))
            ),
            base,
            "a generous client deadline must not raise the controller bound"
        );

        // No deadline supplied keeps existing behavior exactly.
        assert_eq!(
            routed_admission_timeout_with_client_deadline(true, false, None),
            base
        );
        assert_eq!(
            routed_admission_timeout_with_client_deadline(false, false, None),
            routed_admission_timeout(false, false)
        );
    }

    #[test]
    fn controller_dispatch_receipt_vocabulary_has_stable_labels() {
        assert_eq!(
            ControllerDispatchResultStatus::Rejected.as_str(),
            "rejected"
        );
        assert_eq!(
            ControllerDispatchResultStatus::Accepted.as_str(),
            "accepted"
        );
        assert_eq!(ControllerDispatchResultStatus::Queued.as_str(), "queued");
        assert_eq!(ControllerDispatchResultStatus::Running.as_str(), "running");
        assert_eq!(
            ControllerDispatchResultStatus::Completed.as_str(),
            "completed"
        );
        assert_eq!(ControllerDispatchResultStatus::Blocked.as_str(), "blocked");
        assert_eq!(
            ControllerDispatchProofScope::AcceptedOnly.as_str(),
            "accepted_only"
        );
        assert_eq!(
            ControllerDispatchProofScope::DispatchStart.as_str(),
            "dispatch_start"
        );

        let receipt = ControllerDispatchReceipt {
            receipt_id: 7,
            command_kind: "managed_reopen".to_string(),
            status: ControllerDispatchResultStatus::Accepted,
            stage: "authorized".to_string(),
            accepted_stage: Some("authorized".to_string()),
            failed_stage: None,
            proof_scope: ControllerDispatchProofScope::AcceptedOnly,
            dispatch_start_proven: false,
        };
        assert_eq!(receipt.status.as_str(), "accepted");
        assert_eq!(receipt.proof_scope.as_str(), "accepted_only");
    }

    #[test]
    fn codex_routed_dispatch_start_proof_accepts_any_newer_state_for_same_file() {
        let facts = CodexRoutedDispatchStartProofFacts {
            trigger: "agent-doc /tmp/task.md",
            previous_session_id: Some("codex-session"),
            previous_turn_id: Some("turn-1"),
            previous_updated_at: Some(10),
            current_session_id: "codex-session",
            current_turn_id: "turn-2",
            current_updated_at: 11,
            current_prompt: "/review current changes",
        };
        assert_eq!(
            classify_codex_routed_dispatch_start_proof(facts),
            Some(RoutedDispatchStartProof::HookStateAdvanced)
        );
    }

    #[test]
    fn codex_routed_dispatch_start_proof_matches_trigger_prompt() {
        let facts = CodexRoutedDispatchStartProofFacts {
            trigger: "agent-doc /tmp/task.md",
            previous_session_id: None,
            previous_turn_id: None,
            previous_updated_at: None,
            current_session_id: "codex-session",
            current_turn_id: "turn-1",
            current_updated_at: 10,
            current_prompt: " agent-doc /tmp/task.md ",
        };
        assert_eq!(
            classify_codex_routed_dispatch_start_proof(facts),
            Some(RoutedDispatchStartProof::HookPromptMatched)
        );
    }

    #[test]
    fn codex_routed_dispatch_start_proof_waits_for_state_advance() {
        let facts = CodexRoutedDispatchStartProofFacts {
            trigger: "agent-doc /tmp/task.md",
            previous_session_id: Some("codex-session"),
            previous_turn_id: Some("turn-1"),
            previous_updated_at: Some(10),
            current_session_id: "codex-session",
            current_turn_id: "turn-1",
            current_updated_at: 10,
            current_prompt: "agent-doc /tmp/task.md",
        };
        assert_eq!(classify_codex_routed_dispatch_start_proof(facts), None);
    }

    #[test]
    fn codex_pane_busy_transition_proves_dispatch_when_hook_state_lags() {
        let before = "\
›

  gpt-5.6 · ~/work/sample-app · 40% left
";
        let active = "\
› agent-doc /work/sample-app/tasks/sampleorders.md

• I’m opening the Agent Doc session and checking the repository context first.

• Ran tsift status
  └ Index status: fresh

• Working (4s • esc to interrupt)

› Write tests for @filename
";
        assert!(
            codex_pane_busy_transition_after_acceptance(CodexPaneDispatchStartProofFacts {
                pre_dispatch_content: before,
                current_content: active,
                pre_dispatch_has_busy_cue: false,
                current_has_busy_cue: true,
            }),
            "a new Codex Working cue after accepted pane input is dispatch-start proof even when the prompt remains in scrollback"
        );

        let drafted = "\
› agent-doc /work/sample-app/tasks/sampleorders.md

  gpt-5.6 · ~/work/sample-app · 40% left
";
        assert!(
            !codex_pane_busy_transition_after_acceptance(CodexPaneDispatchStartProofFacts {
                pre_dispatch_content: before,
                current_content: drafted,
                pre_dispatch_has_busy_cue: false,
                current_has_busy_cue: false,
            }),
            "a drafted command without an active-turn cue is not dispatch-start proof"
        );
        assert!(
            !codex_pane_busy_transition_after_acceptance(CodexPaneDispatchStartProofFacts {
                pre_dispatch_content: active,
                current_content: active,
                pre_dispatch_has_busy_cue: true,
                current_has_busy_cue: true,
            }),
            "an unchanged pane that was already busy is not proof for a newly routed command"
        );
    }

    #[test]
    fn opencode_pane_state_change_proof_requires_trigger_to_leave_composer() {
        let trigger = "agent-doc tasks/bugs.md";
        let before = ">\n";
        let drafted = format!("> {trigger}\n");
        assert!(
            !opencode_pane_state_changed_from_idle(OpenCodePaneDispatchStartProofFacts {
                trigger,
                pre_dispatch_content: before,
                current_content: &drafted,
                current_has_ready_prompt_candidate: false,
                current_is_idle_chrome_only_output: false,
                current_has_busy_cue: true,
                current_has_non_idle_output_line: true,
            }),
            "drafted trigger text is pane input, not dispatch-start proof"
        );

        let active = "\
Working (2s - esc to interrupt)
zai/glm-5 - ~/work/btakita/agent-loop - context 0% used
";
        assert!(
            opencode_pane_state_changed_from_idle(OpenCodePaneDispatchStartProofFacts {
                trigger,
                pre_dispatch_content: before,
                current_content: active,
                current_has_ready_prompt_candidate: false,
                current_is_idle_chrome_only_output: false,
                current_has_busy_cue: true,
                current_has_non_idle_output_line: true,
            }),
            "OpenCode leaving idle chrome for active output should prove dispatch start"
        );

        let idle_status = "zai/glm-5 - ~/work/btakita/agent-loop - context 0% used\n";
        assert!(
            !opencode_pane_state_changed_from_idle(OpenCodePaneDispatchStartProofFacts {
                trigger,
                pre_dispatch_content: before,
                current_content: idle_status,
                current_has_ready_prompt_candidate: false,
                current_is_idle_chrome_only_output: true,
                current_has_busy_cue: false,
                current_has_non_idle_output_line: false,
            }),
            "idle status chrome alone must not prove dispatch start"
        );
    }

    /// `#ghostsuggestresubmit` regression from the 2026-10-11 sdk.md pane
    /// capture: a dim prompt suggestion of the trigger is an empty composer,
    /// so the payload is NOT pending (the drain must dispatch fresh, not press
    /// Enter on nothing). The same text typed at normal intensity is pending.
    #[test]
    fn dim_ghost_suggestion_of_trigger_is_not_pending_payload() {
        let payload = "/agent-doc /home/brian/work/btakita/agent-loop/src/haiven-dev/tasks/sdk.md";
        let rule = "\x1b[38;5;244m\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\x1b[39m";
        let footer = "  \x1b[38;5;211m\u{23f5}\u{23f5} bypass permissions on\x1b[38;5;246m \u{b7} 1 shell\x1b[39m";
        let frame = |composer: &str| {
            format!(
                "  then run /agent-doc tasks/sdk.md, and I'll record everything.\n\n\x1b[38;5;246m\u{273b} Cogitated for 31m 36s\x1b[39m\n\n{rule}\n{composer}\n{rule}\n{footer}\n"
            )
        };
        let is_prompt = |line: &str| {
            let line = strip_ansi(line);
            let line = line.trim_start();
            line.starts_with('\u{276f}') || line.starts_with("\u{23f5}\u{23f5}")
        };
        let ghost = frame(&format!("\x1b[39m\u{276f} \x1b[2m{payload}\x1b[0m"));
        assert!(
            !dispatch_payload_pending_in_current_input(&ghost, payload, is_prompt, is_prompt),
            "a dim prompt suggestion is an empty composer, not a stranded draft"
        );
        let typed = frame(&format!("\x1b[39m\u{276f} {payload}"));
        assert!(
            dispatch_payload_pending_in_current_input(&typed, payload, is_prompt, is_prompt),
            "the same trigger typed at normal intensity is still pending"
        );
    }

    #[test]
    fn recent_lines_contain_trigger_matches_claude_trigger() {
        let content = "\
history line
\x1b[32m\u{276f}\x1b[0m /agent-doc test.md
";
        assert!(recent_lines_contain_trigger(content, "/agent-doc test.md"));
        assert!(!recent_lines_contain_trigger(content, "agent-doc test.md"));
    }

    #[test]
    fn recent_lines_contain_trigger_matches_codex_trigger() {
        let content = "\
history line
> agent-doc test.md
";
        assert!(recent_lines_contain_trigger(content, "agent-doc test.md"));
        assert!(!recent_lines_contain_trigger(content, "/agent-doc test.md"));
    }

    #[test]
    fn recent_lines_contain_trigger_matches_wrapped_codex_trigger() {
        let trigger = "agent-doc /home/brian/work/btakita/agent-loop/src/session-share/tasks/claudescore-3.md";
        let content = "\
\u{203a} agent-doc /home/brian/work/btakita/agent-loop/src/session-share/tasks/claud
escore-3.md
gpt-5.4 high - ~/work/btakita/agent-loop/src/session-share - Context 31% used
";
        assert!(
            recent_lines_contain_trigger(content, trigger),
            "wrapped Codex composer lines must still count as pending input"
        );
    }

    #[test]
    fn dispatch_payload_pending_matches_relative_codex_agent_doc_draft() {
        let payload =
            "agent-doc /home/brian/work/btakita/agent-loop/src/sample-app/tasks/sampleorders.md";
        let content = "\
› agent-doc tasks/sampleorders.md
agent-doc tasks/sampleorders.md
agent-doc tasks/sampleorders.md
agent-doc tasks/sampleorders.md
gpt-5.5 xhigh · ~/work/btakita/agent-loop/src/sample-app · Context 0% use
";

        assert!(
            dispatch_payload_pending_in_current_input(
                content,
                payload,
                |_| false,
                |line| line.trim_start().starts_with('›')
            ),
            "idle-queue dedupe must recognize equivalent relative Codex drafts before appending another trigger"
        );
    }

    #[test]
    fn dispatch_payload_pending_detects_codex_context_clear_draft() {
        let content = concat!(
            "older output\n",
            "› /clear\n",
            "gpt-5.5 high · ~/work/btakita/agent-loop · Context 41% used\n",
        );

        assert!(
            dispatch_payload_pending_in_current_input(
                content,
                "/clear",
                |line| line.trim() == "›",
                |_| false
            ),
            "idle-queue recovery must see a visible Codex /clear draft and resubmit Enter"
        );
    }

    #[test]
    fn dispatch_payload_pending_ignores_submitted_context_clear_scrollback() {
        let content = concat!(
            "✶ Generating... (3s · esc to interrupt)\n",
            "  ❯ /clear\n",
            "────────────────────\n",
            "❯ Press up to edit queued messages\n",
            "────────────────────\n",
            "  Opus 4.8 ctx:10% ~/work/btakita/agent-loop main brian@host\n",
        );

        assert!(
            !dispatch_payload_pending_in_current_input(
                content,
                "/clear",
                |line| line.trim() == "❯",
                |_| false
            ),
            "a prior submitted /clear in scrollback must not suppress or resubmit the next drain"
        );
    }

    /// (`#autotriggerscrollbackecho`) The live flood: the supervisor auto-trigger
    /// verifier read a long-lived pane's CONSUMED transcript echo of
    /// `/agent-doc <FILE>` as a stranded composer draft, resent `Enter`, and
    /// re-dispatched the same document every idle tick.
    ///
    /// Captured from pane `%30` on 2026-07-18 while the loop was running.
    #[test]
    fn auto_trigger_scrollback_echo_is_not_a_pending_draft() {
        let content = concat!(
            "  no drainable head, so the trigger is firing against an idle document.\n",
            "\n",
            "✻ Cogitated for 1m 0s\n",
            "\n",
            "❯ /agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md\n",
            "\n",
            "  Searching for 8 patterns, reading 3 files, running 5 shell commands…\n",
            "❯\n",
            "  Opus 4.8 ctx:17% ~/…/src/agent-doc main brian@host\n",
        );

        assert!(
            !route_trigger_visible_in_current_draft(
                content,
                "/agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md",
                |line| line.trim() == "❯" || line.trim().starts_with("❯ "),
            ),
            "a consumed trigger above a later prompt line is transcript history, not a stranded draft"
        );
    }

    /// (`#autotriggerscrollbackecho`) The harder half: Claude Code QUEUES input
    /// received while busy and echoes it verbatim above
    /// `❯ Press up to edit queued messages`. That shape means the trigger was
    /// ACCEPTED. Resending `Enter` there submits it a second time, which is what
    /// turned one stranded-trigger guard into a duplicate-dispatch flood.
    #[test]
    fn auto_trigger_queued_message_echo_is_not_a_pending_draft() {
        let content = concat!(
            "✽ Razzle-dazzling… (2m 32s · ↓ 7.2k tokens)\n",
            "\n",
            "  ❯ /agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md\n",
            "\n",
            "────────────────────\n",
            "❯ Press up to edit queued messages\n",
            "────────────────────\n",
            "  Opus 4.8 ctx:17% ~/…/src/agent-doc main brian@host\n",
        );

        assert!(
            !route_trigger_visible_in_current_draft(
                content,
                "/agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md",
                |line| line.trim() == "❯" || line.trim().starts_with("❯ "),
            ),
            "a queued (accepted) trigger must never be resubmitted as if it were unsubmitted"
        );
    }

    /// Pins WHY the scope limit on `pane_composer_has_pending_trigger` exists:
    /// the whole-capture substring match DOES false-fire on the same live
    /// capture. It stays sound only for its brand-new-fresh-pane caller
    /// (`#jbtsiftnosub2`), where scrollback is empty.
    #[test]
    fn whole_capture_match_false_fires_on_scrollback_echo() {
        let content = concat!(
            "❯ /agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md\n",
            "  Searching for 8 patterns…\n",
            "❯\n",
        );

        assert!(
            pane_composer_has_pending_trigger(
                content,
                "/agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md",
            ),
            "documents the defect: whole-capture matching cannot tell consumed history from a draft"
        );
    }

    /// The negative control. Without it the two tests above would pass for a
    /// verifier that simply never reports a stranded draft, silently regressing
    /// `#restartfreshtriggerstranded` back to the original stranded prompt.
    #[test]
    fn auto_trigger_genuinely_stranded_draft_is_still_detected() {
        let content = concat!(
            "  Welcome to Claude Code\n",
            "\n",
            "❯ /agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)\n",
        );

        assert!(
            route_trigger_visible_in_current_draft(
                content,
                "/agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md",
                |line| line.trim() == "❯",
            ),
            "a trigger sitting in the composer with no later prompt line is the stranded shape"
        );
    }

    #[test]
    fn dispatch_payload_pending_detects_opencode_new_palette_row() {
        let content = concat!(
            "older output\n",
            "/new        New session\n",
            "/models     Select model\n",
            "> /new\n",
        );

        assert!(dispatch_payload_pending_in_current_input(
            content,
            "/new",
            |line| line.trim() == ">",
            |_| false
        ));
    }

    #[test]
    fn dispatch_payload_pending_detects_opencode_selected_new_session_command() {
        let content = concat!(
            "older output\n",
            "> New session\n",
            "zai/glm-5 · ~/work/btakita/agent-loop · context 0% used\n",
        );

        assert!(
            dispatch_payload_pending_in_current_input(
                content,
                "/new",
                |line| line.trim() == ">",
                |_| false
            ),
            "OpenCode can replace `/new` with the selected command label before the final submit Enter"
        );

        let structured = concat!(
            "older output\n",
            "> session_new\n",
            "zai/glm-5 · ~/work/btakita/agent-loop · context 0% used\n",
        );
        assert!(
            dispatch_payload_pending_in_current_input(
                structured,
                "/new",
                |line| line.trim() == ">",
                |_| false
            ),
            "OpenCode can also surface the selected command id before submission"
        );
    }

    #[test]
    fn codex_shell_search_blocker_allows_only_shell_search_reasons() {
        assert!(is_codex_shell_search_blocker(Some(
            "interactive shell reverse-i-search"
        )));
        assert!(is_codex_shell_search_blocker(Some(
            "interactive shell history search"
        )));

        assert!(!is_codex_shell_search_blocker(Some("active codex turn")));
        assert!(!is_codex_shell_search_blocker(Some(
            "queued draft in composer"
        )));
        assert!(!is_codex_shell_search_blocker(Some(
            "active permission prompt"
        )));
        assert!(!is_codex_shell_search_blocker(Some(" reverse-i-search")));
        assert!(!is_codex_shell_search_blocker(None));
    }

    #[test]
    fn normalize_context_session_trims_and_rejects_blank() {
        assert_eq!(
            normalize_context_session(Some("agent-doc")),
            Some("agent-doc")
        );
        assert_eq!(
            normalize_context_session(Some("  work-session \n")),
            Some("work-session")
        );
        assert_eq!(normalize_context_session(Some("")), None);
        assert_eq!(normalize_context_session(Some(" \t\n")), None);
        assert_eq!(normalize_context_session(None), None);
    }

    #[test]
    fn is_stash_window_name_matches_route_stash_windows() {
        assert!(is_stash_window_name("stash"));
        assert!(is_stash_window_name("stash-1"));
        assert!(is_stash_window_name("stash-42"));
        assert!(is_stash_window_name("stash-"));
        assert!(!is_stash_window_name(""));
        assert!(!is_stash_window_name("agent-doc"));
        assert!(!is_stash_window_name("stashed"));
    }

    #[test]
    fn line_contains_trigger_rejects_codex_substring_inside_claude_trigger() {
        assert!(line_contains_trigger(
            "\u{276f} /agent-doc test.md",
            "/agent-doc test.md"
        ));
        assert!(!line_contains_trigger(
            "\u{276f} /agent-doc test.md",
            "agent-doc test.md"
        ));
    }

    #[test]
    fn auto_dispatch_coalesces_only_when_same_cycle_in_flight() {
        assert!(dispatch_should_coalesce_in_flight(true, false));
        assert!(!dispatch_should_coalesce_in_flight(true, true));
        assert!(!dispatch_should_coalesce_in_flight(false, false));
        assert!(!dispatch_should_coalesce_in_flight(false, true));
    }

    /// `#netadv5` R9: a slow `make install` that outlives the 120s TTL while
    /// its supervisor is alive is not a lost settle; only a dead supervisor is.
    #[test]
    fn recycle_ttl_elapsed_with_live_supervisor_is_not_abandonment() {
        let ttl = RECYCLE_INFLIGHT_SETTLE_TTL_SECS;
        let marked = 1_000;
        let late = marked + ttl + 30;
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_owner(marked, late, ttl, true),
            RecycleInflightUnsettledVerdict::RefuseOwnerStillRecycling
        );
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_owner(marked, late, ttl, false),
            RecycleInflightUnsettledVerdict::ProceedAbandoned
        );
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_owner(marked, marked + 5, ttl, true),
            RecycleInflightUnsettledVerdict::KeepWaiting
        );
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_owner(0, late, ttl, false),
            RecycleInflightUnsettledVerdict::FailClosed
        );
    }

    /// `#dispatchreadyselfheal`: the live `frontend.md` wedge. `started-4351`
    /// marked 02:00:14, the supervisor registered ready at 02:00:18, and its
    /// settle was minted at the stale epoch and dropped. Hours later the
    /// supervisor is alive and past the TTL — the R9 refusal — but the ready
    /// registration after the start proves the boundary is over.
    #[test]
    fn ready_registration_after_recycle_start_settles_the_gate() {
        let ttl = RECYCLE_INFLIGHT_SETTLE_TTL_SECS;
        let marked = 1_791_597_614; // 2026-10-10T02:00:14Z
        let ready = marked + 4; // 02:00:18Z
        let hours_later = marked + 3 * 3600;

        // The production refusal, reproduced without the readiness evidence.
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_readiness(marked, hours_later, ttl, true, None),
            RecycleInflightUnsettledVerdict::RefuseOwnerStillRecycling
        );
        // With it, the gate self-heals: past the TTL, and inside it too.
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_readiness(
                marked,
                hours_later,
                ttl,
                true,
                Some(ready)
            ),
            RecycleInflightUnsettledVerdict::ProceedReadyAfterStart
        );
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_readiness(
                marked,
                ready + 1,
                ttl,
                true,
                Some(ready)
            ),
            RecycleInflightUnsettledVerdict::ProceedReadyAfterStart
        );

        // A registration at or before the start is the pre-`execve` process:
        // no evidence, the R9 / TTL verdicts stand.
        for stale in [marked, marked - 1] {
            assert!(!recycle_inflight_ready_after_start(marked, Some(stale)));
            assert_eq!(
                recycle_inflight_unsettled_verdict_with_readiness(
                    marked,
                    hours_later,
                    ttl,
                    true,
                    Some(stale)
                ),
                RecycleInflightUnsettledVerdict::RefuseOwnerStillRecycling
            );
            assert_eq!(
                recycle_inflight_unsettled_verdict_with_readiness(
                    marked,
                    marked + 5,
                    ttl,
                    true,
                    Some(stale)
                ),
                RecycleInflightUnsettledVerdict::KeepWaiting
            );
        }
        // An unstamped mark stays fail-closed even with a registration.
        assert!(!recycle_inflight_ready_after_start(0, Some(ready)));
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_readiness(
                0,
                hours_later,
                ttl,
                true,
                Some(ready)
            ),
            RecycleInflightUnsettledVerdict::FailClosed
        );
    }

    /// `#runfrontenderror`: the same `frontend.md` ledger (`InFlight@4351`,
    /// marked 02:00:14) after the 0.35.483 self-heal shipped. The live owner,
    /// pid 1989646, was still the 0.35.481 process: it registered `ready`
    /// before readiness stamps existed (`ready_registered_at` NULL) and mapped
    /// a superseded binary, so the R9 refusal could never end on its own.
    #[test]
    fn superseded_owner_past_ttl_requests_replacement_instead_of_refusing_forever() {
        let ttl = RECYCLE_INFLIGHT_SETTLE_TTL_SECS;
        let marked = 1_791_597_614; // 2026-10-10T02:00:14Z
        let refused_at = 1_791_656_138; // 2026-10-10T18:15:38Z

        // The production refusal: no stamp, owner alive.
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_evidence(
                marked,
                refused_at,
                ttl,
                true,
                None,
                Some(true)
            ),
            RecycleInflightUnsettledVerdict::ReplaceSupersededOwner
        );
        // Unknown or current binary: R9 stands (no new proceed path).
        for freshness in [None, Some(false)] {
            assert_eq!(
                recycle_inflight_unsettled_verdict_with_evidence(
                    marked, refused_at, ttl, true, None, freshness
                ),
                RecycleInflightUnsettledVerdict::RefuseOwnerStillRecycling
            );
        }
        // Inside the TTL a superseded owner may be the one mid-`execve`: wait.
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_evidence(
                marked,
                marked + 5,
                ttl,
                true,
                None,
                Some(true)
            ),
            RecycleInflightUnsettledVerdict::KeepWaiting
        );
        // Owner gone (the replacement reaped it at 18:15:45): abandoned.
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_evidence(
                marked,
                refused_at + 25,
                ttl,
                false,
                None,
                Some(true)
            ),
            RecycleInflightUnsettledVerdict::ProceedAbandoned
        );
        // Successor registered ready after the start: readiness wins.
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_evidence(
                marked,
                refused_at + 140,
                ttl,
                true,
                Some(refused_at + 138),
                Some(false)
            ),
            RecycleInflightUnsettledVerdict::ProceedReadyAfterStart
        );
        // Unstamped mark stays fail-closed regardless of freshness.
        assert_eq!(
            recycle_inflight_unsettled_verdict_with_evidence(
                0,
                refused_at,
                ttl,
                true,
                None,
                Some(true)
            ),
            RecycleInflightUnsettledVerdict::FailClosed
        );
    }

    /// `#runfrontenderror`: the superseded-owner wait is bounded from the
    /// replacement REQUEST, never from the (hours-old) recycle mark, and its
    /// terminal state is an actionable refusal rather than another re-arm.
    #[test]
    fn superseded_owner_replacement_wait_is_bounded_from_the_request() {
        let wait = RECYCLE_SUPERSEDED_OWNER_REPLACEMENT_WAIT_SECS;
        let mut replacement = SupersededOwnerReplacement::new();
        let requested = 10_u128;
        assert_eq!(
            replacement.step(requested, wait),
            SupersededOwnerReplacementStep::RequestReplacement
        );
        for now in [
            requested,
            requested + 1,
            requested + u128::from(wait) * 1_000 - 1,
        ] {
            assert_eq!(
                replacement.step(now, wait),
                SupersededOwnerReplacementStep::KeepWaiting
            );
        }
        for now in [
            requested + u128::from(wait) * 1_000,
            requested + u128::from(wait) * 10_000,
        ] {
            assert_eq!(
                replacement.step(now, wait),
                SupersededOwnerReplacementStep::RefuseRestartStaleSupervisor
            );
        }
        // A zero budget still requests first, then refuses on the next step.
        let mut zero = SupersededOwnerReplacement::new();
        assert_eq!(
            zero.step(0, 0),
            SupersededOwnerReplacementStep::RequestReplacement
        );
        assert_eq!(
            zero.step(0, 0),
            SupersededOwnerReplacementStep::RefuseRestartStaleSupervisor
        );
    }

    /// `#implementlazilyowned`: the request is one Lazily retained intent: it is
    /// requested exactly once, Lazily owns its due time, and the bounded wait's
    /// end is a sticky Lazily rejection.
    #[test]
    fn superseded_owner_replacement_is_requested_once_and_its_refusal_is_sticky() {
        let mut replacement = SupersededOwnerReplacement::new();
        let steps = (0..8_u128)
            .map(|tick| replacement.step(tick * 10_000, 45))
            .collect::<Vec<_>>();
        assert_eq!(
            steps
                .iter()
                .filter(|step| **step == SupersededOwnerReplacementStep::RequestReplacement)
                .count(),
            1
        );
        assert_eq!(steps[0], SupersededOwnerReplacementStep::RequestReplacement);
        assert_eq!(steps[4], SupersededOwnerReplacementStep::KeepWaiting);
        assert_eq!(
            steps[5],
            SupersededOwnerReplacementStep::RefuseRestartStaleSupervisor
        );
        assert_eq!(
            steps[7],
            SupersededOwnerReplacementStep::RefuseRestartStaleSupervisor
        );
    }

    #[test]
    fn superseded_owner_refusal_names_the_process_and_an_actionable_unblocker() {
        let message = dispatch_only_recycle_superseded_owner_message(
            DispatchOnlyRecycleSupersededOwnerMessageFacts {
                harness_binary: "claude",
                pane: "%166",
                file_display: "tasks/frontend.md",
                reason: "auto_install_reexec",
                supervisor_pid: 1_989_646,
                waited_secs: RECYCLE_SUPERSEDED_OWNER_REPLACEMENT_WAIT_SECS,
                outcome_fields: "ui_outcome=blocked_with_exact_unblocker unblocker=restart_stale_supervisor",
            },
        );
        assert!(message.contains("pid 1989646"));
        assert!(message.contains("SUPERSEDED"));
        assert!(message.contains("unblocker=restart_stale_supervisor"));
        assert!(!message.contains("Retry once the supervisor settles"));
        assert_eq!(
            RECYCLE_SUPERSEDED_OWNER_UNBLOCKER,
            "restart_stale_supervisor"
        );
    }

    #[test]
    fn pass_through_settle_is_configurable_for_slow_hosts() {
        assert_eq!(
            pass_through_stranded_draft_settle_from_env_value(None),
            PASS_THROUGH_STRANDED_DRAFT_SETTLE
        );
        assert_eq!(
            pass_through_stranded_draft_settle_from_env_value(Some("600")),
            Duration::from_millis(600)
        );
        assert_eq!(
            pass_through_stranded_draft_settle_from_env_value(Some("0")),
            PASS_THROUGH_STRANDED_DRAFT_SETTLE
        );
    }

    #[test]
    fn stranded_draft_admission_timeout_never_authorizes_a_second_trigger() {
        use PreDispatchStrandedDraftAction as A;
        assert_eq!(
            stranded_draft_unobserved_admission_followup(A::ResubmitStrandedDraft),
            StrandedDraftUnobservedAdmission::RetryLater
        );
        for consumed in [A::DispatchFresh, A::DeferPaneBusy, A::ObserveUnavailable] {
            assert_eq!(
                stranded_draft_unobserved_admission_followup(consumed),
                StrandedDraftUnobservedAdmission::SubmittedUnproven,
                "{consumed:?}"
            );
        }
    }

    #[test]
    fn dispatch_request_key_round_trips_and_never_rekeys() {
        let payload = with_dispatch_request_key("harness=codex", "dr-1");
        assert_eq!(payload, "harness=codex dispatch_request_key=dr-1");
        assert_eq!(dispatch_request_key(&payload), Some("dr-1"));
        assert_eq!(with_dispatch_request_key(&payload, "dr-2"), payload);
        assert_eq!(
            with_dispatch_request_key("", "dr-3"),
            "dispatch_request_key=dr-3"
        );
        assert_eq!(dispatch_request_key("harness=codex"), None);
        assert_eq!(
            dispatch_request_admission(true),
            DispatchRequestAdmission::DuplicateOfApplied
        );
        assert_eq!(
            dispatch_request_admission(false),
            DispatchRequestAdmission::Fresh
        );
    }

    #[test]
    fn dispatch_diagnostic_field_trims_field_punctuation() {
        let payload = "stage=queue_paused harness=codex, result=blocked; empty= ;";

        assert_eq!(dispatch_diagnostic_field(payload, "harness"), Some("codex"));
        assert_eq!(
            dispatch_diagnostic_field(payload, "result"),
            Some("blocked")
        );
        assert_eq!(dispatch_diagnostic_field(payload, "empty"), None);
        assert_eq!(dispatch_diagnostic_field(payload, "missing"), None);
    }

    #[test]
    fn append_dispatch_proof_payload_joins_non_empty_parts() {
        assert_eq!(
            append_dispatch_proof_payload("stage=queue_paused", "proof=ready"),
            "stage=queue_paused proof=ready"
        );
        assert_eq!(
            append_dispatch_proof_payload("", "proof=ready"),
            "proof=ready"
        );
        assert_eq!(
            append_dispatch_proof_payload("stage=queue_paused", ""),
            "stage=queue_paused"
        );
    }

    #[test]
    fn dispatch_only_busy_wait_skips_when_queue_fallback_exists() {
        assert!(!dispatch_only_busy_should_wait_for_ready(
            true,
            DispatchActorState::Busy,
            true,
            false
        ));
        assert!(dispatch_only_busy_should_wait_for_ready(
            true,
            DispatchActorState::Busy,
            false,
            false
        ));
        assert!(!dispatch_only_busy_should_wait_for_ready(
            false,
            DispatchActorState::Busy,
            false,
            false
        ));
        assert!(!dispatch_only_busy_should_wait_for_ready(
            true,
            DispatchActorState::Ready,
            false,
            false
        ));
    }

    #[test]
    fn dispatch_only_busy_wait_skips_on_proven_active_turn() {
        assert!(!dispatch_only_busy_should_wait_for_ready(
            true,
            DispatchActorState::Busy,
            false,
            true
        ));
    }

    #[test]
    fn dispatch_only_active_turn_probe_covers_ready_and_busy_no_fallback() {
        assert!(dispatch_only_should_probe_active_turn_cue(
            true,
            DispatchActorState::Ready,
            false,
            false
        ));
        assert!(dispatch_only_should_probe_active_turn_cue(
            true,
            DispatchActorState::Ready,
            true,
            true
        ));
        assert!(dispatch_only_should_probe_active_turn_cue(
            true,
            DispatchActorState::Busy,
            false,
            false
        ));
        assert!(!dispatch_only_should_probe_active_turn_cue(
            true,
            DispatchActorState::Busy,
            true,
            false
        ));
        assert!(!dispatch_only_should_probe_active_turn_cue(
            true,
            DispatchActorState::Busy,
            false,
            true
        ));
        assert!(!dispatch_only_should_probe_active_turn_cue(
            false,
            DispatchActorState::Ready,
            false,
            false
        ));
        assert!(!dispatch_only_should_probe_active_turn_cue(
            true,
            DispatchActorState::Other,
            false,
            false
        ));
    }

    #[test]
    fn authoritative_runtime_guard_requires_healthy_supervisor_with_actor_state() {
        assert!(
            authoritative_actor_dispatch_guard_reason(AuthoritativeRuntimeFacts {
                health: DispatchRuntimeHealth::Healthy,
                actor_state_present: true,
            })
            .is_none()
        );
        assert!(
            authoritative_actor_dispatch_guard_reason(AuthoritativeRuntimeFacts {
                health: DispatchRuntimeHealth::NoSocket,
                actor_state_present: true,
            })
            .unwrap()
            .contains("no_socket")
        );
        assert!(
            authoritative_actor_dispatch_guard_reason(AuthoritativeRuntimeFacts {
                health: DispatchRuntimeHealth::Healthy,
                actor_state_present: false,
            })
            .unwrap()
            .contains("missing")
        );
    }

    #[test]
    fn dispatch_start_proof_fails_only_when_required_or_unproven() {
        assert_eq!(
            decide_dispatch_start_proof(RoutedDispatchStartProof::CommandAcceptedOnly, true),
            DispatchStartProofDecision::FailClosedAcceptedOnly
        );
        assert_eq!(
            decide_dispatch_start_proof(RoutedDispatchStartProof::CommandAcceptedOnly, false),
            DispatchStartProofDecision::Accepted
        );
        assert_eq!(
            decide_dispatch_start_proof(RoutedDispatchStartProof::DispatchStartUnproven, false),
            DispatchStartProofDecision::FailClosedAcceptedOnly
        );
        assert_eq!(
            decide_dispatch_start_proof(RoutedDispatchStartProof::HookPromptMatched, true),
            DispatchStartProofDecision::Accepted
        );
        assert_eq!(
            decide_dispatch_start_proof(RoutedDispatchStartProof::PaneStateChanged, true),
            DispatchStartProofDecision::Accepted
        );
        assert_eq!(
            classify_dispatch_start_proof(DispatchStartProofFacts {
                proof: RoutedDispatchStartProof::HookStateAdvanced,
                dispatch_start_proof_required: true,
            })
            .decision,
            DispatchStartProofDecision::Accepted
        );
        assert_eq!(
            RoutedDispatchStartProof::HookStateAdvanced.dispatch_stage_label(),
            "submitted"
        );
        assert_eq!(
            RoutedDispatchStartProof::HookStateAdvanced.proof_scope_label(),
            "dispatch_start"
        );
        assert_eq!(
            RoutedDispatchStartProof::HookStateAdvanced.startup_miss_label(),
            "submission"
        );
    }

    #[test]
    fn queued_behind_active_turn_is_accepted_even_when_proof_required() {
        // #kjw0 / #jbrunautobug: a trigger accepted into a busy pane is queued
        // behind the active turn — treat it as accepted (it will dispatch when
        // the turn finishes), NOT fail-closed, even when proof is required
        // (codex). This is what lets the route short-circuit the 21s proof-wait
        // hang instead of filing a false accepted_without_dispatch_start_proof.
        assert_eq!(
            decide_dispatch_start_proof(
                RoutedDispatchStartProof::AcceptedQueuedBehindActiveTurn,
                true
            ),
            DispatchStartProofDecision::Accepted
        );
        assert_eq!(
            decide_dispatch_start_proof(
                RoutedDispatchStartProof::AcceptedQueuedBehindActiveTurn,
                false
            ),
            DispatchStartProofDecision::Accepted
        );
        assert_eq!(
            classify_dispatch_start_proof(DispatchStartProofFacts {
                proof: RoutedDispatchStartProof::AcceptedQueuedBehindActiveTurn,
                dispatch_start_proof_required: true,
            })
            .decision,
            DispatchStartProofDecision::Accepted
        );
        assert!(
            RoutedDispatchStartProof::AcceptedQueuedBehindActiveTurn.is_queued_behind_active_turn()
        );
        assert!(!RoutedDispatchStartProof::DispatchStartUnproven.is_queued_behind_active_turn());
        assert_eq!(
            RoutedDispatchStartProof::AcceptedQueuedBehindActiveTurn.dispatch_stage_label(),
            "queued_behind_active_turn"
        );
        assert_eq!(
            RoutedDispatchStartProof::AcceptedQueuedBehindActiveTurn.proof_scope_label(),
            "accepted_only"
        );
        assert_eq!(
            RoutedDispatchStartProof::AcceptedQueuedBehindActiveTurn.startup_miss_label(),
            "queued-behind-active-turn"
        );
    }

    #[test]
    fn busy_dispatch_start_outcome_short_circuits_queued_when_busy_without_probe_proof() {
        // #kjw0 / #jbrunautobug: pane mid-turn, short probe finds no proof, so
        // queue behind the active turn instead of waiting on dispatch-start proof.
        assert_eq!(
            busy_dispatch_start_outcome(true, None),
            Some(RoutedDispatchStartProof::AcceptedQueuedBehindActiveTurn)
        );
    }

    #[test]
    fn busy_dispatch_start_outcome_prefers_real_probe_proof_over_queued() {
        // If the pane is busy because the routed prompt already started, keep
        // that proof instead of relabeling it as queued.
        assert_eq!(
            busy_dispatch_start_outcome(true, Some(RoutedDispatchStartProof::HookPromptMatched)),
            Some(RoutedDispatchStartProof::HookPromptMatched)
        );
    }

    #[test]
    fn busy_dispatch_start_outcome_defers_to_normal_wait_when_idle() {
        assert_eq!(busy_dispatch_start_outcome(false, None), None);
        assert_eq!(
            busy_dispatch_start_outcome(false, Some(RoutedDispatchStartProof::HookStateAdvanced)),
            None
        );
    }

    #[test]
    fn dispatch_only_start_proof_policy_accepts_enter_delivery_for_all_harnesses() {
        assert!(!dispatch_only_dispatch_start_proof_required("codex"));
        assert!(!dispatch_only_dispatch_start_proof_required("opencode"));
        assert!(!dispatch_only_dispatch_start_proof_required("claude"));
    }

    #[test]
    fn effective_actor_state_preserves_terminal_record_states() {
        assert_eq!(
            effective_authoritative_actor_state(
                ActorLifecycleState::Blocked,
                Some(ActorLifecycleState::Ready),
            ),
            ActorLifecycleState::Blocked
        );
        assert_eq!(
            effective_authoritative_actor_state(
                ActorLifecycleState::Closed,
                Some(ActorLifecycleState::Ready),
            ),
            ActorLifecycleState::Closed
        );
        assert_eq!(
            effective_authoritative_actor_state(
                ActorLifecycleState::Starting,
                Some(ActorLifecycleState::Ready),
            ),
            ActorLifecycleState::Ready
        );
        assert_eq!(
            effective_authoritative_actor_state(ActorLifecycleState::Busy, None),
            ActorLifecycleState::Busy
        );
    }

    fn startup_miss_facts() -> StartupMissRouteFacts {
        StartupMissRouteFacts {
            miss_timestamp: 10,
            registered_pane_is_live_owner: false,
            pane_alive: true,
            supervisor_health: DispatchRuntimeHealth::NoSocket,
            latest_start_matches_registered_pane: true,
            latest_session_open: true,
            latest_session_closed: false,
            latest_start_timestamp: Some(10),
            latest_open_run_timestamp: Some(10),
        }
    }

    #[test]
    fn startup_miss_requires_fresh_start_only_without_matching_live_owner() {
        assert!(startup_miss_requires_fresh_start(startup_miss_facts()));
        assert!(!startup_miss_requires_fresh_start(StartupMissRouteFacts {
            registered_pane_is_live_owner: true,
            ..startup_miss_facts()
        }));
        assert!(!startup_miss_requires_fresh_start(StartupMissRouteFacts {
            supervisor_health: DispatchRuntimeHealth::Healthy,
            ..startup_miss_facts()
        }));
        assert!(!startup_miss_requires_fresh_start(StartupMissRouteFacts {
            supervisor_health: DispatchRuntimeHealth::Restartable,
            ..startup_miss_facts()
        }));
    }

    #[test]
    fn startup_miss_live_owner_restart_requires_closed_unsuperseded_start() {
        assert!(startup_miss_should_restart_live_owner(
            StartupMissRouteFacts {
                registered_pane_is_live_owner: true,
                latest_session_open: false,
                latest_session_closed: true,
                ..startup_miss_facts()
            }
        ));
        assert!(!startup_miss_should_restart_live_owner(
            StartupMissRouteFacts {
                registered_pane_is_live_owner: true,
                latest_session_open: true,
                latest_session_closed: false,
                latest_open_run_timestamp: Some(11),
                ..startup_miss_facts()
            }
        ));
        assert!(startup_miss_superseded_by_later_open_start(
            StartupMissRouteFacts {
                latest_open_run_timestamp: Some(11),
                ..startup_miss_facts()
            }
        ));
        assert!(!startup_miss_superseded_by_later_open_start(
            StartupMissRouteFacts {
                latest_session_open: false,
                latest_session_closed: true,
                ..startup_miss_facts()
            }
        ));
    }

    #[test]
    fn startup_miss_fail_closed_only_for_alive_open_missing_runtime_sessions() {
        assert!(startup_miss_should_fail_closed(startup_miss_facts()));
        assert!(!startup_miss_should_fail_closed(StartupMissRouteFacts {
            registered_pane_is_live_owner: true,
            ..startup_miss_facts()
        }));
        assert!(!startup_miss_should_fail_closed(StartupMissRouteFacts {
            supervisor_health: DispatchRuntimeHealth::Healthy,
            ..startup_miss_facts()
        }));
        assert!(!startup_miss_should_fail_closed(StartupMissRouteFacts {
            latest_session_open: false,
            latest_session_closed: true,
            ..startup_miss_facts()
        }));
        assert!(!startup_miss_should_fail_closed(StartupMissRouteFacts {
            pane_alive: false,
            ..startup_miss_facts()
        }));
    }

    #[test]
    fn auto_start_dispatch_ready_classification_distinguishes_starting_from_dead_shell() {
        assert_eq!(
            classify_auto_start_dispatch_ready_block(AutoStartDispatchReadyFacts {
                pane_shows_dispatch_ready_prompt: true,
                bare_shell_command: Some("zsh".to_string()),
            }),
            None,
            "a visible dispatch-ready prompt wins over a shell-looking foreground command"
        );
        assert_eq!(
            classify_auto_start_dispatch_ready_block(AutoStartDispatchReadyFacts {
                pane_shows_dispatch_ready_prompt: false,
                bare_shell_command: Some("bash".to_string()),
            }),
            Some(AutoStartDispatchBlock::DeadShell("bash".to_string()))
        );
        assert_eq!(
            classify_auto_start_dispatch_ready_block(AutoStartDispatchReadyFacts {
                pane_shows_dispatch_ready_prompt: false,
                bare_shell_command: None,
            }),
            Some(AutoStartDispatchBlock::StartingPane)
        );
    }

    #[test]
    fn dead_harness_shell_dispatch_block_requires_shell_without_visible_prompt() {
        assert_eq!(
            classify_dead_harness_shell_dispatch_block(DeadHarnessShellDispatchFacts {
                pane_shows_harness_prompt: true,
                bare_shell_command: Some("zsh".to_string()),
            }),
            None,
            "a visible harness prompt wins over a shell-looking foreground command"
        );
        assert_eq!(
            classify_dead_harness_shell_dispatch_block(DeadHarnessShellDispatchFacts {
                pane_shows_harness_prompt: false,
                bare_shell_command: Some("bash".to_string()),
            }),
            Some("bash".to_string())
        );
        assert_eq!(
            classify_dead_harness_shell_dispatch_block(DeadHarnessShellDispatchFacts {
                pane_shows_harness_prompt: false,
                bare_shell_command: None,
            }),
            None
        );
    }

    #[test]
    fn dispatch_target_bind_allows_matches_and_stale_cross_file_rows() {
        assert_eq!(
            classify_dispatch_target_bind(DispatchTargetBindFacts {
                pane: "%1",
                pane_matches_file: true,
                registered_file_display: Some("/tmp/other.md"),
                requested_file_display: "/tmp/current.md",
                registered_is_live_owner: true,
            }),
            None,
            "an exact pane/file match is always allowed"
        );
        assert_eq!(
            classify_dispatch_target_bind(DispatchTargetBindFacts {
                pane: "%1",
                pane_matches_file: false,
                registered_file_display: Some("/tmp/other.md"),
                requested_file_display: "/tmp/current.md",
                registered_is_live_owner: false,
            }),
            None,
            "stale cross-file registry rows may be rebound"
        );
        assert_eq!(
            classify_dispatch_target_bind(DispatchTargetBindFacts {
                pane: "%1",
                pane_matches_file: false,
                registered_file_display: Some("/tmp/other.md"),
                requested_file_display: "/tmp/current.md",
                registered_is_live_owner: true,
            }),
            Some(
                "route dispatch target %1 is registered for /tmp/other.md, not /tmp/current.md; refusing cross-file dispatch"
                    .to_string()
            )
        );
    }

    #[test]
    fn dispatch_target_match_rejects_cross_file_and_unbound_dispatch() {
        assert_eq!(
            classify_dispatch_target_match(DispatchTargetMatchFacts {
                pane: "%1",
                pane_matches_file: true,
                registered_file_display: None,
                requested_file_display: "/tmp/current.md",
            }),
            None
        );
        assert_eq!(
            classify_dispatch_target_match(DispatchTargetMatchFacts {
                pane: "%1",
                pane_matches_file: false,
                registered_file_display: Some("/tmp/other.md"),
                requested_file_display: "/tmp/current.md",
            }),
            Some(
                "route dispatch target %1 is registered for /tmp/other.md, not /tmp/current.md; refusing cross-file dispatch"
                    .to_string()
            )
        );
        assert_eq!(
            classify_dispatch_target_match(DispatchTargetMatchFacts {
                pane: "%1",
                pane_matches_file: false,
                registered_file_display: None,
                requested_file_display: "/tmp/current.md",
            }),
            Some(
                "route dispatch target %1 is not registered for /tmp/current.md; refusing unbound dispatch"
                    .to_string()
            )
        );
    }

    #[test]
    fn fresh_dispatch_target_after_ready_wait_selects_effect_free_outcome() {
        assert_eq!(
            decide_fresh_dispatch_target_after_ready_wait(FreshDispatchTargetAfterReadyWaitFacts {
                requested_pane: "%1",
                dispatch_file_display: "current.md",
                requested_file_display: "/tmp/current.md",
                pane_matches_file: true,
                same_session_rebound_pane: Some("%2"),
                registered_file_display: Some("/tmp/current.md"),
            },),
            FreshDispatchTargetAfterReadyWaitDecision::KeepRequestedPane
        );

        assert_eq!(
            decide_fresh_dispatch_target_after_ready_wait(
                FreshDispatchTargetAfterReadyWaitFacts {
                    requested_pane: "%1",
                    dispatch_file_display: "current.md",
                    requested_file_display: "/tmp/current.md",
                    pane_matches_file: false,
                    same_session_rebound_pane: Some("%2"),
                    registered_file_display: Some("/tmp/other.md"),
                },
            ),
            FreshDispatchTargetAfterReadyWaitDecision::UseReboundPane {
                pane: "%2",
                log_line: "[route] fresh restart re-bound current.md away from pane %1 and onto authoritative pane %2 before retry"
                    .to_string(),
            }
        );

        assert_eq!(
            decide_fresh_dispatch_target_after_ready_wait(
                FreshDispatchTargetAfterReadyWaitFacts {
                    requested_pane: "%1",
                    dispatch_file_display: "current.md",
                    requested_file_display: "/tmp/current.md",
                    pane_matches_file: false,
                    same_session_rebound_pane: None,
                    registered_file_display: Some("/tmp/other.md"),
                },
            ),
            FreshDispatchTargetAfterReadyWaitDecision::RejectCrossFile {
                message: "route dispatch target %1 is registered for /tmp/other.md, not /tmp/current.md; refusing cross-file dispatch"
                    .to_string(),
            }
        );

        assert_eq!(
            decide_fresh_dispatch_target_after_ready_wait(FreshDispatchTargetAfterReadyWaitFacts {
                requested_pane: "%1",
                dispatch_file_display: "current.md",
                requested_file_display: "/tmp/current.md",
                pane_matches_file: false,
                same_session_rebound_pane: Some("%2"),
                registered_file_display: None,
            },),
            FreshDispatchTargetAfterReadyWaitDecision::RegisterRequestedPane,
            "without a cross-file row on the requested pane, orchestration keeps the fresh pane authoritative"
        );
    }

    #[test]
    fn fresh_start_admission_outcome_keeps_idle_no_op_and_reaps_genuine_miss() {
        assert_eq!(
            fresh_start_admission_outcome(true, false, false),
            FreshStartAdmissionOutcome::AdmissionProjected,
            "a projected document cycle is a normal fresh start regardless of pane prompt state"
        );
        assert_eq!(
            fresh_start_admission_outcome(false, true, false),
            FreshStartAdmissionOutcome::IdleNoOpKeep,
            "a no-cycle fresh start that returns to dispatch-ready with an empty composer is a legitimate idle no-op"
        );
        assert_eq!(
            fresh_start_admission_outcome(false, false, false),
            FreshStartAdmissionOutcome::GenuineMissReap,
            "a no-cycle fresh start without dispatch-ready proof is a genuine startup miss"
        );
    }

    #[test]
    fn fresh_start_admission_outcome_resubmits_stranded_unsubmitted_trigger() {
        // (#jbtsiftnosub2) The JB-created-fresh-pane drift: pane is back at a
        // dispatch-ready prompt but the injected trigger is still sitting
        // unsubmitted in the composer. This must NOT be kept as an idle no-op.
        assert_eq!(
            fresh_start_admission_outcome(false, true, true),
            FreshStartAdmissionOutcome::StrandedTriggerResubmit,
            "a dispatch-ready pane still showing the unsubmitted trigger is a stranded prompt, not a no-op"
        );
        // A projected cycle always wins even if the trigger echo lingers in
        // scrollback.
        assert_eq!(
            fresh_start_admission_outcome(true, true, true),
            FreshStartAdmissionOutcome::AdmissionProjected,
        );
        // No dispatch-ready prompt is still a genuine miss regardless of composer state.
        assert_eq!(
            fresh_start_admission_outcome(false, false, true),
            FreshStartAdmissionOutcome::GenuineMissReap,
        );
    }

    #[test]
    fn dispatch_start_proof_keeps_a_slow_fresh_turn_live() {
        assert!(RoutedDispatchStartProof::HookPromptMatched.confirms_dispatch_start());
        assert!(RoutedDispatchStartProof::HookStateAdvanced.confirms_dispatch_start());
        assert!(RoutedDispatchStartProof::PaneStateChanged.confirms_dispatch_start());
        assert!(!RoutedDispatchStartProof::CommandAcceptedOnly.confirms_dispatch_start());
        assert!(!RoutedDispatchStartProof::DispatchStartUnproven.confirms_dispatch_start());
        assert!(
            !RoutedDispatchStartProof::AcceptedQueuedBehindActiveTurn.confirms_dispatch_start()
        );
    }

    #[test]
    fn pane_composer_pending_trigger_matches_wrapped_and_ignores_absent() {
        let trigger = "/agent-doc tasks/recruit/sitscape.md";
        // Exact match in the composer.
        assert!(pane_composer_has_pending_trigger(
            "╭─────────╮\n│ > /agent-doc tasks/recruit/sitscape.md │\n╰─────────╯",
            trigger,
        ));
        // Column-wrapped trigger (newline mid-path) still matches after whitespace collapse.
        assert!(pane_composer_has_pending_trigger(
            "> /agent-doc tasks/recruit/\nsitscape.md",
            trigger,
        ));
        // Empty / cleared composer does not match.
        assert!(!pane_composer_has_pending_trigger(
            "╭─────────╮\n│ >  │\n╰─────────╯",
            trigger,
        ));
        // Empty trigger never matches (guards against a false stranded classification).
        assert!(!pane_composer_has_pending_trigger("anything at all", "   "));
    }

    #[test]
    fn routed_cycle_projection_required_only_for_prompt_bearing_closed_baselines() {
        assert!(!should_require_routed_admission_projection(
            RoutedAdmissionFacts {
                baseline_cycle_open: false,
                prompt_bearing_marker_present: false,
            }
        ));
        assert!(!should_require_routed_admission_projection(
            RoutedAdmissionFacts {
                baseline_cycle_open: true,
                prompt_bearing_marker_present: true,
            }
        ));
        assert!(should_require_routed_admission_projection(
            RoutedAdmissionFacts {
                baseline_cycle_open: false,
                prompt_bearing_marker_present: true,
            }
        ));
    }

    #[test]
    fn missing_cycle_projection_optimism_is_codex_live_child_only() {
        assert!(should_optimistically_accept_missing_admission_projection(
            MissingAdmissionProjectionFacts {
                harness_binary: "codex",
                live_child_for_file: true,
            }
        ));
        assert!(!should_optimistically_accept_missing_admission_projection(
            MissingAdmissionProjectionFacts {
                harness_binary: "codex",
                live_child_for_file: false,
            }
        ));
        assert!(!should_optimistically_accept_missing_admission_projection(
            MissingAdmissionProjectionFacts {
                harness_binary: "opencode",
                live_child_for_file: true,
            }
        ));
    }

    fn route_submit_facts(
        observation: RouteSubmitObservation,
    ) -> RouteSubmitObservationFacts<'static> {
        RouteSubmitObservationFacts {
            file_display: "/tmp/run-agent-doc.md",
            pane: "%7",
            harness_binary: "codex",
            phase: "direct_pane_acceptance",
            observation,
            trigger_visible: Some(true),
            elapsed_ms: 5123,
            capture_len: Some(2048),
            capture_hash: Some("abc123def456"),
            proof: None,
            editor_attempt_id: Some("attempt_1_2"),
        }
    }

    #[test]
    fn route_submit_observation_marks_prompt_not_submitted_without_prompt_text() {
        let facts = route_submit_facts(RouteSubmitObservation::TriggerStillVisible);

        let message = route_submit_observation_message(facts);
        assert!(message.contains("route_submit_observation"), "{message}");
        assert!(
            message.contains("result=trigger_still_visible"),
            "{message}"
        );
        assert!(message.contains("trigger_visible=true"), "{message}");
        assert!(message.contains("issue=prompt_not_submitted"), "{message}");
        assert!(message.contains("capture_hash=abc123def456"), "{message}");
        assert!(
            message.contains("editor_attempt_id=attempt_1_2"),
            "{message}"
        );
        assert!(!message.contains("agent-doc "), "{message}");

        let issue =
            route_submit_issue_message(facts).expect("prompt-not-submitted should be an issue");
        assert!(issue.contains("route_submit_issue"), "{issue}");
        assert!(issue.contains("issue=prompt_not_submitted"), "{issue}");
        assert!(issue.contains("result=trigger_still_visible"), "{issue}");
        assert!(issue.contains("editor_attempt_id=attempt_1_2"), "{issue}");
    }

    #[test]
    fn route_submit_observation_marks_dispatch_start_proof_without_issue() {
        let facts = RouteSubmitObservationFacts {
            phase: "dispatch_start_proof",
            observation: RouteSubmitObservation::DispatchStartProven,
            trigger_visible: None,
            elapsed_ms: 800,
            capture_len: None,
            capture_hash: None,
            proof: Some(RoutedDispatchStartProof::HookStateAdvanced),
            editor_attempt_id: None,
            ..route_submit_facts(RouteSubmitObservation::DispatchStartProven)
        };

        let message = route_submit_observation_message(facts);
        assert!(
            message.contains("result=dispatch_start_proven"),
            "{message}"
        );
        assert!(message.contains("proof=submitted"), "{message}");
        assert!(
            route_submit_issue_message(facts).is_none(),
            "dispatch-start proof should not emit an issue"
        );
    }

    #[test]
    fn route_submit_observation_marks_accepted_without_dispatch_proof_as_issue() {
        let facts = RouteSubmitObservationFacts {
            phase: "dispatch_start_proof",
            observation: RouteSubmitObservation::AcceptedWithoutDispatchProof,
            trigger_visible: None,
            elapsed_ms: 10_000,
            capture_len: None,
            capture_hash: None,
            proof: None,
            editor_attempt_id: None,
            ..route_submit_facts(RouteSubmitObservation::AcceptedWithoutDispatchProof)
        };

        let issue = route_submit_issue_message(facts)
            .expect("required dispatch-start proof absence should be an issue");
        assert!(
            issue.contains("issue=accepted_without_dispatch_start_proof"),
            "{issue}"
        );
        assert!(
            issue.contains("result=accepted_without_dispatch_start_proof"),
            "{issue}"
        );
    }

    #[test]
    fn routed_trigger_payload_rejection_accepts_bare_codex_reopen() {
        assert_eq!(
            routed_trigger_payload_rejection(RoutedTriggerPayloadFacts {
                harness_binary: "codex",
                trigger: "agent-doc test.md",
                payload: "agent-doc test.md",
            }),
            None
        );
    }

    #[test]
    fn routed_trigger_payload_rejection_rejects_multiline_codex_payload() {
        let rejection = routed_trigger_payload_rejection(RoutedTriggerPayloadFacts {
            harness_binary: "codex",
            trigger: "agent-doc test.md",
            payload: "agent-doc test.md\nfollow-up text",
        })
        .expect("Codex reroute payload must fail before injecting extra lines");
        assert!(
            rejection.contains("bare `agent-doc <FILE>` reopen")
                && rejection.contains("follow-up text"),
            "unexpected rejection: {rejection}"
        );
    }

    #[test]
    fn routed_trigger_payload_rejection_rejects_rewritten_codex_payload() {
        let rejection = routed_trigger_payload_rejection(RoutedTriggerPayloadFacts {
            harness_binary: "codex",
            trigger: "agent-doc test.md",
            payload: "/agent-doc test.md",
        })
        .expect("Codex reroute payload must stay the bare reopen");
        assert!(
            rejection.contains("refusing to inject \"/agent-doc test.md\""),
            "unexpected rejection: {rejection}"
        );
    }

    #[test]
    fn routed_trigger_payload_rejection_allows_non_codex_payload_shape() {
        assert_eq!(
            routed_trigger_payload_rejection(RoutedTriggerPayloadFacts {
                harness_binary: "claude",
                trigger: "agent-doc test.md",
                payload: "/agent-doc test.md\n",
            }),
            None
        );
    }

    #[test]
    fn dispatch_inject_log_line_records_attempt_and_transport() {
        let message = dispatch_inject_log_line(DispatchInjectLogFacts {
            file_display: "/tmp/plan.md",
            pane: "%42",
            harness_binary: "codex",
            transport: "direct_pane",
            attempt: 2,
        });
        assert_eq!(
            message,
            "dispatch_inject file=/tmp/plan.md pane=%42 harness=codex transport=direct_pane attempt=2"
        );
    }

    #[test]
    fn direct_pane_resubmit_proof_line_is_operator_greppable() {
        let accepted = direct_pane_resubmit_proof_line(DirectPaneResubmitProofFacts {
            file_display: "/tmp/plan.md",
            pane: "%42",
            harness_binary: "codex",
            submit_key: "Enter",
            status: DirectPaneSubmitStatus::Accepted,
            elapsed_ms: 120,
            attempt: 1,
            editor_attempt_id: None,
        });
        assert_eq!(
            accepted,
            "route_submit_resubmit file=/tmp/plan.md pane=%42 harness=codex action=submit_key key=Enter result=accepted elapsed_ms=120 attempt=1"
        );

        let still = direct_pane_resubmit_proof_line(DirectPaneResubmitProofFacts {
            file_display: "/tmp/plan.md",
            pane: "%42",
            harness_binary: "claude",
            submit_key: "Enter",
            status: DirectPaneSubmitStatus::TimedOut,
            elapsed_ms: 300,
            attempt: 3,
            editor_attempt_id: Some("attempt_1_2"),
        });
        assert_eq!(
            still,
            "route_submit_resubmit file=/tmp/plan.md pane=%42 harness=claude action=submit_key key=Enter result=still_visible elapsed_ms=300 attempt=3 editor_attempt_id=attempt_1_2"
        );
        assert_eq!(
            direct_pane_resubmit_result_label(DirectPaneSubmitStatus::Accepted),
            "accepted"
        );
        assert_eq!(
            direct_pane_resubmit_result_label(DirectPaneSubmitStatus::TimedOut),
            "still_visible"
        );
    }

    #[test]
    fn route_latency_status_marks_elapsed_at_budget_as_over_budget() {
        assert_eq!(route_latency_status(999, 1000), RouteLatencyStatus::Ok);
        assert_eq!(
            route_latency_status(1000, 1000),
            RouteLatencyStatus::OverBudget
        );
        assert_eq!(RouteLatencyStatus::Ok.label(), "ok");
        assert_eq!(RouteLatencyStatus::OverBudget.label(), "over_budget");
    }

    #[test]
    fn route_latency_message_includes_budget_status_and_editor_attempt() {
        let ok = route_latency_message(RouteLatencyFacts {
            phase: "dispatch_start_proof",
            elapsed_ms: 999,
            budget_ms: 1000,
            pane: "%1",
            harness_binary: "codex",
            outcome: "submitted",
            editor_attempt_id: None,
        });
        assert!(ok.contains("status=ok"), "{ok}");
        assert!(ok.contains("elapsed_ms=999"), "{ok}");

        let slow = route_latency_message(RouteLatencyFacts {
            phase: "dispatch_start_proof",
            elapsed_ms: 10_000,
            budget_ms: 10_000,
            pane: "%1",
            harness_binary: "codex",
            outcome: "unproven_but_accepted",
            editor_attempt_id: Some("attempt_1_2"),
        });
        assert!(slow.contains("status=over_budget"), "{slow}");
        assert!(slow.contains("outcome=unproven_but_accepted"), "{slow}");
        assert!(slow.contains("editor_attempt_id=attempt_1_2"), "{slow}");
    }

    #[test]
    fn route_startup_miss_diagnostic_names_retry_command() {
        let message = route_startup_miss_diagnostic_message(RouteStartupMissDiagnosticFacts {
            file_display: "tasks/agent-doc/agent-doc-bugs2.md",
            reason: "routed trigger accepted but no document cycle started for pending #smdq",
        });
        assert!(message.contains("[agent-doc] startup-miss:"), "{message}");
        assert!(
            message.contains("agent-doc start tasks/agent-doc/agent-doc-bugs2.md"),
            "{message}"
        );
    }

    #[test]
    fn route_busy_diagnostic_names_rerun_and_busy_harness() {
        let message = route_busy_diagnostic_message(RouteBusyDiagnosticFacts {
            file_display: "plan.md",
            harness_binary: "claude",
        });
        assert!(message.contains("live claude session is busy"), "{message}");
        assert!(message.contains("agent-doc route plan.md"), "{message}");
        assert!(message.contains("rerun `Run Agent Doc`"), "{message}");
    }

    #[test]
    fn route_busy_queued_diagnostic_names_turn_in_progress_and_no_rerun() {
        let message = route_busy_queued_diagnostic_message(RouteBusyQueuedDiagnosticFacts {
            file_display: "plan.md",
            harness_binary: "claude",
            user_outcome_fields: "ui_outcome=queued_behind_owner",
        });
        assert!(message.contains("turn in progress"), "{message}");
        assert!(message.contains("queued"), "{message}");
        assert!(message.contains("plan.md"), "{message}");
        assert!(message.contains("claude"), "{message}");
        assert!(
            message.contains("ui_outcome=queued_behind_owner"),
            "{message}"
        );
        assert!(message.contains("No need to rerun"), "{message}");
        assert!(!message.contains("rerun `Run Agent Doc`"), "{message}");
    }

    #[test]
    fn failclosed_wait_context_distinguishes_busy_turn_from_cold_startup() {
        assert_eq!(
            failclosed_wait_context("claude", None, 12),
            "waited 12s for claude startup"
        );
        assert_eq!(
            failclosed_wait_context("claude", Some("active claude turn"), 12),
            "the pane is busy on an active claude turn (active claude turn), not cold-starting"
        );
    }

    #[test]
    fn busy_existing_pane_error_formats_plain_route_facts() {
        let refused = format_busy_existing_pane_error(
            "plan.md",
            "%42",
            "codex",
            "dispatch_only",
            Some("still shows active turn"),
            false,
        );
        assert!(
            refused.contains("registered pane %42 for plan.md is not showing an idle codex prompt (still shows active turn)"),
            "{refused}"
        );
        assert!(
            refused.contains("busy session (dispatch_only)"),
            "{refused}"
        );

        let after_fix =
            format_busy_existing_pane_error("plan.md", "%42", "codex", "existing_pane", None, true);
        assert!(
            after_fix.contains("after automatically applying `agent-doc fix plan.md` once"),
            "{after_fix}"
        );
        assert!(
            after_fix.contains("busy session (existing_pane)"),
            "{after_fix}"
        );
    }

    #[test]
    fn duplicate_pane_policy_error_includes_manual_tmux_commands() {
        let rendered = duplicate_pane_policy_error_message(DuplicatePanePolicyErrorFacts {
            session_name: "test",
            file_path: "tasks/agent-doc/agent-doc-bugs2.md",
            anchor_pane: Some("%42"),
            cause: "split-window failed alongside pane %42 (too small)",
        });
        assert!(rendered.contains("tmux list-panes -t test:agent-doc"));
        assert!(rendered.contains("tmux kill-pane -t %42"));
        assert!(rendered.contains("agent-doc tasks/agent-doc/agent-doc-bugs2.md"));
        assert!(rendered.contains("split-window failed alongside pane %42"));
    }

    #[test]
    fn route_dispatch_bug_report_item_includes_required_evidence() {
        let item = route_dispatch_bug_report_item(RouteDispatchBugReportItemFacts {
            document_display: "/tmp/run-agent-doc.md",
            document_id: "run-agent-doc",
            pane: "%7",
            phase: "dispatch_start_proof",
            issue: "accepted_without_dispatch_start_proof",
            result: "accepted_without_dispatch_start_proof",
            elapsed_ms: 10_000,
            actor_generation: Some(1),
            editor_attempt_id: Some("attempt_1"),
            dispatch_proof_state: None,
            diagnostic_path: Some("/tmp/.agent-doc/logs/route-submit/snapshot.txt"),
            ops_log_path: Some("/tmp/.agent-doc/logs/ops.log"),
        })
        .unwrap();

        assert!(item.contains("#jbrunautobug"), "{item}");
        assert!(item.contains("#agent-doc-bug"), "{item}");
        assert!(
            item.contains("failure_class=accepted_without_dispatch_start_proof"),
            "{item}"
        );
        assert!(item.contains("stage=dispatch_start_proof"), "{item}");
        assert!(item.contains("pane=%7"), "{item}");
        assert!(item.contains("actor_generation=1"), "{item}");
        assert!(item.contains("dispatch_proof_state=none"), "{item}");
        assert!(item.contains("diagnostic_path="), "{item}");
        assert!(item.contains("ops_log_path="), "{item}");
        assert!(
            item.contains(
                "ops_log_marker=route_submit_issue(issue=accepted_without_dispatch_start_proof"
            ),
            "{item}"
        );
        assert!(
            item.contains("[symptom-key invariant=run_agent_doc_route_dispatch_failure"),
            "{item}"
        );
    }

    #[test]
    fn dispatch_only_proof_policy_accepts_enter_delivery_for_all_harnesses() {
        assert!(dispatch_only_should_print_unproven_progress());
    }

    #[test]
    fn dispatch_only_sent_messages_preserve_proof_scope() {
        let facts = DispatchOnlyProofOutcomeFacts {
            file_display: "/tmp/doc.md",
            pane: "%7",
            harness_binary: "codex",
            delivery: DispatchOnlyReopenDelivery::DirectPaneSubmit,
            dispatch_start: RoutedDispatchStartProof::CommandAcceptedOnly,
            timeout_secs: 10,
        };

        let log = dispatch_only_sent_log_message(facts);
        assert!(log.contains("submit_mode=tmux_text_enter"));
        assert!(log.contains("proof=accepted"));
        assert!(log.contains("proof_scope=accepted_only"));

        let console = dispatch_only_sent_console_message(facts);
        assert!(console.contains("accepted proof"));
        assert!(console.contains("accepted-only"));

        let unproven = accepted_only_dispatch_start_log_message(facts);
        assert!(unproven.contains("route_dispatch_only_submit_unproven"));
        assert!(unproven.contains("proof_scope=accepted_only"));

        let refusal = accepted_only_dispatch_start_refusal_message(facts);
        assert!(refusal.contains("tmux_text_enter"));
        assert!(refusal.contains("only pane-input acceptance proof was available"));
        assert!(refusal.contains("treating this as not dispatched"));
    }

    #[test]
    fn starting_pane_unblocker_distinguishes_operator_draft_from_boot_wait() {
        assert_eq!(
            StartingPaneBlocker::from_composer_draft(None),
            StartingPaneBlocker::Booting
        );
        assert_eq!(
            StartingPaneBlocker::Booting.unblocker(),
            "wait_for_dispatch_ready_prompt"
        );
        // Waiting cannot clear a draft the operator parked in the composer, so
        // the refusal must name the action that actually unblocks the reroute.
        assert_eq!(
            StartingPaneBlocker::from_composer_draft(Some("❯ keep the uv.lock")),
            StartingPaneBlocker::OperatorDraft
        );
        assert_eq!(
            StartingPaneBlocker::OperatorDraft.unblocker(),
            "submit_or_clear_pane_draft"
        );
    }

    #[test]
    fn starting_pane_draft_message_reports_the_draft_and_its_unblocker() {
        let outcome_fields =
            "ui_outcome=blocked_with_exact_unblocker unblocker=submit_or_clear_pane_draft";
        let drafted =
            dispatch_only_starting_pane_draft_message(DispatchOnlyStartingPaneDraftMessageFacts {
                harness_binary: "claude",
                pane: "%38",
                file_display: "tasks/recruit/acadian-take-home.md",
                draft_preview: "❯ keep the uv.lock",
                outcome_fields,
            });
        assert!(drafted.contains("composer holds unsent operator input"));
        assert!(drafted.contains("keep the uv.lock"));
        assert!(drafted.contains("submit or clear that draft"));
        assert!(drafted.contains("unblocker=submit_or_clear_pane_draft"));
        // The misleading boot-wait wording must not survive on this path.
        assert!(!drafted.contains("still booting"));
        assert!(!drafted.contains("unblocker=wait_for_dispatch_ready_prompt"));
    }

    #[test]
    fn agent_addressed_refusal_names_the_misdelivery_and_exact_unblocker() {
        let outcome_fields = agent_doc_flow::outcome::blocked_with_exact_unblocker_fields(
            StartingPaneBlocker::AgentAddressed.unblocker(),
        );
        let refused =
            agent_addressed_composer_refusal_message(AgentAddressedComposerRefusalFacts {
                harness_binary: "claude",
                pane: "%38",
                file_display: "tasks/sample.md",
                target: "@general-purpose",
                outcome_fields: &outcome_fields,
            });

        assert!(refused.contains("empty composer is addressed to subagent @general-purpose"));
        assert!(refused.contains("deliver the session trigger to that subagent"));
        assert!(refused.contains("Clear the @general-purpose addressing"));
        assert!(refused.contains("unblocker=clear_pane_agent_addressing"));
        assert!(!refused.contains("unsent operator input"));
        assert!(!refused.contains("submit_or_clear_pane_draft"));
    }

    #[test]
    fn dispatch_only_refusal_messages_preserve_unblocker_and_recycle_reason() {
        let outcome_fields =
            "ui_outcome=blocked_with_exact_unblocker unblocker=wait_for_dispatch_ready_prompt";
        let not_ready = dispatch_only_starting_pane_not_ready_message(
            DispatchOnlyStartingPaneNotReadyMessageFacts {
                harness_binary: "codex",
                pane: "%42",
                file_display: "tasks/professional/sampleportal.md",
                detail: "active codex turn",
                outcome_fields,
            },
        );
        assert!(not_ready.contains("dispatch-only codex reopen refused"));
        assert!(not_ready.contains("tasks/professional/sampleportal.md"));
        assert!(not_ready.contains("latest run is still booting"));
        assert!(not_ready.contains("never reached a dispatch-ready prompt"));
        assert!(not_ready.contains("(active codex turn)"));
        assert!(not_ready.contains("ui_outcome=blocked_with_exact_unblocker"));
        assert!(not_ready.contains("unblocker=wait_for_dispatch_ready_prompt"));

        let recycle = dispatch_only_recycle_inflight_message(
            DispatchOnlyRecycleInflightMessageFacts {
                harness_binary: "codex",
                pane: "%42",
                file_display: "tasks/professional/sampleportal.md",
                reason: "auto_install_reexec",
                outcome_fields: "ui_outcome=blocked_with_exact_unblocker unblocker=wait_for_supervisor_recycle_settle",
            },
        );
        assert!(recycle.contains("reason=auto_install_reexec"));
        assert!(recycle.contains("mid-recycle"));
        assert!(recycle.contains("unblocker=wait_for_supervisor_recycle_settle"));
    }

    /// `#recycleinflightwedge`, from the live `dev.md` shape: four documents went
    /// `InFlight reason=auto_install_reexec` at 18:50:52, three settled within
    /// seven seconds, one never did — and the route still refused at 19:09:39.
    /// The refusal names an unblocker (wait for the settle) that cannot happen,
    /// because the settle event is the one that was lost.
    #[test]
    fn an_inflight_recycle_past_the_settle_ttl_is_abandoned_not_pending() {
        let marked = 1_757_616_652; // 18:50:52Z, the observed InFlight stamp.
        let ttl = RECYCLE_INFLIGHT_SETTLE_TTL_SECS;

        // A real reexec settles in seconds; it must still fail closed.
        assert!(!recycle_inflight_is_abandoned(marked, marked + 7, ttl));
        assert!(!recycle_inflight_is_abandoned(marked, marked, ttl));
        assert!(
            !recycle_inflight_is_abandoned(marked, marked + ttl, ttl),
            "the TTL boundary itself is still pending"
        );

        // The observed wedge: the dispatch came 19 minutes later.
        assert!(recycle_inflight_is_abandoned(marked, marked + 19 * 60, ttl));
        assert!(recycle_inflight_is_abandoned(marked, marked + ttl + 1, ttl));

        // An unstamped projection is unknown, not stale.
        assert!(!recycle_inflight_is_abandoned(0, marked + 19 * 60, ttl));

        // A clock that ran backwards must not read as abandoned either.
        assert!(!recycle_inflight_is_abandoned(marked, marked - 500, ttl));
    }

    /// `#recyclesettlewaitshort`: the live `infra.md` refusal, as a table.
    ///
    /// `#fixruninfra`: the observed rows were `started-13438` then
    /// `settled-13437`. The stale settle must re-mint at the outstanding epoch,
    /// exactly once per newer epoch, and the loop must stay bounded.
    #[test]
    fn supervisor_recycle_settle_follow_up_remints_only_against_a_newer_epoch() {
        use SupervisorRecycleSettleFollowUp::*;
        // The live incident: minted 13437, projection still InFlight at 13438.
        assert_eq!(
            supervisor_recycle_settle_follow_up(13437, false, 13438, 1, 3),
            RemintAtNewerEpoch
        );
        // The covering re-mint lands.
        assert_eq!(
            supervisor_recycle_settle_follow_up(13438, true, 13438, 2, 3),
            Done
        );
        // Settled on the first mint: nothing to do.
        assert_eq!(supervisor_recycle_settle_follow_up(7, true, 7, 1, 3), Done);
        // Unsettled at the minted epoch is not a lagging read; re-minting the
        // same event id would only dedupe again.
        assert_eq!(supervisor_recycle_settle_follow_up(7, false, 7, 1, 3), Done);
        // Bounded: a recycle that keeps advancing cannot spin the handler.
        assert_eq!(
            supervisor_recycle_settle_follow_up(9, false, 10, 3, 3),
            GiveUp
        );
    }

    /// The shipped gate read ONE 10s RPC timeout as a verdict, so every elapsed
    /// value strictly between the wait and the TTL refused. The verdict is what
    /// closes that window: inside the TTL it keeps waiting, outside it proceeds,
    /// and only an unstamped mark refuses.
    #[test]
    fn recycle_inflight_unsettled_verdict_never_refuses_a_stamped_pending_recycle() {
        let marked = 1_790_000_000u64;
        let ttl = RECYCLE_INFLIGHT_SETTLE_TTL_SECS;

        // The observed live gap: the 10s wait gave up at 17:00:58 and the recycle
        // settled at 17:01:47 — 59s in, which the shipped code refused.
        for elapsed in [0, 7, 10, 11, 49, 59, ttl - 1, ttl] {
            assert_eq!(
                recycle_inflight_unsettled_verdict(marked, marked + elapsed, ttl),
                RecycleInflightUnsettledVerdict::KeepWaiting,
                "a stamped recycle {elapsed}s in is pending, not refusable"
            );
        }

        // Past the TTL the settle transition is lost, not pending.
        for elapsed in [ttl + 1, 19 * 60] {
            assert_eq!(
                recycle_inflight_unsettled_verdict(marked, marked + elapsed, ttl),
                RecycleInflightUnsettledVerdict::ProceedAbandoned,
            );
        }

        // Unstamped stays fail-closed: an unbounded wait on an unknown mark
        // cannot terminate, so there is nothing to keep waiting for.
        assert_eq!(
            recycle_inflight_unsettled_verdict(0, marked + 19 * 60, ttl),
            RecycleInflightUnsettledVerdict::FailClosed,
        );

        // A clock that ran backwards is pending, never abandoned.
        assert_eq!(
            recycle_inflight_unsettled_verdict(marked, marked - 500, ttl),
            RecycleInflightUnsettledVerdict::KeepWaiting,
        );
    }

    /// The coherence obligation itself: no elapsed value may be classified
    /// `FailClosed` merely because it outran the settle-wait RPC. Stated over the
    /// whole window rather than sampled, so a future constant change cannot
    /// silently reopen the gap.
    #[test]
    fn recycle_settle_unreachable_backoff_doubles_and_caps() {
        use std::time::Duration;
        assert_eq!(
            recycle_settle_unreachable_backoff(0),
            Duration::from_millis(250)
        );
        assert_eq!(
            recycle_settle_unreachable_backoff(1),
            Duration::from_millis(250)
        );
        assert_eq!(
            recycle_settle_unreachable_backoff(2),
            Duration::from_millis(500)
        );
        assert_eq!(
            recycle_settle_unreachable_backoff(3),
            Duration::from_millis(1_000)
        );
        assert_eq!(
            recycle_settle_unreachable_backoff(6),
            Duration::from_millis(5_000)
        );
        assert_eq!(
            recycle_settle_unreachable_backoff(u32::MAX),
            Duration::from_millis(5_000)
        );
    }

    #[test]
    fn recycle_inflight_unsettled_verdict_has_no_refusal_window_below_the_ttl() {
        let marked = 1_000_000u64;
        let ttl = 120u64;
        for elapsed in 0..=(ttl * 2) {
            let verdict = recycle_inflight_unsettled_verdict(marked, marked + elapsed, ttl);
            assert_ne!(
                verdict,
                RecycleInflightUnsettledVerdict::FailClosed,
                "a stamped recycle must never refuse, at {elapsed}s"
            );
            let expected = if elapsed > ttl {
                RecycleInflightUnsettledVerdict::ProceedAbandoned
            } else {
                RecycleInflightUnsettledVerdict::KeepWaiting
            };
            assert_eq!(verdict, expected, "at {elapsed}s");
        }
    }

    #[test]
    fn dispatch_only_blocker_recovery_hint_names_codex_hook_review_action() {
        let artifact = dispatch_only_blocker_recovery_hint(DispatchOnlyBlockerRecoveryHintFacts {
            harness_binary: "claude",
            reason: "claude artifact picker open",
            file_display: "tasks/recruit/haiven.md",
        });
        assert!(artifact.contains("press `Esc` once"), "{artifact}");
        assert!(artifact.contains("resume automatically"), "{artifact}");

        let hint = dispatch_only_blocker_recovery_hint(DispatchOnlyBlockerRecoveryHintFacts {
            harness_binary: "codex",
            reason: "codex hook review prompt",
            file_display: "tasks/agent-doc/agent-doc-bugs2.md",
        });

        assert!(
            hint.contains("open `/hooks`"),
            "hook-review blockers should tell the operator where to approve hooks: {hint}"
        );
        assert!(
            hint.contains("approve or disable the pending hook change"),
            "hook-review blockers should describe the approval gate: {hint}"
        );
        assert!(
            hint.contains("agent-doc route --dispatch-only tasks/agent-doc/agent-doc-bugs2.md"),
            "hook-review blockers should include a reroute recovery command: {hint}"
        );

        let update = dispatch_only_blocker_recovery_hint(DispatchOnlyBlockerRecoveryHintFacts {
            harness_binary: "codex",
            reason: "codex update-available dialog",
            file_display: "tasks/devops.md",
        });
        assert!(update.contains("`Update now` or `Skip`"), "{update}");
        assert!(update.contains("never answers it"), "{update}");

        let generic = dispatch_only_blocker_recovery_hint(DispatchOnlyBlockerRecoveryHintFacts {
            harness_binary: "codex",
            reason: "queued draft in composer",
            file_display: "tasks/agent-doc/agent-doc-bugs2.md",
        });
        assert_eq!(generic, "restore an idle prompt and retry");
    }

    /// `#grokreopen`: the live repro. The operator's Run Agent Doc click landed
    /// one second after the supervisor's post-restart auto-trigger typed
    /// `agent-doc <file>` into the Grok pane, so the final capture saw Grok's
    /// active turn. That turn is the run the operator asked for: coalesce it,
    /// never tell the operator to "restore an idle prompt".
    #[test]
    fn grok_active_turn_started_by_the_supervisor_trigger_is_already_running() {
        let incident = DispatchOnlyActiveTurnActorFacts {
            requested_pane: "%24",
            actor_pane: "%24",
            actor_busy: true,
            transition_reason: AUTO_TRIGGER_INJECT_TRANSITION_REASON,
            transition_timestamp_secs: 1_793_163_294,
        };
        let decision = decide_dispatch_only_active_turn_refusal(
            "grok",
            "active Grok Build turn",
            false,
            || classify_dispatch_only_active_turn_provenance(Some(incident)),
        );
        assert_eq!(
            decision,
            DispatchOnlyActiveTurnRefusalDecision::AlreadyRunning {
                started_at_secs: 1_793_163_294
            }
        );

        // A route that carries its own prompt text must not be swallowed by
        // the running turn: it refuses instead, naming the turn's start.
        assert_eq!(
            decide_dispatch_only_active_turn_refusal(
                "grok",
                "active Grok Build turn",
                true,
                || classify_dispatch_only_active_turn_provenance(Some(incident)),
            ),
            DispatchOnlyActiveTurnRefusalDecision::RefuseRunningTurn {
                busy_since_secs: Some(1_793_163_294)
            }
        );

        let message =
            dispatch_only_already_running_message(DispatchOnlyAlreadyRunningMessageFacts {
                harness_binary: "grok",
                pane: "%24",
                file_display: "tasks/sampleapp/dev.md",
                started_at_secs: 1_793_163_294,
                outcome_fields: "ui_outcome=queued_behind_owner",
            });
        assert!(message.contains("is already running"), "{message}");
        assert!(message.contains("2026-10-28T04:54:54Z"), "{message}");
        assert!(
            message.contains("already_running=document_trigger"),
            "{message}"
        );
        assert!(!message.contains("restore an idle prompt"), "{message}");
    }

    /// `#grokreopen`: only the actor record can attribute a turn. Another
    /// pane, an idle record, or a turn the supervisor did not start by typing
    /// this document's trigger is a genuinely busy pane.
    #[test]
    fn active_turn_without_trigger_provenance_is_a_plain_busy_refusal() {
        let facts = |actor_pane, actor_busy, transition_reason| DispatchOnlyActiveTurnActorFacts {
            requested_pane: "%24",
            actor_pane,
            actor_busy,
            transition_reason,
            transition_timestamp_secs: 1_793_163_294,
        };
        for (case, provenance) in [
            ("no actor record", None),
            (
                "actor on another pane",
                Some(facts("%7", true, AUTO_TRIGGER_INJECT_TRANSITION_REASON)),
            ),
            (
                "actor not busy",
                Some(facts("%24", false, AUTO_TRIGGER_INJECT_TRANSITION_REASON)),
            ),
            (
                "restart spawn",
                Some(facts("%24", true, "restart_continue_spawn")),
            ),
            (
                "operator-started turn",
                Some(facts("%24", true, "turn_started")),
            ),
        ] {
            let decision = decide_dispatch_only_active_turn_refusal(
                "grok",
                "active Grok Build turn",
                false,
                || classify_dispatch_only_active_turn_provenance(provenance),
            );
            assert!(
                matches!(
                    decision,
                    DispatchOnlyActiveTurnRefusalDecision::RefuseRunningTurn { .. }
                ),
                "{case}: {decision:?}"
            );
        }
        assert_eq!(
            classify_dispatch_only_active_turn_provenance(Some(facts("%24", true, "turn_started"))),
            DispatchOnlyActiveTurnProvenance::OtherActiveTurn {
                busy_since_secs: Some(1_793_163_294)
            }
        );
        assert_eq!(
            classify_dispatch_only_active_turn_provenance(Some(facts("%7", true, "turn_started"))),
            DispatchOnlyActiveTurnProvenance::OtherActiveTurn {
                busy_since_secs: None
            }
        );

        let refusal =
            dispatch_only_active_turn_refusal_message(DispatchOnlyActiveTurnRefusalMessageFacts {
                harness_binary: "grok",
                pane: "%24",
                file_display: "tasks/sampleapp/dev.md",
                reason: "active Grok Build turn",
                busy_since_secs: Some(1_793_163_294),
            });
        assert!(refusal.contains("is running an active turn"), "{refusal}");
        assert!(
            refusal.contains("busy since 2026-10-28T04:54:54Z"),
            "{refusal}"
        );
        assert!(refusal.contains("wait for the turn to finish"), "{refusal}");
        assert!(refusal.contains("`Ctrl+C`"), "{refusal}");
        assert!(!refusal.contains("restore an idle prompt"), "{refusal}");
    }

    /// `#grokreopen`: blockers the operator must clear by hand keep their
    /// specific refusal; the actor is never consulted for them.
    #[test]
    fn non_turn_blockers_never_consult_turn_provenance() {
        for (harness, reason) in [
            ("codex", "codex hook review prompt"),
            ("codex", "queued draft in composer"),
            ("grok", "active permission prompt"),
            ("claude", "claude artifact picker open"),
        ] {
            assert!(!dispatch_only_blocker_is_active_turn(harness, reason));
            assert_eq!(
                decide_dispatch_only_active_turn_refusal(harness, reason, false, || {
                    panic!("{harness}/{reason} must not read the actor record")
                }),
                DispatchOnlyActiveTurnRefusalDecision::NotActiveTurn
            );
        }
        for (harness, reason) in [
            ("grok", "active Grok Build turn"),
            ("codex", "active codex turn"),
            ("opencode", "opencode active turn"),
            ("claude", "active claude turn"),
        ] {
            assert!(
                dispatch_only_blocker_is_active_turn(harness, reason),
                "{harness}"
            );
        }
    }

    #[test]
    fn dispatch_only_direct_submit_mode_is_harness_specific() {
        assert_eq!(
            DispatchOnlyReopenDelivery::DirectPaneSubmit.submit_mode_for_harness("codex"),
            "tmux_text_enter"
        );
        assert_eq!(
            DispatchOnlyReopenDelivery::DirectPaneSubmit.submit_mode_for_harness("opencode"),
            "tmux_text_enter"
        );
        assert_eq!(
            DispatchOnlyReopenDelivery::DirectPaneSubmit.submit_mode_for_harness("claude"),
            "tmux_text_enter"
        );
        assert_eq!(
            DispatchOnlyReopenDelivery::SupervisorIpcOnce.submit_mode_for_harness("codex"),
            "supervisor_normalized_submit"
        );
    }

    #[test]
    fn interactive_substate_gets_dedicated_guard_reason() {
        for reason in [
            "interactive shell reverse-i-search",
            "interactive shell history search",
            "  interactive shell reverse-i-search",
        ] {
            assert!(is_interactive_shell_substate_reason(reason), "{reason}");
            assert_eq!(
                dispatch_only_blocked_guard_reason(reason),
                RoutedReopenGuardReason::BlockedInInteractiveSubstate,
            );
            assert_eq!(
                dispatch_only_blocked_guard_reason(reason).as_str(),
                "blocked_in_interactive_substate",
            );
        }
        for reason in [
            "active codex turn",
            "queued draft in composer",
            "active claude turn",
        ] {
            assert!(!is_interactive_shell_substate_reason(reason), "{reason}");
            assert_eq!(
                dispatch_only_blocked_guard_reason(reason),
                RoutedReopenGuardReason::DispatchOnlyBusyActorNotReady,
            );
        }
    }

    #[test]
    fn routed_reopen_guard_events_use_route_flow_stages() {
        let prompt_event =
            prompt_ready_barrier_failed_event(RoutedReopenGuardReason::StartingActorNotReady);
        assert_eq!(prompt_event.flow, FlowName::RoutedReopen);
        assert_eq!(prompt_event.stage, FlowStage::PromptReadyBarrier);
        assert_eq!(prompt_event.outcome, FlowOutcome::FailedClosed);
        assert_eq!(
            prompt_event.reason.as_deref(),
            Some("starting_actor_not_ready")
        );

        let proof_event =
            dispatch_proof_failed_event(RoutedReopenGuardReason::AcceptedOnlyDispatchStartProof);
        assert_eq!(proof_event.flow, FlowName::RoutedReopen);
        assert_eq!(proof_event.stage, FlowStage::DispatchProof);
        assert_eq!(proof_event.outcome, FlowOutcome::FailedClosed);
        assert_eq!(
            proof_event.reason.as_deref(),
            Some("accepted_only_dispatch_start_proof")
        );
    }

    #[test]
    fn routed_reopen_decision_separates_start_wait_and_queue_paths() {
        let starting = decide_authoritative_reopen(RoutedReopenFacts {
            actor_state: ActorDispatchState::Starting,
            prompt_ready: false,
            has_prompt_bearing_work: true,
            mode: ReopenMode::DispatchOnly,
            degraded_authority: false,
            dispatch_eligible: true,
        });
        assert_eq!(starting.decision, RouteDecision::WaitForReady);
        assert_eq!(starting.reason, "starting_requires_prompt_ready_barrier");

        assert_eq!(
            decide_authoritative_reopen(RoutedReopenFacts {
                actor_state: ActorDispatchState::Busy,
                prompt_ready: false,
                has_prompt_bearing_work: true,
                mode: ReopenMode::DispatchOnly,
                degraded_authority: false,
                dispatch_eligible: true,
            })
            .decision,
            RouteDecision::FailClosed
        );
        assert_eq!(
            decide_authoritative_reopen(RoutedReopenFacts {
                actor_state: ActorDispatchState::Busy,
                prompt_ready: false,
                has_prompt_bearing_work: true,
                mode: ReopenMode::Managed,
                degraded_authority: false,
                dispatch_eligible: true,
            })
            .decision,
            RouteDecision::ReuseReady
        );
    }

    #[test]
    fn busy_projection_repaired_only_with_proven_ready_prompt() {
        assert!(busy_projection_repaired_by_ready_prompt(
            ActorDispatchState::Busy,
            true
        ));
        assert!(!busy_projection_repaired_by_ready_prompt(
            ActorDispatchState::Busy,
            false
        ));
        for state in [
            ActorDispatchState::Ready,
            ActorDispatchState::Starting,
            ActorDispatchState::WaitingInput,
            ActorDispatchState::Blocked,
            ActorDispatchState::Closed,
            ActorDispatchState::Missing,
        ] {
            assert!(!busy_projection_repaired_by_ready_prompt(state, true));
        }
    }

    #[test]
    fn authoritative_actor_dispatch_action_classifies_delivery_boundary() {
        assert_eq!(
            classify_authoritative_actor_dispatch_action(AuthoritativeActorDispatchActionFacts {
                mode: ReopenMode::DispatchOnly,
                actor_state: ActorDispatchState::Ready,
                has_prompt_bearing_work: true,
                reopen_decision: RouteDecision::ReuseReady,
                intent: AuthoritativeActorDispatchIntent::PromptAware,
                origin: AuthoritativeActorDispatchOrigin::Operator,
            }),
            AuthoritativeActorDispatchAction::DispatchOnlyDirectPane
        );
        assert_eq!(
            classify_authoritative_actor_dispatch_action(AuthoritativeActorDispatchActionFacts {
                mode: ReopenMode::Managed,
                actor_state: ActorDispatchState::Ready,
                has_prompt_bearing_work: true,
                reopen_decision: RouteDecision::ReuseReady,
                intent: AuthoritativeActorDispatchIntent::PromptAware,
                origin: AuthoritativeActorDispatchOrigin::Operator,
            }),
            AuthoritativeActorDispatchAction::ManagedSupervisorIpc
        );
        assert_eq!(
            classify_authoritative_actor_dispatch_action(AuthoritativeActorDispatchActionFacts {
                mode: ReopenMode::Managed,
                actor_state: ActorDispatchState::Busy,
                has_prompt_bearing_work: true,
                reopen_decision: RouteDecision::ReuseReady,
                intent: AuthoritativeActorDispatchIntent::PromptAware,
                origin: AuthoritativeActorDispatchOrigin::Operator,
            }),
            AuthoritativeActorDispatchAction::ManagedSupervisorQueue
        );
        assert_eq!(
            classify_authoritative_actor_dispatch_action(AuthoritativeActorDispatchActionFacts {
                mode: ReopenMode::DispatchOnly,
                actor_state: ActorDispatchState::Busy,
                has_prompt_bearing_work: true,
                reopen_decision: RouteDecision::FailClosed,
                intent: AuthoritativeActorDispatchIntent::PromptAware,
                origin: AuthoritativeActorDispatchOrigin::Operator,
            }),
            AuthoritativeActorDispatchAction::DispatchOnlyBusyQueue
        );
        assert_eq!(
            classify_authoritative_actor_dispatch_action(AuthoritativeActorDispatchActionFacts {
                mode: ReopenMode::DispatchOnly,
                actor_state: ActorDispatchState::WaitingInput,
                has_prompt_bearing_work: true,
                reopen_decision: RouteDecision::FailClosed,
                intent: AuthoritativeActorDispatchIntent::PromptAware,
                origin: AuthoritativeActorDispatchOrigin::Operator,
            }),
            AuthoritativeActorDispatchAction::RecoverDispatchOnlyWaitingInput
        );
        assert_eq!(
            classify_authoritative_actor_dispatch_action(AuthoritativeActorDispatchActionFacts {
                mode: ReopenMode::Managed,
                actor_state: ActorDispatchState::Blocked,
                has_prompt_bearing_work: false,
                reopen_decision: RouteDecision::FailClosed,
                intent: AuthoritativeActorDispatchIntent::PromptAware,
                origin: AuthoritativeActorDispatchOrigin::Operator,
            }),
            AuthoritativeActorDispatchAction::FocusOnly
        );
        for actor_state in [
            ActorDispatchState::Ready,
            ActorDispatchState::Busy,
            ActorDispatchState::WaitingInput,
        ] {
            assert_eq!(
                classify_authoritative_actor_dispatch_action(
                    AuthoritativeActorDispatchActionFacts {
                        mode: ReopenMode::DispatchOnly,
                        actor_state,
                        has_prompt_bearing_work: false,
                        reopen_decision: RouteDecision::FailClosed,
                        intent: AuthoritativeActorDispatchIntent::PlainTrigger,
                        origin: AuthoritativeActorDispatchOrigin::Operator,
                    }
                ),
                AuthoritativeActorDispatchAction::DispatchOnlyDirectPane
            );
        }
    }

    /// GH #319: exhaustive world sweep over every dispatch fact.
    /// An automated background origin must never resolve to a submitting
    /// action while the actor is `busy` or `waiting_input`, whatever the mode,
    /// intent, prompt-bearing work, or reopen decision; an operator origin keeps
    /// the exact pre-GH-#319 classification (the plain-trigger steering
    /// pass-through stays operator-only).
    #[test]
    fn automated_background_dispatch_never_submits_into_a_live_turn_world_sweep() {
        let states = [
            ActorDispatchState::Ready,
            ActorDispatchState::Starting,
            ActorDispatchState::Busy,
            ActorDispatchState::WaitingInput,
            ActorDispatchState::Blocked,
            ActorDispatchState::Closed,
            ActorDispatchState::Missing,
        ];
        let decisions = [
            RouteDecision::ReuseReady,
            RouteDecision::WaitForReady,
            RouteDecision::FreshRestart,
            RouteDecision::StartNew,
            RouteDecision::FailClosed,
        ];
        let submits = |action: AuthoritativeActorDispatchAction| {
            matches!(
                action,
                AuthoritativeActorDispatchAction::DispatchOnlyDirectPane
                    | AuthoritativeActorDispatchAction::ManagedSupervisorIpc
                    | AuthoritativeActorDispatchAction::ManagedSupervisorQueue
                    | AuthoritativeActorDispatchAction::RecoverDispatchOnlyWaitingInput
                    | AuthoritativeActorDispatchAction::DispatchOnlyBusyQueue
            )
        };
        let mut worlds = 0;
        for mode in [ReopenMode::DispatchOnly, ReopenMode::Managed] {
            for actor_state in states {
                for has_prompt_bearing_work in [false, true] {
                    for reopen_decision in decisions {
                        for intent in [
                            AuthoritativeActorDispatchIntent::PromptAware,
                            AuthoritativeActorDispatchIntent::PlainTrigger,
                        ] {
                            worlds += 1;
                            let facts = |origin| AuthoritativeActorDispatchActionFacts {
                                mode,
                                actor_state,
                                has_prompt_bearing_work,
                                reopen_decision,
                                intent,
                                origin,
                            };
                            let operator = classify_authoritative_actor_dispatch_action(facts(
                                AuthoritativeActorDispatchOrigin::Operator,
                            ));
                            let automated = classify_authoritative_actor_dispatch_action(facts(
                                AuthoritativeActorDispatchOrigin::AutomatedBackground,
                            ));
                            assert_ne!(
                                operator,
                                AuthoritativeActorDispatchAction::DeferAutomatedBehindLiveTurn,
                                "operator routes never take the automated deferral: {:?}",
                                facts(AuthoritativeActorDispatchOrigin::Operator)
                            );
                            let live_turn = matches!(
                                actor_state,
                                ActorDispatchState::Busy | ActorDispatchState::WaitingInput
                            );
                            if live_turn {
                                assert_eq!(
                                    automated,
                                    AuthoritativeActorDispatchAction::DeferAutomatedBehindLiveTurn,
                                    "automated dispatch into a live turn must defer: {:?}",
                                    facts(AuthoritativeActorDispatchOrigin::AutomatedBackground)
                                );
                                assert!(!submits(automated));
                            } else {
                                assert_eq!(
                                    automated,
                                    operator,
                                    "origin only changes live-turn worlds: {:?}",
                                    facts(AuthoritativeActorDispatchOrigin::AutomatedBackground)
                                );
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(worlds, 2 * 7 * 2 * 5 * 2, "sweep covered every world");
    }

    /// Replay of the GH #319 ops-log sequence: the controller orphan
    /// drain (`dispatch_only`, `plain_trigger`, automated origin) read a
    /// `ready` actor record whose live pane showed `✽ Proofing… (1m 28s …)`.
    /// Route downgrades the stale ready record to busy
    /// (`route_dispatch_only_ready_actor_active_turn_blocked`), skips the
    /// ready-wait (`route_dispatch_only_busy_active_turn_skip_wait`), and then
    /// used to classify the plain trigger as `DispatchOnlyDirectPane` and type
    /// it in (`tmux_text_enter`). It must now defer.
    #[test]
    fn gh319_orphan_drain_replay_defers_instead_of_typing_into_the_live_turn() {
        // Step 1: the probe runs because the record says ready.
        assert!(dispatch_only_should_probe_active_turn_cue(
            true,
            DispatchActorState::Ready,
            false,
            false,
        ));
        // Step 2: a live cue downgrades the record to busy; the cue skips the wait.
        let effective_state = ActorDispatchState::Busy;
        assert!(!dispatch_only_busy_should_wait_for_ready(
            true,
            DispatchActorState::Busy,
            false,
            true,
        ));
        // Step 3: busy dispatch-only reopen fails closed at the reopen decision.
        let reopen = decide_authoritative_reopen(RoutedReopenFacts {
            actor_state: effective_state,
            prompt_ready: false,
            has_prompt_bearing_work: false,
            mode: ReopenMode::DispatchOnly,
            degraded_authority: false,
            dispatch_eligible: true,
        });
        assert_eq!(reopen.decision, RouteDecision::FailClosed);
        // Step 4: classification by origin.
        let facts = |origin| AuthoritativeActorDispatchActionFacts {
            mode: ReopenMode::DispatchOnly,
            actor_state: effective_state,
            has_prompt_bearing_work: false,
            reopen_decision: reopen.decision,
            intent: AuthoritativeActorDispatchIntent::PlainTrigger,
            origin,
        };
        assert_eq!(
            classify_authoritative_actor_dispatch_action(facts(
                AuthoritativeActorDispatchOrigin::AutomatedBackground
            )),
            AuthoritativeActorDispatchAction::DeferAutomatedBehindLiveTurn,
            "the orphan drain must not type into the running turn"
        );
        assert_eq!(
            classify_authoritative_actor_dispatch_action(facts(
                AuthoritativeActorDispatchOrigin::Operator
            )),
            AuthoritativeActorDispatchAction::DispatchOnlyDirectPane,
            "an operator Run Agent Doc keeps the documented real-time steering pass-through"
        );
    }

    #[test]
    fn automated_dispatch_defer_predicate_claims_only_live_turn_states() {
        for state in [
            ActorDispatchState::Ready,
            ActorDispatchState::Starting,
            ActorDispatchState::Busy,
            ActorDispatchState::WaitingInput,
            ActorDispatchState::Blocked,
            ActorDispatchState::Closed,
            ActorDispatchState::Missing,
        ] {
            assert!(!automated_dispatch_defers_behind_live_turn(
                AuthoritativeActorDispatchOrigin::Operator,
                state
            ));
            assert_eq!(
                automated_dispatch_defers_behind_live_turn(
                    AuthoritativeActorDispatchOrigin::AutomatedBackground,
                    state
                ),
                matches!(
                    state,
                    ActorDispatchState::Busy | ActorDispatchState::WaitingInput
                ),
                "{state:?}"
            );
        }
        assert_eq!(
            AuthoritativeActorDispatchOrigin::default(),
            AuthoritativeActorDispatchOrigin::Operator
        );
    }

    #[test]
    fn dispatch_only_focus_only_fails_closed_only_for_busy_actor() {
        assert!(dispatch_only_focus_only_should_fail_closed(
            ReopenMode::DispatchOnly,
            ActorDispatchState::Busy
        ));
        assert!(!dispatch_only_focus_only_should_fail_closed(
            ReopenMode::Managed,
            ActorDispatchState::Busy
        ));
        for state in [
            ActorDispatchState::WaitingInput,
            ActorDispatchState::Blocked,
            ActorDispatchState::Closed,
            ActorDispatchState::Starting,
            ActorDispatchState::Ready,
        ] {
            assert!(!dispatch_only_focus_only_should_fail_closed(
                ReopenMode::DispatchOnly,
                state
            ));
        }
    }

    #[test]
    fn prompt_ready_barrier_requires_state_prompt_and_eligibility() {
        assert_eq!(
            classify_prompt_ready_barrier(PromptReadyBarrierFacts {
                actor_state: ActorDispatchState::Starting,
                prompt_ready: false,
                dispatch_eligible: true,
            }),
            PromptReadyBarrierDecision::Continue
        );
        assert_eq!(
            classify_prompt_ready_barrier(PromptReadyBarrierFacts {
                actor_state: ActorDispatchState::Ready,
                prompt_ready: true,
                dispatch_eligible: false,
            }),
            PromptReadyBarrierDecision::Continue
        );
        assert_eq!(
            classify_prompt_ready_barrier(PromptReadyBarrierFacts {
                actor_state: ActorDispatchState::Ready,
                prompt_ready: true,
                dispatch_eligible: true,
            }),
            PromptReadyBarrierDecision::Ready
        );
        assert_eq!(
            classify_prompt_ready_barrier(PromptReadyBarrierFacts {
                actor_state: ActorDispatchState::Busy,
                prompt_ready: true,
                dispatch_eligible: true,
            }),
            PromptReadyBarrierDecision::Ready
        );
        assert_eq!(
            classify_prompt_ready_barrier(PromptReadyBarrierFacts {
                actor_state: ActorDispatchState::Closed,
                prompt_ready: false,
                dispatch_eligible: true,
            }),
            PromptReadyBarrierDecision::Terminal
        );
    }

    #[test]
    fn authoritative_ready_facts_own_log_shape_and_barrier_input() {
        let facts = AuthoritativeActorReadyFacts {
            pane_id: "%42".to_string(),
            generation: 7,
            actor_state: ActorDispatchState::Ready,
            supervisor_health: "healthy".to_string(),
            runtime_state: "ready".to_string(),
            prompt_ready: true,
            last_transition_reason: "dispatch_bind".to_string(),
            last_transition_caller: "route".to_string(),
        };

        assert_eq!(
            classify_authoritative_prompt_ready_barrier(AuthoritativePromptReadyBarrierFacts {
                ready_facts: &facts,
                dispatch_eligible: true,
            }),
            PromptReadyBarrierDecision::Ready
        );
        assert!(facts.log_fields().contains("generation=7"));
        assert!(
            starting_actor_ready_log_line(
                "/tmp/doc.md",
                "codex",
                Duration::from_millis(12),
                &facts
            )
            .contains("route_starting_actor_ready")
        );
        assert!(
            starting_actor_not_ready_log_line(StartingActorLogFacts {
                file_display: "/tmp/doc.md",
                harness_binary: "codex",
                timeout: Duration::from_secs(8),
                elapsed: Duration::from_secs(8),
                ready_facts: &facts,
            })
            .contains("timeout_ms=8000")
        );
    }

    #[test]
    fn dispatch_only_starting_pane_actor_ready_requires_same_ready_prompt_proven_actor() {
        let ready_facts = AuthoritativeActorReadyFacts {
            pane_id: "%42".to_string(),
            generation: 9,
            actor_state: ActorDispatchState::Ready,
            supervisor_health: "healthy".to_string(),
            runtime_state: "ready".to_string(),
            prompt_ready: true,
            last_transition_reason: "prompt_ready".to_string(),
            last_transition_caller: "route".to_string(),
        };

        assert!(dispatch_only_starting_pane_actor_ready(
            DispatchOnlyStartingPaneActorReadyFacts {
                requested_pane: "%42",
                ready_facts: &ready_facts,
                dispatch_eligible: true,
            }
        ));
        assert!(!dispatch_only_starting_pane_actor_ready(
            DispatchOnlyStartingPaneActorReadyFacts {
                requested_pane: "%99",
                ready_facts: &ready_facts,
                dispatch_eligible: true,
            }
        ));
        let mut missing_prompt = ready_facts.clone();
        missing_prompt.prompt_ready = false;
        assert!(!dispatch_only_starting_pane_actor_ready(
            DispatchOnlyStartingPaneActorReadyFacts {
                requested_pane: "%42",
                ready_facts: &missing_prompt,
                dispatch_eligible: true,
            }
        ));
        assert!(dispatch_only_starting_pane_actor_settled(
            DispatchOnlyStartingPaneActorReadyFacts {
                requested_pane: "%42",
                ready_facts: &missing_prompt,
                dispatch_eligible: true,
            },
            true,
        ));
        assert!(!dispatch_only_starting_pane_actor_settled(
            DispatchOnlyStartingPaneActorReadyFacts {
                requested_pane: "%42",
                ready_facts: &missing_prompt,
                dispatch_eligible: true,
            },
            false,
        ));

        let mut busy = ready_facts.clone();
        busy.actor_state = ActorDispatchState::Busy;
        assert!(!dispatch_only_starting_pane_actor_ready(
            DispatchOnlyStartingPaneActorReadyFacts {
                requested_pane: "%42",
                ready_facts: &busy,
                dispatch_eligible: true,
            }
        ));
        assert!(dispatch_only_starting_pane_actor_settled(
            DispatchOnlyStartingPaneActorReadyFacts {
                requested_pane: "%42",
                ready_facts: &busy,
                dispatch_eligible: true,
            },
            true,
        ));
        assert!(!dispatch_only_starting_pane_actor_settled(
            DispatchOnlyStartingPaneActorReadyFacts {
                requested_pane: "%42",
                ready_facts: &busy,
                dispatch_eligible: true,
            },
            false,
        ));

        assert!(!dispatch_only_starting_pane_actor_ready(
            DispatchOnlyStartingPaneActorReadyFacts {
                requested_pane: "%42",
                ready_facts: &ready_facts,
                dispatch_eligible: false,
            }
        ));
    }

    #[test]
    fn current_authoritative_actor_invalidates_historical_startup_probe() {
        assert!(!dispatch_only_effective_ready_probe_required(
            DispatchOnlyReadyProbeResolutionFacts {
                historical_probe_required: true,
                authoritative_actor_settled: true,
            }
        ));
        assert!(dispatch_only_effective_ready_probe_required(
            DispatchOnlyReadyProbeResolutionFacts {
                historical_probe_required: true,
                authoritative_actor_settled: false,
            }
        ));
        assert!(!dispatch_only_effective_ready_probe_required(
            DispatchOnlyReadyProbeResolutionFacts {
                historical_probe_required: false,
                authoritative_actor_settled: false,
            }
        ));
    }

    #[test]
    fn newer_document_cycle_supersedes_waiting_route_before_pane_input() {
        let baseline = DispatchOnlyRouteCycleStamp {
            cycle_id: Some("cycle-old"),
            phase: Some(CyclePhase::Committed),
        };
        assert!(dispatch_only_route_superseded_by_new_cycle(
            baseline,
            DispatchOnlyRouteCycleStamp {
                cycle_id: Some("cycle-manual"),
                phase: Some(CyclePhase::PreflightStarted),
            }
        ));
        assert!(dispatch_only_route_superseded_by_new_cycle(
            baseline,
            DispatchOnlyRouteCycleStamp {
                cycle_id: Some("cycle-manual"),
                phase: Some(CyclePhase::Committed),
            }
        ));
        assert!(!dispatch_only_route_superseded_by_new_cycle(
            baseline,
            DispatchOnlyRouteCycleStamp {
                cycle_id: Some("cycle-old"),
                phase: Some(CyclePhase::ResponseCaptured),
            }
        ));
        assert!(!dispatch_only_route_superseded_by_new_cycle(
            baseline,
            DispatchOnlyRouteCycleStamp {
                cycle_id: Some("cycle-failed"),
                phase: Some(CyclePhase::Abandoned),
            }
        ));
    }

    #[test]
    fn open_cycle_discovered_at_send_edge_owns_input_even_when_it_is_the_baseline() {
        for phase in [
            CyclePhase::PreflightStarted,
            CyclePhase::ResponseCaptured,
            CyclePhase::WriteApplied,
        ] {
            assert!(dispatch_only_route_cycle_owns_input(
                DispatchOnlyRouteCycleStamp {
                    cycle_id: Some("cycle-auto-trigger"),
                    phase: Some(phase),
                }
            ));
        }
        for phase in [CyclePhase::Committed, CyclePhase::Abandoned] {
            assert!(!dispatch_only_route_cycle_owns_input(
                DispatchOnlyRouteCycleStamp {
                    cycle_id: Some("cycle-terminal"),
                    phase: Some(phase),
                }
            ));
        }
    }

    #[test]
    fn degraded_authority_requires_current_pane_binding() {
        let facts = DegradedAuthoritativeActorFacts {
            actor_pane: "%42",
            transition_caller: "route",
            transition_reason: "dispatch_bind",
            registered_pane: Some("%42"),
            live_owner_pane: None,
        };
        assert!(can_use_degraded_authoritative_actor(facts));
        assert!(can_use_degraded_authoritative_actor(
            DegradedAuthoritativeActorFacts {
                registered_pane: None,
                live_owner_pane: Some("%42"),
                ..facts
            }
        ));
        assert!(!can_use_degraded_authoritative_actor(
            DegradedAuthoritativeActorFacts {
                registered_pane: Some("%99"),
                live_owner_pane: Some("%99"),
                ..facts
            }
        ));
        assert!(!can_use_degraded_authoritative_actor(
            DegradedAuthoritativeActorFacts {
                transition_caller: "register",
                transition_reason: "register",
                registered_pane: Some("%42"),
                live_owner_pane: Some("%42"),
                ..facts
            }
        ));
    }

    #[test]
    fn degraded_direct_submit_log_names_supervisor_reason() {
        let message = degraded_authoritative_actor_direct_submit_log_message(
            DegradedAuthoritativeActorDirectSubmit {
                file_display: "/tmp/doc.md",
                pane_id: "%42",
                harness_binary: "codex",
                generation: 2,
                record_state: "ready",
                supervisor_health: "no_socket",
                runtime_actor_state: "missing",
                reason: "supervisor health is no_socket",
            },
        );

        assert!(message.contains("route_dispatch_only_authoritative_degraded_direct_pane"));
        assert!(message.contains("supervisor_health=no_socket"));
        assert!(message.contains("runtime_actor_state=missing"));
        assert!(message.contains("reason=supervisor health is no_socket"));
    }

    #[test]
    fn busy_pane_auto_fix_decision_prefers_explicit_retry_evidence() {
        assert_eq!(
            busy_existing_pane_auto_fix_outcome(BusyPaneAutoFixFacts {
                test_hook_changed: false,
                fix_made_changes: false,
                supervisor_health: Some(SupervisorHealth::Healthy),
                restarted_supervisor: false,
            }),
            BusyPaneAutoFixOutcome::RetryRouteAfterFreshRestart
        );
        assert_eq!(
            busy_existing_pane_auto_fix_outcome(BusyPaneAutoFixFacts {
                test_hook_changed: true,
                fix_made_changes: false,
                supervisor_health: None,
                restarted_supervisor: false,
            }),
            BusyPaneAutoFixOutcome::RetryRoute
        );
        assert_eq!(
            busy_existing_pane_auto_fix_outcome(BusyPaneAutoFixFacts {
                test_hook_changed: false,
                fix_made_changes: false,
                supervisor_health: Some(SupervisorHealth::NoSocket),
                restarted_supervisor: true,
            }),
            BusyPaneAutoFixOutcome::RetryRouteAfterSupervisorRestart
        );
    }

    #[test]
    fn routed_dispatch_start_timeout_uses_opencode_redraw_budget() {
        assert_eq!(
            routed_dispatch_start_timeout_for_binary(Some("opencode"), false),
            Duration::from_secs(15)
        );
        assert_eq!(
            routed_dispatch_start_timeout_for_binary(Some("codex"), false),
            Duration::from_secs(10)
        );
        assert_eq!(
            routed_dispatch_start_timeout_for_binary(Some("opencode"), true),
            Duration::from_secs(2)
        );
        assert_eq!(routed_dispatch_start_timeout(true), Duration::from_secs(1));
    }

    #[test]
    fn busy_dispatch_start_probe_timeout_stays_below_full_budget() {
        assert_eq!(
            dispatch_start_busy_probe_timeout(true),
            Duration::from_millis(50)
        );
        assert_eq!(
            dispatch_start_busy_probe_timeout(false),
            Duration::from_millis(600)
        );

        // The busy probe must be a fraction of the full dispatch-start budget so
        // a queued-behind-active-turn trigger resolves fast instead of hanging.
        let probe = dispatch_start_busy_probe_timeout(false);
        let full = routed_dispatch_start_timeout_for_binary(Some("codex"), false);
        assert!(
            probe * 4 < full,
            "probe {probe:?} should be far below the full proof budget {full:?}"
        );
    }

    #[test]
    fn early_resubmit_probe_timeout_stays_below_full_budget() {
        assert_eq!(
            dispatch_start_early_resubmit_probe_timeout(true),
            Duration::from_millis(50)
        );
        assert_eq!(
            dispatch_start_early_resubmit_probe_timeout(false),
            Duration::from_millis(600)
        );

        let probe = dispatch_start_early_resubmit_probe_timeout(false);
        let full = routed_dispatch_start_timeout_for_binary(Some("codex"), false);
        assert!(
            probe * 4 < full,
            "early resubmit probe {probe:?} should be far below the full proof budget {full:?}"
        );
    }

    #[test]
    fn route_ack_timeouts_extend_for_startup_and_live_children() {
        assert_eq!(fresh_route_admission_timeout(true), Duration::from_secs(2));
        assert_eq!(
            fresh_route_admission_timeout(false),
            Duration::from_secs(30)
        );
        assert_eq!(
            routed_admission_timeout(false, true),
            Duration::from_secs(1)
        );
        assert_eq!(routed_admission_timeout(true, true), Duration::from_secs(2));
        assert_eq!(
            routed_admission_timeout(false, false),
            Duration::from_secs(15)
        );
        assert_eq!(
            routed_admission_timeout(true, false),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn existing_pane_ready_timeout_is_shortened_in_tests() {
        assert_eq!(existing_pane_ready_timeout(true), Duration::from_secs(2));
        assert_eq!(existing_pane_ready_timeout(false), Duration::from_secs(15));
    }

    #[test]
    fn dispatch_only_busy_refusal_message_distinguishes_active_turn_from_cold_wait() {
        let active = dispatch_only_busy_refusal_message(DispatchOnlyBusyRefusalFacts {
            generation: 282,
            file_display: "/tmp/sampleorders.md",
            dispatch_pane: "%1",
            harness_binary: "claude",
            reason: "actor not ready",
            wait_secs: 8,
            recovery_hint: "Run `agent-doc session interrupt-clear /tmp/sampleorders.md`.",
            active_turn_busy_cue: Some("Working (7m 29s · esc to interrupt)"),
            blocked_outcome_fields: "ui_outcome=blocked_with_exact_unblocker unblocker=wait_for_owner_turn_to_finish",
        });
        assert!(
            active.contains("busy on an active") && active.contains("esc to interrupt"),
            "active-turn refusal must name the busy turn cue: {active}"
        );
        assert!(
            active.contains("ui_outcome=blocked_with_exact_unblocker")
                && active.contains("unblocker=wait_for_owner_turn_to_finish"),
            "active-turn refusal must carry the typed unblocker outcome: {active}"
        );
        assert!(
            !active.contains("after waiting"),
            "active-turn refusal must not claim a ready-wait that was skipped: {active}"
        );

        let cold = dispatch_only_busy_refusal_message(DispatchOnlyBusyRefusalFacts {
            generation: 282,
            file_display: "/tmp/sampleorders.md",
            dispatch_pane: "%1",
            harness_binary: "claude",
            reason: "actor not ready",
            wait_secs: 8,
            recovery_hint: "Run `agent-doc session interrupt-clear /tmp/sampleorders.md`.",
            active_turn_busy_cue: None,
            blocked_outcome_fields: "ui_outcome=blocked_with_exact_unblocker unblocker=wait_for_dispatch_ready_prompt",
        });
        assert!(
            cold.contains("after waiting") && cold.contains("dispatch-ready prompt"),
            "no-cue refusal keeps the cold-start ready-wait wording: {cold}"
        );
        assert!(
            cold.contains("ui_outcome=blocked_with_exact_unblocker")
                && cold.contains("unblocker=wait_for_dispatch_ready_prompt"),
            "cold-wait refusal must carry the typed unblocker outcome: {cold}"
        );
    }

    #[test]
    fn retained_busy_generation_deferral_is_still_running_not_a_persistent_failure() {
        let old = "[route] dispatch for /tmp/doc.md deferred: generation 209 on pane %9 remained busy without a verified ready prompt; its current turn and the pending prompt are retained";
        let old_outcome = agent_doc_editor_surface::derive_route_outcome(
            &agent_doc_editor_surface::RouteOutcomeEvidence {
                output: Some(old.to_string()),
                relative_path: Some("tasks/doc.md".to_string()),
            },
        );
        assert_eq!(
            old_outcome.kind,
            agent_doc_editor_surface::RouteOutcomeKind::Persistent,
            "the unclassified deferral is the Idea error"
        );

        let grok = retained_busy_generation_deferral(DispatchOnlyBusyRefusalFacts {
            generation: 209,
            file_display: "/tmp/doc.md",
            dispatch_pane: "%9",
            harness_binary: "grok",
            reason: "the authoritative actor is busy",
            wait_secs: 118,
            recovery_hint: "Wait for the active turn to finish before rerouting this document.",
            active_turn_busy_cue: Some("active Grok Build turn"),
            blocked_outcome_fields: "ui_outcome=blocked_with_exact_unblocker unblocker=wait_for_owner_turn_to_finish",
        });
        let grok_outcome = agent_doc_editor_surface::derive_route_outcome(
            &agent_doc_editor_surface::RouteOutcomeEvidence {
                output: Some(grok.clone()),
                relative_path: Some("tasks/doc.md".to_string()),
            },
        );
        assert_eq!(
            grok_outcome.kind,
            agent_doc_editor_surface::RouteOutcomeKind::BusyRunning,
            "{grok}"
        );
        let summary = grok_outcome.summary.unwrap_or_default();
        assert!(
            summary.contains("still running") && summary.contains("Grok Build"),
            "{summary}"
        );
        assert!(!summary.contains("Codex"), "{summary}");

        let cold = retained_busy_generation_deferral(DispatchOnlyBusyRefusalFacts {
            generation: 209,
            file_display: "/tmp/doc.md",
            dispatch_pane: "%9",
            harness_binary: "grok",
            reason: "the authoritative actor is busy",
            wait_secs: 118,
            recovery_hint: "Wait for the active turn to finish before rerouting this document.",
            active_turn_busy_cue: None,
            blocked_outcome_fields: "ui_outcome=blocked_with_exact_unblocker unblocker=wait_for_dispatch_ready_prompt",
        });
        let cold_outcome = agent_doc_editor_surface::derive_route_outcome(
            &agent_doc_editor_surface::RouteOutcomeEvidence {
                output: Some(cold.clone()),
                relative_path: Some("tasks/doc.md".to_string()),
            },
        );
        assert_eq!(
            cold_outcome.kind,
            agent_doc_editor_surface::RouteOutcomeKind::BusyRunning,
            "{cold}"
        );
        let cold_summary = cold_outcome.summary.unwrap_or_default();
        assert!(
            cold_summary.contains("still running") && cold_summary.contains("Grok Build"),
            "{cold_summary}"
        );
        assert!(!cold_summary.contains("Codex"), "{cold_summary}");
    }

    #[test]
    fn busy_refusal_wait_secs_reports_override_then_default() {
        assert_eq!(
            dispatch_only_busy_refusal_wait_secs(
                Some(Duration::from_secs(60)),
                Duration::from_secs(8),
            ),
            60
        );
        assert_eq!(
            dispatch_only_busy_refusal_wait_secs(None, Duration::from_secs(8)),
            8
        );
    }

    #[test]
    fn starting_timeout_recovery_requires_blocked_timeout_and_prompt_ready() {
        let blocked_timeout_ready = StartingTimeoutActorFacts {
            actor_blocked: true,
            last_transition_reason: STARTING_ACTOR_TIMEOUT_REASON,
            prompt_ready: true,
        };
        assert!(actor_blocked_by_starting_timeout(blocked_timeout_ready));
        assert!(starting_timeout_blocked_actor_can_recover(
            blocked_timeout_ready
        ));

        assert!(!starting_timeout_blocked_actor_can_recover(
            StartingTimeoutActorFacts {
                prompt_ready: false,
                ..blocked_timeout_ready
            }
        ));
        assert!(!actor_blocked_by_starting_timeout(
            StartingTimeoutActorFacts {
                actor_blocked: false,
                ..blocked_timeout_ready
            }
        ));
        assert!(!actor_blocked_by_starting_timeout(
            StartingTimeoutActorFacts {
                last_transition_reason: "ordinary_block",
                ..blocked_timeout_ready
            }
        ));
    }

    #[test]
    fn retry_budgets_are_centralized_by_harness_and_test_mode() {
        assert_eq!(
            authoritative_actor_ready_retry_budget(Some("codex"), true),
            RetryBudget::new(Duration::from_millis(400), Duration::from_millis(100))
        );
        assert_eq!(
            dispatch_only_starting_pane_ready_retry_budget(Some("codex"), true),
            RetryBudget::new(Duration::from_millis(250), Duration::from_millis(100))
        );
        assert_eq!(
            dispatch_only_starting_pane_ready_timeout_for_binary(Some("opencode"), false),
            Duration::from_secs(15)
        );
        assert_eq!(
            dispatch_only_starting_pane_recovery_retry_budget(Some("opencode"), false).timeout,
            Duration::from_secs(15)
        );
        assert_eq!(
            dispatch_only_starting_pane_recovery_timeout_for_binary(Some("claude"), false),
            Duration::from_secs(10)
        );
        assert_eq!(
            dispatch_only_starting_pane_recovery_timeout_for_binary(Some("codex"), false),
            Duration::from_secs(8)
        );
    }

    #[test]
    fn direct_pane_submit_budget_allows_acceptance_poll_slack() {
        assert_eq!(
            direct_pane_submit_acceptance_timeout(),
            Duration::from_secs(1)
        );
        assert_eq!(
            direct_pane_submit_acceptance_budget(),
            Duration::from_millis(1500)
        );
    }

    #[test]
    fn direct_pane_submit_outcome_separates_acceptance_from_dispatch_proof() {
        assert_eq!(
            direct_pane_submit_outcome(DirectPaneSubmitStatus::Accepted, None),
            "accepted"
        );
        assert_eq!(
            direct_pane_submit_outcome(DirectPaneSubmitStatus::TimedOut, None),
            "acceptance_unobserved"
        );
        assert_eq!(
            direct_pane_submit_outcome(
                DirectPaneSubmitStatus::TimedOut,
                Some(RoutedDispatchStartProof::HookStateAdvanced),
            ),
            "acceptance_unobserved_dispatch_proven"
        );
    }

    #[test]
    fn direct_pane_accepted_dispatch_only_submit_skips_optional_start_proof() {
        assert!(
            !direct_pane_should_await_dispatch_start_proof(DirectPaneDispatchStartProofFacts {
                await_start_proof: false,
                submit_status: DirectPaneSubmitStatus::Accepted,
            }),
            "dispatch-only editor reroutes must not pay the optional proof timeout after accepted input"
        );
        assert!(
            direct_pane_should_await_dispatch_start_proof(DirectPaneDispatchStartProofFacts {
                await_start_proof: false,
                submit_status: DirectPaneSubmitStatus::TimedOut,
            }),
            "when submit acceptance is unobserved, route may still wait for stronger dispatch-start proof"
        );
        assert!(
            direct_pane_should_await_dispatch_start_proof(DirectPaneDispatchStartProofFacts {
                await_start_proof: true,
                submit_status: DirectPaneSubmitStatus::Accepted,
            }),
            "startup dispatch still requires dispatch-start proof after accepted input"
        );
    }

    #[test]
    fn direct_pane_acceptance_waits_for_stable_empty_capture() {
        let mut state = DirectPaneAcceptancePollState::default();
        assert_eq!(
            direct_pane_acceptance_poll_status(&mut state, Duration::from_millis(0), false),
            None
        );
        assert!(!state.saw_trigger_visible());
        assert_eq!(
            direct_pane_acceptance_poll_status(
                &mut state,
                DIRECT_PANE_EMPTY_ACCEPTANCE_STABLE_FOR - Duration::from_millis(1),
                false
            ),
            None
        );
        assert_eq!(
            direct_pane_acceptance_poll_status(
                &mut state,
                DIRECT_PANE_EMPTY_ACCEPTANCE_STABLE_FOR,
                false
            ),
            Some(DirectPaneSubmitStatus::Accepted)
        );
    }

    #[test]
    fn direct_pane_acceptance_accepts_after_visible_draft_disappears() {
        let mut state = DirectPaneAcceptancePollState::default();
        assert_eq!(
            direct_pane_acceptance_poll_status(&mut state, Duration::from_millis(0), false),
            None
        );
        assert_eq!(
            direct_pane_acceptance_poll_status(&mut state, Duration::from_millis(150), true),
            None
        );
        assert!(state.saw_trigger_visible());
        assert_eq!(
            direct_pane_acceptance_poll_status(&mut state, Duration::from_millis(300), false),
            Some(DirectPaneSubmitStatus::Accepted)
        );
    }

    #[test]
    fn direct_pane_fast_accept_requires_empty_unseen_busy_turn() {
        assert!(direct_pane_fast_accept_on_processing(false, false, true));
        assert!(!direct_pane_fast_accept_on_processing(true, false, true));
        assert!(!direct_pane_fast_accept_on_processing(false, true, true));
        assert!(!direct_pane_fast_accept_on_processing(false, false, false));
    }

    #[test]
    fn direct_pane_fast_accept_only_when_empty_unseen_and_busy() {
        // #run-agent-doc-latency: fast submit (never saw the trigger) landing on a
        // pane that is now running a turn is a proven dispatch — accept without the
        // 900ms empty-stable wait.
        assert!(direct_pane_fast_accept_on_processing(false, false, true));
        // Trigger still visible in the composer: not accepted (the resubmit path owns it).
        assert!(!direct_pane_fast_accept_on_processing(true, false, true));
        // We DID see the trigger drafted: the fast visible->gone transition path
        // already accepts it; this fast path only covers the never-seen case.
        assert!(!direct_pane_fast_accept_on_processing(false, true, true));
        // Empty + idle (no busy cue): a possible fast-consume or no-op send — it
        // still owes the stable acceptance window and outer dispatch-start proof.
        assert!(!direct_pane_fast_accept_on_processing(false, false, false));
    }

    #[test]
    fn direct_pane_resubmit_only_on_timeout_with_visible_trigger() {
        assert!(direct_pane_needs_enter_resubmit(
            DirectPaneEnterResubmitFacts {
                profile_allows_pending_draft_enter_resubmit: true,
                status: DirectPaneSubmitStatus::TimedOut,
                trigger_visible: true,
            }
        ));
        assert!(!direct_pane_needs_enter_resubmit(
            DirectPaneEnterResubmitFacts {
                profile_allows_pending_draft_enter_resubmit: false,
                status: DirectPaneSubmitStatus::TimedOut,
                trigger_visible: true,
            }
        ));
        assert!(!direct_pane_needs_enter_resubmit(
            DirectPaneEnterResubmitFacts {
                profile_allows_pending_draft_enter_resubmit: true,
                status: DirectPaneSubmitStatus::Accepted,
                trigger_visible: true,
            }
        ));
        assert!(!direct_pane_needs_enter_resubmit(
            DirectPaneEnterResubmitFacts {
                profile_allows_pending_draft_enter_resubmit: true,
                status: DirectPaneSubmitStatus::TimedOut,
                trigger_visible: false,
            }
        ));
    }

    #[test]
    fn direct_pane_resubmit_is_bounded_by_attempt_budget() {
        for attempts_sent in 0..DIRECT_PANE_MAX_ENTER_RESUBMITS_DEFAULT {
            assert!(
                direct_pane_can_continue_enter_resubmit(DirectPaneEnterResubmitAttemptFacts {
                    profile_allows_pending_draft_enter_resubmit: true,
                    status: DirectPaneSubmitStatus::TimedOut,
                    trigger_visible: true,
                    attempts_sent,
                    max_attempts: DIRECT_PANE_MAX_ENTER_RESUBMITS_DEFAULT,
                }),
                "attempt {attempts_sent} should still be eligible while the trigger remains visible"
            );
        }
        assert!(!direct_pane_can_continue_enter_resubmit(
            DirectPaneEnterResubmitAttemptFacts {
                profile_allows_pending_draft_enter_resubmit: true,
                status: DirectPaneSubmitStatus::TimedOut,
                trigger_visible: true,
                attempts_sent: DIRECT_PANE_MAX_ENTER_RESUBMITS_DEFAULT,
                max_attempts: DIRECT_PANE_MAX_ENTER_RESUBMITS_DEFAULT,
            }
        ));
    }

    #[test]
    fn direct_pane_post_send_recovery_never_resends_the_full_payload() {
        assert_eq!(
            direct_pane_post_send_action(DirectPanePostSendFacts {
                profile_allows_pending_draft_enter_resubmit: true,
                status: DirectPaneSubmitStatus::TimedOut,
                trigger_visible: true,
            }),
            DirectPanePostSendAction::SubmitVisibleDraft,
        );
        for (status, trigger_visible) in [
            (DirectPaneSubmitStatus::Accepted, false),
            (DirectPaneSubmitStatus::TimedOut, false),
        ] {
            assert_eq!(
                direct_pane_post_send_action(DirectPanePostSendFacts {
                    profile_allows_pending_draft_enter_resubmit: true,
                    status,
                    trigger_visible,
                }),
                DirectPanePostSendAction::AwaitDispatchProof,
                "absence-only pane polling must never authorize another full trigger injection",
            );
        }
    }

    #[test]
    fn direct_pane_max_enter_resubmits_parses_positive_env_value() {
        assert_eq!(
            direct_pane_max_enter_resubmits_from_env_value(Some("42")),
            42
        );
        assert_eq!(
            direct_pane_max_enter_resubmits_from_env_value(Some(" 7 ")),
            7
        );
        assert_eq!(
            direct_pane_max_enter_resubmits_from_env_value(Some("0")),
            DIRECT_PANE_MAX_ENTER_RESUBMITS_DEFAULT
        );
        assert_eq!(
            direct_pane_max_enter_resubmits_from_env_value(Some("nope")),
            DIRECT_PANE_MAX_ENTER_RESUBMITS_DEFAULT
        );
        assert_eq!(
            direct_pane_max_enter_resubmits_from_env_value(None),
            DIRECT_PANE_MAX_ENTER_RESUBMITS_DEFAULT
        );
    }

    #[test]
    fn pass_through_clear_observations_span_direct_pane_stability_window() {
        assert_eq!(
            pass_through_stranded_draft_required_clear_observations(Duration::from_millis(150)),
            6
        );
        assert_eq!(
            pass_through_stranded_draft_required_clear_observations(Duration::from_millis(500)),
            2
        );
        assert_eq!(
            pass_through_stranded_draft_required_clear_observations(Duration::from_millis(900)),
            1
        );
        assert_eq!(
            pass_through_stranded_draft_required_clear_observations(Duration::from_secs(1)),
            1
        );
    }

    /// Replays the whole pass-through repair against a scripted pane, exactly
    /// as `repair_pass_through_stranded_draft` drives it: observe, classify,
    /// act, re-observe. `pane[i]` is `(draft_visible, pane_busy)` for the i-th
    /// observation. Returns `(action labels in order, submit keys pressed)`.
    fn replay_pass_through_repair(
        pane: &[(bool, bool)],
        max_enters: usize,
    ) -> (Vec<&'static str>, usize) {
        let settle = PASS_THROUGH_STRANDED_DRAFT_SETTLE;
        let mut actions = Vec::new();
        let mut enters_sent = 0usize;
        let mut clear_observations = 0usize;
        let mut settled = false;
        for (draft_visible, pane_busy) in pane.iter().copied() {
            let action =
                classify_pass_through_stranded_draft_action(PassThroughStrandedDraftFacts {
                    draft_visible,
                    pane_busy,
                    settled,
                    enters_sent,
                    max_enters,
                    clear_observations,
                    required_clear_observations:
                        pass_through_stranded_draft_required_clear_observations(settle),
                });
            actions.push(pass_through_stranded_draft_action_label(action));
            if pass_through_stranded_draft_action_is_terminal(action) {
                return (actions, enters_sent);
            }
            match action {
                PassThroughStrandedDraftAction::SettleAndReobserve => {
                    if settled && !draft_visible && !pane_busy {
                        clear_observations += 1;
                    }
                    settled = true;
                }
                PassThroughStrandedDraftAction::EnterResubmit => {
                    enters_sent += 1;
                    clear_observations = 0;
                }
                _ => unreachable!("non-terminal actions are settle and resubmit"),
            }
        }
        panic!(
            "repair never reached a terminal action over {} observations",
            pane.len()
        );
    }

    #[test]
    fn pass_through_repair_clears_immediately_once_the_pane_is_working() {
        // The fast success path: the harness picked the trigger up and started a
        // turn. A busy pane is positive evidence the submit crossed, so it needs
        // no confirming observation and the repair ends on the first settled
        // look (`#runsubmitclaude`).
        let (actions, enters) = replay_pass_through_repair(&[(false, false), (false, true)], 3);
        assert_eq!(actions, vec!["settle_and_reobserve", "cleared"]);
        assert_eq!(enters, 0);
    }

    #[test]
    fn pass_through_repair_confirms_an_idle_empty_composer_before_calling_it_cleared() {
        // #runsubmitclaude: an IDLE pane showing no draft is ambiguous — the
        // turn may already be over, or the keystrokes may not have rendered.
        // Empty observations must span the ordinary 900ms direct-pane
        // acceptance window before the verdict becomes terminal.
        let mut pane = vec![(false, false); 7];
        let (actions, enters) = replay_pass_through_repair(&pane, 3);
        assert_eq!(
            actions,
            vec![
                "settle_and_reobserve",
                "settle_and_reobserve",
                "settle_and_reobserve",
                "settle_and_reobserve",
                "settle_and_reobserve",
                "settle_and_reobserve",
                "cleared",
            ]
        );
        assert_eq!(enters, 0);

        pane.pop();
        let observations = pane
            .into_iter()
            .chain([(true, false), (false, true)])
            .collect::<Vec<_>>();
        let (actions, enters) = replay_pass_through_repair(&observations, 3);
        assert_eq!(enters, 1);
        assert!(actions.contains(&"enter_resubmit"));
    }

    #[test]
    fn pass_through_repair_catches_a_draft_after_the_305ms_false_clear_regression() {
        // The live regression: a split-pane Codex route logged
        // `outcome=cleared enters_sent=0 elapsed_ms=305` after the pre-settle
        // capture plus two idle-empty observations. The trigger rendered only
        // after that false terminal verdict and remained drafted until the
        // operator pressed Enter. The established 900ms empty window keeps the
        // third empty frame non-terminal, so the next frame repairs the draft.
        let (actions, enters) = replay_pass_through_repair(
            &[
                (false, false), // pre-settle: nothing observed yet
                (false, false), // 150ms: render still has not landed
                (false, false), // 300ms: still empty, not proof of submission
                (true, false),  // 450ms: the strand becomes visible
                (false, true),  // the bare submit key started the turn
            ],
            3,
        );
        assert_eq!(
            actions,
            vec![
                "settle_and_reobserve",
                "settle_and_reobserve",
                "settle_and_reobserve",
                "enter_resubmit",
                "cleared"
            ]
        );
        assert_eq!(enters, 1);
    }

    #[test]
    fn pass_through_repair_does_not_read_an_unrendered_pane_as_cleared() {
        // #runsubmitclaude: the operator-visible regression. `tmux send-keys`
        // returns before the harness TUI has read the bytes, so the first
        // capture shows the pane as it was *before* the trigger arrived. Read
        // as "cleared" that ends the repair in ~1ms and the trigger sits
        // unsubmitted forever. The draft appears on the next observation and
        // one bare submit key lands it.
        let (actions, enters) = replay_pass_through_repair(
            &[
                (false, false), // capture beat the harness render
                (true, false),  // trigger now visible, still unsent
                (false, true),  // bare submit key crossed; the turn is running
            ],
            3,
        );
        assert_eq!(
            actions,
            vec!["settle_and_reobserve", "enter_resubmit", "cleared"]
        );
        assert_eq!(
            enters, 1,
            "an unrendered pane is 'not looked at yet', never proof the submit crossed"
        );
    }

    #[test]
    fn pass_through_repair_resubmits_a_trigger_stranded_on_an_idle_pane() {
        // #runfilesubmit: the operator-visible bug. The trigger stays drafted
        // on an idle pane, the settle window does not clear it, and one bare
        // submit key lands it.
        let (actions, enters) =
            replay_pass_through_repair(&[(true, false), (true, false), (false, true)], 3);
        assert_eq!(
            actions,
            vec!["settle_and_reobserve", "enter_resubmit", "cleared"]
        );
        assert_eq!(enters, 1);
    }

    #[test]
    fn pass_through_repair_treats_a_settling_render_frame_as_success() {
        // A draft sighted before the settle window and gone after it was render
        // lag behind a submit that already crossed — never press a key for it.
        // The window gates both verdicts, so neither pre-settle frame decides.
        let (actions, enters) = replay_pass_through_repair(
            &[
                (true, false),
                (false, false),
                (false, false),
                (false, false),
                (false, false),
                (false, false),
                (false, false),
            ],
            3,
        );
        assert_eq!(
            actions,
            vec![
                "settle_and_reobserve",
                "settle_and_reobserve",
                "settle_and_reobserve",
                "settle_and_reobserve",
                "settle_and_reobserve",
                "settle_and_reobserve",
                "cleared",
            ]
        );
        assert_eq!(enters, 0);
    }

    #[test]
    fn pass_through_repair_never_presses_enter_into_an_active_turn() {
        // A drafted trigger on a mid-turn pane is queued behind that turn, not
        // stranded; a submit key there is input into someone else's turn.
        let (actions, enters) = replay_pass_through_repair(&[(true, true), (true, true)], 3);
        assert_eq!(actions, vec!["settle_and_reobserve", "deferred_pane_busy"]);
        assert_eq!(enters, 0);

        // Busy arriving mid-repair also stops it.
        let (actions, enters) =
            replay_pass_through_repair(&[(true, false), (true, false), (true, true)], 3);
        assert_eq!(
            actions,
            vec![
                "settle_and_reobserve",
                "enter_resubmit",
                "deferred_pane_busy"
            ]
        );
        assert_eq!(enters, 1);
    }

    #[test]
    fn pass_through_repair_stops_pressing_keys_at_the_budget() {
        let stuck = [(true, false); 6];
        let (actions, enters) = replay_pass_through_repair(&stuck, 3);
        assert_eq!(
            actions,
            vec![
                "settle_and_reobserve",
                "enter_resubmit",
                "enter_resubmit",
                "enter_resubmit",
                "exhausted_still_stranded",
            ]
        );
        assert_eq!(
            enters, 3,
            "a pane that never consumes input must not be typed into forever"
        );
    }

    #[test]
    fn pass_through_stranded_draft_max_enter_resubmits_parses_env_value() {
        assert_eq!(
            pass_through_stranded_draft_max_enter_resubmits_from_env_value(Some("5")),
            5
        );
        assert_eq!(
            pass_through_stranded_draft_max_enter_resubmits_from_env_value(Some(" 2 ")),
            2
        );
        assert_eq!(
            pass_through_stranded_draft_max_enter_resubmits_from_env_value(Some("0")),
            PASS_THROUGH_STRANDED_DRAFT_MAX_ENTER_RESUBMITS_DEFAULT
        );
        assert_eq!(
            pass_through_stranded_draft_max_enter_resubmits_from_env_value(None),
            PASS_THROUGH_STRANDED_DRAFT_MAX_ENTER_RESUBMITS_DEFAULT
        );
    }

    fn idle_ready_composer_facts() -> PreDispatchStrandedDraftFacts {
        PreDispatchStrandedDraftFacts {
            pane_captured: true,
            trigger_drafted: true,
            pane_busy: false,
            foreign_draft: false,
            composer_unfocused: false,
        }
    }

    /// `#strandeddraftresubmit`: the operator-reported live shape — an idle,
    /// dispatch-ready composer still holding the trigger from an EARLIER
    /// injection. Route must submit that draft, not append a second trigger to
    /// it.
    #[test]
    fn pre_dispatch_stranded_draft_submits_an_idle_held_trigger() {
        assert_eq!(
            classify_pre_dispatch_stranded_draft_action(idle_ready_composer_facts()),
            PreDispatchStrandedDraftAction::ResubmitStrandedDraft
        );
    }

    /// A capture failure is neither "clear" nor "stranded". Unknown pane state
    /// never authorizes pressing a submit key, and never diverts the normal
    /// dispatch either (`#idlerevisionreactive`).
    #[test]
    fn pre_dispatch_stranded_draft_never_reads_an_unobserved_pane_as_stranded() {
        assert_eq!(
            classify_pre_dispatch_stranded_draft_action(PreDispatchStrandedDraftFacts {
                pane_captured: false,
                trigger_drafted: true,
                pane_busy: false,
                foreign_draft: false,
                composer_unfocused: false,
            }),
            PreDispatchStrandedDraftAction::ObserveUnavailable
        );
    }

    #[test]
    fn pre_dispatch_stranded_draft_defers_a_busy_pane_and_dispatches_a_clear_one() {
        assert_eq!(
            classify_pre_dispatch_stranded_draft_action(PreDispatchStrandedDraftFacts {
                pane_busy: true,
                ..idle_ready_composer_facts()
            }),
            PreDispatchStrandedDraftAction::DeferPaneBusy
        );
        assert_eq!(
            classify_pre_dispatch_stranded_draft_action(PreDispatchStrandedDraftFacts {
                trigger_drafted: false,
                ..idle_ready_composer_facts()
            }),
            PreDispatchStrandedDraftAction::DispatchFresh
        );
    }

    /// `#concatdraftinject`: operator-reported 2026-09-28. A composer holding
    /// `agent-doc tasks/api.md` received `agent-doc /abs/.../tasks/api.md`
    /// appended with no separator, and the harness submitted the single line
    /// `agent-doc tasks/api.mdagent-doc /abs/.../tasks/api.md`. Preflight refused
    /// a path that never existed, and no cycle contract was created.
    ///
    /// `#strandeddraftresubmit` does not cover it: its whole condition is that
    /// the draft holds *this* trigger, and these two triggers differ, so the
    /// concatenating case classified as a clean fresh dispatch.
    #[test]
    fn pre_dispatch_refuses_to_append_a_trigger_to_someone_elses_draft() {
        assert_eq!(
            classify_pre_dispatch_stranded_draft_action(PreDispatchStrandedDraftFacts {
                trigger_drafted: false,
                foreign_draft: true,
                ..idle_ready_composer_facts()
            }),
            PreDispatchStrandedDraftAction::DeferForeignDraft,
            "a draft that is not this trigger must never be appended to"
        );
        assert_eq!(
            PreDispatchStrandedDraftAction::DeferForeignDraft.as_str(),
            "defer_foreign_draft"
        );
        // An empty composer is still the ordinary dispatch.
        assert_eq!(
            classify_pre_dispatch_stranded_draft_action(PreDispatchStrandedDraftFacts {
                trigger_drafted: false,
                foreign_draft: false,
                ..idle_ready_composer_facts()
            }),
            PreDispatchStrandedDraftAction::DispatchFresh
        );
        assert_eq!(
            classify_pre_dispatch_stranded_draft_action(PreDispatchStrandedDraftFacts {
                trigger_drafted: false,
                foreign_draft: true,
                pane_busy: true,
                ..idle_ready_composer_facts()
            }),
            PreDispatchStrandedDraftAction::DeferForeignDraft,
            "a running turn takes the draft and the trigger as one message (#managedipcdraftguard)"
        );
        // The draft that DOES hold this trigger still submits: the foreign-draft
        // state must not swallow the case #strandeddraftresubmit owns.
        assert_eq!(
            classify_pre_dispatch_stranded_draft_action(PreDispatchStrandedDraftFacts {
                foreign_draft: true,
                ..idle_ready_composer_facts()
            }),
            PreDispatchStrandedDraftAction::ResubmitStrandedDraft
        );
    }

    /// `#agentpanelghostdraft`: with Claude's agents panel focused, the cursor
    /// sits below the composer. An empty composer is not a fresh dispatch and a
    /// stranded trigger is not resubmitted: text and `Enter` would reach the
    /// panel. A real foreign draft keeps its own, more specific deferral.
    #[test]
    fn pre_dispatch_defers_while_the_composer_lacks_focus() {
        for trigger_drafted in [false, true] {
            assert_eq!(
                classify_pre_dispatch_stranded_draft_action(PreDispatchStrandedDraftFacts {
                    trigger_drafted,
                    composer_unfocused: true,
                    ..idle_ready_composer_facts()
                }),
                PreDispatchStrandedDraftAction::DeferComposerUnfocused,
                "trigger_drafted={trigger_drafted}"
            );
        }
        assert_eq!(
            classify_pre_dispatch_stranded_draft_action(PreDispatchStrandedDraftFacts {
                trigger_drafted: false,
                foreign_draft: true,
                composer_unfocused: true,
                ..idle_ready_composer_facts()
            }),
            PreDispatchStrandedDraftAction::DeferForeignDraft
        );
        assert_eq!(
            PreDispatchStrandedDraftAction::DeferComposerUnfocused.as_str(),
            "defer_composer_unfocused"
        );
    }

    /// A stranded draft that the route submitted, and whose admission the
    /// controller then projected, is full dispatch-start proof — not the
    /// accepted-only scope a dispatch-only route otherwise reports.
    #[test]
    fn stranded_draft_submission_is_dispatch_start_scope() {
        let proof = RoutedDispatchStartProof::StrandedDraftSubmitted;
        assert!(proof.confirms_dispatch_start());
        assert_eq!(proof.proof_scope_label(), "dispatch_start");
        assert_eq!(proof.dispatch_stage_label(), "stranded_draft_submitted");
        assert!(!proof.is_queued_behind_active_turn());
    }

    #[test]
    fn pre_dispatch_stranded_draft_admission_wait_is_bounded() {
        assert_eq!(
            pre_dispatch_stranded_draft_admission_timeout(false),
            Duration::from_secs(3)
        );
        assert!(
            pre_dispatch_stranded_draft_admission_timeout(false)
                < routed_dispatch_start_timeout_for_binary(Some("claude"), false),
            "the pre-dispatch repair must stay well under the dispatch-start proof budget"
        );
    }

    #[test]
    fn pass_through_stranded_draft_log_line_is_structured() {
        let line = pass_through_stranded_draft_log_line(PassThroughStrandedDraftLogFacts {
            file_display: "tasks/a.md",
            pane: "%25",
            harness_binary: "claude",
            action: PassThroughStrandedDraftAction::EnterResubmit,
            enters_sent: 1,
            elapsed_ms: 312,
            capture_failed: false,
        });
        assert_eq!(
            line,
            "route_pass_through_submit_draft file=tasks/a.md pane=%25 harness=claude outcome=enter_resubmit enters_sent=1 resubmit_required=true elapsed_ms=312 capture_failed=false"
        );
    }

    /// `#ptsubmitmetric`: the `#passthroughsplitprofile` criterion must be
    /// readable off a TERMINAL line.
    ///
    /// `outcome=enter_resubmit` can never appear in a production ops.log —
    /// `EnterResubmit` is non-terminal, the repair loop `continue`s on it, and
    /// only terminal actions are logged. So a criterion phrased as "a nonzero
    /// `outcome=enter_resubmit` rate" is structurally always zero and proves
    /// nothing about how often the single-call send drops.
    #[test]
    fn terminal_repair_line_states_whether_a_resubmit_was_required() {
        for action in [
            PassThroughStrandedDraftAction::Cleared,
            PassThroughStrandedDraftAction::DeferredPaneBusy,
            PassThroughStrandedDraftAction::SettleAndReobserve,
            PassThroughStrandedDraftAction::EnterResubmit,
            PassThroughStrandedDraftAction::ExhaustedStillStranded,
        ] {
            assert_eq!(
                pass_through_stranded_draft_action_is_terminal(action),
                !matches!(
                    action,
                    PassThroughStrandedDraftAction::SettleAndReobserve
                        | PassThroughStrandedDraftAction::EnterResubmit
                ),
                "the two non-terminal actions never reach log_op, which is why \
                 counting outcome=enter_resubmit is structurally always zero"
            );
        }

        // A repair that had to press a bare submit key: the shape the criterion
        // is actually trying to count. It reports `outcome=cleared`, so only the
        // new field distinguishes it from a clean first-try send.
        let repaired = pass_through_stranded_draft_log_line(PassThroughStrandedDraftLogFacts {
            file_display: "tasks/a.md",
            pane: "%25",
            harness_binary: "claude",
            action: PassThroughStrandedDraftAction::Cleared,
            enters_sent: 1,
            elapsed_ms: 306,
            capture_failed: false,
        });
        assert!(repaired.contains("outcome=cleared"), "{repaired}");
        assert!(repaired.contains("resubmit_required=true"), "{repaired}");

        // A clean send reports the same terminal outcome and must be
        // distinguishable from the above.
        let clean = pass_through_stranded_draft_log_line(PassThroughStrandedDraftLogFacts {
            file_display: "tasks/a.md",
            pane: "%25",
            harness_binary: "claude",
            action: PassThroughStrandedDraftAction::Cleared,
            enters_sent: 0,
            elapsed_ms: 153,
            capture_failed: false,
        });
        assert!(clean.contains("outcome=cleared"), "{clean}");
        assert!(clean.contains("resubmit_required=false"), "{clean}");

        // Exhausting the budget is also a resubmit-required repair.
        let exhausted = pass_through_stranded_draft_log_line(PassThroughStrandedDraftLogFacts {
            file_display: "tasks/a.md",
            pane: "%25",
            harness_binary: "claude",
            action: PassThroughStrandedDraftAction::ExhaustedStillStranded,
            enters_sent: 3,
            elapsed_ms: 1200,
            capture_failed: false,
        });
        assert!(exhausted.contains("resubmit_required=true"), "{exhausted}");

        assert!(!pass_through_stranded_draft_resubmit_required(0));
        assert!(pass_through_stranded_draft_resubmit_required(1));
    }

    #[test]
    fn direct_pane_enter_resubmit_retries_at_least_once_per_second() {
        let timeout = direct_pane_submit_acceptance_timeout();
        assert!(
            timeout <= Duration::from_secs(1),
            "visible drafted triggers should earn another submit key at least once/second; timeout={timeout:?}"
        );

        let default_total_ms =
            timeout.as_millis() * u128::from(DIRECT_PANE_MAX_ENTER_RESUBMITS_DEFAULT as u64);
        assert!(
            default_total_ms >= 30_000,
            "default retry budget should preserve a roughly 30s recovery window"
        );
    }

    #[test]
    fn direct_pane_existing_draft_submit_requires_visible_draft_and_profile() {
        assert!(direct_pane_can_enter_existing_draft(
            DirectPaneExistingDraftSubmitFacts {
                profile_allows_pending_draft_enter_resubmit: true,
                trigger_visible: true,
            }
        ));
        assert!(!direct_pane_can_enter_existing_draft(
            DirectPaneExistingDraftSubmitFacts {
                profile_allows_pending_draft_enter_resubmit: false,
                trigger_visible: true,
            }
        ));
        assert!(!direct_pane_can_enter_existing_draft(
            DirectPaneExistingDraftSubmitFacts {
                profile_allows_pending_draft_enter_resubmit: true,
                trigger_visible: false,
            }
        ));
    }

    #[test]
    fn closeout_block_dispatch_prefers_queued_prompt_context() {
        assert_eq!(
            classify_closeout_block_dispatch(CloseoutBlockDispatchFacts {
                recovery_queues_prompt_for_after_closeout: true,
                active_queue_head: Some("existing-head".to_string()),
            }),
            CloseoutBlockDispatchDecision::EnqueuePromptForAfterCloseout
        );
    }

    #[test]
    fn closeout_block_dispatch_waits_on_existing_active_queue() {
        assert_eq!(
            classify_closeout_block_dispatch(CloseoutBlockDispatchFacts {
                recovery_queues_prompt_for_after_closeout: false,
                active_queue_head: Some("queue-head".to_string()),
            }),
            CloseoutBlockDispatchDecision::WaitForActiveQueueHead {
                head: "queue-head".to_string(),
            }
        );
    }

    #[test]
    fn closeout_block_dispatch_fails_closed_without_prompt_or_queue() {
        assert_eq!(
            classify_closeout_block_dispatch(CloseoutBlockDispatchFacts {
                recovery_queues_prompt_for_after_closeout: false,
                active_queue_head: None,
            }),
            CloseoutBlockDispatchDecision::FailClosed
        );
    }

    #[test]
    fn write_applied_closeout_without_a_prompt_or_queue_yields_to_retained_recovery() {
        assert!(retained_recovery_owns_failed_closeout_block(
            RouteCloseoutBlockContext::CapturedFinalizeRecovery,
            &CloseoutBlockDispatchDecision::FailClosed,
        ));
        assert!(!retained_recovery_owns_failed_closeout_block(
            RouteCloseoutBlockContext::OpenEmptyPreflight,
            &CloseoutBlockDispatchDecision::FailClosed,
        ));
        assert!(!retained_recovery_owns_failed_closeout_block(
            RouteCloseoutBlockContext::LiveOwnerTurn,
            &CloseoutBlockDispatchDecision::FailClosed,
        ));
        assert!(!retained_recovery_owns_failed_closeout_block(
            RouteCloseoutBlockContext::CapturedFinalizeRecovery,
            &CloseoutBlockDispatchDecision::WaitForActiveQueueHead {
                head: "queue-head".to_string(),
            },
        ));
    }

    #[test]
    fn closeout_drain_policy_drains_before_plain_editor_trigger() {
        assert_eq!(
            classify_route_closeout_drain_policy(
                ReopenMode::DispatchOnly,
                AuthoritativeActorDispatchIntent::PlainTrigger,
            ),
            RouteCloseoutDrainPolicy::DrainBeforeDispatch,
        );
    }

    #[test]
    fn persisting_operator_run_probes_live_turn_before_the_closeout_wait() {
        // Regression: this exact shape used to enter the closeout drain first,
        // including its 30 second projection wait, before the explicit-send
        // branch could hand the new document edit to the running turn.
        assert_eq!(
            classify_route_closeout_entry_plan(RouteCloseoutEntryFacts {
                mode: ReopenMode::DispatchOnly,
                intent: AuthoritativeActorDispatchIntent::PlainTrigger,
                origin: AuthoritativeActorDispatchOrigin::Operator,
                actor_state: ActorDispatchState::Busy,
                open_cycle: true,
            }),
            RouteCloseoutEntryPlan::ProbeLiveTurnForExplicitSend,
        );
    }

    #[test]
    fn closeout_entry_probe_never_widens_past_live_operator_plain_trigger() {
        let base = RouteCloseoutEntryFacts {
            mode: ReopenMode::DispatchOnly,
            intent: AuthoritativeActorDispatchIntent::PlainTrigger,
            origin: AuthoritativeActorDispatchOrigin::Operator,
            actor_state: ActorDispatchState::Busy,
            open_cycle: true,
        };
        for facts in [
            RouteCloseoutEntryFacts {
                mode: ReopenMode::Managed,
                ..base
            },
            RouteCloseoutEntryFacts {
                intent: AuthoritativeActorDispatchIntent::PromptAware,
                ..base
            },
            RouteCloseoutEntryFacts {
                origin: AuthoritativeActorDispatchOrigin::AutomatedBackground,
                ..base
            },
            RouteCloseoutEntryFacts {
                actor_state: ActorDispatchState::Ready,
                ..base
            },
            RouteCloseoutEntryFacts {
                open_cycle: false,
                ..base
            },
        ] {
            assert_eq!(
                classify_route_closeout_entry_plan(facts),
                RouteCloseoutEntryPlan::DrainBeforeDispatch,
                "facts={facts:?}",
            );
        }
    }

    #[test]
    fn closeout_drain_policy_keeps_managed_prompt_recovery() {
        assert_eq!(
            classify_route_closeout_drain_policy(
                ReopenMode::Managed,
                AuthoritativeActorDispatchIntent::PromptAware,
            ),
            RouteCloseoutDrainPolicy::DrainBeforeDispatch,
        );
    }

    #[test]
    fn direct_pane_submit_policy_passes_plain_trigger_through_once() {
        assert_eq!(
            classify_direct_pane_submit_policy(AuthoritativeActorDispatchIntent::PlainTrigger),
            DirectPaneSubmitPolicy::PassThroughSingleSubmit,
        );
    }

    #[test]
    fn direct_pane_submit_policy_keeps_prompt_acceptance_proof() {
        assert_eq!(
            classify_direct_pane_submit_policy(AuthoritativeActorDispatchIntent::PromptAware),
            DirectPaneSubmitPolicy::ObserveHarnessAcceptance,
        );
    }

    #[test]
    fn plain_trigger_transport_proof_does_not_claim_harness_acceptance() {
        let proof = RoutedDispatchStartProof::TransportSubmittedOnly;
        assert_eq!(proof.dispatch_stage_label(), "transport_submitted");
        assert_eq!(proof.proof_scope_label(), "transport_only");
        assert!(!proof.confirms_dispatch_start());
        assert_eq!(
            decide_dispatch_start_proof(proof, true),
            DispatchStartProofDecision::FailClosedAcceptedOnly,
            "only the explicit plain-trigger policy may terminate at transport submission"
        );
    }

    #[test]
    fn route_closeout_user_outcome_surfaces_unblocker_for_stuck_cycle() {
        // #routedrainnextaction: a stuck `Blocked` closeout recovery decision
        // (captured-response baseline drift / IPC no_ack) must surface the
        // specific recovery command via BlockedWithExactUnblocker instead of
        // the misleading `wait_for_owner_turn_to_drain` (no live owner turn).
        let fields = route_closeout_user_outcome_fields(
            Some("agent-doc finalize /abs/path/session.md"),
            RouteOwnerTurnEvidence::Absent,
        );
        assert!(
            fields.contains("ui_outcome=blocked_with_exact_unblocker"),
            "stuck-cycle decision must surface BlockedWithExactUnblocker, not QueuedBehindOwner: {fields}"
        );
        assert!(
            fields.contains("next_action=follow_unblocker"),
            "stuck-cycle next_action must point at the unblocker: {fields}"
        );
        assert!(
            fields.contains("unblocker=run_recovery_command"),
            "stuck-cycle unblocker must be the short run-recovery action token: {fields}"
        );
        assert!(
            fields.contains("recovery_command=agent-doc finalize /abs/path/session.md"),
            "stuck-cycle must surface the literal recovery command as trailing free text: {fields}"
        );
        assert!(
            !fields.contains("wait_for_owner_turn_to_drain"),
            "stuck-cycle must NOT use the live-owner-turn next_action: {fields}"
        );
    }

    #[test]
    fn route_closeout_user_outcome_keeps_queued_behind_owner_for_genuine_wait() {
        // #routedrainnextaction: a non-Blocked recovery decision (the operator's
        // turn is genuinely running, prompt is queued behind it) keeps the
        // historical QueuedBehindOwner / wait_for_owner_turn_to_drain wording.
        let fields = route_closeout_user_outcome_fields(None, RouteOwnerTurnEvidence::Live);
        assert!(
            fields.contains("ui_outcome=queued_behind_owner"),
            "genuine queue-behind must keep QueuedBehindOwner: {fields}"
        );
        assert!(
            fields.contains("next_action=wait_for_owner_turn_to_drain"),
            "genuine queue-behind must keep the live-owner-turn next_action: {fields}"
        );
    }

    #[test]
    fn route_closeout_user_outcome_blocks_when_owner_turn_is_absent() {
        let fields = route_closeout_user_outcome_fields(None, RouteOwnerTurnEvidence::Absent);
        assert!(
            fields.contains("ui_outcome=blocked_owner_absent"),
            "{fields}"
        );
        assert!(fields.contains("ui_outcome_class=blocked"), "{fields}");
        assert!(!fields.contains("wait_for_owner_turn_to_drain"), "{fields}");
    }

    #[test]
    fn explicit_send_requires_positive_live_owner_evidence() {
        assert_eq!(
            classify_route_explicit_send(1, RouteOwnerTurnEvidence::Live),
            RouteExplicitSendDecision::DeliverToLiveOwner
        );
        assert_eq!(
            classify_route_explicit_send(1, RouteOwnerTurnEvidence::Absent),
            RouteExplicitSendDecision::BlockOwnerAbsent
        );
        assert_eq!(
            classify_route_explicit_send(0, RouteOwnerTurnEvidence::Live),
            RouteExplicitSendDecision::DeferNoExplicitItems
        );
    }

    #[test]
    fn terminal_closeout_projection_releases_routed_dispatch() {
        assert_eq!(
            project_closeout_drain(CloseoutProjectionChange::Terminal),
            CloseoutDrainProjection::DispatchReady
        );
    }

    #[test]
    fn superseded_closeout_projection_releases_routed_dispatch() {
        assert_eq!(
            project_closeout_drain(CloseoutProjectionChange::Superseded),
            CloseoutDrainProjection::DispatchReady
        );
    }

    #[test]
    fn released_owner_projects_one_recovery_effect() {
        assert_eq!(
            project_closeout_drain(CloseoutProjectionChange::OwnerReleased),
            CloseoutDrainProjection::RecoverAfterOwnerRelease
        );
    }

    #[test]
    fn projection_timeout_keeps_dispatch_behind_closeout() {
        assert_eq!(
            project_closeout_drain(CloseoutProjectionChange::TimedOut),
            CloseoutDrainProjection::AwaitingTerminal
        );
    }

    #[test]
    fn coalesced_error_marker_survives_wrapping() {
        let wrapped = format!(
            "project controller command `dispatch` failed: dispatch blocked: {}",
            DISPATCH_COALESCED_IN_FLIGHT_MARKER
        );

        assert!(dispatch_error_is_coalesced(&wrapped));
        assert!(!dispatch_error_is_coalesced(
            "dispatch blocked for x: failed_stage=queue_paused"
        ));
    }

    /// Run Agent Doc during a live Grok turn is steering. A second one
    /// coalesces. A permission prompt and an automated continuation do not.
    #[test]
    fn live_turn_operator_reopen_is_steering_and_pending_requests_coalesce() {
        let grok = "active Grok Build turn";
        assert!(dispatch_blocker_is_live_owner_turn(grok));
        assert!(dispatch_blocker_is_live_owner_turn("active claude turn"));
        assert!(dispatch_blocker_is_live_owner_turn("active codex turn"));
        assert!(dispatch_blocker_is_live_owner_turn("opencode active turn"));
        assert!(!dispatch_blocker_is_live_owner_turn(
            "active permission prompt"
        ));
        assert!(!dispatch_blocker_is_live_owner_turn(
            "codex authentication screen"
        ));
        assert!(!dispatch_blocker_is_live_owner_turn(
            "queued draft in composer"
        ));

        assert_eq!(
            classify_live_turn_operator_dispatch(true, true, false),
            LiveTurnOperatorDispatch::AcceptSteering
        );
        assert_eq!(
            classify_live_turn_operator_dispatch(true, true, true),
            LiveTurnOperatorDispatch::CoalescePendingSteering
        );
        assert_eq!(
            classify_live_turn_operator_dispatch(true, false, false),
            LiveTurnOperatorDispatch::Continue,
            "an automated continuation stays on the actor_turn_busy refusal"
        );
        assert_eq!(
            classify_live_turn_operator_dispatch(false, true, true),
            LiveTurnOperatorDispatch::Continue
        );
    }

    #[test]
    fn recoverable_retry_classifier_matches_only_undelivered_retry_dispatch_refusals() {
        // The operator's 2026-11-04 refusal, as the route sees it (wrapped by the
        // controller client).
        let observed = format!(
            "project controller command `dispatch` failed: dispatch blocked for tasks/sdk/sdk-dev.md: failed_stage=actor_turn_observation_unavailable reason=/bin/tmux command timed out after 250ms receipt_id=5517 {}",
            dispatch_blocked_user_facing_outcome_fields(
                "actor_turn_observation_unavailable",
                "/bin/tmux command timed out after 250ms"
            )
        );
        assert!(dispatch_error_is_recoverable_retry(&observed));

        // A recoverable outcome whose remedy is NOT a plain re-dispatch stays terminal here.
        let churn = format!(
            "dispatch blocked for x.md: failed_stage=queue_paused reason=churn-stop receipt_id=4 {}",
            dispatch_blocked_user_facing_outcome_fields(
                "queue_paused",
                "churn-stop: stale supervisor pid42; needs operator recycle"
            )
        );
        assert!(!dispatch_error_is_recoverable_retry(&churn));

        // Busy / blocked / operator outcomes never auto-retry.
        for (stage, reason) in [
            ("actor_busy_draining", "busy"),
            ("actor_turn_busy", "thinking"),
            (
                "queue_paused",
                "operator paused this queue for manual review",
            ),
        ] {
            let message = format!(
                "dispatch blocked for x.md: failed_stage={stage} reason={reason} receipt_id=1 {}",
                dispatch_blocked_user_facing_outcome_fields(stage, reason)
            );
            assert!(!dispatch_error_is_recoverable_retry(&message), "{stage}");
        }

        // The contract fields alone are not enough: only a `dispatch blocked`
        // refusal is proof that nothing was delivered.
        assert!(!dispatch_error_is_recoverable_retry(
            "dispatch rejected for x.md: ui_outcome_class=recoverable next_action=retry_dispatch"
        ));
        // Tokens must match exactly, not as prefixes.
        assert!(!dispatch_error_is_recoverable_retry(
            "dispatch blocked for x.md: ui_outcome_class=recoverable_later next_action=retry_dispatch_later"
        ));
    }

    #[test]
    fn dispatch_pane_capture_attempt_timeout_doubles_and_caps() {
        let base = Duration::from_millis(250);
        let cap = Duration::from_secs(1);
        assert_eq!(dispatch_pane_capture_attempt_timeout(base, cap, 0), base);
        assert_eq!(dispatch_pane_capture_attempt_timeout(base, cap, 1), base);
        assert_eq!(
            dispatch_pane_capture_attempt_timeout(base, cap, 2),
            Duration::from_millis(500)
        );
        assert_eq!(dispatch_pane_capture_attempt_timeout(base, cap, 3), cap);
        assert_eq!(dispatch_pane_capture_attempt_timeout(base, cap, 64), cap);
        // A cap below the base never shrinks the first read.
        assert_eq!(
            dispatch_pane_capture_attempt_timeout(base, Duration::from_millis(10), 3),
            base
        );
    }

    fn load(load_avg_1m: f64, online_cpus: usize) -> Option<HostLoadSample> {
        Some(HostLoadSample {
            load_avg_1m,
            online_cpus,
        })
    }

    #[test]
    fn dispatch_pane_capture_timing_accumulates_reads_and_keeps_the_last() {
        let mut timing = DispatchPaneCaptureTiming::default();
        timing.record_read(Duration::from_millis(250));
        timing.record_read(Duration::from_millis(40));
        assert_eq!(
            timing,
            DispatchPaneCaptureTiming {
                reads: 2,
                last_read: Duration::from_millis(40),
                elapsed: Duration::from_millis(290),
            }
        );
    }

    #[test]
    fn dispatch_pane_capture_telemetry_fields_name_load_budget_and_measured_cost() {
        let budget = dispatch_pane_capture_budget(
            Duration::from_millis(250),
            Duration::from_secs(1),
            Duration::from_secs(3),
            load(100.0, 32),
        );
        let timing = DispatchPaneCaptureTiming {
            reads: 2,
            last_read: Duration::from_millis(1_200),
            elapsed: Duration::from_millis(1_981),
        };
        assert_eq!(
            dispatch_pane_capture_telemetry_fields(load(100.0, 32), &budget, timing),
            "load_avg_1m=100.00 online_cpus=32 load_scale_permille=3125 base_ms=781 cap_ms=3000 total_ms=3000 reads=2 last_read_ms=1200 elapsed_ms=1981"
        );
        // No sample: the budget is unscaled and the line says the load is unknown.
        let unloaded = dispatch_pane_capture_budget(
            Duration::from_millis(250),
            Duration::from_secs(1),
            Duration::from_secs(3),
            None,
        );
        assert!(
            dispatch_pane_capture_telemetry_fields(None, &unloaded, timing)
                .starts_with("load_avg_1m=unknown online_cpus=unknown load_scale_permille=1000 ")
        );
    }

    #[test]
    fn dispatch_pane_capture_budget_keeps_the_unloaded_shape_on_an_idle_host() {
        let base = Duration::from_millis(250);
        let cap = Duration::from_secs(1);
        let total = Duration::from_secs(3);
        // No sample, an idle host, and exactly one runnable task per core all
        // keep the `#recoverableautoretry` budget unchanged.
        for sample in [
            None,
            load(0.4, 32),
            load(32.0, 32),
            load(f64::NAN, 32),
            load(5.0, 0),
        ] {
            let budget = dispatch_pane_capture_budget(base, cap, total, sample);
            assert_eq!(budget.load_scale_permille, 1_000, "{sample:?}");
            assert_eq!(budget.base, base);
            assert_eq!(budget.cap, cap);
            let reads: Vec<_> = (1..=3)
                .scan(Duration::ZERO, |spent, attempt| {
                    let timeout = budget.attempt_timeout(attempt, *spent)?;
                    *spent += timeout;
                    Some(timeout)
                })
                .collect();
            assert_eq!(reads, vec![base, Duration::from_millis(500), cap]);
        }
    }

    #[test]
    fn dispatch_pane_capture_budget_scales_with_per_core_load_under_a_hard_ceiling() {
        let base = Duration::from_millis(250);
        let cap = Duration::from_secs(1);
        let total = Duration::from_secs(3);

        // Load ~100 on a 32-core host, as reported on 2026-11-05 (3.125 per core).
        let budget = dispatch_pane_capture_budget(base, cap, total, load(100.0, 32));
        assert_eq!(budget.load_scale_permille, 3_125);
        assert_eq!(budget.base, Duration::from_micros(781_250));
        assert_eq!(budget.cap, Duration::from_micros(3_000_000));
        let first = budget.attempt_timeout(1, Duration::ZERO).unwrap();
        let second = budget.attempt_timeout(2, first).unwrap();
        let third = budget.attempt_timeout(3, first + second).unwrap();
        assert_eq!(first, Duration::from_micros(781_250));
        assert_eq!(second, Duration::from_micros(1_562_500));
        // The last read gets what is left of the ceiling, never more.
        assert_eq!(third, Duration::from_micros(656_250));
        assert_eq!(first + second + third, total);
        assert_eq!(budget.attempt_timeout(4, total), None);

        // Load beyond the maximum scale buys nothing more.
        let saturated = dispatch_pane_capture_budget(base, cap, total, load(10_000.0, 32));
        assert_eq!(
            saturated.load_scale_permille,
            DISPATCH_PANE_CAPTURE_MAX_LOAD_SCALE_PERMILLE
        );
        assert_eq!(saturated.base, Duration::from_secs(1));
        assert_eq!(saturated.cap, total);

        // A ceiling below the first unscaled read never shrinks that read.
        let tight =
            dispatch_pane_capture_budget(base, cap, Duration::from_millis(10), load(100.0, 32));
        assert_eq!(tight.total, base);
        assert_eq!(tight.attempt_timeout(1, Duration::ZERO), Some(base));
        assert_eq!(tight.attempt_timeout(2, base), None);
    }

    #[test]
    fn dispatch_blocked_user_facing_outcome_fields_classify_stage_and_reason() {
        // A pane the controller could not read is a retry, never a queue-control unblocker.
        assert_eq!(
            dispatch_blocked_user_facing_outcome_fields(
                "actor_turn_observation_unavailable",
                "/bin/tmux command timed out after 250ms"
            ),
            "ui_outcome_contract=ui-outcome-v1 ui_outcome=pane_observation_unavailable ui_outcome_class=recoverable next_action=retry_dispatch"
        );
        assert!(
            dispatch_blocked_user_facing_outcome_fields("actor_busy_draining", "busy")
                .contains("ui_outcome=queued_behind_owner")
        );
        assert!(
            dispatch_blocked_user_facing_outcome_fields(
                "queue_paused",
                "supervisor_binary_stale pid=42"
            )
            .contains("ui_outcome=recovered_and_retried")
        );
        assert!(
            dispatch_blocked_user_facing_outcome_fields("queue_paused", "typed_component_drift")
                .contains("ui_outcome=real_component_conflict")
        );
        assert!(
            dispatch_blocked_user_facing_outcome_fields("queue_paused", "zero drainable head")
                .contains("ui_outcome=no_drainable_work")
        );
        assert!(
            dispatch_blocked_user_facing_outcome_fields("queue_paused", "manual review")
                .contains("ui_outcome=deferred_for_operator_proof")
        );
        assert_eq!(
            dispatch_blocked_user_facing_outcome_fields("queue_paused", "operator pause"),
            "ui_outcome_contract=ui-outcome-v1 ui_outcome=blocked_with_exact_unblocker ui_outcome_class=blocked next_action=follow_unblocker unblocker=resume_or_clear_queue_control"
        );
    }

    #[test]
    fn disregarded_actor_turn_busy_waits_unless_the_reason_is_a_permission_prompt() {
        let draining = dispatch_blocked_user_facing_outcome_fields("actor_busy_draining", "busy");
        let disregarded = dispatch_blocked_user_facing_outcome_fields_disregarded(
            "actor_turn_busy",
            "thinking",
            true,
        );
        assert_eq!(disregarded, draining);
        assert!(!disregarded.contains("resume_or_clear_queue_control"));
        assert_eq!(
            dispatch_blocked_user_facing_outcome_fields_disregarded(
                "actor_turn_busy",
                "active permission prompt",
                true,
            ),
            dispatch_blocked_user_facing_outcome_fields(
                "actor_turn_busy",
                "active permission prompt"
            )
        );
        assert_eq!(
            dispatch_blocked_user_facing_outcome_fields_disregarded(
                "queue_paused",
                "operator pause",
                true,
            ),
            dispatch_blocked_user_facing_outcome_fields("queue_paused", "operator pause"),
        );
        assert_eq!(
            dispatch_blocked_user_facing_outcome_fields_disregarded(
                "actor_turn_observation_unavailable",
                "tmux command timed out",
                true,
            ),
            dispatch_blocked_user_facing_outcome_fields(
                "actor_turn_observation_unavailable",
                "tmux command timed out"
            ),
        );
        assert_eq!(
            dispatch_blocked_user_facing_outcome_fields_disregarded(
                "actor_turn_busy",
                "thinking",
                false,
            ),
            dispatch_blocked_user_facing_outcome_fields("actor_turn_busy", "thinking"),
        );
    }

    #[test]
    fn history_search_dispatch_requires_the_pane_unblocker_even_when_busy_is_disregarded() {
        for reason in [
            "interactive shell reverse-i-search",
            "interactive shell history search",
        ] {
            for disregard in [false, true] {
                let fields = dispatch_blocked_user_facing_outcome_fields_disregarded(
                    "actor_turn_busy",
                    reason,
                    disregard,
                );
                assert!(
                    fields.contains("ui_outcome=blocked_with_exact_unblocker"),
                    "{fields}"
                );
                assert!(
                    fields.contains("unblocker=cancel_pane_history_search"),
                    "{fields}"
                );
            }
            let hint = dispatch_history_search_recovery_hint("actor_turn_busy", reason).unwrap();
            assert!(hint.contains("Press Escape"), "{hint}");
            assert_eq!(
                dispatch_only_blocker_recovery_hint(DispatchOnlyBlockerRecoveryHintFacts {
                    harness_binary: "codex",
                    reason,
                    file_display: "notes.md",
                }),
                hint
            );
            assert!(dispatch_history_search_recovery_hint("queue_paused", reason).is_none());
        }
    }

    #[test]
    fn dispatch_blocked_proof_fields_use_supplied_io_facts() {
        let head = "abc";
        let trigger = "agent-doc doc.md";

        assert_eq!(
            dispatch_blocked_proof_fields(DispatchBlockedProofFacts {
                stage: "queue_paused",
                reason: "manual review",
                blocked_head: Some(head),
                trigger: Some(trigger),
                disregard_actor_turn_busy: false,
            }),
            format!(
                "ui_outcome_contract=ui-outcome-v1 ui_outcome=deferred_for_operator_proof ui_outcome_class=operator next_action=operator_proof_required blocked_head_bytes=3 blocked_head_sha256=ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad trigger_bytes=16 trigger_sha256={}",
                sha256_hex(trigger)
            )
        );
    }

    fn codex_prompt_line(line: &str) -> bool {
        line.trim_start().starts_with('\u{203a}')
    }

    /// Mirrors `HarnessConfig::claude().is_prompt_line` — `prompt_patterns`
    /// `["❯", "⏵"]` matched either exactly or as a prefix followed by
    /// whitespace, plus the permission-mode footer clause.
    ///
    /// `#runsubmitfirstmatch`: the prefix-plus-whitespace clause is load-bearing
    /// and was missing here. Without it a DRAFTED `❯ <text>` line is not a
    /// prompt line in the mirror but is one in the product, so tests over this
    /// predicate could not see the real "a later prompt line follows the older
    /// occurrence" shape. Keep this faithful, including the U+00A0 Claude
    /// renders between the glyph and the draft.
    fn claude_prompt_line(line: &str) -> bool {
        let stripped = strip_ansi(line);
        let trimmed = stripped.trim();
        ["\u{276f}", "\u{23f5}"].iter().any(|p| {
            trimmed == *p
                || trimmed
                    .strip_prefix(*p)
                    .and_then(|suffix| suffix.chars().next())
                    .is_some_and(char::is_whitespace)
        }) || (trimmed.starts_with("\u{23f5}\u{23f5} ") && trimmed.contains("(shift+tab to cycle)"))
    }

    /// `#cancelturnprompt` (agent-doc-bugs.md, pane %149, 2026-10-11): Cancel
    /// Turn's `C-c` landed while the routed prompt's preflight hook ran, and
    /// Claude Code restored `/agent-doc …/agent-doc-bugs.md` into the composer.
    #[test]
    fn cancelled_trigger_composer_action_withdraws_only_an_idle_exact_trigger() {
        let abs =
            "/agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs.md";
        let rel = "/agent-doc tasks/agent-doc/agent-doc-bugs.md";
        let triggers = [abs, rel];
        assert_eq!(
            cancelled_trigger_composer_action(Some(abs), &triggers, false, false),
            CancelledTriggerComposerAction::WithdrawRestoredTrigger
        );
        assert_eq!(
            cancelled_trigger_composer_action(
                Some(&format!("❯\u{a0}{rel}")),
                &triggers,
                false,
                false
            ),
            CancelledTriggerComposerAction::WithdrawRestoredTrigger,
            "the prompt sigil and padding are not draft text"
        );
        // Fail closed while a route may be typing it or the turn may run.
        assert_eq!(
            cancelled_trigger_composer_action(Some(abs), &triggers, true, false),
            CancelledTriggerComposerAction::Hold
        );
        assert_eq!(
            cancelled_trigger_composer_action(Some(abs), &triggers, false, true),
            CancelledTriggerComposerAction::Hold
        );
        // Anything else is operator input.
        for draft in [
            "please also check sdk.md",
            &format!("{abs} and then stop"),
            "/agent-doc tasks/agent-doc/agent-doc-bugs2.md",
            "/clear",
        ] {
            assert_eq!(
                cancelled_trigger_composer_action(Some(draft), &triggers, false, false),
                CancelledTriggerComposerAction::KeepOperatorDraft,
                "{draft:?} is not agent-doc's trigger"
            );
        }
        assert_eq!(
            cancelled_trigger_composer_action(None, &triggers, false, false),
            CancelledTriggerComposerAction::WaitForRestore
        );
    }

    #[test]
    fn route_trigger_visible_in_current_draft_sees_a_stranded_claude_draft() {
        // #runfilesubmit: verbatim tail of the real pane capture preserved at
        // .agent-doc/logs/route-submit/1786163221429-idle_queue_payload_observation-claude-_25-4b7d177d1f91.txt,
        // taken 429ms after route logged `pass_through_single_submit` +
        // `exit_code=0` for this trigger. The trigger never submitted; it sat
        // in the composer until the operator pressed Enter by hand.
        //
        // Claude separates its prompt glyph from the draft with U+00A0, and
        // always renders the permission-mode footer BELOW the composer. That
        // footer matches `is_prompt_line`, so reading it as "a later prompt"
        // made every stranded Claude draft invisible to this predicate.
        let trigger =
            "agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md";
        let stranded = "\
     View Observations Live @ http://localhost:37777

\u{276f} /clear

────────────────────────────────────────────────────────
\u{276f}\u{a0}agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md

────────────────────────────────────────────────────────
  Opus 5 ~/work/btakita/agent-loop main brian@cachyos-x8664
  \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle)
";
        assert!(
            route_trigger_visible_in_current_draft(stranded, trigger, claude_prompt_line),
            "a Claude trigger still sitting in the composer must be recognized as the current draft"
        );

        // The discrimination this predicate exists for must survive: a fresh
        // empty composer below the trigger still means consumed scrollback.
        let consumed = "\
\u{276f}\u{a0}agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md

  ⎿  preflight complete

────────────────────────────────────────────────────────
\u{276f}
────────────────────────────────────────────────────────
  Opus 5 ~/work/btakita/agent-loop main brian@cachyos-x8664
  \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle)
";
        assert!(
            !route_trigger_visible_in_current_draft(consumed, trigger, claude_prompt_line),
            "an empty composer below the trigger means it was consumed, not stranded"
        );
    }

    #[test]
    fn route_trigger_visible_in_current_draft_answers_for_the_newest_occurrence() {
        // `#runsubmitfirstmatch`: verbatim shape of pane %19 on 2026-09-20 after
        // "Run Agent Doc" on `src/haiven-dev/tasks/contracts.md`. The 11:59
        // consumed trigger and its answer sit inside the same 16-non-empty-line
        // window as the 16:05 stranded draft of the SAME trigger. Answering for
        // the oldest occurrence (a prompt line follows it — the stranded draft
        // itself) reported the composer clear, so `repair_pass_through_stranded_draft`
        // logged `outcome=cleared enters_sent=0` and the operator's prompt was
        // never submitted.
        let trigger =
            "agent-doc /home/brian/work/btakita/agent-loop/src/haiven-dev/tasks/contracts.md";
        let stranded_below_a_consumed_copy = "\
\u{276f}\u{a0}/agent-doc /home/brian/work/btakita/agent-loop/src/haiven-dev/tasks/contracts.md

\u{25cf} Nothing changed in tasks/contracts.md since the last committed cycle (no_changes: true, cycle
  cycle-1789919766828 at committed), so there's no prompt to respond to and I made no edits.

  State as of now: queue inactive, agent:review at 4 items, all gated.

  Edit the document and re-invoke when you want the next cycle.

\u{273b} Brewed for 4s \u{b7} done 11:59 AM

────────────────────────────────────────────────────────
\u{276f}\u{a0}/agent-doc /home/brian/work/btakita/agent-loop/src/haiven-dev/tasks/contracts.md

────────────────────────────────────────────────────────
  Opus 5 ctx:13% ~/…/src/haiven-dev docs/fpe-service-topology-temporal-plan brian@cachyos-x8664
  \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle)
";
        assert!(
            route_trigger_visible_in_current_draft(
                stranded_below_a_consumed_copy,
                trigger,
                claude_prompt_line
            ),
            "the newest occurrence is an unsubmitted draft, so the trigger IS visible"
        );

        // `#autotriggerscrollbackecho` must survive unchanged: when the NEWEST
        // occurrence is itself consumed transcript, the answer is still false.
        let both_consumed = "\
\u{276f}\u{a0}/agent-doc /home/brian/work/btakita/agent-loop/src/haiven-dev/tasks/contracts.md

\u{25cf} first answer

\u{276f}\u{a0}/agent-doc /home/brian/work/btakita/agent-loop/src/haiven-dev/tasks/contracts.md

  \u{23ff}  preflight complete

────────────────────────────────────────────────────────
\u{276f}
────────────────────────────────────────────────────────
  Opus 5 ctx:13% ~/…/src/haiven-dev docs/fpe-service-topology-temporal-plan brian@cachyos-x8664
  \u{23f5}\u{23f5} bypass permissions on (shift+tab to cycle)
";
        assert!(
            !route_trigger_visible_in_current_draft(both_consumed, trigger, claude_prompt_line),
            "an empty composer below the newest occurrence still means consumed scrollback"
        );
    }

    #[test]
    fn route_trigger_visible_in_current_draft_enters_only_current_codex_draft() {
        let trigger = "agent-doc tasks/agent-doc/agent-doc-bugs2.md";

        let drafted = "\
history line
› agent-doc tasks/agent-doc/agent-doc-bugs2.md
gpt-5.4 high · ~/work/btakita/agent-loop · Context 31% used
";
        assert!(
            route_trigger_visible_in_current_draft(drafted, trigger, codex_prompt_line),
            "visible Codex composer draft should be eligible for append-free Enter"
        );

        let accumulated = "\
› agent-doc tasks/agent-doc/agent-doc-bugs2.md agent-doc tasks/agent-doc/agent-doc-bugs2.md
gpt-5.4 high · ~/work/btakita/agent-loop · Context 31% used
";
        assert!(
            route_trigger_visible_in_current_draft(accumulated, trigger, codex_prompt_line),
            "accumulated duplicate drafts must still be treated as current input"
        );

        let stale_scrollback = "\
› agent-doc tasks/agent-doc/agent-doc-bugs2.md
preflight complete
›
";
        assert!(
            !route_trigger_visible_in_current_draft(stale_scrollback, trigger, codex_prompt_line),
            "an idle prompt below the trigger means it is scrollback, not the active draft"
        );

        let interrupted_with_new_draft = "\
╭─────────────────────────────────────────────╮
│ >_ OpenAI Codex (v0.142.0)                  │
╰─────────────────────────────────────────────╯

› agent-doc /home/brian/work/btakita/agent-loop/tasks/professional/sampleportal.md

■ Conversation interrupted - tell the model what to do differently.

› Use /skills to list available skills

gpt-5.5 xhigh · ~/work/btakita/agent-loop · Context 0% used
";
        assert!(
            !route_trigger_visible_in_current_draft(
                interrupted_with_new_draft,
                "agent-doc /home/brian/work/btakita/agent-loop/tasks/professional/sampleportal.md",
                codex_prompt_line,
            ),
            "a cancelled route trigger in scrollback must not receive Enter when a newer composer draft exists"
        );
    }

    #[test]
    fn route_trigger_visible_in_current_draft_handles_wrapped_codex_path() {
        let trigger =
            "agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md";
        let content = "\
› agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-
doc-bugs2.md
gpt-5.4 high · ~/work/btakita/agent-loop · Context 31% used
";

        assert!(
            route_trigger_visible_in_current_draft(content, trigger, codex_prompt_line),
            "wrapped current drafts should be submitted with the profile submit key rather than appended again"
        );
    }

    #[test]
    fn route_trigger_visible_in_current_draft_ignores_codex_blank_padding() {
        let trigger =
            "agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md";
        let content = "\
╭─────────────────────────────────────────────╮
│ >_ OpenAI Codex (v0.141.0)                  │
╰─────────────────────────────────────────────╯

  Tip: Use /side to start a side conversation in a temporary fork without polluting the main thread.


› agent-doc /home/brian/work/btakita/agent-loop/tasks/agent-doc/agent-doc-bugs2.md


  gpt-5.5 xhigh · ~/work/btakita/agent-loop · Context 0% used








";

        assert!(
            route_trigger_visible_in_current_draft(content, trigger, codex_prompt_line),
            "blank-padded Codex composer captures should still expose the current draft for late Enter retry"
        );
    }

    #[test]
    fn route_trigger_visible_in_current_draft_matches_relative_codex_path() {
        let trigger =
            "agent-doc /home/brian/work/btakita/agent-loop/src/sample-app/tasks/sampleorders.md";
        let drafted = "\
› agent-doc tasks/sampleorders.md
gpt-5.5 xhigh · ~/work/btakita/agent-loop/src/sample-app · Context 0% used
";

        assert!(
            route_trigger_visible_in_current_draft(drafted, trigger, codex_prompt_line),
            "a visible relative-path Codex draft for the same target should receive Enter instead of an appended absolute trigger"
        );

        let stale_scrollback = "\
› agent-doc tasks/sampleorders.md
preflight complete
›
";
        assert!(
            !route_trigger_visible_in_current_draft(stale_scrollback, trigger, codex_prompt_line),
            "an idle prompt below an equivalent relative-path draft still proves scrollback"
        );

        let different_target = "\
› agent-doc tasks/sampleportal.md
gpt-5.5 xhigh · ~/work/btakita/agent-loop/src/sample-app · Context 0% used
";
        assert!(
            !route_trigger_visible_in_current_draft(different_target, trigger, codex_prompt_line),
            "relative-path equivalence must not collapse different document names"
        );
    }

    #[test]
    fn operator_reopen_command_kind_is_explicit() {
        assert!(dispatch_command_kind_is_operator_reopen("managed_reopen"));
        assert!(dispatch_command_kind_is_operator_reopen(
            "dispatch_only_reopen"
        ));
        assert!(!dispatch_command_kind_is_operator_reopen(
            "idle_queue_continuation"
        ));
        assert!(!dispatch_command_kind_is_operator_reopen("loop"));
    }

    #[test]
    fn stale_generation_redirect_extracts_retry_generation() {
        let wrapped = format!(
            "project controller command `dispatch` failed: {} retry_generation=42",
            DISPATCH_STALE_GENERATION_REDIRECT_MARKER
        );

        assert_eq!(
            dispatch_error_stale_generation_redirect_target(&wrapped),
            Some(42)
        );
        assert_eq!(
            dispatch_error_stale_generation_redirect_target("stale generation retry_generation=42"),
            None
        );
        assert_eq!(
            dispatch_error_stale_generation_redirect_target(&format!(
                "{} retry_generation=x",
                DISPATCH_STALE_GENERATION_REDIRECT_MARKER
            )),
            None
        );
    }

    #[test]
    fn stale_supervisor_churn_stop_classification_extracts_pid() {
        let reason =
            "churn-stop: head re-injected by stale supervisor pid1368698; needs operator recycle";
        assert!(pause_reason_is_stale_supervisor_churn_stop(reason));
        assert_eq!(
            stale_supervisor_pid_from_pause_reason(reason),
            Some(1368698)
        );

        let marked =
            "dispatch blocked: supervisor_restart_redirect stale_pid=42 failed_stage=queue_paused";
        assert_eq!(stale_queue_pause_pid_from_dispatch_error(marked), Some(42));
        let recovery = stale_queue_pause_recovery_from_dispatch_error(marked).unwrap();
        assert_eq!(recovery.stale_pid, 42);
        assert_eq!(
            recovery.outcome.class,
            DispatchRecoveryOutcomeClass::Recoverable
        );
        assert_eq!(
            recovery.outcome.invariant_id,
            STALE_QUEUE_PAUSE_INVARIANT_ID
        );
        assert_eq!(
            recovery.outcome.proof_marker,
            DISPATCH_SUPERVISOR_RESTART_REDIRECT_MARKER
        );
        assert_eq!(recovery.outcome.next_action, STALE_QUEUE_PAUSE_NEXT_ACTION);
        assert_eq!(
            recovery.outcome.log_fields(),
            "binary_outcome=recoverable invariant=stale_queue_pause proof_marker=supervisor_restart_redirect next_action=restart_supervisor_once_and_retry"
        );

        let legacy =
            "dispatch blocked: failed_stage=queue_paused reason=stale host supervisor pid 9";
        assert_eq!(stale_queue_pause_pid_from_dispatch_error(legacy), Some(9));

        assert_eq!(
            stale_queue_pause_pid_from_dispatch_error("failed_stage=queue_paused reason=operator"),
            None
        );
    }

    #[test]
    fn queue_pause_predates_boot_requires_known_later_boot() {
        assert!(queue_pause_predates_boot(99, Some(100)));
        assert!(!queue_pause_predates_boot(100, Some(100)));
        assert!(!queue_pause_predates_boot(101, Some(100)));
        assert!(!queue_pause_predates_boot(99, None));
    }

    #[test]
    fn spent_preset_pause_ids_are_extracted_from_supported_shapes() {
        assert_eq!(
            spent_preset_id_from_pause_reason("#abc-123 preset head is spent"),
            Some("abc-123".to_string())
        );
        assert_eq!(
            spent_preset_id_from_pause_reason("preset-token item is un-drainable (#review_queue)"),
            Some("review_queue".to_string())
        );
        assert_eq!(spent_preset_id_from_pause_reason("no preset here"), None);
    }
}

#[cfg(test)]
mod stranded_trigger_classification_tests {
    use super::*;

    const TRIGGER: &str = "/agent-doc /repo/tasks/sdk.md";

    /// The live 2026-08-10 report, verbatim: the composer held agent-doc's own
    /// trigger for the document being routed, behind the harness sigil and a
    /// NON-BREAKING space. Calling that "unsent operator input" asks a human to
    /// press Enter on agent-doc's behalf.
    #[test]
    fn agent_docs_own_stranded_trigger_is_not_operator_input() {
        for draft in [
            "\u{276f}\u{a0}/agent-doc /repo/tasks/sdk.md",
            "›\u{a0}/agent-doc /repo/tasks/sdk.md",
        ] {
            assert_eq!(
                StartingPaneBlocker::from_composer_draft_for_trigger(Some(draft), Some(TRIGGER)),
                StartingPaneBlocker::StrandedTrigger
            );
            assert_eq!(
                StartingPaneBlocker::from_composer_draft_for_trigger(Some(draft), Some(TRIGGER))
                    .unblocker(),
                "resubmit_stranded_trigger"
            );
        }
    }

    /// Real operator text stays operator-owned — this is the case the guard
    /// exists for, and widening it would inject over someone's typing.
    #[test]
    fn genuine_operator_input_is_still_operator_input() {
        for draft in ["\u{276f} keep the uv.lock", "\u{276f} why is this failing?"] {
            assert_eq!(
                StartingPaneBlocker::from_composer_draft_for_trigger(Some(draft), Some(TRIGGER)),
                StartingPaneBlocker::OperatorDraft,
                "{draft}"
            );
        }
    }

    /// Run Agent Doc may finish an exact context-clear command that the
    /// operator already composed, but must not submit any surrounding text.
    #[test]
    fn exact_context_clear_draft_has_its_own_recovery_action() {
        for draft in ["\u{276f} /clear", "›\u{a0}/clear"] {
            assert_eq!(
                StartingPaneBlocker::from_composer_draft_for_trigger_and_clear(
                    Some(draft),
                    Some(TRIGGER),
                    Some("/clear"),
                ),
                StartingPaneBlocker::ContextClearDraft,
            );
        }
        assert_eq!(
            StartingPaneBlocker::ContextClearDraft.unblocker(),
            "submit_context_clear_then_reopen",
        );
        for draft in ["\u{276f} /clear after this", "\u{276f} please /clear"] {
            assert_eq!(
                StartingPaneBlocker::from_composer_draft_for_trigger_and_clear(
                    Some(draft),
                    Some(TRIGGER),
                    Some("/clear"),
                ),
                StartingPaneBlocker::OperatorDraft,
                "{draft}",
            );
        }
    }

    /// A draft that CONTAINS the trigger plus operator words must stay
    /// operator-owned: resubmitting would send their words too.
    #[test]
    fn a_trigger_with_operator_text_around_it_stays_operator_input() {
        for draft in [
            "\u{276f} /agent-doc /repo/tasks/sdk.md and also check CI",
            "\u{276f} wait: /agent-doc /repo/tasks/sdk.md",
        ] {
            assert_eq!(
                StartingPaneBlocker::from_composer_draft_for_trigger(Some(draft), Some(TRIGGER)),
                StartingPaneBlocker::OperatorDraft,
                "{draft}"
            );
        }
    }

    /// A trigger for a DIFFERENT document is not this route's stranded
    /// injection, so it must not be resubmitted here.
    #[test]
    fn another_documents_trigger_is_not_this_routes_stranded_trigger() {
        let draft = "\u{276f} /agent-doc /repo/tasks/other.md";
        assert_eq!(
            StartingPaneBlocker::from_composer_draft_for_trigger(Some(draft), Some(TRIGGER)),
            StartingPaneBlocker::OperatorDraft
        );
    }

    /// No draft is still a booting pane, and a caller with no trigger to compare
    /// against keeps the old conservative answer.
    #[test]
    fn absent_draft_and_absent_trigger_keep_prior_behaviour() {
        assert_eq!(
            StartingPaneBlocker::from_composer_draft_for_trigger(None, Some(TRIGGER)),
            StartingPaneBlocker::Booting
        );
        assert_eq!(
            StartingPaneBlocker::from_composer_draft(Some("\u{276f} /agent-doc x.md")),
            StartingPaneBlocker::OperatorDraft
        );
    }
}
