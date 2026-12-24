//! # Module: codex_hook
//!
//! ## Spec
//! - Implements the repo-local Codex hook bridge used by `agent-doc` installs.
//! - Codex `UserPromptSubmit` is handled by `agent-doc-codex-hook-io`; this
//!   module consumes the resulting tracked session state during `Stop`.
//! - `handle_stop()` reads the Codex `Stop` JSON payload from stdin, checks the
//!   tracked document with `session_check::inspect()`, and only intervenes when
//!   the cycle is still open.
//! - On the first intercepted stop, the hook first tries to finish the response
//!   cycle deterministically: validate `last_assistant_message`, replay only a
//!   single-response closeout through `repair`, and run the normal
//!   `git::commit()` boundary.
//! - The same closeout path also self-heals a missed startup when the document
//!   still has unresolved prompt-bearing user edits but no new cycle ever
//!   started, instead of letting Codex exit with an external-only answer.
//! - If another durable keyed owner already holds the exact captured closeout,
//!   the hook follows the controller's reactive cycle projection before it
//!   decides whether recovery is still blocked. A lease is not itself a user-
//!   visible blocker when that owner reaches the terminal state.
//! - If the cycle still cannot be closed automatically, the hook falls back to
//!   a same-turn continuation with instructions to finish recovery/persistence.
//! - If Codex reaches a second `Stop` for the same still-open cycle
//!   (`stop_hook_active = true`), fail closed with `continue=false` instead of
//!   looping forever.
//!
//! ## Agentic Contracts
//! - Hook handling is deterministic and binary-owned; generated Codex hook files
//!   should only shell out to these commands.
//! - Missing project roots, unmatched prompts, or stale session state are all
//!   treated as no-ops.
//! - Hook state is scoped by Codex `session_id`, not globally across documents.
//!
//! ## Evals
//! - `stop_auto_closes_open_cycle_from_last_assistant_message`
//! - `stop_blocks_transcript_shaped_last_assistant_message`
//! - `stop_passes_through_committed_cycle`
//! - `stop_blocks_open_cycle_without_recoverable_response`
//! - `stop_fails_closed_after_one_auto_continue`

use agent_doc_codex_hook_io::{
    SessionState, clear_state_across_roots, load_state_any_with_timeout, parked_session_state,
    project_roots_for, save_state_across_roots, tracking_roots,
};
#[cfg(test)]
use agent_doc_codex_hook_io::{
    UserPromptSubmitInput, apply_user_prompt_submit, load_state, prompt_writeback_debt, save_state,
};
use agent_doc_queue_io::queue_consume;
use agent_doc_turn::codex_stop_continuation::{
    render_prompt_continuation_instruction, render_slash_command_continuation_instruction,
};
#[cfg(test)]
use agent_doc_turn::response_text::prompt_target_from_interruption_reason;
use agent_doc_turn::response_text::{
    first_nonempty_prompt_line, is_active_session_post_commit_drift_interruption,
    is_committed_prompt_diff_interruption,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

mod pending_queue_handoff;
mod subagent_quota;

use pending_queue_handoff::hand_off_pending_queue_at_stop;
pub use subagent_quota::{SubagentQuotaBlockApplied, handle_post_tool_use, handle_subagent_stop};

#[cfg(test)]
use agent_doc_codex_hook_io::project_root_for;

#[derive(Debug, Clone, Deserialize)]
struct StopInput {
    session_id: String,
    turn_id: String,
    cwd: String,
    /// `#stopnullmessage`: Codex sends `null` here when the turn ended on a
    /// tool call with no final assistant text (observed 2026-09-30 after a
    /// `sleep 60`). `#[serde(default)]` covers only an ABSENT field, so the
    /// null failed the whole payload as `parse stop JSON` — a fail-closed stop
    /// with no document, no session and no recovery guidance — and the
    /// `missing_last_assistant_message` path written for exactly this
    /// tool-only stop was unreachable.
    #[serde(default, deserialize_with = "null_as_default")]
    last_assistant_message: String,
    #[serde(default, deserialize_with = "null_as_default")]
    stop_hook_active: bool,
}

fn null_as_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Claude Code's Stop payload. Claude does not expose a turn id, so its guard
/// is deliberately narrower than the Codex recovery hook: it only enforces a
/// clean closeout's already-durable queue-continuation decision.
#[derive(Debug, Clone, Deserialize)]
struct ClaudeStopInput {
    session_id: String,
    cwd: String,
    #[serde(default)]
    stop_hook_active: bool,
    /// Claude Code's session transcript (JSONL). `#stoploopalreadyarmed`: read
    /// to tell whether this turn already scheduled the `/loop` re-entry.
    #[serde(default)]
    transcript_path: Option<String>,
    /// Grok only (it loads this hook from the Claude-format settings file):
    /// why the Stop fired. A genuine turn end is `end_turn`; Grok also fires an
    /// observe-only Stop at session end (`channel_closed` / `shutdown`) whose
    /// decision it ignores. Claude Code sends no `reason`.
    #[serde(default)]
    reason: Option<String>,
    /// Grok's subagent identity (`subagentType`). Grok remaps a subagent's
    /// Stop to `SubagentStop`, so this is defensive: a subagent never owns the
    /// document's queue continuation.
    #[serde(default, rename = "subagentType")]
    subagent_type: Option<String>,
}

impl ClaudeStopInput {
    /// A Stop that is not the owning turn's genuine completion: Grok's
    /// session-end fire, or a subagent's stop. Neither can continue the turn,
    /// so the guard must not consult or mutate continuation state for it.
    fn is_observe_only(&self) -> bool {
        self.reason
            .as_deref()
            .is_some_and(|reason| !reason.trim().is_empty() && reason.trim() != "end_turn")
            || self
                .subagent_type
                .as_deref()
                .is_some_and(|kind| !kind.trim().is_empty())
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct ClaudeStopBlock {
    decision: &'static str,
    reason: String,
}

/// `#stopfeedbacknoterror`: a queue continuation keeps the Claude turn going
/// through `hookSpecificOutput.additionalContext`, not `decision: "block"`.
///
/// Claude Code labels every Stop-hook `decision: "block"` (and every exit-2
/// stderr) as a hook ERROR, so each drained queue item showed the operator
/// "Stop hook error" beside text that said "not an error". Since Claude Code
/// 2.1.163 a Stop hook may return `additionalContext` instead: "Non-error
/// feedback for Claude. The conversation continues so Claude can act on it,
/// but unlike `decision: "block"` it is shown in the transcript as hook
/// feedback rather than a hook error", under the same loop protections
/// (`stop_hook_active` and the consecutive-continuation cap). A continuation is
/// the hook working as designed, so it uses the feedback form. A genuine hook
/// failure still uses [`ClaudeStopBlock`]: that one IS an error.
///
/// Claude-only. The Codex Stop contract (`StopResponse`) is unchanged.
#[derive(Debug, PartialEq, Eq)]
struct ClaudeStopContinuation {
    reason: String,
}

impl ClaudeStopContinuation {
    fn to_hook_output(&self) -> serde_json::Value {
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "Stop",
                "additionalContext": self.reason,
            }
        })
    }
}

/// What the Claude/Grok Stop hook answers for a parsed payload.
///
/// `Allow` may carry a `systemMessage`: Claude Code shows that top-level field
/// to the operator and still ends the turn, because there is no `decision`.
/// `#stophookactiveguard` uses it when the transient-closeout gate releases an
/// unchanged debt set, so the release is visible outside `ops.log`.
#[derive(Debug, PartialEq, Eq)]
enum ClaudeStopAnswer {
    Continue(ClaudeStopContinuation),
    Allow { system_message: Option<String> },
}

impl ClaudeStopAnswer {
    fn allow() -> Self {
        Self::Allow {
            system_message: None,
        }
    }

    fn is_plain_allow(&self) -> bool {
        matches!(
            self,
            Self::Allow {
                system_message: None
            }
        )
    }

    fn to_hook_output(&self) -> serde_json::Value {
        match self {
            Self::Continue(continuation) => continuation.to_hook_output(),
            Self::Allow {
                system_message: None,
            } => serde_json::json!({}),
            Self::Allow {
                system_message: Some(message),
            } => serde_json::json!({ "systemMessage": message }),
        }
    }

    #[cfg(test)]
    fn into_continuation(self) -> Option<ClaudeStopContinuation> {
        match self {
            Self::Continue(continuation) => Some(continuation),
            Self::Allow { .. } => None,
        }
    }
}

/// Semantic outcome of a Codex Stop decision.
///
/// The wire protocol unfortunately spells [`Self::ContinueTurn`] as
/// `decision: "block"`. For a Stop hook that means "create another prompt in
/// this turn", not "reject the turn". Keeping the host spelling out of the
/// domain type prevents healthy continuation from being confused with
/// [`Self::RefuseExit`] in code and makes every model-visible continuation
/// identify itself as non-error feedback.
#[derive(Debug, PartialEq, Eq)]
enum StopResponse {
    /// `P || !D`: persistence is proved, or this thread owns no write debt.
    AllowExit,
    /// `D && !P && C`: write debt exists, is unproved, and a same-turn recovery remains possible.
    ContinueTurn {
        class: StopContinuationClass,
        reason: String,
    },
    /// `D && !P && !C`: unproved write debt exists and this Stop invocation cannot recover it.
    RefuseExit { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopContinuationClass {
    Queue,
    SessionWriteback,
    StatusSync,
    Place,
    Recovery,
}

impl StopContinuationClass {
    fn prefix(self) -> &'static str {
        match self {
            Self::Queue => "Queue continuation, not an error: ",
            Self::SessionWriteback => "Session persistence continuation, not a refusal or error: ",
            Self::StatusSync => "Final status synchronization, not an error: ",
            Self::Place => "Inline place checkpoint, not an error: ",
            Self::Recovery => "Recovery continuation, not a refusal or error: ",
        }
    }
}

impl Serialize for StopResponse {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::AllowExit => serde_json::json!({ "continue": true }).serialize(serializer),
            Self::ContinueTurn { class, reason } => serde_json::json!({
                "decision": "block",
                "reason": format!("{}{reason}", class.prefix()),
            })
            .serialize(serializer),
            Self::RefuseExit { reason } => serde_json::json!({
                "continue": false,
                "stopReason": reason,
            })
            .serialize(serializer),
        }
    }
}

enum StopCloseAttempt {
    Closed,
    QueueDebt {
        reason: String,
    },
    /// The response closeout is already committed, and a later operator edit
    /// to a typed component is intentionally being left for the next cycle.
    /// The Stop hook must end this turn instead of wrapping that refusal as a
    /// recovery prompt that tells the agent to keep working (`#stopnextedit`).
    UnansweredEditPending,
    StillOpen {
        note: String,
    },
    /// Repair retained the exact write under the binary's keyed retry. This is
    /// still an open closeout, but it is not an instruction for the agent to
    /// repair, recapture, or reopen the cycle.
    RepairDeferredToDurableOwner {
        note: String,
    },
    /// Stop durably captured the exact response and proved that a serving
    /// supervisor owns captured-finalize replay. Delivery, editor save,
    /// reconciliation, and commit are background lifecycle work; the hook
    /// reports progress without running any of them synchronously.
    CapturedByBackgroundOwner {
        note: String,
    },
    /// The commit boundary refused only because the captured response was not
    /// yet projected, while a durable owner (retained capture / keyed worker)
    /// holds the intent and commits it on its own delivery edge. Not an agent
    /// action item: the Stop hook continues instead of blocking.
    DeferredToDurableOwner,
    /// `#fixlazilycodex`: the cycle is already committed and the Stop payload
    /// is already materialized in HEAD. The terminal closeout already owns
    /// this exact text, so there is nothing to capture or reopen: an
    /// idempotent no-op, never a fail-closed error.
    AlreadyCommitted,
    NotPossible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DurableOwnerProgressDecision {
    Reinspect,
    ResumeThenReinspect,
    StillPending,
}

/// Policy for an error returned by the final closeout/commit boundary.
///
/// A durable owner can make two different promises. A missing response body is
/// already owned by the retained delivery worker and can be left to that
/// worker directly. An active closeout lease is only a transient snapshot, so
/// Stop must follow the exact cycle's controller projection before deciding
/// whether to resume or surface a blocker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseoutFailureDisposition {
    FailClosed,
    DeferToDurableOwner,
    AwaitDurableOwner,
}

/// Result of the Stop hook's single opportunistic captured-finalize attempt.
///
/// `NeedsOperator` must remain distinct from an ordinary pending retry. Once
/// the exact keyed owner reaches that verdict, telling the agent to keep
/// waiting on the owner is stale and hides the only transition that can
/// unblock the closeout.
#[derive(Debug, PartialEq, Eq)]
enum CapturedFinalizeHookResume {
    Closed,
    Pending,
    NeedsOperator { reason: String },
}

fn durable_owner_progress_decision(
    outcome: agent_doc_closeout_runtime_io::CloseoutCycleWaitOutcome,
) -> DurableOwnerProgressDecision {
    use agent_doc_closeout_runtime_io::CloseoutCycleWaitOutcome;

    match outcome {
        CloseoutCycleWaitOutcome::Terminal | CloseoutCycleWaitOutcome::Superseded => {
            DurableOwnerProgressDecision::Reinspect
        }
        CloseoutCycleWaitOutcome::OwnerReleased => {
            DurableOwnerProgressDecision::ResumeThenReinspect
        }
        CloseoutCycleWaitOutcome::TimedOut => DurableOwnerProgressDecision::StillPending,
    }
}

fn await_durable_owner_progress_with(
    file: &Path,
    cycle_id: &str,
    await_progress: impl FnOnce(
        &Path,
        &str,
    ) -> Result<agent_doc_closeout_runtime_io::CloseoutCycleWaitOutcome>,
) -> Result<DurableOwnerProgressDecision> {
    await_progress(file, cycle_id).map(durable_owner_progress_decision)
}

/// What [`reopen_terminal_cycle_before_stop_capture`] did before capture.
///
/// The function also returns the exact cycle projection it inspected (or the
/// freshly reopened state) so downstream Stop classification never repeats
/// the same potentially blocking projection read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopCaptureReopen {
    /// No terminal predecessor or no replayable payload: capture proceeds on
    /// the existing cycle state unchanged.
    NotNeeded,
    /// A fresh cycle was minted after the committed predecessor.
    Reopened,
    /// The committed predecessor's HEAD already holds the payload verbatim.
    PayloadAlreadyCommitted,
}

/// Whether the terminal-reopen check read the cycle projection, including an
/// authoritative observation that no cycle state exists.
#[derive(Debug, Clone)]
struct StopCycleObservation {
    read: bool,
    cycle: Option<agent_doc_cycle_state_io::CycleState>,
}

impl StopCycleObservation {
    fn not_read() -> Self {
        Self {
            read: false,
            cycle: None,
        }
    }

    fn observed(cycle: Option<agent_doc_cycle_state_io::CycleState>) -> Self {
        Self { read: true, cycle }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StopPaneIdentity {
    Ambient,
    AuthoritativeActor(String),
}

fn stop_pane_identity(
    identity_origin: agent_doc_codex_hook_io::SessionIdentityOrigin,
    actor: Option<&agent_doc_controller::actor::ActorRecord>,
) -> StopPaneIdentity {
    if identity_origin != agent_doc_codex_hook_io::SessionIdentityOrigin::HarnessHook {
        return StopPaneIdentity::Ambient;
    }
    match actor {
        Some(actor) if actor.state != agent_doc_controller::actor::ActorState::Closed => {
            StopPaneIdentity::AuthoritativeActor(actor.pane_id.clone())
        }
        _ => StopPaneIdentity::Ambient,
    }
}

/// Inner wall-clock budget for one Codex Stop hook invocation.
///
/// The route-owned supervisor owns long-lived closeout retries. A hook is an
/// interactive status gate and must return a valid fail-closed response before
/// the harness's outer timeout can discard its output.
pub const STOP_HOOK_BUDGET_SECS: u64 = 45;
/// Leave most of the Stop hook's budget for authoritative document inspection
/// and a fail-closed response when SQLite is contended by a concurrent closeout.
const STOP_HOOK_STATE_DB_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const STOP_HOOK_BUDGET_ENV: &str = "AGENT_DOC_CODEX_STOP_HOOK_BUDGET_SECS";
/// Deadline source for one Stop hook invocation (`#stophookdeadlineflake`).
///
/// Unset (production): the [`STOP_HOOK_BUDGET_SECS`] wall-clock budget, so the
/// hook answers before the harness's outer timeout. `worker_completion`: no
/// wall-clock deadline; the hook waits for the worker's actual completion
/// event. Integration tests that assert what the hook DOES (replay, resume,
/// commit) select it, because racing real closeout work against a fixed timer
/// made their outcome depend on machine load: at load average ~100 the same
/// fixture took 37-42s in one phase and failed closed on the 45s budget. The
/// budget's own behaviour is covered deterministically by the unit tests below
/// with an injected task.
const STOP_HOOK_DEADLINE_ENV: &str = "AGENT_DOC_CODEX_STOP_HOOK_DEADLINE";
const STOP_HOOK_DEADLINE_WORKER_COMPLETION: &str = "worker_completion";
#[cfg(test)]
const STOP_HOOK_TEST_DELAY_MS_ENV: &str = "AGENT_DOC_CODEX_STOP_HOOK_TEST_DELAY_MS";

struct StopHookRun {
    response: StopResponse,
    timed_out: bool,
}

/// `#codexstopbudgetblind`: where one Stop hook invocation spent its budget.
///
/// The hook already had a phase timer, but it was called from three places
/// inside `attempt_stop_closeout` and nowhere else — so every document
/// resolution before those points, and the whole of `apply_stop` around them,
/// was attributed to nothing. A hook that blew its 45s budget therefore failed
/// closed while emitting no timing at all: a search of every log on the dogfood
/// machine returned zero `codex_stop.` perf lines despite live overruns.
///
/// The ledger is shared with the worker thread rather than owned by it, because
/// the timing is only interesting in exactly the case where the worker has NOT
/// returned. Rust threads cannot be cancelled, so on timeout the main thread
/// reads what the still-running worker has recorded so far and names the phase
/// it is stuck in.
#[derive(Default)]
struct StopPhaseLedgerInner {
    completed: Vec<(String, u128)>,
    current: Option<(String, std::time::Instant)>,
}

#[derive(Clone, Default)]
struct StopPhaseLedger(std::sync::Arc<std::sync::Mutex<StopPhaseLedgerInner>>);

impl StopPhaseLedger {
    fn enter(&self, phase: &str) {
        let mut inner = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if let Some((name, started)) = inner.current.take() {
            let elapsed = started.elapsed().as_millis();
            inner.completed.push((name, elapsed));
        }
        inner.current = Some((phase.to_string(), std::time::Instant::now()));
    }

    /// Render `phase=ms` for every completed phase, then the phase still
    /// running and how long it has been running. Never panics on a poisoned
    /// lock: a diagnostic that disappears when something else went wrong is
    /// worthless precisely when it is needed.
    fn render(&self) -> String {
        let inner = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let mut parts: Vec<String> = inner
            .completed
            .iter()
            .map(|(phase, ms)| format!("{phase}={ms}ms"))
            .collect();
        if let Some((phase, started)) = inner.current.as_ref() {
            parts.push(format!(
                "{phase}=RUNNING_{}ms",
                started.elapsed().as_millis()
            ));
        }
        if parts.is_empty() {
            "none recorded".to_string()
        } else {
            parts.join(" ")
        }
    }
}

thread_local! {
    static STOP_PHASE_LEDGER: std::cell::RefCell<Option<StopPhaseLedger>> =
        const { std::cell::RefCell::new(None) };
}

/// Record that the Stop hook has entered `phase`. A no-op outside the worker
/// thread, so call sites need no plumbing and tests need no setup.
fn stop_phase(phase: &str) {
    STOP_PHASE_LEDGER.with(|ledger| {
        if let Some(ledger) = ledger.borrow().as_ref() {
            ledger.enter(phase);
        }
    });
}

fn stop_hook_deadline() -> Option<std::time::Duration> {
    resolve_stop_hook_deadline(
        std::env::var(STOP_HOOK_DEADLINE_ENV).ok().as_deref(),
        std::env::var(STOP_HOOK_BUDGET_ENV).ok().as_deref(),
    )
}

/// `None` means "wait for the worker's completion event" (no wall-clock
/// deadline); otherwise the wall-clock budget.
fn resolve_stop_hook_deadline(
    mode: Option<&str>,
    budget_raw: Option<&str>,
) -> Option<std::time::Duration> {
    if mode.map(str::trim) == Some(STOP_HOOK_DEADLINE_WORKER_COMPLETION) {
        None
    } else {
        Some(resolve_stop_hook_budget(budget_raw))
    }
}

fn resolve_stop_hook_budget(raw: Option<&str>) -> std::time::Duration {
    let secs = raw
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(STOP_HOOK_BUDGET_SECS);
    std::time::Duration::from_secs(secs)
}

pub fn handle_stop() -> Result<Option<SubagentQuotaBlockApplied>> {
    let read = read_stdin_payload();
    let quota = match &read {
        Ok(payload) => subagent_quota::observe_payload(payload).unwrap_or_else(|err| {
            eprintln!(
                "[agent-doc] subagent-end claim preservation failed: {err:#}. The stop is still allowed."
            );
            None
        }),
        Err(_) => None,
    };
    let run = match read
        .and_then(|payload| serde_json::from_str::<StopInput>(&payload).context("parse stop JSON"))
        .and_then(|input| apply_stop_within_budget(input, stop_hook_deadline()))
    {
        Ok(run) => run,
        Err(err) => StopHookRun {
            response: StopResponse::RefuseExit {
                reason: format!("agent-doc Stop hook failed closed: {err}"),
            },
            timed_out: false,
        },
    };
    println!("{}", serde_json::to_string(&run.response)?);
    if run.timed_out {
        // Rust threads cannot be cancelled. A timed-out recovery worker may
        // still own long-running IO, so returning from this function alone can
        // leave the hook process alive until the harness kills it and discards
        // the response. Flush the valid fail-closed response, then terminate
        // the hook process without waiting for that detached worker.
        use std::io::Write as _;
        std::io::stdout()
            .flush()
            .context("flush timed-out Codex Stop response")?;
        std::process::exit(0);
    }
    Ok(quota)
}

/// Claude Code Stop boundary for a completed queue item.
///
/// The ordinary Claude Stop hook was previously cosmetic (`turn-status idle`),
/// leaving the model free to emit a final answer after `session-check` had
/// durably proven another drainable queue head. Bindings are exact-session
/// scoped so an unrelated Claude conversation can never inherit this work.
pub fn handle_claude_stop() -> Result<Option<SubagentQuotaBlockApplied>> {
    // Read stdin exactly once; `claude_stop_response` owns every decision made
    // from it, so the tests exercise the same function the hook does.
    let payload = read_stdin_payload().ok();
    let stop_hook_active = claude_stop_payload_active(payload.as_deref());
    let run =
        run_claude_stop_within_budget(claude_stop_hook_deadline(), stop_hook_active, move || {
            claude_stop_response_with_quota(payload.as_deref())
        })?;
    println!("{}", serde_json::to_string(&run.response)?);
    if run.timed_out {
        // `#claudestopbudget`: as in `handle_stop`, the still-running worker
        // cannot be cancelled. Flush the answer and end the process so
        // Claude Code reads it instead of cancelling a hook that is still alive.
        use std::io::Write as _;
        std::io::stdout()
            .flush()
            .context("flush timed-out Claude Stop response")?;
        std::process::exit(0);
    }
    Ok(run.quota)
}

/// `#claudestopbudget`: inner wall-clock budget for one Claude/Grok Stop hook.
///
/// The installed entry gives the hook `CLAUDE_STOP_HOOK_TIMEOUT_SECS` (15s).
/// On expiry Claude Code cancels the hook and DISCARDS its output, so the turn
/// ends with no refusal and no notice at all. On haiven-dev
/// `tasks/sdk/sdk-dev.md` (2026-11-23, a project controller answering nothing
/// inside 5s) six of twelve turn ends were such cancellations, each leaving up
/// to 22 `📥` rows live without a word. The binary answers first, from what it
/// can still prove, and leaves the harness the rest of its timeout.
pub const CLAUDE_STOP_HOOK_BUDGET_SECS: u64 = 11;
const CLAUDE_STOP_HOOK_BUDGET_ENV: &str = "AGENT_DOC_CLAUDE_STOP_HOOK_BUDGET_SECS";
/// How many `📥` rows a budget answer names before summarising the rest.
const CLAUDE_STOP_BUDGET_ROW_LIMIT: usize = 25;
/// How much of one row a budget answer quotes.
const CLAUDE_STOP_BUDGET_ROW_CHARS: usize = 160;

/// `None` when the Stop tests select `worker_completion` (the same opt-in as
/// the Codex Stop hook, `#stophookdeadlineflake`); otherwise the budget.
fn claude_stop_hook_deadline() -> Option<std::time::Duration> {
    let mode = std::env::var(STOP_HOOK_DEADLINE_ENV).ok();
    if mode.as_deref().map(str::trim) == Some(STOP_HOOK_DEADLINE_WORKER_COMPLETION) {
        return None;
    }
    Some(resolve_claude_stop_hook_budget(
        std::env::var(CLAUDE_STOP_HOOK_BUDGET_ENV).ok().as_deref(),
    ))
}

fn resolve_claude_stop_hook_budget(raw: Option<&str>) -> std::time::Duration {
    let secs = raw
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(CLAUDE_STOP_HOOK_BUDGET_SECS);
    std::time::Duration::from_secs(secs)
}

/// `stop_hook_active` from a raw Claude Stop payload; `false` when the payload
/// is missing or not JSON (the inner function allows those anyway).
fn claude_stop_payload_active(payload: Option<&str>) -> bool {
    payload
        .and_then(|payload| serde_json::from_str::<serde_json::Value>(payload).ok())
        .and_then(|envelope| envelope.get("stop_hook_active")?.as_bool())
        .unwrap_or(false)
}

struct ClaudeStopHookRun {
    response: serde_json::Value,
    quota: Option<SubagentQuotaBlockApplied>,
    timed_out: bool,
}

/// What the Claude Stop worker had established when its budget ran out.
#[derive(Clone, Default)]
struct ClaudeStopProgress(std::sync::Arc<std::sync::Mutex<Option<PathBuf>>>);

impl ClaudeStopProgress {
    fn document(&self) -> Option<PathBuf> {
        self.0.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }
}

thread_local! {
    static CLAUDE_STOP_PROGRESS: std::cell::RefCell<Option<ClaudeStopProgress>> =
        const { std::cell::RefCell::new(None) };
}

/// Record the session document this Stop resolved, so a budget answer can
/// name its pending rows. A no-op outside the budgeted worker thread.
fn note_claude_stop_document(file: &Path) {
    CLAUDE_STOP_PROGRESS.with(|progress| {
        if let Some(progress) = progress.borrow().as_ref() {
            *progress.0.lock().unwrap_or_else(|err| err.into_inner()) = Some(file.to_path_buf());
        }
    });
}

/// Run one Claude Stop decision under `budget` (`#claudestopbudget`).
///
/// `None` waits for the decision. On expiry the answer comes from
/// [`claude_stop_budget_answer`] instead, so the turn never ends on a
/// cancelled hook with no output.
fn run_claude_stop_within_budget<F>(
    budget: Option<std::time::Duration>,
    stop_hook_active: bool,
    task: F,
) -> Result<ClaudeStopHookRun>
where
    F: FnOnce() -> Result<(serde_json::Value, Option<SubagentQuotaBlockApplied>)> + Send + 'static,
{
    let Some(budget) = budget else {
        let (response, quota) = task()?;
        return Ok(ClaudeStopHookRun {
            response,
            quota,
            timed_out: false,
        });
    };
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let ledger = StopPhaseLedger::default();
    let progress = ClaudeStopProgress::default();
    let (worker_ledger, worker_progress) = (ledger.clone(), progress.clone());
    std::thread::Builder::new()
        .name("agent-doc-claude-stop".to_string())
        .spawn(move || {
            STOP_PHASE_LEDGER.with(|slot| *slot.borrow_mut() = Some(worker_ledger));
            CLAUDE_STOP_PROGRESS.with(|slot| *slot.borrow_mut() = Some(worker_progress));
            let _ = sender.send(task());
        })
        .context("spawn Claude Stop hook worker")?;
    match receiver.recv_timeout(budget) {
        Ok(result) => {
            let (response, quota) = result?;
            Ok(ClaudeStopHookRun {
                response,
                quota,
                timed_out: false,
            })
        }
        Err(err) => {
            let why = match err {
                std::sync::mpsc::RecvTimeoutError::Timeout => format!(
                    "it ran past its {}s budget (phases: {})",
                    budget.as_secs(),
                    ledger.render()
                ),
                std::sync::mpsc::RecvTimeoutError::Disconnected => {
                    "its worker ended without an answer".to_string()
                }
            };
            let answer =
                claude_stop_budget_answer(stop_hook_active, progress.document().as_deref(), &why);
            Ok(ClaudeStopHookRun {
                response: answer.to_hook_output(),
                quota: None,
                timed_out: true,
            })
        }
    }
}

/// The live `📥` rows the on-disk copy of `file` still lists, read without the
/// project controller (`#claudestopbudget`). Gated rows (operator-owned,
/// blocked, schedule-held, queue-held) are left out, as the full gate leaves
/// them out.
fn pending_rows_on_disk(file: &Path) -> Result<Vec<String>> {
    // A pure observation: no authority record, no controller round trip.
    let content =
        agent_doc_document_realtime_io::peek_disk_document_content(file, "claude_stop_budget")?;
    let evidence = agent_doc_queue::transient_closeout::CloseoutEvidence {
        document: Some(file.display().to_string()),
        ..Default::default()
    };
    Ok(
        agent_doc_queue::transient_closeout::assess_transient_closeout(&content, &evidence)?
            .debts
            .into_iter()
            .filter(|debt| {
                debt.marker == agent_doc_document::queue_projection::QueueLifecycleMarker::Pending
            })
            .map(|debt| debt.row)
            .collect(),
    )
}

/// One bullet per row, each quoted to a bounded length, capped in count.
fn render_pending_rows(rows: &[String]) -> String {
    let mut out = String::new();
    for row in rows.iter().take(CLAUDE_STOP_BUDGET_ROW_LIMIT) {
        let quoted: String = row.chars().take(CLAUDE_STOP_BUDGET_ROW_CHARS).collect();
        let ellipsis = if row.chars().count() > CLAUDE_STOP_BUDGET_ROW_CHARS {
            "…"
        } else {
            ""
        };
        out.push_str(&format!("\n- {quoted}{ellipsis}"));
    }
    if rows.len() > CLAUDE_STOP_BUDGET_ROW_LIMIT {
        out.push_str(&format!(
            "\n- …and {} more",
            rows.len() - CLAUDE_STOP_BUDGET_ROW_LIMIT
        ));
    }
    out
}

/// `#claudestopbudget`: the answer when the Stop check could not finish.
///
/// A turn-first Stop whose document still lists `📥` rows keeps the turn going
/// once, naming the rows, so the agent dispatches them instead of ending over
/// them. A recursive Stop (or no pending row) ends the turn with a
/// `systemMessage` naming each row left and why, never in silence.
fn claude_stop_budget_answer(
    stop_hook_active: bool,
    document: Option<&Path>,
    why: &str,
) -> ClaudeStopAnswer {
    let Some(file) = document else {
        return ClaudeStopAnswer::Allow {
            system_message: Some(format!(
                "agent-doc ended this turn without finishing its Stop-hook queue check: {why}, before it resolved this session's document, so pending rows could not be named (#claudestopbudget). Run `agent-doc session-check <FILE>` once the project controller answers."
            )),
        };
    };
    let rows = pending_rows_on_disk(file);
    let action = match &rows {
        Ok(rows) if !rows.is_empty() && !stop_hook_active => "continue_turn",
        _ => "allow_final_answer",
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "claude_stop_budget_exceeded why={:?} pending_rows={} stop_hook_active={stop_hook_active} action={action} (#claudestopbudget)",
            why,
            rows.as_ref().map_or_else(
                |err| format!("unreadable:{err:#}"),
                |rows| rows.len().to_string()
            ),
        ),
    );
    let display = file.display();
    match rows {
        Ok(rows) if !rows.is_empty() && !stop_hook_active => {
            ClaudeStopAnswer::Continue(ClaudeStopContinuation {
                reason: format!(
                    "agent-doc's Stop check did not finish: {why} (#claudestopbudget). It cannot prove this turn may end. The on-disk copy of {display} still lists {} pending 📥 row(s):{}\nDispatch each drainable row now: `agent-doc queue pool {display}` prints the refill with each row's claim, brief, and start commands; answer a row inline when it needs no worker. If a row cannot move in this turn, name it and why in the final answer. Do not send the final answer yet.",
                    rows.len(),
                    render_pending_rows(&rows),
                ),
            })
        }
        Ok(rows) if !rows.is_empty() => ClaudeStopAnswer::Allow {
            system_message: Some(format!(
                "agent-doc ended this turn with {} pending 📥 row(s) in {display} still live, because its Stop check did not finish again: {why} (#claudestopbudget). The rows stay live for the next turn; the route supervisor's idle-queue watch continues the queue, and `agent-doc queue pool {display}` prints the refill:{}",
                rows.len(),
                render_pending_rows(&rows),
            )),
        },
        Ok(_) => ClaudeStopAnswer::Allow {
            system_message: Some(format!(
                "agent-doc ended this turn without finishing its Stop-hook queue check: {why} (#claudestopbudget). The on-disk copy of {display} lists no pending 📥 row. If this turn owed a queue transition, run `agent-doc session-check {display}` once the project controller answers."
            )),
        },
        Err(err) => ClaudeStopAnswer::Allow {
            system_message: Some(format!(
                "agent-doc ended this turn without finishing its Stop-hook queue check: {why}, and could not read {display} to name its pending rows: {err:#} (#claudestopbudget). Run `agent-doc session-check {display}` once the project controller answers."
            )),
        },
    }
}

/// The JSON the Claude Stop hook prints for `payload`.
///
/// Every path that can refuse a final answer has to be bounded, and this
/// function is where that is decided:
///
/// * the continuation guard is bounded by the run-keyed request ledger
///   (`apply_claude_stop`);
/// * the `#transientcloseout` gate is bounded by `stop_hook_active` plus the
///   durable record of its previous refusal (`#stophookactiveguard`): a
///   recursive Stop over an unchanged debt set ends the turn only when no
///   refused row is `📥`, `🚧`, `⚠️🚧`, or `☑️`. The hook finishes a
///   mechanical `☑️` (response written, row struck) before that decision;
///   a `☑️` that is still visible keeps refusing, and so do the other three;
/// * a hook error is bounded by `stop_hook_active` — errors here are
///   overwhelmingly persistent (an unreadable document, a refused authority
///   resolve, a state ledger that will not open), so re-blocking re-runs the
///   same failing check against the same inputs forever. This was the one path
///   through the hook that never consulted it;
/// * a payload that is not JSON at all cannot carry `stop_hook_active`, so a
///   refusal there could never be bounded — and there is nothing to bound it
///   FOR: with no parseable envelope there is no session, no document, and no
///   continuation to protect. A refusal issued on no evidence about a document
///   is just an unbounded loop.
///
/// Modelled in `formal/tla/StopHookContinuation.tla`.
#[cfg(test)]
fn claude_stop_response(payload: Option<&str>) -> Result<serde_json::Value> {
    claude_stop_response_with_quota(payload).map(|(response, _)| response)
}

/// The JSON the Claude Stop hook prints, plus a worker quota block or exact
/// generation freeze recorded from this same payload when it is a subagent
/// end (`#workerquotaautodetect`).
///
/// Grok remaps a Stop hook to `SubagentStop` inside a subagent, so this path
/// records the claim preservation before the observe-only return. It does not change a
/// parent turn's continuation decision, and it never answers `decision: "block"`.
fn claude_stop_response_with_quota(
    payload: Option<&str>,
) -> Result<(serde_json::Value, Option<SubagentQuotaBlockApplied>)> {
    let envelope =
        payload.and_then(|payload| serde_json::from_str::<serde_json::Value>(payload).ok());
    let Some(envelope) = envelope else {
        eprintln!(
            "[agent-doc] Claude Stop hook received a payload that is not JSON; it names no \
             session or document, so there is no queue continuation to check. Allowing the \
             final answer."
        );
        return Ok((serde_json::json!({}), None));
    };
    let quota = subagent_quota::observe_value(&envelope).unwrap_or_else(|err| {
        eprintln!(
            "[agent-doc] subagent-end claim preservation failed: {err:#}. The stop is still allowed."
        );
        None
    });
    let stop_hook_active = envelope
        .get("stop_hook_active")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    let (response, quota) = match serde_json::from_value::<ClaudeStopInput>(envelope)
        .context("parse Claude Stop JSON")
        .and_then(|input| claude_stop_answer(&input))
    {
        Ok(answer) => (answer.to_hook_output(), quota),
        // Failing closed is right the FIRST time: the operator needs to hear
        // that the continuation check could not run. Repeating it is not.
        Err(err) if stop_hook_active => {
            eprintln!(
                "[agent-doc] Claude Stop hook failed again while checking queue continuation: \
                 {err:#}. Already blocked once for this stop; allowing the final answer so the \
                 failure is reported instead of looped."
            );
            (serde_json::json!({}), quota)
        }
        // A controller that misses its RPC deadline is
        // busy (an install recycle, a slow closeout, a saturated host), not
        // proof that this turn owes a continuation. Blocking here forbade the
        // final answer on a turn whose response had committed (sdk-dev.md,
        // 2026-11-22, `timed out after 5.0s waiting for project controller
        // response` while the controller served a 160 s commit). Allow the
        // answer and tell the operator the check was skipped; the route
        // supervisor's idle-queue watch still owns queue continuation.
        Err(err) if claude_stop_error_is_controller_busy(&err) => {
            eprintln!(
                "[agent-doc] Claude Stop hook could not finish the queue-continuation check because \
                 the project controller was busy: {err:#}. Allowing the final answer."
            );
            (claude_stop_controller_busy_output(&err), quota)
        }
        Err(err) => (
            serde_json::to_value(ClaudeStopBlock {
                decision: "block",
                reason: format!(
                    "agent-doc Claude Stop hook failed closed while checking queue continuation: {err:#}. Do not send the final answer; report this hook failure to the operator."
                ),
            })?,
            quota,
        ),
    };
    if response.as_object().is_some_and(|map| map.is_empty())
        && let Some(applied) = quota.as_ref()
    {
        return Ok((subagent_quota::announced_hook_output(applied), quota));
    }
    Ok((response, quota))
}

/// The error is only a project-controller RPC deadline
/// (anywhere in its chain), so it says the controller is slow, not that the
/// document owes anything.
fn claude_stop_error_is_controller_busy(err: &anyhow::Error) -> bool {
    agent_doc_cycle_state_io::post_commit_error::is_controller_deadline(err)
}

/// The degraded Stop answer for a busy controller:
/// no `decision`, so the turn ends, plus a `systemMessage` so the skipped
/// check is visible to the operator instead of silent.
fn claude_stop_controller_busy_message(err: &anyhow::Error) -> String {
    let mut message = format!(
        "agent-doc skipped the Stop-hook queue-continuation check: the project controller was too busy to answer ({}). The final answer was allowed instead of blocked; the route supervisor's idle-queue watch still continues the queue. If this turn owed a queue transition, run `agent-doc session-check <FILE>` once the controller answers.",
        format!("{err:#}").replace('\n', " ")
    );
    // `#claudestopbudget`: name the rows this turn ended over, from disk,
    // rather than only "a queue transition" the operator has to go find.
    let noted = CLAUDE_STOP_PROGRESS.with(|progress| {
        progress
            .borrow()
            .as_ref()
            .and_then(ClaudeStopProgress::document)
    });
    if let Some(file) = noted
        && let Ok(rows) = pending_rows_on_disk(&file)
        && !rows.is_empty()
    {
        message.push_str(&format!(
            " The on-disk copy of {} still lists {} pending 📥 row(s), left live:{}",
            file.display(),
            rows.len(),
            render_pending_rows(&rows)
        ));
    }
    message
}

fn claude_stop_controller_busy_output(err: &anyhow::Error) -> serde_json::Value {
    ClaudeStopAnswer::Allow {
        system_message: Some(claude_stop_controller_busy_message(err)),
    }
    .to_hook_output()
}

fn claude_stop_answer(input: &ClaudeStopInput) -> Result<ClaudeStopAnswer> {
    if input.is_observe_only() {
        return Ok(ClaudeStopAnswer::allow());
    }
    claude_stop_answer_with_drain_readiness(
        input,
        agent_doc_controller_io::project_controller::supervisor_drain_readiness_for_doc,
    )
}

/// [`claude_stop_answer`] reduced to the continuation, for tests that only
/// care whether the turn is held open.
#[cfg(test)]
fn apply_claude_stop(input: &ClaudeStopInput) -> Result<Option<ClaudeStopContinuation>> {
    claude_stop_answer(input).map(ClaudeStopAnswer::into_continuation)
}

/// [`claude_stop_answer_with_drain_readiness`] reduced to the continuation.
#[cfg(test)]
fn apply_claude_stop_with_drain_readiness(
    input: &ClaudeStopInput,
    drain_readiness: impl Fn(&Path) -> agent_doc_controller::status::SupervisorDrainReadiness,
) -> Result<Option<ClaudeStopContinuation>> {
    claude_stop_answer_with_drain_readiness(input, drain_readiness)
        .map(ClaudeStopAnswer::into_continuation)
}

/// Whether a previous queue handoff to the supervisor is still undrained.
fn supervisor_handoff_overdue(file: &Path) -> bool {
    match current_document_content(file, "claude_stop_supervisor_handoff_check") {
        Ok(content) => {
            agent_doc_queue_io::queue_auto_clear::undrained_supervisor_drain_handoff_age(
                file, &content,
            )
            .is_some()
        }
        Err(error) => {
            eprintln!(
                "[agent-doc] Claude Stop hook could not read {} to check the supervisor handoff: {error}",
                file.display()
            );
            true
        }
    }
}

const FINAL_STATUS_SYNC_MARKER: &str = "[agent-doc] final status-sync checkpoint";

/// Re-surface a persistent status synchronization contract at the owner turn's
/// final lifecycle boundary.
///
/// Preflight is the first checkpoint and an optional `interval` provides
/// mid-turn checkpoints. Neither proves that a fact which changed during the
/// final tool call is current at handoff. The Stop hook is the only boundary
/// that can make that guarantee without polling. It requests one bounded
/// re-evaluation and relies on the harness' `stop_hook_active` recursion bit to
/// pass the following Stop through.
fn final_status_sync_continuation(file: &Path, stop_hook_active: bool) -> Result<Option<String>> {
    if stop_hook_active {
        return Ok(None);
    }

    // Read the editor-authoritative document cut, not a possibly stale disk
    // mirror: the operator can add, edit, or remove `sync` during the turn.
    let content = current_document_content(file, "stop_final_status_sync")?;
    let Some(directive) = agent_doc_document::status_projection::status_sync_directive(&content)?
    else {
        return Ok(None);
    };
    let mode = match directive.mode {
        agent_doc_document::status_projection::StatusSyncMode::Additive => "additive",
        agent_doc_document::status_projection::StatusSyncMode::Replace => "replace",
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "status_sync_final_checkpoint_surfaced file={} mode={} source=stop_hook",
            file.display(),
            mode,
        ),
    );
    Ok(Some(format!(
        "{FINAL_STATUS_SYNC_MARKER}\n\
         Before ending this owner turn, re-evaluate the persistent `agent:status` instruction \
         against its current authoritative source: {}\n\
         Mode: `{mode}`. If its answer changed, run `agent-doc status set '{}' --text \
         \"<current result>\"`, then `agent-doc commit '{}'` so the focused status update is \
         durable. Pass only the result: agent-doc owns the `<!-- status:sync -->` markers. \
         If the answer did not change, make no write. This is a bounded final checkpoint; do \
         not repeat completed work or start unrelated work, then send the final answer.{}",
        directive.instruction,
        file.display(),
        file.display(),
        // `#statuspatchdrop` (c): quote the current payload so "did the answer
        // change" is decided against the document, not the agent's memory of a
        // status write that may not have landed. `#statussyncrevert`: when an
        // editor change (an IDE undo) moved the block off the latest synced
        // value, demand the re-sync instead of accepting it as operator text.
        agent_doc_document::status_projection::render_status_sync_checkpoint_evidence_with_synced(
            &content,
            status_sync_synced_payload_for_checkpoint(file, &content, "stop_hook").as_deref(),
        )
        .map(|evidence| format!("\n{evidence}"))
        .unwrap_or_default(),
    )))
}

/// Re-surface due `agent:place` prompts at the owner turn's final boundary.
///
/// `mode=once` continues only while the prompt still needs a write. `mode=sync`
/// with a nonempty prompt is re-evaluated once, and an unchanged answer performs
/// no write. An empty shell does not continue the turn. `stop_hook_active`
/// passes the following Stop through.
fn final_place_continuation(file: &Path, stop_hook_active: bool) -> Result<Option<String>> {
    if stop_hook_active {
        return Ok(None);
    }
    let content = current_document_content(file, "stop_final_place")?;
    let answers = match agent_doc_snapshot_io::load_place_answers(file) {
        Ok(answers) => answers,
        Err(error) => {
            eprintln!(
                "[agent-doc] place checkpoint could not read answers for {}: {error:#}",
                file.display()
            );
            std::collections::BTreeMap::new()
        }
    };
    let assessment = match agent_doc_document::place::assess(&content, &answers) {
        Ok(assessment) => assessment,
        Err(error) => {
            eprintln!(
                "[agent-doc] place checkpoint skipped for {}: {error}",
                file.display()
            );
            return Ok(None);
        }
    };
    let contracts: Vec<_> = assessment
        .visible()
        .into_iter()
        .filter(|contract| !contract.prompt.trim().is_empty())
        .collect();
    let continue_turn = assessment.contracts.iter().any(|contract| {
        !contract.prompt.trim().is_empty()
            && (contract.needs_write || contract.mode == agent_doc_document::place::PlaceMode::Sync)
    });
    if !continue_turn || contracts.is_empty() {
        return Ok(None);
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "place_final_checkpoint_surfaced file={} source=stop_hook",
            file.display()
        ),
    );
    Ok(Some(agent_doc_document::place::render_checkpoint(
        &file.display().to_string(),
        &contracts,
        "[agent-doc] inline place checkpoint",
    )))
}

/// Status sync and place checkpoints share one Stop continuation so neither
/// starves the other. When both are due, the status class stays so existing
/// status text is still the continuation, and the place checkpoint is appended.
fn final_owner_continuations(
    file: &Path,
    stop_hook_active: bool,
) -> Result<Option<(StopContinuationClass, String)>> {
    let status = final_status_sync_continuation(file, stop_hook_active)?;
    let place = final_place_continuation(file, stop_hook_active)?;
    Ok(match (status, place) {
        (None, None) => None,
        (Some(status), None) => Some((StopContinuationClass::StatusSync, status)),
        (None, Some(place)) => Some((StopContinuationClass::Place, place)),
        (Some(status), Some(place)) => Some((
            StopContinuationClass::StatusSync,
            format!("{status}\n\n{place}"),
        )),
    })
}

/// Header of the Claude Stop reminder for an unpersisted reported worker result.
pub const REPORTED_WRITEBACK_MARKER: &str =
    "[agent-doc] a subagent reported, but its queue row is not closed";

/// One queue row whose worker reported while its result is not yet persisted
/// by a closeout that strikes the row (`#reportedwritebackdebt`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReportedWritebackDebt {
    item_text: String,
    owner: String,
    /// `Some(N)` while the `Reported` claim is still held; `None` once
    /// `queue release` turned it into a release receipt (`#reportedrelease`).
    held_generation: Option<u64>,
    /// The reported attempt's generation: the held claim's, else the release
    /// receipt's. It fences the free-text strike to this exact attempt
    /// (`#closeoutguidanceagree`); `None` only when no receipt names the row.
    attempt_generation: Option<u64>,
    /// Completion was recovered only after this exact attempt became Lost.
    /// This is urgent reconciliation debt, never a one-shot reminder.
    recovered_after_loss: bool,
    /// `#repositoryreportcell`: the document already records this attempt's
    /// result: its attested `### Re: Subagent completed` cell is in
    /// `agent:exchange`, or the captured response is consolidated into a
    /// root-authored response. Decided from the document for every row, so
    /// the reminder never claims a cell the document does not hold.
    result_record: Option<agent_doc_queue_io::sync_payload::ReportedResultRecord>,
    /// `#reportedhookintegrationwait`: the attempt recorded repository work
    /// with no verified integration, so `queue consume` refuses the strike
    /// until the closeout's integration steps run.
    awaiting_integration: Option<AwaitingIntegration>,
}

impl ReportedWritebackDebt {
    /// The row's closeout, from the one strike derivation every closeout
    /// emitter shares (`#closeoutguidanceagree`).
    fn closeout(&self, content: Option<&str>, file_display: &str) -> String {
        agent_doc_queue::claim_release_receipt::queue_line_closeout_in(
            content,
            file_display,
            &self.item_text,
            self.attempt_generation
                .map(|generation| (self.owner.as_str(), generation)),
        )
    }

    /// [`Self::closeout`] for a row whose result the document does not record.
    fn persist_closeout(&self, content: Option<&str>, file_display: &str) -> String {
        agent_doc_queue::claim_release_receipt::queue_line_persist_closeout_in(
            content,
            file_display,
            &self.item_text,
            self.attempt_generation
                .map(|generation| (self.owner.as_str(), generation)),
        )
    }
}

/// A reported row whose strike waits on integrating the worker's repository
/// work (`#reportedhookintegrationwait`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct AwaitingIntegration {
    /// [`agent_doc_queue::reported_closeout::ReportedCloseoutShape::as_str`].
    shape: &'static str,
    /// The closeout's next move, from the same derivation `queue claims` uses.
    next_move: String,
}

/// `#reportedhookintegrationwait`: classify one reported attempt with the
/// lineage rule `queue consume` enforces. `None` when its work is prose-only,
/// already integrated, or has no recorded repository facts: those rows keep
/// the persist/strike reminder unchanged.
fn awaiting_integration(
    file: &Path,
    content: &str,
    claim: &agent_doc_queue::queue_claim::QueueClaim,
    lineage: Option<&agent_doc_queue_io::queue_lineage::QueueLineageLedger>,
) -> Option<AwaitingIntegration> {
    use agent_doc_queue::reported_closeout::ReportedRepoEvidence;
    let evidence = agent_doc_queue_io::queue_lineage::reported_claim_evidence_in(lineage?, claim);
    if !matches!(
        evidence,
        ReportedRepoEvidence::Unintegrated { .. }
            | ReportedRepoEvidence::IntegratedUnverified { .. }
    ) {
        return None;
    }
    let closeout = agent_doc_queue::reported_closeout::reported_claim_closeout_for(
        Some(content),
        &file.display().to_string(),
        claim,
        &evidence,
    )?;
    Some(AwaitingIntegration {
        shape: closeout.shape.as_str(),
        next_move: agent_doc_queue::reported_closeout::closeout_next_move(&closeout),
    })
}

/// Every live queue row whose worker reported but whose row is still open:
/// active `Reported` claims first, then rows whose reported claim was released
/// (`#reportedrelease`) but never struck.
fn reported_writeback_debts(file: &Path, content: &str) -> Result<Vec<ReportedWritebackDebt>> {
    use agent_doc_queue::queue_claim::{QueueClaimState, claim_identity};

    let mut debts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let receipts = agent_doc_queue_io::claim_release_receipt::load(file)?.receipts;
    let claims = agent_doc_queue_io::queue_claim::claim_states_for_content(file, content)?;
    // Lineage is read only when some row is reported. An unreadable ledger
    // keeps the ordinary persist reminder: it never invents integration debt.
    let lineage = (claims
        .iter()
        .any(|claim| claim.state == QueueClaimState::Reported)
        || !receipts.is_empty())
    .then(|| match agent_doc_queue_io::queue_lineage::load(file) {
        Ok(ledger) => Some(ledger),
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claude_stop_reported_writeback_lineage_unreadable error={err:#} (#reportedhookintegrationwait)"
                ),
            );
            None
        }
    })
    .flatten();
    let open_todo_ids = agent_doc_element::todo::open_todo_ids(content);
    let mut awaiting_operator = 0usize;
    for claim in claims {
        if claim.state == QueueClaimState::Reported && seen.insert(claim.identity.clone()) {
            if awaiting_operator_answer(
                file,
                content,
                &claim,
                &receipts,
                &open_todo_ids,
                lineage.as_ref(),
            ) {
                awaiting_operator += 1;
                continue;
            }
            let awaiting_integration =
                awaiting_integration(file, content, &claim, lineage.as_ref());
            let result_record =
                agent_doc_queue_io::sync_payload::reported_result_record_in_document(
                    content, &claim, &receipts,
                );
            debts.push(ReportedWritebackDebt {
                item_text: claim.item_text,
                owner: claim.owner,
                held_generation: Some(claim.generation),
                attempt_generation: Some(claim.generation),
                recovered_after_loss: claim.completion_recovered_after_loss,
                result_record,
                awaiting_integration,
            });
        }
    }
    let receipt_by_identity = receipts
        .iter()
        .map(|receipt| (receipt.identity.clone(), receipt))
        .collect::<std::collections::HashMap<_, _>>();
    let owners =
        agent_doc_queue_io::claim_release_receipt::reported_owners_for_content(file, content);
    for head in
        agent_doc_queue_io::claim_release_receipt::reported_head_texts_for_content(file, content)
    {
        let identity = claim_identity(&head);
        if !seen.insert(identity.clone()) {
            continue;
        }
        let receipt = receipt_by_identity.get(&identity).copied();
        if receipt.is_some_and(|receipt| {
            awaiting_operator_answer(
                file,
                content,
                &receipt.as_reported_claim(),
                &receipts,
                &open_todo_ids,
                lineage.as_ref(),
            )
        }) {
            awaiting_operator += 1;
            continue;
        }
        let awaiting_integration = receipt.and_then(|receipt| {
            awaiting_integration(
                file,
                content,
                &receipt.as_reported_claim(),
                lineage.as_ref(),
            )
        });
        let result_record = receipt.and_then(|receipt| {
            agent_doc_queue_io::sync_payload::reported_result_record_in_document(
                content,
                &receipt.as_reported_claim(),
                &receipts,
            )
        });
        // `#closeoutguidanceagree`: the receipt names the exact attempt, so the
        // reminder fences the free-text strike to it as session-check does.
        let (owner, attempt_generation) = match owners.get(&identity) {
            Some((owner, generation)) => (owner.clone(), Some(*generation)),
            None => ("the worker".to_string(), None),
        };
        debts.push(ReportedWritebackDebt {
            owner,
            item_text: head,
            held_generation: None,
            attempt_generation,
            recovered_after_loss: receipt
                .is_some_and(|receipt| receipt.completion_recovered_after_loss),
            result_record,
            awaiting_integration,
        });
    }
    if awaiting_operator > 0 {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "claude_stop_reported_writeback_awaiting_operator rows={awaiting_operator} action=exclude_from_reminder (#questionsneverblock)"
            ),
        );
    }
    Ok(debts)
}

/// `#questionsneverblock`: a reported row whose result the document already
/// records and whose closeout operator request is open in `agent:todo` is the
/// explicit `🙋` wait. It was surfaced once; holding the final answer for it
/// again re-raises an answered-elsewhere question instead of letting the
/// operator answer it. A recovered-after-loss attempt stays urgent debt.
///
/// A command-only closeout (prose consume, integrated consume, or another
/// concrete coordinator command) is not that wait (`#choicelesscloseout`).
/// An open copy of its request id is residue from a packet that had no
/// choices, so the strike reminder stays. When lineage cannot be read, the
/// older wait stands: a missing lineage is itself a decision.
fn awaiting_operator_answer(
    file: &Path,
    content: &str,
    claim: &agent_doc_queue::queue_claim::QueueClaim,
    receipts: &[agent_doc_queue::claim_release_receipt::ClaimReleaseReceipt],
    open_todo_ids: &std::collections::HashSet<String>,
    lineage: Option<&agent_doc_queue_io::queue_lineage::QueueLineageLedger>,
) -> bool {
    if claim.completion_recovered_after_loss {
        return false;
    }
    if !open_todo_ids.contains(
        &agent_doc_queue::reported_closeout::operator_request_id(claim).to_ascii_lowercase(),
    ) {
        return false;
    }
    if !agent_doc_queue_io::sync_payload::reported_result_recorded_in_document(
        content, claim, receipts,
    ) {
        return false;
    }
    if let Some(lineage) = lineage {
        let evidence =
            agent_doc_queue_io::queue_lineage::reported_claim_evidence_in(lineage, claim);
        if let Some(closeout) = agent_doc_queue::reported_closeout::reported_claim_closeout_for(
            Some(content),
            &file.display().to_string(),
            claim,
            &evidence,
        ) && closeout.coordinator_command_only()
        {
            return false;
        }
    }
    true
}

/// The Claude Stop reminder for [`ReportedWritebackDebt`] rows.
fn claude_reported_writeback_reason(
    content: Option<&str>,
    file_display: &str,
    debts: &[ReportedWritebackDebt],
) -> String {
    let (integration, unpersisted): (Vec<_>, Vec<_>) = debts
        .iter()
        .partition(|debt| debt.result_record.is_some() && debt.awaiting_integration.is_some());
    let integration_rows = integration
        .iter()
        .filter_map(|debt| Some((debt, debt.awaiting_integration.as_ref()?)))
        .map(|(debt, awaiting)| {
            let closeout = debt.closeout(content, file_display);
            let claim = match debt.held_generation {
                Some(generation) => format!("claim generation {generation} still held"),
                None => "claim released".to_string(),
            };
            format!(
                "- `{}` reported for `{}` ({claim}; recovered_after_loss={}). Its result is already recorded in this document's `agent:exchange`: do NOT persist or re-answer it again. The row stays open only because the worker's repository work is not integrated yet (`{}`), so `queue consume` refuses the strike until integration is proven. {} `agent-doc queue claims {file_display}` lists the full ordered integration steps. Once the integration proof is recorded, {closeout}.",
                debt.owner,
                debt.item_text.trim(),
                debt.recovered_after_loss,
                awaiting.shape,
                awaiting.next_move,
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let integration_section = format!(
        "{count} queue row(s) in {file_display} have a worker result the document already records, \
         awaiting integration of the worker's repository work (`#reportedhookintegrationwait`). Run the \
         named integration step in THIS turn before the final answer:\n{integration_rows}\n\
         Do NOT dispatch a new subagent for these rows, do NOT re-claim them, and do NOT re-persist their \
         results. If integration cannot finish now, keep the row live and surface the exact integration \
         command, conflict, or external blocker.",
        count = integration.len(),
    );
    if unpersisted.is_empty() {
        return format!("{REPORTED_WRITEBACK_MARKER}\n{integration_section}");
    }
    let unpersisted_reason =
        claude_unpersisted_writeback_reason(content, file_display, &unpersisted);
    if integration.is_empty() {
        unpersisted_reason
    } else {
        format!("{unpersisted_reason}\n\n{integration_section}")
    }
}

/// What the document holds for a row whose result it records.
fn recorded_result_phrase(
    record: agent_doc_queue_io::sync_payload::ReportedResultRecord,
) -> &'static str {
    match record {
        agent_doc_queue_io::sync_payload::ReportedResultRecord::CompletionCell => {
            "the binary-owned `### Re: Subagent completed` cell that `queue report-complete` wrote is in this document's `agent:exchange`"
        }
        agent_doc_queue_io::sync_payload::ReportedResultRecord::ConsolidatedResponse => {
            "the worker's captured response is consolidated into a response in this document's `agent:exchange`"
        }
    }
}

/// The close-now half of [`claude_reported_writeback_reason`]: rows whose
/// strike is not waiting on integration of an already-recorded result.
///
/// `#repositoryreportcell`: every row states what the document actually
/// holds. A row whose attested completion cell is in `agent:exchange` is told
/// to close it; a row with no cell (a `queue report-complete` projection that
/// never landed, or a cell a later write removed) is told the document does
/// not record the result, never that a cell "sits" there. The reminder used
/// to assert the cell for every held claim, which sent a coordinator looking
/// for an exchange cell that was not in the document.
fn claude_unpersisted_writeback_reason(
    content: Option<&str>,
    file_display: &str,
    debts: &[&ReportedWritebackDebt],
) -> String {
    let rows = debts
        .iter()
        .map(|debt| {
            let closeout = debt.closeout(content, file_display);
            // `#reportedhookintegrationwait`: the strike is refused until the
            // repository work integrates; say so instead of implying the
            // closeout alone lands.
            let integration = debt
                .awaiting_integration
                .as_ref()
                .map(|awaiting| {
                    format!(
                        " Its repository work is not integrated yet (`{}`), so `queue consume` refuses the strike until integration is proven: {}",
                        awaiting.shape, awaiting.next_move
                    )
                })
                .unwrap_or_default();
            let recorded = debt.result_record.map(recorded_result_phrase);
            let row = match (debt.held_generation, recorded) {
                (Some(generation), Some(recorded)) => format!(
                    "- `{}` reported for `{}` (claim generation {generation}; recovered_after_loss={}). Its result is recorded: {recorded}; do NOT re-answer it, only close the row: {closeout}. If integration or verification must finish first, run `agent-doc queue release {file_display} --item {:?} --generation {generation}`, then close the row with that closeout.",
                    debt.owner,
                    debt.item_text.trim(),
                    debt.recovered_after_loss,
                    agent_doc_queue::queue_claim::claim_item_handle(&debt.item_text),
                ),
                (Some(generation), None) => format!(
                    "- `{}` reported for `{}` (claim generation {generation}; recovered_after_loss={}). The document does not record its result: no `### Re: Subagent completed` cell for this attempt is in `agent:exchange` (its `queue report-complete` cell never reached the document, or a later write removed it), so persist the worker's result yourself: {}. If integration or verification must finish first, run `agent-doc queue release {file_display} --item {:?} --generation {generation}` and still persist the result with that closeout.",
                    debt.owner,
                    debt.item_text.trim(),
                    debt.recovered_after_loss,
                    debt.persist_closeout(content, file_display),
                    agent_doc_queue::queue_claim::claim_item_handle(&debt.item_text),
                ),
                (None, Some(recorded)) => format!(
                    "- {} already reported and its claim was released. Its result is recorded ({recorded}), but the queue line is still open. Do NOT re-answer it, only close the row in THIS turn: {closeout}.",
                    debt.owner,
                ),
                (None, None) => format!(
                    "- {}",
                    agent_doc_queue::claim_release_receipt::persist_reported_instruction_in(
                        content,
                        file_display,
                        &debt.item_text,
                        &debt.owner,
                        debt.attempt_generation,
                    )
                ),
            };
            format!("{row}{integration}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    let recorded = debts
        .iter()
        .filter(|debt| debt.result_record.is_some())
        .count();
    let evidence = if recorded == debts.len() {
        "The document already records each result below; only the strike is missing."
    } else {
        "A result the document does not record yet is durable in agent-doc's completion evidence \
         (preflight surfaces it as `queue_sync.reported_checkmark` `recovered_response`), so a harness \
         switch or `/clear` does not lose it, but the document has not recorded it."
    };
    format!(
        "{REPORTED_WRITEBACK_MARKER}\n\
         {count} queue row(s) in {file_display} have a reported worker result whose row no closeout has \
         struck: the row stays open and is served again until a closeout strikes it. {evidence} Close \
         each row in THIS turn before the final answer (`#reportedwritebackdebt`):\n{rows}\n\
         Do NOT dispatch a new subagent for these rows and do NOT re-claim them. If a concrete \
         blocker prevents persisting now, keep the row open and surface that blocker. A recovered-after-loss \
         row (`⚠️☑️`) is urgent, nonterminal reconciliation debt and this gate continues refusing terminal \
         success until it closes; ordinary reported reminders remain bounded to once per stop.",
        count = debts.len(),
    )
}

/// `#reportedwritebackdebt` for Claude: hold the final answer once when a
/// worker has reported and its row is still open.
///
/// Codex hands reported queue work to the background actor after terminal
/// closeout. The Claude Stop hook only reached claims through
/// [`claimed_heads_stop_continuation`], which runs only after a
/// continuation marker proves a drainable queue, so a `subagents` run queue
/// with no marker let the coordinator end its turn with a `☑️` row and its
/// uncommitted `### Re: Subagent completed` cell (2026-10-28,
/// tasks/agent-doc/agent-doc-bugs.md, `subagent:statussync`).
///
/// Bounded by `stop_hook_active` (one reminder per stop). It does not yield to
/// a ready supervisor: the reported row is the coordinator's own integration
/// work, and the reminder costs one turn at most. An observation failure allows
/// the final answer, so this gate adds no new way for the hook to fail closed.
fn claude_reported_writeback_continuation(
    input: &ClaudeStopInput,
    file: &Path,
) -> Option<ClaudeStopContinuation> {
    claude_reported_writeback_continuation_with(input, file, |file| {
        agent_doc_document_realtime_io::retained_write_blocks_new_cycle(
            file,
            "claude_stop_reported_writeback",
        )
    })
}

/// [`claude_reported_writeback_continuation`] with the retained-write
/// admission probe injected.
fn claude_reported_writeback_continuation_with(
    input: &ClaudeStopInput,
    file: &Path,
    retained_write_pending: impl Fn(&Path) -> bool,
) -> Option<ClaudeStopContinuation> {
    let loaded = match current_document_content(file, "claude_stop_reported_writeback") {
        Ok(content) => content,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claude_stop_reported_writeback_observation_failed error={err:#} action=allow_final_answer (#reportedwritebackdebt)"
                ),
            );
            return None;
        }
    };
    let debts = match reported_writeback_debts(file, &loaded) {
        Ok(debts) => debts,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claude_stop_reported_writeback_observation_failed error={err:#} action=allow_final_answer (#reportedwritebackdebt)"
                ),
            );
            return None;
        }
    };
    if debts.is_empty() {
        return None;
    }
    let urgent_recovered_loss = debts.iter().any(|debt| debt.recovered_after_loss);
    if input.stop_hook_active && !urgent_recovered_loss {
        return None;
    }
    // `#reportedwritebackrefusal`: while a retained document write is pending,
    // preflight refuses admission and forbids document writes, so every
    // closeout this gate could prescribe is refused too. Demanding one in that
    // turn contradicted the binary's own refusal (2026-11-03,
    // agent-doc-bugs.md). The debt survives; the next admitted turn sees it.
    if retained_write_pending(file) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "claude_stop_reported_writeback_skipped rows={} reason=retained_document_write_pending action=allow_final_answer (#reportedwritebackrefusal)",
                debts.len(),
            ),
        );
        return None;
    }
    // `#reportedwritebackloop`: remind once per distinct debt set per harness
    // session. Re-emitting the identical reminder at every Stop after the
    // coordinator already acted on it (or found it impossible) is a loop, not a
    // reminder. A recovered-after-loss row stays urgent and is never muted.
    let fingerprint = agent_doc_queue_io::reported_writeback_reminder::debts_fingerprint(
        debts.iter().map(|debt| {
            (
                debt.item_text.as_str(),
                debt.owner.as_str(),
                debt.held_generation.unwrap_or(0),
            )
        }),
    );
    if !urgent_recovered_loss
        && agent_doc_queue_io::reported_writeback_reminder::already_reminded(
            file,
            &input.session_id,
            &fingerprint,
        )
        .unwrap_or(false)
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "claude_stop_reported_writeback_skipped rows={} reason=already_reminded_this_session action=allow_final_answer (#reportedwritebackloop)",
                debts.len(),
            ),
        );
        return None;
    }
    if let Err(err) = agent_doc_queue_io::reported_writeback_reminder::record(
        file,
        &input.session_id,
        &fingerprint,
    ) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "claude_stop_reported_writeback_reminder_record_failed error={err:#} (#reportedwritebackloop)"
            ),
        );
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "claude_stop_reported_writeback_unpersisted rows={} held={} released={} recovered_after_loss={} action={} awaiting_integration={} result_recorded={} (#reportedwritebackdebt)",
            debts.len(),
            debts
                .iter()
                .filter(|debt| debt.held_generation.is_some())
                .count(),
            debts
                .iter()
                .filter(|debt| debt.held_generation.is_none())
                .count(),
            debts
                .iter()
                .filter(|debt| debt.recovered_after_loss)
                .count(),
            if urgent_recovered_loss {
                "hold_until_reconciled"
            } else {
                "hold_once"
            },
            debts
                .iter()
                .filter(|debt| debt.awaiting_integration.is_some())
                .count(),
            debts
                .iter()
                .filter(|debt| debt.result_record.is_some())
                .count(),
        ),
    );
    Some(ClaudeStopContinuation {
        reason: claude_reported_writeback_reason(
            Some(&loaded),
            &file.display().to_string(),
            &debts,
        ),
    })
}

/// `#statussyncrevert`: the latest synced `status:sync` payload for a
/// checkpoint, logging `status_sync_operator_revert_detected` when the document
/// no longer holds it. An unreadable record reads as absent (no demand).
fn status_sync_synced_payload_for_checkpoint(
    file: &Path,
    content: &str,
    source: &str,
) -> Option<String> {
    let synced = agent_doc_snapshot_io::load_status_sync_synced_payload(file)
        .ok()
        .flatten()?;
    if let Some(revert) =
        agent_doc_document::status_projection::status_sync_revert(content, Some(&synced))
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "status_sync_operator_revert_detected file={} source={source} document_payload_hash={} synced_payload_hash={} action=demand_resync (#statussyncrevert)",
                file.display(),
                revert.document_payload_hash,
                revert.synced_payload_hash,
            ),
        );
    }
    Some(synced)
}

#[cfg_attr(not(test), allow(dead_code))]
struct StopQueueCommandEffects;

impl agent_doc_queue_io::queue_cmd::QueueCommandEffects for StopQueueCommandEffects {
    fn current_document_content(&self, file: &Path, source: &str) -> Result<String> {
        // Uncached: a restore inside this pass must be visible to the consume
        // that follows it. The Stop memo is dropped after the pass when the
        // document changed.
        resolve_document_content_uncached(file, source)
    }

    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> Result<()> {
        agent_doc_write_converge_io::converge_document_or_disk(
            &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
            file,
            target_content,
            source_content,
            reason,
        )?;
        agent_doc_document_realtime_io::invalidate_current_document_projection(file);
        Ok(())
    }

    fn consume_free_text_queue_prompts_force_disk(
        &self,
        _file: &Path,
        _count: usize,
        _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        anyhow::bail!("mechanical reported closeout does not consume a free-text head by count")
    }

    fn consume_free_text_queue_prompts_with_outcome(
        &self,
        _file: &Path,
        _count: usize,
        _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        anyhow::bail!("mechanical reported closeout does not consume a free-text head by count")
    }

    fn strike_orphan_id_backed_queue_head(
        &self,
        _file: &Path,
        _id: &str,
        _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<bool> {
        anyhow::bail!("mechanical reported closeout does not strike an orphan head")
    }

    fn acknowledge_open_id_backed_queue_head(
        &self,
        file: &Path,
        id: &str,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<bool> {
        self.acknowledge_open_id_backed_queue_head_for_attempt(file, id, None, apply_guard)
    }

    fn acknowledge_open_id_backed_queue_head_for_attempt(
        &self,
        file: &Path,
        id: &str,
        attempt: Option<&agent_doc_document::queue_projection::QueueOwnerProjection>,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<bool> {
        agent_doc_queue_io::queue_consume::acknowledge_open_id_backed_queue_head_under_apply_guard(
            file,
            id,
            attempt,
            &agent_doc_document_realtime_io::RUNTIME_QUEUE_CONSUME_WRITEBACK_EFFECTS,
            apply_guard,
        )
    }

    fn acknowledge_paused_free_text_queue_head(
        &self,
        file: &Path,
        expected_head: &str,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        self.acknowledge_paused_free_text_queue_head_with_selector(
            file,
            expected_head,
            None,
            apply_guard,
        )
    }

    fn acknowledge_paused_free_text_queue_head_with_selector(
        &self,
        file: &Path,
        expected_head: &str,
        selector: Option<&agent_doc_queue_io::queue_consume::AckTextSelector>,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        agent_doc_queue_io::queue_consume::acknowledge_paused_free_text_queue_head_under_apply_guard(
            file,
            expected_head,
            selector,
            &agent_doc_document_realtime_io::RUNTIME_QUEUE_CONSUME_WRITEBACK_EFFECTS,
            apply_guard,
        )
        .map(|outcome| {
            outcome.map(|outcome| agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome {
                consumed_text: outcome.consumed_text,
                consumed_count: outcome.consumed_count,
                remaining: outcome.remaining,
                drained: outcome.drained,
            })
        })
    }

    fn prune_noise_queue_heads(
        &self,
        _file: &Path,
        _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> Result<usize> {
        anyhow::bail!("mechanical reported closeout does not prune noise heads")
    }
}

/// [`claude_stop_answer`] with the supervisor drain-readiness probe injected.
///
/// `#claudestopbudget`: the whole decision runs in one queue-state read scope.
/// Every gate below derives the same subagent ownership plan, claim holds,
/// and reported-release holds from the same document text; on a 265 KB
/// document with large claim/lineage ledgers each derivation cost ~1 s, and
/// re-deriving them per gate spent 9.6 s of the hook's 11 s budget before the
/// transient-closeout assessment could run. Inside the scope each is computed
/// once per text and state-write epoch
/// ([`agent_doc_queue_io::state_read_scope`]).
fn claude_stop_answer_with_drain_readiness(
    input: &ClaudeStopInput,
    drain_readiness: impl Fn(&Path) -> agent_doc_controller::status::SupervisorDrainReadiness,
) -> Result<ClaudeStopAnswer> {
    agent_doc_queue_io::state_read_scope::with_state_read_scope(|| {
        claude_stop_answer_in_read_scope(input, drain_readiness)
    })
}

fn claude_stop_answer_in_read_scope(
    input: &ClaudeStopInput,
    drain_readiness: impl Fn(&Path) -> agent_doc_controller::status::SupervisorDrainReadiness,
) -> Result<ClaudeStopAnswer> {
    stop_phase("claude_stop_load_bound_session");
    let cwd = PathBuf::from(&input.cwd);
    let Some((_loaded_root, state)) = load_bound_session_for_stop(&cwd, &input.session_id)? else {
        return Ok(ClaudeStopAnswer::allow());
    };
    let file = PathBuf::from(&state.doc_path);
    if !file.exists() {
        return Ok(ClaudeStopAnswer::allow());
    }
    note_claude_stop_document(&file);
    // `#q-c71d106debc4`: the closeout hands its queue-continuation reconcile to the
    // project controller. The gates below read its results (the continuation
    // marker, pruned claims and release receipts) right after closeout, so a
    // reconcile still pending is waited for, then run here.
    stop_phase("claude_stop_settle_continuation_reconcile");
    agent_doc_queue_io::continuation_reconcile::settle_pending(
        &file,
        agent_doc_queue_io::continuation_reconcile::STOP_SETTLE_WAIT,
        "claude_stop",
    );
    stop_phase("claude_stop_cycle_gates");
    // `#stophookactiveguard`: the transient-closeout refusal record is
    // turn-scoped. `stop_hook_active = false` marks this turn's first Stop, and
    // any gate below may answer it (a queue or steering continuation, a
    // reported-writeback hold, the final status-sync checkpoint), so the
    // transient gate might first run on a recursive Stop. Clearing here means
    // only a refusal issued since this Stop can release an unchanged debt set;
    // a record from an earlier turn of the same session never does. A failed
    // clear propagates: a stale record that survived it could allow later, and
    // on a first Stop the hook-error path refuses and reports the failure.
    if !input.stop_hook_active
        && agent_doc_queue_io::transient_closeout_refusal::clear(&file).with_context(|| {
            format!(
                "clear the previous turn's transient-closeout refusal for {} (#stophookactiveguard)",
                file.display()
            )
        })?
    {
        agent_doc_ops_log_io::log_op(
            &file,
            "claude_stop_transient_closeout_refusal_cleared reason=turn_first_stop (#stophookactiveguard)",
        );
    }

    // Finish a mechanical `☑️` before any cycle or writeback decision. Striking
    // the row, with its response in the document, is what lets the turn end.
    // A row that stays `☑️` is held below. An error here does not fail the hook.
    // Stop is a bounded status gate. Mechanical reported-row closeout and
    // retained projection settlement are owned by the route supervisor's
    // single-flight lifecycle worker, so recovery continues even when this
    // hook is skipped, crashes, times out, or returns malformed output.

    // `#stopneedsclosedcycle`: the marker and the stall projection are both
    // document-level and OUTLIVE the cycle that wrote them, so neither one
    // proves that *this* turn closed. A marker left by the last clean closeout
    // satisfied both reads while the current cycle sat at `response_captured`
    // with nothing committed, and the hook then told the agent "the completed
    // cycle durably proved another drainable head" and forbade its final
    // answer. The head it named was the one the failed turn had already
    // answered and reaped in authority — the disk mirror the queue head is read
    // from is exactly what a retained write has not updated yet. Observed
    // 2026-09-27 on tasks/agent-doc/agent-doc-bugs.md (`#focusstashedactor`,
    // stranded on `editor_attached_model_missing` after a mid-session install)
    // and the same day on tasks/software/lazily.md (`#lzgooptionalpgx`).
    //
    // A failed closeout is already first in SKILL.md's exhaustive skip list, so
    // an open cycle must fail this gate before either document-level read is
    // consulted: looping a retained write re-answers an answered head.
    let cycle = agent_doc_cycle_state_io::load(&file)?;
    if cycle.as_ref().is_some_and(|cycle| cycle.is_open()) {
        // `#transientcloseout` on an open cycle. `PreflightStarted` has no
        // captured response, so a visible `🚧` is live work and the transient
        // gate refuses it. Past that phase, preflight's `🚧` is a retained
        // false glyph: the write has not landed, and refusing it hides the
        // failed closeout (`#stopneedsclosedcycle`). A live `☑️`, `📥`, or
        // `⚠️🚧` is not that glyph. Those holds reach the same transient
        // gate, so the turn cannot end before the response child is grafted
        // and the row is struck. Observed 2026-12-14: cycle
        // `cycle-1797271335101` logged `reason=cycle_open
        // action=allow_final_answer` and ended on a bare `☑️`.
        let preflight_started = cycle
            .as_ref()
            .is_some_and(|cycle| cycle.phase == agent_doc_turn::CyclePhase::PreflightStarted);
        if preflight_started || open_cycle_shows_live_hold_marker(&file) {
            let answer = transient_turn_end_continuation(input, &file, &drain_readiness)?;
            if !answer.is_plain_allow() {
                return Ok(answer);
            }
        }
        agent_doc_ops_log_io::log_op(
            &file,
            "claude_stop_queue_continuation_skipped reason=cycle_open action=allow_final_answer",
        );
        return Ok(ClaudeStopAnswer::allow());
    }
    // `#stopnoresponserun`: a closed cycle that never captured a response
    // answered nothing, so it cannot have drained a head. The stale-lock repair
    // closes an abandoned `PreflightStarted` cycle exactly this way, and the next
    // trigger is then refused admission. Observed 2026-10-01 on
    // tasks/agent-doc/agent-doc-bugs.md: the repair committed
    // `cycle-1790898286195` with no response, the operator's trigger was refused,
    // and this hook still forbade the final answer and ordered a `/loop` that
    // could only hit the same refusal. Do not fall through to that `/loop`.
    // `#transientcloseout`: the abandon is not a successful closeout. Live
    // non-quiescent rows, including `📥` and `🚧`, still refuse. Only a resting
    // or quiescent document allows, so the operator can hear the admission refusal.
    if cycle
        .as_ref()
        .is_some_and(|cycle| cycle.response_sha256.is_none())
    {
        let answer = transient_turn_end_continuation(input, &file, &drain_readiness)?;
        if !answer.is_plain_allow() {
            return Ok(answer);
        }
        agent_doc_ops_log_io::log_op(
            &file,
            "claude_stop_queue_continuation_skipped reason=run_captured_no_response action=allow_final_answer",
        );
        return Ok(ClaudeStopAnswer::allow());
    }
    // The run this stop is deciding about: the cycle that has just closed. A
    // continuation request is a request that THIS run be followed by another,
    // so it is the run, not the document text, that the repeat guard below
    // reconciles against.
    let run_id = cycle.as_ref().map(|cycle| cycle.cycle_id.clone());
    if let Some(continuation) =
        claude_queue_continuation(input, &file, run_id.as_deref(), &drain_readiness)?
    {
        return Ok(ClaudeStopAnswer::Continue(continuation));
    }
    if let Some(continuation) =
        claude_steering_continuation(input, &file, run_id.as_deref(), &drain_readiness)?
    {
        return Ok(ClaudeStopAnswer::Continue(continuation));
    }
    if let Some(continuation) = claude_reported_writeback_continuation(input, &file) {
        return Ok(ClaudeStopAnswer::Continue(continuation));
    }
    if let Some((_, reason)) = final_owner_continuations(&file, input.stop_hook_active)? {
        return Ok(ClaudeStopAnswer::Continue(ClaudeStopContinuation {
            reason,
        }));
    }
    // `#transientcloseout`: session-check already refuses a successful closeout.
    // Grok ends the turn through this Claude-format Stop hook and never reaches
    // that inspect. A visible `🚧` or `⚠️🚧` row with no fresh claim behind it
    // is not a quiet wait (sdk-dev.md, `subagent:rpversionpr` and
    // `subagent:pr228seventeen`, 2026-11-11). A heartbeat-fresh worker claim
    // and an operator-owned `🙋` row whose packet and Todo are recorded are
    // quiescent and end the turn with `state=waiting_on_claims` /
    // `waiting_on_operator` (`#stopquiescentrows`, agent-doc-bugs.md
    // 2026-11-13: six refused stops over two running workers). Observe-only
    // stops return above and do not consult this gate.
    transient_turn_end_continuation(input, &file, &drain_readiness)
}

/// Whether an open cycle past `PreflightStarted` still shows a live hold
/// (`📥`, `⚠️🚧`, or `☑️`).
///
/// A retained false `🚧` is not one of these. That glyph is preflight's
/// mirror, and the write has not updated it (`#stopneedsclosedcycle`). An
/// unreadable document is treated as a hold so the transient gate's
/// unreadable policy applies instead of the open-cycle allow.
fn open_cycle_shows_live_hold_marker(file: &Path) -> bool {
    let content = match current_document_content(file, "claude_stop_open_cycle_hold") {
        Ok(content) => content,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claude_stop_open_cycle_hold_unreadable error={err:#} action=consult_transient_gate (#stopneedsclosedcycle)"
                ),
            );
            return true;
        }
    };
    let assessment = match agent_doc_queue_io::transient_closeout::assess(file, &content) {
        Ok(assessment) => assessment,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claude_stop_open_cycle_hold_unreadable error={err:#} action=consult_transient_gate (#stopneedsclosedcycle)"
                ),
            );
            return true;
        }
    };
    assessment.debts.iter().any(|debt| {
        debt.marker != agent_doc_document::queue_projection::QueueLifecycleMarker::Running
            && agent_doc_queue::transient_closeout::marker_holds_turn_through_recursive_stop(
                debt.marker,
            )
    })
}

/// `#stoploopcap`: how every released row is closed. The agent resolves it
/// with an agent-doc command, never by asking the operator to edit the row.
const RELEASED_ROW_AGENT_CLOSE: &str = "An agent closes each row with an agent-doc command, never an operator edit: run the command its line names, `agent-doc queue report-complete` for a worker's finished generation, or `agent-doc queue consume <FILE> --ack-text '<row>' --summary '<outcome>'` once its work is done. Only when the agent tried to resolve a row and could not, `agent-doc queue fail <FILE> --item '<row>' --reason '<why>' --attempted '<what was tried>'` ends it as terminal ❌.";

/// Operator-visible notice for `state=unchanged_debts` (`#stophookactiveguard`).
fn unchanged_debts_system_message(
    file: &Path,
    debts: &[agent_doc_queue::transient_closeout::TransientCloseoutDebt],
) -> String {
    let mut message = format!(
        "agent-doc ended this turn with {} queue row(s) in {} still owing a transition (#stophookactiveguard): the Stop hook refused them once this turn and the agent stopped again without moving them. The rows stay live. {RELEASED_ROW_AGENT_CLOSE}",
        debts.len(),
        file.display()
    );
    for debt in debts {
        message.push('\n');
        message.push_str(&debt.render());
    }
    message
}

/// Operator-visible notice for `state=refusal_bound` (`#stoploopcap`).
fn refusal_bound_system_message(
    file: &Path,
    refusals: u32,
    debts: &[agent_doc_queue::transient_closeout::TransientCloseoutDebt],
) -> String {
    let mut message = format!(
        "agent-doc ended this turn after the Stop hook refused the same {} queue row(s) in {} {refusals} times in a row (#stoploopcap): the agent kept stopping without moving them, so the hook stops refusing rather than leave Claude Code's consecutive-block cap as the only guard. The rows stay live, still owe these transitions, and the next turn refuses them again. {RELEASED_ROW_AGENT_CLOSE}",
        debts.len(),
        file.display()
    );
    for debt in debts {
        message.push('\n');
        message.push_str(&debt.render());
    }
    message
}

/// Refusal for a genuine turn end while live queue rows are still transient.
///
/// `None` when every live row is resting, struck, or unmarked. An unreadable
/// document is not proof that the rows are resting, so the turn stays open.
///
/// `#stophookactiveguard`: bounded by `stop_hook_active` plus the durable
/// record of the previous refusal. A recursive Stop that finds exactly the
/// debt set this gate last refused for the same harness session allows the
/// final answer (`state=unchanged_debts`) only when no refused row is `📥`,
/// `🚧`, `⚠️🚧`, or `☑️`. `📥`, `🚧`, and `⚠️🚧` keep refusing
/// (`state=inbox_or_running`). A hold that is only `☑️` keeps refusing
/// (`state=reported_open`): the turn ends once that row's response is written
/// and the row is struck. `#blockerreportterminal`: an unchanged debt set
/// whose every row a recorded blocker holds (an open prompt-blocker review or
/// a stays-open blocker) allows with `state=unchanged_debts` even when those
/// rows are `📥` or `🚧`, since nothing the agent does moves them before the
/// operator resolves the blocker. Any other unchanged debt set allows,
/// names the rows to the operator in a `systemMessage`, and leaves them live;
/// the agent was told once and nothing it did moved them. A changed debt set
/// refuses again, a first Stop (`stop_hook_active = false`) always refuses,
/// and the record is cleared on each turn's first Stop before any gate runs,
/// so every distinct debt set is reported at least once per turn.
/// `#stopunprojectedclaim`: a `📥` row a live claim already holds (its claim
/// marker never projected) is released the same way as a dispatch-held row.
/// `#stoploopcap`: every held state is bounded too. Once the record shows
/// [`agent_doc_queue_io::transient_closeout_refusal::UNCHANGED_REFUSAL_BOUND`]
/// consecutive refusals of the same debt set this turn, the next recursive
/// Stop over it allows with `state=refusal_bound` and a `systemMessage`, so
/// Claude Code's consecutive-block cap is never the only guard.
fn transient_turn_end_continuation(
    input: &ClaudeStopInput,
    file: &Path,
    drain_readiness: impl FnOnce(&Path) -> agent_doc_controller::status::SupervisorDrainReadiness,
) -> Result<ClaudeStopAnswer> {
    stop_phase("claude_stop_transient_closeout_read");
    let content = match current_document_content(file, "claude_stop_transient_closeout") {
        Ok(content) => content,
        // `#stophookactiveguard`: an unreadable document is bounded the way
        // a hook error is. Re-refusing a recursive Stop re-reads the same
        // unreadable document; it cannot make it readable.
        Err(err) if input.stop_hook_active => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claude_stop_transient_closeout_unreadable error={err:#} action=allow_final_answer state=recursive_stop (#stophookactiveguard)"
                ),
            );
            return Ok(ClaudeStopAnswer::allow());
        }
        // A controller that missed its deadline did not
        // show the rows are live; it showed nothing. Allow with a visible
        // notice instead of holding a turn the operator cannot unblock.
        Err(err) if claude_stop_error_is_controller_busy(&err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claude_stop_transient_closeout_unreadable error={} action=allow_final_answer state=controller_busy",
                    format!("{err:#}").replace('\n', " ")
                ),
            );
            return Ok(ClaudeStopAnswer::Allow {
                system_message: Some(claude_stop_controller_busy_message(&err)),
            });
        }
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claude_stop_transient_closeout_unreadable error={err:#} action=block_final_answer (#transientcloseout)"
                ),
            );
            return Ok(ClaudeStopAnswer::Continue(ClaudeStopContinuation {
                reason: format!(
                    "agent-doc cannot end this turn because {} could not be read to prove live queue rows are resting (#transientcloseout): {err:#}. Do not send the final answer yet.",
                    file.display()
                ),
            }));
        }
    };
    // `#stopquiescentrows`: an operator-owned row and a heartbeat-fresh
    // worker claim cannot move however long the turn stays open. They stay
    // live for the operator's answer or the worker's report; only the rows
    // that are agent-actionable now hold the turn.
    stop_phase("claude_stop_transient_closeout_assess");
    let assessment = agent_doc_queue_io::transient_closeout::assess(file, &content)?;
    if assessment.debts.is_empty() {
        if let Some(state) = assessment.quiescent_state() {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claude_stop_transient_closeout_quiescent {} action=allow_final_answer state={state} (#stopquiescentrows)",
                    assessment.quiescent_log_fields(),
                ),
            );
        }
        return Ok(ClaudeStopAnswer::allow());
    }
    let Some(failure) =
        agent_doc_queue::transient_closeout::normal_closeout_failure_for(&assessment)
    else {
        return Ok(ClaudeStopAnswer::allow());
    };
    let fingerprint = agent_doc_queue_io::transient_closeout_refusal::debts_fingerprint(
        assessment
            .debts
            .iter()
            .map(|debt| (debt.row.as_str(), debt.owed)),
    );
    // A load failure on a recursive Stop propagates: the hook-error path
    // allows the final answer while `stop_hook_active` is true.
    // `#transientcloseout`: `📥`, `🚧`, `⚠️🚧`, and `☑️` are not released.
    // The unchanged-debt allow is only for debts the agent may be unable to move.
    // `state=inbox_or_running` stays the token when any inbox or running row is
    // in the set. A checkmark-only hold uses `state=reported_open`.
    // `#dispatchheldstop`: a `📥` row a refused claim admission holds from
    // dispatch was named with its fix on the first refusal; it does not keep
    // refusing a recursive Stop that nothing in this turn can change.
    let holds_turn = assessment
        .debts
        .iter()
        .any(agent_doc_queue::transient_closeout::TransientCloseoutDebt::holds_turn_through_recursive_stop);
    let holds_inbox_or_running = assessment.debts.iter().any(|debt| {
        matches!(
            debt.marker,
            agent_doc_document::queue_projection::QueueLifecycleMarker::Pending
                | agent_doc_document::queue_projection::QueueLifecycleMarker::Running
                | agent_doc_document::queue_projection::QueueLifecycleMarker::LostRunning
        )
    });
    // `#stoploopcap`: how many times in a row this turn already refused this
    // exact debt set for this session.
    let prior_refusals = if input.stop_hook_active {
        agent_doc_queue_io::transient_closeout_refusal::previous_refusal_count(
            file,
            &input.session_id,
            &fingerprint,
        )?
    } else {
        0
    };
    let repeats = prior_refusals > 0;
    if input.stop_hook_active
        && hand_off_pending_queue_at_stop(file, &content, &assessment, drain_readiness)?
    {
        return Ok(ClaudeStopAnswer::Allow {
            system_message: Some(
                "agent-doc recorded the pending queue continuation for the document supervisor. The unfinished rows remain live.".to_string(),
            ),
        });
    }
    // `#blockerreportterminal`: a row a recorded blocker holds cannot move
    // before the operator resolves that blocker, however often the Stop hook
    // refuses. An unchanged refusal over only such rows ends the turn.
    let every_row_blocked = repeats
        && holds_turn
        && agent_doc_queue_io::transient_closeout::every_debt_gated_by_recorded_blocker(
            file,
            &content,
            &assessment.debts,
        );
    if repeats && holds_turn && !every_row_blocked {
        let state = if holds_inbox_or_running {
            "inbox_or_running"
        } else {
            "reported_open"
        };
        // `#stoploopcap`: every held state is bounded per unchanged debt set,
        // so Claude Code's consecutive-block cap is never the only guard.
        if prior_refusals >= agent_doc_queue_io::transient_closeout_refusal::UNCHANGED_REFUSAL_BOUND
        {
            let rows = assessment
                .debts
                .iter()
                .map(|debt| debt.row.as_str())
                .collect::<Vec<_>>();
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claude_stop_transient_closeout_refusal_bound debts={} refusals={prior_refusals} fingerprint={} rows={rows:?} action=allow_final_answer state=refusal_bound held_state={state} (#stoploopcap)",
                    assessment.debts.len(),
                    fingerprint,
                ),
            );
            return Ok(ClaudeStopAnswer::Allow {
                system_message: Some(refusal_bound_system_message(
                    file,
                    prior_refusals,
                    &assessment.debts,
                )),
            });
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "claude_stop_transient_closeout_inbox_or_running debts={} fingerprint={} action=block_final_answer state={state} (#transientcloseout)",
                assessment.debts.len(),
                fingerprint,
            ),
        );
    } else if repeats {
        let rows = assessment
            .debts
            .iter()
            .map(|debt| debt.row.as_str())
            .collect::<Vec<_>>();
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "claude_stop_transient_closeout_unchanged_debts debts={} {} fingerprint={} rows={rows:?} action=allow_final_answer state=unchanged_debts (#stophookactiveguard)",
                assessment.debts.len(),
                assessment.quiescent_log_fields(),
                fingerprint,
            ),
        );
        // The rows are agent-actionable and stay live; tell the operator,
        // not only `ops.log`, that this turn ended over them.
        return Ok(ClaudeStopAnswer::Allow {
            system_message: Some(unchanged_debts_system_message(file, &assessment.debts)),
        });
    }
    // Arm the bound BEFORE refusing, and propagate a failure: a refusal the
    // next recursive Stop cannot recognise is unbounded. The hook-error path
    // reports the failure once and allows the recursive Stop.
    agent_doc_queue_io::transient_closeout_refusal::record(
        file,
        &input.session_id,
        &fingerprint,
        assessment.debts.len(),
    )
    .with_context(|| {
        format!(
            "record the transient-closeout refusal for {} (#stophookactiveguard)",
            file.display()
        )
    })?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "claude_stop_transient_closeout debts={} {} fingerprint={} stop_hook_active={} action=block_final_answer (#transientcloseout)",
            assessment.debts.len(),
            assessment.quiescent_log_fields(),
            fingerprint,
            input.stop_hook_active,
        ),
    );
    // `#subagentworkpool`: the pool's free slots and holds for the pending
    // subagent rows this refusal names.
    let dispatch = pending_pool_dispatch_section(file, &content, &assessment)
        .map(|section| format!("\n{section}"))
        .unwrap_or_default();
    Ok(ClaudeStopAnswer::Continue(ClaudeStopContinuation {
        reason: format!(
            "{failure}{dispatch}\nDo not send the final answer yet. Finish each owed transition in this turn."
        ),
    }))
}

/// `#subagentworkpool`: the work-pool section of a transient-closeout
/// refusal. Read-only: the refill is observed without lost-worker recovery.
/// A refill that cannot be computed adds nothing; the pending rows still
/// refuse with their own claim.
fn pending_pool_dispatch_section(
    file: &Path,
    content: &str,
    assessment: &agent_doc_queue::transient_closeout::TransientCloseoutAssessment,
) -> Option<String> {
    let pending = assessment
        .debts
        .iter()
        .filter(|debt| {
            debt.marker == agent_doc_document::queue_projection::QueueLifecycleMarker::Pending
        })
        .filter_map(|debt| debt.pending_dispatch.as_ref())
        .collect::<Vec<_>>();
    if pending.is_empty() {
        return None;
    }
    stop_phase("claude_stop_pending_pool_dispatch");
    let refill = match agent_doc_queue_io::subagent_pool::observe_pool_refill_for_content(
        file, content,
    ) {
        Ok(refill) => refill,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claude_stop_pending_pool_dispatch_unavailable error={} (#subagentworkpool)",
                    format!("{err:#}").replace('\n', " ")
                ),
            );
            return None;
        }
    };
    let section = agent_doc_queue::transient_closeout::pending_pool_dispatch_guidance(
        &assessment.debts,
        &refill,
        &file.display().to_string(),
    )?;
    let held = pending
        .iter()
        .filter(|dispatch| {
            let identity = agent_doc_queue::queue_claim::claim_identity(&dispatch.item);
            !refill
                .next_heads
                .iter()
                .any(|head| agent_doc_queue::queue_claim::claim_identity(&head.item) == identity)
        })
        .map(|dispatch| dispatch.item.as_str())
        .collect::<Vec<_>>();
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "claude_stop_pending_pool_dispatch pending={} offered={} not_offered={} waiting_for_slot={} quota_withheld={} not_offered_rows={held:?} (#subagentworkpool)",
            pending.len(),
            pending.len() - held.len(),
            held.len(),
            refill.waiting_for_slot,
            u8::from(refill.quota_refill_block.is_some()),
        ),
    );
    Some(section)
}

/// The queue half of [`apply_claude_stop_with_drain_readiness`]: a durably
/// proven next queue head that nobody else will drain.
fn claude_queue_continuation(
    input: &ClaudeStopInput,
    file: &Path,
    run_id: Option<&str>,
    drain_readiness: &impl Fn(&Path) -> agent_doc_controller::status::SupervisorDrainReadiness,
) -> Result<Option<ClaudeStopContinuation>> {
    let file = file.to_path_buf();
    // A continuation marker or the session-check stall projection proves that
    // the prior item reached a clean closeout. This avoids redirecting an
    // unfinished response back through `/loop` merely because its current head
    // remains visible in the document.
    let marker = agent_doc_queue_io::continuation_marker::load_continuation_marker(&file)?;
    let continuation_proven = marker.is_some()
        || agent_doc_controller_io::project_controller::
            queue_drain_stall_continuation_pending_for_file(&file)?
            .is_some();
    if !continuation_proven {
        return Ok(None);
    }
    let Some(prompt) = active_auto_queue_prompt(&file)? else {
        return claimed_heads_stop_continuation(&file);
    };

    // `#stopneedsclosedcycle`, second half: `stop_hook_active` only breaks
    // recursion WITHIN one stop. Across separate turns the bound is this
    // request ledger.
    //
    // It used to live on `ContinuationMarker::last_requested_head`, and the
    // comparison was right while the storage was not. The marker belongs to
    // queue reconciliation: it can be absent on exactly the branch reached here
    // (`continuation_proven` is satisfied by the stall projection alone), where
    // the arming write documented itself as a no-op — so the bound was absent,
    // not weak — and a reconcile between two stops deletes it, disarming a
    // guard that had been armed. Measured 24 blocks against 2 skips on
    // tasks/agent-doc/agent-doc-bugs.md 2026-09-28, every repeat inside one run.
    //
    // Keying on the run is also strictly sharper than keying on the head. At
    // 00:30:47 the head moved 62 -> 26 bytes while `turn` stayed on
    // `cycle-1790552355729`: a head can move because the operator edited the
    // document or a reconcile rewrote the queue, and neither is drain progress.
    // Only a completed run is. Falling through hands the turn back to the
    // agent, which is what lets the operator hear about it.
    let previous_request =
        agent_doc_queue_io::continuation_request::load_continuation_request(&file)?;
    if let Some(reason) = agent_doc_queue_io::continuation_request::non_advancing_continuation(
        previous_request.as_ref(),
        run_id,
        &prompt,
    ) {
        agent_doc_ops_log_io::log_op(
            &file,
            &format!(
                "claude_stop_queue_continuation_skipped reason={} \
                 head_bytes={} action=allow_final_answer",
                reason.token(),
                prompt.len(),
            ),
        );
        return Ok(None);
    }

    // `#stoploopalreadyarmed`: the agent has already scheduled the exact
    // `/loop agent-doc <FILE>` re-entry this block would ask for. Blocking again
    // cannot change what happens next; it only surfaces a "Stop hook blocking
    // error" on every drained item and re-asks for a wake-up that is pending.
    if let Some(transcript) = input.transcript_path.as_deref()
        && claude_transcript_arms_loop_reentry(Path::new(transcript), &file)
    {
        agent_doc_ops_log_io::log_op(
            &file,
            &format!(
                "claude_stop_queue_continuation_already_armed head_bytes={} source=transcript_schedule_wakeup action=allow_final_answer",
                prompt.len(),
            ),
        );
        return Ok(None);
    }

    // `#stopblocksupervisorowned`: a continuation request is only needed when no
    // one else will continue the queue. (It used to be a `decision: "block"`,
    // which Claude Code renders as "Stop hook error"; it is now non-error
    // `additionalContext` feedback, `#stopfeedbacknoterror`, but it still costs
    // the agent a turn, so it is still withheld from a ready supervisor.) A live, fresh supervisor's idle-queue watch
    // submits the next `agent-doc <FILE>` trigger into this pane once the turn
    // ends — a real submitted prompt that seals its own cycle contract — so the
    // block adds nothing but the error line. Block only when that supervisor is
    // missing, stale, or running a stale binary — or when an earlier handoff to
    // it is still undrained (`#supdrainyieldfalsifiable`): a supervisor that has
    // not kept its last promise does not get this one.
    let readiness = drain_readiness(&file);
    if readiness.is_ready() && !supervisor_handoff_overdue(&file) {
        agent_doc_ops_log_io::log_op(
            &file,
            &format!(
                "claude_stop_queue_continuation_supervisor_owned head_bytes={} \
                 action=allow_final_answer reason=supervisor_idle_watch_drains",
                prompt.len(),
            ),
        );
        return Ok(None);
    }

    if input.stop_hook_active {
        // Claude explicitly requires Stop hooks to break their own recursion.
        // The route-owned supervisor and stall projection remain the bounded
        // fallback if the model ignored the first block instead of invoking the
        // loop skill as directed.
        agent_doc_ops_log_io::log_op(
            &file,
            &format!(
                "claude_stop_queue_continuation_repeat head_bytes={} action=allow_bounded_fallback",
                prompt.len(),
            ),
        );
        return Ok(None);
    }

    // Arm the bound BEFORE blocking, and propagate a failure instead of
    // discarding it: an unarmed guard is an unbounded loop, so a ledger write
    // that cannot land must fail the hook closed rather than quietly produce
    // the block it can no longer bound.
    agent_doc_queue_io::continuation_request::record_continuation_request(&file, run_id, &prompt)
        .with_context(|| {
        format!(
            "record the Stop-hook continuation request for {}",
            file.display()
        )
    })?;
    agent_doc_ops_log_io::log_op(
        &file,
        &format!(
            "claude_stop_queue_continuation head_bytes={} run={} source=exact_session_binding action=block_and_loop",
            prompt.len(),
            run_id.unwrap_or("none"),
        ),
    );
    Ok(Some(ClaudeStopContinuation {
        reason: claude_stop_continuation_reason(&file.display().to_string(), &prompt),
    }))
}

/// `#steerinterruptexit`: the steering half of the Claude Stop gate.
///
/// `session-check` now reports operator steering after a committed cycle as
/// `steering pending` with exit `0`, so the old implicit stop (a closeout that
/// "failed" and skipped the auto-loop) no longer happens. An exchange prompt the
/// operator added while the turn ran is the next cycle's input and only an
/// agent cycle can answer it, so the final answer is held once per run for it,
/// with the same bounds as the queue continuation: never inside a recursive
/// stop, never twice for one run (the shared request ledger), not when the
/// `/loop` re-entry is already armed, and not when a ready supervisor's
/// steering wake (`#steeringwake`) will submit the trigger itself. Queue-sourced
/// steering is queue work: the queue continuation above already decided it.
fn claude_steering_continuation(
    input: &ClaudeStopInput,
    file: &Path,
    run_id: Option<&str>,
    drain_readiness: &impl Fn(&Path) -> agent_doc_controller::status::SupervisorDrainReadiness,
) -> Result<Option<ClaudeStopContinuation>> {
    // Observation failures allow the final answer: this gate adds a hold the
    // hook never had, so it must not add a new way for the hook to fail closed.
    let observed = (|| -> Result<Option<(String, String, usize)>> {
        let content = current_document_content(file, "claude_stop_pending_steering")?;
        let items =
            agent_doc_session_check_io::midturn_steering::pending_steering_items(file, &content);
        let Some(first) = items
            .iter()
            .find(|item| agent_doc_session_check_io::midturn_steering::is_exchange_item(item))
        else {
            return Ok(None);
        };
        // The same verdict `session-check` and preflight admission derive from.
        let Some(marker) = agent_doc_session_check_io::turn_admission(file, false)?.steering else {
            return Ok(None);
        };
        Ok(Some((marker, first.verbatim.clone(), items.len())))
    })();
    let (marker, verbatim, item_count) = match observed {
        Ok(Some(observed)) => observed,
        Ok(None) => return Ok(None),
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "claude_stop_steering_observation_failed error={err:#} action=allow_final_answer (#steerinterruptexit)"
                ),
            );
            return Ok(None);
        }
    };
    if input.stop_hook_active {
        agent_doc_ops_log_io::log_op(
            file,
            "claude_stop_steering_continuation_repeat action=allow_bounded_fallback (#steerinterruptexit)",
        );
        return Ok(None);
    }
    let previous_request =
        agent_doc_queue_io::continuation_request::load_continuation_request(file)?;
    if let Some(reason) = agent_doc_queue_io::continuation_request::non_advancing_continuation(
        previous_request.as_ref(),
        run_id,
        &marker,
    ) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "claude_stop_steering_continuation_skipped reason={} action=allow_final_answer (#steerinterruptexit)",
                reason.token(),
            ),
        );
        return Ok(None);
    }
    if let Some(transcript) = input.transcript_path.as_deref()
        && claude_transcript_arms_loop_reentry(Path::new(transcript), file)
    {
        agent_doc_ops_log_io::log_op(
            file,
            "claude_stop_steering_continuation_already_armed action=allow_final_answer (#steerinterruptexit)",
        );
        return Ok(None);
    }
    let supervisor_wakes = drain_readiness(file).is_ready()
        && !supervisor_handoff_overdue(file)
        // Settled items wake now; items still settling wake once they settle.
        && agent_doc_session_check_io::midturn_steering::observe_for_wake(file)
            .is_ok_and(|wake| !wake.items.is_empty() || wake.pending > 0);
    if supervisor_wakes {
        agent_doc_ops_log_io::log_op(
            file,
            "claude_stop_steering_continuation_supervisor_owned action=allow_final_answer reason=steering_wake (#steerinterruptexit)",
        );
        return Ok(None);
    }
    agent_doc_queue_io::continuation_request::record_continuation_request(file, run_id, &marker)
        .with_context(|| {
            format!(
                "record the Stop-hook steering continuation request for {}",
                file.display()
            )
        })?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "claude_stop_steering_continuation run={} items={} action=block_and_loop (#steerinterruptexit)",
            run_id.unwrap_or("none"),
            item_count,
        ),
    );
    Ok(Some(ClaudeStopContinuation {
        reason: claude_stop_steering_reason(&file.display().to_string(), &verbatim),
    }))
}

/// The Stop-hook instruction for pending exchange steering. Like
/// [`claude_stop_continuation_reason`], it names the one re-entry that admits
/// a cycle; the steering is the next cycle's prompt, not a failed closeout.
pub fn claude_stop_steering_reason(file_display: &str, verbatim: &str) -> String {
    format!(
        "agent-doc operator steering is pending for {file_display}: the operator added {head:?} \
         after your response was committed. This is not a failed closeout and nothing needs \
         repair; it is the next cycle's prompt. Re-enter with `ScheduleWakeup` using exactly the \
         prompt `/loop agent-doc {file_display}` (a `loop` Skill call admits no cycle). Do not \
         re-run finalize, do not `--force-disk`. (`#steerinterruptexit`)",
        head = continuation_head_preview(verbatim),
    )
}

/// `#queueclaim`: when no drainable head remains, distinguish worker-bound
/// claims from an overdue `Claimed` attempt. The latter is a coordinator
/// obligation and must block Stop with the exact start/requeue commands instead
/// of being mislabeled as in-flight work (GH #301).
fn claimed_heads_stop_continuation(file: &Path) -> Result<Option<ClaudeStopContinuation>> {
    claimed_heads_stop_continuation_at(
        file,
        agent_doc_queue_io::queue_claim::claim_clock_now_secs(),
        agent_doc_queue::queue_claim::DISPATCH_EVIDENCE_GRACE_SECS,
    )
}

fn claimed_heads_stop_continuation_at(
    file: &Path,
    now_secs: u64,
    grace_secs: u64,
) -> Result<Option<ClaudeStopContinuation>> {
    let content = match current_document_content(file, "claude_stop_claimed_heads_check") {
        Ok(content) => content,
        Err(err) => {
            eprintln!(
                "[agent-doc] Claude Stop hook could not read {} to report claimed queue heads: {err:#}",
                file.display()
            );
            return Ok(None);
        }
    };
    let obligations =
        agent_doc_queue_io::queue_claim::dispatch_acknowledgement_obligations_for_content_at(
            file, &content, now_secs, grace_secs,
        )?;
    if !obligations.is_empty() {
        let remedies = obligations
            .iter()
            .map(|obligation| obligation.message())
            .collect::<Vec<_>>()
            .join(" ");
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "claude_stop_queue_dispatch_acknowledgement_missing obligations={} action=block_and_repair",
                obligations.len(),
            ),
        );
        return Ok(Some(ClaudeStopContinuation {
            reason: format!(
                "agent-doc cannot end this turn because a claimed queue dispatch has no worker \
                 acknowledgement. Resolve the coordinator obligation, then finish closeout. \
                 {remedies}"
            ),
        }));
    }
    let claimed = agent_doc_queue_io::queue_claim::claimed_items_for_content(file, &content);
    let claimed_heads = agent_doc_queue::queue_continuation::claimed_head_count(&content, &claimed);
    if claimed_heads > 0 {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "claude_stop_queue_continuation_skipped reason=heads_claimed_in_flight \
                 claimed_heads={claimed_heads} action=allow_final_answer state=waiting_on_claims"
            ),
        );
    }
    Ok(None)
}

/// `#loopreentrynoop`: the Claude Code Stop-hook continuation instruction.
///
/// The original text named exactly one mechanism -- "Invoke the `loop` skill" --
/// and that mechanism is a NO-OP for every iteration after the first. Once
/// `/loop` is loaded in a session, the Skill tool answers "already loaded ...
/// instructions unchanged" and seals no cycle contract, because a Skill call is
/// not a submitted prompt and so never fires the `UserPromptSubmit` hook that
/// runs binary preflight. Observed six consecutive times on
/// tasks/agent-doc/agent-doc-bugs.md.
///
/// That left the agent with no legal move: this same message forbids shelling
/// `agent-doc <FILE>`, and `#preflightinbinary` forbids shelling
/// `agent-doc preflight`. The drain then looked stalled while the agent was
/// doing the only thing available to it, and `#qstallguard` scored it as
/// `no_valid_stop_with_continuation_required`.
///
/// So the instruction now names the fallback that actually re-enters with a
/// sealed contract: schedule a wake-up that SUBMITS the trigger as a real
/// prompt. Keep the no-op case and the fallback together -- naming the fallback
/// without naming the symptom leaves the agent unable to tell that it needs one.
/// Bytes of transcript tail inspected; one turn's records fit comfortably.
const CLAUDE_TRANSCRIPT_TAIL_BYTES: u64 = 4 * 1024 * 1024;

fn claude_transcript_tail(transcript: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut handle = std::fs::File::open(transcript).ok()?;
    let len = handle.metadata().map(|meta| meta.len()).unwrap_or(0);
    let start = len.saturating_sub(CLAUDE_TRANSCRIPT_TAIL_BYTES);
    if let Err(err) = handle.seek(SeekFrom::Start(start)) {
        eprintln!("[agent-doc] Claude Stop hook could not read the transcript tail: {err}");
        return None;
    }
    let mut tail = Vec::new();
    if let Err(err) = handle.read_to_end(&mut tail) {
        eprintln!("[agent-doc] Claude Stop hook could not read the transcript tail: {err}");
        return None;
    }
    Some(String::from_utf8_lossy(&tail).into_owned())
}

fn claude_transcript_arms_loop_reentry(transcript: &Path, file: &Path) -> bool {
    claude_transcript_tail(transcript)
        .is_some_and(|tail| transcript_tail_arms_loop_reentry(&tail, file))
}

/// Harness-authored records inside a turn: Stop-hook feedback, and
/// `<task-notification>` wake-ups from background tasks (`#stoplooparmednotify`).
/// Neither is an operator prompt, so neither ends the search for an armed
/// `/loop` re-entry. Treating a task notification as a new prompt hid a wake-up
/// scheduled one turn earlier and re-blocked every notification turn with a
/// "Stop hook error".
fn is_stop_hook_feedback(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with("Stop hook feedback:")
        || text.starts_with("<task-notification>")
        // `#stopfeedbacknoterror`: the continuation now arrives as Stop-hook
        // `additionalContext`, which Claude Code injects as a system reminder.
        || text.starts_with("<system-reminder>")
        || text.contains("(`#loopreentrynoop`)")
}

/// `#stoploopalreadyarmed`: true when, after the operator prompt that started
/// the current turn, the assistant called `ScheduleWakeup` with a
/// `/loop ... agent-doc <FILE>` prompt. Stop-hook feedback and tool results are
/// harness records inside the turn, not a new operator prompt, so they do not
/// end the search.
pub fn transcript_tail_arms_loop_reentry(tail: &str, file: &Path) -> bool {
    let file_display = file.display().to_string();
    for line in tail.lines().rev() {
        let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let content = record.pointer("/message/content");
        match record.get("type").and_then(serde_json::Value::as_str) {
            Some("assistant") => {
                let armed = content
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|block| {
                        block.get("type").and_then(serde_json::Value::as_str) == Some("tool_use")
                            && block.get("name").and_then(serde_json::Value::as_str)
                                == Some("ScheduleWakeup")
                            && block
                                .pointer("/input/prompt")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|prompt| {
                                    let prompt = prompt.trim();
                                    prompt.starts_with("/loop")
                                        && prompt.contains("agent-doc")
                                        && prompt.contains(file_display.as_str())
                                })
                    });
                if armed {
                    return true;
                }
            }
            Some("user") => {
                let operator_prompt = match content {
                    Some(serde_json::Value::String(text)) => !is_stop_hook_feedback(text),
                    Some(serde_json::Value::Array(blocks)) => blocks.iter().any(|block| {
                        block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                            && !block
                                .get("text")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(is_stop_hook_feedback)
                    }),
                    _ => false,
                };
                if operator_prompt {
                    return false;
                }
            }
            _ => {}
        }
    }
    false
}

/// GH #85 / `#loopskillnoadmit` / `#loopreentrynoop`: name the one re-entry
/// that admits a cycle, and nothing else.
///
/// A `loop` Skill call never admits a cycle: it is not a submitted prompt, so
/// `UserPromptSubmit` never runs binary preflight or claims the drain-owner
/// lease (verified a no-op 2026-10-01 on tasks/agent-doc/agent-doc-bugs.md).
/// Shelling `agent-doc <FILE>` or `agent-doc preflight` is forbidden too. The
/// working route is a `ScheduleWakeup` whose prompt is the trigger.
///
/// Kept short on purpose (`#stopfeedbacknoterror`): the earlier text repeated
/// itself across ~800 bytes. The head is previewed, not quoted in full, because
/// a multi-line free-text head would otherwise dominate the message.
pub fn claude_stop_continuation_reason(file_display: &str, prompt: &str) -> String {
    format!(
        "agent-doc queue continues for {file_display}; next head: {head:?}. Re-enter with \
         `ScheduleWakeup` using exactly the prompt `/loop agent-doc {file_display}`, not the \
         `loop` skill (a Skill call submits no prompt, so it admits no cycle). Do not shell \
         `agent-doc {file_display}` or `agent-doc preflight`. (`#loopreentrynoop`)",
        head = continuation_head_preview(prompt),
    )
}

/// First line of `prompt`, capped at [`CONTINUATION_HEAD_PREVIEW_CHARS`]
/// characters (char-boundary safe), with an ellipsis when anything was cut.
fn continuation_head_preview(prompt: &str) -> String {
    let trimmed = prompt.trim();
    let first_line = trimmed.lines().next().unwrap_or("");
    let mut preview: String = first_line
        .chars()
        .take(CONTINUATION_HEAD_PREVIEW_CHARS)
        .collect();
    if preview.len() < trimmed.len() {
        preview.push('…');
    }
    preview
}

const CONTINUATION_HEAD_PREVIEW_CHARS: usize = 120;

fn apply_stop_within_budget(
    input: StopInput,
    budget: Option<std::time::Duration>,
) -> Result<StopHookRun> {
    #[cfg(test)]
    if let Some(delay_ms) = std::env::var(STOP_HOOK_TEST_DELAY_MS_ENV)
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
    {
        return run_stop_hook_task_within_budget(budget, move || {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            Ok(StopResponse::AllowExit)
        });
    }
    run_stop_hook_task_within_budget(budget, move || apply_stop(&input))
}

fn run_stop_hook_task_within_budget<F>(
    budget: Option<std::time::Duration>,
    task: F,
) -> Result<StopHookRun>
where
    F: FnOnce() -> Result<StopResponse> + Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let ledger = StopPhaseLedger::default();
    let worker_ledger = ledger.clone();
    std::thread::Builder::new()
        .name("agent-doc-codex-stop".to_string())
        .spawn(move || {
            STOP_PHASE_LEDGER.with(|slot| {
                *slot.borrow_mut() = Some(worker_ledger);
            });
            if sender.send(task()).is_err() {
                eprintln!(
                    "[agent-doc] Codex Stop hook worker finished after its response receiver closed"
                );
            }
        })
        .context("spawn Codex Stop hook worker")?;
    let Some(budget) = budget else {
        // `#stophookdeadlineflake`: wait for the worker's completion event.
        return match receiver.recv() {
            Ok(response) => response.map(|response| StopHookRun {
                response,
                timed_out: false,
            }),
            Err(_) => anyhow::bail!("Codex Stop hook worker exited without a response"),
        };
    };
    match receiver.recv_timeout(budget) {
        Ok(response) => response.map(|response| StopHookRun {
            response,
            timed_out: false,
        }),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(StopHookRun {
            response: StopResponse::RefuseExit {
                reason: format!(
                    "agent-doc Stop hook exceeded its {}s internal budget and failed closed before the harness timeout. The route-owned supervisor retains any captured closeout and continues recovery; do not rerun finalize or recapture the response. Phases: {}",
                    budget.as_secs(),
                    ledger.render(),
                ),
            },
            timed_out: true,
        }),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            anyhow::bail!("Codex Stop hook worker exited without a response")
        }
    }
}

/// Resolve only the document binding owned by this exact Codex thread.
///
/// This is intentionally narrower than document- or project-scoped recovery:
/// ambient hooks must not infer ownership from another thread's hook state or
/// from a durable queue marker.
pub fn load_bound_session_for_stop(
    cwd: &Path,
    session_id: &str,
) -> Result<Option<(PathBuf, SessionState)>> {
    let roots = stop_binding_roots(cwd);
    if roots.is_empty() {
        return Ok(None);
    }
    load_state_any_with_timeout(&roots, session_id, STOP_HOOK_STATE_DB_BUSY_TIMEOUT)
}

/// The roots whose hook state may hold this exact session's binding
/// (`#stopnestedcwd`): the cwd's own roots, then every enclosing agent-doc
/// project that already has a state database.
///
/// Claude Code reports the Bash tool's CURRENT directory as the Stop payload's
/// `cwd`, so one `cd src/haiven-sdk` moves it into a nested project with its
/// own `.agent-doc`. The binding lives in the enclosing project that admitted
/// the turn, so the nearest-root lookup missed it and the hook allowed the
/// turn in 54ms with 22 `📥` rows live (haiven-dev `tasks/sdk/sdk-dev.md`,
/// 2026-11-23T05:43:27Z). The lookup stays exact-session scoped: an enclosing
/// root answers only for this session id, so no ownership is inferred, and a
/// root with no state database is never created by the probe.
fn stop_binding_roots(cwd: &Path) -> Vec<PathBuf> {
    let mut roots = project_roots_for(cwd);
    let mut next = roots
        .first()
        .and_then(|root| root.parent())
        .map(Path::to_path_buf);
    while let Some(dir) = next {
        let Some(root) = agent_doc_project_root_io::project_root_containing(&dir) else {
            break;
        };
        // `agent_doc_sqlite::state_store::state_db_path`, without opening it.
        if root.join(".agent-doc").join("state.db").is_file() {
            agent_doc_codex_hook_io::push_unique_root(&mut roots, root.clone());
        }
        next = root.parent().map(Path::to_path_buf);
    }
    roots
}

/// Whether this Stop event may act on the turn stored in the session binding.
///
/// Current Codex payloads and hook bindings both carry a turn id. When both are
/// present, exact equality is required: a dispatched subagent can share the
/// coordinator's session id, but its Stop event must not inherit or consume the
/// coordinator's agent-doc continuation (`#codexsubagentstop`). Empty ids come
/// from legacy or incomplete state/payloads and cannot prove ownership, so they
/// fail open without touching the binding.
fn stop_may_own_bound_turn(stop_turn_id: &str, bound_turn_id: &str) -> bool {
    !stop_turn_id.is_empty() && !bound_turn_id.is_empty() && stop_turn_id == bound_turn_id
}

fn apply_stop(input: &StopInput) -> Result<StopResponse> {
    stop_phase("load_bound_session");
    let cwd = PathBuf::from(&input.cwd);
    let Some((loaded_root, state)) = load_bound_session_for_stop(&cwd, &input.session_id)? else {
        // Ambient Codex hooks are exact-thread scoped. A durable document queue
        // marker proves that some agent-doc actor owes work, but it does not
        // prove that this Codex thread owns that work. Falling back from a
        // missing exact session binding to a project-scoped marker lets an
        // unrelated pure Codex session inherit agent-doc work.
        return Ok(StopResponse::AllowExit);
    };

    // Fence before deriving cleanup roots, logging, or performing any document
    // I/O. A foreign/subagent Stop is ambient to this binding and must leave the
    // coordinator's exact-turn state byte-for-byte available for its own Stop.
    if !stop_may_own_bound_turn(&input.turn_id, &state.last_turn_id) {
        return Ok(StopResponse::AllowExit);
    }

    let file = PathBuf::from(&state.doc_path);
    let cleanup_roots = tracking_roots(&cwd, Some(&file));
    if state.preflight_admitted == Some(false) {
        // Admission already told this turn to stop. Neither an older document
        // cycle nor its active queue can authorize capturing that explanation.
        // Retire the denied binding as well: it never acquired document
        // ownership, so a later ordinary prompt in this Codex thread must not
        // inherit the other pane's open-cycle debt.
        clear_state_across_roots(&cleanup_roots, &loaded_root, &input.session_id)?;
        agent_doc_ops_log_io::log_op(&file, "codex_stop_refused_admission_preserved");
        return Ok(StopResponse::AllowExit);
    }
    if !file.exists() {
        clear_state_across_roots(&cleanup_roots, &loaded_root, &input.session_id)?;
        return Ok(StopResponse::AllowExit);
    }

    // Codex runs hooks from its harness hook executor. That executor can carry the tmux pane
    // currently active in the shared window rather than the pane that owns this exact Codex
    // thread. The hook binding has already identified the document; delegate the remaining
    // status/closeout effect to its authoritative actor just like a controller-owned effect.
    // `pane_execution_authority` still re-proves pane liveness and exact process ownership at
    // every mutation boundary, so a stale or foreign actor remains fail-closed.
    let project_root = agent_doc_project_root_io::project_root_containing(&file);
    let actor = project_root
        .as_deref()
        .map(|root| {
            agent_doc_controller_io::project_controller::authoritative_actor_binding(root, &file)
        })
        .transpose()?
        .flatten();
    if let StopPaneIdentity::AuthoritativeActor(pane_id) =
        stop_pane_identity(state.identity_origin, actor.as_ref())
    {
        agent_doc_ops_log_io::log_op(
            &file,
            &format!(
                "codex_stop_actor_identity_bound pane={} source=exact_thread_document_actor",
                pane_id
            ),
        );
        return agent_doc_tmux_io::with_current_pane_id_override(&pane_id, || {
            retire_bound_turn_status_on_stop(project_root.as_deref(), &pane_id, input, &file);
            apply_bound_stop(input, &loaded_root, &state, &file, &cleanup_roots)
        });
    }

    apply_bound_stop(input, &loaded_root, &state, &file, &cleanup_roots)
}

/// `#codexstopexactpane`: the generic Codex `turn-status idle` Stop hook runs
/// in the hook executor's ambient tmux pane. In a shared window that can be a
/// different pane from the exact Codex thread that stopped, leaving this
/// document's turn-active lease and dispatch receipt live indefinitely. The
/// consequential Stop hook already resolved the exact document actor above;
/// project the same idle edge through that authoritative pane identity.
///
/// This is intentionally idempotent with the generic status hook and
/// best-effort, preserving Stop closeout recovery if status storage is
/// temporarily unavailable.
fn retire_bound_turn_status_on_stop(
    project_root: Option<&Path>,
    pane_id: &str,
    input: &StopInput,
    file: &Path,
) {
    let Some(project_root) = project_root else {
        return;
    };
    let payload = serde_json::json!({
        "hook_event_name": "Stop",
        "session_id": input.session_id,
        "turn_id": input.turn_id,
        "cwd": input.cwd,
    })
    .to_string();
    if let Err(err) = agent_doc_turn_status_io::apply_turn_status_hook_at(
        project_root,
        pane_id,
        false,
        Some(&payload),
        now_secs(),
    ) {
        eprintln!(
            "[agent-doc] warning: exact-pane Codex Stop idle projection failed for {} in {}: {err:#}",
            file.display(),
            pane_id,
        );
        return;
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "codex_stop_turn_status_idle pane={} source=exact_thread_document_actor (#codexstopexactpane)",
            pane_id
        ),
    );
}

/// What a missing-replica Stop observation does next.
///
/// The product contract keeps the editor replica mandatory while the editor is
/// attached: restore it through the applying resolver, and only then report.
/// Reporting is a continuation or a recursive allow, never `failed closed`.
enum MissingReplicaDisposition {
    Restore,
    Report(StopResponse),
}

fn missing_replica_disposition(
    file: &Path,
    stop_hook_active: bool,
    restore_attempted: bool,
    detail: &str,
) -> MissingReplicaDisposition {
    if !restore_attempted {
        return MissingReplicaDisposition::Restore;
    }
    MissingReplicaDisposition::Report(missing_replica_stop_response(
        file,
        stop_hook_active,
        detail,
    ))
}

fn missing_replica_stop_response(
    file: &Path,
    stop_hook_active: bool,
    detail: &str,
) -> StopResponse {
    let detail = detail.replace('\n', " ");
    if stop_hook_active {
        // The first Stop already asked for a report. Restoring again cannot
        // create an editor registration the plugin did not publish.
        return StopResponse::AllowExit;
    }
    StopResponse::ContinueTurn {
        class: StopContinuationClass::Recovery,
        reason: format!(
            "editor authority is attached but its current replica is missing for {}. {detail} Disk was not read, and this is not a failed closeout. The applying resolver already tried to re-register the replica. Reopen the document or reload the editor integration, then rerun `agent-doc session-check {}`. Do not force disk or recapture the response. Report this blocker; the recursive Stop may finish the turn.",
            file.display(),
            file.display(),
        ),
    }
}

/// Ask the applying resolver to rebuild the missing editor replica.
///
/// Status-only session-check only peeks. The replica contract (re-register,
/// then one terminal rebuild, then refuse disk while the editor is open) lives
/// on the applying read.
fn restore_missing_editor_replica(file: &Path) -> Result<()> {
    let source = "codex_stop_restore_missing_editor_replica";
    agent_doc_document_realtime_io::resolve_across_install_boundary(file, source, || {
        agent_doc_document_realtime_io::try_resolve_current_document_with_source(file, source)
            .map(|_| ())
    })
}

/// Status-only Stop inspection, or a response that must not fail the hook.
enum StopSessionObservation {
    Ready {
        report: agent_doc_session_check_io::SessionCheckReport,
        proven_content: Option<String>,
    },
    Respond(StopResponse),
}

/// Status-only Stop inspection, with one applying restore when the replica is
/// missing (`#stopmissingreplica`).
fn inspect_stop_session(file: &Path, stop_hook_active: bool) -> Result<StopSessionObservation> {
    let mut restore_attempted = false;
    loop {
        match agent_doc_session_check_io::inspect_read_only_for_stop(
            file,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        ) {
            Ok((report, proven_content)) => {
                return Ok(StopSessionObservation::Ready {
                    report,
                    proven_content,
                });
            }
            Err(err)
                if agent_doc_document_realtime_io::is_editor_attached_missing_replica_error(
                    &err,
                ) =>
            {
                let detail = format!("{err:#}");
                match missing_replica_disposition(
                    file,
                    stop_hook_active,
                    restore_attempted,
                    &detail,
                ) {
                    MissingReplicaDisposition::Restore => {
                        restore_attempted = true;
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!(
                                "codex_stop_missing_replica action=restore_editor_replica detail={}",
                                detail.replace('\n', " "),
                            ),
                        );
                        match restore_missing_editor_replica(file) {
                            Ok(()) => continue,
                            Err(restore_err) => {
                                let restore_detail = format!("{restore_err:#}");
                                agent_doc_ops_log_io::log_op(
                                    file,
                                    &format!(
                                        "codex_stop_missing_replica action=report_not_fail_closed detail={}",
                                        restore_detail.replace('\n', " "),
                                    ),
                                );
                                return Ok(StopSessionObservation::Respond(
                                    missing_replica_stop_response(
                                        file,
                                        stop_hook_active,
                                        &restore_detail,
                                    ),
                                ));
                            }
                        }
                    }
                    MissingReplicaDisposition::Report(response) => {
                        agent_doc_ops_log_io::log_op(
                            file,
                            "codex_stop_missing_replica action=report_not_fail_closed detail=still_missing_after_restore",
                        );
                        return Ok(StopSessionObservation::Respond(response));
                    }
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn apply_bound_stop(
    input: &StopInput,
    loaded_root: &Path,
    state: &SessionState,
    file: &Path,
    cleanup_roots: &[PathBuf],
) -> Result<StopResponse> {
    stop_phase("worker_completion_receipts");
    if let Err(error) =
        agent_doc_queue_io::codex_worker_completion::preserve_at_stop(file, &input.session_id)
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!("codex_worker_completion_evidence_failed error={error:#}"),
        );
    }
    stop_phase("session_check_inspect");
    let (report, proven_content) = match inspect_stop_session(file, input.stop_hook_active)? {
        StopSessionObservation::Ready {
            report,
            proven_content,
        } => (report, proven_content),
        StopSessionObservation::Respond(response) => return Ok(response),
    };
    if let Some(content) = proven_content {
        STOP_DOCUMENT_CACHE.with(|cache| cache.borrow_mut().insert(file.to_path_buf(), content));
        agent_doc_ops_log_io::log_op(file, "codex_stop_live_terminal_proof_reused");
    }
    if report.queue_apply_in_flight() {
        agent_doc_ops_log_io::log_op(
            file,
            "codex_stop_queue_apply_in_flight action=observe_existing_owner",
        );
        let reason = format!(
            "{} The existing document apply owner is still settling the boundary. Preserve its response and capture. After it finishes, check the same cycle with `agent-doc session-check {}`.",
            report.status.message(),
            file.display(),
        );
        return Ok(if input.stop_hook_active {
            StopResponse::RefuseExit { reason }
        } else {
            StopResponse::ContinueTurn {
                class: StopContinuationClass::Recovery,
                reason,
            }
        });
    }
    match report.status {
        agent_doc_session_check_io::SessionCheckStatus::Ok(_) => {
            // `#codexsubagentstop`: Codex collaboration workers can share the
            // parent session id while owning a distinct turn id. A clean
            // document here means the remaining work is continuation debt, not
            // closeout recovery; only the coordinator turn recorded by the
            // session ledger may inherit that queue handoff. Preserve legacy
            // parked rows with no turn identity.
            if !state.last_turn_id.trim().is_empty()
                && !input.turn_id.trim().is_empty()
                && state.last_turn_id != input.turn_id
            {
                agent_doc_ops_log_io::log_op(
                    file,
                    "codex_stop_foreign_turn_passed_through source=clean_session_turn_fence",
                );
                return Ok(StopResponse::AllowExit);
            }
            // Legacy renderer fixtures still exercise the former in-pane queue
            // selection order. Release builds hand off only after every
            // synchronous document observation below has completed.
            #[cfg(test)]
            {
                stop_phase("auto_queue_continuation");
                if let Some(response) =
                    queue_closeout_response(file, cleanup_roots, loaded_root, state, input, false)?
                {
                    return Ok(response);
                }
            }
            stop_phase("active_session_prompt_writeback");
            if let Some(response) = active_session_prompt_requires_writeback(
                file,
                cleanup_roots,
                loaded_root,
                state,
                input,
            )? {
                return Ok(response);
            }
            stop_phase("final_status_sync");
            if let Some((class, reason)) = final_owner_continuations(file, input.stop_hook_active)?
            {
                return Ok(StopResponse::ContinueTurn { class, reason });
            }
            // The queue handoff is the final document-observation boundary.
            // Everything below it is state-only binding cleanup and exit.
            #[cfg(not(test))]
            {
                stop_phase("auto_queue_continuation");
                if let Some(response) =
                    queue_closeout_response(file, cleanup_roots, loaded_root, state, input, false)?
                {
                    return Ok(response);
                }
            }
            stop_phase("settle_session_binding");
            settle_session_binding(file, cleanup_roots, loaded_root, state)?;
            Ok(StopResponse::AllowExit)
        }
        // `#steerinterruptexit`: steering pending after a committed cycle is a
        // success status for the CLI, but the Stop gate must still hand it back
        // before a final answer. Its message keeps the committed-prompt-diff
        // shape, so it takes the same in-pane steering path an `INTERRUPTED`
        // report from an older binary took; nothing below treats it as a failure.
        agent_doc_session_check_io::SessionCheckStatus::SteeringPending(reason)
        | agent_doc_session_check_io::SessionCheckStatus::Interrupted(reason) => {
            // Session-check reaches this guard only after proving the prior
            // response. A queue transition, not another response replay, is owed.
            if agent_doc_queue::transient_closeout::is_normal_closeout_failure(&reason) {
                return codex_transient_queue_continuation(input, file, reason);
            }
            // `#stopsteeringafterabandon`: the first Stop can fail before it
            // captures anything (for example, an operator edit temporarily
            // fragments an exchange marker). Once the harness turn ends, the
            // supervisor correctly abandons that empty preflight. A recursive
            // Stop still owns the same in-pane continuation, however, and the
            // unresolved steering must get a fresh cycle now rather than fall
            // through to "already continued once" and require an operator to
            // type `agent-doc <FILE>` manually.
            if let Some((cycle_id, prompt)) = reopen_abandoned_cycle_for_pending_steering(file)? {
                return Ok(StopResponse::ContinueTurn {
                    class: StopContinuationClass::Recovery,
                    reason: format!(
                        "agent-doc Stop hook opened successor cycle {cycle_id} for operator steering that outlived an empty abandoned predecessor in {disp}. Continue THIS turn and handle the steering by its previously supplied dispatch; wait for any dispatched worker result, then persist the completed answer through the normal agent-doc closeout. Pending steering begins: {prompt:?}. Do not send the final answer yet.",
                        disp = file.display(),
                    ),
                });
            }
            // `#stopterminalreapfirst`: a completed-item guard after a committed
            // cycle is residue from that terminal cycle, not proof that Codex's
            // latest chat text belongs to a new response cycle. Reopening here
            // used a predecessor's closing status as the response to an adjacent
            // auto-queue head when that status merely mentioned the head. Finish
            // the idempotent terminal maintenance first and never capture the
            // predecessor payload on this branch.
            let completed_pending_reap =
                agent_doc_session_check_io::is_completed_pending_reap_interruption(&reason);
            let completed_free_text_residue =
                agent_doc_session_check_io::is_completed_free_text_queue_residue_interruption(
                    &reason,
                );
            if (completed_pending_reap || completed_free_text_residue)
                && agent_doc_flow_io::closeout::cycle_already_committed(file).is_some()
            {
                let maintenance_kind = if completed_free_text_residue {
                    "answered_free_text_queue_residue"
                } else {
                    "completed_tracked_item_reap"
                };
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_terminal_reap_maintenance_started capture_skipped=true kind={maintenance_kind}"
                    ),
                );
                let answered_residue_has_post_commit_drift = if completed_free_text_residue {
                    match agent_doc_git_io::revision::show_head(file)? {
                        Some(head) => {
                            let current = fresh_document_content(
                                file,
                                "codex_stop_answered_residue_post_commit_drift",
                            )?;
                            agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(
                                &head,
                            ) != agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(
                                &current,
                            )
                        }
                        None => false,
                    }
                } else {
                    false
                };
                // `#qresiduestop`: the completed free-text guard names a
                // committed predecessor. Run the same queue catch-up that the
                // next admission would own before strict closeout; never let
                // the predecessor's closing assistant text become a response
                // to an adjacent queue head.
                let closeout_result = if completed_free_text_residue {
                    agent_doc_closeout_runtime_io::complete_answered_free_text_queue_residue(
                        file, false,
                    )
                } else {
                    agent_doc_closeout_runtime_io::complete_required_closeout(file, false)
                };
                // `#qresiduenextedit`: queue catch-up is deliberately unable to
                // commit through a newer operator-authored typed-component edit.
                // That typed refusal is a successful cycle boundary, not a Stop
                // failure: leave both the edit and any uncommitted answered-row
                // residue for the next admission, which owns their ordered
                // reconciliation. In particular, a recursive Codex Stop must not
                // surface this expected handoff as "Hook stopped".
                if completed_free_text_residue
                    && closeout_result
                        .as_ref()
                        .err()
                        .is_some_and(unanswered_edit_pending_commit_refusal)
                {
                    invalidate_stop_document_cache();
                    agent_doc_ops_log_io::log_op(
                        file,
                        "codex_stop_terminal_reap_handed_off capture_skipped=true kind=answered_free_text_queue_residue verdict=unanswered_edit_pending action=allow_exit (#qresiduenextedit)",
                    );
                    return Ok(StopResponse::AllowExit);
                }
                // Queue catch-up can now settle successfully while preserving a
                // newer typed edit outside the committed snapshot. That edit is
                // still next-cycle work: do not immediately select it using the
                // predecessor's recursive Stop invocation.
                if answered_residue_has_post_commit_drift
                    && (closeout_result.is_ok()
                        || closeout_result
                            .as_ref()
                            .err()
                            .is_some_and(transient_queue_closeout_refusal))
                {
                    invalidate_stop_document_cache();
                    agent_doc_ops_log_io::log_op(
                        file,
                        "codex_stop_terminal_reap_handed_off capture_skipped=true kind=answered_free_text_queue_residue verdict=unanswered_edit_pending action=allow_exit (#qresiduenextedit)",
                    );
                    return Ok(StopResponse::AllowExit);
                }
                invalidate_stop_document_cache();
                let (report, _) = match inspect_stop_session(file, input.stop_hook_active)? {
                    StopSessionObservation::Ready {
                        report,
                        proven_content,
                    } => (report, proven_content),
                    StopSessionObservation::Respond(response) => return Ok(response),
                };
                let status = report.status;
                let terminal_maintenance_still_pending = matches!(
                    &status,
                    agent_doc_session_check_io::SessionCheckStatus::Interrupted(message)
                        | agent_doc_session_check_io::SessionCheckStatus::SteeringPending(message)
                        if (completed_pending_reap
                            && agent_doc_session_check_io::is_completed_pending_reap_interruption(message))
                            || (completed_free_text_residue
                                && agent_doc_session_check_io::is_completed_free_text_queue_residue_interruption(message))
                );
                if !terminal_maintenance_still_pending {
                    let closeout_outcome = if closeout_result.is_ok() {
                        "closed"
                    } else {
                        "advanced_to_followup_guard"
                    };
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "codex_stop_terminal_reap_maintenance_settled capture_skipped=true kind={maintenance_kind} outcome={closeout_outcome}"
                        ),
                    );

                    if let Some(response) = queue_closeout_response(
                        file,
                        cleanup_roots,
                        loaded_root,
                        state,
                        input,
                        true,
                    )? {
                        return Ok(response);
                    }

                    return match status {
                        agent_doc_session_check_io::SessionCheckStatus::Ok(_) => apply_stop(input),
                        agent_doc_session_check_io::SessionCheckStatus::Interrupted(message)
                        | agent_doc_session_check_io::SessionCheckStatus::SteeringPending(
                            message,
                        ) => Ok(StopResponse::ContinueTurn {
                            class: StopContinuationClass::Recovery,
                            reason: format!(
                                "agent-doc Stop hook finished terminal completed-item maintenance for {}, but newer work still needs its owning turn. {} The predecessor assistant text was not replayed. Continue in-pane and do not send the final answer yet.",
                                file.display(),
                                message,
                            ),
                        }),
                    };
                }

                let closeout_note = closeout_result
                    .err()
                    .map(|err| format!(" Closeout maintenance reported: {err}."))
                    .unwrap_or_default();
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_terminal_reap_maintenance_still_pending capture_skipped=true kind={maintenance_kind}"
                    ),
                );
                let recovery = if completed_free_text_residue {
                    format!(
                        "Report this binary-owned maintenance failure and stop. Do not resubmit the response, strike the queue row by hand, or invoke preflight; the next `agent-doc {}` admission may retry the same catch-up.",
                        file.display(),
                    )
                } else {
                    format!(
                        "Run `agent-doc repair {}` and then `agent-doc session-check {}`.",
                        file.display(),
                        file.display(),
                    )
                };
                let message = format!(
                    "agent-doc Stop hook could not persist terminal completed-item maintenance for {}. {}{} The predecessor assistant text was not captured or replayed. {} Do not send the final answer yet.",
                    file.display(),
                    reason,
                    closeout_note,
                    recovery,
                );
                if input.stop_hook_active {
                    return Ok(StopResponse::RefuseExit { reason: message });
                }
                return Ok(StopResponse::ContinueTurn {
                    class: StopContinuationClass::Recovery,
                    reason: message,
                });
            }
            // A durable retained intent whose endpoint explicitly refused is
            // no longer an automatic-retry state. On the first Stop, hand the
            // exact operator remedy back to the agent so it can report the
            // blocker. On the recursive Stop after that report, allow the
            // answer through; repeating the same stop veto cannot create the
            // editor endpoint transition the remedy requires.
            if retained_closeout_needs_operator(&reason) {
                agent_doc_ops_log_io::log_op(
                    file,
                    "codex_stop_retained_closeout_needs_operator action=report_operator_blocker",
                );
                return Ok(needs_operator_stop_response(
                    file,
                    &input.session_id,
                    input.stop_hook_active,
                    format!(
                        "agent-doc Stop hook found a retained closeout that requires operator action for {}. {} Report this exact blocker and its recovery to the operator; do not resend or recapture the response, force disk, or keep retrying session-check. After reporting it, the recursive Stop may finish this turn while the durable capture remains retained.",
                        file.display(),
                        reason,
                    ),
                ));
            }
            // `#binaryownedfinalize`: once the response is durably captured, the
            // Stop hook is a status gate, not a request for another agent-authored
            // finalize attempt. Give the binary's keyed repair/commit operation a
            // bounded opportunity to finish through editor/CRDT authority. The
            // route-owned supervisor continues the same operation after this hook
            // returns if convergence takes longer.
            let binary_owned_closeout_pending = is_binary_owned_closeout_interruption(&reason);
            // The hook executes the freshly-installed binary even when the
            // route-owned supervisor still has an older inode. Resume the
            // existing keyed capture here as the version-independent liveness
            // boundary; strict repair preserves editor authority and never
            // recaptures or elects force-disk.
            match try_resume_captured_finalize_in_hook(file) {
                CapturedFinalizeHookResume::Closed => return apply_stop(input),
                CapturedFinalizeHookResume::NeedsOperator { reason } => {
                    return Ok(captured_finalize_needs_operator_response(
                        file,
                        &reason,
                        &input.session_id,
                        input.stop_hook_active,
                    ));
                }
                CapturedFinalizeHookResume::Pending => {}
            }
            if binary_owned_closeout_pending {
                agent_doc_ops_log_io::log_op(file, "codex_stop_binary_owned_closeout_pending");
                let display = file.display();
                let message = format!(
                    "agent-doc Stop hook found a binary-owned closeout still converging for {display}. {reason} The captured response is retained and the agent-doc binary/supervisor owns the keyed editor/CRDT retry and terminal commit. Do not recapture the response, rerun finalize, kill the controller, or use `--force-disk`; only re-check session status after the binary reports recovery, unless it explicitly reports `needs_operator`. Do not send the final answer yet."
                );
                if input.stop_hook_active {
                    return Ok(StopResponse::RefuseExit { reason: message });
                }
                return Ok(StopResponse::ContinueTurn {
                    class: StopContinuationClass::Recovery,
                    reason: message,
                });
            }
            // A recursive Stop normally acts only as a status gate. The one
            // exception is fresh prompt work sitting behind a committed
            // predecessor: there is no open cycle to duplicate, and telling
            // the agent to run `finalize` is impossible because finalize must
            // reject that terminal predecessor. Reuse the same binary-owned
            // reopen/capture/closeout path as the first Stop invocation.
            // `#fpestopreplay`: a committed cycle that already settled THIS turn's
            // prompt owns the turn's answer. The unresolved prompt diff session-check
            // reports is newer work (typically a recurring queue head the committed
            // response already answered once), and Codex's closing chat message is a
            // restatement of the committed answer, not an answer to that diff.
            // Reopening a cycle to capture it replayed console status into the
            // document as operator prompts (src/haiven-dev/tasks/fpe.md,
            // 2026-09-28). Neither reopen nor capture; direct the agent to answer the
            // fresh diff in-pane instead.
            if is_committed_prompt_diff_interruption(&reason)
                && agent_doc_flow_io::closeout::cycle_already_committed(file).is_some()
                && committed_cycle_settled_prompt_debt(file, state)?
                && let Some(response) =
                    committed_prompt_diff_stop_response(file, &reason, input.stop_hook_active)?
            {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_post_commit_replay_skipped file={} reason=committed_cycle_settled_turn_prompt stop_hook_active={}",
                        file.display(),
                        input.stop_hook_active,
                    ),
                );
                return Ok(response);
            }
            // `#activechatstoprecovery`: an unproven active-session drift has
            // no steering marker by definition, so it is not a committed
            // prompt-diff interruption. It nevertheless owns the same
            // recursive Stop recovery boundary: the first Stop can discover
            // that its closing payload is already committed and ask Codex for
            // a response to the active chat prompt; the recursive Stop must
            // capture that fresh response instead of refusing forever with
            // "already continued once".
            let recursive_post_commit_prompt = input.stop_hook_active
                && (is_committed_prompt_diff_interruption(&reason)
                    || is_active_session_post_commit_drift_interruption(&reason))
                && agent_doc_flow_io::closeout::cycle_already_committed(file).is_some()
                && matches!(
                    agent_doc_template::replay_guard::classify_replay_payload(
                        &input.last_assistant_message
                    ),
                    agent_doc_template::replay_guard::ReplayPayloadClassification::Replayable(_)
                );
            let recursive_steering_successor =
                input.stop_hook_active && stop_steering_continuation_cycle_is_open(file)?;
            let mut payload_already_committed = false;
            if !input.stop_hook_active
                || recursive_post_commit_prompt
                || recursive_steering_successor
            {
                let stop_closeout = match attempt_stop_closeout(file, state, input) {
                    Ok(stop_closeout) => stop_closeout,
                    Err(err) => {
                        agent_doc_ops_log_io::log_op(
                            file,
                            &format!("codex_stop_auto_close_failed err={err}"),
                        );
                        return Ok(StopResponse::ContinueTurn {
                            class: StopContinuationClass::Recovery,
                            reason: format!(
                                "agent-doc Stop hook intercepted an unfinished document cycle for {}. The hook wrote or recovered the response but could not finish the required commit boundary: {err}. Do not send the final answer yet. Finish the commit boundary for this turn with `agent-doc commit {}` and end with `agent-doc session-check {}`.",
                                file.display(),
                                file.display(),
                                file.display()
                            ),
                        });
                    }
                };
                match stop_closeout {
                    StopCloseAttempt::Closed => {
                        if recursive_steering_successor {
                            agent_doc_ops_log_io::log_op(
                                file,
                                "codex_stop_steering_continuation_auto_closed source=recursive_stop",
                            );
                        }
                        if recursive_post_commit_prompt {
                            agent_doc_ops_log_io::log_op(
                                file,
                                "codex_stop_post_commit_prompt_auto_closed source=recursive_stop",
                            );
                        }
                        if let Some(response) = queue_closeout_response(
                            file,
                            cleanup_roots,
                            loaded_root,
                            state,
                            input,
                            false,
                        )? {
                            return Ok(response);
                        }
                        settle_session_binding(file, cleanup_roots, loaded_root, state)?;
                        return Ok(StopResponse::AllowExit);
                    }
                    StopCloseAttempt::AlreadyCommitted => {
                        // `#fixlazilycodex`: the closing text is the committed
                        // closeout's own; it answers nothing new, so it is
                        // never recaptured. Session-check still reports work
                        // behind the commit: fresh prompt work is handed back
                        // in-pane (the `#fpestopreplay` response); any other
                        // interruption falls through to the plain hand-back
                        // below with capture skipped.
                        if is_committed_prompt_diff_interruption(&reason)
                            && let Some(response) = committed_prompt_diff_stop_response(
                                file,
                                &reason,
                                input.stop_hook_active,
                            )?
                        {
                            return Ok(response);
                        }
                        payload_already_committed = true;
                    }
                    StopCloseAttempt::UnansweredEditPending => {
                        agent_doc_ops_log_io::log_op(
                            file,
                            "codex_stop_unanswered_edit_pending action=allow_exit_next_cycle (#stopnextedit)",
                        );
                        return Ok(StopResponse::AllowExit);
                    }
                    StopCloseAttempt::QueueDebt { reason } => {
                        return codex_transient_queue_continuation(input, file, reason);
                    }
                    StopCloseAttempt::DeferredToDurableOwner => {
                        return Ok(StopResponse::AllowExit);
                    }
                    StopCloseAttempt::RepairDeferredToDurableOwner { note } => {
                        return await_durable_owner_repair_deferral(file, &note, input);
                    }
                    StopCloseAttempt::CapturedByBackgroundOwner { note } => {
                        return Ok(durable_owner_repair_deferral_response(
                            file,
                            &note,
                            input.stop_hook_active,
                        ));
                    }
                    StopCloseAttempt::StillOpen { note } => {
                        return Ok(StopResponse::ContinueTurn {
                            class: StopContinuationClass::Recovery,
                            reason: format!(
                                "agent-doc Stop hook intercepted an unfinished document cycle for {}. {}{} Do not send the final answer yet. If the response is missing from the document, run `agent-doc repair {}` first. Then finish the commit boundary for this turn and end with `agent-doc session-check {}`.",
                                file.display(),
                                reason,
                                note,
                                file.display(),
                                file.display()
                            ),
                        });
                    }
                    StopCloseAttempt::NotPossible => {}
                }
            }

            let capture_note = if input.stop_hook_active || payload_already_committed {
                String::new()
            } else {
                capture_assistant_text(file, state, input)
            };
            let display = file.display();
            if input.stop_hook_active {
                if let Some(response) =
                    committed_prompt_diff_stop_response(file, &reason, input.stop_hook_active)?
                {
                    return Ok(response);
                }
                return Ok(StopResponse::RefuseExit {
                    reason: format!(
                        "agent-doc Stop hook already continued once for {display}, but the cycle is still open. {reason}{capture_note}"
                    ),
                });
            }
            Ok(StopResponse::ContinueTurn {
                class: StopContinuationClass::Recovery,
                reason: format!(
                    "agent-doc Stop hook intercepted an unfinished document cycle for {display}. {reason}{capture_note} Do not send the final answer yet. If the response is missing from the document, run `agent-doc repair {display}` first. Then finish the commit boundary for this turn and end with `agent-doc session-check {display}`."
                ),
            })
        }
    }
}

fn try_resume_captured_finalize_in_hook(file: &Path) -> CapturedFinalizeHookResume {
    invalidate_stop_document_cache();
    let Some(key) = agent_doc_repair_command_io::captured_finalize_resume_key(file)
        .ok()
        .flatten()
    else {
        return CapturedFinalizeHookResume::Pending;
    };
    // Stop is a status gate, not the retry owner. The supervisor reacts to the
    // retained state edge after this single opportunistic attempt.
    const MAX_ATTEMPTS: u32 = 1;
    for attempt in 1..=MAX_ATTEMPTS {
        match agent_doc_repair_command_io::resume_captured_finalize(file, &key) {
            agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. } => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_captured_finalize_resume_committed cycle_id={} capture_id={} response_sha256={} attempt={} authority=editor_crdt",
                        key.cycle_id, key.capture_id, key.response_sha256, attempt,
                    ),
                );
                return CapturedFinalizeHookResume::Closed;
            }
            agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::ClosedIgnoredPath => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_captured_finalize_resume_closed_ignored_path cycle_id={} capture_id={} response_sha256={} attempt={} outcome=terminal_without_commit",
                        key.cycle_id, key.capture_id, key.response_sha256, attempt,
                    ),
                );
                return CapturedFinalizeHookResume::Closed;
            }
            agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::RetainedDeliverySettled => {
                return CapturedFinalizeHookResume::Pending;
            }
            agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Superseded => {
                return if agent_doc_session_check_io::inspect_read_only_for_stop(
                    file,
                    &agent_doc_closeout_runtime_io::session_check_effects(),
                )
                .is_ok_and(|(report, _)| !report.status.is_failure())
                {
                    CapturedFinalizeHookResume::Closed
                } else {
                    CapturedFinalizeHookResume::Pending
                };
            }
            agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::WaitingForSignal {
                reason,
            } => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_captured_finalize_resume_waiting_for_state cycle_id={} capture_id={} response_sha256={} attempt={} reason_bytes={} action=await_controller_state_edge",
                        key.cycle_id,
                        key.capture_id,
                        key.response_sha256,
                        attempt,
                        reason.len(),
                    ),
                );
                return CapturedFinalizeHookResume::Pending;
            }
            agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::RetryAt {
                reason,
                retry_at_secs,
            } => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_captured_finalize_resume_lease_retry cycle_id={} capture_id={} response_sha256={} attempt={} retry_at_secs={} reason_bytes={} action=await_supervisor_timer_edge",
                        key.cycle_id,
                        key.capture_id,
                        key.response_sha256,
                        attempt,
                        retry_at_secs,
                        reason.len(),
                    ),
                );
                return CapturedFinalizeHookResume::Pending;
            }
            agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::RetryableEffect {
                reason,
            } => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_captured_finalize_resume_retry cycle_id={} capture_id={} response_sha256={} attempt={} reason_bytes={} action=retry_without_disk_write",
                        key.cycle_id,
                        key.capture_id,
                        key.response_sha256,
                        attempt,
                        reason.len(),
                    ),
                );
                if attempt < MAX_ATTEMPTS {
                    std::thread::sleep(
                        agent_doc_supervisor::idle_watch::captured_finalize_resume_retry_delay(
                            attempt,
                        ),
                    );
                }
            }
            agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Unlandable {
                reason,
                recovery,
            } => {
                // GH 90: deterministic refusal; retrying inside the Stop hook
                // cannot change it. Surface the reason and the recovery once.
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_captured_finalize_resume_unlandable cycle_id={} capture_id={} response_sha256={} reason_bytes={} action=stop_retrying recovery=\"{recovery}\"",
                        key.cycle_id,
                        key.capture_id,
                        key.response_sha256,
                        reason.len(),
                    ),
                );
                eprintln!("[agent-doc] {reason}");
                return CapturedFinalizeHookResume::NeedsOperator {
                    reason: format!("{reason} Recovery: {recovery}."),
                };
            }
            agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::NeedsOperator {
                reason,
            } => {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_captured_finalize_resume_needs_operator cycle_id={} capture_id={} response_sha256={} reason_bytes={} action=retain_without_mutation",
                        key.cycle_id,
                        key.capture_id,
                        key.response_sha256,
                        reason.len(),
                    ),
                );
                return CapturedFinalizeHookResume::NeedsOperator { reason };
            }
        }
    }
    CapturedFinalizeHookResume::Pending
}

fn is_binary_owned_closeout_interruption(reason: &str) -> bool {
    !retained_closeout_needs_operator(reason)
        && (reason.contains("closeout blocked by `editor_convergence_required`")
            || (reason.contains("editor_convergence_required")
                && reason.contains("operator_text_authority_v1"))
            || (reason.contains("binary-owned response delivery `")
                && reason.contains(" is retained for `")
                && agent_doc_session_check_io::is_self_converging_interruption(reason))
            || (reason.contains("cycle `")
                && reason.contains(" is still `write_applied`")
                && reason.contains("response write landed but no terminal commit followed")))
}

fn retained_closeout_needs_operator(reason: &str) -> bool {
    reason.contains(agent_doc_session_check_io::RETAINED_PENDING_NEEDS_OPERATOR_TOKEN)
}

/// Open the successor owned by a recursive Stop when its predecessor was an
/// empty preflight abandoned after the first Stop returned.
///
/// This is deliberately derived from typed cycle and steering observations,
/// not from the human-readable `session-check` string. Only the exact
/// `cancel_preflight_cycle_abandoned` shape qualifies; an abandoned cycle with
/// a capture, or one without unresolved steering, keeps the ordinary bounded
/// Stop behavior.
fn reopen_abandoned_cycle_for_pending_steering(file: &Path) -> Result<Option<(String, String)>> {
    let Some(cycle) = agent_doc_cycle_state_io::load(file)? else {
        return Ok(None);
    };
    if cycle.phase != agent_doc_turn::CyclePhase::Abandoned
        || cycle.last_event != "cancel_preflight_cycle_abandoned"
        || cycle.capture_id.is_some()
        || cycle.response_sha256.is_some()
    {
        return Ok(None);
    }

    let current = current_document_content(file, "codex_stop_abandoned_steering_successor")?;
    let items =
        agent_doc_session_check_io::midturn_steering::pending_steering_items(file, &current);
    let Some(first) = items.first() else {
        return Ok(None);
    };
    let head = agent_doc_git_io::revision::show_head(file)?.ok_or_else(|| {
        anyhow::anyhow!(
            "cannot open a Stop steering successor for {} without a committed HEAD baseline",
            file.display()
        )
    })?;
    let opened = agent_doc_cycle_state_io::start_stop_steering_continuation_preflight(
        file,
        Some(&head),
        Some(&current),
    )?;
    anyhow::ensure!(
        opened.last_event == agent_doc_cycle_state_io::CODEX_STOP_STEERING_CONTINUATION_EVENT,
        "Stop steering successor {} lost its durable origin event",
        opened.cycle_id
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "codex_stop_abandoned_steering_successor_opened previous_cycle_id={} cycle_id={} items={} source=typed_pending_steering",
            cycle.cycle_id,
            opened.cycle_id,
            items.len(),
        ),
    );
    Ok(Some((
        opened.cycle_id,
        first_nonempty_prompt_line(&first.verbatim),
    )))
}

fn stop_steering_continuation_cycle_is_open(file: &Path) -> Result<bool> {
    Ok(agent_doc_cycle_state_io::load(file)?.is_some_and(|cycle| {
        cycle.phase == agent_doc_turn::CyclePhase::PreflightStarted
            && cycle.last_event == agent_doc_cycle_state_io::CODEX_STOP_STEERING_CONTINUATION_EVENT
            && cycle.capture_id.is_none()
            && cycle.response_sha256.is_none()
    }))
}

fn committed_prompt_diff_stop_response(
    file: &Path,
    reason: &str,
    stop_hook_active: bool,
) -> Result<Option<StopResponse>> {
    #[cfg(not(test))]
    {
        let _ = stop_hook_active;
        committed_prompt_diff_background_handoff_response(file, reason)
    }
    #[cfg(test)]
    {
        committed_prompt_diff_stop_response_with(
            file,
            reason,
            stop_hook_active,
            agent_doc_controller_io::project_controller::supervisor_drain_readiness_for_doc,
        )
    }
}

#[cfg(test)]
fn committed_prompt_diff_stop_response_with(
    file: &Path,
    reason: &str,
    stop_hook_active: bool,
    drain_readiness: impl FnOnce(&Path) -> agent_doc_controller::status::SupervisorDrainReadiness,
) -> Result<Option<StopResponse>> {
    if !is_committed_prompt_diff_interruption(reason) {
        return Ok(None);
    }
    // `#claimedstopforward`: the shared steering classifier has already
    // decided who owns each prompt-bearing edit. A queue edit routed to a live
    // claim owner is not fresh work for the coordinator merely because the
    // predecessor cycle committed before Stop observed the edit. Recompute the
    // typed items from current document authority so this path agrees with the
    // mid-turn hook; if every item is forwarded, let the coordinator stop.
    // Mixed edits still re-enter for the first item that has no external owner.
    let current = current_document_content(file, "codex_stop_committed_prompt_diff")?;
    let pending =
        agent_doc_session_check_io::midturn_steering::pending_steering_items(file, &current);
    let coordinator_item = pending
        .iter()
        .find(|item| item.dispatch.as_str() != "forward_to_owner");
    let coordinator_prompt = coordinator_item.map(|item| item.verbatim.clone());
    let disp = file.display().to_string();
    // `#reportedrelease`: a queue line whose worker already reported is
    // coordinator closeout work. Use the same attempt-specific instructions
    // as mid-turn steering.
    if let Some(item) = coordinator_item
        && item.dispatch.as_str() == "persist_reported"
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "codex_stop_committed_prompt_diff_reported_worker_unpersisted owner={} item_bytes={} (#reportedrelease)",
                item.owner.as_deref().unwrap_or("-"),
                item.verbatim.trim().len(),
            ),
        );
        return Ok(Some(StopResponse::ContinueTurn {
            class: StopContinuationClass::SessionWriteback,
            reason: format!(
                "agent-doc Stop hook found a reported worker attempt for {disp} that still needs coordinator closeout. {} Do NOT send the final answer yet.",
                item.reported_instruction_in(Some(&current), &disp),
            ),
        }));
    }
    let queue_close = coordinator_item
        .filter(|item| !agent_doc_session_check_io::midturn_steering::is_exchange_item(item))
        .map(|item| {
            format!(
                " It is a queue line: {}; that closeout strikes it.",
                agent_doc_queue::claim_release_receipt::queue_line_closeout_in(
                    Some(&current),
                    &disp,
                    &item.verbatim,
                    item.owner.as_deref().zip(item.generation),
                )
            )
        })
        .unwrap_or_default();
    if !pending.is_empty() && coordinator_prompt.is_none() {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "codex_stop_committed_prompt_diff_forwarded_to_claim_owners items={} action=continue (#claimedstopforward)",
                pending.len(),
            ),
        );
        return Ok(Some(StopResponse::AllowExit));
    }
    // `#selfsteer`: steering retires a claimed row's unchanged addition as the
    // claimer's own bookkeeping, so a prompt forwarded to a live claim owner no
    // longer appears in `pending` at all. The interruption still names it as
    // its prompt target; it remains the owner's work, not fresh coordinator
    // work. A reported attempt is coordinator closeout and still re-enters.
    if pending.is_empty()
        && let Some(owner) = prompt_target_from_interruption_reason(reason)
            .and_then(|target| live_unreported_claim_owner(file, &current, &target))
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "codex_stop_committed_prompt_diff_forwarded_to_claim_owners items=0 retired_claimed_addition=1 owner={owner} action=continue (#claimedstopforward #selfsteer)",
            ),
        );
        return Ok(Some(StopResponse::AllowExit));
    }
    // `#queuetypingsteer`: a `content_edit` is the operator's own edit inside an
    // existing queue item or prompt; name that edit, not some other prompt the
    // exchange happens to hold.
    let steering_is_content_edit = reason.find("content_edit:").is_some_and(|at| {
        reason
            .find("prompt_target:")
            .is_none_or(|target| at < target)
    });
    let prompt = if coordinator_prompt.is_some() {
        coordinator_prompt
    } else if steering_is_content_edit {
        prompt_target_from_interruption_reason(reason)
    } else {
        agent_doc_session_check_io::unresolved_exchange_prompt(file)?
            .or_else(|| prompt_target_from_interruption_reason(reason))
    }
    .unwrap_or_else(|| "the unresolved exchange prompt".to_string());
    // `#steeringwake`: session-check can surface the same fresh post-commit
    // steering as `SteeringPending` instead of the clean-session path handled
    // by `active_session_prompt_requires_writeback_with`. Preserve the same
    // receiver-first contract here: on the first Stop, a ready supervisor owns
    // the reactive idle wake, so do not emit Codex's `Blocked by hook` wire
    // response. A recursive Stop has already handed this work in-pane and must
    // retain that answer path rather than yielding it away.
    if !stop_hook_active
        && let Some(previous_cycle_id) = agent_doc_flow_io::closeout::cycle_already_committed(file)
    {
        let readiness = drain_readiness(file);
        if let agent_doc_controller::status::SupervisorDrainReadiness::Ready { supervisor_pid } =
            readiness
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "codex_stop_post_commit_prompt_supervisor_yield previous_cycle_id={} supervisor_pid={} prompt_bytes={} prompt_sha256={} successor_opened=false capture_skipped=true action=allow_exit source=committed_prompt_diff (#steeringwake)",
                    previous_cycle_id,
                    supervisor_pid,
                    prompt.len(),
                    agent_doc_hash::content_hash(&prompt),
                ),
            );
            return Ok(Some(StopResponse::AllowExit));
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "codex_stop_post_commit_prompt_supervisor_yield_unavailable previous_cycle_id={} supervisor_drain_readiness={} supervisor_pid={} action=continue_in_pane source=committed_prompt_diff (#steeringwake)",
                previous_cycle_id,
                readiness.reason(),
                readiness
                    .supervisor_pid()
                    .map_or_else(|| "-".to_string(), |pid| pid.to_string()),
            ),
        );
    }
    Ok(Some(StopResponse::ContinueTurn {
        class: StopContinuationClass::SessionWriteback,
        reason: format!(
            "agent-doc Stop hook found fresh unresolved exchange work for {disp} after the previous cycle was already committed. Continue THIS turn in-pane: answer {prompt:?} in {disp} and persist with `agent-doc finalize {disp}` (or `agent-doc write --commit {disp}`).{queue_close} Do NOT send the final answer yet.",
            prompt = first_nonempty_prompt_line(&prompt),
        ),
    }))
}

/// The owner of a live, unreported claim attempt on the queue row `target`.
#[cfg(test)]
fn live_unreported_claim_owner(file: &Path, content: &str, target: &str) -> Option<String> {
    let identity = agent_doc_queue::queue_claim::claim_identity(target);
    agent_doc_queue_io::queue_claim::active_claims_for_content(file, content)
        .ok()?
        .into_iter()
        .find(|claim| {
            claim.state != agent_doc_queue::queue_claim::QueueClaimState::Reported
                && agent_doc_queue::queue_claim::claim_identity(&claim.item_text) == identity
        })
        .map(|claim| claim.owner)
}

fn committed_prompt_diff_background_handoff_response(
    file: &Path,
    reason: &str,
) -> Result<Option<StopResponse>> {
    if !is_committed_prompt_diff_interruption(reason) {
        return Ok(None);
    }
    let Some(previous_cycle_id) = agent_doc_flow_io::closeout::cycle_already_committed(file) else {
        return Ok(None);
    };
    // A committed prompt diff is new work beyond the terminal closeout
    // frontier. Stop must not materialize queue authority, choose an owner, or
    // open a successor cycle while the UI waits. The supervisor/controller
    // consumes the typed steering ingress asynchronously, including when its
    // process needs to be started or recovered.
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "codex_stop_post_commit_steering_background_handoff previous_cycle_id={} successor_opened=false capture_skipped=true action=allow_exit (#steeringwake)",
            previous_cycle_id,
        ),
    );
    Ok(Some(StopResponse::AllowExit))
}

fn active_session_prompt_requires_writeback(
    file: &Path,
    roots: &[PathBuf],
    loaded_root: &Path,
    state: &SessionState,
    input: &StopInput,
) -> Result<Option<StopResponse>> {
    #[cfg(not(test))]
    {
        active_exchange_prompt_requires_writeback(file, roots, loaded_root, state, input)
    }
    #[cfg(test)]
    {
        active_session_prompt_requires_writeback_with(
            file,
            roots,
            loaded_root,
            state,
            input,
            agent_doc_controller_io::project_controller::supervisor_drain_readiness_for_doc,
        )
    }
}

/// [`active_session_prompt_requires_writeback`] with the supervisor readiness
/// probe injected.
#[cfg(test)]
fn active_session_prompt_requires_writeback_with(
    file: &Path,
    roots: &[PathBuf],
    loaded_root: &Path,
    state: &SessionState,
    input: &StopInput,
    drain_readiness: impl FnOnce(&Path) -> agent_doc_controller::status::SupervisorDrainReadiness,
) -> Result<Option<StopResponse>> {
    let prompt = match active_session_prompt_or_queue_head(file)? {
        Some(prompt) => prompt,
        None => {
            let Some(prompt) = prompt_writeback_debt(state, &input.turn_id) else {
                return Ok(None);
            };
            if committed_cycle_settled_prompt_debt(file, state)? {
                return Ok(None);
            }
            let content = current_document_content(file, "codex_stop_same_turn_prompt_debt")?;
            if agent_doc_turn::closeout_signal::exchange_contains_prompt_line(&content, prompt) {
                return Ok(None);
            }
            prompt.to_string()
        }
    };

    // `#postcommitpromptownership`: the first Stop after a committed cycle can
    // observe a queue item that appeared after that cycle while Codex still
    // supplies the predecessor turn's closing chat summary. Textual novelty is
    // not proof that the summary answers the new item: the committed cycle's
    // prompt binding is the durable ownership fact. A ready supervisor already
    // owns a reactive idle steering wake for this document, so let Codex finish
    // this turn without emitting its necessarily `Blocked by hook` Stop wire
    // response. Crucially, do this BEFORE opening the successor: its baseline
    // would otherwise absorb the new prompt and hide it from the steering wake.
    // Without a proven receiver, retain the bounded in-pane successor fallback
    // so the prompt cannot be stranded.
    if !input.stop_hook_active
        && let Some(previous_cycle_id) = agent_doc_flow_io::closeout::cycle_already_committed(file)
        && committed_cycle_settled_prompt_debt(file, state)?
    {
        let readiness = drain_readiness(file);
        if let agent_doc_controller::status::SupervisorDrainReadiness::Ready { supervisor_pid } =
            readiness
        {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "codex_stop_post_commit_prompt_supervisor_yield previous_cycle_id={} supervisor_pid={} prompt_bytes={} prompt_sha256={} successor_opened=false capture_skipped=true action=allow_exit source=settled_prompt_debt (#steeringwake)",
                    previous_cycle_id,
                    supervisor_pid,
                    prompt.len(),
                    agent_doc_hash::content_hash(&prompt),
                ),
            );
            return Ok(Some(StopResponse::AllowExit));
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "codex_stop_post_commit_prompt_supervisor_yield_unavailable previous_cycle_id={} supervisor_drain_readiness={} supervisor_pid={} action=open_successor source=settled_prompt_debt (#steeringwake)",
                previous_cycle_id,
                readiness.reason(),
                readiness
                    .supervisor_pid()
                    .map_or_else(|| "-".to_string(), |pid| pid.to_string()),
            ),
        );
        let current = current_document_content(file, "codex_stop_post_commit_prompt_successor")?;
        let head = agent_doc_git_io::revision::show_head(file)?.ok_or_else(|| {
            anyhow::anyhow!(
                "cannot open a post-commit Stop successor for {} without a committed HEAD baseline",
                file.display()
            )
        })?;
        let opened = agent_doc_cycle_state_io::start_stop_steering_continuation_preflight(
            file,
            Some(&head),
            Some(&current),
        )?;
        anyhow::ensure!(
            opened.last_event == agent_doc_cycle_state_io::CODEX_STOP_STEERING_CONTINUATION_EVENT,
            "post-commit Stop successor {} lost its durable origin event",
            opened.cycle_id
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "codex_stop_post_commit_prompt_successor_opened previous_cycle_id={} cycle_id={} capture_skipped=true source=settled_prompt_debt",
                previous_cycle_id, opened.cycle_id,
            ),
        );
        return Ok(Some(StopResponse::ContinueTurn {
            class: StopContinuationClass::SessionWriteback,
            reason: format!(
                "agent-doc Stop hook opened successor cycle {cycle_id} for fresh post-commit session work in {disp}. The previous closing assistant text belongs to committed predecessor {previous_cycle_id} and was deliberately not captured. Active prompt: {prompt:?}. Continue THIS turn in-pane, answer that prompt, and persist through the normal agent-doc closeout. Do not send the final answer yet.",
                cycle_id = opened.cycle_id,
                disp = file.display(),
                prompt = first_nonempty_prompt_line(&prompt),
            ),
        }));
    }

    // `#stopwritebackfirst`: prompt debt plus a replayable answer is enough to
    // attempt the binary-owned closeout. Requiring an already-committed
    // predecessor here left an admitted/open cycle on the slower fallback:
    // Codex first rendered the answer, then rendered the Stop continuation as
    // `Blocked by hook`, and only the continuation could call finalize. The
    // closeout routine already proves capture, editor delivery, and commit, so
    // attempt it before exposing any continuation wire response.
    let mut payload_already_committed = false;
    if matches!(
        agent_doc_template::replay_guard::classify_replay_payload(&input.last_assistant_message),
        agent_doc_template::replay_guard::ReplayPayloadClassification::Replayable(_)
    ) {
        match attempt_stop_closeout(file, state, input)? {
            // `#fixlazilycodex`: the closing text is already committed, so it
            // is not this prompt's answer and must not be recaptured. The
            // prompt is still real session work; hand it back in-pane below.
            StopCloseAttempt::AlreadyCommitted => payload_already_committed = true,
            StopCloseAttempt::Closed => {
                settle_session_binding(file, roots, loaded_root, state)?;
                agent_doc_ops_log_io::log_op(
                    file,
                    "codex_stop_prompt_writeback_auto_closed source=exact_thread_prompt_debt",
                );
                return Ok(Some(StopResponse::AllowExit));
            }
            StopCloseAttempt::UnansweredEditPending => {
                agent_doc_ops_log_io::log_op(
                    file,
                    "codex_stop_prompt_writeback_next_cycle action=allow_exit (#stopnextedit)",
                );
                return Ok(Some(StopResponse::AllowExit));
            }
            StopCloseAttempt::QueueDebt { reason } => {
                return codex_transient_queue_continuation(input, file, reason).map(Some);
            }
            StopCloseAttempt::DeferredToDurableOwner => {
                agent_doc_ops_log_io::log_op(
                    file,
                    "codex_stop_prompt_writeback_closeout_deferred owner=durable_retained_capture",
                );
                return Ok(Some(StopResponse::AllowExit));
            }
            StopCloseAttempt::RepairDeferredToDurableOwner { note } => {
                return await_durable_owner_repair_deferral(file, &note, input).map(Some);
            }
            StopCloseAttempt::CapturedByBackgroundOwner { note } => {
                return Ok(Some(durable_owner_repair_deferral_response(
                    file,
                    &note,
                    input.stop_hook_active,
                )));
            }
            StopCloseAttempt::StillOpen { note } => {
                return Ok(Some(StopResponse::ContinueTurn {
                    class: StopContinuationClass::SessionWriteback,
                    reason: format!(
                        "agent-doc Stop hook attempted binary-owned closeout for session prompt work in {disp}, retained the response under that cycle, but could not finish closeout.{note} Do not recapture the response or rerun finalize/write. Run `agent-doc session-check {disp}` and let the binary-owned keyed retry finish.",
                        disp = file.display(),
                    ),
                }));
            }
            StopCloseAttempt::NotPossible => {}
        }
    }
    let capture_note = if input.stop_hook_active || payload_already_committed {
        String::new()
    } else {
        capture_assistant_text(file, state, input)
    };
    Ok(Some(StopResponse::ContinueTurn {
        class: StopContinuationClass::SessionWriteback,
        reason: format!(
            "agent-doc Stop hook found active session-document work for {disp} that has not crossed the binary-owned write boundary. Active prompt: {prompt:?}. Continue THIS turn in-pane and persist with `agent-doc finalize {disp}` or `agent-doc write --commit {disp}`, then run `agent-doc session-check {disp}`. Do not send the final answer yet.{capture_note}",
            disp = file.display(),
            prompt = first_nonempty_prompt_line(&prompt),
        ),
    }))
}

fn active_exchange_prompt_requires_writeback(
    file: &Path,
    roots: &[PathBuf],
    loaded_root: &Path,
    state: &SessionState,
    input: &StopInput,
) -> Result<Option<StopResponse>> {
    stop_phase("active_exchange_prompt");
    let content = current_document_content(file, "codex_stop_active_exchange_prompt")?;
    let Some(prompt) =
        agent_doc_turn::exchange_tail::unresolved_exchange_prompt_in_content(&content)
    else {
        return Ok(None);
    };

    // `#postcommitpromptownership`: fresh exchange work beyond a committed
    // predecessor is background steering. Supervisor availability is not part
    // of the synchronous closeout contract: its typed ingress is durable and
    // the controller owns start/recovery. Never open a successor from Stop.
    if let Some(previous_cycle_id) = agent_doc_flow_io::closeout::cycle_already_committed(file)
        && committed_cycle_settled_prompt_debt(file, state)?
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "codex_stop_post_commit_exchange_background_handoff previous_cycle_id={} prompt_bytes={} prompt_sha256={} successor_opened=false capture_skipped=true action=allow_exit source=settled_prompt_debt (#steeringwake)",
                previous_cycle_id,
                prompt.len(),
                agent_doc_hash::content_hash(&prompt),
            ),
        );
        return Ok(Some(StopResponse::AllowExit));
    }

    // `#stopwritebackfirst`: prompt debt plus a replayable answer is enough to
    // attempt the binary-owned closeout. Requiring an already-committed
    // predecessor here left an admitted/open cycle on the slower fallback:
    // Codex first rendered the answer, then rendered the Stop continuation as
    // `Blocked by hook`, and only the continuation could call finalize. The
    // closeout routine already proves capture, editor delivery, and commit, so
    // attempt it before exposing any continuation wire response.
    let mut payload_already_committed = false;
    if matches!(
        agent_doc_template::replay_guard::classify_replay_payload(&input.last_assistant_message),
        agent_doc_template::replay_guard::ReplayPayloadClassification::Replayable(_)
    ) {
        match attempt_stop_closeout(file, state, input)? {
            // `#fixlazilycodex`: the closing text is already committed, so it
            // is not this prompt's answer and must not be recaptured. The
            // prompt is still real session work; hand it back in-pane below.
            StopCloseAttempt::AlreadyCommitted => payload_already_committed = true,
            StopCloseAttempt::Closed => {
                settle_session_binding(file, roots, loaded_root, state)?;
                agent_doc_ops_log_io::log_op(
                    file,
                    "codex_stop_prompt_writeback_auto_closed source=exact_thread_prompt_debt",
                );
                return Ok(Some(StopResponse::AllowExit));
            }
            StopCloseAttempt::UnansweredEditPending => {
                agent_doc_ops_log_io::log_op(
                    file,
                    "codex_stop_prompt_writeback_next_cycle action=allow_exit (#stopnextedit)",
                );
                return Ok(Some(StopResponse::AllowExit));
            }
            StopCloseAttempt::QueueDebt { reason } => {
                return codex_transient_queue_continuation(input, file, reason).map(Some);
            }
            StopCloseAttempt::DeferredToDurableOwner => {
                agent_doc_ops_log_io::log_op(
                    file,
                    "codex_stop_prompt_writeback_closeout_deferred owner=durable_retained_capture",
                );
                return Ok(Some(StopResponse::AllowExit));
            }
            StopCloseAttempt::RepairDeferredToDurableOwner { note } => {
                return await_durable_owner_repair_deferral(file, &note, input).map(Some);
            }
            StopCloseAttempt::CapturedByBackgroundOwner { note } => {
                return Ok(Some(durable_owner_repair_deferral_response(
                    file,
                    &note,
                    input.stop_hook_active,
                )));
            }
            StopCloseAttempt::StillOpen { note } => {
                return Ok(Some(StopResponse::ContinueTurn {
                    class: StopContinuationClass::SessionWriteback,
                    reason: format!(
                        "agent-doc Stop hook attempted binary-owned closeout for session prompt work in {disp}, retained the response under that cycle, but could not finish closeout.{note} Do not recapture the response or rerun finalize/write. Run `agent-doc session-check {disp}` and let the binary-owned keyed retry finish.",
                        disp = file.display(),
                    ),
                }));
            }
            StopCloseAttempt::NotPossible => {}
        }
    }
    let capture_note = if input.stop_hook_active || payload_already_committed {
        String::new()
    } else {
        capture_assistant_text(file, state, input)
    };
    Ok(Some(StopResponse::ContinueTurn {
        class: StopContinuationClass::SessionWriteback,
        reason: format!(
            "agent-doc Stop hook found active session-document work for {disp} that has not crossed the binary-owned write boundary. Active prompt: {prompt:?}. Continue THIS turn in-pane and persist with `agent-doc finalize {disp}` or `agent-doc write --commit {disp}`, then run `agent-doc session-check {disp}`. Do not send the final answer yet.{capture_note}",
            disp = file.display(),
            prompt = first_nonempty_prompt_line(&prompt),
        ),
    }))
}

fn committed_cycle_settled_prompt_debt(file: &Path, state: &SessionState) -> Result<bool> {
    let Some(cycle) = agent_doc_cycle_state_io::load(file)? else {
        return Ok(false);
    };
    if cycle.phase.as_str() != "committed" || cycle.response_sha256.is_none() {
        return Ok(false);
    }
    if let Some(observed) = state.last_prompt_cycle.as_ref() {
        if observed.cycle_id == cycle.cycle_id {
            return Ok(observed.was_open);
        }
        // The prompt may have been admitted into a later cycle after the hook
        // observed a terminal predecessor. A committed response from that later
        // cycle settles the debt when its entire lifecycle is newer than the
        // prompt binding. Do not pin the debt forever to the predecessor id.
        return Ok(state.updated_at <= cycle.started_at && state.updated_at < cycle.updated_at);
    }

    // Backward-compatible proof for bindings written before
    // `last_prompt_cycle` existed. Strict inequalities avoid treating a prompt
    // registered at or after the terminal event as settled.
    Ok(cycle.started_at <= state.updated_at && state.updated_at < cycle.updated_at)
}

fn park_state_across_roots(
    roots: &[PathBuf],
    loaded_root: &Path,
    state: &SessionState,
) -> Result<()> {
    let parked = parked_session_state(state, now_secs());
    save_state_across_roots(roots, loaded_root, &parked)
}

fn settle_session_binding(
    file: &Path,
    roots: &[PathBuf],
    loaded_root: &Path,
    state: &SessionState,
) -> Result<()> {
    #[cfg(not(test))]
    {
        let _ = file;
        settle_session_binding_after_handoff(roots, loaded_root, state)
    }
    #[cfg(test)]
    {
        let queue_requests_clear = document_queue_requests_clear(file)?;
        if agent_doc_codex_hook_io::prompt_requests_clear(&state.last_prompt)
            || queue_requests_clear
        {
            clear_state_across_roots(roots, loaded_root, &state.session_id)
        } else {
            park_state_across_roots(roots, loaded_root, state)
        }
    }
}

fn settle_session_binding_after_handoff(
    roots: &[PathBuf],
    loaded_root: &Path,
    state: &SessionState,
) -> Result<()> {
    // Terminal Stop settlement is state-only. Queue-owned clear requests are
    // part of the typed background handoff and must not trigger another
    // editor-authoritative resolve or queue parse after closeout.
    if agent_doc_codex_hook_io::prompt_requests_clear(&state.last_prompt) {
        clear_state_across_roots(roots, loaded_root, &state.session_id)
    } else {
        park_state_across_roots(roots, loaded_root, state)
    }
}

#[cfg(test)]
fn document_queue_requests_clear(file: &Path) -> Result<bool> {
    stop_phase("document_queue_requests_clear");
    if active_auto_queue_prompt(file)?
        .as_deref()
        .is_some_and(agent_doc_codex_hook_io::prompt_requests_clear)
    {
        return Ok(true);
    }
    let content = current_document_content(file, "codex_stop_context_clear_queue")?;
    let Ok(components) = agent_doc_element::element::parse(&content) else {
        return Ok(false);
    };
    Ok(components
        .iter()
        .find(|component| component.name == "queue")
        .is_some_and(|queue| {
            agent_doc_codex_hook_io::prompt_requests_clear(queue.content(&content))
        }))
}

#[cfg(test)]
fn active_session_prompt_or_queue_head(file: &Path) -> Result<Option<String>> {
    stop_phase("active_session_prompt_or_queue_head");
    // One authoritative materialization answers both questions. Calling the
    // session-check file-level helper first used a separate realtime resolver,
    // then `current_document_content` repeated the same controller/CRDT round
    // trip for the queue. Under closeout contention those serial reads consumed
    // the Stop hook's entire 45-second budget.
    let content = current_document_content(file, "codex_stop_active_session_prompt_or_queue_head")?;
    if let Some(prompt) =
        agent_doc_turn::exchange_tail::unresolved_exchange_prompt_in_content(&content)
    {
        return Ok(Some(prompt));
    }
    // `#fixlazilycodex`: a head whose worker is still dispatching/running (or
    // the queue-level `subagents` plan holds back) is not this session's prompt
    // debt. A `Reported` claim is different: the worker has finished and its
    // result is now coordinator writeback debt. Keeping it visible here stops
    // a post-commit coordinator exit from stranding a ☑️ row in the outbox.
    let in_flight =
        agent_doc_queue_io::queue_claim::in_flight_claimed_items_for_content(file, &content);
    // GH #381: a head naming a `.agent-doc/project.md` preset is prompt debt
    // exactly like a document-local preset head.
    let presets =
        agent_doc_frontmatter_io::session::effective_prompt_presets_for_drain(&content, file);
    Ok(first_active_queue_prompt_in_content(
        &content, &in_flight, &presets,
    ))
}

#[cfg(test)]
fn first_active_queue_prompt_in_content(
    content: &str,
    claimed: &agent_doc_queue::queue_claim::ClaimedQueueItems,
    presets: &agent_doc_frontmatter::frontmatter::PromptPresets,
) -> Option<String> {
    let prompt =
        agent_doc_queue::queue_continuation::pending_head_prompt_text_excluding_claimed_with_presets(
            content,
            agent_doc_queue::queue_continuation::DrainScope::InSessionLoop,
            claimed,
            presets,
        )?;
    if agent_doc_codex_hook_io::is_context_clear_prompt(&prompt)
        || agent_doc_queue::queue_command::slash_command_text(&prompt).is_some()
    {
        return None;
    }
    Some(prompt)
}

/// `#bgclearpolicy`: hand the item boundary to the supervisor's queue
/// auto-clear instead of continuing in this Codex context.
///
/// Returns the allow-stop response when the queue auto-clears (no
/// `disable-auto-clear`) and the document's supervisor can take the hand-off;
/// `None` keeps the in-pane continuation, which is also the fallback whenever
/// the supervisor is missing, stale, or still owes an earlier hand-off — a
/// yield nobody receives would stall the queue. An unreadable document keeps
/// the in-pane continuation for the same reason.
fn codex_stop_auto_clear_yield(file: &Path, prompt: &str, source: &str) -> Option<StopResponse> {
    codex_stop_auto_clear_yield_with(
        file,
        prompt,
        source,
        agent_doc_controller_io::project_controller::supervisor_drain_readiness_for_doc,
    )
}

/// [`codex_stop_auto_clear_yield`] with the supervisor readiness probe injected.
fn codex_stop_auto_clear_yield_with(
    file: &Path,
    prompt: &str,
    source: &str,
    drain_readiness: impl FnOnce(&Path) -> agent_doc_controller::status::SupervisorDrainReadiness,
) -> Option<StopResponse> {
    let content = resolve_document_content_uncached(file, "codex_stop_queue_auto_clear").ok()?;
    let decision = agent_doc_queue_io::queue_auto_clear::in_session_auto_clear_yield_with(
        &content,
        true,
        || drain_readiness(file),
        || {
            agent_doc_queue_io::queue_auto_clear::undrained_supervisor_drain_handoff_age(
                file, &content,
            )
            .is_some()
        },
    );
    if !decision.yields {
        if decision.enabled {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "codex_stop_queue_auto_clear_kept_in_pane file={} source={} supervisor_drain_readiness={} handoff_overdue={} (#bgclearpolicy)",
                    file.display(),
                    source,
                    decision.readiness_reason(),
                    decision.handoff_overdue,
                ),
            );
        }
        return None;
    }
    agent_doc_queue_io::queue_auto_clear::record_supervisor_drain_handoff(file, &content);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "codex_stop_queue_continuation_yield file={} source={} result=supervisor_auto_clear supervisor_drain_readiness={} prompt_bytes={} prompt_sha256={} (#bgclearpolicy)",
            file.display(),
            source,
            decision.readiness_reason(),
            prompt.len(),
            agent_doc_hash::content_hash(prompt),
        ),
    );
    Some(StopResponse::AllowExit)
}

/// With queue auto-clear off (`disable-auto-clear`) or no ready supervisor, a
/// reset reason (session accretion, recent compaction, or Codex ctx% over
/// threshold) never changes the in-pane continuation. It is recorded in ops.log
/// only: the agent cannot act on it and Codex shows the Stop payload to the
/// operator verbatim (`#codexstopterse`).
fn log_background_context_clear_suppressed(
    file: &Path,
    prompt: &str,
    source: &str,
    last_context_clear_at: Option<u64>,
) {
    if let Some(reason) =
        agent_doc_codex_hook_io::codex_continuation_clear_reason(file, last_context_clear_at)
    {
        agent_doc_codex_hook_io::log_codex_background_context_clear_suppressed(
            file, prompt, source, &reason,
        );
    }
}

enum RepeatedQueueHeadRecovery {
    Recovered { note: String },
    NotRecoverable { note: String },
}

fn response_has_patch_markers(response: &str) -> bool {
    response.contains("<!-- patch:") || response.contains("<!-- /patch:")
}

fn response_has_response_heading(response: &str) -> bool {
    response
        .lines()
        .any(|line| line.trim_start().starts_with("### Re:"))
}

fn wrap_repeated_queue_response_patch(prompt: &str, response: &str) -> String {
    let heading = prompt
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .unwrap_or("active queue head");
    let mut patch = format!("<!-- patch:exchange -->\n### Re: {heading} — gpt-5\n\n");
    patch.push_str(
        &agent_doc_queue::queue_response::format_consumed_prompt_echo(&[prompt.to_string()], None),
    );
    patch.push('\n');
    patch.push_str(response.trim());
    if !patch.ends_with('\n') {
        patch.push('\n');
    }
    patch.push_str("<!-- /patch:exchange -->\n");
    patch
}

fn consume_recovered_queue_head(
    file: &Path,
    expected_head: &str,
    queue_completion_ids: &[String],
) -> Result<Option<queue_consume::QueueConsumptionOutcome>> {
    let force_disk_without_listener =
        !agent_doc_crdt_relay_io::reliable_sync_editor_live_for_file(file);
    queue_consume::consume_queue_prompt_if_head_matches_with_outcome(
        file,
        expected_head,
        queue_completion_ids,
        force_disk_without_listener,
        &agent_doc_document_realtime_io::RUNTIME_QUEUE_CONSUME_WRITEBACK_EFFECTS,
    )
}

fn repeated_queue_response_for_write(
    file: &Path,
    prompt: &str,
    response: &str,
) -> Result<std::result::Result<String, String>> {
    if response_explicitly_targets_current_queue_head(
        file,
        response,
        "codex_stop_repeated_queue_response",
    )? {
        return Ok(Ok(response.to_string()));
    }
    if response_has_patch_markers(response) || response_has_response_heading(response) {
        return Ok(Err(format!(
            "it already contained a patch block or `### Re:` heading, but that heading did not target the active queue head {prompt:?}"
        )));
    }
    Ok(Ok(wrap_repeated_queue_response_patch(prompt, response)))
}

fn try_recover_repeated_queue_head_response(
    file: &Path,
    prompt: &str,
    input: &StopInput,
    last_prompt: Option<&str>,
) -> Result<RepeatedQueueHeadRecovery> {
    let payload =
        agent_doc_template::replay_guard::classify_replay_payload(&input.last_assistant_message);
    let response = match payload {
        agent_doc_template::replay_guard::ReplayPayloadClassification::Empty => {
            return Ok(RepeatedQueueHeadRecovery::NotRecoverable {
                note: capture_missing_stop_response(file, last_prompt),
            });
        }
        agent_doc_template::replay_guard::ReplayPayloadClassification::Blocked(reason) => {
            return Ok(RepeatedQueueHeadRecovery::NotRecoverable {
                note: capture_blocked_stop_payload(
                    file,
                    &input.last_assistant_message,
                    &reason,
                    last_prompt,
                ),
            });
        }
        agent_doc_template::replay_guard::ReplayPayloadClassification::Replayable(response) => {
            response
        }
    };

    let response_to_write =
        match repeated_queue_response_for_write(file, prompt, response.as_ref())? {
            Ok(response) => response,
            Err(reason) => {
                return Ok(RepeatedQueueHeadRecovery::NotRecoverable {
                    note: capture_blocked_stop_payload(
                        file,
                        &input.last_assistant_message,
                        &reason,
                        last_prompt,
                    ),
                });
            }
        };
    let content_before_repair =
        current_document_content(file, "codex_stop_repeated_queue_before_repair")?;
    let _goal_presets =
        agent_doc_queue_io::goal_terminal_presets_guard(file, &content_before_repair);
    let queue_completion_ids =
        agent_doc_queue::queue_consume::queue_targeted_completion_id_for_current_head(
            file,
            None,
            &content_before_repair,
            &response_to_write,
            &[],
        )?
        .into_iter()
        .collect::<Vec<_>>();

    stop_phase("repeated_queue_save_pending");
    agent_doc_repair_io::pending::save_pending(file, &response_to_write)?;
    agent_doc_ops_log_io::log_op(file, "codex_stop_repeated_queue_response_saved");
    let mut note = format!(
        " The hook replayed the last assistant response into `agent:exchange` for repeated queue head {:?}.",
        prompt
    );

    stop_phase("repeated_queue_repair");
    let repair_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let repair_effects =
        agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &repair_guard)?;
    let repair_outcome = agent_doc_repair_io::run_with_queue_completion_ids(
        agent_doc_repair_runtime_io::repair_coordinator_effects(
            &repair_effects,
            &agent_doc_write_runtime_io::REPAIR_REPLAY_WRITE_EFFECTS,
        ),
        file,
        &queue_completion_ids,
    )?;
    drop(repair_guard);
    // Repair wrote the document; the pre-repair memo is now stale.
    invalidate_stop_document_cache();
    if repair_outcome.replayed_response() {
        note.push_str(" The response was written through the normal repair/write path.");
    } else if repair_outcome == agent_doc_turn::repair::RepairOutcome::AlreadyApplied {
        note.push_str(" The response was already present and was adopted by repair.");
    } else if repair_outcome == agent_doc_turn::repair::RepairOutcome::BlockedCaptureQuarantined
        && active_auto_queue_prompt(file)?.as_deref() != Some(prompt)
    {
        // `#qresiduewedge`: the head's answer was already committed under the
        // same `### Re:` heading, so repair parked this duplicate instead of
        // writing it and struck the answered head. Nothing is left to commit
        // for this head; the next admission's commit carries the strike.
        agent_doc_ops_log_io::log_op(
            file,
            "codex_stop_repeated_queue_committed_heading_replay_parked #qresiduewedge",
        );
        return Ok(RepeatedQueueHeadRecovery::Recovered {
            note: format!(
                " The answer to repeated queue head {prompt:?} was already committed under the same heading, so the hook did not write a duplicate; repair parked the summary and struck the answered head."
            ),
        });
    } else {
        return Ok(RepeatedQueueHeadRecovery::NotRecoverable {
            note: format!(
                "{note} The repair path did not replay or adopt the response (outcome: {repair_outcome:?})."
            ),
        });
    }

    stop_phase("repeated_queue_consume_head");
    if active_auto_queue_prompt(file)?.as_deref() == Some(prompt) {
        match consume_recovered_queue_head(file, prompt, &queue_completion_ids) {
            Ok(Some(outcome)) => {
                note.push_str(&format!(
                    " The hook consumed the completed queue head {:?} before commit.",
                    outcome.consumed_text
                ));
            }
            Ok(None) => {}
            Err(err) => {
                return Ok(RepeatedQueueHeadRecovery::NotRecoverable {
                    note: format!(
                        "{note} The hook wrote the response but could not consume the completed queue head: {err}."
                    ),
                });
            }
        }
    }

    if !agent_doc_git_io::status::is_in_git_repo(file) {
        return Ok(RepeatedQueueHeadRecovery::NotRecoverable {
            note: format!(
                "{note} The document is not in a git repository, so the hook could not finish the required commit boundary automatically."
            ),
        });
    }

    stop_phase("repeated_queue_replay_receipt");
    if repair_outcome.replayed_response()
        && agent_doc_flow_io::closeout::replay_closeout_still_proven(
            file,
            &fresh_document_content(file, "codex_stop_queue_replay_terminal_receipt")?,
        )?
    {
        agent_doc_ops_log_io::log_op(
            file,
            "codex_stop_repeated_queue_recovery_success source=strict_replay_receipt",
        );
        return Ok(RepeatedQueueHeadRecovery::Recovered { note });
    }
    stop_phase("repeated_queue_closeout");
    match agent_doc_closeout_runtime_io::complete_required_closeout(file, false) {
        Ok(true) => {
            note.push_str(" The hook finished the commit boundary automatically.");
        }
        Ok(false) => {}
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!("codex_stop_repeated_queue_closeout_failed err={err}"),
            );
            return Ok(RepeatedQueueHeadRecovery::NotRecoverable {
                note: format!(
                    "{note} The hook wrote the response but could not finish the required commit boundary: {err}."
                ),
            });
        }
    }

    agent_doc_ops_log_io::log_op(file, "codex_stop_repeated_queue_recovery_success");
    Ok(RepeatedQueueHeadRecovery::Recovered { note })
}

fn repeated_queue_recovery_unavailable_response(
    file: &Path,
    prompt: &str,
    note: &str,
) -> StopResponse {
    StopResponse::ContinueTurn {
        class: StopContinuationClass::Queue,
        reason: format!(
            "agent-doc Stop hook requested auto-queue continuation for {}, but the queue head did not advance after the previous continuation request: {:?}. The hook could not safely replay the last assistant response.{} {}",
            file.display(),
            prompt,
            note,
            render_prompt_continuation_instruction(
                &file.display().to_string(),
                agent_doc_codex_hook_io::agent_doc_mcp_configured_for(file),
            )
        ),
    }
}

fn tracked_repeated_queue_recovery_response(
    file: &Path,
    cleanup_roots: &[PathBuf],
    loaded_root: &Path,
    state: &SessionState,
    _input: &StopInput,
    prompt: &str,
    note: String,
) -> Result<StopResponse> {
    stop_phase("repeated_queue_next_head");
    let Some(next_prompt) = active_auto_queue_prompt(file)? else {
        park_state_across_roots(cleanup_roots, loaded_root, state)?;
        return Ok(StopResponse::AllowExit);
    };
    if next_prompt == prompt {
        return Ok(StopResponse::ContinueTurn {
            class: StopContinuationClass::Queue,
            reason: format!(
                "agent-doc Stop hook replayed a response for {}, but the queue head still did not advance: {:?}.{} {}",
                file.display(),
                prompt,
                note,
                render_prompt_continuation_instruction(
                    &file.display().to_string(),
                    agent_doc_codex_hook_io::agent_doc_mcp_configured_for(file),
                )
            ),
        });
    }

    if let Some(response) =
        codex_stop_auto_clear_yield(file, &next_prompt, "tracked_state_after_recovery")
    {
        return Ok(response);
    }
    let mut next_state = state.clone();
    next_state.last_auto_queue_head = Some(next_prompt.clone());
    next_state.updated_at = now_secs();
    save_state_across_roots(cleanup_roots, loaded_root, &next_state)?;
    log_background_context_clear_suppressed(
        file,
        &next_prompt,
        "tracked_state_after_recovery",
        state.last_context_clear_at,
    );
    Ok(StopResponse::ContinueTurn {
        class: StopContinuationClass::Queue,
        reason: format!(
            "agent-doc Stop hook recovered the previous queue response for {disp}.{note} The next queue prompt is {prompt:?}. {instruction}",
            disp = file.display(),
            note = note,
            prompt = next_prompt,
            instruction = {
                let display_path = file.display().to_string();
                if let Some(command) =
                    agent_doc_queue::queue_command::slash_command_text(&next_prompt)
                {
                    render_slash_command_continuation_instruction(&display_path, &command)
                } else {
                    render_prompt_continuation_instruction(
                        &display_path,
                        agent_doc_codex_hook_io::agent_doc_mcp_configured_for(file),
                    )
                }
            },
        ),
    })
}

/// Contract-migration seam: release builds always hand queue work to the
/// background actor. Unit tests that still exercise the removed continuation
/// renderer keep calling it until those renderer-only fixtures move under an
/// explicit diagnostics command; they cannot change release behavior.
fn queue_closeout_response(
    file: &Path,
    cleanup_roots: &[PathBuf],
    loaded_root: &Path,
    state: &SessionState,
    input: &StopInput,
    fresh_selection: bool,
) -> Result<Option<StopResponse>> {
    #[cfg(not(test))]
    {
        let _ = (cleanup_roots, loaded_root, state, input, fresh_selection);
        terminal_queue_background_handoff_response(file)
    }
    #[cfg(test)]
    {
        let mut input = input.clone();
        if fresh_selection {
            input.stop_hook_active = false;
        }
        auto_queue_continuation_response(file, cleanup_roots, loaded_root, state, &input)
    }
}

/// Finish the synchronous Stop boundary without selecting or projecting queue
/// work. The committed closeout frontier is the supervisor's typed ingress;
/// its background actor owns every subsequent queue decision.
fn terminal_queue_background_handoff_response(file: &Path) -> Result<Option<StopResponse>> {
    let handoff = agent_doc_queue_io::subagent_dispatch::terminal_queue_drain_handoff();
    debug_assert!(handoff.is_terminal());
    let _ = file;
    Ok(None)
}

/// Legacy in-session queue continuation implementation retained for explicit
/// diagnostics and migration tests. Production Stop closeout never calls it.
#[allow(dead_code)]
fn auto_queue_continuation_response(
    file: &Path,
    cleanup_roots: &[PathBuf],
    loaded_root: &Path,
    state: &SessionState,
    input: &StopInput,
) -> Result<Option<StopResponse>> {
    // A response cycle may become `committed` before the editor-native save of
    // that exact retained projection is visible. Queue selection is a later
    // operation: advancing it here lets a recursive Stop capture the next head
    // while the prior keyed write still owns editor authority. Gate before even
    // reading the active head, and leave the session binding untouched so the
    // same owner pane continues only after delivery becomes terminal.
    //
    // `#sdkretained`: the holder is named by the SAME read that decides the
    // gate, and the wait is derived from the shared ownership predicate. A
    // gate that cannot name a holder does not pause the queue — waiting on an
    // unobserved holder is a wedge, since nothing can ever release it.
    if let Some(holder) = agent_doc_document_realtime_io::retained_session_closeout_holder(
        file,
        "codex_stop_auto_queue_continuation_gate",
    ) {
        let retry_key = holder.key().to_string();
        let gate = agent_doc_turn::write_ownership::retained_queue_gate(
            Some(holder.kind()),
            agent_doc_capture_io::retained_write_ownership(file),
        );
        if let agent_doc_turn::write_ownership::RetainedQueueGate::Recover(verdict) = gate {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "codex_stop_auto_queue_continuation_recovery intent_id={retry_key} verdict={} action=named_recovery queue_advanced=false capture_created=false (#sdkretained)",
                    verdict.as_str(),
                ),
            );
            return Ok(Some(retained_write_queue_recovery_response(
                file,
                &retry_key,
                verdict,
                input.stop_hook_active,
            )));
        }
        // Only a write-intent holder has a predecessor continuation to
        // quarantine against; a compact projection is not a response write.
        let pending = matches!(
            holder,
            agent_doc_document_realtime_io::RetainedSessionCloseoutHolder::WriteIntent { .. }
        )
        .then(|| agent_doc_document_realtime_io::pending_document_write(file))
        .flatten();
        if let (Some(cycle), Some(pending)) = (
            agent_doc_cycle_state_io::load_with_closeout_projection(file)?,
            pending.as_ref(),
        ) && should_quarantine_retained_queue_child(
            cycle.phase,
            cycle.capture_id.is_some(),
            cycle.response_sha256.is_some(),
            &cycle.cycle_id,
            pending
                .continuation
                .as_ref()
                .map(|continuation| continuation.cycle_id.as_str()),
            state.last_auto_queue_head.as_deref(),
            cycle
                .prompt_targets
                .iter()
                .chain(&cycle.active_queue_heads)
                .chain(&cycle.active_free_text_queue_heads)
                .chain(&cycle.selected_free_text_queue_heads)
                .map(String::as_str),
        ) {
            agent_doc_cycle_state_io::mark_abandoned(
                file,
                "codex_stop_retained_predecessor_queue_child_quarantined",
                None,
                None,
            )?;
            let mut repaired_state = state.clone();
            repaired_state.last_auto_queue_head = None;
            repaired_state.updated_at = now_secs();
            save_state_across_roots(cleanup_roots, loaded_root, &repaired_state)?;
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "codex_stop_retained_predecessor_queue_child_quarantined cycle_id={} predecessor_cycle_id={} intent_id={} content_mutated=false capture_created=false session_queue_selection_rolled_back=true",
                    cycle.cycle_id,
                    pending
                        .continuation
                        .as_ref()
                        .map(|continuation| continuation.cycle_id.as_str())
                        .unwrap_or("none"),
                    retry_key,
                ),
            );
        }
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "codex_stop_auto_queue_continuation_deferred intent_id={} holder={} action=await_retained_write_terminal queue_advanced=false capture_created=false",
                retry_key,
                holder_token(&holder),
            ),
        );
        return Ok(Some(retained_write_queue_deferral_response(
            file,
            &holder,
            input.stop_hook_active,
        )));
    }
    // #coordinatordrain: the successful response closeout is the supervisor's
    // queue-work ingress. Stop must not synchronously rescan project documents,
    // project lifecycle markers, or integrate workers while the UI is waiting
    // for persistence to finish.
    let coordinator_drain = agent_doc_queue_io::subagent_dispatch::terminal_queue_drain_handoff();
    let stop_action_items = coordinator_drain
        .action_items()
        // Ordinary pending work in this document's inline queue remains owned
        // by the mature selector/replay path below. The sync machine still
        // classifies it as action debt; Stop must not preempt response-target
        // recognition, `/clear`, repeated-head recovery, or one-head-at-a-time
        // continuation. Related-document inline work and every cleanup state
        // remain terminal-gate debt here.
        .filter(|item| {
            !(item.document_scope
                == agent_doc_queue::queue_sync_payload::QueueSyncDocumentScope::Current
                && item.execution_mode
                    == agent_doc_queue::queue_sync_payload::QueueExecutionMode::MainInline
                && item.lifecycle
                    == agent_doc_queue::queue_sync_payload::QueueSyncLifecycle::Pending)
        })
        .collect::<Vec<_>>();
    if !stop_action_items.is_empty()
        || !coordinator_drain.snapshot.scan_errors.is_empty()
        || !coordinator_drain.snapshot.placement_reconcile.is_empty()
    {
        use agent_doc_queue::queue_sync_payload::QueueSyncOperation;

        let snapshot = &coordinator_drain.snapshot;
        let describe = |operation| {
            stop_action_items
                .iter()
                .filter(|item| item.operation == operation)
                .map(|item| {
                    (
                        item.document_path.as_str(),
                        item.queue_id.as_str(),
                        item.item.as_str(),
                        item.owner.as_deref(),
                        item.worker_id.as_deref(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let dispatch = describe(QueueSyncOperation::Dispatch);
        let inline = describe(QueueSyncOperation::InlineExecuteThenReconcile);
        let forward = describe(QueueSyncOperation::ForwardSteering);
        let integrate = describe(QueueSyncOperation::IntegrateClose);
        let mut recover = describe(QueueSyncOperation::RecoverRequeue);
        recover.extend(describe(QueueSyncOperation::Continue));
        recover.extend(describe(QueueSyncOperation::Retry));
        let reconcile = describe(QueueSyncOperation::Reconcile);
        let mut component_counts = std::collections::BTreeMap::<String, usize>::new();
        for item in &stop_action_items {
            *component_counts.entry(item.queue_id.clone()).or_default() += 1;
        }
        let placement_reconcile = snapshot
            .placement_reconcile
            .iter()
            .map(|debt| {
                (
                    debt.document_path.as_str(),
                    debt.item_id.as_str(),
                    debt.requested_queue_id.as_deref(),
                    debt.eligible_queue_ids.as_slice(),
                )
            })
            .collect::<Vec<_>>();
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "codex_stop_coordinator_drain_blocked dispatch={} inline={} forward={} integrate={} recover={} reconcile={} placement_reconcile={} scan_errors={} running={} components={:?} action=continue (#coordinatordrain)",
                dispatch.len(),
                inline.len(),
                forward.len(),
                integrate.len(),
                recover.len(),
                reconcile.len(),
                placement_reconcile.len(),
                snapshot.scan_errors.len(),
                snapshot.running.len(),
                component_counts,
            ),
        );
        return Ok(Some(StopResponse::ContinueTurn {
            class: StopContinuationClass::Queue,
            reason: format!(
                "agent-doc Stop hook refused terminal success for {file}: the FULL project queue sync still has coordinator-owned work by component {components:?}. Delegated dispatch/start debt: {dispatch:?}. Coordinator-inline execute/reconcile debt (do NOT native-spawn): {inline:?}. Steering to forward to existing owners: {forward:?}. Worker results to integrate/close: {integrate:?}. Lost attempts to recover/requeue: {recover:?}. Unknown/projection debt to reconcile: {reconcile:?}. Unresolved queue-placement debt: {placement_reconcile:?}. Fail-closed document scan errors: {scan_errors:?}. For delegated work the coordinator claims BEFORE native spawn and immediately binds the concrete worker with queue start; for queues without `subagents`, the main agent executes inline and also reconciles lifecycle/document state. A worker report, side-worktree commit, or published side branch is not terminal completion: integrate the exact result into the designated sink, verify its authorized delivery boundary and commit reachability there, then close the row immediately. If integration cannot complete, leave the row live and state the exact next command, conflict, or external blocker. Workers never self-claim or self-close the session queue. Do not send the final answer while any action or unexplained sync debt remains.",
                file = file.display(),
                components = component_counts,
                scan_errors = snapshot.scan_errors,
            ),
        }));
    }
    let Some(prompt) = active_auto_queue_prompt(file)? else {
        return Ok(None);
    };
    if agent_doc_codex_hook_io::is_context_clear_prompt(&prompt) {
        return Ok(None);
    }
    if input.stop_hook_active && state.last_auto_queue_head.as_deref() == Some(&prompt) {
        return Ok(Some(
            match try_recover_repeated_queue_head_response(
                file,
                &prompt,
                input,
                Some(state.last_prompt.as_str()),
            )? {
                RepeatedQueueHeadRecovery::Recovered { note } => {
                    tracked_repeated_queue_recovery_response(
                        file,
                        cleanup_roots,
                        loaded_root,
                        state,
                        input,
                        &prompt,
                        note,
                    )?
                }
                RepeatedQueueHeadRecovery::NotRecoverable { note } => {
                    repeated_queue_recovery_unavailable_response(file, &prompt, &note)
                }
            },
        ));
    }
    // `#bgclearpolicy`: with queue auto-clear on (the default), a ready
    // supervisor owns this item boundary — it restarts Codex fresh (Codex's
    // `/clear` exits the process) and dispatches the next head to that fresh
    // context. Yield instead of continuing in this already-loaded context.
    if let Some(response) = codex_stop_auto_clear_yield(file, &prompt, "tracked_state") {
        return Ok(Some(response));
    }
    let mut next_state = state.clone();
    next_state.last_auto_queue_head = Some(prompt.clone());
    next_state.updated_at = now_secs();
    save_state_across_roots(cleanup_roots, loaded_root, &next_state)?;
    agent_doc_codex_hook_io::log_codex_stop_queue_continuation(file, &prompt, "tracked_state");
    log_background_context_clear_suppressed(
        file,
        &prompt,
        "tracked_state",
        state.last_context_clear_at,
    );
    // #codex-self-reinvoke-prevent (Option B): redirect the auto-queue
    // continuation to an IN-PANE answer + persist instead of instructing Codex to
    // run `agent-doc <FILE>` again. Re-running the entrypoint from the owner pane
    // re-enters the pane it runs in and trips the recursive-direct-invocation
    // deadlock guard; answering the next prompt in this same turn and persisting
    // with `agent-doc finalize <FILE>` (a non-dispatch command) continues the
    // queue without any nested self-invocation. This matches the run-path guard's
    // own OwnedPaneSelfInvocation guidance so both sources agree.
    Ok(Some(StopResponse::ContinueTurn {
        class: StopContinuationClass::Queue,
        reason: format!(
            "Codex labels the Stop continuation wire shape `Blocked by hook`. Next `agent:queue auto` prompt for {disp}: {prompt:?}. {instruction}",
            disp = file.display(),
            prompt = prompt,
            instruction = {
                let display_path = file.display().to_string();
                if let Some(command) = agent_doc_queue::queue_command::slash_command_text(&prompt) {
                    render_slash_command_continuation_instruction(&display_path, &command)
                } else {
                    render_prompt_continuation_instruction(
                        &display_path,
                        agent_doc_codex_hook_io::agent_doc_mcp_configured_for(file),
                    )
                }
            },
        ),
    }))
}

fn should_quarantine_retained_queue_child<'a>(
    phase: agent_doc_turn::CyclePhase,
    has_capture: bool,
    has_response_hash: bool,
    current_cycle_id: &str,
    retained_predecessor_cycle_id: Option<&str>,
    last_auto_queue_head: Option<&str>,
    mut cycle_prompts: impl Iterator<Item = &'a str>,
) -> bool {
    let Some(predecessor) = retained_predecessor_cycle_id else {
        return false;
    };
    let Some(last_head) = last_auto_queue_head
        .map(str::trim)
        .filter(|head| !head.is_empty())
    else {
        return false;
    };
    phase == agent_doc_turn::CyclePhase::PreflightStarted
        && !has_capture
        && !has_response_hash
        && predecessor != current_cycle_id
        && cycle_prompts.any(|prompt| prompt.trim() == last_head)
}

fn holder_token(
    holder: &agent_doc_document_realtime_io::RetainedSessionCloseoutHolder,
) -> &'static str {
    match holder {
        agent_doc_document_realtime_io::RetainedSessionCloseoutHolder::WriteIntent { .. } => {
            "write_intent"
        }
        agent_doc_document_realtime_io::RetainedSessionCloseoutHolder::CompactProjection {
            ..
        } => "compact_projection",
    }
}

fn retained_write_queue_deferral_response(
    file: &Path,
    holder: &agent_doc_document_realtime_io::RetainedSessionCloseoutHolder,
    stop_hook_active: bool,
) -> StopResponse {
    let what = match holder {
        agent_doc_document_realtime_io::RetainedSessionCloseoutHolder::WriteIntent {
            intent_id,
        } => format!(
            "the prior binary-owned editor write is still converging (intent_id={intent_id})"
        ),
        agent_doc_document_realtime_io::RetainedSessionCloseoutHolder::CompactProjection {
            continuation_id,
        } => format!(
            "the post-commit compact projection is still converging (continuation_id={continuation_id}; terminal edge `compact_projection_completed`)"
        ),
    };
    let message = format!(
        "agent-doc Stop hook kept `agent:queue auto` paused for {} because {what}. The same owner pane continues only after that retained delivery and its terminal closeout settle. The hook did not select a new prompt or create another capture. Do not resend, recapture, rerun finalize/write/repair, force disk, or recycle; wait for the existing controller state edge unless it explicitly reports `needs_operator`. Do not send the final answer yet.",
        file.display(),
    );
    retained_queue_stop_response(message, stop_hook_active)
}

/// `#sdkretained`: an observed holder that the ownership predicate proves
/// cannot converge by waiting gets its terminating recovery, never a wait.
fn retained_write_queue_recovery_response(
    file: &Path,
    retry_key: &str,
    verdict: agent_doc_turn::write_ownership::RetainedWriteVerdict,
    stop_hook_active: bool,
) -> StopResponse {
    // This is an operator-owned terminal recovery, not another same-turn agent
    // action. The first Stop continuation exists so the model reports the
    // durable response and exact next step. On the recursive Stop, refusing
    // exit cannot add evidence or make progress; it only renders an endless
    // "Hook stopped" loop. The retained write remains durable and the queue
    // remains paused, so allow the already-guided turn to end.
    if stop_hook_active {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "codex_stop_retained_recovery_already_reported intent_id={retry_key} verdict={} action=allow_final_answer queue_advanced=false capture_created=false",
                verdict.as_str(),
            ),
        );
        return StopResponse::AllowExit;
    }
    let display = file.display().to_string();
    let ownership = match verdict {
        agent_doc_turn::write_ownership::RetainedWriteVerdict::DeliveryRejected => {
            agent_doc_turn::write_ownership::RetainedWriteOwnership::UNOWNED
                .with_retained_projection(true)
                .with_delivery_rejected(true)
        }
        agent_doc_turn::write_ownership::RetainedWriteVerdict::ReplicaUnserved => {
            agent_doc_turn::write_ownership::RetainedWriteOwnership::UNOWNED
                .with_retained_projection(true)
                .with_replica_unserved(true)
        }
        agent_doc_turn::write_ownership::RetainedWriteVerdict::Stranded => {
            agent_doc_turn::write_ownership::RetainedWriteOwnership::UNOWNED
                .with_editor_route_unowned(true)
        }
        agent_doc_turn::write_ownership::RetainedWriteVerdict::EditorHoldsUnmergedVisibleText => {
            agent_doc_turn::write_ownership::RetainedWriteOwnership::UNOWNED
                .with_retained_projection(true)
                .with_editor_holds_unmerged_visible_text(true)
        }
        agent_doc_turn::write_ownership::RetainedWriteVerdict::EditorAttachAwaitsOperator => {
            agent_doc_turn::write_ownership::RetainedWriteOwnership::UNOWNED
                .with_retained_projection(true)
                .with_editor_attach_awaits_operator(true)
        }
        _ => agent_doc_turn::write_ownership::RetainedWriteOwnership::UNOWNED,
    };
    let message = format!(
        "agent-doc Stop hook kept `agent:queue auto` paused for {display}: the retained editor write (intent_id={retry_key}) cannot converge by waiting (verdict={}). {}. The hook did not select a new prompt or create another capture. Do not send the final answer yet.",
        verdict.as_str(),
        agent_doc_turn::write_ownership::retained_write_remedy(ownership, &display),
    );
    retained_queue_stop_response(message, false)
}

fn retained_queue_stop_response(message: String, stop_hook_active: bool) -> StopResponse {
    if stop_hook_active {
        StopResponse::RefuseExit { reason: message }
    } else {
        StopResponse::ContinueTurn {
            class: StopContinuationClass::Queue,
            reason: message,
        }
    }
}

fn log_slow_stop_closeout_phase(file: &Path, phase: &str, started: &mut std::time::Instant) {
    let elapsed = started.elapsed();
    if elapsed >= std::time::Duration::from_millis(250) {
        eprintln!(
            "[perf] codex_stop.{} file={} elapsed_ms={}",
            phase,
            file.display(),
            elapsed.as_millis()
        );
    }
    *started = std::time::Instant::now();
}

/// Explain a closeout whose repair could not finish, with the remedy derived from who
/// (if anything) durably holds the write.
fn closeout_repair_retained_note(
    err: &anyhow::Error,
    ownership: agent_doc_turn::write_ownership::RetainedWriteOwnership,
    file: &Path,
) -> String {
    let error = format!("{err:#}").replace('\n', " ");
    let remedy = agent_doc_turn::write_ownership::retained_write_remedy(
        ownership,
        &file.display().to_string(),
    );
    if error.contains(&remedy) {
        format!(" The hook could not finish the required commit boundary: {error}.")
    } else {
        format!(" The hook could not finish the required commit boundary: {error}. {remedy}.")
    }
}

fn retained_capture_has_background_owner(
    ownership: agent_doc_turn::write_ownership::RetainedWriteOwnership,
) -> bool {
    ownership.retained_capture
        && !ownership.capture_resume_unowned
        && ownership.verdict() == agent_doc_turn::write_ownership::RetainedWriteVerdict::Deferred
}

fn durable_owner_repair_deferral_response(
    file: &Path,
    note: &str,
    stop_hook_active: bool,
) -> StopResponse {
    let display = file.display();
    let message = format!(
        "agent-doc Stop hook retained the exact closeout for {display} under its durable keyed retry.{note} The controller owns delivery, the editor-native save receipt, and the terminal commit. Do not reopen or recapture the cycle, rerun finalize/write/repair, force disk, recycle the supervisor, or resend the response. Wait for the existing controller state edge unless it explicitly reports `needs_operator`; do not send the final answer yet."
    );
    if stop_hook_active {
        StopResponse::RefuseExit { reason: message }
    } else {
        StopResponse::ContinueTurn {
            class: StopContinuationClass::Recovery,
            reason: message,
        }
    }
}

/// Surface the exact terminal verdict reached by a retained closeout owner.
///
/// This mirrors the recursive-Stop behavior of
/// [`retained_closeout_needs_operator`]: the first Stop reports the blocker and
/// the recursive Stop lets that report through. Crucially, it does not render
/// the stale owner-contention note that preceded the terminal verdict.
fn captured_finalize_needs_operator_response(
    file: &Path,
    reason: &str,
    session_id: &str,
    stop_hook_active: bool,
) -> StopResponse {
    needs_operator_stop_response(
        file,
        session_id,
        stop_hook_active,
        format!(
            "agent-doc Stop hook's exact retained closeout for {} reached `needs_operator` after the owner state edge. {} This is an operator blocker, not an in-progress owner wait. Report this exact blocker and its recovery to the operator; do not restart, recapture, force disk, or claim that waiting will resolve it.",
            file.display(),
            reason.replace('\n', " "),
        ),
    )
}

/// `#needsoperatorheldheads`: the `📥` rows a needs-operator turn end would
/// strand, with the fingerprint that bounds the recursive Stop.
struct NeedsOperatorHeldHeads {
    section: String,
    fingerprint: String,
    count: usize,
}

/// The held `📥` rows in `file`'s current queue. `None` when there are none
/// or the document cannot be read: the operator blocker is still reported.
fn needs_operator_held_heads_at_stop(file: &Path) -> Option<NeedsOperatorHeldHeads> {
    let content = current_document_content(file, "codex_stop_needs_operator_held_heads").ok()?;
    let assessment = agent_doc_queue_io::transient_closeout::assess(file, &content).ok()?;
    let held = agent_doc_queue::transient_closeout::needs_operator_held_heads(&assessment);
    let section = agent_doc_queue::transient_closeout::needs_operator_held_heads_section(&held)?;
    let fingerprint = agent_doc_queue_io::transient_closeout_refusal::debts_fingerprint(
        held.iter().map(|debt| (debt.row.as_str(), debt.owed)),
    );
    Some(NeedsOperatorHeldHeads {
        section,
        fingerprint,
        count: held.len(),
    })
}

/// A needs-operator Stop: report the blocker, and never end the turn silently
/// over `📥` rows nothing else will dispatch (`#needsoperatorheldheads`).
///
/// The blocker keeps the cycle uncommitted. The supervisor drains only across
/// a committed boundary, and a Stop handoff receipt needs a committed cycle,
/// so the rows have no owner once this turn ends. The first Stop names them
/// beside the blocker so the coordinator dispatches each one now and reports
/// any refused claim. A recursive Stop continues while that set changed (the
/// coordinator is making progress) and ends the turn over an unchanged set,
/// as `#stophookactiveguard` does, leaving the ops-log receipt that names the
/// count and fingerprint of the rows it left behind the blocker.
fn needs_operator_stop_response(
    file: &Path,
    session_id: &str,
    stop_hook_active: bool,
    blocker: String,
) -> StopResponse {
    let held = needs_operator_held_heads_at_stop(file);
    if let Some(held) = &held {
        let unchanged = stop_hook_active
            && agent_doc_queue_io::transient_closeout_refusal::repeats_previous_refusal(
                file,
                session_id,
                &held.fingerprint,
            )
            .unwrap_or(false);
        let action = if unchanged {
            "release_unchanged_held_heads"
        } else {
            "continue_dispatch_held_heads"
        };
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "codex_stop_needs_operator_pending_heads_held count={} fingerprint={} stop_hook_active={stop_hook_active} action={action} (#needsoperatorheldheads)",
                held.count, held.fingerprint,
            ),
        );
        if !unchanged {
            if let Err(err) = agent_doc_queue_io::transient_closeout_refusal::record(
                file,
                session_id,
                &held.fingerprint,
                held.count,
            ) {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_needs_operator_pending_heads_record_failed error={} (#needsoperatorheldheads)",
                        format!("{err:#}").replace('\n', " "),
                    ),
                );
            }
            return StopResponse::ContinueTurn {
                class: StopContinuationClass::Recovery,
                reason: format!("{blocker}\n{}", held.section),
            };
        }
    }
    if stop_hook_active {
        return StopResponse::AllowExit;
    }
    StopResponse::ContinueTurn {
        class: StopContinuationClass::Recovery,
        reason: blocker,
    }
}

/// Follow the exact keyed owner's controller projection before surfacing a
/// retained-closeout blocker.
///
/// The lease refusal is only a snapshot of ownership at repair time. The
/// controller's document-lifecycle graph is the authority for what happens
/// next: terminal/superseded projections are re-inspected, and an owner-release
/// edge permits one exact keyed resume before re-inspection. Only a bounded
/// wait with no progress (or a failed observation) preserves the fail-closed
/// deferral response.
fn await_durable_owner_repair_deferral(
    file: &Path,
    note: &str,
    input: &StopInput,
) -> Result<StopResponse> {
    let key = match agent_doc_repair_command_io::captured_finalize_resume_key(file) {
        Ok(Some(key)) => key,
        Ok(None) => {
            agent_doc_ops_log_io::log_op(
                file,
                "codex_stop_durable_owner_wait_skipped reason=missing_exact_resume_key action=fail_closed",
            );
            return Ok(durable_owner_repair_deferral_response(
                file,
                note,
                input.stop_hook_active,
            ));
        }
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "codex_stop_durable_owner_wait_skipped reason=resume_key_read_failed err={} action=fail_closed",
                    format!("{err:#}").replace('\n', " "),
                ),
            );
            return Ok(durable_owner_repair_deferral_response(
                file,
                note,
                input.stop_hook_active,
            ));
        }
    };

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "codex_stop_durable_owner_wait_started cycle_id={} capture_id={} action=await_controller_state_edge",
            key.cycle_id, key.capture_id,
        ),
    );
    let decision = match await_durable_owner_progress_with(
        file,
        &key.cycle_id,
        agent_doc_closeout_runtime_io::await_closeout_cycle_progress,
    ) {
        Ok(decision) => decision,
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "codex_stop_durable_owner_wait_failed cycle_id={} err={} action=fail_closed",
                    key.cycle_id,
                    format!("{err:#}").replace('\n', " "),
                ),
            );
            return Ok(durable_owner_repair_deferral_response(
                file,
                note,
                input.stop_hook_active,
            ));
        }
    };

    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "codex_stop_durable_owner_wait_settled cycle_id={} decision={decision:?}",
            key.cycle_id,
        ),
    );
    match decision {
        DurableOwnerProgressDecision::Reinspect => {
            invalidate_stop_document_cache();
            apply_stop(input)
        }
        DurableOwnerProgressDecision::ResumeThenReinspect => {
            match try_resume_captured_finalize_in_hook(file) {
                CapturedFinalizeHookResume::Closed => {
                    invalidate_stop_document_cache();
                    apply_stop(input)
                }
                CapturedFinalizeHookResume::NeedsOperator { reason } => {
                    Ok(captured_finalize_needs_operator_response(
                        file,
                        &reason,
                        &input.session_id,
                        input.stop_hook_active,
                    ))
                }
                CapturedFinalizeHookResume::Pending => Ok(durable_owner_repair_deferral_response(
                    file,
                    note,
                    input.stop_hook_active,
                )),
            }
        }
        DurableOwnerProgressDecision::StillPending => Ok(durable_owner_repair_deferral_response(
            file,
            note,
            input.stop_hook_active,
        )),
    }
}

fn attempt_stop_closeout(
    file: &Path,
    state: &SessionState,
    input: &StopInput,
) -> Result<StopCloseAttempt> {
    let mut phase_started = std::time::Instant::now();
    stop_phase("closeout_classify_payload");
    let payload =
        agent_doc_template::replay_guard::classify_replay_payload(&input.last_assistant_message);
    let has_response = matches!(
        payload,
        agent_doc_template::replay_guard::ReplayPayloadClassification::Replayable(_)
    );
    stop_phase("closeout_reopen_terminal_cycle");
    let (reopen, observed_cycle) = reopen_terminal_cycle_before_stop_capture(file, &payload)?;
    if reopen == StopCaptureReopen::PayloadAlreadyCommitted {
        return Ok(StopCloseAttempt::AlreadyCommitted);
    }
    invalidate_stop_document_cache();
    stop_phase("closeout_detect_bypassed_patchback");
    let has_bypassed_patchback =
        agent_doc_session_check_io::detect_bypassed_response_write(file)?.is_some();
    if !has_response && !has_bypassed_patchback {
        return Ok(match payload {
            agent_doc_template::replay_guard::ReplayPayloadClassification::Blocked(reason) => {
                StopCloseAttempt::StillOpen {
                    note: capture_blocked_stop_payload(
                        file,
                        &input.last_assistant_message,
                        &reason,
                        Some(state.last_prompt.as_str()),
                    ),
                }
            }
            agent_doc_template::replay_guard::ReplayPayloadClassification::Empty => {
                StopCloseAttempt::StillOpen {
                    note: capture_missing_stop_response(file, Some(state.last_prompt.as_str())),
                }
            }
            agent_doc_template::replay_guard::ReplayPayloadClassification::Replayable(_) => {
                StopCloseAttempt::NotPossible
            }
        });
    }

    let mut note = String::new();
    match &payload {
        agent_doc_template::replay_guard::ReplayPayloadClassification::Replayable(response) => {
            if let Some(capture_id) =
                materialized_cycle_capture_supersedes(file, response.as_ref())?
            {
                note.push_str(&format!(
                    " The cycle's retained response `{capture_id}` already owns this closeout, so an insufficient or duplicate closing chat message was not recaptured over it."
                ));
            } else {
                agent_doc_repair_io::pending::save_pending(file, response.as_ref())?;
                agent_doc_ops_log_io::log_op(file, "codex_stop_capture_saved");
                note.push_str(
                    " The latest assistant text was captured into the pending/capture ledger before auto-close.",
                );
            }
        }
        agent_doc_template::replay_guard::ReplayPayloadClassification::Blocked(reason) => {
            note.push_str(&capture_blocked_stop_payload(
                file,
                &input.last_assistant_message,
                reason,
                Some(state.last_prompt.as_str()),
            ));
        }
        agent_doc_template::replay_guard::ReplayPayloadClassification::Empty => {}
    }
    log_slow_stop_closeout_phase(file, "intent_capture", &mut phase_started);

    stop_phase("closeout_background_handoff");
    let ownership = agent_doc_capture_io::retained_write_ownership(file);
    if retained_capture_has_background_owner(ownership) {
        agent_doc_ops_log_io::log_op(
            file,
            "codex_stop_capture_handed_to_supervisor owner=durable_retained_capture action=background_finalize",
        );
        note.push_str(
            " The response is durable and a serving supervisor owns captured-finalize replay; editor delivery, reconciliation, and commit continue in the background.",
        );
        return Ok(StopCloseAttempt::CapturedByBackgroundOwner { note });
    }

    // Queue classification is needed only by the unowned, fail-closed repair
    // fallback. A retained capture belongs to the supervisor, which derives
    // the same completion effects from its serialized queue actor. Keeping
    // this after the handoff removes document parsing and controller reads
    // from the ordinary Stop critical path.
    stop_phase("closeout_active_queue_prompt");
    let active_queue_prompt = active_auto_queue_prompt(file)?;
    stop_phase("closeout_open_cycle_check");
    // `#stophookprojectionreuse`: the terminal-reopen check already read the
    // authoritative cycle projection for every replayable Stop payload. Reuse
    // that exact observation here. Starting another controller RPC and then a
    // cold ledger replay when the live actor was momentarily busy consumed
    // 38s of the Stop hook's 45s internal budget in production.
    let observed_cycle =
        cycle_for_queue_classification_with(active_queue_prompt.is_some(), observed_cycle, || {
            agent_doc_cycle_state_io::load_with_closeout_projection(file)
        })?;
    let queue_synthetic_cycle = active_queue_prompt.is_some()
        && open_cycle_started_from_unchanged_file(observed_cycle.as_ref());
    let captured_response_targets_queue_head = if queue_synthetic_cycle {
        match &payload {
            agent_doc_template::replay_guard::ReplayPayloadClassification::Replayable(response) => {
                response_explicitly_targets_current_queue_head(
                    file,
                    response.as_ref(),
                    "codex_stop_captured_response_targets_queue_head",
                )?
            }
            _ => false,
        }
    } else {
        false
    };
    let queue_completion_ids = if queue_synthetic_cycle && captured_response_targets_queue_head {
        match &payload {
            agent_doc_template::replay_guard::ReplayPayloadClassification::Replayable(response) => {
                let content_before_repair =
                    current_document_content(file, "codex_stop_auto_close_before_repair")?;
                let _goal_presets =
                    agent_doc_queue_io::goal_terminal_presets_guard(file, &content_before_repair);
                agent_doc_queue::queue_consume::queue_targeted_completion_id_for_current_head(
                    file,
                    None,
                    &content_before_repair,
                    response.as_ref(),
                    &[],
                )?
                .into_iter()
                .collect::<Vec<_>>()
            }
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    log_slow_stop_closeout_phase(file, "intent_classification", &mut phase_started);

    // `#stopretainedfailclosed`: a repair that cannot finish (typically an editor-owned
    // write retained under a deferred intent while the controller hands off) is a still-open
    // closeout whose owner the ownership predicate derives, not a hook failure. Propagating it here surfaced as "Stop hook failed closed" on fpe.md
    // (2026-09-30) while the same intent settled and committed 29s later.
    stop_phase("closeout_foreground_repair");
    let repair_guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let repair_effects =
        agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &repair_guard)?;
    let repair_outcome = match agent_doc_repair_io::run_with_queue_completion_ids(
        agent_doc_repair_runtime_io::repair_coordinator_effects(
            &repair_effects,
            &agent_doc_write_runtime_io::REPAIR_REPLAY_WRITE_EFFECTS,
        ),
        file,
        &queue_completion_ids,
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            if transient_queue_closeout_refusal(&err) {
                return Ok(StopCloseAttempt::QueueDebt {
                    reason: format!("{err:#}"),
                });
            }
            let ownership = agent_doc_capture_io::retained_write_ownership(file);
            let rendered = format!("{err:#}").replace('\n', " ");
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "codex_stop_closeout_repair_retained verdict={:?} err={}",
                    ownership.verdict(),
                    rendered,
                ),
            );
            note.push_str(&closeout_repair_retained_note(&err, ownership, file));
            if repair_failure_is_binary_owned_deferral(&rendered, ownership.verdict()) {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_closeout_repair_deferred verdict={} owner=durable_keyed_retry action=await_controller_state_edge",
                        ownership.verdict().as_str(),
                    ),
                );
                return Ok(StopCloseAttempt::RepairDeferredToDurableOwner { note });
            }
            return Ok(StopCloseAttempt::StillOpen { note });
        }
    };
    drop(repair_guard);
    // Repair wrote the document; the pre-repair memo is now stale.
    invalidate_stop_document_cache();
    log_slow_stop_closeout_phase(file, "intent_repair", &mut phase_started);
    if repair_outcome.replayed_response() {
        note.push_str(" The hook replayed the response through the normal write path.");
    } else if repair_outcome.repaired() {
        note.push_str(" The hook repaired the pending closeout state before auto-close.");
    }
    let queue_repair_explicitly_closes_head = queue_synthetic_cycle
        && repair_outcome.replayed_response()
        && captured_response_targets_queue_head;
    if queue_repair_explicitly_closes_head {
        match consume_recovered_queue_head(
            file,
            active_queue_prompt.as_deref().unwrap_or_default(),
            &queue_completion_ids,
        ) {
            Ok(Some(outcome)) => {
                note.push_str(&format!(
                    " The hook consumed the completed queue head {:?} before commit.",
                    outcome.consumed_text
                ));
            }
            Ok(None) => {}
            Err(err) => {
                note.push_str(&format!(
                    " The hook wrote or recovered the response but could not consume the completed queue head: {err}."
                ));
                return Ok(StopCloseAttempt::StillOpen { note });
            }
        }
    } else if queue_synthetic_cycle && repair_outcome.repaired() {
        note.push_str(" The hook preserved the active queue head because the repair did not explicitly close it.");
    }

    if !agent_doc_git_io::status::is_in_git_repo(file) {
        note.push_str(
            " The document is not in a git repository, so the hook could not finish the required commit boundary automatically.",
        );
        return Ok(StopCloseAttempt::StillOpen { note });
    }

    // Strict repair replay already runs the required commit/session-check path.
    // Consume that receipt only while it still matches: queue maintenance or
    // operator edits after replay must cross a new closeout boundary.
    if repair_outcome.replayed_response()
        && agent_doc_flow_io::closeout::replay_closeout_still_proven(
            file,
            &fresh_document_content(file, "codex_stop_replay_terminal_receipt")?,
        )?
    {
        agent_doc_ops_log_io::log_op(
            file,
            "codex_stop_auto_close_success source=strict_replay_receipt",
        );
        return Ok(StopCloseAttempt::Closed);
    }
    match agent_doc_closeout_runtime_io::complete_required_closeout(file, false) {
        Ok(true) => {
            note.push_str(" The hook finished the commit boundary automatically.");
        }
        Ok(false) => {}
        Err(err) => {
            if transient_queue_closeout_refusal(&err) {
                return Ok(StopCloseAttempt::QueueDebt {
                    reason: format!("{err:#}"),
                });
            }
            let ownership = agent_doc_capture_io::retained_write_ownership(file);
            let rendered = format!("{err:#}").replace('\n', " ");
            // `#stopnextedit`: this typed refusal proves the response is
            // already committed and only a newer operator-authored queue,
            // backlog, status, or other typed-component edit remains. Its
            // shared remedy explicitly says END THIS TURN and let the next
            // cycle answer that edit. Do not turn that successful boundary
            // into a Codex hook block by wrapping it as `StillOpen`.
            if unanswered_edit_pending_commit_refusal(&err) {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_auto_close_next_cycle verdict=unanswered_edit_pending action=allow_exit err={rendered} (#stopnextedit)"
                    ),
                );
                return Ok(StopCloseAttempt::UnansweredEditPending);
            }
            match closeout_failure_disposition(&rendered, ownership.verdict()) {
                CloseoutFailureDisposition::DeferToDurableOwner => {
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "codex_stop_auto_close_closeout_deferred verdict={} reason=captured_response_not_materialized owner=durable_retained_capture err={rendered}",
                            ownership.verdict().as_str(),
                        ),
                    );
                    return Ok(StopCloseAttempt::DeferredToDurableOwner);
                }
                CloseoutFailureDisposition::AwaitDurableOwner => {
                    agent_doc_ops_log_io::log_op(
                        file,
                        &format!(
                            "codex_stop_auto_close_closeout_deferred verdict={} reason=closeout_owner_active owner=durable_keyed_retry action=await_controller_state_edge err={rendered}",
                            ownership.verdict().as_str(),
                        ),
                    );
                    note.push_str(&closeout_repair_retained_note(&err, ownership, file));
                    return Ok(StopCloseAttempt::RepairDeferredToDurableOwner { note });
                }
                CloseoutFailureDisposition::FailClosed => {}
            }
            agent_doc_ops_log_io::log_op(
                file,
                &format!("codex_stop_auto_close_closeout_failed err={err}"),
            );
            note.push_str(&format!(
                " The hook wrote or recovered the response but could not finish the required commit boundary: {err}."
            ));
            return Ok(StopCloseAttempt::StillOpen { note });
        }
    }
    agent_doc_ops_log_io::log_op(file, "codex_stop_auto_close_success");
    Ok(StopCloseAttempt::Closed)
}

/// Whether the final commit boundary refused because a newer unanswered
/// typed-component edit must remain uncommitted for the next cycle.
///
/// This is a typed error-chain check, not diagnostic parsing: the refusal's
/// wording is operator guidance and may evolve independently.
fn unanswered_edit_pending_commit_refusal(error: &anyhow::Error) -> bool {
    agent_doc_commit_io::retained_write_commit_refusal_verdict(error)
        == Some(agent_doc_turn::write_ownership::RetainedWriteVerdict::UnansweredEditPending)
}

fn codex_transient_queue_continuation(
    input: &StopInput,
    file: &Path,
    reason: String,
) -> Result<StopResponse> {
    codex_transient_queue_continuation_with(input, file, reason, code_mode_host_probe_for_stop())
}

/// `#codexcodemodehost` (GH #459): tests must not follow the machine's Codex
/// install. A bare `codex` with no host would turn every transient-queue Stop
/// into the infrastructure refusal and hide the dispatch path. Production
/// probes PATH. Tests of the `Missing` recovery pass the probe into
/// [`codex_transient_queue_continuation_with`].
fn code_mode_host_probe_for_stop()
-> agent_doc_codex_hook_io::codex_code_mode_host::CodeModeHostProbe {
    #[cfg(test)]
    {
        agent_doc_codex_hook_io::codex_code_mode_host::CodeModeHostProbe::NotRequired {
            codex: PathBuf::from("codex"),
        }
    }
    #[cfg(not(test))]
    {
        agent_doc_codex_hook_io::codex_code_mode_host::probe()
    }
}

fn codex_transient_queue_continuation_with(
    input: &StopInput,
    file: &Path,
    reason: String,
    host: agent_doc_codex_hook_io::codex_code_mode_host::CodeModeHostProbe,
) -> Result<StopResponse> {
    if let Some(block) = code_mode_host_blocks_dispatch(&input.last_assistant_message, &host) {
        agent_doc_ops_log_io::log_op(
            file,
            "codex_stop_code_mode_host_unavailable action=refuse_dispatch rows=kept (#codexcodemodehost)",
        );
        return Ok(StopResponse::RefuseExit {
            reason: format!(
                "{block}\nThe owed transitions below stay deferred until that host can spawn. They are not instructions for this turn.\n{reason}"
            ),
        });
    }
    if input.stop_hook_active {
        let content = current_document_content(file, "codex_stop_pending_queue_handoff")?;
        let assessment = agent_doc_queue_io::transient_closeout::assess(file, &content)?;
        if hand_off_pending_queue_at_stop(
            file,
            &content,
            &assessment,
            agent_doc_controller_io::project_controller::supervisor_drain_readiness_for_doc,
        )? {
            return Ok(StopResponse::AllowExit);
        }
    }
    Ok(StopResponse::ContinueTurn {
        class: StopContinuationClass::Queue,
        reason: format!(
            "{reason} Continue the owed queue work using `agent-doc plan {file}`. Preserve the committed response and queue row identity. Dispatch any pending worker work, finish its effects, and persist its result through the normal agent-doc closeout.",
            file = file.display(),
        ),
    })
}

/// When Codex cannot spawn `codex-code-mode-host`, queue debt is blocking
/// infrastructure. Another dispatch would call `functions.exec` on that same
/// host (GH #459). `None` when this Codex can still run tools.
fn code_mode_host_blocks_dispatch(
    message: &str,
    host: &agent_doc_codex_hook_io::codex_code_mode_host::CodeModeHostProbe,
) -> Option<String> {
    use agent_doc_codex_hook_io::codex_code_mode_host::CodeModeHostProbe;
    use agent_doc_turn_executor::codex_launch::{
        codex_code_mode_host_unavailable_diagnostic, looks_like_codex_code_mode_host_unavailable,
    };
    let detail = match host {
        CodeModeHostProbe::Missing { .. } => host.missing_message()?,
        CodeModeHostProbe::Found { .. } | CodeModeHostProbe::NotRequired { .. } => return None,
        CodeModeHostProbe::CodexAbsent | CodeModeHostProbe::Unverified { .. }
            if looks_like_codex_code_mode_host_unavailable(message) =>
        {
            codex_code_mode_host_unavailable_diagnostic(message)
        }
        CodeModeHostProbe::CodexAbsent | CodeModeHostProbe::Unverified { .. } => return None,
    };
    Some(format!(
        "Blocking infrastructure, not a dispatch (#codexcodemodehost): Codex `functions.exec` cannot spawn `codex-code-mode-host`. Pending queue rows stay live. Do not claim them, spawn a worker, or bind a worker through this host. {detail} After `codex-code-mode-host` from the same Codex release is installed beside `codex` or on PATH, the next turn can dispatch the rows that are still pending."
    ))
}

fn transient_queue_closeout_refusal(error: &anyhow::Error) -> bool {
    agent_doc_queue::transient_closeout::is_normal_closeout_failure(&format!("{error:#}"))
}

/// Whether a failed commit boundary is a deferral the binary already owns.
///
/// Only the missing-captured-response refusal qualifies, and only while the
/// shared ownership predicate says something durable holds the intent
/// (`Deferred`): the retained capture's keyed worker projects the body and
/// commits on the next delivery edge. Every other verdict, including a durable
/// but unowned capture, stays fail-closed so the agent is told to act.
fn closeout_failure_disposition(
    rendered_error: &str,
    verdict: agent_doc_turn::write_ownership::RetainedWriteVerdict,
) -> CloseoutFailureDisposition {
    if verdict != agent_doc_turn::write_ownership::RetainedWriteVerdict::Deferred {
        return CloseoutFailureDisposition::FailClosed;
    }
    if agent_doc_repair_command_io::captured_finalize_retry_at(rendered_error).is_some() {
        return CloseoutFailureDisposition::AwaitDurableOwner;
    }
    if agent_doc_git_io::capture_materialization_guard::is_missing_captured_response_refusal(
        rendered_error,
    ) {
        return CloseoutFailureDisposition::DeferToDurableOwner;
    }
    CloseoutFailureDisposition::FailClosed
}

/// Whether repair has already handed the exact write to the controller-owned
/// retained-intent retry. Validation, parse, and evidence failures are excluded:
/// those need a corrected owner response and cannot converge from a state edge.
fn repair_failure_is_binary_owned_deferral(
    rendered_error: &str,
    verdict: agent_doc_turn::write_ownership::RetainedWriteVerdict,
) -> bool {
    verdict == agent_doc_turn::write_ownership::RetainedWriteVerdict::Deferred
        && (agent_doc_turn::write_ownership::is_retained_write_refusal(rendered_error)
            || agent_doc_repair_command_io::captured_finalize_retry_at(rendered_error).is_some())
}

/// Mint a fresh capture cycle when the Stop payload arrives after a committed
/// predecessor.
///
/// `#fixlazilycodex`: a payload HEAD already holds verbatim is the committed
/// closeout's own text — a Stop after a proven terminal closeout. That is an
/// idempotent no-op ([`StopCaptureReopen::PayloadAlreadyCommitted`]), not a
/// failure: refusing it as an error made the hook fail closed on a cycle that
/// had converged and committed. A payload visible only in the uncommitted
/// current authority, or no HEAD at all, still fails closed.
fn reopen_terminal_cycle_before_stop_capture(
    file: &Path,
    payload: &agent_doc_template::replay_guard::ReplayPayloadClassification<'_>,
) -> Result<(StopCaptureReopen, StopCycleObservation)> {
    let agent_doc_template::replay_guard::ReplayPayloadClassification::Replayable(response) =
        payload
    else {
        return Ok((
            StopCaptureReopen::NotNeeded,
            StopCycleObservation::not_read(),
        ));
    };
    let observed_cycle = match agent_doc_cycle_state_io::load_with_closeout_projection(file) {
        Ok(cycle) => cycle,
        // Preserve the old `cycle_already_committed` behavior: this check is
        // opportunistic, so an unavailable projection means "not observed",
        // not a new Stop failure. Queue patchback classification may make its
        // one required retry below.
        Err(_) => {
            return Ok((
                StopCaptureReopen::NotNeeded,
                StopCycleObservation::not_read(),
            ));
        }
    };
    let Some(previous_cycle_id) = observed_cycle
        .as_ref()
        .filter(|cycle| cycle.phase == agent_doc_turn::CyclePhase::Committed)
        .map(|cycle| cycle.cycle_id.clone())
    else {
        return Ok((
            StopCaptureReopen::NotNeeded,
            StopCycleObservation::observed(observed_cycle),
        ));
    };
    let Some(head) = agent_doc_git_io::revision::show_head(file)? else {
        anyhow::bail!(
            "post-commit Stop closeout cannot mint a fresh capture cycle without a HEAD baseline"
        );
    };
    if agent_doc_turn::response_replay::response_materialized_in_content(response.as_ref(), &head) {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "codex_stop_post_commit_payload_already_committed cycle_id={previous_cycle_id} capture_created=false reopened=false (#fixlazilycodex)"
            ),
        );
        return Ok((
            StopCaptureReopen::PayloadAlreadyCommitted,
            StopCycleObservation::observed(observed_cycle),
        ));
    }

    let current = current_document_content(file, "codex_stop_post_commit_cycle_baseline")?;
    if agent_doc_turn::response_replay::response_materialized_in_content(
        response.as_ref(),
        &current,
    ) {
        anyhow::bail!(
            "post-commit Stop payload is already materialized in current document authority; refusing to capture it under a fresh cycle"
        );
    }

    let reopened = agent_doc_cycle_state_io::start_out_of_band_closeout_preflight(
        file,
        Some(&head),
        Some(&current),
    )?;
    anyhow::ensure!(
        reopened.cycle_id != previous_cycle_id,
        "post-commit Stop closeout failed to mint a fresh cycle: terminal cycle {} was reused",
        previous_cycle_id
    );
    anyhow::ensure!(
        agent_doc_flow_io::closeout::cycle_already_committed(file).is_none(),
        "post-commit Stop closeout minted cycle {} but the closeout projection remained terminal",
        reopened.cycle_id
    );
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "codex_stop_post_commit_prompt_cycle_reopened previous_cycle_id={} cycle_id={} source=replayable_stop_payload",
            previous_cycle_id, reopened.cycle_id
        ),
    );
    Ok((
        StopCaptureReopen::Reopened,
        StopCycleObservation::observed(Some(reopened)),
    ))
}

/// `#stoprecapturesupersede`: the open cycle already holds a live capture whose
/// response is visible in the document, and the Stop hook's final chat message
/// is not. Codex routinely ends a turn with a short chat restatement after its
/// real `agent-doc respond`; recapturing that as the cycle's response superseded
/// the real one, and its later replay (headed "recovered response") replaced the
/// visible answer in `src/haiven-dev/tasks/api.md` on 2026-09-28, diverging the
/// controller from the editor that still held the original. Returns the
/// existing capture id when the recapture must be skipped.
fn materialized_cycle_capture_supersedes(file: &Path, message: &str) -> Result<Option<String>> {
    let Some(closeout) = agent_doc_cycle_state_io::load_closeout_projection(file)? else {
        return Ok(None);
    };
    if closeout.captured_response_retired_reason.is_some() {
        return Ok(None);
    }
    let Some(capture) = closeout
        .captured_response
        .filter(|capture| closeout.cycle_id.as_deref() == Some(capture.cycle_id.as_str()))
        .filter(|capture| !capture.response_body.trim().is_empty())
    else {
        return Ok(None);
    };
    let current = current_document_content(file, "codex_stop_existing_capture_check")?;
    let existing_visible = agent_doc_turn::response_replay::response_materialized_in_content(
        &capture.response_body,
        &current,
    );
    let message_visible =
        agent_doc_turn::response_replay::response_materialized_in_content(message, &current);
    if message_visible {
        return Ok(None);
    }
    if !existing_visible {
        let Some(cycle) = agent_doc_cycle_state_io::load_with_closeout_projection(file)?
            .filter(|cycle| cycle.cycle_id == capture.cycle_id)
        else {
            return Ok(None);
        };
        let baseline = capture.baseline_content.as_deref();
        // The durable "free-text" selection also includes prompt-preset
        // invocations. The shared closeout validator therefore accepts either
        // an exact queue quote or every resolved preset expansion, exactly as
        // the later pre-write gate does.
        let missing_before = agent_doc_queue::queue_closeout_guard::selected_free_text_prompts_missing_response_evidence_for_closeout(
            baseline,
            &current,
            &capture.response_body,
            &cycle.selected_free_text_queue_heads,
            false,
        )?;
        if !missing_before.is_empty() {
            let missing_after = agent_doc_queue::queue_closeout_guard::selected_free_text_prompts_missing_response_evidence_for_closeout(
                baseline,
                &current,
                message,
                &cycle.selected_free_text_queue_heads,
                false,
            )?;
            if !missing_after.is_empty() {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "codex_stop_recapture_skipped file={} cycle_id={} capture_id={} reason=retained_capture_still_missing_selected_queue_response_evidence missing_before={} missing_after={}",
                        file.display(),
                        capture.cycle_id,
                        capture.capture_id,
                        missing_before.len(),
                        missing_after.len(),
                    ),
                );
                return Ok(Some(capture.capture_id));
            }
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "codex_stop_retained_capture_owner_repair file={} cycle_id={} capture_id={} old_response_sha256={} new_response_sha256={} repaired_selected_queue_response_evidence={} action=replace_same_capture_id authority=current_document",
                    file.display(),
                    capture.cycle_id,
                    capture.capture_id,
                    capture.response_sha256,
                    agent_doc_hash::content_hash(message),
                    missing_before.len(),
                ),
            );
            return Ok(None);
        }
    }
    if !existing_visible {
        return Ok(None);
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "codex_stop_recapture_skipped file={} cycle_id={} capture_id={} reason=materialized_cycle_capture",
            file.display(),
            capture.cycle_id,
            capture.capture_id,
        ),
    );
    Ok(Some(capture.capture_id))
}

fn capture_assistant_text(file: &Path, state: &SessionState, input: &StopInput) -> String {
    // A capture writes the document; a later read in this same invocation must
    // re-materialize rather than serve the pre-write snapshot.
    invalidate_stop_document_cache();
    match agent_doc_template::replay_guard::classify_replay_payload(&input.last_assistant_message) {
        agent_doc_template::replay_guard::ReplayPayloadClassification::Empty => {
            capture_missing_stop_response(file, Some(state.last_prompt.as_str()))
        }
        agent_doc_template::replay_guard::ReplayPayloadClassification::Replayable(response) => {
            match materialized_cycle_capture_supersedes(file, response.as_ref()) {
                Ok(Some(capture_id)) => {
                    return format!(
                        " The cycle's retained response `{capture_id}` already owns this closeout, so an insufficient or duplicate closing chat message was not recaptured over it."
                    );
                }
                Ok(None) => {}
                Err(err) => {
                    return format!(
                        " The hook could not check the cycle's existing capture, so it did not recapture the final assistant text: {err}."
                    );
                }
            }
            match agent_doc_repair_io::pending::save_pending(file, response.as_ref()) {
                Ok(()) => {
                    agent_doc_ops_log_io::log_op(file, "codex_stop_capture_saved");
                    " The latest assistant text was captured into the pending/capture ledger before the turn stopped.".to_string()
                }
                Err(err) => format!(
                    " The hook could not capture the final assistant text before blocking the turn: {err}."
                ),
            }
        }
        agent_doc_template::replay_guard::ReplayPayloadClassification::Blocked(reason) => {
            capture_blocked_stop_payload(
                file,
                &input.last_assistant_message,
                &reason,
                Some(state.last_prompt.as_str()),
            )
        }
    }
}

fn capture_missing_stop_response(file: &Path, last_prompt: Option<&str>) -> String {
    invalidate_stop_document_cache();
    let reason = "the Stop hook received no final assistant closeout; this can happen when Codex stops after a tool-only or authentication step before the assistant emits the final response";
    match agent_doc_codex_hook_io::save_blocked_stop_payload(
        file,
        "",
        reason,
        "missing_last_assistant_message",
        last_prompt,
    ) {
        Ok(path) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "codex_stop_capture_missing_response path={} reason={reason}",
                    path.display()
                ),
            );
            format!(
                " The hook did not receive a non-empty `last_assistant_message`; this can happen when Codex stops after a tool-only or authentication step such as an MCP OAuth/authenticate flow before the final closeout is emitted. It saved a diagnostic record at `{}` with the tracked prompt so you can resume the turn, respond in the document, and still finish with `agent-doc finalize` / `agent-doc session-check`.",
                path.display()
            )
        }
        Err(err) => format!(
            " The hook did not receive a non-empty `last_assistant_message`; this can happen when Codex stops after a tool-only or authentication step such as an MCP OAuth/authenticate flow before the final closeout is emitted, and it could not save the diagnostic record: {err}.",
        ),
    }
}

fn capture_blocked_stop_payload(
    file: &Path,
    payload: &str,
    reason: &str,
    last_prompt: Option<&str>,
) -> String {
    invalidate_stop_document_cache();
    match agent_doc_codex_hook_io::save_blocked_stop_payload(
        file,
        payload,
        reason,
        "blocked_replay_payload",
        last_prompt,
    ) {
        Ok(path) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "codex_stop_capture_blocked path={} reason={}",
                    path.display(),
                    reason
                ),
            );
            format!(
                " The hook captured the blocked `last_assistant_message` for diagnostics at `{}` and refused to replay it because {}.",
                path.display(),
                reason
            )
        }
        Err(err) => format!(
            " The hook refused to replay `last_assistant_message` because {} and could not save the blocked payload for diagnostics: {err}.",
            reason
        ),
    }
}

fn read_stdin_payload() -> Result<String> {
    use std::io::Read;

    let mut payload = String::new();
    std::io::stdin()
        .read_to_string(&mut payload)
        .context("read hook payload from stdin")?;
    Ok(payload)
}

fn response_explicitly_targets_current_queue_head(
    file: &Path,
    response: &str,
    source: &str,
) -> Result<bool> {
    let content = current_document_content(file, source)?;
    let Some(queue_head) = agent_doc_queue::queue_heads::active_queue_head_text(&content)? else {
        return Ok(false);
    };
    Ok(
        agent_doc_queue::queue_response::response_explicitly_targets_queue_head(
            response,
            &queue_head,
        ),
    )
}

thread_local! {
    /// `#codexstopbudgetblind`: one materialized document per path, per Stop
    /// hook invocation.
    ///
    /// The hook is a read-only status gate, and it asks the same question from
    /// several places — active prompt handling and closeout recovery can each
    /// resolve the document. On a live
    /// editor every one of those is a controller round-trip plus a full CRDT
    /// materialization; the dogfood ops log shows four for a 51KB document in a
    /// single invocation, all returning the identical `text_hash`.
    ///
    /// Memoizing also makes the hook's decisions self-consistent within one
    /// invocation.
    ///
    /// Scoped to the worker thread and dropped with it, so no invocation can
    /// serve another one's content. Cleared explicitly by
    /// [`invalidate_stop_document_cache`] if the hook ever mutates the document.
    static STOP_DOCUMENT_CACHE: std::cell::RefCell<
        std::collections::HashMap<PathBuf, String>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());

    #[cfg(test)]
    static STOP_DOCUMENT_RESOLVE_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    static STOP_QUEUE_PARSE_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_stop_read_instrumentation() {
    STOP_DOCUMENT_RESOLVE_COUNT.with(|count| count.set(0));
    STOP_QUEUE_PARSE_COUNT.with(|count| count.set(0));
}

#[cfg(test)]
fn stop_read_instrumentation() -> (u64, u64) {
    (
        STOP_DOCUMENT_RESOLVE_COUNT.with(std::cell::Cell::get),
        STOP_QUEUE_PARSE_COUNT.with(std::cell::Cell::get),
    )
}

/// Drop the Stop hook's memoized document content.
///
/// Call after any path that can change the document within one invocation, so a
/// later read in the same invocation re-materializes instead of serving a
/// pre-write snapshot.
fn invalidate_stop_document_cache() {
    STOP_DOCUMENT_CACHE.with(|cache| cache.borrow_mut().clear());
}

/// The uncached resolution. Kept as its own function so the realtime-IO call
/// keeps the exact one-line shape the architecture guard in `tests/test_cli.rs`
/// pins, and so the memo above it is visibly a wrapper rather than a rewrite of
/// how the Stop hook reads a document.
fn resolve_document_content_uncached(file: &Path, source: &str) -> Result<String> {
    #[cfg(test)]
    STOP_DOCUMENT_RESOLVE_COUNT.with(|count| count.set(count.get() + 1));
    agent_doc_document_realtime_io::try_resolve_current_document_content(file, source).with_context(
        || {
            format!(
                "{source}: failed to resolve current document {}",
                file.display()
            )
        },
    )
}

/// Re-resolve the document after this invocation may have written it.
///
/// Stale-memo receipt (stop-receipt-stale-memo): the strict replay receipt compares the CURRENT
/// document against the hash its terminal closeout recorded. Both recovery
/// paths memoize the document before repair (to classify the queue head), and
/// repair then writes the response and commits it. Reading the receipt through
/// the memo compared the pre-repair text against the post-commit hash, so the
/// receipt never matched and every replay ran a second, redundant full
/// closeout (commit authority + session-check, several seconds per pass and
/// proportionally more under load) inside the Stop hook's wall-clock budget.
fn fresh_document_content(file: &Path, source: &str) -> Result<String> {
    invalidate_stop_document_cache();
    current_document_content(file, source)
}

fn current_document_content(file: &Path, source: &str) -> Result<String> {
    if let Some(cached) = STOP_DOCUMENT_CACHE.with(|cache| cache.borrow().get(file).cloned()) {
        return Ok(cached);
    }
    let content = resolve_document_content_uncached(file, source)?;
    STOP_DOCUMENT_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .insert(file.to_path_buf(), content.clone())
    });
    Ok(content)
}

fn active_auto_queue_prompt(file: &Path) -> Result<Option<String>> {
    // Single source of truth: the shared queue-continuation detector
    // (#codex-auto-queue-stalled-final-gate). Keeps the Stop-hook continuation
    // decision identical to the durable marker and `session-check` gate.
    //
    // The Stop hook already has an editor-authoritative content resolver. Do
    // not drop back to the file-backed adapter here: a native editor save may
    // still be converging after finalize has reaped the completed head, and
    // rereading disk would re-serve that stale head even though the CRDT model
    // already exposes the next one (`#stopcurrentqueuehead`).
    // This is deliberately uncached. Earlier phases in the same Stop-hook
    // invocation may have completed a repair/write after memoizing the
    // pre-write projection; continuation selection is the final gate and must
    // re-resolve authority after those mutations.
    let content = resolve_document_content_uncached(file, "stop_active_auto_queue_head")?;
    active_auto_queue_prompt_for_content(file, &content)
}

fn active_auto_queue_prompt_for_content(file: &Path, content: &str) -> Result<Option<String>> {
    #[cfg(test)]
    STOP_QUEUE_PARSE_COUNT.with(|count| count.set(count.get() + 1));
    Ok(
        agent_doc_queue_io::queue_continuation::detect_for_content(file, content)?
            .map(|continuation| continuation.head_prompt),
    )
}

fn open_cycle_started_from_unchanged_file(
    state: Option<&agent_doc_cycle_state_io::CycleState>,
) -> bool {
    let Some(state) = state else {
        return false;
    };
    if !state.is_open() {
        return false;
    }
    match (&state.normalized_snapshot_hash, &state.normalized_file_hash) {
        (Some(snapshot), Some(file)) => snapshot == file,
        _ => match (&state.snapshot_hash, &state.file_hash) {
            (Some(snapshot), Some(file)) => snapshot == file,
            _ => false,
        },
    }
}

fn cycle_for_queue_classification_with(
    active_queue_prompt: bool,
    observation: StopCycleObservation,
    load: impl FnOnce() -> Result<Option<agent_doc_cycle_state_io::CycleState>>,
) -> Result<Option<agent_doc_cycle_state_io::CycleState>> {
    if observation.read {
        return Ok(observation.cycle);
    }
    // A non-replayable payload normally returns before queue classification.
    // The sole path that reaches here is a detected direct patchback, for which
    // no terminal-reopen read was needed; perform its one required read now.
    if active_queue_prompt {
        load()
    } else {
        Ok(None)
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact sdk-dev.md 2026-11-22 failure. A
    /// controller RPC deadline is classified as a busy controller whether it
    /// arrives bare (the queue-drain-stall status RPC) or under the
    /// document-read context, and the hook answer it produces ends the turn
    /// (no `decision`) while naming the skipped check to the operator.
    #[test]
    fn controller_deadline_degrades_to_visible_allow_instead_of_block() {
        let bare = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out after 5.0s waiting for project controller response",
        ));
        assert!(claude_stop_error_is_controller_busy(&bare));
        let wrapped = anyhow::anyhow!("timed out after 5.0s waiting for project controller response")
            .context("claude_stop_transient_closeout: failed to resolve current document tasks/sdk/sdk-dev.md");
        assert!(claude_stop_error_is_controller_busy(&wrapped));

        let output = claude_stop_controller_busy_output(&bare);
        assert!(
            output.get("decision").is_none(),
            "a busy controller must not block the final answer: {output}"
        );
        let message = output
            .get("systemMessage")
            .and_then(serde_json::Value::as_str)
            .expect("the skipped check is visible to the operator");
        assert!(message.contains("route supervisor"), "{message}");
        assert!(
            message.contains("waiting for project controller response"),
            "{message}"
        );
        assert!(
            !message.contains("Do not send the final answer"),
            "{message}"
        );
    }

    /// Only a controller deadline degrades. Any other hook error still fails
    /// closed on the first Stop so a genuinely broken check is reported.
    #[test]
    fn non_deadline_stop_error_is_not_a_busy_controller() {
        let err = anyhow::anyhow!("state.db: malformed ledger row")
            .context("load the bound session for this Stop");
        assert!(!claude_stop_error_is_controller_busy(&err));
    }

    /// `#stopmissingreplica`: the first status-only integrity probe (the
    /// accept-duplicate check) names this sentence when the editor is attached
    /// and its current replica is missing. Stop continues or allows; it does
    /// not wrap that observation as "failed closed", and it does not classify
    /// the duplicate from disk.
    #[test]
    fn stop_hook_missing_replica_accept_duplicate_does_not_fail_closed() {
        let file = Path::new("/tmp/session.md");
        let source = "session-check:jb_cache_conflict_accept_duplicate";
        let sentence = format!(
            "{source}: editor authority is attached but its current replica is missing for {}",
            file.display()
        );
        let wrapped = anyhow::anyhow!(sentence.clone());
        assert!(
            agent_doc_document_realtime_io::is_editor_attached_missing_replica_error(&wrapped),
            "{sentence}"
        );
        let unrelated = anyhow::anyhow!("disk read failed for /tmp/session.md");
        assert!(
            !agent_doc_document_realtime_io::is_editor_attached_missing_replica_error(&unrelated)
        );

        let typed = agent_doc_document_realtime_io::EditorAttachedMissingReplicaError {
            source: source.to_string(),
            file: file.to_path_buf(),
        };
        assert_eq!(typed.to_string(), sentence);
        let typed_err = anyhow::Error::new(
            agent_doc_document_realtime_io::EditorAttachedMissingReplicaError {
                source: source.to_string(),
                file: file.to_path_buf(),
            },
        );
        assert!(
            agent_doc_document_realtime_io::is_editor_attached_missing_replica_error(&typed_err)
        );

        assert!(matches!(
            missing_replica_disposition(file, false, false, &sentence),
            MissingReplicaDisposition::Restore
        ));

        let StopResponse::ContinueTurn { class, reason } =
            missing_replica_stop_response(file, false, &sentence)
        else {
            panic!("the first report must continue the turn");
        };
        assert_eq!(class, StopContinuationClass::Recovery);
        assert!(reason.contains("replica"), "{reason}");
        assert!(!reason.contains("failed closed"), "{reason}");
        assert!(
            !reason.starts_with(StopContinuationClass::Recovery.prefix()),
            "{reason}"
        );
        let wire = serde_json::to_value(StopResponse::ContinueTurn {
            class,
            reason: reason.clone(),
        })
        .unwrap();
        let wire_reason = wire["reason"].as_str().unwrap();
        assert_eq!(
            wire_reason.matches("Recovery continuation").count(),
            1,
            "{wire_reason}"
        );
        assert!(wire_reason.contains("replica"), "{wire_reason}");
        assert!(!wire_reason.contains("failed closed"), "{wire_reason}");
        assert_eq!(
            missing_replica_stop_response(file, true, &sentence),
            StopResponse::AllowExit
        );
    }

    fn actor(
        state: agent_doc_controller::actor::ActorState,
    ) -> agent_doc_controller::actor::ActorRecord {
        agent_doc_controller::actor::ActorRecord {
            document_id: "doc".to_string(),
            session_id: "session".to_string(),
            generation: 7,
            pane_id: "%218".to_string(),
            window_id: "@0".to_string(),
            harness: "codex".to_string(),
            state,
            last_transition: agent_doc_controller::actor::ActorLastTransition {
                caller: "test".to_string(),
                reason: "test".to_string(),
                timestamp: 1,
                prior_generation: 6,
                new_generation: 7,
            },
        }
    }

    #[test]
    fn harness_stop_uses_the_non_closed_document_actor_identity() {
        let actor = actor(agent_doc_controller::actor::ActorState::Ready);
        assert_eq!(
            stop_pane_identity(
                agent_doc_codex_hook_io::SessionIdentityOrigin::HarnessHook,
                Some(&actor),
            ),
            StopPaneIdentity::AuthoritativeActor("%218".to_string()),
        );
    }

    #[test]
    fn stop_actor_delegation_stays_closed_for_external_or_closed_bindings() {
        let ready = actor(agent_doc_controller::actor::ActorState::Ready);
        let closed = actor(agent_doc_controller::actor::ActorState::Closed);
        assert_eq!(
            stop_pane_identity(
                agent_doc_codex_hook_io::SessionIdentityOrigin::ExternalPrompt,
                Some(&ready),
            ),
            StopPaneIdentity::Ambient,
        );
        assert_eq!(
            stop_pane_identity(
                agent_doc_codex_hook_io::SessionIdentityOrigin::HarnessHook,
                Some(&closed),
            ),
            StopPaneIdentity::Ambient,
        );
        assert_eq!(
            stop_pane_identity(
                agent_doc_codex_hook_io::SessionIdentityOrigin::HarnessHook,
                None,
            ),
            StopPaneIdentity::Ambient,
        );
    }

    #[test]
    fn exact_actor_stop_retires_only_the_bound_panes_turn_status() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("task.md");
        std::fs::write(&file, "# task\n").expect("write task");
        agent_doc_turn_status_io::write_turn_active_marker(dir.path(), "%218")
            .expect("write bound marker");
        agent_doc_turn_status_io::write_turn_active_marker(dir.path(), "%219")
            .expect("write ambient marker");
        let input = StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "codex-turn".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: String::new(),
            stop_hook_active: false,
        };

        retire_bound_turn_status_on_stop(Some(dir.path()), "%218", &input, &file);

        assert!(!agent_doc_turn_status_io::turn_active_for_pane(
            dir.path(),
            "%218"
        ));
        assert!(agent_doc_turn_status_io::turn_active_for_pane(
            dir.path(),
            "%219"
        ));
        assert_eq!(
            agent_doc_turn_status_io::pane_harness_session(dir.path(), "%218")
                .map(|(session_id, _)| session_id),
            Some("codex-session".to_string())
        );
    }

    /// `#loopreentrynoop`: the continuation instruction must remain actionable
    /// after the first iteration.
    ///
    /// The original text named only "invoke the `loop` skill", which is a no-op
    /// once `/loop` is loaded -- every iteration but the first. With the other
    /// two routes forbidden (this message bans shelling the trigger,
    /// `#preflightinbinary` bans shelling preflight), an agent that followed it
    /// literally had no legal way to continue.
    #[test]
    fn continuation_reason_names_the_noop_case_and_a_working_reentry() {
        let reason = claude_stop_continuation_reason("/p/doc.md", "do [#x]");
        for needle in [
            "ScheduleWakeup",
            "exactly the prompt `/loop agent-doc /p/doc.md`",
            "not the `loop` skill",
            "admits no cycle",
            "Do not shell `agent-doc /p/doc.md` or `agent-doc preflight`",
            "do [#x]",
            "(`#loopreentrynoop`)",
        ] {
            assert!(reason.contains(needle), "lost `{needle}`: {reason}");
        }
        // `#stopfeedbacknoterror`: concise. The previous text was ~800 bytes
        // and said "not an error" beside a UI that labeled it an error.
        assert!(
            reason.len() <= 360 + 2 * "/p/doc.md".len(),
            "continuation must stay concise ({} bytes): {reason}",
            reason.len()
        );
        assert!(!reason.contains("error"), "{reason}");
    }

    /// A long multi-line free-text head is previewed, not quoted in full.
    #[test]
    fn continuation_reason_previews_a_long_head() {
        let head = format!("{}\nsecond line with a fenced log", "é".repeat(400));
        let reason = claude_stop_continuation_reason("/p/doc.md", &head);
        assert!(!reason.contains("second line"), "{reason}");
        assert!(reason.contains('…'), "{reason}");
        assert!(reason.len() < 700, "{} bytes", reason.len());
    }

    /// `#loopskillnoadmit`: a `loop` Skill call admits no cycle on ANY
    /// iteration, so the instruction must never order one — it leads with the
    /// scheduled submitted re-entry and only names the Skill call to rule it out.
    #[test]
    fn continuation_never_orders_a_loop_skill_call() {
        let reason = claude_stop_continuation_reason("/p/doc.md", "do [#x]");
        assert!(!reason.contains("Invoke the `loop` skill"), "{reason}");
        let wake = reason.find("ScheduleWakeup").unwrap();
        let skill = reason.find("loop` skill").unwrap();
        assert!(
            wake < skill,
            "the working re-entry must come first: {reason}"
        );
    }

    /// `#stopfeedbacknoterror`: the exact Claude Code Stop-hook output for a
    /// queue continuation is non-error `additionalContext` feedback (stdout
    /// JSON, exit 0), never a `decision: "block"`, which Claude Code labels a
    /// hook error. The fail-closed branch keeps `decision: "block"` because a
    /// hook failure is an error.
    #[test]
    fn claude_continuation_output_is_non_error_feedback_json() {
        let output = ClaudeStopContinuation {
            reason: claude_stop_continuation_reason("/p/doc.md", "do [#x]"),
        }
        .to_hook_output();
        assert_eq!(
            output,
            serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "Stop",
                    "additionalContext": claude_stop_continuation_reason("/p/doc.md", "do [#x]"),
                }
            })
        );
        assert!(output.get("decision").is_none(), "{output}");
        assert!(output.get("reason").is_none(), "{output}");
    }

    /// Codex's protocol calls a continuation `decision: "block"`; our typed
    /// outcome keeps that host spelling separate from a true refusal and makes
    /// every continuation's model-visible reason say that it is not an error.
    #[test]
    fn codex_stop_output_shapes_distinguish_continuation_from_refusal() {
        assert_eq!(
            serde_json::to_value(StopResponse::ContinueTurn {
                class: StopContinuationClass::SessionWriteback,
                reason: "r".to_string(),
            })
            .unwrap(),
            serde_json::json!({
                "decision": "block",
                "reason": "Session persistence continuation, not a refusal or error: r"
            })
        );
        assert_eq!(
            serde_json::to_value(StopResponse::ContinueTurn {
                class: StopContinuationClass::Queue,
                reason: "q".to_string(),
            })
            .unwrap(),
            serde_json::json!({
                "decision": "block",
                "reason": "Queue continuation, not an error: q"
            })
        );
        assert_eq!(
            serde_json::to_value(StopResponse::ContinueTurn {
                class: StopContinuationClass::StatusSync,
                reason: "s".to_string(),
            })
            .unwrap(),
            serde_json::json!({
                "decision": "block",
                "reason": "Final status synchronization, not an error: s"
            })
        );
        assert_eq!(
            serde_json::to_value(StopResponse::ContinueTurn {
                class: StopContinuationClass::Place,
                reason: "p".to_string(),
            })
            .unwrap(),
            serde_json::json!({
                "decision": "block",
                "reason": "Inline place checkpoint, not an error: p"
            })
        );
        assert_eq!(
            serde_json::to_value(StopResponse::ContinueTurn {
                class: StopContinuationClass::Recovery,
                reason: "x".to_string(),
            })
            .unwrap(),
            serde_json::json!({
                "decision": "block",
                "reason": "Recovery continuation, not a refusal or error: x"
            })
        );
        assert_eq!(
            serde_json::to_value(StopResponse::AllowExit).unwrap(),
            serde_json::json!({"continue": true})
        );
        assert_eq!(
            serde_json::to_value(StopResponse::RefuseExit {
                reason: "s".to_string()
            })
            .unwrap(),
            serde_json::json!({"continue": false, "stopReason": "s"})
        );
    }

    fn host_stop_input(message: &str, stop_hook_active: bool) -> StopInput {
        StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: "/tmp".to_string(),
            last_assistant_message: message.to_string(),
            stop_hook_active,
        }
    }

    fn transient_reason() -> String {
        "[session-check] INTERRUPTED: normal closeout refused while live queue rows are still transient (#transientcloseout)\n- row 📥 still pending: leave pending before the turn ends; a head that is still pending means the turn is not over".to_string()
    }

    /// GH #459: a missing `codex-code-mode-host` must not ask for another
    /// dispatch. `functions.exec` is the only way that dispatch can run, and
    /// it is what failed. The rows stay in the reason and the turn ends.
    #[test]
    fn missing_code_mode_host_refuses_dispatch_and_keeps_rows() {
        use agent_doc_codex_hook_io::codex_code_mode_host::CodeModeHostProbe;
        let host = CodeModeHostProbe::Missing {
            codex: PathBuf::from("/home/user/.local/bin/codex"),
            feature_enabled: Some(true),
            searched: vec![
                PathBuf::from("/home/user/.local/bin"),
                PathBuf::from("$PATH"),
            ],
        };
        let response = codex_transient_queue_continuation_with(
            &host_stop_input("", true),
            Path::new("/tmp/task.md"),
            transient_reason(),
            host,
        )
        .unwrap();
        let StopResponse::RefuseExit { reason } = response else {
            panic!("a missing host must end the turn instead of dispatching: {response:?}");
        };
        let wire = serde_json::to_value(StopResponse::RefuseExit {
            reason: reason.clone(),
        })
        .unwrap();
        assert!(wire.get("decision").is_none(), "{wire}");
        assert_eq!(wire["continue"], false);
        let stop_reason = wire["stopReason"].as_str().unwrap();
        assert!(stop_reason.contains("#codexcodemodehost"), "{stop_reason}");
        assert!(
            stop_reason.contains("Do not claim them, spawn a worker"),
            "{stop_reason}"
        );
        assert!(
            stop_reason.contains("Pending queue rows stay live"),
            "{stop_reason}"
        );
        assert!(stop_reason.contains("📥 still pending"), "{stop_reason}");
        assert!(
            stop_reason.contains("not instructions for this turn"),
            "{stop_reason}"
        );
        assert!(
            !stop_reason.contains("Dispatch any pending worker"),
            "{stop_reason}"
        );
        assert!(
            !stop_reason.starts_with("Queue continuation"),
            "{stop_reason}"
        );
    }

    /// The spawn error is enough when `codex features list` cannot prove the
    /// host. A recursive Stop still must not hand the rows to another dispatch.
    #[test]
    fn spawn_failure_text_blocks_dispatch_when_the_probe_is_unverified() {
        use agent_doc_codex_hook_io::codex_code_mode_host::CodeModeHostProbe;
        let message = "failed to spawn code-mode host /home/user/.local/bin/codex-code-mode-host: No such file or directory (os error 2)";
        let response = codex_transient_queue_continuation_with(
            &host_stop_input(message, true),
            Path::new("/tmp/task.md"),
            transient_reason(),
            CodeModeHostProbe::Unverified {
                codex: PathBuf::from("codex"),
                reason: "`codex features list` failed".to_string(),
            },
        )
        .unwrap();
        let StopResponse::RefuseExit { reason } = response else {
            panic!("spawn failure text must end the turn: {response:?}");
        };
        assert!(reason.contains("functions.exec"), "{reason}");
        assert!(reason.contains("📥 still pending"), "{reason}");
        assert!(!reason.contains("Dispatch any pending worker"), "{reason}");
    }

    #[test]
    fn a_present_or_unneeded_host_still_dispatches_transient_queue_debt() {
        use agent_doc_codex_hook_io::codex_code_mode_host::CodeModeHostProbe;
        let message = "failed to spawn code-mode host /home/user/.local/bin/codex-code-mode-host: No such file or directory (os error 2)";
        for host in [
            CodeModeHostProbe::Found {
                codex: PathBuf::from("/usr/bin/codex"),
                host: PathBuf::from("/usr/bin/codex-code-mode-host"),
                via_path: false,
            },
            CodeModeHostProbe::NotRequired {
                codex: PathBuf::from("/usr/bin/codex"),
            },
            CodeModeHostProbe::Unverified {
                codex: PathBuf::from("/usr/bin/codex"),
                reason: "`codex features list` failed".to_string(),
            },
            CodeModeHostProbe::CodexAbsent,
        ] {
            let message = if matches!(
                host,
                CodeModeHostProbe::Found { .. } | CodeModeHostProbe::NotRequired { .. }
            ) {
                message
            } else {
                ""
            };
            let response = codex_transient_queue_continuation_with(
                &host_stop_input(message, false),
                Path::new("/tmp/task.md"),
                transient_reason(),
                host,
            )
            .unwrap();
            let StopResponse::ContinueTurn { class, reason } = response else {
                panic!("a usable host must still dispatch: {response:?}");
            };
            assert_eq!(class, StopContinuationClass::Queue);
            assert!(
                reason.contains("Dispatch any pending worker work"),
                "{reason}"
            );
        }
    }

    #[test]
    fn stop_turn_ownership_requires_two_equal_nonempty_ids() {
        assert!(stop_may_own_bound_turn("turn-1", "turn-1"));
        assert!(!stop_may_own_bound_turn("subagent-turn", "turn-1"));

        // Legacy/incomplete identity cannot prove that the Stop event owns the
        // binding, so it must pass through without coordinator side effects.
        assert!(!stop_may_own_bound_turn("", "turn-1"));
        assert!(!stop_may_own_bound_turn("turn-1", ""));
        assert!(!stop_may_own_bound_turn("", ""));
    }

    /// The continuation feedback is a harness record inside the turn, so it
    /// must not end the search for an armed re-entry (`#stoploopalreadyarmed`).
    #[test]
    fn continuation_feedback_is_not_an_operator_prompt() {
        let reason = claude_stop_continuation_reason("/p/doc.md", "do [#x]");
        assert!(is_stop_hook_feedback(&reason));
        assert!(is_stop_hook_feedback(
            "<system-reminder>\nStop hook feedback"
        ));
        assert!(!is_stop_hook_feedback("please fix the parser"));
    }

    /// `#statuspatchdrop` (c): on 2026-10-28 the final checkpoint was answered
    /// "no change" from the agent's memory of a `patch:status` the write path
    /// had dropped. The checkpoint now quotes the document's current payload.
    #[test]
    fn final_status_sync_checkpoint_quotes_the_current_payload() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("session.md");
        fs::write(
            &doc,
            concat!(
                "<!-- agent:status sync=\"Keep the release current\" -->\n",
                "<!-- status:sync -->\nLatest release: v0.35.558\n<!-- /status:sync -->\n",
                "<!-- /agent:status -->\n",
            ),
        )
        .unwrap();

        let reason = final_status_sync_continuation(&doc, false)
            .unwrap()
            .expect("a sync directive surfaces the final checkpoint");
        assert!(reason.contains(FINAL_STATUS_SYNC_MARKER), "{reason}");
        assert!(reason.contains("> Latest release: v0.35.558"), "{reason}");
        assert!(
            reason.contains("not against what you remember writing"),
            "{reason}"
        );
        // The recursion bit still passes the following Stop through.
        assert_eq!(final_status_sync_continuation(&doc, true).unwrap(), None);
    }

    #[test]
    fn final_place_checkpoint_continues_once_for_an_unanswered_prompt_only() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("session.md");
        fs::write(
            &doc,
            concat!(
                "<!-- agent:place id=\"step-1\" -->\n",
                "Rewrite the paragraph.\n",
                "<!-- place:out -->\n",
                "<!-- /place:out -->\n",
                "<!-- /agent:place -->\n",
            ),
        )
        .unwrap();
        let reason = final_place_continuation(&doc, false)
            .unwrap()
            .expect("an unanswered place continues");
        assert!(reason.contains("inline place checkpoint"), "{reason}");
        assert!(reason.contains("step-1"), "{reason}");
        assert!(reason.contains("place set"), "{reason}");
        assert_eq!(final_place_continuation(&doc, true).unwrap(), None);

        let answered = dir.path().join("answered.md");
        let filled = concat!(
            "<!-- agent:place id=\"step-1\" -->\n",
            "Rewrite the paragraph.\n",
            "<!-- place:out -->\n",
            "1. Read.\n",
            "<!-- /place:out -->\n",
            "<!-- /agent:place -->\n",
        );
        fs::write(&answered, filled).unwrap();
        agent_doc_snapshot_io::record_place_answer(
            &answered,
            "step-1",
            &agent_doc_document::place::PlaceAnswer {
                prompt_hash: agent_doc_document::place::prompt_hash("Rewrite the paragraph."),
                output: "1. Read.".into(),
            },
        )
        .unwrap();
        assert_eq!(final_place_continuation(&answered, false).unwrap(), None);

        let empty = dir.path().join("empty.md");
        fs::write(
            &empty,
            concat!(
                "<!-- agent:place id=\"step-1\" mode=\"sync\" -->\n",
                "<!-- place:out -->\n",
                "<!-- /place:out -->\n",
                "<!-- /agent:place -->\n",
            ),
        )
        .unwrap();
        assert_eq!(
            final_place_continuation(&empty, false).unwrap(),
            None,
            "an empty sync shell must not continue every stop"
        );
    }

    /// `#statussyncrevert`: on 2026-10-28 12:27Z an IntelliJ Ctrl+Z reverted the
    /// agent's synced v0.35.559 payload to v0.35.558 as operator text. The final
    /// checkpoint compares the document against the recorded synced value and
    /// demands a re-sync instead of accepting the revert.
    #[test]
    fn final_status_sync_checkpoint_demands_a_resync_over_an_editor_revert() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("session.md");
        let synced = concat!(
            "<!-- agent:status sync=\"Keep the release current\" -->\n",
            "<!-- status:sync -->\nLatest release: v0.35.559\n<!-- /status:sync -->\n",
            "<!-- /agent:status -->\n",
        );
        // A document still holding its synced value is not asked to re-sync.
        let current = dir.path().join("current.md");
        fs::write(&current, synced).unwrap();
        agent_doc_snapshot_io::record_status_sync_synced_payload(&current, synced).unwrap();
        let reason = final_status_sync_continuation(&current, false)
            .unwrap()
            .unwrap();
        assert!(!reason.contains("does not stick"), "{reason}");

        // The synced value landed, then the editor undo put the older text back.
        fs::write(&doc, synced.replace("v0.35.559", "v0.35.558")).unwrap();
        agent_doc_snapshot_io::record_status_sync_synced_payload(&doc, synced).unwrap();
        let reason = final_status_sync_continuation(&doc, false)
            .unwrap()
            .unwrap();
        assert!(reason.contains("> Latest release: v0.35.558"), "{reason}");
        assert!(reason.contains("does not stick"), "{reason}");
        assert!(
            reason.contains("Latest synced value:\n> Latest release: v0.35.559"),
            "{reason}"
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("status_sync_operator_revert_detected")
                && ops.contains("source=stop_hook"),
            "{ops}"
        );
    }

    #[test]
    fn refused_admission_does_not_leak_another_panes_cycle_into_later_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let doc = write_auto_queue_doc(&dir, &["fix queue retrieval"]);
        init_git_repo(dir.path(), &doc);
        let input = agent_doc_codex_hook_io::UserPromptSubmitInput {
            session_id: "codex-session".into(),
            turn_id: "refused-turn".into(),
            cwd: dir.path().display().to_string(),
            prompt: format!("agent-doc {}", doc.display()),
        };
        agent_doc_codex_hook_io::apply_user_prompt_submit(&input).unwrap();
        agent_doc_codex_hook_io::record_preflight_admission(&input, false).unwrap();

        // A later ordinary prompt must not replace the refusal with an active
        // document binding. That used to make Stop attempt the live owner's
        // commit and prescribe the same impossible command back to this pane.
        let newer = agent_doc_codex_hook_io::UserPromptSubmitInput {
            turn_id: "new-turn".into(),
            prompt: "Fix the admission defect".into(),
            ..input.clone()
        };
        agent_doc_codex_hook_io::apply_user_prompt_submit(&newer).unwrap();
        let (_, refused) = load_bound_session_for_stop(dir.path(), "codex-session")
            .unwrap()
            .unwrap();
        assert_eq!(refused.last_turn_id, "refused-turn");
        assert_eq!(refused.preflight_admitted, Some(false));

        let before = fs::read_to_string(&doc).unwrap();
        let foreign = apply_stop(&StopInput {
            session_id: newer.session_id.clone(),
            turn_id: newer.turn_id.clone(),
            cwd: newer.cwd.clone(),
            last_assistant_message: "Preflight refused; pending content is retained.".into(),
            stop_hook_active: false,
        })
        .unwrap();
        assert!(matches!(foreign, StopResponse::AllowExit));
        assert_eq!(fs::read_to_string(&doc).unwrap(), before);
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        assert_eq!(
            load_bound_session_for_stop(dir.path(), "codex-session")
                .unwrap()
                .unwrap()
                .1,
            refused,
            "a later/foreign Stop must preserve the exact refused-turn binding"
        );

        let exact = apply_stop(&StopInput {
            session_id: input.session_id.clone(),
            turn_id: input.turn_id.clone(),
            cwd: input.cwd.clone(),
            last_assistant_message: "Preflight refused; pending content is retained.".into(),
            stop_hook_active: false,
        })
        .unwrap();
        assert!(matches!(exact, StopResponse::AllowExit));
        assert!(
            load_bound_session_for_stop(dir.path(), "codex-session")
                .unwrap()
                .is_none(),
            "Stop must retire a binding that never acquired the document"
        );
    }
    use std::fs;
    use std::process::Command as ProcessCommand;

    #[test]
    fn stop_hook_budget_override_is_positive_and_bounded_by_default() {
        assert!(
            STOP_HOOK_STATE_DB_BUSY_TIMEOUT < std::time::Duration::from_secs(STOP_HOOK_BUDGET_SECS),
            "exact-thread binding lookup must leave time for document inspection and a fail-closed response"
        );
        assert_eq!(
            resolve_stop_hook_budget(None),
            std::time::Duration::from_secs(STOP_HOOK_BUDGET_SECS)
        );
        assert_eq!(
            resolve_stop_hook_budget(Some("3")),
            std::time::Duration::from_secs(3)
        );
        assert_eq!(
            resolve_stop_hook_budget(Some("0")),
            std::time::Duration::from_secs(STOP_HOOK_BUDGET_SECS)
        );
    }

    #[test]
    fn stop_hook_deadline_defaults_to_the_wall_clock_budget_and_opts_into_worker_completion() {
        assert_eq!(
            resolve_stop_hook_deadline(None, None),
            Some(std::time::Duration::from_secs(STOP_HOOK_BUDGET_SECS))
        );
        assert_eq!(
            resolve_stop_hook_deadline(Some("anything-else"), Some("3")),
            Some(std::time::Duration::from_secs(3))
        );
        assert_eq!(
            resolve_stop_hook_deadline(Some(STOP_HOOK_DEADLINE_WORKER_COMPLETION), Some("3")),
            None
        );
    }

    /// `#stophookdeadlineflake`: with no wall-clock deadline the hook returns
    /// the worker's real response however long the worker takes. The worker
    /// is gated on a channel event from another thread, and no timer exists
    /// anywhere in the path, so the outcome cannot depend on scheduling.
    #[test]
    fn stop_hook_worker_completion_deadline_waits_for_the_actual_response() {
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let releaser = std::thread::spawn(move || {
            release.send(()).unwrap();
        });
        let run = run_stop_hook_task_within_budget(None, move || {
            gate.recv().unwrap();
            Ok(StopResponse::AllowExit)
        })
        .unwrap();
        releaser.join().unwrap();
        assert!(!run.timed_out);
        assert!(matches!(run.response, StopResponse::AllowExit));
    }

    #[test]
    fn stop_hook_budget_returns_a_fail_closed_response_before_outer_timeout() {
        let run =
            run_stop_hook_task_within_budget(Some(std::time::Duration::from_millis(1)), || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                Ok(StopResponse::AllowExit)
            })
            .unwrap();

        assert!(run.timed_out);
        assert!(matches!(run.response, StopResponse::RefuseExit { .. }));
    }

    #[test]
    fn stop_hook_timeout_flushes_response_and_terminates_the_process() {
        const CHILD_ENV: &str = "AGENT_DOC_CODEX_STOP_HOOK_TIMEOUT_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            handle_stop().unwrap();
            panic!("timed-out hook must terminate the process after flushing its response");
        }

        let mut child = ProcessCommand::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::stop_hook_timeout_flushes_response_and_terminates_the_process",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .env(STOP_HOOK_BUDGET_ENV, "1")
            // `#remainingwallclock`: the worker effectively never finishes
            // (10 minutes), so a hook that waited for it can only hang; the
            // ceiling below turns that into a failure. A hook that terminates
            // after flushing returns in about its 1s budget at any load.
            .env(STOP_HOOK_TEST_DELAY_MS_ENV, "600000")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                br#"{"session_id":"session","turn_id":"turn","cwd":"/tmp","last_assistant_message":"","stop_hook_active":false}"#,
            )
            .unwrap();

        const HANG_CEILING: std::time::Duration = std::time::Duration::from_secs(60);
        let child_pid = child.id();
        let (output_tx, output_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _ = output_tx.send(child.wait_with_output());
        });
        let output = match output_rx.recv_timeout(HANG_CEILING) {
            Ok(output) => output.unwrap(),
            Err(_) => {
                let _ = ProcessCommand::new("kill")
                    .args(["-KILL", &child_pid.to_string()])
                    .status();
                let _ = waiter.join();
                panic!("timed-out hook waited for the detached worker past {HANG_CEILING:?}");
            }
        };
        waiter.join().unwrap();
        assert!(output.status.success(), "child failed: {output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("\"continue\":false"), "{stdout}");
        assert!(
            stdout.contains("exceeded its 1s internal budget"),
            "{stdout}"
        );
        // `#codexstopbudgetblind`: the EMITTED message must carry the phase
        // report, not just the ledger in isolation. Without this assertion the
        // report can be dropped from the message with the suite still green --
        // verified by mutation.
        assert!(
            stdout.contains("Phases:"),
            "a timed-out hook must report where its budget went: {stdout}"
        );
    }

    /// `#codexstopbudgetblind`: a timed-out hook must say where the budget went.
    ///
    /// The old message named only the budget, so an operator (and the agent
    /// reading the stop reason) learned that 45s elapsed and nothing else. A
    /// search of every log on the dogfood machine returned zero `codex_stop.`
    /// perf lines despite live overruns, because the only phase timer sat
    /// downstream of the work that is actually slow.
    #[test]
    fn a_timed_out_stop_hook_reports_the_phase_it_is_stuck_in() {
        let ledger = StopPhaseLedger::default();
        let worker = ledger.clone();
        // Two phases complete, the third is still running when the budget expires.
        worker.enter("load_bound_session");
        worker.enter("session_check_inspect");
        worker.enter("auto_queue_continuation");

        let rendered = ledger.render();
        assert!(
            rendered.contains("load_bound_session="),
            "a completed phase must carry its duration: {rendered}"
        );
        assert!(
            rendered.contains("session_check_inspect="),
            "every completed phase must be listed: {rendered}"
        );
        assert!(
            rendered.contains("auto_queue_continuation=RUNNING_"),
            "the phase still running is the one that matters — it must be \
             distinguishable from a completed one: {rendered}"
        );
        assert!(
            !rendered.contains("none recorded"),
            "a populated ledger must not render as empty: {rendered}"
        );
    }

    /// An unrecorded ledger still renders, rather than producing a message with
    /// a dangling `Phases:` and nothing after it.
    #[test]
    fn an_empty_phase_ledger_renders_explicitly() {
        assert_eq!(StopPhaseLedger::default().render(), "none recorded");
    }

    /// `#codexstopbudgetblind`: the hook asks for the same document from several
    /// places per invocation. On a live editor each resolution is a controller
    /// round-trip plus a full CRDT materialization — the dogfood ops log shows
    /// four for one 51KB document, all returning the identical `text_hash`.
    #[test]
    fn the_stop_hook_materializes_a_document_once_per_invocation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = tmp.path().join("session.md");
        std::fs::write(&doc, "---\nagent_doc_format: template\n---\n\nbody\n").unwrap();

        invalidate_stop_document_cache();
        let first = current_document_content(&doc, "test_first").unwrap();

        // Change the file underneath. A memoized read must still answer with the
        // content this invocation already resolved, which is what proves the
        // second call did not go back to the resolver.
        std::fs::write(&doc, "---\nagent_doc_format: template\n---\n\nCHANGED\n").unwrap();
        let second = current_document_content(&doc, "test_second").unwrap();
        assert_eq!(
            first, second,
            "the second read must be served from the invocation memo"
        );
        assert!(
            !second.contains("CHANGED"),
            "a memoized read must not re-resolve: {second}"
        );

        // A write inside the invocation drops the memo, so the next read is fresh.
        invalidate_stop_document_cache();
        let third = current_document_content(&doc, "test_third").unwrap();
        assert!(
            third.contains("CHANGED"),
            "invalidation must force a re-materialization: {third}"
        );
        invalidate_stop_document_cache();
    }

    /// Stale-memo receipt: a terminal-receipt read must observe the document
    /// the repair just wrote, not the pre-repair memo. Reading it through the
    /// memo compared pre-repair text against the post-commit hash, so the strict
    /// replay receipt never matched and the hook re-ran a full closeout.
    #[test]
    fn terminal_receipt_reads_bypass_the_pre_repair_memo() {
        let tmp = tempfile::TempDir::new().unwrap();
        let doc = tmp.path().join("session.md");
        std::fs::write(&doc, "---\nagent_doc_format: template\n---\n\nbefore\n").unwrap();

        invalidate_stop_document_cache();
        let before = current_document_content(&doc, "test_before_repair").unwrap();
        assert!(before.contains("before"));

        // Stand-in for the repair's write + commit.
        std::fs::write(&doc, "---\nagent_doc_format: template\n---\n\nrepaired\n").unwrap();
        let receipt = fresh_document_content(&doc, "test_terminal_receipt").unwrap();
        assert!(
            receipt.contains("repaired"),
            "the terminal receipt must see the repaired document: {receipt}"
        );
        // The fresh read re-seeds the memo with the post-write content.
        let after = current_document_content(&doc, "test_after_receipt").unwrap();
        assert_eq!(after, receipt);
        invalidate_stop_document_cache();
    }

    /// Both replay paths must drop the memo after repair and read the strict
    /// replay receipt fresh.
    #[test]
    fn replay_paths_read_the_terminal_receipt_after_invalidating_the_memo() {
        let source = include_str!("lib.rs");
        for (function, receipt_source) in [
            (
                "fn try_recover_repeated_queue_head_response(",
                "codex_stop_queue_replay_terminal_receipt",
            ),
            (
                "fn attempt_stop_closeout(",
                "codex_stop_replay_terminal_receipt",
            ),
        ] {
            let body = source.split(function).nth(1).unwrap();
            let body = &body[..body.find("\nfn ").unwrap()];
            let repair = body
                .find("run_with_queue_completion_ids(")
                .expect("path runs repair");
            let invalidate = body[repair..]
                .find("invalidate_stop_document_cache();")
                .map(|offset| repair + offset)
                .expect("repair must drop the pre-repair memo");
            let receipt = body
                .find(&format!(
                    "fresh_document_content(file, \"{receipt_source}\")"
                ))
                .expect("terminal receipt must be read fresh");
            assert!(
                invalidate < receipt,
                "{function} invalidates before the receipt"
            );
        }
    }

    const PENDING_QUEUE: &str = "---\nqueue: go\n---\n\n<!-- agent:run id=main subagents go -->\n- Work group\n  - 📥 publish a preview\n<!-- /agent:run -->\n";
    const READY: agent_doc_controller::status::SupervisorDrainReadiness =
        agent_doc_controller::status::SupervisorDrainReadiness::Ready { supervisor_pid: 73 };

    #[test]
    fn pending_queue_handoff_requires_exact_committed_work_and_receiver() {
        let dir = setup_project();
        let file = dir.path().join("task.md");
        std::fs::write(&file, PENDING_QUEUE).unwrap();
        init_git_repo(dir.path(), &file);
        let assessment =
            agent_doc_queue_io::transient_closeout::assess(&file, PENDING_QUEUE).unwrap();
        assert_eq!(assessment.debts.len(), 1);
        let unexpected = |_: &Path, _: &str, _: &str, _: usize| {
            panic!("no handoff may be recorded without a receiver and completed predecessor")
        };

        assert!(
            !pending_queue_handoff::hand_off_pending_queue_at_stop_with(
                &file,
                PENDING_QUEUE,
                &assessment,
                |_| READY,
                unexpected,
            )
            .unwrap()
        );
        complete_run(&file);
        let current = agent_doc_cycle_state_io::load_with_closeout_projection(&file)
            .unwrap()
            .unwrap();
        assert!(
            !pending_queue_handoff::hand_off_pending_queue_at_stop_with(
                &file,
                PENDING_QUEUE,
                &assessment,
                |_| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor,
                unexpected,
            )
            .unwrap()
        );
        assert!(
            !pending_queue_handoff::hand_off_pending_queue_at_stop_with(
                &file,
                PENDING_QUEUE,
                &assessment,
                |_| READY,
                |_, _, _, _| false,
            )
            .unwrap()
        );
        assert!(
            pending_queue_handoff::hand_off_pending_queue_at_stop_with(
                &file,
                PENDING_QUEUE,
                &assessment,
                |_| READY,
                |document, cycle, head, _| {
                    assert_eq!(document, &file);
                    assert_eq!(cycle, current.cycle_id);
                    assert_eq!(head, "publish a preview");
                    true
                },
            )
            .unwrap()
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), PENDING_QUEUE);

        let gated = PENDING_QUEUE.replace(
            "📥 publish a preview",
            "📥 [operator-verify] publish a preview",
        );
        let assessment = agent_doc_queue_io::transient_closeout::assess(&file, &gated).unwrap();
        assert!(
            !pending_queue_handoff::hand_off_pending_queue_at_stop_with(
                &file,
                &gated,
                &assessment,
                |_| READY,
                unexpected,
            )
            .unwrap()
        );
    }

    #[test]
    fn pending_queue_handoff_codex_stop_keeps_the_original_capture() {
        let dir = setup_project();
        let file = dir.path().join("task.md");
        fs::write(&file, PENDING_QUEUE).unwrap();
        init_git_repo(dir.path(), &file);
        track_doc(&dir, &file, "test-turn");
        let cycle_id = complete_run(&file);
        let original = agent_doc_cycle_state_io::load_with_closeout_projection(&file)
            .unwrap()
            .unwrap();
        for attempt in 0..10 {
            invalidate_stop_document_cache();
            let response = apply_stop(&StopInput {
                session_id: "codex-session".to_string(),
                cwd: dir.path().display().to_string(),
                stop_hook_active: attempt > 0,
                last_assistant_message: "This summary must not replace the capture.".to_string(),
                turn_id: "test-turn".to_string(),
            })
            .unwrap();
            let StopResponse::ContinueTurn { class, reason } = response else {
                panic!("pending work must be continued without a ready receiver: {response:?}");
            };
            assert_eq!(class, StopContinuationClass::Queue);
            assert!(reason.contains("📥 publish a preview"), "{reason}");
            assert!(!reason.contains("agent-doc repair"), "{reason}");
        }
        let current = agent_doc_cycle_state_io::load_with_closeout_projection(&file)
            .unwrap()
            .unwrap();
        assert_eq!(current.cycle_id, cycle_id);
        assert_eq!(current.capture_id, original.capture_id);
        assert_eq!(current.response_sha256, original.response_sha256);
        assert_eq!(fs::read_to_string(&file).unwrap(), PENDING_QUEUE);
    }

    fn setup_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/snapshots")).unwrap();
        fs::create_dir_all(dir.path().join(".agent-doc/locks")).unwrap();
        // Hermetic Codex transcript lookup: an opted-in Stop hook scans
        // `<home>/.codex/sessions`, and the operator's real one (GBs, thousands
        // of rollouts) made these tests take minutes and time out under load.
        // Thread-scoped (libtest runs each test on its own thread), so no
        // process-wide `HOME` mutation races parallel tests.
        std::mem::forget(
            agent_doc_codex_hook_io::override_codex_home_for_current_thread(
                &dir.path().join("codex-home"),
            ),
        );
        // `#stopreopenflake`: hermetic active Codex session. The session id is
        // read from process-global `CODEX_THREAD_ID`; a parallel test binding
        // it (or a run launched from a Codex pane) made an unrelated Stop see an
        // active session and reclassify post-commit drift. Pin "no session" on
        // this thread; tests that need one bind it with
        // `codex_session_bound_to_this_thread`, never `std::env::set_var`.
        std::mem::forget(
            agent_doc_codex_hook_io::override_codex_session_id_for_current_thread(None),
        );
        dir
    }

    /// Bind the active Codex session (`codex-session`, the id `track_doc`
    /// records) for the current test thread only (`#stopreopenflake`).
    fn codex_session_bound_to_this_thread() -> agent_doc_codex_hook_io::CodexSessionIdOverrideGuard
    {
        agent_doc_codex_hook_io::override_codex_session_id_for_current_thread(Some("codex-session"))
    }

    fn write_codex_mcp_config(root: &Path) {
        fs::create_dir_all(root.join(".codex")).unwrap();
        fs::write(
            root.join(".codex/config.toml"),
            format!(
                "[mcp_servers.agent-doc]\ncommand = \"agent-doc\"\ndefault_tools_approval_mode = \"approve\"\nargs = [\"mcp\", \"serve\"]\n# project root: {}\n",
                root.display()
            ),
        )
        .unwrap();
    }

    fn init_git_repo(root: &Path, tracked: &Path) {
        let relative = tracked.strip_prefix(root).unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["init"])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test User"])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["add", relative.to_str().unwrap()])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .status()
            .unwrap();
    }

    fn git(dir: &Path, args: &[&str]) {
        let output = ProcessCommand::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test User",
                "-c",
                "init.defaultBranch=main",
                "-c",
                "protocol.file.allow=always",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn write_doc(dir: &tempfile::TempDir) -> PathBuf {
        let doc = dir.path().join("task.md");
        let content = "---\nsession: sid\n---\n\n## User\n\nHello\n";
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    fn write_template_doc(dir: &tempfile::TempDir) -> PathBuf {
        let doc = dir.path().join("task.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Hello\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    fn write_status_sync_doc(dir: &tempfile::TempDir) -> PathBuf {
        let doc = dir.path().join("status-sync.md");
        let content = concat!(
            "---\nagent_doc_session: sid\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status sync=\"Keep the published release current\" -->\n",
            "<!-- status:sync -->\nPublished: v1\n<!-- /status:sync -->\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: done — gpt-5\n\nCompleted.\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    fn write_auto_queue_doc(dir: &tempfile::TempDir, prompts: &[&str]) -> PathBuf {
        let doc = dir.path().join("task.md");
        let queue = prompts
            .iter()
            .map(|prompt| format!("- {prompt}\n"))
            .collect::<String>();
        let content = format!(
            "---\n\
session: sid\n\
agent_doc_format: template\n\
queue_active: true\n\
---\n\n\
## Exchange\n\n\
<!-- agent:exchange patch=append -->\n\
### Re: prior — gpt-5\n\n\
Done.\n\
<!-- /agent:exchange -->\n\n\
## Queue\n\n\
<!-- agent:queue auto go -->\n\
{queue}\
<!-- /agent:queue -->\n"
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    /// A queue whose head is live session work that the Stop hook's in-session
    /// continuation does not drive: `queue: start` is supervisor-scoped. With no
    /// control at all the queue would default to `go` and the continuation
    /// block would answer first (`#queuegodefaultdrain`).
    fn write_manual_queue_doc(dir: &tempfile::TempDir, prompts: &[&str]) -> PathBuf {
        let doc = dir.path().join("task.md");
        let queue = prompts
            .iter()
            .map(|prompt| format!("- {prompt}\n"))
            .collect::<String>();
        let content = format!(
            "---\n\
session: sid\n\
agent_doc_format: template\n\
queue: start\n\
---\n\n\
## Exchange\n\n\
<!-- agent:exchange patch=append -->\n\
### Re: prior — gpt-5\n\n\
Done.\n\
<!-- /agent:exchange -->\n\n\
## Queue\n\n\
<!-- agent:queue -->\n\
{queue}\
<!-- /agent:queue -->\n\
<!-- no-free-text-queue-head-guard -->\n"
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    fn write_nested_template_doc(dir: &tempfile::TempDir) -> PathBuf {
        let nested = dir.path().join("nested");
        fs::create_dir_all(nested.join(".agent-doc")).unwrap();
        let doc = nested.join("task.md");
        let content = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Hello\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    fn track_doc(dir: &tempfile::TempDir, doc: &Path, turn_id: &str) {
        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: turn_id.to_string(),
            cwd: dir.path().display().to_string(),
            prompt: format!("agent-doc {}", doc.display()),
        })
        .unwrap();
    }

    #[test]
    fn stop_auto_closes_open_cycle_from_last_assistant_message() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "### Re: Hello — gpt-5\n\nFinal assistant response."
                .to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);

        assert!(
            agent_doc_capture_io::load_active(&doc).unwrap().is_none(),
            "pending capture should be cleared after recovery"
        );
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("Final assistant response."));
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(message) => {
                assert!(message.contains("committed"));
            }
            other => panic!("expected committed session-check status, got {other:?}"),
        }
        let log = ProcessCommand::new("git")
            .current_dir(dir.path())
            .args(["log", "--oneline", "-1"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&log.stdout).contains("agent-doc(task):"),
            "expected auto-close commit, got: {}",
            String::from_utf8_lossy(&log.stdout)
        );
        let root = project_root_for(dir.path()).unwrap();
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert!(state.last_turn_id.is_empty());
        assert!(state.last_prompt.is_empty());
    }

    /// `#codexsubagentstop`: a subagent can share the coordinator's Codex
    /// session id while running under a different turn id. Its Stop event is
    /// ambient to the coordinator binding and must not capture its response,
    /// close the cycle, clear the binding, or inherit the coordinator's block.
    #[test]
    fn foreign_turn_stop_preserves_binding_for_the_exact_coordinator_turn() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        track_doc(&dir, &doc, "coordinator-turn");

        let root = project_root_for(dir.path()).unwrap();
        let state_before = load_state(&root, "codex-session").unwrap().unwrap();
        let incomplete = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: String::new(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "An unidentified Stop must stay outside the session doc."
                .to_string(),
            stop_hook_active: false,
        })
        .unwrap();
        assert_eq!(incomplete, StopResponse::AllowExit);
        assert_eq!(fs::read_to_string(&doc).unwrap(), original);
        assert_eq!(
            load_state(&root, "codex-session").unwrap().unwrap(),
            state_before,
            "an incomplete Stop identity must not consume the coordinator binding"
        );

        let foreign = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "subagent-turn".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message:
                "### Re: Hello — gpt-5\n\nThis subagent response must stay outside the session doc."
                    .to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(foreign, StopResponse::AllowExit);
        assert_eq!(fs::read_to_string(&doc).unwrap(), original);
        assert_eq!(
            load_state(&root, "codex-session").unwrap().unwrap(),
            state_before,
            "foreign Stop must not consume or rewrite the coordinator binding"
        );
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());

        let coordinator = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "coordinator-turn".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message:
                "### Re: Hello — gpt-5\n\nThe coordinator response owns this cycle.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        let content = fs::read_to_string(&doc).unwrap();
        let capture = agent_doc_capture_io::load_active(&doc).unwrap();
        assert!(
            content.contains("The coordinator response owns this cycle.")
                || capture.as_ref().is_some_and(|active| {
                    active
                        .response_body
                        .contains("The coordinator response owns this cycle.")
                }),
            "the exact coordinator Stop must enter normal closeout or durable capture: {coordinator:?}"
        );
        assert!(!content.contains("This subagent response"));
        assert!(
            capture
                .as_ref()
                .is_none_or(|active| { !active.response_body.contains("This subagent response") })
        );
    }

    /// `#stoprecapturesupersede`: the 2026-09-28 `src/haiven-dev/tasks/api.md`
    /// shape. The cycle's real response is captured and visible; Codex then
    /// stops with a heading-less chat restatement. That restatement must not
    /// become the cycle's capture, or its replay replaces the visible answer.
    /// (Through `apply_stop` the captured-finalize resume normally closes the
    /// cycle first; the recapture only ran when that resume was blocked by a
    /// retained write, so the predicate is exercised directly.)
    #[test]
    fn a_visible_cycle_capture_blocks_recapturing_a_restatement() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        let real = "### Re: Hello — gpt-5\n\nThe real response, already written.\n";
        let restatement = "Nothing else to do; the answer is above.";

        // Nothing captured yet: recapture is allowed.
        assert_eq!(
            materialized_cycle_capture_supersedes(&doc, restatement).unwrap(),
            None
        );

        let capture = agent_doc_capture_io::capture_response(&doc, real).unwrap();
        // Captured but not yet visible: the Stop hook may still capture.
        assert_eq!(
            materialized_cycle_capture_supersedes(&doc, restatement).unwrap(),
            None
        );

        fs::write(
            &doc,
            original.replace("❯ Hello\n", &format!("❯ Hello\n\n{real}")),
        )
        .unwrap();
        invalidate_stop_document_cache();
        assert_eq!(
            materialized_cycle_capture_supersedes(&doc, restatement).unwrap(),
            Some(capture.capture_id.clone()),
            "a visible cycle response must not be superseded by the closing chat message"
        );
        // The message IS the visible response: nothing to protect.
        assert_eq!(
            materialized_cycle_capture_supersedes(&doc, real).unwrap(),
            None
        );

        agent_doc_cycle_state_io::retire_projected_captured_response(
            &doc,
            &capture.cycle_id,
            &capture.capture_id,
            "test",
        )
        .unwrap();
        assert_eq!(
            materialized_cycle_capture_supersedes(&doc, restatement).unwrap(),
            None
        );
    }

    /// `#retainedevidencerepair`: a response capture that reached the durable
    /// ledger without its selected free-text quote must be replaceable by the
    /// authoritative owner's corrected response. Another incomplete closing
    /// restatement must not churn the capture hash and wake duplicate replays.
    #[test]
    fn owner_quote_repair_replaces_retained_capture_and_fences_stale_resume() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let original = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Hello\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue -->\n",
            "- 🚧 I cannot login.\n",
            "<!-- /agent:queue -->\n",
        );
        fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(original), Some(original)).unwrap();
        agent_doc_cycle_state_io::record_selected_free_text_queue_heads(
            &doc,
            &["I cannot login.".to_string()],
        )
        .unwrap();

        let incomplete = "### Re: Hello — gpt-5\n\nI fixed the login flow.\n";
        agent_doc_repair_io::pending::save_pending(&doc, incomplete).unwrap();
        let old_key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .unwrap();

        assert_eq!(
            materialized_cycle_capture_supersedes(
                &doc,
                "### Re: Hello — gpt-5\n\nThe login flow is fixed.\n",
            )
            .unwrap(),
            Some(old_key.capture_id.clone()),
            "another response missing the selected queue quote must not churn the retained capture",
        );

        // Model the live incident: disk still has the pre-write projection,
        // while the editor owns a newer cut. The predicate and replacement
        // baseline must both use that authoritative cut without forcing disk.
        let authoritative = original.replace(
            "<!-- /agent:queue -->\n",
            "<!-- /agent:queue -->\n\nOperator draft stays authoritative.\n",
        );
        invalidate_stop_document_cache();
        STOP_DOCUMENT_CACHE.with(|cache| {
            cache
                .borrow_mut()
                .insert(doc.clone(), authoritative.clone());
        });
        let corrected = concat!(
            "### Re: Hello — gpt-5\n\n",
            "> **Queue prompt:** I cannot login.\n\n",
            "I fixed the login flow.\n",
        );
        assert_eq!(
            materialized_cycle_capture_supersedes(&doc, corrected).unwrap(),
            None,
            "the owner's exact queue quote must authorize same-cycle repair",
        );
        agent_doc_repair_io::pending::save_pending_with_current_content(
            &doc,
            corrected,
            &authoritative,
        )
        .unwrap();

        let repaired = agent_doc_capture_io::load_active(&doc).unwrap().unwrap();
        let repaired_key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(repaired.capture_id, old_key.capture_id);
        assert_eq!(repaired.cycle_id, old_key.cycle_id);
        assert_ne!(repaired.response_sha256, old_key.response_sha256);
        assert!(
            repaired
                .response_body
                .contains("> **Queue prompt:** I cannot login.")
        );
        assert_eq!(
            repaired.baseline_content.as_deref(),
            Some(authoritative.as_str())
        );
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            original,
            "capture repair must preserve editor/disk authority until normal replay",
        );
        assert_eq!(
            agent_doc_repair_command_io::resume_captured_finalize(&doc, &old_key),
            agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Superseded,
            "the old response hash must fence a stale replay worker",
        );
        assert_eq!(
            repaired_key.capture_id, old_key.capture_id,
            "repair replaces the response under the exact same capture operation",
        );
        assert_ne!(repaired_key.response_sha256, old_key.response_sha256);
        invalidate_stop_document_cache();
    }

    /// Prompt-preset heads use the same retained-repair contract, but their
    /// mandatory evidence is the resolved expansion rather than only a literal
    /// head echo (`#presetretainedevidencerepair`).
    #[test]
    fn owner_preset_expansion_repair_replaces_retained_capture() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let head = "#gh-fix https://github.com/btakita/agent-doc/issues/104";
        let original = format!(
            concat!(
                "---\nsession: sid\nagent_doc_format: template\n",
                "prompt_presets:\n  '#gh-fix': fix then closerelease\n---\n\n",
                "## Exchange\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "❯ Why is this taking so long?\n",
                "<!-- /agent:exchange -->\n\n",
                "## Queue\n\n",
                "<!-- agent:queue -->\n",
                "- 🚧 {}\n",
                "<!-- /agent:queue -->\n",
            ),
            head,
        );
        fs::write(&doc, &original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        agent_doc_cycle_state_io::record_selected_free_text_queue_heads(&doc, &[head.to_string()])
            .unwrap();

        let incomplete = "### Re: timing — gpt-5\n\nThe work is still running.\n";
        agent_doc_repair_io::pending::save_pending(&doc, incomplete).unwrap();
        let old_key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            materialized_cycle_capture_supersedes(
                &doc,
                "### Re: timing — gpt-5\n\nThe release is almost ready.\n",
            )
            .unwrap(),
            Some(old_key.capture_id.clone()),
            "another answer missing the resolved preset expansion must not churn the capture",
        );

        let corrected = format!(
            concat!(
                "### Re: GH #104 — gpt-5\n\n",
                "> **Queue prompt:** {}\n\n",
                "fix then closerelease\n\n",
                "GH #104 is fixed, fully tested, installed, and ready to close and release.\n",
            ),
            head,
        );
        assert_eq!(
            materialized_cycle_capture_supersedes(&doc, &corrected).unwrap(),
            None,
            "resolved preset evidence from the owner must authorize same-cycle repair",
        );
        agent_doc_repair_io::pending::save_pending(&doc, &corrected).unwrap();

        let repaired = agent_doc_capture_io::load_active(&doc).unwrap().unwrap();
        let repaired_key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(repaired.capture_id, old_key.capture_id);
        assert_eq!(repaired.cycle_id, old_key.cycle_id);
        assert_ne!(repaired.response_sha256, old_key.response_sha256);
        assert!(repaired.response_body.contains(head));
        assert!(repaired.response_body.contains("fix then closerelease"));
        assert_eq!(fs::read_to_string(&doc).unwrap(), original);
        assert_eq!(
            agent_doc_repair_command_io::resume_captured_finalize(&doc, &old_key),
            agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Superseded,
        );
        assert_eq!(repaired_key.capture_id, old_key.capture_id);
        assert_ne!(repaired_key.response_sha256, old_key.response_sha256);
    }

    #[test]
    fn both_stop_capture_sites_consult_the_existing_capture_first() {
        let source = include_str!("lib.rs");
        // `#stopretainedfailclosed`: a repair error after capture must become a still-open
        // closeout, never a `?` that reaches the "failed closed" catch-all.
        let closeout = source.split("fn attempt_stop_closeout(").nth(1).unwrap();
        let closeout = &closeout[..closeout.find("\nfn ").unwrap()];
        let repair = closeout
            .split("run_with_queue_completion_ids(")
            .nth(1)
            .expect("closeout runs repair");
        let call_end = repair.find("\n    )").expect("repair call closes");
        assert!(
            !repair[call_end..].starts_with("\n    )?"),
            "attempt_stop_closeout must not propagate a repair error with `?`"
        );
        assert!(closeout.contains("closeout_repair_retained_note(&err, ownership, file)"));
        assert!(closeout.contains("repair_failure_is_binary_owned_deferral("));
        assert!(closeout.contains("StopCloseAttempt::RepairDeferredToDurableOwner"));

        for anchor in ["fn attempt_stop_closeout(", "fn capture_assistant_text("] {
            let body = source.split(anchor).nth(1).unwrap();
            let body = &body[..body.find("\nfn ").unwrap()];
            let guard = body
                .find("materialized_cycle_capture_supersedes(")
                .unwrap_or(usize::MAX);
            let save = body.find("pending::save_pending(").unwrap();
            assert!(
                guard < save,
                "{anchor} must check the existing capture before save_pending"
            );
        }
    }

    /// `#stopbackgroundhandoff`: once Stop has captured the response and the
    /// retained-write predicate proves a serving supervisor, no editor save,
    /// repair replay, queue reconciliation, or commit belongs on the hook's
    /// synchronous path.
    #[test]
    fn stop_hands_a_durable_capture_to_the_supervisor_before_repair() {
        let source = include_str!("lib.rs");
        let closeout = source.split("fn attempt_stop_closeout(").nth(1).unwrap();
        let closeout = &closeout[..closeout.find("\nfn ").unwrap()];
        let capture = closeout
            .find("pending::save_pending(file, response.as_ref())")
            .expect("Stop durably captures the response");
        let handoff = closeout
            .find("stop_phase(\"closeout_background_handoff\")")
            .expect("Stop checks for a background owner");
        let background_return = closeout
            .find("StopCloseAttempt::CapturedByBackgroundOwner")
            .expect("a proven supervisor ends synchronous closeout work");
        let queue_classification = closeout
            .find("stop_phase(\"closeout_active_queue_prompt\")")
            .expect("the unowned fallback retains queue-aware repair");
        let foreground_repair = closeout
            .find("stop_phase(\"closeout_foreground_repair\")")
            .expect("unowned captures retain the fail-closed repair fallback");

        assert!(capture < handoff);
        assert!(handoff < background_return);
        assert!(background_return < queue_classification);
        assert!(queue_classification < foreground_repair);
    }

    #[test]
    fn background_handoff_requires_a_retained_capture_and_serving_resume_owner() {
        use agent_doc_turn::write_ownership::RetainedWriteOwnership;

        assert!(retained_capture_has_background_owner(
            RetainedWriteOwnership::new(true, true),
        ));
        assert!(!retained_capture_has_background_owner(
            RetainedWriteOwnership::new(true, false),
        ));
        assert!(!retained_capture_has_background_owner(
            RetainedWriteOwnership::new(false, false).with_retained_projection(true),
        ));
        assert!(!retained_capture_has_background_owner(
            RetainedWriteOwnership::new(true, true).with_capture_resume_unowned(true),
        ));
    }

    /// haiven-dev cycle-1790914570041 (2026-10-02): the post-commit closeout
    /// committed before the retained capture was projected, the commit refused
    /// with the missing-captured-response guard, and the hook surfaced a hard
    /// block for a state the keyed retry committed on its own 15s later.
    #[test]
    fn missing_captured_response_refusal_with_durable_owner_is_a_deferral() {
        use agent_doc_turn::write_ownership::{RetainedWriteOwnership, RetainedWriteVerdict};
        let refusal = format!(
            "captured response body is not present in the staged snapshot for /p/sdk.md even though the snapshot already matches HEAD; refusing already-committed closeout ({}). The retained capture or projection is already durable.",
            agent_doc_git_io::capture_materialization_guard::MISSING_CAPTURED_RESPONSE_REFUSAL_TOKEN,
        );
        let owned = RetainedWriteOwnership::new_with_phase(true, true, false);
        assert_eq!(owned.verdict(), RetainedWriteVerdict::Deferred);
        assert_eq!(
            closeout_failure_disposition(&refusal, owned.verdict()),
            CloseoutFailureDisposition::DeferToDurableOwner,
        );

        // Fail closed whenever nothing durable owns the intent.
        for verdict in [
            RetainedWriteVerdict::Stranded,
            RetainedWriteVerdict::CaptureResumeUnowned,
            RetainedWriteVerdict::AwaitingTerminalCommit,
            RetainedWriteVerdict::UnansweredEditPending,
            RetainedWriteVerdict::DeliveryRejected,
            RetainedWriteVerdict::EditorHoldsUnmergedVisibleText,
        ] {
            assert_eq!(
                closeout_failure_disposition(&refusal, verdict),
                CloseoutFailureDisposition::FailClosed,
                "{verdict:?} must stay fail-closed",
            );
        }
        // Any other commit failure stays fail-closed even with a durable owner.
        assert_eq!(
            closeout_failure_disposition(
                "git commit failed: index.lock exists",
                RetainedWriteVerdict::Deferred,
            ),
            CloseoutFailureDisposition::FailClosed,
        );
    }

    /// `#stopnextedit`: tasks/software/tsift.md, 2026-10-21. Codex Stop had
    /// already committed the response while the operator edited a later queue
    /// line. The final commit correctly returned the typed
    /// `UnansweredEditPending` refusal, but Stop erased that type and wrapped
    /// the refusal as "could not finish closeout", contradicting its own END
    /// THIS TURN remedy and producing another hook-blocked model turn.
    #[test]
    fn unanswered_typed_component_refusal_is_next_cycle_stop_state() {
        let dir = setup_project();
        let doc = write_manual_queue_doc(&dir, &["current work", "release + publish: include P"]);
        init_git_repo(dir.path(), &doc);

        let committed = fs::read_to_string(&doc).unwrap();
        let edited = committed.replace(
            "release + publish: include P",
            "release + publish: include Issue #29",
        );
        fs::write(&doc, edited).unwrap();

        let err = agent_doc_commit_io::commit(&doc)
            .expect_err("a newer queue edit must stay uncommitted for the next cycle");
        assert!(
            unanswered_edit_pending_commit_refusal(&err),
            "Stop must preserve the commit layer's typed next-cycle verdict: {err:#}"
        );
        let rendered = format!("{err:#}");
        assert!(rendered.contains("END THIS TURN"), "{rendered}");
        assert!(rendered.contains("UNANSWERED DOCUMENT EDIT"), "{rendered}");

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed document");
        assert!(head.contains("release + publish: include P"), "{head}");
        assert!(!head.contains("Issue #29"), "{head}");
        assert!(
            fs::read_to_string(&doc).unwrap().contains("Issue #29"),
            "the operator edit must remain live for the next cycle"
        );
    }

    #[test]
    fn stop_closeout_classifies_commit_failure_before_reporting_still_open() {
        let source = include_str!("lib.rs");
        let closeout = source.split("fn attempt_stop_closeout(").nth(1).unwrap();
        let closeout = &closeout[..closeout.find("\nfn ").unwrap()];
        let commit = closeout
            .split("complete_required_closeout(file, false)")
            .nth(1)
            .expect("closeout crosses the commit boundary");
        let next_cycle = commit
            .find("unanswered_edit_pending_commit_refusal(&err)")
            .expect("typed unanswered edits must be preserved for the next cycle");
        let deferral = commit
            .find("closeout_failure_disposition(")
            .expect("commit failure must consult the durable-owner deferral");
        let still_open = commit
            .find("StopCloseAttempt::StillOpen")
            .expect("unowned failures stay still-open");
        assert!(next_cycle < deferral);
        assert!(deferral < still_open);
        assert!(commit.contains("StopCloseAttempt::UnansweredEditPending"));
        assert!(commit.contains("StopCloseAttempt::DeferredToDurableOwner"));
        assert!(commit.contains("CloseoutFailureDisposition::AwaitDurableOwner"));
        assert!(commit.contains("StopCloseAttempt::RepairDeferredToDurableOwner"));
    }

    #[test]
    fn retained_repair_refusal_with_durable_owner_is_a_distinct_deferral() {
        use agent_doc_turn::write_ownership::{
            AWAIT_EDITOR_REPLICA_NO_DISK_WRITE_TOKEN, RetainedWriteOwnership, RetainedWriteVerdict,
        };
        let retry_key = "1790972821780862047-1-b19f206141461c9678dcc6f01db3826c43654fdd137ef7b7fcb00ecaa416e667";
        let refusal = format!(
            "serialized_atomic_write: retained editor-owned write while its native save receipt converges (intent_id={retry_key}) [{AWAIT_EDITOR_REPLICA_NO_DISK_WRITE_TOKEN}]"
        );
        let owned = RetainedWriteOwnership::new_with_phase(true, true, false)
            .with_retained_projection(true);
        assert_eq!(owned.verdict(), RetainedWriteVerdict::Deferred);
        assert!(repair_failure_is_binary_owned_deferral(
            &refusal,
            owned.verdict(),
        ));

        assert!(!repair_failure_is_binary_owned_deferral(
            "pre-write validation rejected missing queue prompt evidence",
            RetainedWriteVerdict::Deferred,
        ));
        assert!(!repair_failure_is_binary_owned_deferral(
            &refusal,
            RetainedWriteVerdict::CaptureResumeUnowned,
        ));

        let err = anyhow::anyhow!(refusal);
        let note = closeout_repair_retained_note(&err, owned, Path::new("/p/fpe.md"));
        let first = durable_owner_repair_deferral_response(Path::new("/p/fpe.md"), &note, false);
        assert!(matches!(first, StopResponse::ContinueTurn { .. }));
        let recursive = durable_owner_repair_deferral_response(Path::new("/p/fpe.md"), &note, true);
        assert!(matches!(recursive, StopResponse::RefuseExit { .. }));
        let rendered = serde_json::to_string(&recursive).unwrap();
        assert!(
            rendered.contains(retry_key),
            "stable retry key preserved: {rendered}"
        );
        assert!(rendered.contains("Do not reopen or recapture the cycle"));
        assert!(rendered.contains("Wait for the existing controller state edge"));
        assert!(rendered.contains("this exact retained intent"));
        assert!(rendered.contains("different cycle"));
        assert!(
            !rendered.contains("Run `agent-doc session-check /p/fpe.md`"),
            "an unkeyed current-cycle check can race queue advancement: {rendered}"
        );
        assert!(rendered.contains("needs_operator"));
        assert!(!rendered.contains("run `agent-doc repair"));
    }

    #[test]
    fn captured_finalize_owner_race_is_a_durable_deferral_not_an_unfinished_cycle() {
        use agent_doc_turn::write_ownership::{RetainedWriteOwnership, RetainedWriteVerdict};

        let refusal = format!(
            "closeout operation is already in progress for cycle cycle-1 by captured-finalize-1 pid=7 role=captured_finalize_resume until=123456 [{}123456]",
            agent_doc_write_runtime_io::CLOSEOUT_OWNER_RETRY_AT_MARKER,
        );
        let owned = RetainedWriteOwnership::new_with_phase(true, true, false);
        assert_eq!(owned.verdict(), RetainedWriteVerdict::Deferred);
        assert!(repair_failure_is_binary_owned_deferral(
            &refusal,
            owned.verdict(),
        ));
        assert_eq!(
            closeout_failure_disposition(&refusal, owned.verdict()),
            CloseoutFailureDisposition::AwaitDurableOwner,
            "the same owned lease must wait whether repair or final closeout observes it",
        );

        let note = closeout_repair_retained_note(
            &anyhow::anyhow!(refusal),
            owned,
            Path::new("/p/sample.md"),
        );
        let response =
            durable_owner_repair_deferral_response(Path::new("/p/sample.md"), &note, false);
        let rendered = serde_json::to_string(&response).unwrap();
        assert!(rendered.contains("durable keyed retry"));
        assert!(rendered.contains("Wait for the existing controller state edge"));
        assert!(!rendered.contains("unfinished document cycle"));
        assert!(!rendered.contains("run `agent-doc repair"));

        assert!(
            !repair_failure_is_binary_owned_deferral(
                &format!(
                    "closeout operation is already in progress [{}123456]",
                    agent_doc_write_runtime_io::CLOSEOUT_OWNER_RETRY_AT_MARKER,
                ),
                RetainedWriteVerdict::CaptureResumeUnowned,
            ),
            "a lease marker without retained capture ownership must remain fail-closed",
        );
        assert_eq!(
            closeout_failure_disposition(
                &format!(
                    "closeout operation is already in progress [{}123456]",
                    agent_doc_write_runtime_io::CLOSEOUT_OWNER_RETRY_AT_MARKER,
                ),
                RetainedWriteVerdict::CaptureResumeUnowned,
            ),
            CloseoutFailureDisposition::FailClosed,
            "the final closeout phase must also fail closed without retained ownership",
        );
    }

    #[test]
    fn durable_owner_progress_waits_for_terminal_before_surfacing_a_blocker() {
        use agent_doc_closeout_runtime_io::CloseoutCycleWaitOutcome;

        let decision = await_durable_owner_progress_with(
            Path::new("/p/sample.md"),
            "cycle-1",
            |file, cycle_id| {
                assert_eq!(file, Path::new("/p/sample.md"));
                assert_eq!(cycle_id, "cycle-1");
                Ok(CloseoutCycleWaitOutcome::Terminal)
            },
        )
        .unwrap();
        assert_eq!(decision, DurableOwnerProgressDecision::Reinspect);
        assert_eq!(
            durable_owner_progress_decision(CloseoutCycleWaitOutcome::Terminal),
            DurableOwnerProgressDecision::Reinspect,
        );
        assert_eq!(
            durable_owner_progress_decision(CloseoutCycleWaitOutcome::Superseded),
            DurableOwnerProgressDecision::Reinspect,
        );
        assert_eq!(
            durable_owner_progress_decision(CloseoutCycleWaitOutcome::OwnerReleased),
            DurableOwnerProgressDecision::ResumeThenReinspect,
        );
        assert_eq!(
            durable_owner_progress_decision(CloseoutCycleWaitOutcome::TimedOut),
            DurableOwnerProgressDecision::StillPending,
        );
        assert!(
            !matches!(
                durable_owner_progress_decision(CloseoutCycleWaitOutcome::Terminal),
                DurableOwnerProgressDecision::StillPending
            ),
            "a terminal controller edge must be re-inspected instead of rendered as Blocked by hook",
        );
    }

    /// Regression for `agent-doc-bugs.md` cycle `cycle-1792271879541`:
    /// owner release woke the Stop hook, the exact resume reached a pre-write
    /// `needs_operator` verdict, and the boolean resume boundary discarded that
    /// verdict and rendered the superseded owner-contention note instead.
    #[test]
    fn durable_owner_resume_surfaces_needs_operator_instead_of_stale_wait() {
        let file = Path::new("/p/agent-doc-bugs.md");
        let reason = "[finalize] pre-write gate: active prompt requested backlog capture but no backlog mutations were recorded this cycle";

        let response =
            captured_finalize_needs_operator_response(file, reason, "codex-session", false);
        let rendered = serde_json::to_string(&response).unwrap();
        assert!(rendered.contains("reached `needs_operator`"), "{rendered}");
        assert!(rendered.contains(reason), "{rendered}");
        assert!(
            rendered.contains("not an in-progress owner wait"),
            "{rendered}"
        );
        assert!(!rendered.contains("Wait for the existing controller state edge"));
        assert!(!rendered.contains("durable keyed retry"));

        assert_eq!(
            captured_finalize_needs_operator_response(file, reason, "codex-session", true),
            StopResponse::AllowExit,
            "the recursive Stop must let the exact operator-blocker report through",
        );
    }

    /// `#needsoperatorheldheads` (haiven-dev `tasks/fpe.md`, 2026-12-19,
    /// cycle-1797712206588): the captured response's finalize reached
    /// `needs_operator` ("captured response baseline no longer matches current
    /// document"), and the Stop let the Codex turn end with only the blocker
    /// report. The cycle stayed uncommitted for 75 minutes; the supervisor
    /// drains only across a committed boundary, so the pending heads and then
    /// the operator's `📥 Implement HAVN-2078 in a stacked PR` had no owner.
    /// The Stop must name the held rows for dispatch, and a recursive Stop
    /// ends the turn only once that set stops changing.
    #[test]
    fn needs_operator_stop_names_pending_heads_it_would_strand() {
        let dir = setup_project();
        let file = dir.path().join("task.md");
        let queue = "---\nqueue: go\n---\n\n<!-- agent:run id=haiven-api-prs subagents keep -->\n- 📥 Implement HAVN-2078 in a stacked PR on https://github.com/haiven-dev/haiven-api/pull/1065.\n<!-- /agent:run -->\n";
        std::fs::write(&file, queue).unwrap();
        init_git_repo(dir.path(), &file);
        let reason = "captured response baseline no longer matches current document";

        let first =
            captured_finalize_needs_operator_response(&file, reason, "codex-session", false);
        let rendered = serde_json::to_string(&first).unwrap();
        assert!(rendered.contains("reached `needs_operator`"), "{rendered}");
        assert!(rendered.contains(reason), "{rendered}");
        assert!(
            rendered.contains("Implement HAVN-2078 in a stacked PR"),
            "the first Stop must name the pending row it would strand: {rendered}"
        );
        assert!(rendered.contains("#needsoperatorheldheads"), "{rendered}");
        assert!(rendered.contains("Dispatch each one now"), "{rendered}");

        // The coordinator did not move the row: the recursive Stop ends the
        // turn instead of looping on an operator blocker.
        invalidate_stop_document_cache();
        assert_eq!(
            captured_finalize_needs_operator_response(&file, reason, "codex-session", true),
            StopResponse::AllowExit,
        );

        // A changed held set (a new operator row) is progress the coordinator
        // can still act on, so a recursive Stop names it again.
        std::fs::write(
            &file,
            queue.replace(
                "<!-- /agent:run -->",
                "- 📥 Propose the contract.\n<!-- /agent:run -->",
            ),
        )
        .unwrap();
        invalidate_stop_document_cache();
        let changed = serde_json::to_string(&captured_finalize_needs_operator_response(
            &file,
            reason,
            "codex-session",
            true,
        ))
        .unwrap();
        assert!(changed.contains("Propose the contract"), "{changed}");
        assert!(changed.contains("these 2 pending row(s)"), "{changed}");

        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_needs_operator_pending_heads_held count=1")
                && ops.contains("action=release_unchanged_held_heads"),
            "the turn end over held rows leaves a durable receipt: {ops}"
        );
    }

    /// `#sdkretained` (haiven-dev `tasks/sdk.md`, cycle-1791805221920,
    /// 2026-10-12): the gate fired on the post-commit compact projection, then
    /// re-read the WRITE intent to name it, found none, and told the agent to
    /// wait on a placeholder id no controller edge carries. The holder is now
    /// the one the gate observed, and a wait always names it.
    #[test]
    fn retained_queue_deferral_names_the_observed_holder_never_a_placeholder() {
        use agent_doc_document_realtime_io::RetainedSessionCloseoutHolder;
        let file = Path::new("/p/sdk.md");
        let compact = RetainedSessionCloseoutHolder::CompactProjection {
            continuation_id: "compact-projection-24db9b85-721b0afe".into(),
        };
        for stop_hook_active in [false, true] {
            let rendered = serde_json::to_string(&retained_write_queue_deferral_response(
                file,
                &compact,
                stop_hook_active,
            ))
            .unwrap();
            assert!(
                rendered.contains("continuation_id=compact-projection-24db9b85-721b0afe"),
                "{rendered}"
            );
            assert!(rendered.contains("compact projection"), "{rendered}");
            assert!(
                rendered.contains("compact_projection_completed"),
                "{rendered}"
            );
            assert!(!rendered.contains("intent_id="), "{rendered}");
        }
        let write = RetainedSessionCloseoutHolder::WriteIntent {
            intent_id: "1791805765963133062-1-24db".into(),
        };
        let rendered =
            serde_json::to_string(&retained_write_queue_deferral_response(file, &write, false))
                .unwrap();
        assert!(
            rendered.contains("intent_id=1791805765963133062-1-24db"),
            "{rendered}"
        );

        // The placeholder id is gone from the hook entirely.
        let placeholder = concat!("unobserved", "-retained-intent");
        assert!(!include_str!("lib.rs").contains(placeholder));
    }

    /// `#sdkretained`: an observed write intent the ownership predicate proves
    /// cannot converge (the endpoint answered NO, or the editor is not serving
    /// its replica) gets that verdict's terminating recovery, not a wait.
    #[test]
    fn retained_queue_gate_names_recovery_when_the_holder_cannot_converge() {
        use agent_doc_turn::write_ownership::RetainedWriteVerdict;
        let file = Path::new("/p/sdk.md");
        let rejected = serde_json::to_string(&retained_write_queue_recovery_response(
            file,
            "intent-1",
            RetainedWriteVerdict::DeliveryRejected,
            false,
        ))
        .unwrap();
        assert!(rejected.contains("intent_id=intent-1"), "{rejected}");
        assert!(rejected.contains("verdict=delivery_rejected"), "{rejected}");
        assert!(
            rejected.contains("REJECTED the delivery receipt"),
            "{rejected}"
        );
        assert!(!rejected.contains("wait for the existing controller state edge"));

        let unserved = serde_json::to_string(&retained_write_queue_recovery_response(
            file,
            "intent-2",
            RetainedWriteVerdict::ReplicaUnserved,
            false,
        ))
        .unwrap();
        assert!(unserved.contains("admin reload-lib"), "{unserved}");

        let stranded = serde_json::to_string(&retained_write_queue_recovery_response(
            file,
            "intent-3",
            RetainedWriteVerdict::Stranded,
            false,
        ))
        .unwrap();
        assert!(stranded.contains("UNREGISTERED"), "{stranded}");

        // `#splicesessionack`: an editor that refuses the save after every
        // replica rebuild names the operator reconcile, not a wait.
        let unmerged = serde_json::to_string(&retained_write_queue_recovery_response(
            file,
            "intent-4",
            RetainedWriteVerdict::EditorHoldsUnmergedVisibleText,
            false,
        ))
        .unwrap();
        assert!(
            unmerged.contains("verdict=editor_holds_unmerged_visible_text"),
            "{unmerged}"
        );
        assert!(
            unmerged.contains("operator_action=reconcile_editor_buffer_with_retained_write"),
            "{unmerged}"
        );
        assert_eq!(
            retained_write_queue_recovery_response(
                file,
                "intent-4",
                RetainedWriteVerdict::EditorHoldsUnmergedVisibleText,
                true,
            ),
            StopResponse::AllowExit,
            "after the model has reported the stable operator recovery, a recursive Stop must not become an endless Hook-stopped refusal",
        );

        // The gate consults the shared predicate before rendering a wait.
        let source = include_str!("lib.rs");
        let continuation = source
            .split("fn auto_queue_continuation_response(")
            .nth(1)
            .unwrap();
        let continuation = &continuation[..continuation.find("\nfn ").unwrap()];
        let predicate = continuation
            .find("retained_queue_gate(")
            .expect("the gate derives from write_ownership");
        let wait = continuation
            .find("retained_write_queue_deferral_response(")
            .unwrap();
        assert!(predicate < wait);
        assert!(continuation.contains("retained_write_ownership(file)"));
    }

    /// fpe.md (2026-10-02): the response cycle committed while its exact
    /// editor-native save remained retained, and recursive Stop selected the
    /// next auto-queue prompt. The retained write must gate before queue-head
    /// observation or session-state advancement.
    #[test]
    fn retained_editor_delivery_pauses_auto_queue_before_prompt_selection() {
        let source = include_str!("lib.rs");
        let continuation = source
            .split("fn auto_queue_continuation_response(")
            .nth(1)
            .unwrap();
        let continuation = &continuation[..continuation.find("\nfn ").unwrap()];
        let retained_gate = continuation
            .find("retained_session_closeout_holder(")
            .expect("auto queue must inspect retained editor delivery");
        let prompt_selection = continuation
            .find("active_auto_queue_prompt(file)")
            .expect("auto queue selects a prompt");
        let state_advance = continuation
            .find("save_state_across_roots(")
            .expect("auto queue records its selected head");
        assert!(retained_gate < prompt_selection);
        assert!(retained_gate < state_advance);
        assert!(continuation.contains("queue_advanced=false capture_created=false"));
        assert!(continuation.contains("codex_stop_retained_predecessor_queue_child_quarantined"));
        assert!(continuation.contains("repaired_state.last_auto_queue_head = None"));

        let prompts =
            ["I want to demo chatting and triggering the FPE then it showing up in the dashboard."];
        assert!(should_quarantine_retained_queue_child(
            agent_doc_turn::CyclePhase::PreflightStarted,
            false,
            false,
            "cycle-1790973209870",
            Some("cycle-1790972278134"),
            Some(prompts[0]),
            prompts.iter().copied(),
        ));
        for unsafe_shape in [
            should_quarantine_retained_queue_child(
                agent_doc_turn::CyclePhase::ResponseCaptured,
                true,
                true,
                "child",
                Some("parent"),
                Some(prompts[0]),
                prompts.iter().copied(),
            ),
            should_quarantine_retained_queue_child(
                agent_doc_turn::CyclePhase::PreflightStarted,
                false,
                false,
                "same-cycle",
                Some("same-cycle"),
                Some(prompts[0]),
                prompts.iter().copied(),
            ),
            should_quarantine_retained_queue_child(
                agent_doc_turn::CyclePhase::PreflightStarted,
                false,
                false,
                "child",
                Some("parent"),
                Some("a different queue head"),
                prompts.iter().copied(),
            ),
        ] {
            assert!(
                !unsafe_shape,
                "only the proven empty auto-queue child is disposable"
            );
        }

        let retry_key = "1790972821780862047-1-b19f206141461c9678dcc6f01db3826c43654fdd137ef7b7fcb00ecaa416e667";
        for stop_hook_active in [false, true] {
            let response = retained_write_queue_deferral_response(
                Path::new("/p/fpe.md"),
                &agent_doc_document_realtime_io::RetainedSessionCloseoutHolder::WriteIntent {
                    intent_id: retry_key.to_string(),
                },
                stop_hook_active,
            );
            assert_eq!(
                matches!(&response, StopResponse::RefuseExit { .. }),
                stop_hook_active,
            );
            let rendered = serde_json::to_string(&response).unwrap();
            assert!(rendered.contains(retry_key));
            assert!(rendered.contains("did not select a new prompt or create another capture"));
            assert!(rendered.contains("same owner pane continues only after"));
            assert!(rendered.contains("needs_operator"));
        }
    }

    /// `#stopcurrentqueuehead`: a native editor save can lag the authoritative
    /// CRDT projection after closeout has reaped the completed head. The Stop
    /// hook must continue from that authoritative projection instead of
    /// re-serving the stale on-disk head.
    #[test]
    fn auto_queue_prompt_uses_editor_authoritative_content_over_stale_disk() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let document_with_head = |head: &str| {
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n\
                 ## Exchange\n\n<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n\n\
                 ## Queue\n\n<!-- agent:queue go -->\n- {head}\n<!-- /agent:queue -->\n"
            )
        };
        let stale_disk = document_with_head("🚧 do [#backlogqueueitems]");
        let authoritative = document_with_head("do [#rsprereq]");
        fs::write(&doc, stale_disk).unwrap();

        assert_eq!(
            active_auto_queue_prompt_for_content(&doc, &authoritative)
                .unwrap()
                .as_deref(),
            Some("do [#rsprereq]")
        );
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            document_with_head("🚧 do [#backlogqueueitems]"),
            "Stop-hook observation must not force the editor-owned cut to disk"
        );
        let source = include_str!("lib.rs");
        let resolver = source
            .split("fn active_auto_queue_prompt(file: &Path)")
            .nth(1)
            .unwrap();
        let resolver = &resolver[..resolver.find("\nfn ").unwrap()];
        assert!(resolver.contains("resolve_document_content_uncached("));
        assert!(resolver.contains("active_auto_queue_prompt_for_content(file, &content)"));
    }

    /// Queue dispatch/integration debt wakes the background supervisor and does
    /// not extend the synchronous Stop persistence boundary.
    #[test]
    fn stop_does_not_block_terminal_closeout_on_coordinator_debt() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let content = r#"---
session: sid
agent_doc_format: template
queue: go
---

## Exchange

<!-- agent:exchange patch=append -->
<!-- /agent:exchange -->

## Active <!-- agent:run id="active" subagents go -->
- do [#a]
<!-- /agent:run -->

## Other <!-- agent:run id="other" subagents -->
- do [#b]
<!-- /agent:run -->

## Inactive <!-- agent:run id="inactive" subagents -->
- do [#c]
<!-- /agent:run -->
"#;
        fs::write(&doc, content).unwrap();
        let sibling = dir.path().join("sibling.md");
        fs::write(
            &sibling,
            concat!(
                "---\nagent_doc_session: sibling\nagent_doc_format: template\n---\n\n",
                "<!-- agent:run id=related -->\n",
                "- do [#d]\n",
                "<!-- /agent:run -->\n",
            ),
        )
        .unwrap();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "#a", "subagent:a", 600).unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "#a",
            "subagent:a",
            "worker-a",
            600,
            claim.generation,
        )
        .unwrap();

        let response = terminal_queue_background_handoff_response(&doc).unwrap();

        assert_eq!(response, None);

        let production = include_str!("lib.rs")
            .split("fn terminal_queue_background_handoff_response(")
            .nth(1)
            .and_then(|tail| tail.split("\nfn ").next())
            .expect("terminal queue handoff function source");
        assert!(production.contains("terminal_queue_drain_handoff()"));
        assert!(!production.contains("coordinator_drain_decision_for_content("));
        assert!(!production.contains("active_auto_queue_prompt("));

        let source = include_str!("lib.rs");
        let synchronous_callers = source
            .split("fn queue_closeout_response(")
            .next()
            .expect("synchronous Stop call sites");
        assert!(!synchronous_callers.contains("auto_queue_continuation_response("));
        let migration_seam = source
            .split("fn queue_closeout_response(")
            .nth(1)
            .and_then(|tail| tail.split("\nfn ").next())
            .expect("queue closeout migration seam");
        assert!(migration_seam.contains("#[cfg(not(test))]"));
        assert!(migration_seam.contains("terminal_queue_background_handoff_response(file)"));
    }

    /// The terminal handoff is the last document-observation boundary. Parking
    /// the Codex binding afterward is durable-state cleanup only: no CRDT
    /// resolve and no queue parser may run while the UI waits to exit.
    #[test]
    fn terminal_handoff_then_binding_settlement_performs_zero_document_reads() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do [#background]"]);
        let root = project_root_for(dir.path()).unwrap();
        let roots = tracking_roots(dir.path(), Some(&doc));
        let state = SessionState {
            identity_origin: Default::default(),
            harness: None,
            session_id: "codex-session".to_string(),
            doc_path: doc.display().to_string(),
            last_turn_id: "turn-1".to_string(),
            last_prompt: format!("agent-doc {}", doc.display()),
            last_auto_queue_head: Some("do [#background]".to_string()),
            last_context_clear_at: None,
            last_prompt_cycle: None,
            preflight_admitted: None,
            preflight_refusal_reason: None,
            preflight_no_changes: None,
            updated_at: 20,
        };
        save_state(&root, &state).unwrap();

        reset_stop_read_instrumentation();
        assert_eq!(
            terminal_queue_background_handoff_response(&doc).unwrap(),
            None
        );
        let after_handoff = stop_read_instrumentation();
        settle_session_binding_after_handoff(&roots, &root, &state).unwrap();
        assert_eq!(stop_read_instrumentation(), after_handoff);
        assert_eq!(
            after_handoff,
            (0, 0),
            "handoff itself must also be read-free"
        );

        let parked = load_state(&root, "codex-session")
            .unwrap()
            .expect("binding remains parked for ordinary follow-up chat");
        assert!(parked.last_turn_id.is_empty());
        assert!(parked.last_prompt.is_empty());
        assert!(parked.last_auto_queue_head.is_none());

        let settlement = include_str!("lib.rs")
            .split("fn settle_session_binding_after_handoff(")
            .nth(1)
            .and_then(|tail| tail.split("\nfn ").next())
            .expect("binding settlement source");
        assert!(!settlement.contains("current_document_content"));
        assert!(!settlement.contains("resolve_document_content_uncached"));
        assert!(!settlement.contains("active_auto_queue_prompt"));
        assert!(!settlement.contains("agent_doc_element::element::parse"));

        let clean_stop = include_str!("lib.rs")
            .split("fn apply_bound_stop(")
            .nth(1)
            .and_then(|tail| tail.split("SessionCheckStatus::SteeringPending").next())
            .expect("clean Stop branch source");
        let handoff = clean_stop
            .rfind("queue_closeout_response(")
            .expect("release terminal queue handoff");
        let exchange = clean_stop
            .find("active_session_prompt_requires_writeback(")
            .expect("exchange writeback check");
        let status_sync = clean_stop
            .find("final_owner_continuations(")
            .expect("status sync check");
        let settlement_at = clean_stop
            .find("settle_session_binding(")
            .expect("state-only settlement");
        assert!(exchange < handoff);
        assert!(status_sync < handoff);
        assert!(handoff < settlement_at);
    }

    #[test]
    fn retained_predecessor_quarantines_already_created_empty_queue_child_metadata_only() {
        let dir = setup_project();
        let prompt =
            "I want to demo chatting and triggering the FPE then it showing up in the dashboard.";
        let doc = write_auto_queue_doc(&dir, &[prompt]);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();

        let parent =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original))
                .unwrap();
        agent_doc_repair_io::pending::save_pending(
            &doc,
            "### Re: prior retained response — gpt-5\n\nCompleted once.\n",
        )
        .unwrap();
        let retained_target = original.replace("Done.\n", "Done.\n\nCompleted once.\n");
        let intent_id = agent_doc_document_realtime_io::retain_deferred_document_write_target(
            &doc,
            &original,
            &retained_target,
            "serialized_atomic_write",
            agent_doc_document_realtime_io::DocumentWriteDeferredReason::EditorProjectionPending,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(&original),
            Some(&original),
        )
        .unwrap();

        let child =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original))
                .unwrap();
        assert_ne!(child.cycle_id, parent.cycle_id);
        agent_doc_cycle_state_io::record_selected_free_text_queue_heads(
            &doc,
            &[prompt.to_string()],
        )
        .unwrap();

        let root = project_root_for(dir.path()).unwrap();
        let state = SessionState {
            identity_origin: Default::default(),
            harness: None,
            session_id: "codex-session".to_string(),
            doc_path: doc.display().to_string(),
            last_turn_id: "turn-child".to_string(),
            last_prompt: format!("agent-doc {}", doc.display()),
            last_auto_queue_head: Some(prompt.to_string()),
            last_context_clear_at: None,
            last_prompt_cycle: None,
            preflight_admitted: None,
            preflight_refusal_reason: None,
            preflight_no_changes: None,
            updated_at: 20,
        };
        save_state(&root, &state).unwrap();
        let roots = tracking_roots(dir.path(), Some(&doc));
        let response = auto_queue_continuation_response(
            &doc,
            &roots,
            &root,
            &state,
            &StopInput {
                session_id: "codex-session".to_string(),
                turn_id: "turn-child".to_string(),
                cwd: dir.path().display().to_string(),
                last_assistant_message: "prior closeout status".to_string(),
                stop_hook_active: true,
            },
        )
        .unwrap()
        .expect("retained predecessor blocks queue continuation");
        let rendered = serde_json::to_string(&response).unwrap();
        assert!(rendered.contains(&intent_id), "{rendered}");
        assert!(rendered.contains("did not select a new prompt or create another capture"));

        let quarantined = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(quarantined.cycle_id, child.cycle_id);
        assert_eq!(quarantined.phase, agent_doc_turn::CyclePhase::Abandoned);
        assert_eq!(
            quarantined.last_event,
            "codex_stop_retained_predecessor_queue_child_quarantined",
        );
        let pending = agent_doc_document_realtime_io::pending_document_write(&doc)
            .expect("quarantine preserves the predecessor retained write");
        assert_eq!(pending.intent_id, intent_id);
        assert_eq!(
            pending.continuation.as_ref().map(|it| it.cycle_id.as_str()),
            Some(parent.cycle_id.as_str()),
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), original);
        assert_eq!(
            load_state(&root, "codex-session")
                .unwrap()
                .unwrap()
                .last_auto_queue_head,
            None,
        );
    }

    #[test]
    fn closeout_repair_failure_note_carries_error_and_derived_remedy() {
        // `#stopretainedfailclosed`
        let err = anyhow::anyhow!("editor projection pending").context(
            "serialized_atomic_write: retained editor-owned write for /p/fpe.md before retrying \
             live model reconciliation (intent_id=abc)",
        );
        let owned = agent_doc_turn::write_ownership::RetainedWriteOwnership {
            cycle_open: true,
            retained_capture: true,
            write_applied: false,
            retained_projection: true,
            unanswered_edit: false,
            capture_resume_unowned: false,
            delivery_rejected: false,
            editor_route_unowned: false,
            replica_unserved: false,
            editor_holds_unmerged_visible_text: false,
            editor_attach_awaits_operator: false,
        };
        let note = closeout_repair_retained_note(&err, owned, Path::new("/p/fpe.md"));
        assert!(note.contains("intent_id=abc"), "{note}");
        assert!(
            note.contains("editor projection pending"),
            "full chain kept: {note}"
        );
        assert!(
            note.contains(&agent_doc_turn::write_ownership::retained_write_remedy(
                owned,
                "/p/fpe.md"
            )),
            "{note}"
        );
        assert!(!note.contains('\n'), "one line: {note}");
    }

    #[test]
    fn closeout_repair_failure_note_does_not_repeat_an_embedded_remedy() {
        let owned = agent_doc_turn::write_ownership::RetainedWriteOwnership {
            cycle_open: true,
            retained_capture: true,
            write_applied: false,
            retained_projection: true,
            unanswered_edit: false,
            capture_resume_unowned: false,
            delivery_rejected: false,
            editor_route_unowned: false,
            replica_unserved: false,
            editor_holds_unmerged_visible_text: false,
            editor_attach_awaits_operator: false,
        };
        let remedy = agent_doc_turn::write_ownership::retained_write_remedy(owned, "/p/fpe.md");
        let err = anyhow::anyhow!("editor projection pending. {remedy}");

        let note = closeout_repair_retained_note(&err, owned, Path::new("/p/fpe.md"));

        assert_eq!(note.matches(&remedy).count(), 1, "{note}");
    }

    #[test]
    fn ordinary_same_thread_followup_after_clean_closeout_auto_closes_fresh_cycle() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "turn-1");

        let first_stop = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Initial closeout.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();
        assert_eq!(first_stop, StopResponse::AllowExit);
        let first_cycle = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();

        let prompt = "Why did you not acknowledge this in the agent document?";
        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-2".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: prompt.to_string(),
        })
        .unwrap();

        let followup_stop = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-2".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "I only acknowledged it in chat.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();
        assert_eq!(
            followup_stop,
            StopResponse::AllowExit,
            "same-thread follow-up should cross the binary-owned write boundary automatically"
        );
        let followup_cycle = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(followup_cycle.phase.as_str(), "committed");
        assert_ne!(followup_cycle.cycle_id, first_cycle.cycle_id);
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("I only acknowledged it in chat."),
            "follow-up response was not persisted in the agent document"
        );
        let capture = agent_doc_capture_io::load_by_id(&doc, &followup_cycle.cycle_id)
            .unwrap()
            .expect("follow-up capture under fresh cycle");
        assert_eq!(capture.cycle_id, followup_cycle.cycle_id);
    }

    #[test]
    fn stop_auto_closes_prompt_bearing_diff_when_cycle_never_started() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        let current = original.replace(
            "<!-- /agent:exchange -->",
            "❯ Why was startup missed?\n<!-- /agent:exchange -->",
        );
        fs::write(&doc, &current).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "### Re: startup miss — gpt-5\n\nRecovered through Stop.\n"
                .to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("Why was startup missed?"));
        assert!(content.contains("Recovered through Stop."));
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(message) => {
                assert!(message.contains("committed"));
            }
            other => panic!("expected committed session-check status, got {other:?}"),
        }
    }

    #[test]
    fn stop_auto_closes_direct_chat_manual_queue_response_after_recursive_guard() {
        let dir = setup_project();
        let doc = write_manual_queue_doc(
            &dir,
            &["I'm getting lint rejected for too long. Is 2300 words too long? Why"],
        );
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_abandoned(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "recursive_direct_invocation_blocked recursive direct invocation would deadlock",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "The lint failure is counting characters, not words."
                .to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(
            content.contains("counting characters"),
            "Stop must persist a replayable same-thread answer before allowing exit"
        );
        assert!(
            agent_doc_repair_io::pending::load_active_pending_response(&doc)
                .unwrap()
                .is_none(),
            "a successful binary-owned closeout must leave no pending capture"
        );
        assert!(
            agent_doc_flow_io::closeout::cycle_already_committed(&doc).is_some(),
            "allow-exit requires committed closeout proof"
        );
    }

    #[test]
    fn stop_auto_closes_consecutive_direct_chat_manual_queue_answers() {
        let dir = setup_project();
        let doc = write_manual_queue_doc(&dir, &["Remove the max character count cap"]);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_abandoned(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "recursive_direct_invocation_blocked recursive direct invocation would deadlock",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-1");

        let first = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "First direct-chat answer.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();
        assert_eq!(first, StopResponse::AllowExit);

        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-2".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: "Remove the max character count cap".to_string(),
        })
        .unwrap();

        let second = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-2".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Second direct-chat answer.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(second, StopResponse::AllowExit);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("First direct-chat answer."), "{content}");
        assert!(content.contains("Second direct-chat answer."), "{content}");
        assert!(
            agent_doc_repair_io::pending::load_active_pending_response(&doc)
                .unwrap()
                .is_none(),
            "both replayable answers must cross the binary-owned boundary"
        );
    }

    #[test]
    fn stop_blocks_when_parent_submodule_pointer_closeout_fails() {
        let parent_dir = tempfile::tempdir().unwrap();
        let sub_src_dir = tempfile::tempdir().unwrap();
        let parent = parent_dir.path().canonicalize().unwrap();
        let sub_src = sub_src_dir.path().canonicalize().unwrap();
        fs::create_dir_all(parent.join(".agent-doc")).unwrap();

        git(&sub_src, &["init"]);
        fs::write(sub_src.join("README.md"), "sub").unwrap();
        git(&sub_src, &["add", "README.md"]);
        git(&sub_src, &["commit", "-m", "init", "--no-verify"]);

        git(&parent, &["init"]);
        fs::write(parent.join("README.md"), "parent").unwrap();
        git(&parent, &["add", "README.md"]);
        git(&parent, &["commit", "-m", "init", "--no-verify"]);
        git(
            &parent,
            &[
                "submodule",
                "add",
                sub_src.to_string_lossy().as_ref(),
                "src/submodule",
            ],
        );
        git(&parent, &["commit", "-m", "add submodule", "--no-verify"]);

        let submodule_root = parent.join("src/submodule");
        fs::create_dir_all(submodule_root.join(".agent-doc/snapshots")).unwrap();
        fs::create_dir_all(submodule_root.join(".agent-doc/state/cycles")).unwrap();
        let doc = submodule_root.join("session.md");
        let original = concat!(
            "---\n",
            "agent_doc_session: sid\n",
            "agent_doc_format: template\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Are the false positives fixed now?\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        git(&submodule_root, &["add", "session.md"]);
        git(&submodule_root, &["commit", "-m", "add doc", "--no-verify"]);
        git(&parent, &["add", "src/submodule"]);
        git(
            &parent,
            &["commit", "-m", "record doc commit", "--no-verify"],
        );
        agent_doc_cycle_state_io::start_preflight(&doc, Some(original), Some(original)).unwrap();

        let parent_git_dir = ProcessCommand::new("git")
            .current_dir(&parent)
            .args(["rev-parse", "--absolute-git-dir"])
            .output()
            .unwrap();
        assert!(parent_git_dir.status.success());
        let parent_git_dir = PathBuf::from(String::from_utf8_lossy(&parent_git_dir.stdout).trim());
        fs::write(parent_git_dir.join("index.lock"), "held by test").unwrap();

        track_doc(&parent_dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: parent.display().to_string(),
            last_assistant_message: concat!(
                "<!-- patch:exchange -->\n",
                "### Re: false-positive status — gpt-5\n\n",
                "Yes, the direct-chat answer was written through the Stop hook.\n",
                "<!-- /patch:exchange -->\n",
            )
            .to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        let blocked_after_submodule_commit = match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(
                    reason.contains("could not finish the required commit boundary"),
                    "block reason should name closeout failure, got: {reason}"
                );
                let names_parent_pointer = reason
                    .contains("parent submodule pointer is not committed")
                    && reason.contains("agent-doc commit");
                let names_open_cycle = reason.contains("finalize left cycle")
                    && reason.contains("agent-doc session-check");
                let names_retained_commit = reason
                    .contains("terminal closeout effect did not close the owned cycle")
                    && reason.contains("phase=write_applied")
                    && reason.contains("agent-doc repair --resume-capture");
                assert!(
                    names_parent_pointer || names_open_cycle || names_retained_commit,
                    "block reason should name the missing parent layer, the earlier open-cycle closeout boundary, or the retained post-write recovery, got: {reason}"
                );
                // Only the parent-pointer response proves that closeout reached
                // the parent gitlink update. A retained write_applied capture
                // stopped at the earlier owned-cycle boundary, so it must not
                // trigger the stale-gitlink assertion below.
                names_parent_pointer
            }
            other => panic!("expected recoverable block response, got {other:?}"),
        };

        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("direct-chat answer was written through the Stop hook"));
        if blocked_after_submodule_commit {
            assert!(
                agent_doc_git_io::submodule::submodule_pointer_drift(&doc)
                    .unwrap()
                    .is_some(),
                "parent gitlink should remain stale while index.lock is held"
            );
        }
        let root = project_root_for(&doc).unwrap();
        assert!(
            load_state(&root, "codex-session").unwrap().is_some(),
            "hook state must remain so a retry can finish closeout"
        );
    }

    #[test]
    fn stop_auto_closes_visible_template_response_without_last_assistant_message() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let original = concat!(
            "---\nagent_doc_session: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ do [#8zjh]. spec-test-build-install-commit-push\n",
            "<!-- /agent:exchange -->\n"
        );
        fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);

        let current = concat!(
            "---\nagent_doc_session: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ do [#8zjh]. spec-test-build-install-commit-push\n",
            "### Re: #8zjh — gpt-5\n\n",
            "Recovered from visible response.\n",
            "<!-- /agent:exchange -->\n"
        );
        fs::write(&doc, current).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: String::new(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("Recovered from visible response."));
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(message) => {
                assert!(message.contains("committed"));
            }
            other => panic!("expected committed session-check status, got {other:?}"),
        }
    }

    #[test]
    fn stop_auto_closes_patch_payload_with_safe_leading_commentary() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let original = concat!(
            "---\nagent_doc_session: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ What are some #next-steps?\n",
            "<!-- /agent:exchange -->\n\n",
            "## Pending / Not Built\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n"
        );
        fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(original), Some(original)).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let payload = concat!(
            "Reviewing the current plan and repo conventions so I can turn `#next-steps` into concrete backlog items in the session document.\n",
            "I have the plan context. Next I’m checking how this repo formats backlog items so the patch matches existing session-doc conventions instead of inventing a new shape.\n\n",
            "<!-- patch:exchange -->\n",
            "### Re: #next-steps — gpt-5\n\n",
            "What changed: added prioritized follow-up items.\n\n",
            "Verification: backlog patch replayed through Stop hook closeout.\n",
            "<!-- /patch:exchange -->\n\n",
            "<!-- patch:backlog -->\n",
            "- [ ] [#bpcontract] Write the contract first.\n",
            "<!-- /patch:backlog -->\n"
        );

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: payload.to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("### Re: #next-steps — gpt-5"));
        assert!(
            content.contains("[#bpcontract] Write the contract first."),
            "structured backlog patch was lost:\n{content}"
        );
        assert!(
            !content.contains("Reviewing the current plan and repo conventions"),
            "leading commentary should be stripped from the replayed closeout"
        );
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(message) => {
                assert!(message.contains("committed"));
            }
            other => panic!("expected committed session-check status, got {other:?}"),
        }
    }

    #[test]
    fn stop_auto_closes_guard_prefixed_patch_payload() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let original = concat!(
            "---\nagent_doc_session: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "<!-- /agent:exchange -->\n"
        );
        fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(original), Some(original)).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let payload = concat!(
            "<!-- no-pending-capture -->\n",
            "<!-- patch:exchange -->\n",
            "### Re: Please reply — gpt-5\n\n",
            "Hook closeout body.\n",
            "<!-- /patch:exchange -->\n"
        );

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: payload.to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("### Re: Please reply — gpt-5"));
        assert!(content.contains("Hook closeout body."));
        assert!(
            !dir.path()
                .join(".agent-doc/codex-hooks/blocked-stop")
                .exists(),
            "guard-prefixed patch payload should not be captured as blocked"
        );
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(message) => {
                assert!(message.contains("committed"));
            }
            other => panic!("expected committed session-check status, got {other:?}"),
        }
    }

    #[test]
    fn stop_auto_closes_partial_backlog_patch_against_structured_backlog() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let original = concat!(
            "---\nagent_doc_session: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ What are some #next-steps?\n",
            "<!-- /agent:exchange -->\n\n",
            "## Pending / Not Built\n\n",
            "<!-- agent:backlog -->\n",
            "### 1. Existing\n",
            "- [ ] [#base] Keep the existing top item.\n",
            "\n",
            "### 2. Later\n",
            "- [ ] [#later] Keep the later section item.\n",
            "<!-- /agent:backlog -->\n"
        );
        fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(original), Some(original)).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let payload = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: #next-steps — gpt-5\n\n",
            "What changed: added prioritized follow-up items.\n\n",
            "Verification: backlog patch replayed through Stop hook closeout.\n",
            "<!-- /patch:exchange -->\n\n",
            "<!-- patch:backlog -->\n",
            "### 1. Existing\n",
            "- [ ] [#base] Keep the existing top item.\n",
            "- [ ] [#bpcontract] Write the contract first.\n",
            "<!-- /patch:backlog -->\n"
        );

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: payload.to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("### Re: #next-steps — gpt-5"));
        assert!(
            content.contains("[#bpcontract] Write the contract first."),
            "structured backlog patch was lost:\n{content}"
        );
        assert!(content.contains("### 2. Later"));
        let capture = agent_doc_capture_io::latest_committed(&doc)
            .unwrap()
            .expect("committed capture should exist");
        assert!(
            !capture.response_body.contains("<!-- patch:backlog -->"),
            "captured response should be stripped of backlog patches after normalization"
        );
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(message) => {
                assert!(message.contains("committed"));
            }
            other => panic!("expected committed session-check status, got {other:?}"),
        }
    }

    /// A Stop hook can commit the captured response before the agent supplies a
    /// late tracked-work outcome. `write --commit --backlog-only --done` uses
    /// best-effort commit mode, but it still crosses a commit boundary and must
    /// publish the done archive and row removal as one projection. Leaving an
    /// intermediate `[x]` row makes the command fail its own
    /// `guard_completed_pending_reap` and incorrectly requires another
    /// preflight/repair cycle.
    #[test]
    fn hook_committed_response_accepts_late_backlog_only_done_in_one_closeout() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let original = concat!(
            "---\nagent_doc_session: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Explain the outside-activity clause.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Pending / Not Built\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#late-done] Confirm the outside-activity interpretation.\n",
            "<!-- /agent:backlog -->\n"
        );
        fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(original), Some(original)).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: concat!(
                "<!-- patch:exchange -->\n",
                "### Re: outside-activity clause — gpt-5\n\n",
                "The clause reaches paid and unpaid outside activity.\n",
                "<!-- /patch:exchange -->\n"
            )
            .to_string(),
            stop_hook_active: false,
        })
        .unwrap();
        assert_eq!(response, StopResponse::AllowExit);
        agent_doc_capture_io::latest_committed(&doc)
            .unwrap()
            .expect("Stop hook should commit the captured response");

        let mut options = agent_doc_write_command_io::CommandOptions::repair_replay(
            &doc,
            false,
            false,
            false,
            &[],
        );
        options.pending_only = true;
        options.pending_done = vec!["late-done".to_string()];
        agent_doc_write_runtime_io::run_command_with_response(
            options,
            agent_doc_write_command_io::CommitMode::BestEffort,
            String::new(),
        )
        .expect("late backlog-only --done should reap and commit without repair");

        let content = fs::read_to_string(&doc).unwrap();
        assert!(
            !content.contains("- [ ] [#late-done]") && !content.contains("- [x] [#late-done]"),
            "late done must not leave an open or intermediate completed row:\n{content}"
        );
        assert!(
            content.contains("<!-- agent:done -->") && content.contains("[#late-done]"),
            "late done should archive the completed row in the same projection:\n{content}"
        );
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(message) => {
                assert!(message.contains("committed"));
            }
            other => panic!("late done should need no preflight/repair cycle, got {other:?}"),
        }
    }

    /// `#stopterminalreapfirst`: the Stop payload still holds the predecessor
    /// turn's closing text when terminal reap residue is the first guard. That
    /// text may name the next queue head while explicitly saying it is pending;
    /// it must not be captured as the head's response or consume the head.
    #[test]
    fn stop_reaps_committed_residue_before_handing_off_adjacent_queue_head() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(
            &dir,
            &[
                "do https://haiven-inc.atlassian.net/browse/HAVN-1489",
                "do https://haiven-inc.atlassian.net/browse/HAVN-1490",
            ],
        );
        let with_completed = fs::read_to_string(&doc).unwrap()
            + concat!(
                "\n## Pending / Not Built\n\n",
                "<!-- agent:backlog -->\n",
                "- [x] [#sdkjira1361] Complete predecessor SDK work.\n",
                "<!-- /agent:backlog -->\n",
            );
        fs::write(&doc, &with_completed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &with_completed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        let terminal_cycle = agent_doc_cycle_state_io::start_preflight(
            &doc,
            Some(&with_completed),
            Some(&with_completed),
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&with_completed),
            Some(&with_completed),
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-1");

        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Interrupted(message) => assert!(
                agent_doc_session_check_io::is_completed_pending_reap_interruption(&message),
                "{message}"
            ),
            other => panic!("expected terminal reap interruption, got {other:?}"),
        }

        let stale_predecessor_text = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: SDK queue progress — gpt-5\n\n",
            "HAVN-1489 and HAVN-1490 remain queued for their owning turns.\n",
            "<!-- /patch:exchange -->\n",
        );
        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: stale_predecessor_text.to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert!(
            matches!(&response, StopResponse::ContinueTurn { reason, .. }
                if reason.contains("HAVN-1489") && reason.contains("in-pane")),
            "the untouched next head must be handed to its owner: {response:?}"
        );
        let content = fs::read_to_string(&doc).unwrap();
        assert!(
            !content.contains("HAVN-1489 and HAVN-1490 remain queued"),
            "predecessor text must not be replayed:\n{content}"
        );
        assert!(
            content.contains("- do https://haiven-inc.atlassian.net/browse/HAVN-1489"),
            "the adjacent head must remain active:\n{content}"
        );
        assert!(
            !content.contains("- ~~do https://haiven-inc.atlassian.net/browse/HAVN-1489~~"),
            "the adjacent head must not be consumed:\n{content}"
        );
        assert!(
            !content.contains("- [x] [#sdkjira1361]"),
            "terminal maintenance must reap the completed row:\n{content}"
        );
        let cycle = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            cycle.cycle_id, terminal_cycle.cycle_id,
            "no response cycle may reopen"
        );
        assert_eq!(cycle.phase.as_str(), "committed");
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_terminal_reap_maintenance_settled"),
            "{ops}"
        );
        assert!(
            !ops.contains("codex_stop_post_commit_prompt_cycle_reopened"),
            "{ops}"
        );
        assert!(!ops.contains("codex_stop_capture_saved"), "{ops}");
    }

    /// `#qresiduestop` (haiven-dev sdk-demo.md, 2026-10-31): strict
    /// session-check correctly found an answered free-text row still live after
    /// its response commit, but recursive Stop treated the terminal residue as
    /// an open response cycle and refused to exit. The hook must run the same
    /// binary-owned catch-up as the next admission, commit it, and never replay
    /// the predecessor's closing assistant text.
    #[test]
    fn recursive_stop_persists_answered_free_text_residue_without_replaying_predecessor_text() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let head = "We are using project templates now. Remove all guidance for the env variables. ⟦local⟧";
        let committed = format!(
            "---\n\
agent_doc_session: sid\n\
agent_doc_format: template\n\
queue_active: true\n\
---\n\n\
## Exchange\n\n\
<!-- agent:exchange patch=append -->\n\
### Re: Boss Room project-template guidance cleanup — gpt-5\n\n\
> **Queue prompt:**\n>\n> {head}\n\n\
The environment-variable guidance was removed from the project template.\n\
<!-- /agent:exchange -->\n\n\
## Queue\n\n\
<!-- agent:queue auto go -->\n\
- {head}\n\
<!-- /agent:queue -->\n"
        );
        fs::write(&doc, &committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        let terminal_cycle =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&committed), Some(&committed))
                .unwrap();
        agent_doc_capture_io::capture_response(
            &doc,
            &format!(
                "<!-- patch:exchange -->\n### Re: Boss Room project-template guidance cleanup — gpt-5\n\n> **Queue prompt:**\n>\n> {head}\n\nThe environment-variable guidance was removed from the project template.\n<!-- /patch:exchange -->\n"
            ),
        )
        .unwrap();
        agent_doc_capture_io::mark_committed(&doc).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-1");

        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Interrupted(message) => assert!(
                agent_doc_session_check_io::is_completed_free_text_queue_residue_interruption(
                    &message
                ),
                "unexpected interruption: {message}"
            ),
            other => panic!("fixture must begin with answered queue residue, got {other:?}"),
        }

        let stale_predecessor_text = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: SDK cycle complete — gpt-5\n\n",
            "Lyra and Boss Room integrations are complete; one queue cleanup remains.\n",
            "<!-- /patch:exchange -->\n",
        );
        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: stale_predecessor_text.to_string(),
            stop_hook_active: true,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let after = fs::read_to_string(&doc).unwrap();
        let components = agent_doc_element::element::parse(&after).unwrap();
        let queue = components
            .iter()
            .find(|component| component.name == "queue")
            .expect("queue remains structurally present");
        let entries = agent_doc_queue::document_queue::parse(queue.content(&after)).unwrap();
        assert!(
            agent_doc_queue::document_queue::prompts(&entries).is_empty(),
            "the answered head must no longer be live:\n{after}"
        );
        assert!(
            !after.contains("Lyra and Boss Room integrations are complete"),
            "the predecessor Stop payload must not be replayed:\n{after}"
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            state.cycle_id, terminal_cycle.cycle_id,
            "terminal maintenance must not open a successor response cycle"
        );
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(message) => {
                assert!(message.contains("committed"), "{message}");
            }
            other => panic!("terminal residue maintenance must settle, got {other:?}"),
        }
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains(
                "codex_stop_terminal_reap_maintenance_settled capture_skipped=true kind=answered_free_text_queue_residue"
            ),
            "terminal maintenance proof must name the residue class:\n{log}"
        );
    }

    #[test]
    fn recursive_stop_hands_answered_residue_to_fresh_typed_edit_without_hook_failure() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let answered_head = "Print the response for each queue item as a child.";
        let committed = format!(
            "---\n\
agent_doc_session: sid\n\
agent_doc_format: template\n\
queue_active: true\n\
---\n\n\
## Exchange\n\n\
<!-- agent:exchange patch=append -->\n\
### Re: queue response child — gpt-5\n\n\
> **Queue prompt:**\n>\n> {answered_head}\n\n\
The completed response is already committed.\n\
<!-- /agent:exchange -->\n\n\
## Queue\n\n\
<!-- agent:queue auto go -->\n\
- {answered_head}\n\
<!-- /agent:queue -->\n"
        );
        fs::write(&doc, &committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&committed), Some(&committed))
            .unwrap();
        agent_doc_capture_io::capture_response(
            &doc,
            &format!(
                "<!-- patch:exchange -->\n### Re: queue response child — gpt-5\n\n> **Queue prompt:**\n>\n> {answered_head}\n\nThe completed response is already committed.\n<!-- /patch:exchange -->\n"
            ),
        )
        .unwrap();
        agent_doc_capture_io::mark_committed(&doc).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-1");

        let fresh_head = "Install [#subagent:response_comment_child#1].";
        let editor_authoritative = committed.replace(
            "<!-- /agent:queue -->",
            &format!("- {fresh_head}\n<!-- /agent:queue -->"),
        );
        fs::write(&doc, &editor_authoritative).unwrap();

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "This predecessor text must not be replayed.".to_string(),
            stop_hook_active: true,
        })
        .unwrap();

        let allowed_exit = response == StopResponse::AllowExit;
        match &response {
            StopResponse::AllowExit => {}
            StopResponse::ContinueTurn { class, reason } => {
                assert_eq!(*class, StopContinuationClass::Queue);
                assert!(reason.contains("do [#install]"), "{reason}");
            }
            other => panic!("fresh queued work must either hand off or continue: {other:?}"),
        }
        let after = fs::read_to_string(&doc).unwrap();
        assert!(
            after.contains(fresh_head),
            "the next-cycle edit must remain live:\n{after}"
        );
        assert!(
            !after.contains("This predecessor text must not be replayed"),
            "the committed predecessor must not be captured again:\n{after}"
        );
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("committed session document");
        assert!(
            !head.contains(fresh_head),
            "Stop must not commit and swallow the next-cycle prompt:\n{head}"
        );
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        if allowed_exit {
            assert!(
                log.contains(
                    "codex_stop_terminal_reap_handed_off capture_skipped=true kind=answered_free_text_queue_residue verdict=unanswered_edit_pending action=allow_exit"
                ),
                "the clean handoff must be explicit and deterministic:\n{log}"
            );
        }
    }

    #[test]
    fn stop_auto_closes_active_session_post_commit_drift() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        let drifted = format!("{original}\nPost-closeout active-session drift.\n");
        fs::write(&doc, &drifted).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let _session = codex_session_bound_to_this_thread();

        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Interrupted(message) => {
                assert!(message.contains("active harness session changed this document"));
            }
            other => panic!("expected interrupted session-check status, got {other:?}"),
        }

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message:
                "### Re: post-closeout drift — gpt-5\n\nRecovered post-closeout drift.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("Post-closeout active-session drift."));
        assert!(content.contains("Recovered post-closeout drift."));
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(message) => {
                assert!(message.contains("committed"));
            }
            other => panic!("expected committed session-check status, got {other:?}"),
        }
    }

    /// `#activechatstoprecovery`: the first Stop after a committed response can
    /// carry that same response while a newer active chat prompt has already
    /// changed the document. The committed payload is not the new answer, so
    /// Stop hands the turn back. The recursive Stop must then capture the fresh
    /// final answer even though fail-closed active-session drift has no
    /// `prompt_target:` steering marker.
    #[test]
    fn recursive_stop_closes_unmarked_active_session_post_commit_chat_drift() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        let committed_response =
            "Cycle `cycle-1` converged and committed successfully. No queue work is drainable.";
        let committed = fs::read_to_string(&doc).unwrap().replace(
            "❯ Hello\n<!-- /agent:exchange -->",
            &format!(
                "❯ Hello\n\n### Re: previous closeout — gpt-5\n\n{committed_response}\n<!-- /agent:exchange -->"
            ),
        );
        fs::write(&doc, &committed).unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&committed), Some(&committed))
            .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();

        let chat_prompt = "agent-doc sdk-release.md issue: finish extraction release state";
        fs::write(
            &doc,
            format!("{committed}\nPost-closeout active-session document change.\n"),
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-1");
        let root = project_root_for(dir.path()).unwrap();
        let mut tracked = load_state(&root, "codex-session")
            .unwrap()
            .expect("tracked Codex session");
        tracked.last_prompt = chat_prompt.to_string();
        save_state(&root, &tracked).unwrap();
        let _session = codex_session_bound_to_this_thread();

        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Interrupted(message) => {
                assert!(
                    is_active_session_post_commit_drift_interruption(&message),
                    "{message}"
                );
            }
            other => panic!("expected active-session post-commit drift, got {other:?}"),
        }

        let first = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: committed_response.to_string(),
            stop_hook_active: false,
        })
        .unwrap();
        assert!(
            matches!(&first, StopResponse::ContinueTurn { reason, .. }
                if reason.contains("active harness session changed this document")),
            "{first:?}"
        );
        assert_eq!(
            agent_doc_cycle_state_io::load(&doc)
                .unwrap()
                .unwrap()
                .phase
                .as_str(),
            "committed",
            "the already-committed predecessor must not be reopened"
        );

        let recovered = "Recovered the active chat prompt through final-message closeout.";
        let second = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: format!("### Re: {chat_prompt} — gpt-5\n\n{recovered}"),
            stop_hook_active: true,
        })
        .unwrap();

        assert_eq!(second, StopResponse::AllowExit);
        assert!(fs::read_to_string(&doc).unwrap().contains(recovered));
        assert!(matches!(
            agent_doc_session_check_io::inspect(
                &doc,
                &agent_doc_closeout_runtime_io::session_check_effects(),
            )
            .unwrap(),
            agent_doc_session_check_io::SessionCheckStatus::Ok(_)
        ));
    }

    /// `#donearchive-stop-race`: the editor may publish `agent:done` content
    /// into its configured archive while Stop is checking a just-committed
    /// turn. That projection is not fresh prompt debt and must not cause Stop
    /// to mint a response cycle for its console restatement.
    #[test]
    fn stop_does_not_reopen_for_done_archive_projection_after_commit() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let original = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: completed work — gpt-5\n\n",
            "The completed work is persisted.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Done\n\n",
            "<!-- agent:done archive=\"tasks/task.done.md\" -->\n",
            "- 2026-10-08 [#completed] Completed item.\n",
            "  Archived detail that is not shaped like a tracked-item row.\n",
            "<!-- /agent:done -->\n",
        );
        fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        let archive = dir.path().join("tasks/task.done.md");
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        let archive_before = "# Agent Doc Completed Work\n\n";
        fs::write(&archive, archive_before).unwrap();
        git(dir.path(), &["add", "tasks/task.done.md"]);
        git(
            dir.path(),
            &["commit", "-m", "seed done archive", "--no-verify"],
        );
        let previous =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(original), Some(original))
                .unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(original),
            Some(original),
            "response-sha",
            None,
        )
        .unwrap();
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
        track_doc(&dir, &doc, "turn-1");

        let archived = original.replace(
            "- 2026-10-08 [#completed] Completed item.\n  Archived detail that is not shaped like a tracked-item row.\n",
            "",
        );
        let removed_body = concat!(
            "- 2026-10-08 [#completed] Completed item.\n",
            "  Archived detail that is not shaped like a tracked-item row.\n",
        );
        fs::write(&archive, format!("{archive_before}{removed_body}")).unwrap();
        fs::write(&doc, &archived).unwrap();

        // `#stopreopenflake`: a real Codex Stop hook runs with the tracked
        // session bound (`CODEX_THREAD_ID`). This test used to read that
        // process-global ambiently, so it passed alone (no session) and failed
        // whenever a parallel test had bound one. Bind it explicitly: the
        // proven archive drain must stay neutral to the active-session
        // post-commit drift guard as well as to the prompt-bearing diff.
        let _session = codex_session_bound_to_this_thread();
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(_) => {}
            other => panic!("a proven done-archive drain is not post-commit drift: {other:?}"),
        }

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Console restatement of the persisted response.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let cycle = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            cycle.cycle_id, previous.cycle_id,
            "Stop minted a fresh cycle"
        );
        assert_eq!(cycle.phase.as_str(), "committed");
        assert!(
            agent_doc_capture_io::load_active(&doc).unwrap().is_none(),
            "archive projection must not retain the console restatement"
        );
        assert_eq!(
            fs::read_to_string(&archive).unwrap(),
            format!("{archive_before}{removed_body}"),
            "the test must retain the exact archive append that proves the source drain"
        );
        assert!(
            !fs::read_to_string(&doc)
                .unwrap()
                .contains("Console restatement"),
            "Stop replayed console text over an archive-only projection"
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !ops.contains("codex_stop_post_commit_prompt_cycle_reopened"),
            "{ops}"
        );
    }

    #[test]
    fn stop_reopens_for_operator_edit_inside_external_done_component() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let original = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: completed work — gpt-5\n\n",
            "The completed work is persisted.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Done\n\n",
            "<!-- agent:done archive=\"tasks/task.done.md\" -->\n",
            "Original operator completion note.\n",
            "<!-- /agent:done -->\n",
        );
        fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        let archive = dir.path().join("tasks/task.done.md");
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        fs::write(&archive, "# Agent Doc Completed Work\n\n").unwrap();
        git(dir.path(), &["add", "tasks/task.done.md"]);
        git(
            dir.path(),
            &["commit", "-m", "seed done archive", "--no-verify"],
        );
        let previous =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(original), Some(original))
                .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(original),
            Some(original),
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-1");

        let revised = original.replace(
            "Original operator completion note.",
            "Operator revised the completion note.",
        );
        fs::write(&doc, &revised).unwrap();

        let _session = codex_session_bound_to_this_thread();

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message:
                "### Re: completion correction — gpt-5\n\nPreserved the operator correction."
                    .to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("<!-- completed work archived in tasks/task.done.md -->"));
        assert!(!content.contains("Operator revised the completion note."));
        assert!(!content.contains("Original operator completion note."));
        assert!(content.contains("Preserved the operator correction."));
        let expected_archive =
            "# Agent Doc Completed Work\n\nOperator revised the completion note.\n";
        assert_eq!(fs::read_to_string(&archive).unwrap(), expected_archive);
        assert_eq!(
            agent_doc_git_io::revision::show_head(&archive)
                .unwrap()
                .as_deref(),
            Some(expected_archive),
            "the committed archive must record only the current operator note"
        );
        assert_eq!(
            agent_doc_git_io::revision::show_head(&doc).unwrap(),
            Some(content),
            "Stop must commit the response and the Done routing marker"
        );
        let cycle = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_ne!(
            cycle.cycle_id, previous.cycle_id,
            "operator edit was hidden"
        );
        assert_eq!(cycle.phase.as_str(), "committed");
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_post_commit_prompt_cycle_reopened"),
            "{ops}"
        );
    }

    #[test]
    fn stop_auto_closes_open_cycle_across_nested_roots() {
        let dir = setup_project();
        let doc = write_nested_template_doc(&dir);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();

        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: format!(
                "agent-doc nested/{}",
                doc.file_name().unwrap().to_string_lossy()
            ),
        })
        .unwrap();

        let nested_root = project_root_for(doc.parent().unwrap()).unwrap();
        assert!(
            load_state(&nested_root, "codex-session").unwrap().is_some(),
            "expected state to be mirrored into nested project root"
        );

        let response =
            apply_stop(&StopInput {
                session_id: "codex-session".to_string(),
                turn_id: "turn-1".to_string(),
                cwd: doc.parent().unwrap().display().to_string(),
                last_assistant_message:
                    "### Re: nested root drift — gpt-5\n\nRecovered from nested root drift."
                        .to_string(),
                stop_hook_active: false,
            })
            .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("Recovered from nested root drift."));
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(message) => {
                assert!(message.contains("committed"));
            }
            other => panic!("expected committed session-check status, got {other:?}"),
        }

        let outer_root = project_root_for(dir.path()).unwrap();
        for root in [&outer_root, &nested_root] {
            let state = load_state(root, "codex-session").unwrap().unwrap();
            assert!(state.last_turn_id.is_empty());
            assert!(state.last_prompt.is_empty());
        }
    }

    #[test]
    fn stop_auto_closes_active_session_drift_when_prompt_has_instruction_preamble() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        fs::write(
            &doc,
            format!("{original}\nVisible drift after committed closeout.\n"),
        )
        .unwrap();

        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: format!(
                "# AGENTS.md instructions for {}\n\n```\nagent-doc <FILE>\n```\n\nagent-doc {}\n",
                dir.path().display(),
                doc.display()
            ),
        })
        .unwrap();

        let _session = codex_session_bound_to_this_thread();

        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Interrupted(message) => {
                assert!(message.contains("active harness session changed this document"));
            }
            other => panic!("expected interrupted session-check status, got {other:?}"),
        }

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message:
                "### Re: preamble prompt tracking — gpt-5\n\nRecovered after preamble prompt tracking."
                    .to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("Visible drift after committed closeout."));
        assert!(content.contains("Recovered after preamble prompt tracking."));
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(message) => {
                assert!(message.contains("committed"));
            }
            other => panic!("expected committed session-check status, got {other:?}"),
        }
    }

    #[test]
    fn stop_blocks_open_cycle_without_recoverable_response() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: String::new(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(reason.contains("unfinished document cycle"));
                assert!(reason.contains("agent-doc repair"));
                assert!(reason.contains("tool-only or authentication step"));
                assert!(reason.contains("blocked-stop"));
            }
            other => panic!("expected block response, got {other:?}"),
        }

        let blocked_dir = dir.path().join(".agent-doc/codex-hooks/blocked-stop");
        let captures: Vec<_> = fs::read_dir(&blocked_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert_eq!(captures.len(), 1, "expected one blocked-stop capture");
        let blocked_payload = fs::read_to_string(captures[0].path()).unwrap();
        assert!(blocked_payload.contains("\"kind\": \"missing_last_assistant_message\""));
        assert!(blocked_payload.contains(&format!("agent-doc {}", doc.display())));
    }

    #[test]
    fn stop_blocks_transcript_shaped_last_assistant_message() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let transcript_dump = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "### Re: hook proof — gpt-5\n",
            "Hook closeout body.\n",
            "<!-- /agent:exchange -->\n",
        );

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: transcript_dump.to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(reason.contains("unfinished document cycle"));
                assert!(reason.contains("refused to replay"));
                assert!(reason.contains("blocked-stop"));
            }
            other => panic!("expected block response, got {other:?}"),
        }

        assert!(
            agent_doc_capture_io::load_active(&doc).unwrap().is_none(),
            "transcript-shaped payload should not be stored as replayable pending content"
        );
        let content = fs::read_to_string(&doc).unwrap();
        assert_eq!(content, original, "document should remain unchanged");

        let blocked_dir = dir.path().join(".agent-doc/codex-hooks/blocked-stop");
        let captures: Vec<_> = fs::read_dir(&blocked_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert_eq!(captures.len(), 1, "expected one blocked-stop capture");
        let blocked_payload = fs::read_to_string(captures[0].path()).unwrap();
        assert!(blocked_payload.contains("agent:exchange"));
        assert!(blocked_payload.contains("component dump"));
    }

    #[test]
    fn stop_passes_through_committed_cycle() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Done.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
    }

    #[test]
    fn codex_stop_rechecks_status_sync_once_at_the_final_boundary() {
        let dir = setup_project();
        let doc = write_status_sync_doc(&dir);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "turn-status-sync");
        complete_run(&doc);

        let mut input = StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-status-sync".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Done.".to_string(),
            stop_hook_active: false,
        };
        let response = apply_stop(&input).unwrap();
        match response {
            StopResponse::ContinueTurn { class, reason } => {
                assert_eq!(class, StopContinuationClass::StatusSync);
                assert!(reason.contains(FINAL_STATUS_SYNC_MARKER), "{reason}");
                assert!(
                    reason.contains("Keep the published release current"),
                    "{reason}"
                );
                assert!(reason.contains("agent-doc status set"), "{reason}");
                assert!(reason.contains("agent-doc commit"), "{reason}");
                assert!(
                    reason.contains("If the answer did not change, make no write"),
                    "{reason}"
                );
            }
            other => panic!("expected final status-sync continuation, got {other:?}"),
        }

        input.stop_hook_active = true;
        assert_eq!(apply_stop(&input).unwrap(), StopResponse::AllowExit);
    }

    #[test]
    fn stop_passes_through_committed_cycle_with_stopped_queue_head() {
        // A held queue is `queue: pause` (`#queuestopremove`). A leftover `go`
        // marker beside it is an explicit control that wins on every activation
        // reader (`#qbindingone`, GH #79), so it is not a held queue.
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let original = "---\nsession: sid\nqueue: pause\n---\n\n\
## Exchange\n\n\
<!-- agent:exchange patch=append -->\n\
### Re: #advance-review — gpt-5\n\n\
Reviewed the gated items.\n\
<!-- /agent:exchange -->\n\n\
## Queue\n\n\
<!-- agent:queue priority -->\n\
- #advance-review\n\
<!-- /agent:queue -->\n";
        fs::write(&doc, original).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(original), Some(original)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(original),
            Some(original),
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-stopped-queue");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-stopped-queue".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Processed #advance-review.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
    }

    #[test]
    fn stop_passes_through_committed_cycle_with_gated_review_head() {
        let dir = setup_project();
        let doc = write_manual_queue_doc(&dir, &["do [#liveverify]"]);
        let original = format!(
            "{}\n<!-- agent:backlog -->\n<!-- /agent:backlog -->\n\
             <!-- agent:review -->\n\
             - [/] [#liveverify] [operator-verify] Verify unsaved editor switching.\n\
             <!-- /agent:review -->\n",
            fs::read_to_string(&doc).unwrap()
        );
        fs::write(&doc, &original).unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &original,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-gated-review");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-gated-review".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Implementation is installed; live verification remains gated."
                .to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
    }

    #[test]
    fn pending_queue_writeback_skips_gated_heads_but_preserves_real_work() {
        let document = |queue: &str| {
            format!(
                "<!-- agent:queue -->\n{queue}\n<!-- /agent:queue -->\n\
                 <!-- agent:backlog -->\n- [ ] [#ready] Implement ready work.\n\
                 <!-- /agent:backlog -->\n\
                 <!-- agent:review -->\n\
                 - [/] [#verify] [operator-verify] Observe a real editor edit.\n\
                 <!-- /agent:review -->\n"
            )
        };
        for (queue, expected) in [
            ("- do [#verify]", None),
            ("- do [#verify]\n- do [#ready]", Some("do [#ready]")),
            ("- Fix the remaining issue", Some("Fix the remaining issue")),
            (
                "- complete [#verify]: verified. looks good",
                Some("complete [#verify]: verified. looks good"),
            ),
            ("--- stop\n- do [#ready]", None),
        ] {
            assert_eq!(
                first_active_queue_prompt_in_content(
                    &document(queue),
                    &agent_doc_queue::queue_claim::ClaimedQueueItems::none(),
                    &Default::default(),
                )
                .as_deref(),
                expected,
                "queue: {queue}"
            );
        }
    }

    /// Drive the `#fixrunturn` shape up to the turn's Stop: an admitted Codex
    /// turn whose own closeout is in flight (`write_applied`) receives the exact
    /// trigger again as Codex steering (Run Agent Doc typed into the busy pane),
    /// then that closeout commits. `pre_fix_refusal` replays what the hook did
    /// before the fix — refresh the binding and stamp a refusal receipt — instead
    /// of the coalesced repeat, which leaves the binding untouched.
    fn stop_after_same_turn_repeat_during_closeout(pre_fix_refusal: bool) -> StopResponse {
        let dir = setup_project();
        let doc = write_auto_queue_doc(
            &dir,
            &["What is the merge order for my accepted PRs on haiven-infra?"],
        );
        init_git_repo(dir.path(), &doc);
        let content = fs::read_to_string(&doc).unwrap();
        let trigger = UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-infra".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: format!("agent-doc {}", doc.display()),
        };
        apply_user_prompt_submit(&trigger).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&content), Some(&content)).unwrap();
        agent_doc_codex_hook_io::record_preflight_admission(&trigger, true).unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(&content),
            Some(&content),
            "sha-infra-response",
            None,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&content),
            Some(&content),
        )
        .unwrap();

        // The steered repeat lands while the turn's own closeout is in flight.
        let repeat = agent_doc_codex_hook_io::same_turn_admitted_invocation(&trigger)
            .unwrap()
            .expect("an exact same-turn repeat during closeout must keep its admission");
        assert!(matches!(
            repeat.kind,
            agent_doc_codex_hook_io::SameTurnRepeatKind::CloseoutInFlight { .. }
        ));
        if pre_fix_refusal {
            apply_user_prompt_submit(&trigger).unwrap();
            agent_doc_codex_hook_io::record_preflight_admission(&trigger, false).unwrap();
        }

        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&content),
            Some(&content),
        )
        .unwrap();

        apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-infra".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "PR #253 is green; recorded the review gate.".to_string(),
            stop_hook_active: false,
        })
        .unwrap()
    }

    /// `#fixrunturn` (infra.md, 2026-10-12): the operator's queued prompt must
    /// be re-dispatched by the Stop hook after an overlapping Run Agent Doc
    /// arrives mid-finalize — not dropped behind a refusal receipt.
    #[test]
    fn same_turn_repeat_during_closeout_keeps_stop_queue_continuation() {
        match stop_after_same_turn_repeat_during_closeout(false) {
            StopResponse::ContinueTurn { class, reason } => {
                assert_eq!(class, StopContinuationClass::Queue);
                assert!(
                    reason.contains("What is the merge order for my accepted PRs"),
                    "the pending operator prompt must be re-dispatched: {reason}"
                );
            }
            other => panic!("the coalesced repeat must keep the queue continuation: {other:?}"),
        }
    }

    /// The pre-fix shape, kept as the guard's witness: a refusal receipt for the
    /// steered repeat makes Stop retire the binding and let the turn end with
    /// the queued prompt unanswered. If this ever starts continuing, the
    /// refusal fence changed and the regression above no longer proves the fix.
    #[test]
    fn refusal_receipt_for_same_turn_repeat_strands_the_queue_prompt() {
        assert_eq!(
            stop_after_same_turn_repeat_during_closeout(true),
            StopResponse::AllowExit
        );
    }

    #[test]
    fn stop_blocks_clean_closeout_when_auto_queue_has_next_prompt() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do #fix1", "do #fix2"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Done.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { class, reason } => {
                assert_eq!(class, StopContinuationClass::Queue);
                assert!(reason.contains("agent:queue auto"), "{reason}");
                assert!(reason.contains("do #fix1"), "{reason}");
                assert!(reason.contains("send the final answer"), "{reason}");
                // #codex-self-reinvoke-prevent (Option B): the continuation must
                // drive an in-pane answer + `finalize`, NOT instruct a recursive
                // `agent-doc <FILE>` re-run from the owner pane.
                assert!(reason.contains("in-pane"), "{reason}");
                assert!(reason.contains("agent-doc finalize"), "{reason}");
                assert!(
                    reason.contains("Do NOT run `agent-doc"),
                    "continuation must warn against the recursive self-invocation: {reason}"
                );
            }
            other => panic!("expected auto-queue continuation block, got {other:?}"),
        }

        let root = project_root_for(dir.path()).unwrap();
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(state.last_auto_queue_head.as_deref(), Some("do #fix1"));
    }

    /// `#codexsubagentstop`: a collaboration worker shares the coordinator's
    /// Codex session id but has its own turn id. Its Stop must not inherit the
    /// coordinator's ready queue head and report `Blocked by hook` as the
    /// worker result.
    #[test]
    fn foreign_subagent_turn_does_not_inherit_parent_queue_continuation() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["release + publish"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "coordinator-turn");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "subagent-turn".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "branch, commit, and tests".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let root = project_root_for(dir.path()).unwrap();
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(state.last_turn_id, "coordinator-turn");
        assert_eq!(state.last_auto_queue_head, None);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("- release + publish"));
    }

    /// `#queuegodefaultdrain`: a queue with no control on either surface (the
    /// shape every drained queue has after `#queuestopretire`) is in its
    /// default `go`, so the Stop hook keeps it moving like an explicit `go`.
    #[test]
    fn stop_blocks_clean_closeout_when_control_less_queue_has_next_prompt() {
        let dir = setup_project();
        let doc = write_manual_queue_doc(&dir, &["Remove the max character count cap"]);
        let content = fs::read_to_string(&doc)
            .unwrap()
            .replacen("queue: start\n", "", 1);
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Done.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(reason.contains("max character count cap"), "{reason}");
                assert!(reason.contains("send the final answer"), "{reason}");
            }
            other => panic!("expected control-less queue continuation block, got {other:?}"),
        }
    }

    #[test]
    fn claude_stop_blocks_clean_closeout_and_names_loop_reentry() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["fix the next queue item"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");

        let response = apply_claude_stop(&ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        })
        .unwrap()
        .expect("clean Claude closeout must keep draining");

        assert!(response.reason.contains("fix the next queue item"));
        assert!(response.reason.contains("`loop` skill"));
        assert!(response.reason.contains("Do not shell `agent-doc"));
        assert!(
            response.to_hook_output()["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .is_some()
        );
    }

    /// A Stop envelope as Grok 1.0.70 sends it to the Claude-format
    /// `agent-doc hook claude-stop` entry: camelCase keys with Claude's
    /// snake_case aliases, plus Grok's `reason`.
    fn grok_stop_payload(cwd: &Path, reason: &str, subagent: Option<&str>) -> String {
        let mut payload = serde_json::json!({
            "hookEventName": "stop",
            "hook_event_name": "Stop",
            "sessionId": "codex-session",
            "session_id": "codex-session",
            "cwd": cwd,
            "workspaceRoot": cwd,
            "timestamp": "2026-11-04T20:04:27Z",
            "permissionMode": "default",
            "permission_mode": "default",
            "stopHookActive": false,
            "stop_hook_active": false,
            "lastAssistantMessage": "Done.",
            "last_assistant_message": "Done.",
            "reason": reason,
            "backgroundTasks": [],
            "sessionCrons": [],
        });
        if let Some(kind) = subagent {
            payload["subagentType"] = serde_json::json!(kind);
        }
        payload.to_string()
    }

    /// Grok invokes `claude-stop` from the project's Claude-format settings.
    /// Its genuine turn end continues the queue exactly like Claude's, in the
    /// `hookSpecificOutput.additionalContext` form Grok treats as non-error
    /// feedback. Its observe-only session-end fire and a subagent stop never
    /// consult or mutate the continuation.
    #[test]
    fn claude_stop_accepts_grok_shaped_payloads() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["fix the next queue item"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");

        for (reason, subagent) in [
            ("channel_closed", None),
            ("shutdown", None),
            ("end_turn", Some("explore")),
        ] {
            let response =
                claude_stop_response(Some(&grok_stop_payload(dir.path(), reason, subagent)))
                    .unwrap();
            assert_eq!(response, serde_json::json!({}), "{reason} {subagent:?}");
        }

        let response =
            claude_stop_response(Some(&grok_stop_payload(dir.path(), "end_turn", None))).unwrap();
        assert_eq!(response["hookSpecificOutput"]["hookEventName"], "Stop");
        let context = response["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("continuation context");
        assert!(context.contains("fix the next queue item"), "{context}");
        assert!(response.get("decision").is_none(), "{response}");
    }

    /// `#transientcloseout`: Grok's genuine `end_turn` uses this hook. A
    /// heading-level `🚧` leaf and a nested `⚠️🚧` leaf are not a quiet
    /// in-flight wait. Observe-only session end still allows the stop.
    #[test]
    fn grok_end_turn_refuses_sdk_dev_transient_rows() {
        let dir = setup_project();
        let doc = dir.path().join("sdk-dev.md");
        let content = "\
---
agent_doc_session: sid
agent_doc_format: template
agent: grok
---

## haiven-sdk-prs <!-- agent:run id=\"haiven-sdk-prs\" subagents -->
- ### https://github.com/haiven-dev/haiven-sdk/pull/228
  - %% ci(release): dispatch sdk-dev promotion from main %%
  - ⚠️🚧 [#subagent:pr228seventeen#17] #adversarial-pr [#q-abf0adec8270]
- ### 🚧 [#subagent:rpversionpr#1] Do we need to create a PR to make Release Please reliably update the version [#q-3a7937eee419]
<!-- /agent:run -->
";
        fs::write(&doc, content).unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);

        let ended =
            claude_stop_response(Some(&grok_stop_payload(dir.path(), "end_turn", None))).unwrap();
        let context = ended["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("transient rows must keep the turn open");
        assert!(context.contains("normal closeout refused"), "{context}");
        assert!(
            context.contains("🚧 [#subagent:rpversionpr#1]"),
            "{context}"
        );
        assert!(
            context.contains("⚠️🚧 [#subagent:pr228seventeen#17]"),
            "{context}"
        );
        assert!(
            context.contains("Do not send the final answer yet"),
            "{context}"
        );
        assert!(ended.get("decision").is_none(), "{ended}");

        let observed =
            claude_stop_response(Some(&grok_stop_payload(dir.path(), "channel_closed", None)))
                .unwrap();
        assert_eq!(
            observed,
            serde_json::json!({}),
            "an observe-only session end does not consult transient rows: {observed}"
        );
    }

    /// `#stophookactiveguard` (agent-doc-bugs.md, 2026-11-13): Claude Code
    /// printed "A hook blocked the turn from ending 9 consecutive times" over
    /// an unchanged set of transient rows the agent could not move. The first
    /// Stop still refuses; a recursive Stop over exactly that debt set ends
    /// the turn with `state=unchanged_debts` when no row is `📥`, `🚧`, or
    /// `⚠️🚧`. A `🔄` debt is that case. A changed debt set or a fresh
    /// (non-recursive) Stop refuses again.
    #[test]
    fn claude_stop_allows_a_recursive_stop_over_an_unchanged_transient_debt_set() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let queue = |rows: &str| {
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Queue\n\n\
<!-- agent:queue -->\n\
{rows}\
- ⏳ verify the release\n\
<!-- /agent:queue -->\n\n\
## Backlog\n\n\
<!-- agent:backlog -->\n\
- [ ] [#held] Pin the released gitlinks.\n\
- [ ] [#other] Retry the flaky publish.\n\
<!-- /agent:backlog -->\n"
            )
        };
        let one_debt = queue("- 🔄 do [#held]\n");
        fs::write(&doc, &one_debt).unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let no_supervisor =
            |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor;
        let answer = |stop_hook_active: bool| {
            claude_stop_answer_with_drain_readiness(
                &ClaudeStopInput {
                    session_id: "codex-session".to_string(),
                    cwd: dir.path().display().to_string(),
                    stop_hook_active,
                    transcript_path: None,
                    reason: None,
                    subagent_type: None,
                },
                no_supervisor,
            )
            .unwrap()
        };
        let stop = |stop_hook_active: bool| answer(stop_hook_active).into_continuation();
        let ops = || {
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default()
        };

        // First stop: refused exactly as before, and the refusal is recorded.
        let first = stop(false).expect("the first stop must refuse");
        assert!(
            first.reason.contains("normal closeout refused"),
            "{}",
            first.reason
        );
        assert!(first.reason.contains("🔄 do [#held]"), "{}", first.reason);
        let recorded = agent_doc_queue_io::transient_closeout_refusal::load(&doc)
            .unwrap()
            .expect("the refusal is durable, so the next hook process can read it");
        assert_eq!(recorded.session_id, "codex-session");
        assert_eq!(recorded.debts, 1);

        // A fresh (non-recursive) Stop over the same set still refuses.
        assert!(
            stop(false).is_some(),
            "stop_hook_active=false must refuse as today"
        );
        // Recurse over the unchanged set: the turn ends, and the operator is
        // told which rows were left live through a top-level `systemMessage`.
        let released = answer(true);
        let ClaudeStopAnswer::Allow {
            system_message: Some(notice),
        } = &released
        else {
            panic!("a recursive Stop over the unchanged debt set must end the turn: {released:?}");
        };
        assert!(notice.contains("#stophookactiveguard"), "{notice}");
        assert!(notice.contains("- row 🔄 do [#held]: "), "{notice}");
        assert!(notice.contains("The rows stay live"), "{notice}");
        let output = released.to_hook_output();
        assert_eq!(
            output,
            serde_json::json!({ "systemMessage": notice }),
            "an allow: no decision and no continuation context"
        );
        let log = ops();
        assert!(
            log.contains("claude_stop_transient_closeout_unchanged_debts debts=1"),
            "{log}"
        );
        assert!(
            log.contains("action=allow_final_answer state=unchanged_debts"),
            "{log}"
        );
        assert!(log.contains("🔄 do [#held]"), "the rows are logged: {log}");
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("- 🔄 do [#held]"),
            "the rows stay live"
        );

        // A changed debt set (a new owed row) refuses once more, then the
        // unchanged recursion ends the turn again.
        fs::write(&doc, queue("- 🔄 do [#held]\n- 🔄 do [#other]\n")).unwrap();
        complete_run(&doc);
        // A real hook call is a fresh process with an empty per-call memo.
        invalidate_stop_document_cache();
        let changed = stop(true).expect("a changed debt set refuses");
        assert!(
            changed.reason.contains("🔄 do [#other]"),
            "{}",
            changed.reason
        );
        assert!(stop(true).is_none());
        assert_eq!(
            agent_doc_queue_io::transient_closeout_refusal::load(&doc)
                .unwrap()
                .unwrap()
                .debts,
            2
        );
    }

    /// `#blockerreportterminal` (agent-doc-bugs.md, 2026-11-21): the Stop hook
    /// refused four identical stops over rows the operator's open
    /// prompt-blocker reviews hold. A review-held `📥` row is quiescent
    /// `blocked`. A recursive Stop over an unchanged refusal whose every row
    /// a recorded blocker gates (here a stale `🚧` no worker backs) ends the
    /// turn with `state=unchanged_debts` instead of `inbox_or_running`.
    #[test]
    fn claude_stop_ends_an_unchanged_refusal_over_blocker_gated_rows() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Queue\n\n\
<!-- agent:queue -->\n\
- 📥 [#subagent:ghrecvpolicy#1] do [#ghrecvpolicy]: #advance whatever is actionable.\n\
- 🚧 [#subagent:chromium_steps#1] do [#chromium]: Use chromium-bridge to perform the steps.\n\
<!-- /agent:queue -->\n\n\
## Backlog\n\n\
<!-- agent:backlog -->\n\
- [ ] [#ghrecvpolicy] Recipient-side policy.\n\
- [ ] [#chromium] Activate the signed frontend.\n\
<!-- /agent:backlog -->\n\n\
## Review\n\n\
<!-- agent:review -->\n\
<!-- agent-doc:prompt-blocker -->\n\
- [/] [#prompt-blocker-01eda3b6d7de] Recipient policy awaits multi-user support.\n  \
- **Complete by:** enforce it once multi-user workspaces land\n  \
- **Prompt:** do [#ghrecvpolicy]\n\
<!-- /agent-doc:prompt-blocker -->\n\
<!-- agent-doc:prompt-blocker -->\n\
- [/] [#prompt-blocker-dfc6201b3410] Activation awaits a signed frontend release.\n  \
- **Complete by:** verify the signed package\n  \
- **Prompt:** do [#chromium]\n\
<!-- /agent-doc:prompt-blocker -->\n\
<!-- /agent:review -->\n";
        fs::write(&doc, content).unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let no_supervisor =
            |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor;
        let answer = |stop_hook_active: bool| {
            claude_stop_answer_with_drain_readiness(
                &ClaudeStopInput {
                    session_id: "codex-session".to_string(),
                    cwd: dir.path().display().to_string(),
                    stop_hook_active,
                    transcript_path: None,
                    reason: None,
                    subagent_type: None,
                },
                no_supervisor,
            )
            .unwrap()
        };
        let first = answer(false)
            .into_continuation()
            .expect("the first stop refuses the stale running row");
        assert!(
            first
                .reason
                .contains("🚧 [#subagent:chromium_steps#1] do [#chromium]"),
            "{}",
            first.reason
        );
        assert!(
            !first.reason.contains("do [#ghrecvpolicy]"),
            "a review-held pending row is quiescent blocked: {}",
            first.reason
        );
        let released = answer(true);
        let ClaudeStopAnswer::Allow {
            system_message: Some(notice),
        } = &released
        else {
            panic!("an unchanged refusal over blocker-gated rows ends the turn: {released:?}");
        };
        assert!(notice.contains("do [#chromium]"), "{notice}");
        let log =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(log.contains("state=unchanged_debts"), "{log}");
        assert!(!log.contains("state=inbox_or_running"), "{log}");

        // The same stale row with its review resolved keeps refusing.
        fs::write(
            &doc,
            content.replace(
                "- [/] [#prompt-blocker-dfc6201b3410]",
                "- [x] [#prompt-blocker-dfc6201b3410]",
            ),
        )
        .unwrap();
        complete_run(&doc);
        invalidate_stop_document_cache();
        assert!(answer(false).into_continuation().is_some());
        assert!(answer(true).into_continuation().is_some());
        let log =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(log.contains("state=inbox_or_running"), "{log}");
    }

    /// `#transientcloseout`: a normal turn does not end on `📥`, `🚧`, or
    /// `⚠️🚧`. A recursive Stop over that unchanged set keeps refusing
    /// (`state=inbox_or_running`). A closed cycle that captured no response
    /// consults the same gate and does not order `/loop` (`#stopnoresponserun`).
    /// `#subagentworkpool`, the haiven-dev `tasks/sdk/sdk-dev.md` miss of
    /// 2026-11-23: a worker runs on one PR while two `📥 #adversarial-pr`
    /// rows wait under two other PRs and the pool has one free slot. Each
    /// Stop, the recursive one included, gives the offered row its full
    /// claim/brief/start and names the row the pool holds with why.
    #[test]
    fn claude_stop_names_offered_pending_heads_with_claim_commands_beside_running_workers() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let content = "---\nsession: sid\nagent_doc_format: template\nprompt_presets:\n  '#adversarial-pr': 'Review the pull request adversarially'\n---\n\n\
## PRs <!-- agent:run id=\"prs\" subagents=2 go -->\n\
- ### https://example.test/pull/381\n\
\x20\x20- 🚧 [#subagent:adv381#1] #adversarial-pr\n\
- ### https://example.test/pull/385\n\
\x20\x20- 📥 #adversarial-pr\n\
- ### https://example.test/pull/386\n\
\x20\x20- 📥 #adversarial-pr\n\
<!-- /agent:run -->\n";
        fs::write(&doc, content).unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let running = "https://example.test/pull/381: #adversarial-pr";
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, running, "subagent:adv381", 7200).unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            running,
            "subagent:adv381",
            "worker:adv381",
            7200,
            claim.generation,
        )
        .unwrap();
        invalidate_stop_document_cache();
        let input = |stop_hook_active: bool| ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        for stop_hook_active in [false, true] {
            let refusal = apply_claude_stop(&input(stop_hook_active))
                .unwrap()
                .unwrap_or_else(|| {
                    panic!(
                        "offered pending heads keep the turn open beside a running worker: {}",
                        std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log"))
                            .unwrap_or_default()
                    )
                });
            let reason = refusal.reason;
            assert!(reason.contains("#subagentworkpool"), "{reason}");
            assert!(
                reason.contains("1 of these pending row(s) have a free slot"),
                "{reason}"
            );
            assert!(
                reason.contains("queue item `https://example.test/pull/385: #adversarial-pr`"),
                "{reason}"
            );
            assert!(
                reason.contains("agent-doc queue claim")
                    && reason.contains("agent-doc queue brief")
                    && reason.contains("agent-doc queue start"),
                "{reason}"
            );
            assert!(
                reason.contains(
                    "- row `https://example.test/pull/386: #adversarial-pr`: its queue's subagent plan holds it"
                ),
                "the held row is named with its reason: {reason}"
            );
            assert!(
                !reason.contains("queue item `https://example.test/pull/381"),
                "the running row is never offered: {reason}"
            );
            assert!(
                reason.contains("Start each one now, before waiting on any background worker"),
                "{reason}"
            );
        }
        let log =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            log.contains("claude_stop_pending_pool_dispatch pending=2 offered=1 not_offered=1"),
            "{log}"
        );
        assert!(log.contains("state=inbox_or_running"), "{log}");
    }

    #[test]
    fn claude_stop_keeps_an_inbox_or_running_row_from_ending_the_turn() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Queue\n\n\
<!-- agent:queue -->\n\
- 📥 still pending\n\
- 🚧 do [#held]\n\
- ⚠️🚧 do [#lost]\n\
<!-- /agent:queue -->\n\n\
## Backlog\n\n\
<!-- agent:backlog -->\n\
- [ ] [#held] Pin the released gitlinks.\n\
- [ ] [#lost] Retry the lost worker.\n\
<!-- /agent:backlog -->\n";
        fs::write(&doc, content).unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let input = |stop_hook_active: bool| ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let stop = |stop_hook_active: bool| {
            apply_claude_stop(&input(stop_hook_active))
                .unwrap()
                .expect("inbox and running rows must keep the turn open")
        };
        let first = stop(false);
        for row in ["📥 still pending", "🚧 do [#held]", "⚠️🚧 do [#lost]"] {
            assert!(first.reason.contains(row), "{}", first.reason);
        }
        assert!(!first.reason.contains("/loop"), "{}", first.reason);
        let again = stop(true);
        for row in ["📥 still pending", "🚧 do [#held]", "⚠️🚧 do [#lost]"] {
            assert!(again.reason.contains(row), "{}", again.reason);
        }
        let log =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(log.contains("state=inbox_or_running"), "{log}");
        assert!(!log.contains("state=unchanged_debts"), "{log}");

        let current = std::fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&current), Some(&current)).unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(&current),
            Some(&current),
        )
        .unwrap();
        invalidate_stop_document_cache();
        let abandoned = stop(false);
        assert!(
            abandoned.reason.contains("📥 still pending"),
            "{}",
            abandoned.reason
        );
        assert!(
            abandoned.reason.contains("🚧 do [#held]"),
            "{}",
            abandoned.reason
        );
        assert!(!abandoned.reason.contains("/loop"), "{}", abandoned.reason);
        assert!(
            std::fs::read_to_string(&doc)
                .unwrap()
                .contains("- 🚧 do [#held]"),
            "the rows stay live"
        );
    }

    /// `#stophookactiveguard` review (PR 427): the refusal record is
    /// turn-scoped. With `agent:status sync=`, the final status-sync
    /// checkpoint answers every turn's first Stop, so the transient gate first
    /// runs on a recursive Stop. A record left by turn 1 must not release the
    /// same debt set in turn 2 before turn 2 has refused it once.
    #[test]
    fn claude_stop_refuses_each_turn_even_when_an_earlier_gate_answers_its_first_stop() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Status\n\n\
<!-- agent:status sync=\"Keep the release current\" -->\n\
<!-- status:sync -->\nPublished: v1\n<!-- /status:sync -->\n\
<!-- /agent:status -->\n\n\
## Queue\n\n\
<!-- agent:queue -->\n\
- 🚧 do [#held]\n\
- ⏳ verify the release\n\
<!-- /agent:queue -->\n\n\
## Backlog\n\n\
<!-- agent:backlog -->\n\
- [ ] [#held] Pin the released gitlinks.\n\
<!-- /agent:backlog -->\n";
        fs::write(&doc, content).unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let no_supervisor =
            |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor;
        let answer = |stop_hook_active: bool| {
            claude_stop_answer_with_drain_readiness(
                &ClaudeStopInput {
                    session_id: "codex-session".to_string(),
                    cwd: dir.path().display().to_string(),
                    stop_hook_active,
                    transcript_path: None,
                    reason: None,
                    subagent_type: None,
                },
                no_supervisor,
            )
            .unwrap()
        };
        let expect_status_sync = |answer: ClaudeStopAnswer| {
            let ClaudeStopAnswer::Continue(continuation) = answer else {
                panic!("the first Stop gets the status-sync checkpoint: {answer:?}");
            };
            assert!(
                continuation.reason.contains(FINAL_STATUS_SYNC_MARKER),
                "{}",
                continuation.reason
            );
        };
        let expect_transient_refusal = |answer: ClaudeStopAnswer| {
            let ClaudeStopAnswer::Continue(continuation) = answer else {
                panic!("the transient gate must refuse once in this turn: {answer:?}");
            };
            assert!(
                continuation.reason.contains("normal closeout refused"),
                "{}",
                continuation.reason
            );
            assert!(
                continuation.reason.contains("🚧 do [#held]"),
                "{}",
                continuation.reason
            );
        };
        let expect_still_open = |answer: ClaudeStopAnswer| {
            let ClaudeStopAnswer::Continue(continuation) = answer else {
                panic!("a 🚧 debt must not end the turn on a recursive Stop: {answer:?}");
            };
            assert!(
                continuation.reason.contains("🚧 do [#held]"),
                "{}",
                continuation.reason
            );
        };
        let ops = || {
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default()
        };

        // Turn 1.
        expect_status_sync(answer(false));
        expect_transient_refusal(answer(true));
        expect_still_open(answer(true));
        assert!(
            agent_doc_queue_io::transient_closeout_refusal::load(&doc)
                .unwrap()
                .is_some(),
            "turn 1's refusal is recorded"
        );

        // Turn 2, same session, rows untouched. Its first Stop is answered by
        // the status-sync checkpoint, and it clears turn 1's record.
        expect_status_sync(answer(false));
        let record_after_first_stop =
            agent_doc_queue_io::transient_closeout_refusal::load(&doc).unwrap();
        // The recursive Stop must name the debts again, and a 🚧 row stays open.
        expect_transient_refusal(answer(true));
        expect_still_open(answer(true));
        assert!(
            record_after_first_stop.is_none(),
            "the turn's first Stop clears the previous turn's refusal"
        );
        assert!(
            ops().contains("claude_stop_transient_closeout_refusal_cleared reason=turn_first_stop"),
            "{}",
            ops()
        );
    }

    /// `#stopquiescentrows` (agent-doc-bugs.md, 2026-11-13): the Stop hook
    /// refused six consecutive stops over two running workers with fresh
    /// heartbeats, and sdk-dev.md looped over operator-gated `🙋📥` rows. A
    /// heartbeat-fresh `🚧` and a recorded `🙋📥` end the turn and log
    /// `state=waiting_on_claims`; the rows stay live. Once the claim is gone
    /// the same `🚧` refuses again.
    #[test]
    fn claude_stop_ends_the_turn_over_fresh_workers_and_operator_rows() {
        let _claim_clock = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(
            agent_doc_queue_io::queue_claim::claim_clock_now_secs(),
        );
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let request = "subagent-operator-request-flagset";
        let content = format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Exchange\n\n\
<!-- agent:exchange patch=append -->\n\
[#{request}] subagent operator request\n\
- *kind:* question\n\
<!-- /agent:exchange -->\n\n\
## Todo\n\n\
<!-- agent:todo -->\n\
- [ ] [#{request}] Answer the blocking subagent question\n\
<!-- /agent:todo -->\n\n\
## Queue\n\n\
<!-- agent:queue -->\n\
- 🚧 do [#held]\n\
- 🙋📥 set the flag [#{request}]\n\
- ⏳ verify the release\n\
<!-- /agent:queue -->\n\n\
## Backlog\n\n\
<!-- agent:backlog -->\n\
- [ ] [#held] Pin the released gitlinks after the other sessions settle.\n\
<!-- /agent:backlog -->\n"
        );
        fs::write(&doc, &content).unwrap();
        init_git_repo(dir.path(), &doc);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "do [#held]", "subagent:held", 3600)
                .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#held]",
            "subagent:held",
            "worker:held",
            3600,
            claim.generation,
        )
        .unwrap();
        // The claim projection may have repainted the row; keep the fixture.
        fs::write(&doc, &content).unwrap();
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let no_supervisor =
            |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor;

        let quiet = apply_claude_stop_with_drain_readiness(&input, no_supervisor).unwrap();
        assert!(
            quiet.is_none(),
            "a fresh worker and a recorded operator row must not hold the turn: {:?}",
            quiet.map(|continuation| continuation.reason)
        );
        let ops =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            ops.contains(
                "claude_stop_transient_closeout_quiescent waiting_on_claims=1 operator_owned=1"
            ),
            "{ops}"
        );
        assert!(ops.contains("state=waiting_on_claims"), "{ops}");
        let after = fs::read_to_string(&doc).unwrap();
        assert!(after.contains("- 🚧 do [#held]"), "{after}");
        assert!(
            after.contains(&format!("- 🙋📥 set the flag [#{request}]")),
            "the operator row stays live: {after}"
        );

        // The worker claim is gone: the same visible `🚧` is a stale worker.
        agent_doc_queue_io::queue_claim::abandon(&doc, "do [#held]").unwrap();
        fs::write(&doc, &content).unwrap();
        complete_run(&doc);
        let refused = apply_claude_stop_with_drain_readiness(&input, no_supervisor)
            .unwrap()
            .expect("a 🚧 with no fresh claim still refuses");
        assert!(
            refused.reason.contains("normal closeout refused"),
            "{}",
            refused.reason
        );
        assert!(
            refused.reason.contains("🚧 do [#held]"),
            "{}",
            refused.reason
        );
        assert!(
            !refused.reason.contains("set the flag"),
            "{}",
            refused.reason
        );
    }

    /// `#heldloopstophook` (agent-doc-bugs.md, 2026-11-14): a `📥` head in a
    /// queue its control holds is not drainable, so the Stop hook allows the
    /// first Stop with no refusal (logged `queue_held=1 ... state=queue_held`).
    /// The same head with the hold lifted is due and still refuses.
    #[test]
    fn claude_stop_allows_a_held_queue_head_and_refuses_it_once_unheld() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let row = "- 📥 Watch https://github.com/btakita/agent-doc/issues for new issues. [#q-241aecb69d4f]\n";
        let queue_doc = |marker: &str| {
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Exchange\n\n\
<!-- agent:exchange patch=append -->\n\
Reported.\n\
<!-- /agent:exchange -->\n\n\
## Queue\n\n\
<!-- {marker} -->\n\
{row}\
<!-- /agent:queue -->\n"
            )
        };
        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let no_supervisor =
            |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor;
        let stop_over = |content: &str| {
            fs::write(&doc, content).unwrap();
            complete_run(&doc);
            invalidate_stop_document_cache();
            apply_claude_stop_with_drain_readiness(&input, no_supervisor).unwrap()
        };

        let held = queue_doc("agent:queue pause");
        fs::write(&doc, &held).unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        let quiet = stop_over(&held);
        assert!(
            quiet.is_none(),
            "a held queue's head must not hold the turn: {:?}",
            quiet.map(|continuation| continuation.reason)
        );
        let ops =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(ops.contains("queue_held=1"), "{ops}");
        assert!(ops.contains("state=queue_held"), "{ops}");

        let unheld = queue_doc("agent:queue");
        let refused = stop_over(&unheld).expect("an unheld pending head refuses");
        assert!(
            refused
                .reason
                .contains("a head that is still pending means the turn is not over"),
            "{}",
            refused.reason
        );
        assert!(
            refused.reason.contains("Watch https://github.com"),
            "{}",
            refused.reason
        );
    }

    /// `#humanfollowupowner` (haiven-dev sdk-dev.md, 2026-11-13): the Stop
    /// hook refused every stop over `📥 follow up on an action item` rows
    /// only a person can close. Once the reclassification tags the human-owned
    /// row `[operator-verify]` the turn may end over it (logged
    /// `awaiting_operator=1 ... state=waiting_on_operator`), even while a
    /// projection still paints `📥`; an agent-owned follow-up still refuses.
    #[test]
    fn claude_stop_waits_on_human_owned_followups_and_refuses_agent_ones() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let queue_doc = |rows: &str| {
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Exchange\n\n\
<!-- agent:exchange patch=append -->\n\
Reported.\n\
<!-- /agent:exchange -->\n\n\
## Queue\n\n\
<!-- agent:queue -->\n\
- ~~#adversarial-pr [#q-fc36a4bdbcd3]~~\n\
{rows}\
<!-- /agent:queue -->\n"
            )
        };
        let human = "- 📥 follow up on an action item from `q-fc36a4bdbcd3`: Approve and merge https://github.com/haiven-dev/haiven-sdk-godot/pull/9 with a merge commit (not squash or rebase). It is MERGEABLE and blocked only by REVIEW_REQUIRED. [#q-cbfe04f527a4]\n";
        let agent = "- 📥 follow up on an action item from `q-fc36a4bdbcd3`: Either change the Python requirement in `README.md` and `ci/package_release.py` from 3.9+ to 3.10+, or drop the `Path.write_text(newline=)` call that needs 3.10. This predates this PR. [#q-850420ff17e2]\n";
        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let no_supervisor =
            |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor;
        let stop_over = |content: &str| {
            fs::write(&doc, content).unwrap();
            complete_run(&doc);
            // Each stop is its own hook invocation; drop the memoized read.
            invalidate_stop_document_cache();
            apply_claude_stop_with_drain_readiness(&input, no_supervisor).unwrap()
        };

        // Before: the untagged human-owned row refuses the stop.
        let legacy = queue_doc(human);
        fs::write(&doc, &legacy).unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        let refused = stop_over(&legacy).expect("an untagged pending follow-up refuses");
        assert!(
            refused.reason.contains("Approve and merge"),
            "{}",
            refused.reason
        );

        // After the reclassification: the human-owned row waits on the operator.
        let (tagged, rows) =
            agent_doc_queue::followup_owner::reclassify_human_followup_rows(&legacy)
                .unwrap()
                .expect("the approval row is human-owned");
        assert_eq!(rows.len(), 1);
        assert!(
            tagged.contains("- 🙋 follow up on an action item"),
            "{tagged}"
        );
        let quiet = stop_over(&tagged);
        assert!(
            quiet.is_none(),
            "a human-owned follow-up must not hold the turn: {:?}",
            quiet.map(|continuation| continuation.reason)
        );
        // A projection that repaints `📥` over the tag keeps the turn ending.
        let repainted = tagged.replace("- 🙋 follow up", "- 📥 follow up");
        let quiet = stop_over(&repainted);
        assert!(
            quiet.is_none(),
            "a tagged pending row waits on the operator: {:?}",
            quiet.map(|continuation| continuation.reason)
        );
        let ops =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(ops.contains("awaiting_operator=1"), "{ops}");
        assert!(ops.contains("state=waiting_on_operator"), "{ops}");

        // An agent-owned follow-up beside it still refuses, and the refusal
        // never names the human-owned row.
        let mixed = format!(
            "{}{agent}",
            agent_doc_queue::followup_owner::reclassify_human_followup_rows(&queue_doc(human))
                .unwrap()
                .unwrap()
                .0
                .split("<!-- /agent:queue -->")
                .next()
                .unwrap()
        ) + "<!-- /agent:queue -->\n";
        assert!(
            agent_doc_queue::followup_owner::reclassify_human_followup_rows(&mixed)
                .unwrap()
                .is_none(),
            "the agent-owned row is not reclassified"
        );
        let refused = stop_over(&mixed).expect("an agent-owned pending follow-up refuses");
        assert!(
            !refused.reason.contains("Approve and merge"),
            "{}",
            refused.reason
        );
    }

    /// `#personrowselect` (haiven-dev `tasks/sdk/sdk-dev.md`, 2026-11-15):
    /// after the turn's response was committed, the Stop hook refused over
    /// a human follow-up row that preflight had selected as the turn's prompt
    /// and painted `🚧`, with "no heartbeat-fresh worker claim backs this
    /// row". A turn whose only live rows wait on a person ends with no
    /// refusal and logs `awaiting_operator=N state=waiting_on_operator`; a
    /// pending agent row still refuses, naming only itself.
    #[test]
    fn claude_stop_ends_a_turn_whose_only_rows_wait_on_a_person() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let queue_doc = |rows: &str| {
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Exchange\n\n\
<!-- agent:exchange patch=append -->\n\
Reported.\n\
<!-- /agent:exchange -->\n\n\
## Queue\n\n\
<!-- agent:queue -->\n\
- ~~#adversarial-pr [#q-fc36a4bdbcd3]~~\n\
{rows}\
<!-- /agent:queue -->\n"
            )
        };
        let person_rows = concat!(
            "- ### 🚧 follow up on an action item from `q-37985c4b3fac`: human (tmstorm): the CHANGES_REQUESTED review from 6879d6ed still stands. Only the reviewer can clear it. [operator-verify] [#q-4837c3f0fb56]\n",
            "- 📥 follow up on an action item from `q-f43eb22a9e5c`: operator: decide how #244 lands. [operator-verify] [#q-3a047c5ecd62]\n",
        );
        let agent_row = "- 📥 follow up on an action item from `q-976165e727f8`: agent: restack #278 onto #277's head. [#q-5de55e2dbf16]\n";
        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let no_supervisor =
            |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor;
        let stop_over = |content: &str| {
            fs::write(&doc, content).unwrap();
            complete_run(&doc);
            invalidate_stop_document_cache();
            apply_claude_stop_with_drain_readiness(&input, no_supervisor).unwrap()
        };

        let person_only = queue_doc(person_rows);
        fs::write(&doc, &person_only).unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        let quiet = stop_over(&person_only);
        assert!(
            quiet.is_none(),
            "rows only a person can advance must not hold the turn: {:?}",
            quiet.map(|continuation| continuation.reason)
        );
        // Each document's ops lines land in its session's log file.
        let ops = std::fs::read_dir(dir.path().join(".agent-doc/logs"))
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "log"))
                    .map(|entry| std::fs::read_to_string(entry.path()).unwrap_or_default())
                    .collect::<String>()
            })
            .unwrap_or_default();
        assert!(ops.contains("awaiting_operator=2"), "{ops}");
        assert!(ops.contains("state=waiting_on_operator"), "{ops}");

        let mixed = queue_doc(&format!("{person_rows}{agent_row}"));
        let refused = stop_over(&mixed).expect("a pending agent row still refuses");
        assert!(
            refused.reason.contains("agent: restack #278"),
            "{}",
            refused.reason
        );
        assert!(!refused.reason.contains("tmstorm"), "{}", refused.reason);
        assert!(
            !refused.reason.contains("decide how #244"),
            "{}",
            refused.reason
        );
    }

    #[test]
    fn claude_stop_rechecks_status_sync_once_at_the_final_boundary() {
        let dir = setup_project();
        let doc = write_status_sync_doc(&dir);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);

        let mut input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let response = apply_claude_stop(&input)
            .unwrap()
            .expect("first final boundary must re-evaluate status sync");
        assert!(
            response.reason.contains(FINAL_STATUS_SYNC_MARKER),
            "{}",
            response.reason
        );
        assert!(
            response
                .reason
                .contains("Keep the published release current"),
            "{}",
            response.reason
        );

        input.stop_hook_active = true;
        assert!(
            apply_claude_stop(&input).unwrap().is_none(),
            "recursive Stop must pass through even when the result stayed unchanged"
        );
    }

    /// `#queueclaim`: a head dispatched to a subagent is claimed. When every
    /// remaining head is claimed, the Stop hook must let the turn end quietly
    /// (no continuation) instead of re-entering for work already in flight;
    /// releasing the claim restores the continuation.
    #[test]
    fn claude_stop_does_not_reenter_for_claimed_heads() {
        // Both claims stay unacknowledged on purpose: "every head claimed" is a
        // quiet stop only inside the dispatch grace. Pin the claim clock so the
        // outcome does not depend on run speed (`#finalgrace`).
        let _claim_clock = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(
            agent_doc_queue_io::queue_claim::claim_clock_now_secs(),
        );
        let dir = setup_project();
        let doc = write_auto_queue_doc(
            &dir,
            &[
                "#gh-fix https://github.com/o/r/issues/109",
                "#gh-fix https://github.com/o/r/issues/110",
            ],
        );
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");
        complete_run(&doc);
        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let no_supervisor =
            |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor;

        // One head claimed: the continuation names the OTHER head.
        agent_doc_queue_io::queue_claim::claim(
            &doc,
            "#gh-fix https://github.com/o/r/issues/109",
            "subagent:gh109",
            3600,
        )
        .unwrap();
        let next = apply_claude_stop_with_drain_readiness(&input, no_supervisor)
            .unwrap()
            .expect("the unclaimed head still continues");
        assert!(next.reason.contains("issues/110"), "{}", next.reason);
        assert!(!next.reason.contains("issues/109"), "{}", next.reason);

        // Every head claimed: quiet stop, no continuation, no block.
        complete_run(&doc);
        agent_doc_queue_io::queue_claim::claim(
            &doc,
            "#gh-fix https://github.com/o/r/issues/110",
            "subagent:gh110",
            3600,
        )
        .unwrap();
        assert!(
            apply_claude_stop_with_drain_readiness(&input, no_supervisor)
                .unwrap()
                .is_none(),
            "all heads claimed: the turn must end quietly"
        );
        let ops =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(ops.contains("state=waiting_on_claims"), "{ops}");

        // Releasing a claim restores drainability.
        complete_run(&doc);
        agent_doc_queue_io::queue_claim::release(&doc, "#gh-fix https://github.com/o/r/issues/109")
            .unwrap();
        let resumed = apply_claude_stop_with_drain_readiness(&input, no_supervisor)
            .unwrap()
            .expect("a released head is drainable again");
        assert!(resumed.reason.contains("issues/109"), "{}", resumed.reason);
    }

    #[test]
    fn claude_stop_blocks_an_overdue_claim_without_worker_acknowledgement() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["#subagents do [#gh301]"]);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "#gh301", "subagent:gh301", 600).unwrap();

        let blocked = claimed_heads_stop_continuation_at(&doc, claim.claimed_at_secs + 10, 10)
            .unwrap()
            .expect("an overdue unstarted claim must block Stop");
        assert!(
            blocked.reason.contains("coordinator obligation"),
            "{}",
            blocked.reason
        );
        assert!(blocked.reason.contains("queue start"), "{}", blocked.reason);
        assert!(
            blocked.reason.contains("--worker-id <worker-id>"),
            "{}",
            blocked.reason,
        );
        assert!(
            blocked.reason.contains("queue release"),
            "{}",
            blocked.reason
        );
        assert!(blocked.reason.contains("--requeue"), "{}", blocked.reason);

        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "#gh301",
            "subagent:gh301",
            "worker:gh301",
            600,
            claim.generation,
        )
        .unwrap();
        assert!(
            claimed_heads_stop_continuation_at(&doc, claim.claimed_at_secs + 100, 10)
                .unwrap()
                .is_none(),
            "a worker-bound claim remains a quiet in-flight wait"
        );
    }

    /// `#reportedwritebackdebt`: a worker reported on a queue with no
    /// continuation marker (a `subagents` run queue) after the coordinator's
    /// cycle committed. The Claude Stop hook used to see only the status-sync
    /// checkpoint and let the turn end with the `☑️` row and its uncommitted
    /// completion cell (2026-10-28, `subagent:statussync`). It now holds the
    /// final answer once and names the closeout that strikes the row.
    #[test]
    fn claude_stop_holds_once_for_a_reported_but_unpersisted_worker_result() {
        let _claim_clock = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(
            agent_doc_queue_io::queue_claim::claim_clock_now_secs(),
        );
        let dir = setup_project();
        let doc = write_claimed_subagent_queue_doc(&dir, "Dispatched `do [#held]`.");
        init_git_repo(dir.path(), &doc);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "do [#held]", "subagent:held", 3600)
                .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#held]",
            "subagent:held",
            "worker:held",
            3600,
            claim.generation,
        )
        .unwrap();
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let mut input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let no_supervisor =
            |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor;

        // A running worker is in flight, not debt: the turn ends quietly.
        assert!(
            apply_claude_stop_with_drain_readiness(&input, no_supervisor)
                .unwrap()
                .is_none(),
            "a running worker must not hold the coordinator's final answer"
        );

        agent_doc_queue_io::queue_claim::report_attempt(&doc, "do [#held]", Some(claim.generation))
            .unwrap();
        let held = apply_claude_stop_with_drain_readiness(&input, no_supervisor)
            .unwrap()
            .expect("a reported, unpersisted worker result must hold the final answer once");
        assert!(
            held.reason.starts_with(REPORTED_WRITEBACK_MARKER),
            "{}",
            held.reason
        );
        assert!(held.reason.contains("subagent:held"), "{}", held.reason);
        assert!(held.reason.contains("--done held"), "{}", held.reason);
        assert!(held.reason.contains("queue release"), "{}", held.reason);
        assert!(
            held.reason
                .contains(&format!("--generation {}", claim.generation)),
            "{}",
            held.reason
        );
        assert!(held.reason.contains("do NOT re-claim"), "{}", held.reason);
        // `#repositoryreportcell`: this fixture has no completion cell, so the
        // reminder must not describe one sitting in `agent:exchange`.
        assert!(
            held.reason
                .contains("The document does not record its result")
                && held
                    .reason
                    .contains("no `### Re: Subagent completed` cell for this attempt"),
            "{}",
            held.reason
        );
        assert!(
            !held.reason.contains("cell sits") && !held.reason.contains("is in this document"),
            "{}",
            held.reason
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("claude_stop_reported_writeback_unpersisted rows=1 held=1 released=0"),
            "{ops}"
        );
        assert!(ops.contains("result_recorded=0"), "{ops}");

        // This fixture's row has no visible `☑️`, so the transient hold does
        // not apply. A painted `☑️` that the binary cannot strike stays open.
        input.stop_hook_active = true;
        assert!(
            apply_claude_stop_with_drain_readiness(&input, no_supervisor)
                .unwrap()
                .is_none(),
            "the reminder is shown once per stop when the row is not visibly reported"
        );
    }

    /// A visible `☑️` whose response was never captured is not mechanical.
    /// The row stays live, and a recursive Stop does not end the turn.
    #[test]
    fn claude_stop_keeps_a_visible_reported_row_from_ending_the_turn() {
        let _claim_clock = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(
            agent_doc_queue_io::queue_claim::claim_clock_now_secs(),
        );
        let dir = setup_project();
        let doc = write_claimed_subagent_queue_doc(&dir, "Waiting on the reported row.");
        init_git_repo(dir.path(), &doc);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "do [#held]", "subagent:held", 3600)
                .unwrap();
        let started = agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#held]",
            "subagent:held",
            "worker:held",
            3600,
            claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::queue_lineage::record_prose_only(&doc, &started, "prose result")
            .unwrap();
        agent_doc_queue_io::queue_claim::report_attempt(&doc, "do [#held]", Some(claim.generation))
            .unwrap();
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let current = fs::read_to_string(&doc)
            .unwrap()
            .replace("- do [#held]", "- ☑️ do [#held]");
        fs::write(&doc, &current).unwrap();
        invalidate_stop_document_cache();
        let mut input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let no_supervisor =
            |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor;
        let first = apply_claude_stop_with_drain_readiness(&input, no_supervisor)
            .unwrap()
            .expect("a visible reported row holds the first stop");
        assert!(
            first.reason.contains("☑️") || first.reason.contains("do [#held]"),
            "{}",
            first.reason
        );
        input.stop_hook_active = true;
        let again = apply_claude_stop_with_drain_readiness(&input, no_supervisor)
            .unwrap()
            .expect("a recursive stop does not end on a visible ☑️");
        assert!(
            again.reason.contains("do [#held]") || again.reason.contains("☑️"),
            "{}",
            again.reason
        );
        let updated = fs::read_to_string(&doc).unwrap();
        assert!(updated.contains("- ☑️ do [#held]"), "{updated}");
        assert!(
            !updated.contains("~~do [#held]~~") && !updated.contains("~~☑️"),
            "{updated}"
        );
        let third = apply_claude_stop_with_drain_readiness(&input, no_supervisor)
            .unwrap()
            .expect("the same visible ☑️ keeps the next stop open");
        assert!(
            third.reason.contains("do [#held]") || third.reason.contains("☑️"),
            "{}",
            third.reason
        );
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("state=reported_open"), "{log}");
        assert!(!log.contains("state=unchanged_debts"), "{log}");
    }

    /// A prose `☑️` whose response was captured is struck, with that response
    /// written, before the turn is allowed to end.
    #[test]
    fn claude_stop_observes_a_mechanical_reported_row_without_reconciling_it() {
        let _claim_clock = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(
            agent_doc_queue_io::queue_claim::claim_clock_now_secs(),
        );
        let dir = setup_project();
        let prompt = "review the pull request";
        let doc = dir.path().join("task.md");
        let content = format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Exchange\n\n\
<!-- agent:exchange patch=append -->\n\
### Re: recovered response\n\n\
Waiting on the reported row.\n\
<!-- /agent:exchange -->\n\n\
## Queue\n\n\
<!-- agent:queue -->\n\
- {prompt}\n\
<!-- /agent:queue -->\n"
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, prompt, "subagent:review", 3600).unwrap();
        let started = agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            prompt,
            "subagent:review",
            "worker:review",
            3600,
            claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::queue_lineage::record_prose_only(&doc, &started, "prose result")
            .unwrap();
        agent_doc_queue_io::claim_release_receipt::capture_response_for_attempt(
            &doc,
            prompt,
            started.generation,
            "The discussion is already resolved.",
        )
        .unwrap();
        agent_doc_queue_io::queue_claim::report_attempt(&doc, prompt, Some(claim.generation))
            .unwrap();
        agent_doc_queue_io::queue_cmd::project_claim_runtime_state_with_effects(
            &StopQueueCommandEffects,
            &doc,
            None,
        )
        .unwrap();
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        invalidate_stop_document_cache();
        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let no_supervisor =
            |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor;
        let held = apply_claude_stop_with_drain_readiness(&input, no_supervisor).unwrap();
        let updated_now = fs::read_to_string(&doc).unwrap();
        assert!(
            held.is_some(),
            "Stop is a bounded status gate while the route-owned supervisor reconciles the row\nheld={held:?}\n{updated_now}"
        );
        assert!(
            !updated_now.contains("The discussion is already resolved."),
            "Stop must not restore or reconcile response text: {updated_now}"
        );
        assert!(
            !updated_now.contains("### Re: Subagent completed"),
            "{updated_now}"
        );
        assert!(updated_now.contains('☑'), "{updated_now}");
    }

    /// A painted `☑️` with no claim is not consumed, and the turn stays open.
    #[test]
    fn claude_stop_does_not_strike_a_checkmark_that_has_no_claim() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        fs::write(
            &doc,
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Queue\n\n\
<!-- agent:queue -->\n\
- ☑️ still reported\n\
<!-- /agent:queue -->\n",
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        invalidate_stop_document_cache();
        let input = |stop_hook_active: bool| ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let first = apply_claude_stop(&input(false))
            .unwrap()
            .expect("a visible checkmark with no claim holds the turn");
        assert!(first.reason.contains("☑️"), "{}", first.reason);
        let again = apply_claude_stop(&input(true))
            .unwrap()
            .expect("a recursive stop does not end on a visible checkmark");
        assert!(again.reason.contains("still reported"), "{}", again.reason);
        let updated = fs::read_to_string(&doc).unwrap();
        assert!(updated.contains("- ☑️ still reported"), "{updated}");
        assert!(!updated.contains("~~"), "{updated}");
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("state=reported_open"), "{log}");
    }

    #[test]
    fn claude_stop_never_allows_terminal_success_for_recovered_loss_debt() {
        let dir = setup_project();
        let doc = write_claimed_subagent_queue_doc(&dir, "Recovered-loss fixture.");
        let (_, claimed) = agent_doc_queue_io::queue_claim::claim(
            &doc,
            "do [#held]",
            "subagent:recovered-loss",
            3600,
        )
        .unwrap();
        let running = agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#held]",
            "subagent:recovered-loss",
            "worker-recovered-loss",
            3600,
            claimed.generation,
        )
        .unwrap();
        agent_doc_queue_io::queue_claim::abandon_attempt(
            &doc,
            "do [#held]",
            Some(claimed.generation),
        )
        .unwrap();
        let cell = agent_doc_document::subagent_completion::cell_with_response(
            &running.owner,
            &running.item_text,
            &agent_doc_queue_io::queue_claim::completion_feedback_key(&running).unwrap(),
            "Exact recovered response.",
        )
        .unwrap();
        let current = fs::read_to_string(&doc).unwrap();
        let current = current.replace(
            "<!-- /agent:exchange -->",
            &format!("{cell}\n<!-- /agent:exchange -->"),
        );
        fs::write(&doc, &current).unwrap();
        assert_eq!(
            agent_doc_queue_io::queue_claim::reconcile_completion_evidence(&doc, &current).unwrap(),
            1
        );

        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: true,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let held = claude_reported_writeback_continuation(&input, &doc)
            .expect("recursive Stop must still refuse unresolved recovered-loss debt");
        assert!(held.reason.contains("recovered_after_loss=true"));
        assert!(held.reason.contains("urgent, nonterminal"));
    }

    /// `#reportedrelease`: `queue release` after a report keeps the row open
    /// and records a receipt. That is still unpersisted work, so the reminder
    /// names the released owner and the persist-now closeout.
    #[test]
    fn claude_stop_holds_once_for_a_released_reported_row_left_open() {
        let dir = setup_project();
        let doc = write_claimed_subagent_queue_doc(&dir, "Dispatched `do [#held]`.");
        init_git_repo(dir.path(), &doc);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "do [#held]", "subagent:held", 3600)
                .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#held]",
            "subagent:held",
            "worker:held",
            3600,
            claim.generation,
        )
        .unwrap();
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        agent_doc_queue_io::claim_release_receipt::capture_response_for_attempt(
            &doc,
            "do [#held]",
            claim.generation,
            "The worker completed the held queue item.",
        )
        .unwrap();
        agent_doc_queue_io::claim_release_receipt::release(
            &doc,
            "do [#held]",
            agent_doc_queue_io::claim_release_receipt::ReleaseKind::Reported,
        )
        .unwrap()
        .expect("the worker's claim is released");

        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let held = apply_claude_stop_with_drain_readiness(&input, |_: &Path| {
            agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor
        })
        .unwrap()
        .expect("a released reported row that is still open must hold the final answer");
        assert!(
            held.reason.starts_with(REPORTED_WRITEBACK_MARKER),
            "{}",
            held.reason
        );
        assert!(
            held.reason
                .contains("subagent:held already reported and its claim was released"),
            "{}",
            held.reason
        );
        assert!(held.reason.contains("--done held"), "{}", held.reason);
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("claude_stop_reported_writeback_unpersisted rows=1 held=0 released=1"),
            "{ops}"
        );

        // `#reportedwritebackloop`: the next Stop of the same session with the
        // identical debt set does not re-emit the reminder; the result's
        // location is named instead of "only in your context".
        assert!(
            !held.reason.contains("only in your context"),
            "{}",
            held.reason
        );
        assert!(
            held.reason.contains("recovered_response"),
            "{}",
            held.reason
        );
        assert!(
            apply_claude_stop_with_drain_readiness(&input, |_: &Path| {
                agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor
            })
            .unwrap()
            .is_none(),
            "an identical reminder must not loop across stops of one session"
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains(
                "claude_stop_reported_writeback_skipped rows=1 reason=already_reminded_this_session"
            ),
            "{ops}"
        );
        // A new harness session (a /clear or harness switch) is reminded again.
        let fresh = ClaudeStopInput {
            session_id: "fresh-session".to_string(),
            ..input
        };
        // `#reportedwritebackrefusal`: while preflight forbids document writes
        // (a retained document write is pending) no closeout can land, so the
        // gate must not demand one.
        let another = ClaudeStopInput {
            session_id: "refused-session".to_string(),
            ..fresh.clone()
        };
        assert!(
            claude_reported_writeback_continuation_with(&another, &doc, |_| true).is_none(),
            "a refused-admission turn must not be ordered to write a closeout"
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("reason=retained_document_write_pending"),
            "{ops}"
        );
        assert!(
            claude_reported_writeback_continuation(&fresh, &doc).is_some(),
            "a different session must still be told about the open debt"
        );
    }

    /// `#reportedhookintegrationwait` (2026-11-04, tasks/agent-doc/agent-doc-bugs.md):
    /// a released row whose lineage is `committed` with no `integrated` proof,
    /// and whose worker result already sits in `agent:exchange`, is waiting on
    /// integration, not on a persist. The reminder used to say the document had
    /// not recorded the result and demand the closeout that `queue consume`
    /// correctly refuses ("is not integrated"). It now names the integration
    /// step and forbids re-persisting the result.
    #[test]
    fn claude_stop_names_integration_for_a_released_row_whose_result_is_recorded() {
        let dir = setup_project();
        let doc = write_claimed_subagent_queue_doc(&dir, "Dispatched `do [#held]`.");
        init_git_repo(dir.path(), &doc);
        let head = String::from_utf8(
            ProcessCommand::new("git")
                .current_dir(dir.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "do [#held]", "subagent:held", 3600)
                .unwrap();
        let running = agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#held]",
            "subagent:held",
            "worker:held",
            3600,
            claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::queue_lineage::record(
            &doc,
            "do [#held]",
            claim.generation,
            agent_doc_queue_io::queue_lineage::RecordRequest {
                kind: agent_doc_queue_io::queue_lineage::QueueLineageEventKind::Committed,
                source_repo_path: Some(dir.path().to_path_buf()),
                sink_repo_path: Some(dir.path().to_path_buf()),
                source_sha: Some(head.clone()),
                sink_ref: Some("HEAD".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let response = "Fixed the held item on its side branch.";
        agent_doc_queue_io::claim_release_receipt::capture_response_for_attempt(
            &doc,
            "do [#held]",
            claim.generation,
            response,
        )
        .unwrap();
        agent_doc_queue_io::claim_release_receipt::release(
            &doc,
            "do [#held]",
            agent_doc_queue_io::claim_release_receipt::ReleaseKind::Reported,
        )
        .unwrap()
        .expect("the worker's claim is released");
        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };

        // Control: the result is NOT in the document yet. The persist reminder
        // stays, and now also says the strike waits on integration.
        let unrecorded = claude_reported_writeback_continuation_with(&input, &doc, |_| false)
            .expect("an unpersisted released row holds the final answer");
        assert!(
            unrecorded
                .reason
                .contains("subagent:held already reported and its claim was released"),
            "{}",
            unrecorded.reason
        );
        assert!(
            unrecorded.reason.contains("not integrated yet"),
            "{}",
            unrecorded.reason
        );

        // The coordinator's committed response carries the worker's result.
        let cell = agent_doc_document::subagent_completion::cell_with_response(
            &running.owner,
            &running.item_text,
            &agent_doc_queue_io::queue_claim::completion_feedback_key(&running).unwrap(),
            response,
        )
        .unwrap();
        let current = fs::read_to_string(&doc).unwrap().replace(
            "<!-- /agent:exchange -->",
            &format!("{cell}\n<!-- /agent:exchange -->"),
        );
        fs::write(&doc, &current).unwrap();
        invalidate_stop_document_cache();
        let fresh = ClaudeStopInput {
            session_id: "recorded-session".to_string(),
            ..input
        };
        let held = claude_reported_writeback_continuation_with(&fresh, &doc, |_| false)
            .expect("an un-integrated row still owes its integration step");
        assert!(
            held.reason.starts_with(REPORTED_WRITEBACK_MARKER),
            "{}",
            held.reason
        );
        assert!(
            !held.reason.contains("has not recorded"),
            "a recorded result must not be reported as unrecorded: {}",
            held.reason
        );
        assert!(
            !held.reason.contains("Persist that worker's result"),
            "{}",
            held.reason
        );
        assert!(held.reason.contains("already recorded"), "{}", held.reason);
        assert!(held.reason.contains("integration_proof"), "{}", held.reason);
        assert!(held.reason.contains("Next: `"), "{}", held.reason);
        assert!(held.reason.contains(&head), "{}", held.reason);
        assert!(held.reason.contains("do NOT re-persist"), "{}", held.reason);
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops.contains("awaiting_integration=1"), "{ops}");

        // `#choicelesscloseout`: this fixture's closeout is integration proof
        // with no decision, so an open copy of its request id is residue. The
        // strike-or-integrate reminder stays; the todo is not an operator wait.
        let request_id = agent_doc_queue::reported_closeout::operator_request_id(&running);
        let waiting = fs::read_to_string(&doc).unwrap().replace(
            "## Queue\n",
            &format!(
                "## Todo\n\n<!-- agent:todo -->\n- [ ] [#{request_id}] The integration_proof closeout cannot proceed.\n<!-- /agent:todo -->\n\n## Queue\n"
            ),
        );
        fs::write(&doc, &waiting).unwrap();
        invalidate_stop_document_cache();
        let residue = ClaudeStopInput {
            session_id: "choiceless-closeout-session".to_string(),
            ..fresh
        };
        let still_due = claude_reported_writeback_continuation_with(&residue, &doc, |_| false)
            .expect("a choiceless closeout todo does not suppress the integration reminder");
        assert!(
            still_due.reason.contains("not integrated yet") || still_due.reason.contains("Next: `"),
            "{}",
            still_due.reason
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !ops.contains("claude_stop_reported_writeback_awaiting_operator"),
            "{ops}"
        );
    }

    /// `#repositoryreportcell` (2026-11-04, tasks/agent-doc/agent-doc-bugs.md):
    /// the reminder for a held `Reported` claim said its `### Re: Subagent
    /// completed` cell "sits in `agent:exchange`, uncommitted" whenever the
    /// row landed in the persist half, which for repository work is exactly
    /// when the document holds NO cell for the attempt. Every held row now
    /// states what the document actually holds: an absent cell is named
    /// absent, and a present one routes the repository row to its integration
    /// step without asking to re-persist the result.
    #[test]
    fn claude_stop_held_reported_row_names_the_completion_cell_only_when_present() {
        let dir = setup_project();
        let doc = write_claimed_subagent_queue_doc(&dir, "Dispatched `do [#held]`.");
        init_git_repo(dir.path(), &doc);
        let head = String::from_utf8(
            ProcessCommand::new("git")
                .current_dir(dir.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "do [#held]", "subagent:held", 3600)
                .unwrap();
        let running = agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#held]",
            "subagent:held",
            "worker:held",
            3600,
            claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::queue_lineage::record(
            &doc,
            "do [#held]",
            claim.generation,
            agent_doc_queue_io::queue_lineage::RecordRequest {
                kind: agent_doc_queue_io::queue_lineage::QueueLineageEventKind::Committed,
                source_repo_path: Some(dir.path().to_path_buf()),
                sink_repo_path: Some(dir.path().to_path_buf()),
                source_sha: Some(head.clone()),
                sink_ref: Some("HEAD".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let response = "Fixed the held item on fix/held; branch pushed.";
        agent_doc_queue_io::claim_release_receipt::capture_response_for_attempt(
            &doc,
            "do [#held]",
            claim.generation,
            response,
        )
        .unwrap();
        agent_doc_queue_io::queue_claim::report_attempt(&doc, "do [#held]", Some(claim.generation))
            .unwrap();
        let input = |session: &str| ClaudeStopInput {
            session_id: session.to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };

        // No cell in the document: name it absent and keep the integration wait.
        let absent = claude_reported_writeback_continuation_with(&input("absent"), &doc, |_| false)
            .expect("a reported repository row with no recorded result holds the final answer");
        assert!(
            absent
                .reason
                .contains("The document does not record its result")
                && absent
                    .reason
                    .contains("no `### Re: Subagent completed` cell for this attempt"),
            "{}",
            absent.reason
        );
        assert!(
            !absent.reason.contains("cell sits") && !absent.reason.contains("uncommitted)"),
            "an absent cell must never be described as sitting in agent:exchange: {}",
            absent.reason
        );
        assert!(
            absent.reason.contains("not integrated yet"),
            "{}",
            absent.reason
        );
        assert!(absent.reason.contains("--generation"), "{}", absent.reason);

        // The binary-owned cell `queue report-complete` writes for this attempt.
        let cell = agent_doc_document::subagent_completion::cell_with_response(
            &running.owner,
            &running.item_text,
            &agent_doc_queue_io::queue_claim::completion_feedback_key(&running).unwrap(),
            response,
        )
        .unwrap();
        let without_cell = fs::read_to_string(&doc).unwrap();
        fs::write(
            &doc,
            without_cell.replace(
                "<!-- /agent:exchange -->",
                &format!("{cell}\n<!-- /agent:exchange -->"),
            ),
        )
        .unwrap();
        invalidate_stop_document_cache();
        let present =
            claude_reported_writeback_continuation_with(&input("present"), &doc, |_| false)
                .expect("an un-integrated row still owes its integration step");
        assert!(
            present.reason.contains("already recorded"),
            "{}",
            present.reason
        );
        assert!(
            present.reason.contains("do NOT re-persist"),
            "{}",
            present.reason
        );
        assert!(
            !present.reason.contains("does not record") && !present.reason.contains("cell sits"),
            "{}",
            present.reason
        );
    }

    /// `#repositoryreportcell`: a held `Reported` row with no repository debt
    /// whose completion cell IS in the document is told the result is recorded
    /// and only the strike remains, never that the document lacks it.
    #[test]
    fn claude_stop_held_reported_row_with_its_cell_asks_only_for_the_strike() {
        let dir = setup_project();
        let doc = write_claimed_subagent_queue_doc(&dir, "Dispatched `do [#held]`.");
        init_git_repo(dir.path(), &doc);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "do [#held]", "subagent:held", 3600)
                .unwrap();
        let running = agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#held]",
            "subagent:held",
            "worker:held",
            3600,
            claim.generation,
        )
        .unwrap();
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        agent_doc_queue_io::queue_claim::report_attempt(&doc, "do [#held]", Some(claim.generation))
            .unwrap();
        let cell = agent_doc_document::subagent_completion::cell_with_response(
            &running.owner,
            &running.item_text,
            &agent_doc_queue_io::queue_claim::completion_feedback_key(&running).unwrap(),
            "Answered the held question; no repository change.",
        )
        .unwrap();
        let current = fs::read_to_string(&doc).unwrap().replace(
            "<!-- /agent:exchange -->",
            &format!("{cell}\n<!-- /agent:exchange -->"),
        );
        fs::write(&doc, &current).unwrap();
        invalidate_stop_document_cache();
        let input = ClaudeStopInput {
            session_id: "recorded-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let recorded = claude_reported_writeback_continuation_with(&input, &doc, |_| false)
            .expect("a recorded result whose row is unstruck holds the final answer");
        assert!(
            recorded.reason.starts_with(REPORTED_WRITEBACK_MARKER),
            "{}",
            recorded.reason
        );
        assert!(
            recorded.reason.contains("Its result is recorded")
                && recorded.reason.contains(
                    "cell that `queue report-complete` wrote is in this document's `agent:exchange`"
                ),
            "{}",
            recorded.reason
        );
        assert!(
            recorded.reason.contains("only the strike is missing"),
            "{}",
            recorded.reason
        );
        assert!(
            !recorded.reason.contains("has not recorded")
                && !recorded.reason.contains("does not record"),
            "{}",
            recorded.reason
        );
        assert!(
            recorded.reason.contains("--done held"),
            "{}",
            recorded.reason
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops.contains("result_recorded=1"), "{ops}");

        // This attempt recorded no prose-only or repository receipt, so its
        // closeout still has a decision. An open request for that decision is
        // the `🙋` wait (`#questionsneverblock`).
        let request_id = agent_doc_queue::reported_closeout::operator_request_id(&running);
        let waiting = fs::read_to_string(&doc).unwrap().replace(
            "## Queue\n",
            &format!(
                "## Todo\n\n<!-- agent:todo -->\n- [ ] [#{request_id}] Did the attempt change a repository? (choices: repository_work, prose_only)\n<!-- /agent:todo -->\n\n## Queue\n"
            ),
        );
        fs::write(&doc, &waiting).unwrap();
        invalidate_stop_document_cache();
        let answered_elsewhere = ClaudeStopInput {
            session_id: "awaiting-operator-session".to_string(),
            ..input
        };
        assert!(
            claude_reported_writeback_continuation_with(&answered_elsewhere, &doc, |_| false)
                .is_none(),
            "an open decision request is the wait, not coordinator debt"
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("claude_stop_reported_writeback_awaiting_operator rows=1"),
            "{ops}"
        );
    }

    /// `#choicelesscloseout`: a prose-only reported row whose result is already
    /// recorded still owes its strike. An open "cannot proceed" todo from an
    /// older choiceless packet does not suppress that reminder.
    #[test]
    fn claude_stop_prose_closeout_todo_does_not_suppress_the_strike() {
        let dir = setup_project();
        let doc = write_claimed_subagent_queue_doc(&dir, "Dispatched `do [#held]`.");
        init_git_repo(dir.path(), &doc);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, "do [#held]", "subagent:held", 3600)
                .unwrap();
        let running = agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#held]",
            "subagent:held",
            "worker:held",
            3600,
            claim.generation,
        )
        .unwrap();
        agent_doc_queue_io::queue_lineage::record_prose_only(&doc, &running, "prose result")
            .unwrap();
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        agent_doc_queue_io::queue_claim::report_attempt(&doc, "do [#held]", Some(claim.generation))
            .unwrap();
        let cell = agent_doc_document::subagent_completion::cell_with_response(
            &running.owner,
            &running.item_text,
            &agent_doc_queue_io::queue_claim::completion_feedback_key(&running).unwrap(),
            "Answered the held question; no repository change.",
        )
        .unwrap();
        let request_id = agent_doc_queue::reported_closeout::operator_request_id(&running);
        let current = fs::read_to_string(&doc).unwrap().replace(
            "<!-- /agent:exchange -->",
            &format!("{cell}\n<!-- /agent:exchange -->"),
        );
        let current = current.replace(
            "## Queue\n",
            &format!(
                "## Todo\n\n<!-- agent:todo -->\n- [ ] [#{request_id}] The prose_consume closeout cannot proceed.\n<!-- /agent:todo -->\n\n## Queue\n"
            ),
        );
        fs::write(&doc, &current).unwrap();
        invalidate_stop_document_cache();
        let input = ClaudeStopInput {
            session_id: "prose-choiceless-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let recorded = claude_reported_writeback_continuation_with(&input, &doc, |_| false)
            .expect("a prose closeout still owes its strike");
        assert!(
            recorded.reason.contains("only the strike is missing")
                || recorded.reason.contains("--done held")
                || recorded.reason.contains("queue consume"),
            "{}",
            recorded.reason
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !ops.contains("claude_stop_reported_writeback_awaiting_operator"),
            "{ops}"
        );
    }

    /// `#stopneedsclosedcycle`: the marker is document-level and outlives the
    /// cycle that wrote it, so a clean closeout's marker used to satisfy the
    /// "completed cycle" gate for a LATER turn whose write was still retained.
    /// The hook then forbade the final answer and named a head the failed turn
    /// had already answered and reaped in authority — the disk mirror the head
    /// is read from is precisely what a retained write has not updated. Seen on
    /// tasks/agent-doc/agent-doc-bugs.md and tasks/software/lazily.md the same
    /// day. A failed closeout heads SKILL.md's exhaustive skip list, so an open
    /// cycle must beat the marker.
    #[test]
    fn claude_stop_does_not_loop_a_cycle_whose_write_is_still_retained() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["fix the next queue item"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        // An earlier clean closeout leaves the marker behind.
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");
        assert!(
            apply_claude_stop(&ClaudeStopInput {
                session_id: "codex-session".to_string(),
                cwd: dir.path().display().to_string(),
                stop_hook_active: false,
                transcript_path: None,
                reason: None,
                subagent_type: None,
            })
            .unwrap()
            .is_some(),
            "a closed cycle with a marker must still drive the loop"
        );

        // This turn captures a response and never reaches a write/commit —
        // exactly the `session-check INTERRUPTED ... response_captured` state.
        let original = std::fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(&original),
            Some(&original),
            "response-sha",
            None,
        )
        .unwrap();

        assert!(
            apply_claude_stop(&ClaudeStopInput {
                session_id: "codex-session".to_string(),
                cwd: dir.path().display().to_string(),
                stop_hook_active: false,
                transcript_path: None,
                reason: None,
                subagent_type: None,
            })
            .unwrap()
            .is_none(),
            "a retained write is a failed closeout: the agent must be free to report it"
        );
    }

    /// `#stopneedsclosedcycle`: the same retained write with preflight's `🚧`
    /// still on the head. The glyph is the disk mirror the write has not
    /// updated. Refusing it would hide the failed closeout. `PreflightStarted`
    /// still refuses, and a later Stop on the captured cycle still allows.
    #[test]
    fn claude_stop_retained_write_with_running_glyph_still_allows_the_report() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["🚧 fix the next queue item"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");

        let original = std::fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let preflight = apply_claude_stop(&input)
            .unwrap()
            .expect("PreflightStarted with a visible 🚧 keeps the turn open");
        assert!(
            preflight.reason.contains("normal closeout refused"),
            "{}",
            preflight.reason
        );
        assert!(
            preflight.reason.contains("🚧 fix the next queue item"),
            "{}",
            preflight.reason
        );

        let ops_before =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(&original),
            Some(&original),
            "response-sha",
            None,
        )
        .unwrap();
        assert!(
            apply_claude_stop(&input).unwrap().is_none(),
            "a retained write with a 🚧 head must let the agent report the failed closeout"
        );
        let mut recursive = input;
        recursive.stop_hook_active = true;
        assert!(
            apply_claude_stop(&recursive).unwrap().is_none(),
            "a later Stop on the same retained write must still allow the report"
        );
        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        let suffix = ops.strip_prefix(&ops_before).unwrap_or(&ops);
        assert!(
            suffix.contains(
                "claude_stop_queue_continuation_skipped reason=cycle_open action=allow_final_answer"
            ),
            "{suffix}"
        );
        assert!(
            !suffix.contains("action=block_final_answer"),
            "a retained false 🚧 must not reach the transient refusal: {suffix}"
        );
    }

    /// `#stopneedsclosedcycle`: an open cycle past `PreflightStarted` still
    /// allows a retained false `🚧`, but a live `☑️`, `📥`, or `⚠️🚧`
    /// reaches the transient gate. A bare `☑️` used to end the turn
    /// (`reason=cycle_open action=allow_final_answer`) before the response
    /// child was grafted and the row struck. A retained `🚧` beside one of
    /// those holds does not restore the allow.
    #[test]
    fn claude_stop_open_cycle_refuses_live_hold_markers() {
        let refuse = |prompts: &[&str], row: &str| {
            let dir = setup_project();
            let doc = write_auto_queue_doc(&dir, prompts);
            init_git_repo(dir.path(), &doc);
            track_doc(&dir, &doc, "");
            let original = std::fs::read_to_string(&doc).unwrap();
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original))
                .unwrap();
            agent_doc_cycle_state_io::mark_response_captured(
                &doc,
                "response_captured",
                Some(&original),
                Some(&original),
                "response-sha",
                None,
            )
            .unwrap();
            let held = apply_claude_stop(&ClaudeStopInput {
                session_id: "codex-session".to_string(),
                cwd: dir.path().display().to_string(),
                stop_hook_active: false,
                transcript_path: None,
                reason: None,
                subagent_type: None,
            })
            .unwrap()
            .unwrap_or_else(|| panic!("a live {row} must keep the open cycle from ending"));
            assert!(
                held.reason.contains("normal closeout refused"),
                "{row}: {}",
                held.reason
            );
            assert!(held.reason.contains(row), "{row}: {}", held.reason);
            let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
            assert!(
                ops.contains("claude_stop_transient_closeout")
                    && ops.contains("action=block_final_answer"),
                "{row}: {ops}"
            );
            assert!(
                !ops.contains(
                    "claude_stop_queue_continuation_skipped reason=cycle_open action=allow_final_answer"
                ),
                "{row}: {ops}"
            );
        };
        refuse(
            &["☑️ graft the response child"],
            "☑️ graft the response child",
        );
        refuse(&["📥 still pending"], "📥 still pending");
        refuse(&["⚠️🚧 lost the worker"], "⚠️🚧 lost the worker");
        refuse(
            &["🚧 retained false glyph", "☑️ graft the response child"],
            "☑️ graft the response child",
        );
    }

    /// Complete one run against `doc`, producing a fresh committed cycle id.
    fn complete_run(doc: &std::path::Path) -> String {
        let content = std::fs::read_to_string(doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(doc, Some(&content), Some(&content)).unwrap();
        agent_doc_capture_io::capture_response_with_current_content(
            doc,
            "fixture response",
            &content,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            doc,
            "commit_success",
            Some(&content),
            Some(&content),
        )
        .unwrap()
        .cycle_id
    }

    /// A committed Claude run whose document then gained an operator exchange
    /// prompt (`#steerinterruptexit`). No queue, so only steering can hold the stop.
    fn committed_run_with_post_commit_steering() -> (tempfile::TempDir, PathBuf) {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        fs::write(
            &doc,
            "---\nagent_doc_session: sid\nagent_doc_format: template\nagent: claude\n---\n\n<!-- agent:exchange patch=append -->\n### Re: done — opus\n\nCompleted.\n<!-- /agent:exchange -->\n",
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let committed = fs::read_to_string(&doc).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        fs::write(
            &doc,
            committed.replace(
                "Completed.\n",
                "Completed.\n\n❯ Also check the CI run for the release.\n",
            ),
        )
        .unwrap();
        (dir, doc)
    }

    /// `#steerinterruptexit`: once `session-check` reports post-commit steering
    /// as exit-0 `steering pending`, the closeout no longer "fails" into an
    /// implicit stop, so the Claude Stop gate holds the final answer once per
    /// run for an exchange prompt the operator added, names it verbatim, and
    /// names the one re-entry that admits a cycle. Bounded like the queue
    /// continuation: never inside a recursive stop, never twice per run.
    #[test]
    fn claude_stop_holds_the_final_answer_once_for_post_commit_steering() {
        use agent_doc_controller::status::SupervisorDrainReadiness;
        let (dir, _doc) = committed_run_with_post_commit_steering();
        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        let recursive = ClaudeStopInput {
            stop_hook_active: true,
            ..input.clone()
        };
        assert!(
            apply_claude_stop_with_drain_readiness(&recursive, |_| {
                SupervisorDrainReadiness::NoLiveSupervisor
            })
            .unwrap()
            .is_none(),
            "a recursive stop must never re-block"
        );

        let response = apply_claude_stop_with_drain_readiness(&input, |_| {
            SupervisorDrainReadiness::NoLiveSupervisor
        })
        .unwrap()
        .expect("pending exchange steering must not be dropped at the stop");
        assert!(
            response
                .reason
                .contains("Also check the CI run for the release."),
            "{}",
            response.reason
        );
        assert!(
            response.reason.contains("not a failed closeout"),
            "{}",
            response.reason
        );
        assert!(
            response.reason.contains("/loop agent-doc"),
            "{}",
            response.reason
        );

        assert!(
            apply_claude_stop_with_drain_readiness(&input, |_| {
                SupervisorDrainReadiness::NoLiveSupervisor
            })
            .unwrap()
            .is_none(),
            "one continuation request per run"
        );
    }

    /// `#steerinterruptexit` + `#steeringwake`: a ready supervisor whose idle
    /// steering wake will submit the trigger owns the re-entry, so the hook
    /// does not block for it.
    #[test]
    fn claude_stop_leaves_post_commit_steering_to_a_ready_supervisor_wake() {
        use agent_doc_controller::status::SupervisorDrainReadiness;
        let (dir, _doc) = committed_run_with_post_commit_steering();
        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        assert!(
            apply_claude_stop_with_drain_readiness(&input, |_| SupervisorDrainReadiness::Ready {
                supervisor_pid: 7
            })
            .unwrap()
            .is_none(),
            "the supervisor's steering wake owns the re-entry"
        );
    }

    /// `#stopblocksupervisorowned`: with a live, fresh supervisor the idle-queue
    /// watch continues the queue, so the hook must not raise a block (Claude
    /// Code shows every block as "Stop hook error"). Without one it still blocks.
    #[test]
    fn claude_stop_leaves_continuation_to_a_ready_supervisor() {
        use agent_doc_controller::status::SupervisorDrainReadiness;
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["fix the next queue item"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");
        complete_run(&doc);
        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };

        assert!(
            apply_claude_stop_with_drain_readiness(&input, |_| SupervisorDrainReadiness::Ready {
                supervisor_pid: 7
            })
            .unwrap()
            .is_none(),
            "a ready supervisor owns the continuation"
        );
        assert!(
            apply_claude_stop_with_drain_readiness(&input, |_| {
                SupervisorDrainReadiness::NoLiveSupervisor
            })
            .unwrap()
            .is_some(),
            "with no live supervisor the hook must still block"
        );
    }

    /// `#stopnoresponserun`: the stale-lock repair closes an abandoned
    /// `PreflightStarted` cycle with no captured response, and the next trigger
    /// is refused admission. That closed run drained nothing, so the hook must let
    /// the agent report the refusal instead of ordering a `/loop` that hits it again.
    #[test]
    fn claude_stop_does_not_loop_a_closed_run_that_captured_no_response() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["fix the next queue item"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");
        let content = std::fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&content), Some(&content)).unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(&content),
            Some(&content),
        )
        .unwrap();

        let input = ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: dir.path().display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        };
        assert!(
            apply_claude_stop(&input).unwrap().is_none(),
            "a run that answered nothing must not be continued"
        );

        // The same closed state with a captured response is a real drain step.
        complete_run(&doc);
        assert!(apply_claude_stop(&input).unwrap().is_some());
    }

    /// `#stopneedsclosedcycle`, second half: one continuation request per run.
    ///
    /// `stop_hook_active` bounds recursion within one stop, not across turns.
    /// The cross-turn bound used to live on `ContinuationMarker`, a record queue
    /// reconciliation creates and deletes, so it was absent whenever the marker
    /// was and disarmed whenever a reconcile cleared it — 24 blocks against 2
    /// skips on tasks/agent-doc/agent-doc-bugs.md 2026-09-28.
    ///
    /// The third step is the one that changed meaning. The old test asserted
    /// "an advanced head is progress, not churn", and the production log
    /// disproved it: at 00:30:47 the head moved 62 -> 26 bytes while `turn`
    /// stayed on `cycle-1790552355729`. A head moves when the operator edits the
    /// document or a reconcile rewrites the queue. Only a completed run is
    /// progress, so only a completed run re-earns a request.
    #[test]
    fn claude_stop_makes_at_most_one_continuation_request_per_run() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["fix the next queue item"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");

        let stop = |dir: &tempfile::TempDir| {
            apply_claude_stop(&ClaudeStopInput {
                session_id: "codex-session".to_string(),
                cwd: dir.path().display().to_string(),
                stop_hook_active: false,
                transcript_path: None,
                reason: None,
                subagent_type: None,
            })
            .unwrap()
        };

        assert!(
            stop(&dir).is_some(),
            "the first request for a run must still drive the loop"
        );

        // Same run, unchanged head: the drain did not strike it.
        assert!(
            stop(&dir).is_none(),
            "re-asking within one run is churn; the agent must be able to report it"
        );

        // Same run, head MOVED. Not drain progress — no run has completed since
        // the request, so the run being asked has already ended either way.
        let advanced = write_auto_queue_doc(&dir, &["fix the following queue item"]);
        assert_eq!(advanced, doc, "the fixture must rewrite the same document");
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");
        assert!(
            stop(&dir).is_none(),
            "a head that moves without a run is an edit, not a drain"
        );

        // A completed run re-earns the request: this is ordinary loop progress,
        // and the guard must not have latched continuation off.
        complete_run(&doc);
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");
        assert!(
            stop(&dir).is_some(),
            "a completed run with a new head is progress, not churn"
        );

        // `#qchurn`: the run completed and the head survived it. Still a repeat.
        complete_run(&doc);
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");
        assert!(
            stop(&dir).is_none(),
            "a run that completes without striking the head must not be re-asked"
        );
    }

    /// Every path that can refuse a final answer must be bounded, including the
    /// fail-closed one. Hook errors are overwhelmingly persistent — an
    /// unreadable document, a refused authority resolve, a state ledger that
    /// will not open — so a branch that blocks without consulting
    /// `stop_hook_active` re-runs the same failing check forever. This was the
    /// one path through the hook that never consulted it.
    ///
    /// Driven through the public entry point rather than `apply_claude_stop`,
    /// because the branch under test lives in `handle_claude_stop`'s error arm
    /// and a test that called the inner function would prove nothing about it.
    #[test]
    fn the_fail_closed_branch_is_bounded_by_stop_hook_active() {
        // Valid JSON, wrong shape: `ClaudeStopInput` will not parse, so the
        // hook errors — but `stop_hook_active` is still recoverable, which is
        // exactly what the bound needs.
        let first = claude_stop_response(Some(r#"{"stop_hook_active": false}"#)).unwrap();
        assert_eq!(
            first["decision"], "block",
            "the first stop must fail closed so the operator hears about it"
        );
        let repeat = claude_stop_response(Some(r#"{"stop_hook_active": true}"#)).unwrap();
        assert_eq!(
            repeat,
            serde_json::json!({}),
            "re-blocking re-runs the same failing check against the same inputs"
        );
    }

    /// A payload that is not JSON at all names no session and no document, so a
    /// refusal would be issued on no evidence — and could not be bounded by a
    /// `stop_hook_active` it cannot read.
    #[test]
    fn a_payload_that_is_not_json_does_not_refuse_the_final_answer() {
        assert_eq!(
            claude_stop_response(Some("not json")).unwrap(),
            serde_json::json!({})
        );
        assert_eq!(
            claude_stop_response(Some("")).unwrap(),
            serde_json::json!({})
        );
        assert_eq!(claude_stop_response(None).unwrap(), serde_json::json!({}));
    }

    /// The DISARM half: queue reconciliation clears the marker between two
    /// stops, and the bound must survive it.
    ///
    /// Scoped deliberately. The other half — the hook reaching its block with no
    /// marker at all, because the drain-stall projection proved the continuation
    /// on its own, where the old arming write was a documented no-op — cannot be
    /// reached from here: with no marker and no stall projection the hook never
    /// blocks, so the fixture cannot put itself in that state. It is pinned
    /// instead by `queue_continuation::tests::the_continuation_request_arms_with_no_marker_present`,
    /// which is the test that reddens when arming is made marker-dependent
    /// again. Naming that claim here would have been a false green: restoring the
    /// shipped semantics leaves this test passing.
    #[test]
    fn claude_stop_bound_survives_a_reconcile_clearing_the_marker() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["fix the next queue item"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");

        let stop = || {
            apply_claude_stop(&ClaudeStopInput {
                session_id: "codex-session".to_string(),
                cwd: dir.path().display().to_string(),
                stop_hook_active: false,
                transcript_path: None,
                reason: None,
                subagent_type: None,
            })
            .unwrap()
        };

        assert!(stop().is_some(), "the first request must drive the loop");

        // Queue reconciliation drops the marker between the two stops. Under the
        // old storage this deleted the bound along with it.
        agent_doc_queue_io::continuation_marker::clear_continuation_marker(&doc).unwrap();
        assert!(
            agent_doc_queue_io::continuation_marker::load_continuation_marker(&doc)
                .unwrap()
                .is_none()
        );

        assert!(
            stop().is_none(),
            "clearing the marker must not disarm the recursion bound"
        );
    }

    #[test]
    fn claude_stop_is_exact_session_scoped_and_recursion_bounded() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["fix the next queue item"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "session-check")
            .expect("continuation required");

        assert!(
            apply_claude_stop(&ClaudeStopInput {
                session_id: "another-claude-session".to_string(),
                cwd: dir.path().display().to_string(),
                stop_hook_active: false,
                transcript_path: None,
                reason: None,
                subagent_type: None,
            })
            .unwrap()
            .is_none(),
            "an unrelated Claude session must not inherit this document"
        );
        assert!(
            apply_claude_stop(&ClaudeStopInput {
                session_id: "codex-session".to_string(),
                cwd: dir.path().display().to_string(),
                stop_hook_active: true,
                transcript_path: None,
                reason: None,
                subagent_type: None,
            })
            .unwrap()
            .is_none(),
            "the hook must not recursively block its own second Stop"
        );
    }

    #[test]
    fn stop_passes_through_clean_closeout_when_auto_queue_has_clear_command() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["/clear", "do #fix1"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Done.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);

        let root = project_root_for(dir.path()).unwrap();
        assert!(load_state(&root, "codex-session").unwrap().is_none());
    }

    #[test]
    fn stop_passes_through_raw_clear_queue_body_with_whitespace() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let content = concat!(
            "---\n",
            "session: sid\n",
            "agent_doc_format: template\n",
            "queue_active: true\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue auto -->\n",
            "\n   /clear   \n\n",
            "<!-- /agent:queue -->\n",
        );
        fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Done.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);

        let root = project_root_for(dir.path()).unwrap();
        assert!(load_state(&root, "codex-session").unwrap().is_none());
    }

    #[test]
    fn stop_blocks_clean_closeout_when_auto_queue_has_generic_slash_command() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["/model sonnet", "do #fix1"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Done.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(reason.contains("queued slash command"), "{reason}");
                assert!(reason.contains("\"/model sonnet\""), "{reason}");
                assert!(!reason.contains("Run `/clear`"), "{reason}");
            }
            other => panic!("expected auto-queue command continuation block, got {other:?}"),
        }
    }

    #[test]
    fn stop_auto_closes_open_cycle_then_blocks_for_next_auto_queue_head() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do #fix1", "do #fix2"]);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: concat!(
                "<!-- patch:exchange -->\n",
                "### Re: #fix1 — gpt-5\n\n",
                "Done.\n",
                "<!-- /patch:exchange -->\n",
            )
            .to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(reason.contains("do #fix2"), "{reason}");
            }
            other => panic!("expected auto-queue continuation block, got {other:?}"),
        }
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("### Re: #fix1 — gpt-5"));
        assert!(content.contains("- ### ~~do #fix1~~"));
        assert!(content.contains("- do #fix2"));
        let root = project_root_for(dir.path()).unwrap();
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(state.last_auto_queue_head.as_deref(), Some("do #fix2"));
    }

    #[test]
    fn stop_auto_queue_continuation_prefers_configured_mcp_tools() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do #fix1", "do #fix2"]);
        write_codex_mcp_config(dir.path());
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: concat!(
                "<!-- patch:exchange -->\n",
                "### Re: #fix1 — gpt-5\n\n",
                "Done.\n",
                "<!-- /patch:exchange -->\n",
            )
            .to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(
                    reason.contains("configured `agent-doc` MCP server"),
                    "{reason}"
                );
                assert!(reason.contains("agent_doc_admit"), "{reason}");
                assert!(reason.contains("agent_doc_plan"), "{reason}");
                assert!(reason.contains("agent_doc_finalize"), "{reason}");
                assert!(reason.contains("agent_doc_session_check"), "{reason}");
                assert!(
                    reason.contains("agent-doc finalize")
                        && reason.contains("MCP tools are unavailable"),
                    "{reason}"
                );
                assert!(reason.contains("send the final answer"), "{reason}");
            }
            other => panic!("expected auto-queue continuation block, got {other:?}"),
        }
        let ops_log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("codex_stop_queue_continuation")
                && ops_log.contains("source=tracked_state")
                && ops_log.contains("mcp_configured=true")
                && ops_log.contains(&agent_doc_hash::content_hash("do #fix2")),
            "Stop hook should log tracked queue-continuation proof:\n{ops_log}"
        );
        assert!(
            ops_log.contains("queue_consume_proof_recorded")
                && ops_log.contains("stage=BeforeMutation")
                && ops_log.contains("stage=AfterMutation"),
            "Stop hook closeout should record queue-consumption proofs:\n{ops_log}"
        );
        let content = fs::read_to_string(&doc).unwrap();
        assert!(!content.contains("- do #fix1"), "{content}");
        assert!(content.contains("- do #fix2"), "{content}");
    }

    #[test]
    fn unbound_codex_thread_ignores_another_threads_durable_agent_doc_marker() {
        // Two Codex threads share one project. Thread A explicitly entered
        // agent-doc and left a durable auto-queue marker. Ambient Stop hooks for
        // pure thread B must remain a no-op instead of inheriting A's document.
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do [#seopdp] deploy product page"]);
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "turn-a");
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "commit")
            .expect("continuation required");

        let response = apply_stop(&StopInput {
            session_id: "pure-codex-thread-b".to_string(),
            turn_id: "turn-b".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Final answer.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let ops_log =
            fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            !ops_log.contains("codex_stop_queue_continuation"),
            "pure thread B must not run thread A's agent-doc queue:\n{ops_log}"
        );
    }

    #[test]
    fn stop_passes_through_context_clear_from_durable_marker_when_session_state_missing() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["/clear"]);
        init_git_repo(dir.path(), &doc);
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "commit")
            .expect("continuation required");

        let response = apply_stop(&StopInput {
            session_id: "untracked-session".to_string(),
            turn_id: "turn-x".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Final answer.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
    }

    /// `#codexstopterse`: Codex prints the Stop continuation `reason` verbatim in
    /// the operator's pane. A suppressed background context reset is an ops.log
    /// diagnostic only: it must not leak into that payload, swap the instruction
    /// path, or grow the fixed text beyond the operator-pane budget.
    fn assert_operator_pane_continuation_is_terse(reason: &str, doc: &Path) {
        for leaked in [
            "context reset",
            "automatic context clearing",
            "session accretion",
            "exchange was compacted",
            "transcript context",
            "Run `/clear`",
        ] {
            assert!(
                !reason.contains(leaked),
                "operator-pane continuation leaked {leaked:?}: {reason}"
            );
        }
        let fixed = reason
            .replace(&doc.display().to_string(), "")
            .replace("do [#seopdp] deploy product page", "");
        let budget =
            agent_doc_turn::codex_stop_continuation::PROMPT_CONTINUATION_INSTRUCTION_BUDGET + 120;
        assert!(
            fixed.chars().count() <= budget,
            "continuation is a wall of text ({} fixed chars > {budget}): {reason}",
            fixed.chars().count()
        );
    }

    #[test]
    fn stop_tracked_session_suppresses_background_clear_after_exchange_compaction() {
        let dir = setup_project();
        // The legacy `agent_doc_queue_context_reset` opt-in never clears. With
        // no ready supervisor to take the queue auto-clear hand-off (none in
        // this fixture, `#bgclearpolicy`), the Stop hook keeps the continuation
        // in-pane.
        fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "agent_doc_queue_context_reset = true\n",
        )
        .unwrap();
        let doc = write_auto_queue_doc(&dir, &["do [#seopdp] deploy product page"]);
        init_git_repo(dir.path(), &doc);
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "commit")
            .expect("continuation required");
        agent_doc_session_accretion_io::record_recent_exchange_compaction(&doc).unwrap();
        track_doc(&dir, &doc, "turn-x");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-x".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Final answer.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(reason.contains("Continue THIS turn in-pane"), "{reason}");
                assert_operator_pane_continuation_is_terse(&reason, &doc);
            }
            other => panic!("expected in-pane continuation block, got {other:?}"),
        }
        let ops_log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("codex_background_context_clear_suppressed")
                && ops_log.contains("source=tracked_state")
                && ops_log.contains("result=in_pane_continuation"),
            "fresh-context continuation should be kept in-pane, not handed to supervisor:\n{ops_log}"
        );
        assert!(
            ops_log.contains("exchange was compacted after the last tracked context clear"),
            "suppression proof should retain the reset reason:\n{ops_log}"
        );
    }

    /// Live repro (lazily.md, 2026-10-12): an MCP-configured Codex session at
    /// accretion `block` got the CLI-only instruction plus a sentence saying a
    /// background reset "was requested ... but automatic context clearing is
    /// disabled". The reset reason must not swap the MCP instruction path or
    /// reach the operator pane; it stays an ops.log diagnostic.
    #[test]
    fn stop_tracked_reset_reason_keeps_mcp_guidance_and_terse_payload() {
        let dir = setup_project();
        fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "agent_doc_queue_context_reset = true\n",
        )
        .unwrap();
        let doc = write_auto_queue_doc(&dir, &["do [#seopdp] deploy product page"]);
        write_codex_mcp_config(dir.path());
        init_git_repo(dir.path(), &doc);
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "commit")
            .expect("continuation required");
        agent_doc_session_accretion_io::record_recent_exchange_compaction(&doc).unwrap();
        track_doc(&dir, &doc, "turn-x");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-x".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Final answer.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        let display = doc.display().to_string();
        match response {
            StopResponse::ContinueTurn { class, reason } => {
                assert_eq!(class, StopContinuationClass::Queue);
                assert!(
                    reason.ends_with(&render_prompt_continuation_instruction(&display, true)),
                    "reset reason must not change the MCP instruction path: {reason}"
                );
                assert_operator_pane_continuation_is_terse(&reason, &doc);
            }
            other => panic!("expected tracked continuation block, got {other:?}"),
        }
        let ops_log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("codex_background_context_clear_suppressed")
                && ops_log.contains("result=in_pane_continuation")
                && ops_log.contains("exchange was compacted after the last tracked context clear"),
            "the suppressed reset must stay observable in ops.log:\n{ops_log}"
        );
    }

    #[test]
    fn stop_tracked_state_suppresses_background_clear_continuation() {
        let dir = setup_project();
        fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "agent_doc_queue_context_reset = true\n",
        )
        .unwrap();
        let doc = write_auto_queue_doc(&dir, &["do [#seopdp] deploy product page"]);
        init_git_repo(dir.path(), &doc);
        agent_doc_session_accretion_io::record_recent_exchange_compaction(&doc).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Done.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(reason.contains("Continue THIS turn in-pane"), "{reason}");
                assert_operator_pane_continuation_is_terse(&reason, &doc);
            }
            other => panic!("expected in-pane continuation block, got {other:?}"),
        }
        let root = project_root_for(dir.path()).unwrap();
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(
            state.last_auto_queue_head.as_deref(),
            Some("do [#seopdp] deploy product page")
        );
        let ops_log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("codex_stop_queue_continuation")
                && ops_log.contains("source=tracked_state")
                && ops_log.contains("codex_background_context_clear_suppressed")
                && ops_log.contains("source=tracked_state")
                && ops_log.contains("result=in_pane_continuation"),
            "tracked fresh-context continuation should be logged and kept in-pane:\n{ops_log}"
        );
    }

    /// `#bgclearpolicy`: with queue auto-clear on (the default) and a ready
    /// supervisor, the Codex Stop hook allows the stop so the supervisor can
    /// restart Codex fresh and dispatch the next head, instead of continuing
    /// the queue in the already-loaded context.
    #[test]
    fn stop_auto_clear_yields_queue_boundary_to_ready_supervisor() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do [#seopdp] deploy product page"]);
        let response = codex_stop_auto_clear_yield_with(
            &doc,
            "do [#seopdp] deploy product page",
            "tracked_state",
            |_| agent_doc_controller::status::SupervisorDrainReadiness::Ready { supervisor_pid: 7 },
        );
        assert_eq!(response, Some(StopResponse::AllowExit));
        let ops_log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("codex_stop_queue_continuation_yield")
                && ops_log.contains("result=supervisor_auto_clear")
                && ops_log.contains("supervisor_drain_readiness=ready"),
            "{ops_log}"
        );
    }

    /// `#bgclearpolicy`: `disable-auto-clear` keeps the in-pane continuation and
    /// never probes the supervisor.
    #[test]
    fn stop_disable_auto_clear_keeps_in_pane_continuation() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do [#seopdp] deploy product page"]);
        let content = fs::read_to_string(&doc).unwrap().replace(
            "<!-- agent:queue auto go -->",
            "<!-- agent:queue auto go disable-auto-clear -->",
        );
        fs::write(&doc, &content).unwrap();
        let response = codex_stop_auto_clear_yield_with(
            &doc,
            "do [#seopdp] deploy product page",
            "tracked_state",
            |_| panic!("disable-auto-clear must not probe the supervisor"),
        );
        assert_eq!(response, None);
    }

    /// `#bgclearpolicy`: a yield nobody receives would stall the queue, so a
    /// missing supervisor keeps the in-pane continuation and says why.
    #[test]
    fn stop_auto_clear_without_ready_supervisor_keeps_in_pane_continuation() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do [#seopdp] deploy product page"]);
        let response = codex_stop_auto_clear_yield_with(
            &doc,
            "do [#seopdp] deploy product page",
            "tracked_state",
            |_| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor,
        );
        assert_eq!(response, None);
        let ops_log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("codex_stop_queue_auto_clear_kept_in_pane")
                && ops_log.contains("supervisor_drain_readiness=no_live_supervisor"),
            "{ops_log}"
        );
    }

    /// `#clearcodex`: the Codex Stop-hook continuation now emits structured
    /// proof lines to ops.log when opted in, so an operator can verify the
    /// queue-turn clear decision instead of guessing. The canonical
    /// `[s760] clear-decision` line plus a `[clearcodex] codex-continuation`
    /// companion (with the accretion/compaction reason and the
    /// `clear_instructed=false` outcome) must both be present.
    #[test]
    fn stop_codex_continuation_logs_structured_clear_proof_when_opted_in() {
        let dir = setup_project();
        fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "agent_doc_queue_context_reset = true\n",
        )
        .unwrap();
        let doc = write_auto_queue_doc(&dir, &["do [#seopdp] deploy product page"]);
        init_git_repo(dir.path(), &doc);
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "commit")
            .expect("continuation required");
        agent_doc_session_accretion_io::record_recent_exchange_compaction(&doc).unwrap();
        track_doc(&dir, &doc, "turn-x");

        apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-x".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Final answer.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        let ops_log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log"))
            .expect("ops.log should exist after an opted-in continuation");
        assert!(
            ops_log.contains("[s760] clear-decision optIn=true"),
            "missing canonical s760 marker:\n{ops_log}"
        );
        assert!(
            ops_log.contains("pct=none clear=false"),
            "without a readable Codex token_count transcript, the s760 gate must fail safe:\n{ops_log}"
        );
        assert!(
            ops_log.contains("[clearcodex] codex-continuation optIn=true"),
            "missing codex-continuation companion marker:\n{ops_log}"
        );
        assert!(
            ops_log.contains("clear_instructed=false")
                && ops_log.contains("background_clear_suppressed=true"),
            "compaction-after-clear should suppress automatic /clear:\n{ops_log}"
        );
    }

    #[test]
    fn stop_codex_continuation_suppresses_clear_when_token_count_crosses_threshold() {
        let dir = setup_project();
        fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "agent_doc_queue_context_reset = true\nagent_doc_clear_threshold = 15\n",
        )
        .unwrap();
        let home = tempfile::tempdir().unwrap();
        let _home_guard =
            agent_doc_codex_hook_io::override_codex_home_for_current_thread(home.path());
        let sessions = home
            .path()
            .join(".codex")
            .join("sessions")
            .join("2026")
            .join("06")
            .join("15");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            sessions.join("rollout-current.jsonl"),
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":\"{}\"}}}}\n{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"input_tokens\":20000,\"cached_input_tokens\":20000,\"output_tokens\":0}},\"model_context_window\":100000}}}}}}\n",
                dir.path().display()
            ),
        )
        .unwrap();

        let doc = write_auto_queue_doc(&dir, &["do [#seopdp] deploy product page"]);
        init_git_repo(dir.path(), &doc);
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "commit")
            .expect("continuation required");
        track_doc(&dir, &doc, "turn-x");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-x".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Final answer.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(reason.contains("Continue THIS turn in-pane"), "{reason}");
                assert_operator_pane_continuation_is_terse(&reason, &doc);
            }
            other => panic!("expected in-pane continuation block, got {other:?}"),
        }
        let ops_log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log"))
            .expect("ops.log should exist after threshold clear");
        assert!(
            ops_log.contains("[s760] clear-decision optIn=true threshold=15 pct=40.0 clear=true"),
            "threshold clear decision should use Codex token_count:\n{ops_log}"
        );
        assert!(
            ops_log.contains("transcript context 40.0% >= clear threshold 15%")
                && ops_log.contains("codex_background_context_clear_suppressed")
                && ops_log.contains("result=in_pane_continuation"),
            "threshold crossing should be logged but kept in-pane:\n{ops_log}"
        );
    }

    /// `#clearcodex`: without the `agent_doc_queue_context_reset` opt-in the
    /// Codex continuation must stay silent — no pre-emptive `/clear` and no
    /// structured clear-decision noise in ops.log.
    #[test]
    fn stop_codex_continuation_emits_no_clear_proof_when_not_opted_in() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do [#seopdp] deploy product page"]);
        init_git_repo(dir.path(), &doc);
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "commit")
            .expect("continuation required");
        agent_doc_session_accretion_io::record_recent_exchange_compaction(&doc).unwrap();
        track_doc(&dir, &doc, "turn-x");

        apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-x".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Final answer.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        let ops_log =
            fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            !ops_log.contains("[s760] clear-decision"),
            "no s760 clear-decision should be logged when not opted in:\n{ops_log}"
        );
        assert!(
            !ops_log.contains("[clearcodex] codex-continuation"),
            "no codex-continuation marker should be logged when not opted in:\n{ops_log}"
        );
    }

    #[test]
    fn stop_auto_queue_allows_in_pane_after_tracked_clear_following_compaction() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do #fix1", "do #fix2"]);
        init_git_repo(dir.path(), &doc);
        agent_doc_session_accretion_io::record_recent_exchange_compaction(&doc).unwrap();
        let compaction_ts =
            agent_doc_session_accretion_io::recent_exchange_compaction_timestamp(&doc)
                .unwrap()
                .expect("compaction marker should be visible");
        let root = project_root_for(dir.path()).unwrap();
        save_state(
            &root,
            &SessionState {
                identity_origin: Default::default(),
                harness: None,
                session_id: "codex-session".to_string(),
                doc_path: doc.display().to_string(),
                last_turn_id: "turn-1".to_string(),
                last_prompt: "/clear".to_string(),
                last_auto_queue_head: None,
                last_context_clear_at: Some(compaction_ts),
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: compaction_ts,
            },
        )
        .unwrap();

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Done.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(reason.contains("Continue THIS turn in-pane"), "{reason}");
                assert!(reason.contains("agent-doc finalize"), "{reason}");
                assert!(!reason.contains("Run `/clear`"), "{reason}");
                assert!(reason.contains("do #fix1"), "{reason}");
            }
            other => panic!("expected normal in-pane auto-queue continuation, got {other:?}"),
        }
    }

    #[test]
    fn stop_tracked_continuation_prefers_configured_mcp_tools() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do [#seopdp] deploy product page"]);
        write_codex_mcp_config(dir.path());
        init_git_repo(dir.path(), &doc);
        agent_doc_queue_io::queue_continuation::reconcile_marker(&doc, "commit")
            .expect("continuation required");
        track_doc(&dir, &doc, "turn-x");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-x".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Final answer.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(
                    reason.contains("do [#seopdp] deploy product page"),
                    "{reason}"
                );
                assert!(
                    reason.contains("configured `agent-doc` MCP server"),
                    "{reason}"
                );
                assert!(reason.contains("agent_doc_admit"), "{reason}");
                assert!(reason.contains("agent_doc_finalize"), "{reason}");
                assert!(reason.contains("agent_doc_session_check"), "{reason}");
                assert!(reason.contains("agent-doc finalize"), "{reason}");
            }
            other => panic!("expected tracked continuation block, got {other:?}"),
        }
    }

    #[test]
    fn stop_repair_preserves_auto_queue_when_response_targets_other_prompt() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do #fix1", "do #fix2"]);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: concat!(
                "<!-- patch:exchange -->\n",
                "### Re: #next-steps — gpt-5\n\n",
                "Captured unrelated follow-up response.\n",
                "<!-- /patch:exchange -->\n",
            )
            .to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(reason.contains("do #fix1"), "{reason}");
                assert!(!reason.contains("do #fix2"), "{reason}");
            }
            other => panic!("expected auto-queue continuation block, got {other:?}"),
        }
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("### Re: #next-steps — gpt-5"));
        assert!(content.contains("<!-- agent:queue auto go -->"));
        assert!(content.contains("queue_active: true"));
        assert!(content.contains("- do #fix1"));
        assert!(!content.contains("- ~~do #fix1~~"));
        let root = project_root_for(dir.path()).unwrap();
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(state.last_auto_queue_head.as_deref(), Some("do #fix1"));
    }

    #[test]
    fn stop_replays_plain_final_answer_when_auto_queue_continuation_makes_no_progress() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do #fix1", "do #fix2"]);
        init_git_repo(dir.path(), &doc);
        let root = project_root_for(dir.path()).unwrap();
        save_state(
            &root,
            &SessionState {
                identity_origin: Default::default(),
                harness: None,
                session_id: "codex-session".to_string(),
                doc_path: doc.display().to_string(),
                last_turn_id: "turn-1".to_string(),
                last_prompt: format!("agent-doc {}", doc.display()),
                last_auto_queue_head: Some("do #fix1".to_string()),
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 20,
            },
        )
        .unwrap();

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Done.\n\nVerification: Codex stop-hook simulation."
                .to_string(),
            stop_hook_active: true,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(
                    reason.contains("recovered the previous queue response"),
                    "{reason}"
                );
                assert!(reason.contains("do #fix2"), "{reason}");
            }
            other => panic!("expected recovered no-progress block, got {other:?}"),
        }
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("### Re: do #fix1 — gpt-5"));
        assert!(content.contains("Verification: Codex stop-hook simulation."));
        assert!(content.contains("- ### ~~do #fix1~~"));
        assert!(content.contains("- do #fix2"));
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(state.last_auto_queue_head.as_deref(), Some("do #fix2"));
    }

    #[test]
    fn stop_blocks_when_repeated_auto_queue_head_has_no_replayable_response() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do #fix1", "do #fix2"]);
        init_git_repo(dir.path(), &doc);
        let root = project_root_for(dir.path()).unwrap();
        save_state(
            &root,
            &SessionState {
                identity_origin: Default::default(),
                harness: None,
                session_id: "codex-session".to_string(),
                doc_path: doc.display().to_string(),
                last_turn_id: "turn-1".to_string(),
                last_prompt: format!("agent-doc {}", doc.display()),
                last_auto_queue_head: Some("do #fix1".to_string()),
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 20,
            },
        )
        .unwrap();

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: String::new(),
            stop_hook_active: true,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(reason.contains("could not safely replay"), "{reason}");
                assert!(reason.contains("agent-doc finalize"), "{reason}");
                assert!(reason.contains("do #fix1"), "{reason}");
            }
            other => panic!("expected repeated-head recovery block, got {other:?}"),
        }
        let content = fs::read_to_string(&doc).unwrap();
        assert!(!content.contains("### Re: do #fix1 — gpt-5"));
        assert!(content.contains("- do #fix1"));
        assert!(!content.contains("- ~~do #fix1~~"));
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(state.last_auto_queue_head.as_deref(), Some("do #fix1"));
    }

    #[test]
    fn stop_allows_repeated_auto_queue_blocks_after_head_advances() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &["do #fix2", "do #fix3"]);
        init_git_repo(dir.path(), &doc);
        let root = project_root_for(dir.path()).unwrap();
        save_state(
            &root,
            &SessionState {
                identity_origin: Default::default(),
                harness: None,
                session_id: "codex-session".to_string(),
                doc_path: doc.display().to_string(),
                last_turn_id: "turn-1".to_string(),
                last_prompt: format!("agent-doc {}", doc.display()),
                last_auto_queue_head: Some("do #fix1".to_string()),
                last_context_clear_at: None,
                last_prompt_cycle: None,
                preflight_admitted: None,
                preflight_refusal_reason: None,
                preflight_no_changes: None,
                updated_at: 20,
            },
        )
        .unwrap();

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Done.".to_string(),
            stop_hook_active: true,
        })
        .unwrap();

        match response {
            StopResponse::ContinueTurn { reason, .. } => {
                assert!(reason.contains("do #fix2"), "{reason}");
            }
            other => panic!("expected continued auto-queue block, got {other:?}"),
        }
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(state.last_auto_queue_head.as_deref(), Some("do #fix2"));
    }

    #[test]
    fn retained_delivery_and_write_applied_interruptions_remain_binary_owned() {
        assert!(is_binary_owned_closeout_interruption(
            "[session-check] INTERRUPTED: binary-owned response delivery `intent-1` is retained for `/repo/tasks/example.md` (reason=editor_projection_pending, source=retained_captured_response_cell_replay, target_hash=new); the same capture will resume automatically after editor/controller delivery converges."
        ));
        assert!(is_binary_owned_closeout_interruption(
            "[session-check] INTERRUPTED: binary-owned response delivery `intent-1` is retained for `/repo/tasks/example.md` (reason=merge_unsaved_editor_cut_with_deferred_target); the same capture will resume automatically after editor/controller delivery converges. Same-capture recovery remains pending: retained target has not reached exact canonical/disk convergence."
        ));
        assert!(is_binary_owned_closeout_interruption(
            "[session-check] INTERRUPTED: cycle `cycle-1` is still `write_applied` — response write landed but no terminal commit followed."
        ));
        assert!(!is_binary_owned_closeout_interruption(
            "[session-check] INTERRUPTED: cycle `cycle-1` is still `preflight_started` — cycle started but no write/commit followed."
        ));
        let needs_operator = format!(
            "[session-check] INTERRUPTED: binary-owned response delivery `intent-1` is retained for `/repo/tasks/example.md`; {}. Same-capture recovery remains pending: delivery remains unsettled.",
            agent_doc_session_check_io::RETAINED_PENDING_NEEDS_OPERATOR_TOKEN,
        );
        assert!(retained_closeout_needs_operator(&needs_operator));
        assert!(
            !is_binary_owned_closeout_interruption(&needs_operator),
            "an operator-gated capture must not re-enter the automatic Stop retry loop"
        );
    }

    #[test]
    fn stop_fails_closed_after_one_auto_continue() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Still open.".to_string(),
            stop_hook_active: true,
        })
        .unwrap();

        match response {
            StopResponse::RefuseExit { reason } => {
                assert!(reason.contains("already continued once"));
                assert!(reason.contains("cycle is still open"));
            }
            other => panic!("expected stop response, got {other:?}"),
        }
    }

    #[test]
    fn stop_retires_prompt_debt_when_its_observed_open_cycle_commits() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        track_doc(&dir, &doc, "turn-1");
        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: "Also fix the recurring queue item.".to_string(),
        })
        .unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(&original),
            Some(&original),
            "response-sha",
            None,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&original),
            Some(&original),
        )
        .unwrap();

        let root = project_root_for(dir.path()).unwrap();
        let tracked = load_state(&root, "codex-session").unwrap().unwrap();
        assert_eq!(
            tracked
                .last_prompt_cycle
                .as_ref()
                .map(|cycle| cycle.was_open),
            Some(true),
            "{tracked:?}"
        );
        assert!(
            committed_cycle_settled_prompt_debt(&doc, &tracked).unwrap(),
            "{tracked:?}"
        );

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Short console handoff after finalize.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert!(matches!(response, StopResponse::AllowExit), "{response:?}");
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert!(state.last_prompt.is_empty());
        assert!(state.last_turn_id.is_empty());
    }

    /// Queue-only work after a committed response belongs to the background
    /// actor. Stop neither selects it nor opens a successor cycle.
    #[test]
    fn stop_does_not_read_or_open_successor_for_post_commit_queue_work() {
        let dir = setup_project();
        let doc = write_manual_queue_doc(&dir, &[]);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        let predecessor =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original))
                .unwrap();
        track_doc(&dir, &doc, "turn-1");
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(&original),
            Some(&original),
            "response-sha",
            None,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&original),
            Some(&original),
        )
        .unwrap();

        let queue_prompt = "Can we base #22 on the";
        let with_new_queue_work = original.replace(
            "<!-- /agent:queue -->",
            &format!("- {queue_prompt}\n<!-- /agent:queue -->"),
        );
        fs::write(&doc, &with_new_queue_work).unwrap();
        invalidate_stop_document_cache();

        let (loaded_root, tracked) = load_bound_session_for_stop(dir.path(), "codex-session")
            .unwrap()
            .expect("bound session");
        assert!(
            committed_cycle_settled_prompt_debt(&doc, &tracked).unwrap(),
            "the committed predecessor must own the turn's original prompt"
        );
        let roots = tracking_roots(dir.path(), Some(&doc));
        let stale_summary = "No—the PR title does not generally trigger it.";
        let response = active_exchange_prompt_requires_writeback(
            &doc,
            &roots,
            &loaded_root,
            &tracked,
            &StopInput {
                session_id: "codex-session".to_string(),
                turn_id: "turn-1".to_string(),
                cwd: dir.path().display().to_string(),
                last_assistant_message: stale_summary.to_string(),
                stop_hook_active: false,
            },
        )
        .unwrap();

        assert_eq!(response, None);
        let still_predecessor = agent_doc_cycle_state_io::load(&doc)
            .unwrap()
            .expect("committed predecessor");
        assert_eq!(still_predecessor.cycle_id, predecessor.cycle_id);
        assert_eq!(still_predecessor.phase.as_str(), "committed");
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains(queue_prompt));
        assert!(!content.contains(stale_summary));
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());

        let source = include_str!("lib.rs");
        let exchange_gate = source
            .split("fn active_exchange_prompt_requires_writeback(")
            .nth(1)
            .and_then(|tail| tail.split("\nfn ").next())
            .expect("active exchange Stop gate source");
        assert!(exchange_gate.contains("unresolved_exchange_prompt_in_content"));
        assert!(!exchange_gate.contains("queue_claim"));
        assert!(!exchange_gate.contains("first_active_queue_prompt_in_content"));
        assert!(!exchange_gate.contains("effective_prompt_presets_for_drain"));
        assert!(!exchange_gate.contains("prompt_writeback_debt"));
        assert!(!exchange_gate.contains("start_stop_steering_continuation_preflight"));
    }

    /// A ready supervisor already watches the settled steering set reactively.
    /// Yield before opening a successor so the new prompt remains visible to
    /// that wake and Codex never has to render its continuation as
    /// `Blocked by hook` (`#postcommitpromptownership`, `#steeringwake`).
    #[test]
    fn stop_hands_fresh_post_commit_exchange_prompt_to_background() {
        let dir = setup_project();
        let doc = write_manual_queue_doc(&dir, &[]);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        let predecessor =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original))
                .unwrap();
        track_doc(&dir, &doc, "turn-1");
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(&original),
            Some(&original),
            "response-sha",
            None,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&original),
            Some(&original),
        )
        .unwrap();

        let fresh_prompt = "I merged https://github.com/haiven-dev/haiven-api/pull/740 into main. Will the Release Please run?";
        let with_new_work = original.replace(
            "<!-- /agent:exchange -->",
            &format!(
                "\n<!-- agent:boundary:committed -->\n❯ {fresh_prompt}\n<!-- /agent:exchange -->"
            ),
        );
        fs::write(&doc, &with_new_work).unwrap();
        invalidate_stop_document_cache();

        let (loaded_root, tracked) = load_bound_session_for_stop(dir.path(), "codex-session")
            .unwrap()
            .expect("bound session");
        let roots = tracking_roots(dir.path(), Some(&doc));
        for stop_hook_active in [false, true] {
            let response = active_exchange_prompt_requires_writeback(
                &doc,
                &roots,
                &loaded_root,
                &tracked,
                &StopInput {
                    session_id: "codex-session".to_string(),
                    turn_id: "turn-1".to_string(),
                    cwd: dir.path().display().to_string(),
                    last_assistant_message: "The predecessor is complete.".to_string(),
                    stop_hook_active,
                },
            )
            .unwrap()
            .expect("background actor must own the wake");

            assert_eq!(response, StopResponse::AllowExit);
        }
        let still_predecessor = agent_doc_cycle_state_io::load(&doc)
            .unwrap()
            .expect("committed predecessor");
        assert_eq!(still_predecessor.cycle_id, predecessor.cycle_id);
        assert_eq!(still_predecessor.phase.as_str(), "committed");
        assert!(still_predecessor.capture_id.is_some());
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains(fresh_prompt));
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_post_commit_exchange_background_handoff")
                && ops.contains("successor_opened=false")
                && ops.contains("action=allow_exit")
                && !ops.contains("codex_stop_post_commit_prompt_successor_opened"),
            "{ops}"
        );
    }

    #[test]
    fn stop_retires_prompt_debt_when_a_later_cycle_commits() {
        let dir = setup_project();
        let doc = write_doc(&dir);
        let original = fs::read_to_string(&doc).unwrap();
        let predecessor =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original))
                .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-1");
        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: "Also fix the later queued implementation.".to_string(),
        })
        .unwrap();

        let later =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original))
                .unwrap();
        assert_ne!(later.cycle_id, predecessor.cycle_id);
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(&original),
            Some(&original),
            "response-sha",
            None,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&original),
            Some(&original),
        )
        .unwrap();

        let root = project_root_for(dir.path()).unwrap();
        let mut tracked = load_state(&root, "codex-session").unwrap().unwrap();
        let committed = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            tracked
                .last_prompt_cycle
                .as_ref()
                .map(|cycle| cycle.cycle_id.as_str()),
            Some(predecessor.cycle_id.as_str()),
            "{tracked:?}"
        );
        assert_eq!(committed.cycle_id, later.cycle_id);
        // Keep the ordering deterministic even when the test's transitions all
        // occur inside one wall-clock second.
        tracked.updated_at = committed.started_at.saturating_sub(1);
        assert!(
            committed_cycle_settled_prompt_debt(&doc, &tracked).unwrap(),
            "{tracked:?} {committed:?}"
        );

        save_state(&root, &tracked).unwrap();
        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Short console handoff after finalize.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();
        assert!(matches!(response, StopResponse::AllowExit), "{response:?}");
        let state = load_state(&root, "codex-session").unwrap().unwrap();
        assert!(state.last_prompt.is_empty());
        assert!(state.last_turn_id.is_empty());
    }

    /// `#fixlazilycodex`: a committed status line, a verdict per payload
    /// placement. HEAD already holds it ⇒ idempotent no-op (no fresh cycle);
    /// visible only in the uncommitted current authority ⇒ still fails closed;
    /// absent everywhere ⇒ a fresh cycle is minted for capture.
    #[test]
    fn post_commit_reopen_is_a_noop_only_for_a_payload_already_in_head() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        let status =
            "Cycle `cycle-1` converged and committed successfully. No queue work is drainable.";
        let committed = fs::read_to_string(&doc).unwrap().replace(
            "❯ Hello\n<!-- /agent:exchange -->",
            &format!("❯ Hello\n\n### Re: recovered response\n\n{status}\n<!-- /agent:exchange -->"),
        );
        fs::write(&doc, &committed).unwrap();
        init_git_repo(dir.path(), &doc);
        let previous =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&committed), Some(&committed))
                .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();

        let in_head = agent_doc_template::replay_guard::classify_replay_payload(status);
        assert_eq!(
            reopen_terminal_cycle_before_stop_capture(&doc, &in_head)
                .unwrap()
                .0,
            StopCaptureReopen::PayloadAlreadyCommitted
        );
        let still = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            still.cycle_id, previous.cycle_id,
            "no fresh cycle for a committed payload"
        );
        assert_eq!(still.phase.as_str(), "committed");
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_post_commit_payload_already_committed"),
            "{ops}"
        );
        assert!(
            !ops.contains("codex_stop_post_commit_prompt_cycle_reopened"),
            "{ops}"
        );

        // Negative control: visible in current authority but NOT committed.
        let uncommitted = "An uncommitted closing line the editor already shows.";
        fs::write(
            &doc,
            committed.replace(
                "<!-- /agent:exchange -->",
                &format!("\n{uncommitted}\n<!-- /agent:exchange -->"),
            ),
        )
        .unwrap();
        let in_current = agent_doc_template::replay_guard::classify_replay_payload(uncommitted);
        let err = reopen_terminal_cycle_before_stop_capture(&doc, &in_current).unwrap_err();
        assert!(
            format!("{err:#}").contains("already materialized in current document authority"),
            "{err:#}"
        );
        fs::write(&doc, &committed).unwrap();
        invalidate_stop_document_cache();

        // Negative control: a genuinely unrecorded payload is still captured.
        let fresh = agent_doc_template::replay_guard::classify_replay_payload(
            "### Re: Hello — gpt-5\n\nA genuinely new answer.\n",
        );
        assert_eq!(
            reopen_terminal_cycle_before_stop_capture(&doc, &fresh)
                .unwrap()
                .0,
            StopCaptureReopen::Reopened
        );
        assert_ne!(
            agent_doc_cycle_state_io::load(&doc)
                .unwrap()
                .unwrap()
                .cycle_id,
            previous.cycle_id
        );
    }

    /// `#stophookprojectionreuse`: queue-closeout classification must consume
    /// the cycle observation already made by the terminal-reopen check. The
    /// prior second load could fall back from a busy controller to a full cold
    /// ledger replay and exhaust the Stop hook's internal budget.
    #[test]
    fn queue_synthetic_classification_reuses_terminal_reopen_cycle_observation() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        let content = fs::read_to_string(&doc).unwrap();
        let opened =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&content), Some(&content))
                .unwrap();
        let payload = agent_doc_template::replay_guard::classify_replay_payload(
            "### Re: Hello — gpt-5\n\nCompleted the requested work.\n",
        );

        let (outcome, observed) =
            reopen_terminal_cycle_before_stop_capture(&doc, &payload).unwrap();

        assert_eq!(outcome, StopCaptureReopen::NotNeeded);
        assert!(observed.read);
        let Some(observed) = observed.cycle else {
            panic!("terminal-reopen check must return its cycle observation");
        };
        assert_eq!(observed.cycle_id, opened.cycle_id);
        let reused = cycle_for_queue_classification_with(
            true,
            StopCycleObservation::observed(Some(observed)),
            || panic!("an observed cycle must not trigger a second projection read"),
        )
        .unwrap()
        .expect("observed open cycle");
        assert!(open_cycle_started_from_unchanged_file(Some(&reused)));
    }

    #[test]
    fn blocked_payload_does_not_add_a_cycle_projection_read_before_early_return() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        let payload = agent_doc_template::replay_guard::classify_replay_payload("");

        let (outcome, observed) =
            reopen_terminal_cycle_before_stop_capture(&doc, &payload).unwrap();

        assert_eq!(outcome, StopCaptureReopen::NotNeeded);
        assert!(!observed.read);
    }

    fn write_claimed_subagent_queue_doc(dir: &tempfile::TempDir, status: &str) -> PathBuf {
        let doc = dir.path().join("task.md");
        let content = format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Exchange\n\n\
<!-- agent:exchange patch=append -->\n\
### Re: recovered response\n\n\
{status}\n\
<!-- /agent:exchange -->\n\n\
## Queue\n\n\
<!-- agent:queue -->\n\
- ~~do [#done]~~\n\
- do [#held]\n\
<!-- /agent:queue -->\n\n\
## Backlog\n\n\
<!-- agent:backlog -->\n\
- [ ] [#held] Pin the released gitlinks after the other sessions settle.\n\
<!-- /agent:backlog -->\n"
        );
        fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        doc
    }

    /// `#fixlazilycodex` (tasks/software/lazily.md, cycle-1791827706347): the
    /// only queue head was claimed by a subagent worker, the cycle had
    /// converged and committed, and Codex's closing status was already in HEAD.
    /// The Stop hook read the claimed head as session prompt debt, reopened the
    /// committed cycle, and failed closed ("post-commit Stop payload is already
    /// materialized in HEAD"); the three Stops before it had each captured a
    /// fresh status line as a `### Re: recovered response`. Now the claimed head
    /// is not prompt debt and the Stop is allowed with no capture.
    #[test]
    fn committed_stop_with_claimed_head_and_payload_in_head_allows_without_capture() {
        let dir = setup_project();
        let status =
            "Cycle `cycle-1` converged and committed successfully. No queue work is drainable.";
        let doc = write_claimed_subagent_queue_doc(&dir, status);
        init_git_repo(dir.path(), &doc);
        agent_doc_queue_io::queue_claim::claim(&doc, "do [#held]", "subagent:held", 3600).unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#held]",
            "subagent:held",
            "worker:held",
            3600,
            1,
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-1");
        let committed_cycle = complete_run(&doc);
        let before = fs::read_to_string(&doc).unwrap();

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: status.to_string(),
            stop_hook_active: false,
        })
        .expect("a Stop after a committed closeout must never fail closed");

        assert_eq!(response, StopResponse::AllowExit);
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            before,
            "no recovered response"
        );
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        assert_eq!(
            agent_doc_cycle_state_io::load(&doc)
                .unwrap()
                .unwrap()
                .cycle_id,
            committed_cycle,
            "the committed cycle must not be reopened"
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !ops.contains("codex_stop_post_commit_prompt_cycle_reopened"),
            "{ops}"
        );
    }

    /// A worker can report after the coordinator's predecessor cycle commits
    /// (and even after that coordinator session is replaced). Unlike a running
    /// attempt, this ☑️ row is coordinator writeback debt: Stop must hand it
    /// back instead of accepting the already-committed status and stranding the
    /// result in the outbox.
    #[test]
    fn committed_stop_with_reported_head_hands_back_writeback_debt() {
        let dir = setup_project();
        let status =
            "Cycle `cycle-1` converged and committed successfully. No queue work is drainable.";
        let doc = write_claimed_subagent_queue_doc(&dir, status);
        init_git_repo(dir.path(), &doc);
        agent_doc_queue_io::queue_claim::claim(&doc, "do [#held]", "subagent:held", 3600).unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            "do [#held]",
            "subagent:held",
            "worker:held",
            3600,
            1,
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-1");
        let committed_cycle = complete_run(&doc);

        agent_doc_queue_io::queue_claim::report_attempt(&doc, "do [#held]", Some(1)).unwrap();
        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: status.to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert!(
            matches!(&response, StopResponse::ContinueTurn { reason, .. }
                if reason.contains("do [#held]")),
            "{response:?}\n{}",
            fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default()
        );
        let cycle = agent_doc_cycle_state_io::load(&doc)
            .unwrap()
            .expect("reported writeback debt retains a cycle record");
        if cycle.cycle_id != committed_cycle {
            assert_eq!(cycle.phase.as_str(), "preflight_started");
            assert_eq!(
                cycle.last_event,
                agent_doc_cycle_state_io::CODEX_STOP_STEERING_CONTINUATION_EVENT,
            );
            assert!(cycle.capture_id.is_none());
            assert!(cycle.response_sha256.is_none());
        }
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        let claims = agent_doc_queue_io::queue_claim::claim_states_for_content(
            &doc,
            &fs::read_to_string(&doc).unwrap(),
        )
        .unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(
            claims[0].state,
            agent_doc_queue::queue_claim::QueueClaimState::Reported,
            "writeback debt remains fenced from redispatch"
        );
    }

    /// `#fixlazilycodex`: the same committed closeout with an unresolved
    /// exchange prompt is real session work. The committed status is not its
    /// answer, so the hook neither reopens/captures nor fails closed: it hands
    /// the prompt back in-pane.
    #[test]
    fn committed_stop_with_open_prompt_and_payload_in_head_hands_back_without_capture() {
        let dir = setup_project();
        let status =
            "Cycle `cycle-1` converged and committed successfully. No queue work is drainable.";
        let doc = write_claimed_subagent_queue_doc(
            &dir,
            &format!("{status}\n\n❯ Explain the release pin order"),
        );
        init_git_repo(dir.path(), &doc);
        agent_doc_queue_io::queue_claim::claim(&doc, "do [#held]", "subagent:held", 3600).unwrap();
        track_doc(&dir, &doc, "turn-1");
        let committed_cycle = complete_run(&doc);
        let before = fs::read_to_string(&doc).unwrap();

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: status.to_string(),
            stop_hook_active: false,
        })
        .expect("a committed payload is never a fail-closed error");

        assert!(
            matches!(&response, StopResponse::ContinueTurn { reason, .. }
                if reason.contains("Explain the release pin order")),
            "{response:?}\n{}",
            fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default()
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), before);
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        assert_eq!(
            agent_doc_cycle_state_io::load(&doc)
                .unwrap()
                .unwrap()
                .cycle_id,
            committed_cycle
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_post_commit_payload_already_committed"),
            "{ops}"
        );
        assert!(
            !ops.contains("codex_stop_post_commit_prompt_cycle_reopened"),
            "{ops}"
        );
    }

    #[test]
    fn post_commit_reopen_records_current_authority_not_head_as_file_baseline() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        init_git_repo(dir.path(), &doc);
        let head = fs::read_to_string(&doc).unwrap();
        let previous =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&head), Some(&head)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&head),
            Some(&head),
        )
        .unwrap();

        let current = head.replace("❯ Hello", "❯ Prompt from current authority");
        fs::write(&doc, &current).unwrap();
        let payload = agent_doc_template::replay_guard::classify_replay_payload(
            "### Re: Prompt from current authority — gpt-5\n\nDone.\n",
        );

        assert_eq!(
            reopen_terminal_cycle_before_stop_capture(&doc, &payload)
                .unwrap()
                .0,
            StopCaptureReopen::Reopened
        );

        let reopened = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_ne!(reopened.cycle_id, previous.cycle_id);
        assert_eq!(
            reopened.snapshot_hash.as_deref(),
            Some(agent_doc_hash::content_hash(&head).as_str())
        );
        assert_eq!(
            reopened.file_hash.as_deref(),
            Some(agent_doc_hash::content_hash(&current).as_str())
        );
        assert_ne!(reopened.snapshot_hash, reopened.file_hash);
        assert_eq!(
            reopened.queue_selection_authority,
            agent_doc_cycle_state_io::QueueSelectionAuthority::OutOfBandCloseout,
            "Stop auto-reopen must not inherit unrelated visible queue markers",
        );
        assert!(reopened.selected_free_text_queue_heads.is_empty());
    }

    #[test]
    fn stop_does_not_replay_a_restatement_over_the_turns_committed_cycle() {
        // `#fpestopreplay`: the turn's own cycle committed its answer, then a
        // fresh prompt diff appeared (a recurring queue head), so session-check
        // is interrupted. Codex's closing chat message restates the committed
        // answer; it must not reopen a cycle and land in the document.
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        let seeded = fs::read_to_string(&doc).unwrap().replace(
            "❯ Hello\n<!-- /agent:exchange -->",
            "❯ Hello\n\n### Re: Hello — gpt-5\n\nInitial response.\n<!-- /agent:exchange -->",
        );
        fs::write(&doc, &seeded).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &seeded,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        let turn_cycle =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original))
                .unwrap();
        track_doc(&dir, &doc, "turn-1");
        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: "Answer the recurring review head.".to_string(),
        })
        .unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(&original),
            Some(&original),
            "response-sha",
            None,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        let root = project_root_for(dir.path()).unwrap();
        let tracked = load_state(&root, "codex-session").unwrap().unwrap();
        assert!(
            committed_cycle_settled_prompt_debt(&doc, &tracked).unwrap(),
            "{tracked:?}"
        );
        fs::write(
            &doc,
            original.replace(
                "<!-- /agent:exchange -->",
                "\n❯ Review the recurring head again\n<!-- /agent:exchange -->",
            ),
        )
        .unwrap();
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            // `#steerinterruptexit`: `steering pending` (no Codex thread in the
            // environment) or the active-session drift `INTERRUPTED` (a Codex
            // thread bound); the Stop hook takes the same path for both.
            agent_doc_session_check_io::SessionCheckStatus::Interrupted(message)
            | agent_doc_session_check_io::SessionCheckStatus::SteeringPending(message) => {
                assert!(is_committed_prompt_diff_interruption(&message), "{message}");
            }
            other => panic!("expected committed prompt-diff session-check status, got {other:?}"),
        }

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Closing console status restating the committed answer."
                .to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert!(
            matches!(&response, StopResponse::ContinueTurn { reason, .. }
                if reason.contains("fresh unresolved exchange work")),
            "the fresh diff must be handed back in-pane: {response:?}"
        );
        let content = fs::read_to_string(&doc).unwrap();
        assert!(
            !content.contains("Closing console status"),
            "the restatement must not be written into the document:\n{content}"
        );
        let cycle = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(
            cycle.cycle_id, turn_cycle.cycle_id,
            "no cycle may be reopened"
        );
        assert_eq!(cycle.phase.as_str(), "committed");
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_post_commit_replay_skipped"),
            "{ops}"
        );
        assert!(
            !ops.contains("codex_stop_post_commit_prompt_cycle_reopened"),
            "{ops}"
        );
    }

    /// `#steeringwake`: the committed-prompt-diff branch is selected when
    /// session-check returns `SteeringPending`, so it must yield to the same
    /// ready supervisor as the clean-session post-commit prompt path instead of
    /// surfacing Codex's `Blocked by hook` continuation.
    #[test]
    fn stop_yields_committed_prompt_diff_to_ready_supervisor() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        let seeded = fs::read_to_string(&doc).unwrap().replace(
            "❯ Hello\n<!-- /agent:exchange -->",
            "❯ Hello\n\n### Re: Hello — gpt-5\n\nInitial response.\n<!-- /agent:exchange -->",
        );
        fs::write(&doc, &seeded).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &seeded,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        let predecessor =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original))
                .unwrap();
        track_doc(&dir, &doc, "turn-1");
        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: "Answer the recurring review head.".to_string(),
        })
        .unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(&original),
            Some(&original),
            "response-sha",
            None,
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        let fresh_prompt = "release + publish latest updates";
        fs::write(
            &doc,
            original.replace(
                "<!-- /agent:exchange -->",
                &format!("\n❯ {fresh_prompt}\n<!-- /agent:exchange -->"),
            ),
        )
        .unwrap();
        invalidate_stop_document_cache();

        let reason = match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Interrupted(message)
            | agent_doc_session_check_io::SessionCheckStatus::SteeringPending(message) => message,
            other => panic!("expected committed prompt-diff session-check status, got {other:?}"),
        };
        assert!(is_committed_prompt_diff_interruption(&reason), "{reason}");

        let response = committed_prompt_diff_background_handoff_response(&doc, &reason)
            .unwrap()
            .expect("committed prompt diff response");

        assert_eq!(response, StopResponse::AllowExit);
        let still_predecessor = agent_doc_cycle_state_io::load(&doc)
            .unwrap()
            .expect("committed predecessor");
        assert_eq!(still_predecessor.cycle_id, predecessor.cycle_id);
        assert_eq!(still_predecessor.phase.as_str(), "committed");
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains(fresh_prompt));
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_post_commit_steering_background_handoff")
                && ops.contains("successor_opened=false")
                && ops.contains("action=allow_exit")
                && !ops.contains("codex_stop_post_commit_prompt_cycle_reopened"),
            "{ops}"
        );
    }

    #[test]
    fn stop_reopens_and_closes_prompt_debt_observed_after_cycle_committed() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        let previous =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original))
                .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        track_doc(&dir, &doc, "turn-2");
        apply_user_prompt_submit(&UserPromptSubmitInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-2".to_string(),
            cwd: dir.path().display().to_string(),
            prompt: "A genuinely new prompt after closeout.".to_string(),
        })
        .unwrap();

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-2".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Unpersisted answer.".to_string(),
            stop_hook_active: false,
        })
        .unwrap();

        assert!(matches!(response, StopResponse::AllowExit), "{response:?}");
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("Unpersisted answer."),
            "post-commit response was not written"
        );
        let closed = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(closed.phase.as_str(), "committed");
        assert_ne!(closed.cycle_id, previous.cycle_id);
        let capture = agent_doc_capture_io::load_by_id(&doc, &closed.cycle_id)
            .unwrap()
            .expect("fresh cycle capture");
        assert_eq!(capture.cycle_id, closed.cycle_id);
        assert!(capture.response_body.contains("Unpersisted answer."));
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_auto_close_success source=strict_replay_receipt"),
            "Stop must consume strict repair's successful closeout receipt"
        );
        assert_eq!(
            ops.matches("terminal_closeout_proof_recorded ").count(),
            1,
            "the post-commit follow-up must run only one full closeout"
        );
        let current = fs::read_to_string(&doc).unwrap();
        assert!(agent_doc_flow_io::closeout::replay_closeout_still_proven(&doc, &current).unwrap());
        assert!(
            !agent_doc_flow_io::closeout::replay_closeout_still_proven(
                &doc,
                &format!("{current}\nA new operator edit.\n"),
            )
            .unwrap(),
            "an intervening visible edit must invalidate receipt reuse"
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &format!("{current}\nChanged baseline.\n"),
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        assert!(
            !agent_doc_flow_io::closeout::replay_closeout_still_proven(&doc, &current).unwrap(),
            "changed snapshot evidence must invalidate receipt reuse"
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &current,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        assert!(
            agent_doc_capture_io::load_by_id(&doc, &previous.cycle_id)
                .unwrap()
                .is_none(),
            "the new response must not be captured under the terminal predecessor"
        );
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&current), Some(&current)).unwrap();
        assert!(
            !agent_doc_flow_io::closeout::replay_closeout_still_proven(&doc, &current).unwrap(),
            "a new cycle must supersede the old receipt even with unchanged content"
        );
    }

    fn transcript_record(kind: &str, content: serde_json::Value) -> String {
        serde_json::json!({"type": kind, "message": {"role": kind, "content": content}}).to_string()
    }

    fn schedule_wakeup(prompt: &str) -> String {
        transcript_record(
            "assistant",
            serde_json::json!([{"type": "tool_use", "name": "ScheduleWakeup",
                "input": {"delaySeconds": 60, "prompt": prompt}}]),
        )
    }

    /// `#stoploopalreadyarmed`: this session, 2026-09-29. Every drained item
    /// ended with a "Stop hook blocking error" asking for a `/loop` re-entry
    /// the turn had already scheduled with `ScheduleWakeup`.
    #[test]
    fn a_scheduled_loop_reentry_arms_the_continuation() {
        let file = Path::new("/work/tasks/agent-doc/agent-doc-bugs.md");
        let loop_prompt = "/loop agent-doc /work/tasks/agent-doc/agent-doc-bugs.md";
        let turn_start = transcript_record(
            "user",
            serde_json::json!("<command-name>/loop</command-name>"),
        );
        let feedback = transcript_record(
            "user",
            serde_json::json!(
                "Stop hook feedback:\nagent-doc Stop hook kept the active queue moving"
            ),
        );
        let tool_result = transcript_record(
            "user",
            serde_json::json!([{"type": "tool_result", "content": "Next wakeup scheduled"}]),
        );

        let armed = [
            turn_start.clone(),
            schedule_wakeup(loop_prompt),
            tool_result.clone(),
            feedback.clone(),
        ]
        .join("\n");
        assert!(transcript_tail_arms_loop_reentry(&armed, file));

        // Stop-hook feedback before the wake-up is still inside the same turn.
        let after_feedback = [
            turn_start.clone(),
            feedback,
            schedule_wakeup(loop_prompt),
            tool_result.clone(),
        ]
        .join("\n");
        assert!(transcript_tail_arms_loop_reentry(&after_feedback, file));

        // A new operator prompt after the wake-up starts a new turn.
        let operator = transcript_record(
            "user",
            serde_json::json!("Also fix the Stop hook error in this session"),
        );
        let superseded = [schedule_wakeup(loop_prompt), tool_result.clone(), operator].join("\n");
        assert!(!transcript_tail_arms_loop_reentry(&superseded, file));

        // `#stoplooparmednotify`: a background-task notification wakes the
        // session without being an operator prompt, so a wake-up armed in the
        // previous turn still covers this one.
        let notification = transcript_record(
            "user",
            serde_json::json!(
                "<task-notification>\n<task-id>a1</task-id>\n<status>completed</status>\n</task-notification>"
            ),
        );
        let across_notification = [
            schedule_wakeup(loop_prompt),
            tool_result.clone(),
            notification,
        ]
        .join("\n");
        assert!(transcript_tail_arms_loop_reentry(
            &across_notification,
            file
        ));

        // A wake-up for another document, or a non-loop prompt, arms nothing.
        let other = [
            turn_start.clone(),
            schedule_wakeup("/loop agent-doc /work/tasks/other.md"),
        ]
        .join("\n");
        assert!(!transcript_tail_arms_loop_reentry(&other, file));
        let not_loop = [turn_start, schedule_wakeup("check the deploy")].join("\n");
        assert!(!transcript_tail_arms_loop_reentry(&not_loop, file));
    }

    /// `#queuetypingsteer`: src/haiven-dev/tasks/api.md, 2026-09-29. Operator
    /// typing inside an existing queue item is reported as `content_edit`. The
    /// recursive Stop must hand it back as steering to answer in-pane, not stop
    /// with "already continued once".
    #[test]
    fn a_committed_content_edit_is_handed_back_as_steering() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        let reason = "[session-check] INTERRUPTED: cycle `cycle-1` is `committed` (commit_success), repaired committed historical committed_capture snapshot drift, but the document still has unresolved prompt-bearing user changes with no new agent-doc cycle started: content_edit: Even if formal logic code is not directly understandable, agents should explain the invariants.\nThis is realtime operator steering, not a failed closeout";

        let response = committed_prompt_diff_stop_response(&doc, reason, true)
            .unwrap()
            .expect("content_edit steering after a commit must be handed back in-pane");
        assert!(
            matches!(&response, StopResponse::ContinueTurn { reason, .. }
                if reason.contains("fresh unresolved exchange work")
                    && reason.contains("Even if formal logic code is not directly understandable")),
            "{response:?}"
        );
    }

    /// `#claimedstopforward`: agent-doc-bugs.md, 2026-10-14. The mid-turn hook
    /// had already classified a newly added queue prompt as
    /// `forward_to_owner` for its live subagent claim. After the predecessor
    /// committed, Stop re-read the same diff as fresh coordinator work and
    /// emitted "Blocked by hook". The typed claim routing remains authoritative
    /// at Stop; releasing the claim makes the exact same prompt actionable again.
    #[test]
    fn committed_claimed_prompt_diff_stops_quietly_until_claim_is_released() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &[]);
        init_git_repo(dir.path(), &doc);
        complete_run(&doc);

        let prompt = "Can we guide subagents to surface prompts and permission requests?";
        let current = fs::read_to_string(&doc).unwrap().replace(
            "<!-- /agent:queue -->",
            &format!("- {prompt}\n<!-- /agent:queue -->"),
        );
        fs::write(&doc, &current).unwrap();
        agent_doc_queue_io::queue_claim::claim(
            &doc,
            prompt,
            "subagent:subagent_prompt_permissions",
            3600,
        )
        .unwrap();

        // `#selfsteer`: the row is exactly the text it was claimed with, so
        // steering retires its addition as the claimer's own bookkeeping.
        let pending =
            agent_doc_session_check_io::midturn_steering::pending_steering_items(&doc, &current);
        assert!(pending.is_empty(), "{pending:?}");

        let reason = format!(
            "[session-check] INTERRUPTED: cycle `cycle-1` is `committed` (commit_success), but the document still has unresolved prompt-bearing user changes with no new agent-doc cycle started; prompt_target: {prompt}"
        );
        assert!(is_committed_prompt_diff_interruption(&reason), "{reason}");
        assert_eq!(
            committed_prompt_diff_stop_response(&doc, &reason, false).unwrap(),
            Some(StopResponse::AllowExit),
            "claimed worker steering must not be re-admitted as coordinator work"
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_committed_prompt_diff_forwarded_to_claim_owners"),
            "{ops}"
        );

        agent_doc_queue_io::queue_claim::release(&doc, prompt).unwrap();
        let response = committed_prompt_diff_stop_response(&doc, &reason, false)
            .unwrap()
            .expect("released prompt must re-enter");
        assert!(
            matches!(&response, StopResponse::ContinueTurn { reason, .. }
                if reason.contains("fresh unresolved exchange work")
                    && reason.contains(prompt)),
            "{response:?}"
        );
    }

    /// `#reportedrelease`: src/haiven-dev/tasks/docs.md, 2026-10-15. The
    /// coordinator released `subagent:page-status-enum` when it reported and
    /// stopped with the answer only in chat. Stop bounced it to "answer" the
    /// line as fresh work, without the strike contract: the agent persisted a
    /// `### Re:` answer, the line stayed queued, and steering re-offered it to
    /// a NEW subagent. A reported release now carries a receipt: Stop names
    /// the worker's unpersisted result and the exact attempt-fenced strike
    /// (`#closeoutguidanceagree`), and steering routes it `persist_reported`,
    /// never `subagent`.
    #[test]
    fn committed_reported_release_names_the_unpersisted_worker_result_and_strike() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &[]);
        init_git_repo(dir.path(), &doc);
        complete_run(&doc);

        let prompt = "Does the page status enum have an archived value? What are the values?";
        let current = fs::read_to_string(&doc).unwrap().replace(
            "<!-- /agent:queue -->",
            &format!("- {prompt}\n<!-- /agent:queue -->"),
        );
        fs::write(&doc, &current).unwrap();
        agent_doc_queue_io::queue_claim::claim(&doc, prompt, "subagent:page-status-enum", 3600)
            .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            prompt,
            "subagent:page-status-enum",
            "worker:page-status-enum",
            3600,
            1,
        )
        .unwrap();
        agent_doc_queue_io::claim_release_receipt::capture_response_for_attempt(
            &doc,
            prompt,
            1,
            "The page status enum values were inspected and reported.",
        )
        .unwrap();
        agent_doc_queue_io::claim_release_receipt::release(
            &doc,
            prompt,
            agent_doc_queue_io::claim_release_receipt::ReleaseKind::Reported,
        )
        .unwrap()
        .expect("the worker's claim is released");

        let pending =
            agent_doc_session_check_io::midturn_steering::pending_steering_items(&doc, &current);
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!(pending[0].dispatch.as_str(), "persist_reported");
        assert_eq!(
            pending[0].owner.as_deref(),
            Some("subagent:page-status-enum")
        );
        let rendered =
            agent_doc_session_check_io::midturn_steering::render_pending_steering_items(&pending)
                .unwrap();
        assert!(!rendered.contains("DISPATCH NOW"), "{rendered}");

        let reason = format!(
            "[session-check] INTERRUPTED: cycle `cycle-1` is `committed` (commit_success), but the document still has unresolved prompt-bearing user changes with no new agent-doc cycle started; prompt_target: {prompt}"
        );
        let response = committed_prompt_diff_stop_response(&doc, &reason, false)
            .unwrap()
            .expect("an unpersisted reported result must be handed back");
        let StopResponse::ContinueTurn { reason, .. } = &response else {
            panic!("expected a block: {response:?}");
        };
        assert!(
            reason.contains("subagent:page-status-enum already reported"),
            "{reason}"
        );
        // `#closeoutguidanceagree`: the receipt names the exact attempt, so the
        // bounce names the same attempt-fenced strike session-check does.
        assert!(
            reason.contains(&format!(
                "write the result to `agent:exchange` with `agent-doc finalize {disp}`, then strike the reported row with `agent-doc queue consume {disp} --ack-text '{prompt}' --ack-owner 'subagent:page-status-enum#1'`",
                disp = doc.display()
            )),
            "the bounce must carry the command that strikes the line: {reason}"
        );
        assert!(!reason.contains("--ack-id"), "{reason}");
        assert!(
            reason.contains("Do NOT dispatch a new subagent"),
            "{reason}"
        );
        assert!(
            !reason.contains("fresh unresolved exchange work"),
            "{reason}"
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_committed_prompt_diff_reported_worker_unpersisted"),
            "{ops}"
        );

        // A requeue (abandoned work) returns the line to ordinary fresh work,
        // still with the strike contract for a queue line.
        agent_doc_queue_io::queue_claim::claim(&doc, prompt, "subagent:retry", 3600).unwrap();
        agent_doc_queue_io::claim_release_receipt::release(
            &doc,
            prompt,
            agent_doc_queue_io::claim_release_receipt::ReleaseKind::Requeue,
        )
        .unwrap();
        let response = committed_prompt_diff_stop_response(&doc, &reason_for(prompt), false)
            .unwrap()
            .expect("requeued line re-enters");
        let StopResponse::ContinueTurn { reason, .. } = &response else {
            panic!("expected a block: {response:?}");
        };
        assert!(
            reason.contains("fresh unresolved exchange work"),
            "{reason}"
        );
        assert!(
            reason.contains(&format!("`> **Queue prompt:** {prompt}`")),
            "{reason}"
        );
    }

    fn reason_for(prompt: &str) -> String {
        format!(
            "[session-check] INTERRUPTED: cycle `cycle-1` is `committed` (commit_success), but the document still has unresolved prompt-bearing user changes with no new agent-doc cycle started; prompt_target: {prompt}"
        )
    }

    /// A claimed item may share one post-commit diff with genuine fresh work.
    /// Only the externally owned item is excluded; Stop must still hand the
    /// unclaimed prompt back to the coordinator and name that prompt.
    #[test]
    fn committed_mixed_prompt_diff_reenters_for_unclaimed_work() {
        let dir = setup_project();
        let doc = write_auto_queue_doc(&dir, &[]);
        init_git_repo(dir.path(), &doc);
        complete_run(&doc);

        let claimed = "Worker-owned permission prompt";
        let unclaimed = "Operator follow-up still needs the coordinator";
        let current = fs::read_to_string(&doc).unwrap().replace(
            "<!-- /agent:queue -->",
            &format!("- {claimed}\n- {unclaimed}\n<!-- /agent:queue -->"),
        );
        fs::write(&doc, &current).unwrap();
        agent_doc_queue_io::queue_claim::claim(&doc, claimed, "subagent:permissions", 3600)
            .unwrap();

        // `#selfsteer`: the claimed row's unchanged addition is the claimer's
        // own bookkeeping; only the unclaimed prompt remains pending.
        let pending =
            agent_doc_session_check_io::midturn_steering::pending_steering_items(&doc, &current);
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!(pending[0].verbatim, unclaimed, "{pending:?}");
        assert_ne!(pending[0].dispatch.as_str(), "forward_to_owner");

        let reason = format!(
            "[session-check] INTERRUPTED: cycle `cycle-1` is `committed` (commit_success), but the document still has unresolved prompt-bearing user changes with no new agent-doc cycle started; prompt_target: {claimed}"
        );
        let response = committed_prompt_diff_stop_response(&doc, &reason, false)
            .unwrap()
            .expect("unclaimed work must re-enter");
        assert!(
            matches!(&response, StopResponse::ContinueTurn { reason, .. }
                if reason.contains(unclaimed) && !reason.contains(claimed)),
            "{response:?}"
        );
    }

    #[test]
    fn recursive_stop_reopens_and_closes_committed_cycle_fresh_prompt() {
        let dir = setup_project();
        let doc = write_template_doc(&dir);
        let seeded = fs::read_to_string(&doc).unwrap().replace(
            "❯ Hello\n<!-- /agent:exchange -->",
            "❯ Hello\n\n### Re: Hello — gpt-5\n\nInitial response.\n<!-- /agent:exchange -->",
        );
        fs::write(&doc, &seeded).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &seeded,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        let original = fs::read_to_string(&doc).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(&original), Some(&original)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit",
            Some(&original),
            Some(&original),
        )
        .unwrap();
        let prompt_edit = original.replace(
            "<!-- /agent:exchange -->",
            "\n❯ • Hook stopped\n<!-- /agent:exchange -->",
        );
        fs::write(&doc, prompt_edit).unwrap();
        track_doc(&dir, &doc, "turn-1");

        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            // `#steerinterruptexit`: `steering pending` (no Codex thread in the
            // environment) or the active-session drift `INTERRUPTED` (a Codex
            // thread bound); the Stop hook takes the same path for both.
            agent_doc_session_check_io::SessionCheckStatus::Interrupted(message)
            | agent_doc_session_check_io::SessionCheckStatus::SteeringPending(message) => {
                assert!(is_committed_prompt_diff_interruption(&message), "{message}");
            }
            other => panic!("expected committed prompt-diff session-check status, got {other:?}"),
        }

        let response = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "Recovered and closed the interrupted hook work.".to_string(),
            stop_hook_active: true,
        })
        .unwrap();

        assert_eq!(response, StopResponse::AllowExit);
        let closed = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(closed.phase.as_str(), "committed");
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("Recovered and closed the interrupted hook work."),
            "recursive Stop must reopen the terminal predecessor and persist the response instead of prescribing finalize against a committed cycle"
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_post_commit_prompt_cycle_reopened")
                && ops.contains("codex_stop_post_commit_prompt_auto_closed"),
            "recursive Stop must cross the same binary-owned reopen/close path as the first Stop attempt:\n{ops}"
        );
    }

    /// `#stopsteeringafterabandon`: agent-doc-bugs.md, 2026-10-14. The first
    /// Stop failed while an operator edit temporarily fragmented the exchange;
    /// owner release then abandoned the empty preflight. The recursive Stop
    /// still carried settled steering, but the generic recursion bound ended
    /// the turn with "already continued once". It must instead mint one
    /// successor cycle and let that same recursive Stop chain close it.
    #[test]
    fn recursive_stop_opens_and_closes_successor_after_empty_cycle_abandoned_with_steering() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        let committed = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Earlier prompt\n\n",
            "### Re: Earlier prompt — gpt-5\n\n",
            "Earlier response.\n",
            "<!-- /agent:exchange -->\n",
        );
        fs::write(&doc, committed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);

        let abandoned =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(committed), Some(committed))
                .unwrap();
        agent_doc_cycle_state_io::mark_abandoned(
            &doc,
            "cancel_preflight_cycle_abandoned",
            Some(committed),
            Some(committed),
        )
        .unwrap();
        let with_steering = committed.replace(
            "<!-- /agent:exchange -->",
            "\n❯ Diagnose the recursive Stop stall.\n<!-- /agent:exchange -->",
        );
        fs::write(&doc, &with_steering).unwrap();
        track_doc(&dir, &doc, "turn-1");

        let continued = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: "The prior Stop reported its recovery boundary.".to_string(),
            stop_hook_active: true,
        })
        .unwrap();
        assert!(
            matches!(&continued, StopResponse::ContinueTurn { reason, .. }
                if reason.contains("opened successor cycle")
                    && reason.contains("Diagnose the recursive Stop stall")),
            "{continued:?}"
        );
        let successor = agent_doc_cycle_state_io::load(&doc)
            .unwrap()
            .expect("Stop successor cycle");
        assert_ne!(successor.cycle_id, abandoned.cycle_id);
        assert_eq!(successor.phase.as_str(), "preflight_started");
        assert_eq!(
            successor.last_event,
            agent_doc_cycle_state_io::CODEX_STOP_STEERING_CONTINUATION_EVENT
        );
        assert!(successor.capture_id.is_none());
        assert!(
            !fs::read_to_string(&doc)
                .unwrap()
                .contains("prior Stop reported"),
            "opening the successor must not capture the predecessor's status text"
        );

        let closed = apply_stop(&StopInput {
            session_id: "codex-session".to_string(),
            turn_id: "turn-1".to_string(),
            cwd: dir.path().display().to_string(),
            last_assistant_message: concat!(
                "<!-- patch:exchange -->\n",
                "### Re: recursive Stop stall — gpt-5\n\n",
                "The successor-cycle handoff now continues automatically.\n",
                "<!-- /patch:exchange -->\n",
            )
            .to_string(),
            stop_hook_active: true,
        })
        .unwrap();
        assert_eq!(closed, StopResponse::AllowExit);
        let terminal = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(terminal.cycle_id, successor.cycle_id);
        assert_eq!(terminal.phase.as_str(), "committed");
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("successor-cycle handoff now continues automatically")
        );
        let ops = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("codex_stop_abandoned_steering_successor_opened")
                && ops.contains("codex_stop_steering_continuation_auto_closed"),
            "{ops}"
        );
    }

    /// A Claude Stop worker that resolves `doc`, then stalls past any budget
    /// the way a controller read stalled on haiven-dev (2026-11-23).
    fn stalled_claude_stop(
        doc: PathBuf,
    ) -> impl FnOnce() -> Result<(serde_json::Value, Option<SubagentQuotaBlockApplied>)> + Send + 'static
    {
        move || {
            note_claude_stop_document(&doc);
            stop_phase("claude_stop_transient_closeout_assess");
            std::thread::sleep(std::time::Duration::from_secs(5));
            Ok((serde_json::json!({ "late": true }), None))
        }
    }

    /// `#claudestopbudget` (haiven-dev `tasks/sdk/sdk-dev.md`, 2026-11-23):
    /// six of twelve Stops ran past Claude Code's 15s hook timeout, were
    /// cancelled with no output, and ended the turn silently over up to 22
    /// `📥` rows. The binary now answers inside its own budget: a turn-first
    /// Stop continues the turn naming each pending row and the dispatch
    /// command; a recursive Stop ends it with a `systemMessage` naming them.
    #[test]
    fn claudestopbudget_a_stalled_stop_names_its_pending_rows_instead_of_timing_out() {
        let dir = setup_project();
        let doc = dir.path().join("sdk-dev.md");
        fs::write(
            &doc,
            "<!-- agent:queue -->\n\
- ### https://github.com/haiven-dev/haiven-api/pull/926\n\
  - 📥 #adversarial-pr\n\
- 📥 do [#pushreadmechanges]\n\
- ~~struck done row~~\n\
<!-- /agent:queue -->\n",
        )
        .unwrap();
        let budget = Some(std::time::Duration::from_millis(100));

        let first =
            run_claude_stop_within_budget(budget, false, stalled_claude_stop(doc.clone())).unwrap();
        assert!(first.timed_out);
        let context = first.response["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_else(|| panic!("a turn-first budget stop continues: {}", first.response));
        for needle in [
            "📥 #adversarial-pr",
            "📥 do [#pushreadmechanges]",
            "2 pending 📥 row(s)",
            "#claudestopbudget",
            "claude_stop_transient_closeout_assess=RUNNING_",
            &format!("agent-doc queue pool {}", doc.display()),
            "Do not send the final answer yet",
        ] {
            assert!(context.contains(needle), "missing {needle:?}: {context}");
        }
        assert!(!context.contains("struck done row"), "{context}");

        let again =
            run_claude_stop_within_budget(budget, true, stalled_claude_stop(doc.clone())).unwrap();
        assert!(again.timed_out);
        assert!(
            again.response.get("hookSpecificOutput").is_none(),
            "{}",
            again.response
        );
        let notice = again.response["systemMessage"].as_str().unwrap_or_else(|| {
            panic!("a recursive budget stop names the rows: {}", again.response)
        });
        assert!(notice.contains("📥 #adversarial-pr"), "{notice}");
        assert!(notice.contains("2 pending 📥 row(s)"), "{notice}");
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("claude_stop_budget_exceeded")
                && log.contains("action=continue_turn")
                && log.contains("action=allow_final_answer"),
            "{log}"
        );
    }

    /// `#claudestopbudget`: a Stop that finishes inside its budget answers
    /// exactly as before, and one that stalls before resolving the document
    /// still tells the operator the check did not finish.
    #[test]
    fn claudestopbudget_a_prompt_answer_passes_through_and_an_unresolved_stall_is_still_visible() {
        let fast =
            run_claude_stop_within_budget(Some(std::time::Duration::from_secs(30)), false, || {
                Ok((serde_json::json!({ "decided": true }), None))
            })
            .unwrap();
        assert!(!fast.timed_out);
        assert_eq!(fast.response, serde_json::json!({ "decided": true }));

        let unresolved = run_claude_stop_within_budget(
            Some(std::time::Duration::from_millis(50)),
            false,
            || {
                std::thread::sleep(std::time::Duration::from_secs(5));
                Ok((serde_json::json!({}), None))
            },
        )
        .unwrap();
        assert!(unresolved.timed_out);
        let notice = unresolved.response["systemMessage"].as_str().unwrap();
        assert!(
            notice.contains("pending rows could not be named"),
            "{notice}"
        );
        assert_eq!(
            resolve_claude_stop_hook_budget(None),
            std::time::Duration::from_secs(CLAUDE_STOP_HOOK_BUDGET_SECS)
        );
        assert_eq!(
            resolve_claude_stop_hook_budget(Some("0")),
            std::time::Duration::from_secs(CLAUDE_STOP_HOOK_BUDGET_SECS)
        );
        assert_eq!(
            resolve_claude_stop_hook_budget(Some("4")),
            std::time::Duration::from_secs(4)
        );
    }

    /// An sdk-dev-scale session document (`#claudestopbudget`): 30 `subagents`
    /// run queues holding 60 live rows (some nested, some `📥`), a large
    /// `agent:loose-ends` section, and an `agent:exchange` of 120+ response
    /// cells, each echoing a queue prompt. Over 260 KB, like haiven-dev
    /// `tasks/sdk/sdk-dev.md` when its Stop overran.
    fn sdk_dev_scale_document() -> String {
        let mut doc = String::from(
            "---\nsession: sid\nagent_doc_format: template\nqueue: go\n---\n\n\
## Status <!-- agent:status patch=replace -->\nworking\n<!-- /agent:status -->\n\n\
## Loose ends <!-- agent:loose-ends -->\n",
        );
        for index in 0..300 {
            doc.push_str(&format!(
                "- loose end {index}: reconcile the release notes for repository {index} once \
                 its preview tag lands and the promotion runbook names the new version.\n"
            ));
        }
        doc.push_str("<!-- /agent:loose-ends -->\n\n");
        for run in 0..30 {
            doc.push_str(&format!(
                "## run-{run} <!-- agent:run id=\"run-{run}\" subagents keep go -->\n"
            ));
            doc.push_str(&format!(
                "- 📥 address the review threads on pull request {run} and push the fix\n"
            ));
            doc.push_str(&format!(
                "- investigate why the nightly job for repository {run} skipped its \
                 promotion step and report the cause\n"
            ));
            doc.push_str("<!-- /agent:run -->\n\n");
        }
        doc.push_str("## Exchange <!-- agent:exchange patch=append -->\n");
        let mut cell = 0;
        while doc.len() < 270 * 1024 {
            let run = cell % 30;
            doc.push_str(&format!(
                "### Re: run-{run} cycle {cell} — claude\n\n\
> **Queue prompt:** investigate why the nightly job for repository {run} skipped its \
promotion step on cycle {cell}\n\n\
**Summary:** The nightly job for repository {run} ran its build and tests, then skipped \
promotion because the release branch had not advanced since the previous cycle. Nothing \
was published, and the next run promotes once the branch moves.\n\n\
**What changed:** none. **Verification:** read the workflow log for cycle {cell}; the \
promotion step reported `skipped: no new commits`. **Notes:** the skip is expected. \
**Next actions:** none.\n\n"
            ));
            cell += 1;
        }
        doc.push_str("<!-- /agent:exchange -->\n");
        doc
    }

    /// `#claudestopbudget` (haiven-dev `tasks/sdk/sdk-dev.md`, 2026-11-24): the
    /// Stop overran its 11s budget with `claude_stop_cycle_gates=9578ms`, and
    /// the transient-closeout assessment was cut off, so the turn ended over a
    /// live `📥` row with "its Stop check did not finish again". Profiling a
    /// copy of the document with its real claim/receipt/lineage ledgers showed
    /// why: every gate re-derived the same queue projections (the subagent
    /// ownership plan alone ~1s, built more than four times), and every
    /// residue check re-parsed every queue body and rescanned the exchange per
    /// live row.
    ///
    /// The whole Stop decision now reads one snapshot: each projection is
    /// derived at most once for the document's text, and the decision still
    /// reaches the transient-closeout gate, which names the `📥` rows.
    #[test]
    fn claudestopbudget_cycle_gates_derive_each_queue_projection_once_at_sdk_dev_scale() {
        use agent_doc_queue_io::state_read_scope;

        let dir = setup_project();
        let doc = dir.path().join("sdk-dev.md");
        let content = sdk_dev_scale_document();
        assert!(content.len() > 260 * 1024, "{}", content.len());
        fs::write(&doc, &content).unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        // A live worker claim installs the nested-claim steer, the read context
        // that made every claim projection reparse the document.
        agent_doc_queue_io::queue_claim::claim(
            &doc,
            "investigate why the nightly job for repository 3 skipped its promotion step and report the cause",
            "subagent:w3",
            3600,
        )
        .unwrap();
        // A clean closeout's marker, so the queue-continuation gate runs its
        // full detection as it did on sdk-dev.md.
        agent_doc_queue_io::continuation_marker::write_continuation_marker(
            &doc,
            &agent_doc_queue::queue_continuation::QueueContinuation {
                head_prompt: "📥 address the review threads on pull request 0 and push the fix"
                    .to_string(),
                head_id: None,
                reason: "fixture".to_string(),
            },
            "session-check",
        )
        .unwrap();

        state_read_scope::reset_evaluations();
        let started = std::time::Instant::now();
        let answer = claude_stop_answer_with_drain_readiness(
            &ClaudeStopInput {
                session_id: "codex-session".to_string(),
                cwd: dir.path().display().to_string(),
                stop_hook_active: false,
                transcript_path: None,
                reason: None,
                subagent_type: None,
            },
            |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor,
        )
        .unwrap();
        let elapsed = started.elapsed();
        // Projections that install the document's own claim view are derived
        // once. Those that read the caller's view are derived at most once per
        // view: inside and outside a claim projection's view.
        for (projection, bound) in [
            ("queue_attr_subagent_plan", 1),
            ("ledger_claimed_items", 1),
            ("claimed_items", 1),
            ("in_flight_claimed_items", 1),
            ("out_of_loop_items", 1),
            ("subagent_dispatch_candidates", 1),
            ("reported_items", 2),
            ("worker_owned_items", 2),
        ] {
            let evaluations = state_read_scope::evaluations(projection);
            assert!(
                evaluations <= bound,
                "{projection} was derived {evaluations} times in one Stop decision, more than {bound} (#claudestopbudget)"
            );
        }
        assert_eq!(
            state_read_scope::evaluations("queue_attr_subagent_plan"),
            1,
            "the gates must still consult the ownership plan"
        );
        // The decision reached the transient-closeout gate and named the rows.
        let reason = answer
            .into_continuation()
            .unwrap_or_else(|| panic!("live 📥 rows refuse the first Stop"))
            .reason;
        assert!(reason.contains("#transientcloseout"), "{reason}");
        assert!(
            reason.contains("📥 address the review threads on pull request"),
            "{reason}"
        );
        assert!(!state_read_scope::in_state_read_scope());
        eprintln!("[claudestopbudget] sdk-dev-scale Stop decision took {elapsed:?}");
    }

    /// `#stopnestedcwd` (haiven-dev, 2026-11-23T05:43:27Z): after `cd
    /// src/haiven-sdk` the Stop payload's cwd was a nested project with its own
    /// `.agent-doc` and `.git`. The binding lives in the enclosing project, so
    /// the hook found none and allowed the turn in 54ms over 22 `📥` rows.
    #[test]
    fn claude_stop_finds_the_session_binding_from_a_nested_project_cwd() {
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        fs::write(
            &doc,
            "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n\
<!-- agent:queue -->\n\
- 📥 still pending\n\
<!-- /agent:queue -->\n",
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let nested = dir.path().join("src/haiven-sdk");
        fs::create_dir_all(nested.join(".agent-doc/logs")).unwrap();
        fs::write(
            nested.join(".git"),
            "gitdir: ../../.git/modules/haiven-sdk\n",
        )
        .unwrap();
        assert_eq!(
            project_roots_for(&nested),
            vec![nested.canonicalize().unwrap()],
            "the fixture reproduces the nested project the hook resolved"
        );

        let roots = stop_binding_roots(&nested);
        assert_eq!(
            roots,
            vec![
                nested.canonicalize().unwrap(),
                dir.path().canonicalize().unwrap()
            ]
        );
        let continuation = apply_claude_stop(&ClaudeStopInput {
            session_id: "codex-session".to_string(),
            cwd: nested.display().to_string(),
            stop_hook_active: false,
            transcript_path: None,
            reason: None,
            subagent_type: None,
        })
        .unwrap()
        .expect("the enclosing project's binding still refuses the pending row");
        assert!(
            continuation.reason.contains("📥 still pending"),
            "{}",
            continuation.reason
        );
        // An unrelated session is still not bound anywhere.
        assert!(
            load_bound_session_for_stop(&nested, "other-session")
                .unwrap()
                .is_none()
        );
    }

    /// `#dispatchheldstop`: a recursive Stop whose only debt is a `📥` row a
    /// refused claim admission holds from dispatch ends the turn, naming the
    /// blocker and re-admission command to the operator, instead of refusing
    /// a row nothing in this turn will offer again.
    #[test]
    fn claude_stop_names_and_releases_a_dispatch_held_row_on_a_recursive_stop() {
        const HELD: &str = "do [#pushreadmechanges]";
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        fs::write(
            &doc,
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n\
<!-- agent:queue -->\n\
- 📥 {HELD}\n\
<!-- /agent:queue -->\n"
            ),
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, HELD, "subagent:pushreadme", 600).unwrap();
        agent_doc_queue_io::queue_lineage::record_admission_refused(
            &doc,
            &claim,
            agent_doc_queue_io::queue_cmd::CLAIM_PROJECTION_UNREPRESENTABLE,
        )
        .unwrap();
        invalidate_stop_document_cache();
        let answer = |stop_hook_active: bool| {
            claude_stop_answer_with_drain_readiness(
                &ClaudeStopInput {
                    session_id: "codex-session".to_string(),
                    cwd: dir.path().display().to_string(),
                    stop_hook_active,
                    transcript_path: None,
                    reason: None,
                    subagent_type: None,
                },
                |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor,
            )
            .unwrap()
        };
        let first = answer(false)
            .into_continuation()
            .expect("the first stop names the held row");
        assert!(
            first
                .reason
                .contains("blocker `claim_projection_unrepresentable`"),
            "{}",
            first.reason
        );
        assert!(
            first.reason.contains("agent-doc queue claim"),
            "{}",
            first.reason
        );
        let released = answer(true);
        let ClaudeStopAnswer::Allow {
            system_message: Some(notice),
        } = &released
        else {
            panic!(
                "an unchanged refusal over only a dispatch-held row ends the turn: {released:?}"
            );
        };
        assert!(notice.contains("do [#pushreadmechanges]"), "{notice}");
        assert!(notice.contains("agent-doc queue claim"), "{notice}");
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("state=unchanged_debts"), "{log}");
    }

    /// `#stopunprojectedclaim` (haiven-dev `tasks/sdk/sdk-dev.md`,
    /// 2026-11-24 00:04Z): `2. 📥 #address` carried a live worker claim whose
    /// marker never projected onto the row. The Stop hook refused nine
    /// recursive Stops with `state=inbox_or_running` until Claude Code's
    /// consecutive-block cap ended the turn. The first Stop names the row and
    /// why it cannot move; a recursive Stop over that unchanged set ends the
    /// turn with a `systemMessage` naming it, and the row stays live.
    #[test]
    fn claude_stop_names_and_releases_a_pending_row_a_live_claim_holds_unprojected() {
        const ITEM: &str = "do [#unprojectedaddress]";
        let dir = setup_project();
        let doc = dir.path().join("task.md");
        fs::write(
            &doc,
            format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n\
<!-- agent:queue -->\n\
- 📥 {ITEM}\n\
<!-- /agent:queue -->\n"
            ),
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        track_doc(&dir, &doc, "");
        complete_run(&doc);
        let (_, claim) =
            agent_doc_queue_io::queue_claim::claim(&doc, ITEM, "subagent:s389address", 7200)
                .unwrap();
        agent_doc_queue_io::queue_claim::start_attempt(
            &doc,
            ITEM,
            "subagent:s389address",
            "worker:s389address",
            7200,
            claim.generation,
        )
        .unwrap();
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("- 📥 do [#unprojectedaddress]"),
            "the claim did not project onto the row"
        );
        invalidate_stop_document_cache();
        let answer = |stop_hook_active: bool| {
            claude_stop_answer_with_drain_readiness(
                &ClaudeStopInput {
                    session_id: "codex-session".to_string(),
                    cwd: dir.path().display().to_string(),
                    stop_hook_active,
                    transcript_path: None,
                    reason: None,
                    subagent_type: None,
                },
                |_: &Path| agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor,
            )
            .unwrap()
        };
        let first = answer(false)
            .into_continuation()
            .expect("the first stop names the unprojected row");
        assert!(
            first.reason.contains("📥 do [#unprojectedaddress]"),
            "{}",
            first.reason
        );
        assert!(
            first.reason.contains("#stopunprojectedclaim"),
            "{}",
            first.reason
        );
        let released = answer(true);
        let ClaudeStopAnswer::Allow {
            system_message: Some(notice),
        } = &released
        else {
            panic!(
                "an unchanged refusal over only an unprojected claimed row ends the turn: {released:?}"
            );
        };
        assert!(notice.contains("📥 do [#unprojectedaddress]"), "{notice}");
        assert!(notice.contains("#stopunprojectedclaim"), "{notice}");
        assert!(
            notice.contains("agent-doc queue report-complete"),
            "{notice}"
        );
        assert!(notice.contains("never an operator edit"), "{notice}");
        let log = fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("state=unchanged_debts"), "{log}");
        assert!(!log.contains("state=inbox_or_running"), "{log}");
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("- 📥 do [#unprojectedaddress]"),
            "the row stays live"
        );
    }

    /// `#stoploopcap` (haiven-dev `tasks/sdk/sdk-dev.md`, 2026-11-24): every
    /// held state has a bounded refusal count per unchanged debt set, so
    /// Claude Code's consecutive-block cap ("A hook blocked the turn from
    /// ending 9 consecutive times") is never reached. A drainable `📥`
    /// (`state=inbox_or_running`) and a `☑️` hold (`state=reported_open`)
    /// each refuse the first Stop and the next recursive Stops up to the
    /// bound, then the turn ends with a loud `systemMessage` and an ops-log
    /// line; the rows stay live. A changed debt set restarts the count.
    #[test]
    fn claude_stop_bounds_consecutive_refusals_of_an_unchanged_held_debt_set() {
        let bound = agent_doc_queue_io::transient_closeout_refusal::UNCHANGED_REFUSAL_BOUND;
        assert!(
            (2..9).contains(&bound),
            "the bound must end the turn well before Claude Code's 9-block cap"
        );
        for (rows, state) in [
            ("- 📥 still pending\n", "inbox_or_running"),
            ("- ☑️ still reported\n", "reported_open"),
        ] {
            let dir = setup_project();
            let doc = dir.path().join("task.md");
            let content = format!(
                "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n\
<!-- agent:queue -->\n\
{rows}\
<!-- /agent:queue -->\n"
            );
            fs::write(&doc, &content).unwrap();
            init_git_repo(dir.path(), &doc);
            track_doc(&dir, &doc, "");
            complete_run(&doc);
            invalidate_stop_document_cache();
            let answer = |stop_hook_active: bool| {
                invalidate_stop_document_cache();
                claude_stop_answer_with_drain_readiness(
                    &ClaudeStopInput {
                        session_id: "codex-session".to_string(),
                        cwd: dir.path().display().to_string(),
                        stop_hook_active,
                        transcript_path: None,
                        reason: None,
                        subagent_type: None,
                    },
                    |_: &Path| {
                        agent_doc_controller::status::SupervisorDrainReadiness::NoLiveSupervisor
                    },
                )
                .unwrap()
            };
            let ops = || {
                fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default()
            };
            assert!(
                answer(false).into_continuation().is_some(),
                "{state}: the first stop refuses"
            );
            for recursive in 1..bound {
                assert!(
                    answer(true).into_continuation().is_some(),
                    "{state}: recursive stop {recursive} of {bound} still refuses: {}",
                    ops()
                );
            }
            assert_eq!(
                agent_doc_queue_io::transient_closeout_refusal::load(&doc)
                    .unwrap()
                    .unwrap()
                    .refusals,
                bound
            );
            let released = answer(true);
            let ClaudeStopAnswer::Allow {
                system_message: Some(notice),
            } = &released
            else {
                panic!("{state}: refusal {bound} of an unchanged set is the last: {released:?}");
            };
            assert!(notice.contains("#stoploopcap"), "{notice}");
            assert!(notice.contains(&format!("{bound} times")), "{notice}");
            assert!(
                notice.contains(rows.trim().trim_start_matches("- ")),
                "{notice}"
            );
            assert!(notice.contains("The rows stay live"), "{notice}");
            assert!(notice.contains("never an operator edit"), "{notice}");
            assert!(notice.contains("agent-doc queue consume"), "{notice}");
            assert!(notice.contains("agent-doc queue fail"), "{notice}");
            let log = ops();
            assert!(
                log.contains(&format!(
                    "claude_stop_transient_closeout_refusal_bound debts=1 refusals={bound}"
                )),
                "{log}"
            );
            assert!(
                log.contains(&format!(
                    "action=allow_final_answer state=refusal_bound held_state={state}"
                )),
                "{log}"
            );
            assert!(
                fs::read_to_string(&doc).unwrap().contains(rows),
                "the rows stay live"
            );

            // The next turn's first Stop refuses the same set again.
            assert!(answer(false).into_continuation().is_some());
        }
    }
}

#[cfg(test)]
mod stop_input_tests {
    use super::*;

    #[test]
    fn stop_input_accepts_null_last_assistant_message() {
        // `#stopnullmessage`: the shape Codex sends when a turn ends on a tool call.
        let input: StopInput = serde_json::from_str(
            r#"{"session_id":"s","turn_id":"t","cwd":"/w","hook_event_name":"Stop","last_assistant_message":null,"stop_hook_active":null}"#,
        )
        .expect("a null message is a tool-only stop, not a malformed payload");
        assert_eq!(input.last_assistant_message, "");
        assert!(!input.stop_hook_active);
    }

    #[test]
    fn stop_input_keeps_present_and_absent_fields() {
        let input: StopInput = serde_json::from_str(
            r#"{"session_id":"s","turn_id":"t","cwd":"/w","last_assistant_message":"done","stop_hook_active":true}"#,
        )
        .unwrap();
        assert_eq!(input.last_assistant_message, "done");
        assert!(input.stop_hook_active);
        let input: StopInput =
            serde_json::from_str(r#"{"session_id":"s","turn_id":"t","cwd":"/w"}"#).unwrap();
        assert_eq!(input.last_assistant_message, "");
        assert!(!input.stop_hook_active);
    }
}

/// `#closeoutguidanceagree`: every closeout emitter names the same exact strike
/// for one reported attempt. On 2026-11-05 completion feedback and the Stop
/// hook read the first `#` of a free-text row (`--ack-id <id>` for an
/// `[#id]: answer` row) while session-check named `--ack-text`. A generated
/// `[#q-…]` row is `--ack-id <q-…>` (issue 394), the command that strikes a
/// nested reported child.
#[cfg(test)]
mod closeout_guidance_agreement_tests {
    use super::*;
    use agent_doc_queue::queue_claim::{
        QueueClaim, QueueClaimState, QueueWorkerBinding, claim_identity,
    };

    const DOC: &str = "tasks/bugs.md";
    const OWNER: &str = "subagent:agree";
    const GENERATION: u64 = 3;

    fn reported(item: &str) -> QueueClaim {
        QueueClaim {
            identity: claim_identity(item),
            item_text: item.to_string(),
            owner: OWNER.to_string(),
            generation: GENERATION,
            state: QueueClaimState::Reported,
            lost_from: None,
            completion_recovered_after_loss: false,
            publication_state: None,
            native_spawn_pending: Some(false),
            worker: Some(QueueWorkerBinding {
                worker_id: format!("worker:{OWNER}"),
                started_at_secs: 1,
            }),
            dispatch_policy: None,
            tracked_item_aliases: Vec::new(),
            heartbeat_at_secs: None,
            frozen: None,
            parked: None,
            quota_block: None,
            lost_continue: None,
            claimed_at_secs: 1,
            expires_at_secs: 100,
            owner_session: None,
            anchor: None,
            followed_from: Vec::new(),
            followed_generation: 0,
            claim_time_row: None,
            stage: None,
            reported_at_secs: None,
        }
    }

    /// The one `agent-doc queue consume …` command quoted in `text`.
    fn consume_command(emitter: &str, text: &str) -> String {
        let commands = text
            .split('`')
            .filter(|span| span.starts_with("agent-doc queue consume "))
            .collect::<Vec<_>>();
        assert_eq!(commands.len(), 1, "{emitter} names one strike: {text}");
        commands[0].to_string()
    }

    fn debt(item: &str, held: bool, recorded: bool) -> ReportedWritebackDebt {
        ReportedWritebackDebt {
            item_text: item.to_string(),
            owner: OWNER.to_string(),
            held_generation: held.then_some(GENERATION),
            attempt_generation: Some(GENERATION),
            recovered_after_loss: false,
            result_record: recorded
                .then_some(agent_doc_queue_io::sync_payload::ReportedResultRecord::CompletionCell),
            awaiting_integration: None,
        }
    }

    #[test]
    fn every_emitter_names_one_strike_per_row_kind() {
        let waiting = "[#vscodecodersmoke] Run the remote smoke on a real Coder workspace <!-- agent-doc:waiting-item -->";
        let cases = [
            (
                "id-backed directive",
                "do [#gh275]",
                format!(
                    "agent-doc queue consume {DOC} --ack-id gh275 --ack-owner '{OWNER}#{GENERATION}'"
                ),
            ),
            (
                "waiting-tree parent",
                waiting,
                format!(
                    "agent-doc queue consume {DOC} --ack-id vscodecodersmoke --ack-owner '{OWNER}#{GENERATION}'"
                ),
            ),
            (
                "free-text answer row",
                "[#tdclireleasedownloads]: haiven-cli will be public",
                format!(
                    "agent-doc queue consume {DOC} --ack-text '[#tdclireleasedownloads]: haiven-cli will be public' --ack-owner '{OWNER}#{GENERATION}'"
                ),
            ),
            (
                "q- row",
                "Rebuild the SDK docs [#q-7f3a]",
                format!(
                    "agent-doc queue consume {DOC} --ack-id q-7f3a --ack-owner '{OWNER}#{GENERATION}'"
                ),
            ),
            (
                "prose row",
                "What are the values?",
                format!(
                    "agent-doc queue consume {DOC} --ack-text 'What are the values?' --ack-owner '{OWNER}#{GENERATION}'"
                ),
            ),
            (
                "bare hash free-text head",
                "#release",
                format!(
                    "agent-doc queue consume {DOC} --ack-text '#release' --ack-owner '{OWNER}#{GENERATION}'"
                ),
            ),
        ];
        for (kind, item, expected) in cases {
            let claim = reported(item);
            let session_check =
                agent_doc_queue::reported_closeout::overdue_reported_closeout_warning(
                    &claim,
                    &agent_doc_queue::reported_closeout::reported_claim_closeout(
                        DOC,
                        &claim,
                        &agent_doc_queue::reported_closeout::ReportedRepoEvidence::ProseOnly,
                    )
                    .unwrap(),
                    2,
                );
            let rendered = [
                (
                    "completion feedback",
                    agent_doc_queue::claim_release_receipt::queue_line_closeout_for_claim(
                        DOC, &claim,
                    ),
                ),
                ("session-check", session_check),
                (
                    "Stop hook (held, recorded)",
                    claude_unpersisted_writeback_reason(None, DOC, &[&debt(item, true, true)]),
                ),
                (
                    "Stop hook (released, recorded)",
                    claude_unpersisted_writeback_reason(None, DOC, &[&debt(item, false, true)]),
                ),
                (
                    "Stop hook (held, unrecorded)",
                    claude_unpersisted_writeback_reason(None, DOC, &[&debt(item, true, false)]),
                ),
                (
                    "Stop hook (released, unrecorded)",
                    claude_unpersisted_writeback_reason(None, DOC, &[&debt(item, false, false)]),
                ),
                (
                    "persist-reported steering",
                    agent_doc_queue::claim_release_receipt::persist_reported_instruction(
                        DOC,
                        item,
                        OWNER,
                        Some(GENERATION),
                    ),
                ),
            ];
            for (emitter, text) in rendered {
                assert_eq!(
                    consume_command(emitter, &text),
                    expected,
                    "{kind}: {emitter} disagrees: {text}"
                );
            }
            // Agreement must not cost the recorded-result promise: a row the
            // document already records is never told to write it again.
            for held in [true, false] {
                let recorded =
                    claude_unpersisted_writeback_reason(None, DOC, &[&debt(item, held, true)]);
                assert!(
                    !recorded.contains("write the result to `agent:exchange`"),
                    "{kind}: {recorded}"
                );
            }
        }
    }
}
