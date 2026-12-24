//! The effect half of the in-binary preflight hook (`#preflightinbinary`).
//!
//! The decision — "is this prompt an `agent-doc <FILE>` trigger, and which
//! document?" — lives in
//! [`agent_doc_hooks_io::preflight_user_prompt_submit`], a leaf crate with no
//! preflight dependency. This is the part that runs preflight, and it lives in
//! the binary because `agent-doc-commit-io` already depends on the hooks crate
//! and preflight depends on commit: calling preflight from the leaf would be a
//! cycle. Pure decision at the bottom, effect at the top.

use std::path::{Path, PathBuf};

use agent_doc_hooks_io::preflight_user_prompt_submit::{
    AgentDocInvocation, bare_agent_doc_trigger, invoked_agent_doc, invoked_document,
    resolve_document, with_resolved_document,
};

/// Printed after the injected contract has been produced successfully.
///
/// `SKILL.md` keys "do not run `agent-doc preflight` yourself" off this line, so
/// the agent tests for a fact rather than guessing whether the hook ran. Keeping
/// this as the final seal prevents partial preflight output from being mistaken
/// for an admitted cycle.
pub const CONTRACT_MARKER: &str = "[agent-doc] cycle contract (preflight already ran in the binary; do NOT run `agent-doc preflight` for this turn)";
/// `#fixrunturn`: directive for a same-turn repeat that arrived while the turn's
/// own closeout was in flight. Deliberately NOT the in-pane admission directive:
/// that one says "execute its unresolved work now", which would start a second
/// response over the closeout still landing.
const CODEX_CLOSEOUT_IN_FLIGHT_DIRECTIVE: &str = "[agent-doc] Codex same-turn repeat during closeout: this trigger was coalesced into the closeout already in flight in this turn. Do NOT start a second response, do NOT rerun `agent-doc finalize`/`write`, and do NOT execute `agent-doc <FILE>` as a shell command. Finish the in-flight closeout and end the turn; the Stop hook owns the continuation for any pending operator prompt.";
const CODEX_IN_PANE_ADMISSION_DIRECTIVE: &str = "[agent-doc] Codex in-pane admission: continue this response cycle in the current turn. Do NOT execute `agent-doc <FILE>` as a shell command; that would recursively re-enter the owning pane. When `owned_pane_self_invocation` is non-null, execute its unresolved work now; do not reply that the document is merely already active or ask the operator to resend the task.";

/// Printed to **stdout** when the prompt *was* an `agent-doc <FILE>` trigger but
/// preflight could not produce a contract (`#hookcontractlost`).
///
/// Silence is the failure mode this exists to remove. The hook's diagnostics used
/// to go only to stderr, but a `UserPromptSubmit` hook injects **stdout** as turn
/// context — so a preflight error reached the operator's log and never the agent,
/// which then saw an ordinary prompt with no contract and no reason. Observed
/// 2026-08-09 across three consecutive turns: preflight opened a cycle, bailed on
/// snapshot/HEAD drift, and the agent was left with nothing to distinguish "the
/// hook never ran" from "preflight refused".
///
/// Emitting this marker keeps those three states separable:
/// - [`CONTRACT_MARKER`] present → admitted, contract above it is authoritative
/// - this marker present → the hook ran, preflight refused, reason + remedy follow
/// - neither present → the hook did not run at all (a harness-wiring defect)
///
/// It is deliberately NOT the contract marker: admission still failed, so the
/// agent must not proceed as though a cycle were opened.
pub const ADMISSION_FAILURE_MARKER: &str = "[agent-doc] cycle contract UNAVAILABLE (preflight admission failed; do NOT run `agent-doc preflight` for this turn)";

/// Wall-clock budget for one in-binary preflight admission.
///
/// Preflight is not fast on a large document — measured 2026-08-09 at 23-34s on
/// an 87KB session document at ~10% CPU, i.e. almost entirely blocked on
/// controller round trips (`#preflightprojpass`). Claude Code's default hook
/// timeout is 30s, and on expiry it **discards the hook's output**, which
/// reproduces `#hookcontractlost` exactly: no contract, no reason, and nothing
/// to distinguish a slow hook from an unwired one.
///
/// Two things keep that from happening. The installed hook entry carries an
/// explicit [`crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS`] so the harness stops
/// killing a merely-slow preflight, and this budget — deliberately *under* that
/// timeout — lets the binary name its own overrun before the harness can kill it
/// silently. A genuinely wedged controller therefore surfaces as a refusal with a
/// reason instead of silence.
pub const HOOK_ADMISSION_BUDGET_SECS: u64 = 90;

/// Operator override for [`HOOK_ADMISSION_BUDGET_SECS`], in whole seconds.
const HOOK_ADMISSION_BUDGET_ENV: &str = "AGENT_DOC_PREFLIGHT_HOOK_BUDGET_SECS";

fn hook_admission_budget() -> std::time::Duration {
    resolve_hook_admission_budget(std::env::var(HOOK_ADMISSION_BUDGET_ENV).ok().as_deref())
}

/// Pure half of [`hook_admission_budget`]: an unset, unparsable, or zero
/// override falls back to the default budget.
///
/// The parse lives apart from the ambient read so tests never depend on the
/// process environment. agent-doc's own dogfooding supervisor exports
/// `AGENT_DOC_PREFLIGHT_HOOK_BUDGET_SECS`, so a test that read the real env
/// went red for the operators most likely to run the suite.
fn resolve_hook_admission_budget(raw: Option<&str>) -> std::time::Duration {
    let secs = raw
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(HOOK_ADMISSION_BUDGET_SECS);
    std::time::Duration::from_secs(secs)
}

/// GH #127: the budget override alone is not a complete remedy. The hook's own
/// harness `timeout` caps the budget (see
/// [`admission_budget_under_harness_deadline`]), so a refusal that recommends
/// the override must say so.
const HOOK_TIMEOUT_CAP_NOTE: &str = "The `timeout` on the `agent-doc hook \
     preflight-user-prompt-submit` entry in `.claude/settings.json` caps that budget (at the \
     timeout minus 5s), so raise both: this hook raises a smaller timeout to fit the configured \
     budget, and the raised timeout takes effect once Claude Code reloads settings.";

/// Seconds reserved for the binary to print its own refusal before the harness
/// deadline. Emitting the failure marker is a single `println!`, so this only
/// has to cover process scheduling.
const HOOK_REPORT_HEADROOM_SECS: u64 = 5;

/// Floor for a clamped budget. Below this the clamp would refuse turns a
/// healthy controller could still admit, which is worse than the silence.
const HOOK_MIN_CLAMPED_BUDGET_SECS: u64 = 10;

/// Fit the admission budget under the deadline the harness will actually
/// enforce (`#hookcontractlost`, submodule half).
///
/// [`HOOK_ADMISSION_BUDGET_SECS`] is chosen to sit under the
/// [`crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS`] this binary installs — but only
/// the settings file that wired *this* hook decides the real deadline, and a
/// checkout written by an older binary wires none, which means Claude's 30s
/// default. A 90s budget under a 30s deadline is not a budget: the harness kills
/// the hook and discards its output at 30s, so the binary never reaches the line
/// that would have named the overrun, and the agent sees the unwired-hook shape.
///
/// Clamping restores the invariant on the CURRENT session, without waiting for a
/// settings repair to be picked up by a restart: the binary always gets to speak
/// first. A missing installed timeout (the hook is wired in another settings
/// layer) leaves the configured budget alone rather than guessing a deadline.
fn admission_budget_under_harness_deadline(
    configured: std::time::Duration,
    installed_timeout_secs: Option<u64>,
) -> std::time::Duration {
    let Some(deadline) = installed_timeout_secs else {
        return configured;
    };
    let ceiling = deadline
        .saturating_sub(HOOK_REPORT_HEADROOM_SECS)
        .max(HOOK_MIN_CLAMPED_BUDGET_SECS);
    configured.min(std::time::Duration::from_secs(ceiling))
}

fn read_stdin_payload() -> anyhow::Result<String> {
    use std::io::Read;

    let mut payload = String::new();
    std::io::stdin().read_to_string(&mut payload)?;
    Ok(payload)
}

/// Emit one harness-valid UserPromptSubmit JSON response.
///
/// Codex parses stdout as JSON whenever its first non-whitespace byte is `[` or
/// `{`. Both agent-doc outcome markers begin with `[agent-doc]`, and successful
/// admission also starts with the preflight JSON object, so printing the context
/// directly makes Codex parse either one marker-shaped pseudo-array or two
/// concatenated JSON documents. Always serialize the context inside the
/// supported hook envelope instead (`#codex-hook-json-boundary`). Claude Code
/// accepts the same envelope.
fn emit_user_prompt_submit_context(context: &str) {
    let output = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "UserPromptSubmit",
            "additionalContext": context,
        }
    });
    println!("{output}");
}

/// Would a session-tracking failure on this prompt leave the agent in silence?
///
/// `#hooksilentonmangledarg`: two different parsers read the prompt in
/// [`handle_user_prompt_submit`]. Session tracking binds its document with the
/// permissive `resolve_agent_doc_path`; the admission guard asked the strict
/// `invoked_document`, which refuses a second positional argument. A prompt the
/// permissive parser accepted and the strict one rejected — a mistyped or
/// doubled `FILE` argument is the shape seen in the wild — therefore failed
/// tracking loudly on stderr and emitted NEITHER stdout marker, which
/// `SKILL.md` tells the agent to read as "the hook never ran": a harness-wiring
/// defect it cannot diagnose, rather than the one-line path typo it is.
///
/// Observed 2026-09-12: `/agent-doc <path>.md/agent-doc <path>.md` (a doubled
/// slash-command argument) canonicalized `<path>.md/agent-doc`, failed with
/// `Not a directory (os error 20)`, and exited 0 with no contract of either
/// kind.
///
/// The union is deliberate: this only ever *adds* a named refusal on a path
/// that already failed, and never suppresses one. Trigger recognition for
/// admission itself is untouched — the strict parser still owns that.
fn tracking_recognized_trigger(prompt: &str) -> bool {
    invoked_document(prompt).is_some()
        || agent_doc_codex_hook_io::prompt_names_agent_doc_document(prompt)
}

/// Emit a machine-readable admission failure as injected turn context.
///
/// stdout only, on purpose — see [`ADMISSION_FAILURE_MARKER`]. Callers log their
/// own stderr diagnostic for the operator's hook log, because the stderr copy is
/// wanted even for prompts that never reach this function.
fn emit_admission_failure(target: &str, err: &anyhow::Error) {
    emit_user_prompt_submit_context(&admission_failure_payload_for_error(target, err));
}

/// The refusal payload for `err`: a preflight the admission deadline stopped
/// (`#preflightdeadline`) gets a remedy that says the refusal is retryable;
/// every other failure keeps the generic remedy.
fn admission_failure_payload_for_error(target: &str, err: &anyhow::Error) -> String {
    let reason = format!("{err:#}");
    match err.downcast_ref::<agent_doc_preflight_command_io::progress::PreflightAdmissionRefused>()
    {
        Some(refusal) => admission_deadline_refusal_payload(target, &reason, refusal.phase()),
        None => admission_failure_payload(target, &reason),
    }
}

/// GH #129: what a deadline refusal still permits.
///
/// The prohibition protects against a model composing a turn with no admitted
/// cycle — a response write. A binary-owned tracked-work repair that
/// `session-check` prescribes (`agent-doc backlog <FILE> requeue|done|
/// keep-unqueued`) is not that: it runs without a cycle contract through the
/// same editor-convergent tracked-work path an operator uses, and refusing it
/// left a dropped queue head unrepairable across every refused turn (the
/// session-check hint and this remedy forbade each other).
const DEADLINE_REFUSAL_PERMITTED_REPAIRS: &str = "Permitted this turn: a binary-owned \
     tracked-work repair that `agent-doc session-check` names, such as `agent-doc backlog \
     <FILE> requeue <id>`, `agent-doc backlog <FILE> done <id>`, or `agent-doc backlog <FILE> \
     keep-unqueued <id>` -- these need no admitted cycle and are not a response.";

/// `#preflightdeadline`: the payload for a run the admission deadline stopped.
///
/// Same marker, `document:`, `reason:` and `pending:` lines as every refusal,
/// so the agent's three-state read is unchanged; only the remedy differs. The
/// run stopped at a step boundary (or at a wait clamped to the deadline), not
/// at a verdict, so re-triggering is the recovery — the generic remedy's
/// "report and stop" would wrongly read as terminal.
fn admission_deadline_refusal_payload(target: &str, reason: &str, phase: &str) -> String {
    format!(
        "{ADMISSION_FAILURE_MARKER}\n\
         document: {target}\n\
         reason: {reason}\n\
         pending: operator steering may be waiting unanswered -- this refused turn read no \
         document changes. `agent-doc session-check {target}` is a permitted follow-up: it lists \
         any unreconciled operator prompt verbatim without starting a response.\n\
         remedy: retryable -- the preflight admission deadline stopped this run at phase \
         `{phase}`, before the hook budget could abandon it mid-step; no controller or document \
         refused this turn. Re-send `agent-doc {target}` to retry admission: the next preflight \
         starts afresh, and a `preflight_started` cycle this run opened is closed by its \
         recovery. Do NOT shell `agent-doc preflight` to recreate admission, and do not start a \
         response this turn: no `agent-doc write`/`commit`/`finalize` and no hand edit of the \
         document, because no cycle was admitted. {DEADLINE_REFUSAL_PERMITTED_REPAIRS} Tell the \
         operator admission timed out in phase `{phase}` and can be retried, run \
         `agent-doc session-check {target}`, relay any pending operator prompt it lists, run \
         any binary-owned repair it names, then stop. If retries keep stopping at `{phase}`, \
         that phase is the work to move off the admission path, or raise the budget with \
         {HOOK_ADMISSION_BUDGET_ENV}=<seconds>. {HOOK_TIMEOUT_CAP_NOTE}"
    )
}

/// `#refusalsteering` (GH #71): the refusal payload. A refused turn is the one
/// path where preflight consults no steering surface, so an operator prompt
/// already typed into `exchange` sat unanswered until the operator asked. The
/// refusal still fails closed on writes, but it now says steering may be
/// pending, names `session-check` as the permitted follow-up that lists it, and
/// -- when the reason is a queue/CRDT reconciliation -- tells the agent to warn
/// the operator that their latest edit may not have been received yet.
fn admission_failure_payload(target: &str, reason: &str) -> String {
    let reconciling = [
        "reconciliation is pending",
        "retry_crdt_merge",
        "queue authority is unavailable",
        "retained",
    ]
    .iter()
    .any(|needle| reason.contains(needle));
    let edit_note = if reconciling {
        " The reason is an unsettled queue/CRDT reconciliation, so the operator's most recent \
         edit may be inside the save that could not be merged: tell them it may not have been \
         received yet and to re-trigger once it settles."
    } else {
        ""
    };
    format!(
        "{ADMISSION_FAILURE_MARKER}\n\
         document: {target}\n\
         reason: {reason}\n\
         pending: operator steering may be waiting unanswered -- this refused turn read no \
         document changes. `agent-doc session-check {target}` is a permitted follow-up: it lists \
         any unreconciled operator prompt verbatim -- including one still inside an unmerged editor \
         save (`#refusalsteeringverbatim`) -- without starting a response.{edit_note}\n\
         remedy: preflight refused to admit this turn, so no cycle contract exists. \
         Do NOT shell `agent-doc preflight` to recreate admission, and do not start a response \
         or write the document. Report this failure and its reason to the operator, run \
         `agent-doc session-check {target}` and relay any pending operator prompt it lists, \
         then stop."
    )
}

/// How a prompt arriving at a `UserPromptSubmit` hook is
/// read once a bare `/agent-doc` / `agent-doc` trigger has been considered.
#[derive(Debug, Clone)]
enum PaneTriggerExpansion {
    /// Not a bare trigger, or a multi-line paste whose pane did not resolve:
    /// the prompt is handled exactly as before.
    Unchanged,
    /// The pane's claim resolved. `input.prompt` is now the ordinary
    /// `<FILE>` trigger, and `notice` tells the agent which FILE this turn has.
    Resolved {
        input: agent_doc_codex_hook_io::UserPromptSubmitInput,
        notice: String,
    },
    /// A single-line bare trigger whose pane claim did not resolve. Admission
    /// is refused by name; no document is guessed.
    Refused { reason: String },
}

/// Resolve a bare trigger against the claim of `pane` (`$TMUX_PANE`).
///
/// Runs before session tracking, so the session binding, the admitted cycle,
/// the sealed contract, and a later same-turn repeat all name the resolved
/// document through one canonical prompt. The decision is the shared
/// [`agent_doc_session_registry_io::pane_document::resolve_pane_document`],
/// the same one `agent-doc document` prints.
fn expand_pane_document_trigger(
    input: &agent_doc_codex_hook_io::UserPromptSubmitInput,
    pane: Option<&str>,
) -> PaneTriggerExpansion {
    let Some(trigger) = bare_agent_doc_trigger(&input.prompt) else {
        return PaneTriggerExpansion::Unchanged;
    };
    let cwd = PathBuf::from(&input.cwd);
    let refuse = |reason: String| {
        if trigger.multi_line {
            // `#pastetriggeradmit`: a multi-line prompt that merely begins with
            // the bare command is operator content unless it resolves.
            eprintln!(
                "[agent-doc] preflight hook: multi-line prompt begins with a bare `agent-doc` \
                 line but no pane document resolved ({reason}); treating it as pasted content, \
                 not a trigger"
            );
            PaneTriggerExpansion::Unchanged
        } else {
            PaneTriggerExpansion::Refused { reason }
        }
    };
    let file = match agent_doc_session_registry_io::pane_document::resolve_pane_document(&cwd, pane)
    {
        Ok(file) => file,
        Err(refusal) => return refuse(refusal.to_string()),
    };
    let document = display_document(&cwd, &file);
    let Some(prompt) = with_resolved_document(&input.prompt, &document) else {
        return refuse(format!(
            "pane {}'s claimed document `{document}` cannot be named as a `<FILE>` trigger \
             argument (it must be a single `.md` path without whitespace). Invoke the \
             entrypoint with the document instead.",
            pane.unwrap_or_default()
        ));
    };
    let mut input = input.clone();
    input.prompt = prompt;
    PaneTriggerExpansion::Resolved {
        input,
        notice: format!(
            "[agent-doc] no FILE argument: this turn's FILE is `{document}`, the document tmux \
             pane {} claims. Use `{document}` wherever the workflow says <FILE>.",
            pane.unwrap_or_default()
        ),
    }
}

/// The refusal payload for a bare trigger whose pane claim did not resolve.
///
/// Same marker and `document:`/`reason:` lines as every refusal, so the
/// agent's three-state read is unchanged. There is no document to run
/// `session-check` against, so the remedy is to ask for an explicit FILE.
fn pane_document_refusal_payload(reason: &str) -> String {
    format!(
        "{ADMISSION_FAILURE_MARKER}\n\
         document: (none: no FILE argument and no single pane claim)\n\
         reason: {reason}\n\
         remedy: no cycle was admitted because the no-argument entrypoint runs only on the one \
         document this tmux pane claims, and that did not resolve. Do NOT guess \
         a document, do NOT shell `agent-doc preflight` or `agent-doc <FILE>`, do NOT run \
         `agent-doc claim` yourself, and do not write any document. Report the reason to the \
         operator and stop: they can re-send the entrypoint with an explicit FILE, or claim the \
         document in this pane first."
    )
}

/// Outcome of a hook admission attempt.
///
/// Returned rather than propagated because every branch is already fully
/// reported to the agent (stdout) and the operator (stderr) — there is no
/// residual error for a caller to handle, and a hook must never block an
/// ordinary prompt. This keeps the "never swallow errors" rule honest: nothing
/// is discarded, the reporting simply happens where the remedy is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookAdmission {
    /// The prompt was not an `agent-doc <FILE>` trigger; the hook is a no-op.
    NotATrigger,
    /// Preflight produced a contract, sealed by [`CONTRACT_MARKER`].
    Admitted,
    /// Preflight refused; [`ADMISSION_FAILURE_MARKER`] and its reason were emitted.
    Failed,
}

/// Admission plus the refusal text and `no_changes` flag the Codex ledger stores
/// (`#gh589`). Equality with [`HookAdmission`] keeps the existing assertions.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreflightPromptOutcome {
    admission: HookAdmission,
    refusal_reason: Option<String>,
    no_changes: bool,
}

impl PartialEq<HookAdmission> for PreflightPromptOutcome {
    fn eq(&self, other: &HookAdmission) -> bool {
        self.admission == *other
    }
}

impl PreflightPromptOutcome {
    fn not_a_trigger() -> Self {
        Self {
            admission: HookAdmission::NotATrigger,
            refusal_reason: None,
            no_changes: false,
        }
    }

    fn admitted(no_changes: bool) -> Self {
        Self {
            admission: HookAdmission::Admitted,
            refusal_reason: None,
            no_changes,
        }
    }

    fn failed(reason: &str) -> Self {
        let reason = agent_doc_codex_hook_io::single_line_refusal_reason(reason);
        Self {
            admission: HookAdmission::Failed,
            refusal_reason: (!reason.is_empty()).then_some(reason),
            no_changes: false,
        }
    }
}

fn contract_reports_no_changes(contract: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(contract)
        .ok()
        .and_then(|value| value.get("no_changes").and_then(|flag| flag.as_bool()))
        .unwrap_or(false)
}

fn run_preflight_for_prompt(
    prompt: &str,
    cwd: &Path,
    pane_notice: Option<&str>,
    admitted_directive: Option<&str>,
    preflight_invocation: agent_doc_preflight_command_io::PreflightInvocation,
    tracked_input: Option<&agent_doc_codex_hook_io::UserPromptSubmitInput>,
) -> PreflightPromptOutcome {
    let Some(invocation) = invoked_agent_doc(prompt) else {
        return PreflightPromptOutcome::not_a_trigger();
    };
    let target = invocation.document.clone();
    // `#hooktriggerunresolved`: this used to collapse into `NotATrigger`, which
    // is silence — and silence is what the whole `#hookcontractlost` design
    // exists to prevent. `invoked_document` already matched, so the prompt IS an
    // `agent-doc <FILE>` trigger; only the PATH failed to resolve. Reporting
    // that as "not a trigger" makes a real admission failure indistinguishable
    // from an unrelated prompt, and the agent is told to treat the missing
    // contract as a harness defect it cannot diagnose.
    //
    // Observed 2026-08-09: a `/loop agent-doc tasks/agent-doc/agent-doc-bugs2.md`
    // turn produced NO marker of either kind and no preflight activity at all.
    // A repo-relative target resolves against the hook's cwd, so any cwd that is
    // not the project root silently un-triggers the hook.
    //
    // The branch below already states the rule for the other failure path: "A
    // trigger that reached preflight must never produce silence". The same is
    // true one line earlier.
    let Some(file) = resolve_document(cwd, &target) else {
        // `#pastetriggeradmit`: a multi-line prompt that merely BEGINS with the
        // trigger text (a pasted transcript whose first line was
        // `agent-doc tasks/fpe.md`, from another project root) is operator
        // content. The supported "trigger plus prompt body" shape always names
        // a document that resolves, so an unresolved multi-line prompt is left
        // alone instead of being reported as a refused admission. A single-line
        // trigger still fails loudly (`#hooktriggerunresolved`).
        if agent_doc_prompt_contract::harness_prompt::is_multi_line_prompt(prompt) {
            eprintln!(
                "[agent-doc] preflight hook: multi-line prompt begins with `agent-doc {target}` \
                 but that document does not resolve from cwd `{}`; treating it as pasted \
                 content, not a trigger",
                cwd.display()
            );
            return PreflightPromptOutcome::not_a_trigger();
        }
        let err = anyhow::anyhow!(
            "`{target}` did not resolve to a file from cwd `{}`. A relative document path \
             resolves against the hook's working directory; re-run from the project root, or \
             invoke the trigger with an absolute path.",
            cwd.display()
        );
        eprintln!("[agent-doc] preflight hook failed: {err:#}");
        emit_admission_failure(&target, &err);
        return PreflightPromptOutcome::failed(&format!("{err:#}"));
    };

    // `/loop` is itself the authoritative loop-admission transition. Claiming
    // here makes the continuation lease a binary-owned effect, rather than a
    // preceding shell command the model can forget. The claim must precede
    // preflight because preflight reconciles the prior clean closeout's pending
    // continuation and classifies a missing lease as a queue stall.
    // `#hookcontractlost`: learn the deadline the harness will enforce on THIS
    // hook before spending it, and repair the settings so the next session gets
    // the full one. A checkout whose `.claude/settings.json` predates the
    // installed timeout otherwise keeps Claude's 30s default indefinitely — the
    // merge that writes it only runs on an explicit install in that directory.
    let configured_budget = hook_admission_budget();
    let budget = admission_budget_under_harness_deadline(
        configured_budget,
        repair_and_report_hook_deadline(cwd, Some(&file), configured_budget),
    );

    if let Err(err) = claim_loop_drain_owner(&invocation, &file) {
        let err = err.context("claim Claude loop drain-owner lease");
        eprintln!("[agent-doc] preflight hook failed: {err:#}");
        emit_admission_failure(&file.display().to_string(), &err);
        return PreflightPromptOutcome::failed(&format!("{err:#}"));
    }

    // `#chatprompt` (GH #125): chat prompts this session received since its
    // last trigger that the document still does not record. Computed before
    // admission against the pre-cycle document; reported only on an admitted
    // contract, so a refused admission keeps them for the next attempt.
    let chat_prompt_entries = tracked_input
        .map(|input| unrecorded_chat_prompts_for(input, &file))
        .unwrap_or_default();
    let chat_prompts = chat_prompt_entries
        .iter()
        .map(|entry| entry.text.clone())
        .collect::<Vec<_>>();
    let chat_notice = tracked_input.and_then(|input| {
        let records = chat_prompt_entries
            .iter()
            .map(|entry| (entry.surrogate_id.clone(), entry.text.clone()))
            .collect::<Vec<_>>();
        agent_doc_prompt_contract::chat_prompt::unrecorded_chat_prompts_context(
            &display_document(Path::new(&input.cwd), &file),
            &records,
        )
    });

    // The prompts travel on the preflight request itself (GH #125): preflight's
    // reads may be served by the project controller, which cannot see this
    // harness session's ledger.
    match run_preflight_admission(&file, budget, preflight_invocation, &chat_prompts) {
        Ok(contract) => {
            // The marker seals a successfully produced contract. It must not
            // appear on any error path because the skill treats its absence as
            // failed admission. A chat-prompt notice goes BEFORE the contract so
            // the marker stays its seal.
            let context = admitted_context(
                pane_notice,
                chat_notice.as_deref(),
                &contract,
                admitted_directive,
            );
            if chat_notice.is_some()
                && let Some(input) = tracked_input
                && let Err(err) = agent_doc_codex_hook_io::clear_chat_prompt_ledger(input, &file)
            {
                eprintln!("[agent-doc] chat prompt ledger clear failed: {err:#}");
            }
            emit_user_prompt_submit_context(&context);
            PreflightPromptOutcome::admitted(contract_reports_no_changes(&contract))
        }
        Err(err) => {
            // A trigger that reached preflight must never produce silence: the
            // agent cannot tell an absent hook from a refusing one, and the
            // refusal is the only place the remedy is known.
            eprintln!("[agent-doc] preflight hook failed: {err:#}");
            emit_admission_failure(&file.display().to_string(), &err);
            PreflightPromptOutcome::failed(&format!("{err:#}"))
        }
    }
}

/// The injected context for an admitted contract.
///
/// Notices (the resolved pane FILE, then the `#chatprompt` notice)
/// go BEFORE the contract so [`CONTRACT_MARKER`] stays its seal; only the
/// harness directive follows the marker.
fn admitted_context(
    pane_notice: Option<&str>,
    chat_notice: Option<&str>,
    contract: &str,
    admitted_directive: Option<&str>,
) -> String {
    let mut context = String::new();
    for notice in [pane_notice, chat_notice].into_iter().flatten() {
        context.push_str(notice);
        context.push('\n');
    }
    context.push_str(&format!("{}\n{CONTRACT_MARKER}", contract.trim_end()));
    if let Some(directive) = admitted_directive {
        context.push('\n');
        context.push_str(directive);
    }
    context
}

/// Document path as the operator would type it: relative to the hook cwd when
/// the document lives under it.
fn display_document(cwd: &Path, file: &Path) -> String {
    file.strip_prefix(cwd).unwrap_or(file).display().to_string()
}

/// `#chatprompt` (GH #125): chat prompts since the previous trigger that the
/// document does not record. Best-effort: a ledger failure is logged and never
/// blocks admission.
fn unrecorded_chat_prompts_for(
    input: &agent_doc_codex_hook_io::UserPromptSubmitInput,
    file: &Path,
) -> Vec<agent_doc_codex_hook_io::ChatPromptEntry> {
    let Ok(document) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    match agent_doc_codex_hook_io::unrecorded_chat_prompt_entries(input, file, &document) {
        Ok(prompts) => prompts,
        Err(err) => {
            eprintln!("[agent-doc] chat prompt ledger read failed: {err:#}");
            Vec::new()
        }
    }
}

/// The notice for chat prompts since the previous trigger, if any.
#[cfg(test)]
fn unrecorded_chat_prompt_notice(
    input: &agent_doc_codex_hook_io::UserPromptSubmitInput,
    file: &Path,
) -> Option<String> {
    let records = unrecorded_chat_prompts_for(input, file)
        .into_iter()
        .map(|entry| (entry.surrogate_id, entry.text))
        .collect::<Vec<_>>();
    agent_doc_prompt_contract::chat_prompt::unrecorded_chat_prompts_context(
        &display_document(Path::new(&input.cwd), file),
        &records,
    )
}

/// `#chatprompt` (GH #125): an operator prompt typed in the harness chat of a
/// session bound to a document is still a session turn. Record it in the
/// session's ledger and tell the agent to put it in the document. Returns the
/// context to emit, or `None` when the prompt is not a bound chat prompt.
fn chat_prompt_hook_context(
    input: &agent_doc_codex_hook_io::UserPromptSubmitInput,
) -> Option<String> {
    let noted = match agent_doc_codex_hook_io::note_chat_prompt_with_id(input) {
        Ok(noted) => noted?,
        Err(err) => {
            eprintln!("[agent-doc] chat prompt tracking failed: {err:#}");
            return None;
        }
    };
    let chat = agent_doc_prompt_contract::chat_prompt::chat_prompt_text(&input.prompt)?;
    // `#backlogroutingskipped`: a chat prompt is a session turn that opens no
    // preflight, so preflight queue maintenance does not run for it. Say so in
    // the ops log; the turn's closeout same-cycle backlog sync routes the items
    // it files instead. Before this line, hours of chat-driven turns left no
    // trace of why queue maintenance never ran.
    agent_doc_ops_log_io::log_op(
        &noted.document,
        &format!(
            "queue_maintenance_skipped file={} reason=chat_prompt_turn_without_preflight routing_owner=closeout_same_cycle_backlog_sync (#backlogroutingskipped)",
            noted.document.display()
        ),
    );
    let document = std::fs::read_to_string(&noted.document).unwrap_or_default();
    let presets = agent_doc_prompt_contract::chat_prompt::chat_prompt_presets(&document, &chat);
    Some(agent_doc_prompt_contract::chat_prompt::chat_prompt_context(
        &display_document(Path::new(&input.cwd), &noted.document),
        &noted.surrogate_id,
        &chat,
        &presets,
    ))
}

/// `#autohandoff`: a chat `handoff to <harness>` records running claims before
/// the turn context is emitted. One JSON envelope, and a failure stays on
/// stderr so an ordinary prompt is never blocked. An admitted trigger already
/// wrote stdout, so the notice goes to stderr instead of a second document.
fn emit_not_a_trigger_context(
    admission: HookAdmission,
    input: &agent_doc_codex_hook_io::UserPromptSubmitInput,
    cwd: &Path,
) {
    let handoff_notice = handoff_prompt_notice(&input.prompt, cwd);
    if admission == HookAdmission::NotATrigger {
        let context = chat_prompt_hook_context(input);
        if let Some(merged) = merge_hook_context(handoff_notice, context) {
            emit_user_prompt_submit_context(&merged);
        }
    } else if let Some(notice) = handoff_notice {
        eprintln!("{notice}");
    }
}

fn handoff_prompt_notice(prompt: &str, cwd: &Path) -> Option<String> {
    let to = agent_doc_queue::cross_harness_handoff::handoff_chat_target(prompt)?;
    match crate::auto_handoff::run_for_pane(cwd, Some(&to)) {
        Ok(notice) => Some(notice),
        Err(err) => {
            eprintln!("[agent-doc] handoff to {to} skipped: {err:#}");
            None
        }
    }
}

fn merge_hook_context(notice: Option<String>, context: Option<String>) -> Option<String> {
    match (notice, context) {
        (Some(notice), Some(context)) => Some(format!("{notice}\n\n{context}")),
        (notice, context) => notice.or(context),
    }
}

/// `#admissiontransportretry` — how much of the admission budget must remain for
/// a second attempt to be worth starting.
///
/// Below this there is not enough time for preflight to finish, and spending what
/// is left would trade a named refusal for an unnamed overrun — the
/// `#hookcontractlost` failure this hook exists to prevent.
const ADMISSION_RETRY_MIN_REMAINING: std::time::Duration = std::time::Duration::from_secs(20);

/// What to do with a failed admission attempt (`#admissiontransportretry`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdmissionRetry {
    /// Re-ask with the remaining budget.
    Retry,
    /// The controller authored this refusal; it is final.
    ControllerRefusal,
    /// A transport drop, but too little budget remains to finish a second
    /// attempt. Report the named refusal instead of risking a silent overrun.
    InsufficientBudget,
}

/// Pure half of [`run_preflight_admission`]: classify a failed attempt.
///
/// Split out because both decisions are exactly the ones worth pinning — that a
/// controller-authored refusal is never retried, and that a transport drop is
/// retried only with enough budget left to finish — and neither should need a
/// live controller to test.
fn classify_admission_failure(
    err: &anyhow::Error,
    remaining: std::time::Duration,
) -> AdmissionRetry {
    if !agent_doc_controller_io::project_controller::controller_transport_drop_is_retryable(err) {
        return AdmissionRetry::ControllerRefusal;
    }
    if remaining < ADMISSION_RETRY_MIN_REMAINING {
        return AdmissionRetry::InsufficientBudget;
    }
    AdmissionRetry::Retry
}

/// Run preflight admission, re-asking once if the controller transport dropped.
///
/// A controller that is recycled or replaced by a newer build mid-request closes
/// the connection without answering, and the client surfaces `project controller
/// closed connection without a response`. That is a transport fact, not a
/// verdict: the controller never said this turn may not proceed. Surfacing it as
/// a terminal refusal kills an operator's `agent-doc <FILE>` for a half-second of
/// controller churn — observed 2026-09-27 on `tasks/software/lazily.md`, where the
/// agent correctly reported the refusal and stopped, because a refusal with a
/// reason is exactly what it is told to trust.
///
/// `agent_doc_controller_io::project_controller` already classifies this message
/// as retryable and already retries it for `coordination_claim`, `actor_binding`,
/// and `dispatch`. Admission is the one boundary where *not* retrying costs a
/// whole turn, so it re-asks with the same predicate — never a second spelling of
/// the message.
///
/// Re-asking is safe here because it is the ordinary path: preflight runs afresh
/// every turn, and a `preflight_started` cycle left stale-empty by the dropped
/// attempt auto-closes under the interrupted-cycle guard. Only the transport drop
/// retries — a refusal the controller authored is final and must stay final.
fn run_preflight_admission(
    file: &Path,
    budget: std::time::Duration,
    preflight_invocation: agent_doc_preflight_command_io::PreflightInvocation,
    chat_prompts: &[String],
) -> anyhow::Result<String> {
    let started = std::time::Instant::now();
    let first = run_preflight_within_budget(file, budget, preflight_invocation, chat_prompts);
    let Err(err) = first else {
        return first;
    };
    let remaining = budget.saturating_sub(started.elapsed());
    match classify_admission_failure(&err, remaining) {
        AdmissionRetry::ControllerRefusal => return Err(err),
        AdmissionRetry::InsufficientBudget => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "preflight_admission_transport_drop_not_retried file={} remaining_ms={} \
                     min_remaining_ms={} reason=insufficient_budget (#admissiontransportretry)",
                    file.display(),
                    remaining.as_millis(),
                    ADMISSION_RETRY_MIN_REMAINING.as_millis(),
                ),
            );
            return Err(err);
        }
        AdmissionRetry::Retry => {}
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "preflight_admission_transport_drop_retry file={} remaining_ms={} \
             reason=stale_or_recycled_controller detail={} (#admissiontransportretry)",
            file.display(),
            remaining.as_millis(),
            agent_doc_secret_redact::redact(&format!("{err:#}")).replace('\n', " "),
        ),
    );
    eprintln!(
        "[agent-doc] preflight admission: controller transport dropped ({err:#}); re-asking once within the remaining {:.1}s budget",
        remaining.as_secs_f32(),
    );
    run_preflight_within_budget(file, remaining, preflight_invocation, chat_prompts)
}

/// Report the preflight deadline the Claude settings for this session wire, and
/// reconcile the agent-doc hook set in passing (`#nestedhookdrift`).
///
/// The deadline in force is read BEFORE any repair: a repaired value only
/// reaches Claude on its next settings load, so the return value is the
/// deadline still in force for THIS turn — the repair fixes the next session,
/// the clamp fixes this one.
///
/// The reconcile covers the settings this session was launched with (cwd and
/// its `.agent-doc` root) AND the document's own git working-tree root, so a
/// submodule document (`src/haiven-dev`) gets its own file repaired even though
/// `make install` and `agent-doc upgrade` never reach it. It adds missing hooks
/// and raises stale timeouts, never touches operator hooks, and is a read+parse
/// no-op when nothing is missing. Best-effort by construction: a hook must never
/// block an ordinary prompt over a settings file, so a failure is reported to
/// the operator's hook log and treated as an unknown deadline.
fn repair_and_report_hook_deadline(
    cwd: &Path,
    document: Option<&Path>,
    configured_budget: std::time::Duration,
) -> Option<u64> {
    // GH #127: the repaired timeout fits the CONFIGURED budget, so raising
    // `AGENT_DOC_PREFLIGHT_HOOK_BUDGET_SECS` past the installed timeout is not
    // silently capped forever.
    let required = crate::skill::preflight_hook_timeout_for_budget(configured_budget);
    // Claude reads project settings from the directory it was launched in; the
    // project root is checked too so a session started in a subdirectory still
    // finds the file that wired the hook.
    let mut session_dirs = vec![cwd.to_path_buf()];
    if let Some(root) = agent_doc_fs::find_project_root(cwd)
        && !session_dirs.contains(&root)
    {
        session_dirs.push(root);
    }
    let mut deadline = None;
    for dir in &session_dirs {
        let Ok(content) = std::fs::read_to_string(dir.join(".claude/settings.json")) else {
            continue;
        };
        // The nearest settings layer that wires the hook is the one in force.
        if let Some(installed) = crate::skill::installed_preflight_hook_timeout_secs(&content) {
            deadline.get_or_insert(installed);
        }
    }
    let mut targets = session_dirs;
    for dir in document
        .map(crate::skill::document_hook_project_dirs)
        .unwrap_or_default()
    {
        if !targets.contains(&dir) {
            targets.push(dir);
        }
    }
    for dir in targets {
        if let Some(reason) = crate::skill::state_dir_skip_reason(&dir) {
            eprintln!(
                "[agent-doc] preflight hook: not reconciling hooks in {}: {reason}",
                dir.display()
            );
            continue;
        }
        // The first install into a directory needs this session document to
        // live there; a settings file that already wires agent-doc is repaired.
        let policy = match document {
            Some(document) => crate::skill::HookInstallPolicy::SessionDocument(document),
            None => crate::skill::HookInstallPolicy::ScanForSessionDocument,
        };
        match crate::skill::ensure_claude_project_hooks(&dir, required, true, policy) {
            Ok(report) => {
                report.log_applied("preflight hook");
                if let (Some(document), crate::skill::ClaudeHookStatus::Drift(changes)) =
                    (document, &report.status)
                {
                    let changes = changes
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ");
                    agent_doc_ops_log_io::log_op(
                        document,
                        &format!(
                            "claude_project_hooks_reconciled settings={} created={} changes=[{}] \
                             (#nestedhookdrift)",
                            report.settings.display(),
                            report.created,
                            changes,
                        ),
                    );
                }
            }
            Err(err) => eprintln!(
                "[agent-doc] could not reconcile agent-doc hooks in {}: {err:#}",
                dir.join(".claude/settings.json").display()
            ),
        }
    }
    deadline
}

fn claim_loop_drain_owner(invocation: &AgentDocInvocation, file: &Path) -> anyhow::Result<()> {
    if !invocation.loop_wrapped {
        return Ok(());
    }
    agent_doc_queue_io::drain_owner::refresh_drain_owner_lease(
        &file.to_string_lossy(),
        agent_doc_queue_io::drain_owner::DRAIN_OWNER_CLAUDE_LOOP,
    )
}

/// Run preflight, converting a budget overrun into a named refusal.
///
/// The worker is left running when the budget expires — preflight has no
/// cancellation point, and stopping it midway is not the goal. The goal is that
/// the *agent* learns why no contract arrived. The process exits immediately
/// after the caller reports the failure, so any cycle the worker opened is left
/// as a stale `preflight_started` that the next turn's recovery closes, which is
/// the same state a harness-side kill produced — except now with a reason
/// attached (`#hookcontractlost`).
///
/// Ordering is safe by construction: [`CONTRACT_MARKER`] is printed by the caller
/// only after preflight returns, so a worker that finishes mid-report can emit a
/// truncated contract but never the seal, and the agent's three-state read still
/// lands on "admission failed".
fn run_preflight_within_budget(
    file: &Path,
    budget: std::time::Duration,
    invocation: agent_doc_preflight_command_io::PreflightInvocation,
    chat_prompts: &[String],
) -> anyhow::Result<String> {
    let preflight_file = file.to_path_buf();
    let chat_prompts = chat_prompts.to_vec();
    run_within_budget(file, budget, move || {
        let mut output = Vec::new();
        agent_doc_preflight_command_io::run_with_options_to_writer(
            &preflight_file,
            agent_doc_preflight_command_io::PreflightOptions {
                probe: false,
                invocation,
                chat_prompts,
            },
            &mut output,
        )?;
        String::from_utf8(output).map_err(anyhow::Error::from)
    })
}

/// [`run_preflight_within_budget`] with the work injected.
///
/// Split out so the budget-expiry path can be tested against a worker that
/// provably does not finish. Driving it with a tiny budget and real preflight
/// instead is a race — a fast-failing preflight wins and the test asserts the
/// wrong branch (CI caught exactly that).
fn run_within_budget<T, F>(file: &Path, budget: std::time::Duration, work: F) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    // `#preflightdeadline`: the run carries an admission deadline (the budget
    // minus a margin). Installing it clamps every bounded wait beneath preflight
    // to the time remaining, and each phase boundary refuses by name once it has
    // passed, so the backstop timeout below is reached only by a step that
    // blocks outside every clamped wait.
    let progress =
        agent_doc_preflight_command_io::progress::PreflightProgress::with_admission_deadline(
            budget,
        );
    let worker_progress = progress.clone();
    let worker = std::thread::Builder::new()
        .name("agent-doc-preflight-hook".to_string())
        .spawn(move || {
            let _phases =
                agent_doc_preflight_command_io::progress::install(worker_progress.clone());
            // Classify before `_phases` drops, while the running phase is recorded.
            let outcome = work().map_err(|err| worker_progress.refuse_failed_run(err));
            // The receiver is gone on a budget overrun; the send failing there is
            // the expected shape, not a swallowed error.
            let _send_after_overrun = tx.send(outcome);
        })?;

    match rx.recv_timeout(budget) {
        Ok(Ok(value)) => {
            // Join only on the path where the worker already finished, so a
            // slow preflight can never block past the budget.
            worker.join().ok();
            report_admitted_phases(file, budget, &progress.snapshot());
            Ok(value)
        }
        Ok(Err(err)) => {
            worker.join().ok();
            if let Some(refusal) = err
                .downcast_ref::<agent_doc_preflight_command_io::progress::PreflightAdmissionRefused>()
            {
                report_deadline_refusal(file, refusal);
            }
            Err(err)
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let snapshot = progress.snapshot();
            report_overrun_phases(file, budget, &snapshot);
            Err(anyhow::anyhow!(overrun_reason(file, budget, &snapshot)))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(anyhow::anyhow!(
            "preflight worker terminated without reporting an outcome for {}",
            file.display()
        )),
    }
}

/// Where the preflight was when the admission budget expired (GH #78).
///
/// The phase still running is the measured cause; it replaces the fixed guess
/// ("usually a wedged project controller or supervisor") this refusal used to
/// carry, which an observed overrun with a ready controller had already refuted.
fn overrun_phase_clause(
    snapshot: &agent_doc_preflight_command_io::progress::ProgressSnapshot,
) -> String {
    let completed = if snapshot.completed.is_empty() {
        String::new()
    } else {
        format!(
            "; completed phases, costliest first: {}",
            snapshot.breakdown()
        )
    };
    match snapshot.running {
        Some((label, running)) => format!(
            "It was still in preflight phase `{label}` ({}ms in that phase) when the budget expired{completed}.",
            running.as_millis()
        ),
        None if snapshot.completed.is_empty() => {
            "Preflight recorded no phase before the budget expired: it never reached its first step."
                .to_string()
        }
        None => format!("Preflight had left every instrumented phase{completed}."),
    }
}

/// The refusal reason for a budget overrun.
///
/// It names the measured phase, an `admin inspect` invocation that is accepted
/// as written (the bare form is rejected without a target), and what happened
/// to the abandoned worker: it ends when this hook process exits, so it cannot
/// race the next trigger.
fn overrun_reason(
    file: &Path,
    budget: std::time::Duration,
    snapshot: &agent_doc_preflight_command_io::progress::ProgressSnapshot,
) -> String {
    format!(
        "preflight exceeded the hook's {}s admission budget for {} and was abandoned. {} \
         Check `agent-doc admin inspect {}` and that phase in `.agent-doc/logs/ops.log`. \
         The abandoned preflight worker stops when this hook process exits, so it cannot race \
         the next trigger; a `preflight_started` cycle it opened is closed by the next turn's \
         recovery. Override the budget with {}=<seconds>. {HOOK_TIMEOUT_CAP_NOTE}",
        budget.as_secs(),
        file.display(),
        overrun_phase_clause(snapshot),
        file.display(),
        HOOK_ADMISSION_BUDGET_ENV
    )
}

/// Record the overrun's phase breakdown where an operator reads after the fact,
/// in the same `[perf]` shape as `session_check.operations`.
fn report_overrun_phases(
    file: &Path,
    budget: std::time::Duration,
    snapshot: &agent_doc_preflight_command_io::progress::ProgressSnapshot,
) {
    let running = snapshot
        .running
        .map(|(label, running)| format!("{label}:{}ms", running.as_millis()))
        .unwrap_or_else(|| "-".to_string());
    let line = format!(
        "preflight_admission_overrun file={} budget_ms={} elapsed_ms={} running={} completed={} (#preflightoverrunphase)",
        file.display(),
        budget.as_millis(),
        snapshot.elapsed.as_millis(),
        running,
        if snapshot.completed.is_empty() {
            "-".to_string()
        } else {
            snapshot.breakdown()
        },
    );
    eprintln!("[perf] {line}");
    agent_doc_ops_log_io::log_op(file, &line);
}

/// `#q-e9483473162d`: record where an ADMITTED preflight spent its time, in the
/// same shape as [`report_overrun_phases`]. Only overruns used to leave a
/// breakdown, so a hook that took 40s of a 90s budget left no evidence of which
/// phase to move off the admission path.
fn report_admitted_phases(
    file: &Path,
    budget: std::time::Duration,
    snapshot: &agent_doc_preflight_command_io::progress::ProgressSnapshot,
) {
    let line = format!(
        "preflight_admission_phases file={} budget_ms={} elapsed_ms={} completed={} (#q-e9483473162d)",
        file.display(),
        budget.as_millis(),
        snapshot.elapsed.as_millis(),
        if snapshot.completed.is_empty() {
            "-".to_string()
        } else {
            snapshot.breakdown()
        },
    );
    eprintln!("[perf] {line}");
    agent_doc_ops_log_io::log_op(file, &line);
}

/// Record a deadline refusal where an operator reads after the fact. The phase
/// it names is the evidence `#preflightdeadline` step 3 waits for: the work to
/// move off the admission path.
fn report_deadline_refusal(
    file: &Path,
    refusal: &agent_doc_preflight_command_io::progress::PreflightAdmissionRefused,
) {
    use agent_doc_preflight_command_io::progress::RefusalPoint;
    let point = match refusal.point {
        RefusalPoint::BeforePhase(_) => "before_phase",
        RefusalPoint::DuringPhase(_) => "during_phase",
    };
    let line = format!(
        "preflight_admission_deadline_refused file={} phase={} point={} elapsed_ms={} \
         deadline_ms={} budget_ms={} previous={} completed={} (#preflightdeadline)",
        file.display(),
        refusal.phase(),
        point,
        refusal.elapsed.as_millis(),
        refusal.deadline_after.as_millis(),
        refusal.budget.as_millis(),
        refusal
            .previous
            .map(|(label, took)| format!("{label}:{}ms", took.as_millis()))
            .unwrap_or_else(|| "-".to_string()),
        if refusal.completed.is_empty() {
            "-"
        } else {
            refusal.completed.as_str()
        },
    );
    eprintln!("[perf] {line}");
    agent_doc_ops_log_io::log_op(file, &line);
}

/// Apply [`expand_pane_document_trigger`] at a hook entry point, using this
/// hook process's `$TMUX_PANE` (inherited from the harness running in the pane).
///
/// `None` means a refusal was already emitted and the hook must stop.
fn pane_resolved_input(
    input: agent_doc_codex_hook_io::UserPromptSubmitInput,
) -> Option<(
    agent_doc_codex_hook_io::UserPromptSubmitInput,
    Option<String>,
)> {
    let pane = agent_doc_tmux_io::current_pane_id_from_env();
    match expand_pane_document_trigger(&input, pane.as_deref()) {
        PaneTriggerExpansion::Unchanged => Some((input, None)),
        PaneTriggerExpansion::Resolved { input, notice } => Some((input, Some(notice))),
        PaneTriggerExpansion::Refused { reason } => {
            eprintln!("[agent-doc] preflight hook refused a no-FILE trigger: {reason}");
            emit_user_prompt_submit_context(&pane_document_refusal_payload(&reason));
            None
        }
    }
}

/// Claude Code `UserPromptSubmit` hook entry point.
///
/// Reads the hook payload from stdin. When the prompt is an `agent-doc <FILE>`
/// trigger, runs the preflight pipeline in-process; its stdout is the cycle
/// contract, which Claude Code injects as context for the turn about to start —
/// so the agent receives the contract *with* the prompt instead of having to
/// remember to shell back for it.
///
/// The hook process remains best-effort so ordinary non-agent-doc prompts are
/// never blocked. The agent-doc skill fails closed when this hook does not emit
/// a contract; the model never recreates admission by invoking preflight.
pub fn handle_user_prompt_submit() -> anyhow::Result<()> {
    let payload = match read_stdin_payload() {
        Ok(payload) => payload,
        Err(err) => {
            eprintln!("[agent-doc] preflight hook payload read failed: {err:#}");
            return Ok(());
        }
    };
    let input =
        match serde_json::from_str::<agent_doc_codex_hook_io::UserPromptSubmitInput>(&payload) {
            Ok(input) => input,
            Err(err) => {
                eprintln!("[agent-doc] preflight hook JSON parse failed: {err}");
                return Ok(());
            }
        };
    let Some((input, pane_notice)) = pane_resolved_input(input) else {
        return Ok(());
    };
    let cwd = PathBuf::from(&input.cwd);

    // Claude's Stop hook needs the same exact-session document binding as
    // Codex. Persist it before admission so a cycle is never opened without a
    // Stop boundary capable of finding the document again.
    // Tagged `Claude` so a later `agent: codex` switch can never project this
    // Claude Code session id as a Codex resume id.
    if let Err(err) = agent_doc_codex_hook_io::apply_user_prompt_submit_for_harness(
        &input,
        agent_doc_codex_hook_io::HookHarness::Claude,
    ) {
        eprintln!("[agent-doc] Claude session tracking failed: {err:#}");
        if tracking_recognized_trigger(&input.prompt) {
            emit_admission_failure(&input.cwd, &err.context("Claude session tracking failed"));
        }
        return Ok(());
    }

    // Every outcome is already reported to the agent and the operator inside
    // `run_preflight_for_prompt`, so a refusal never blocks an ordinary prompt.
    let admission = run_preflight_for_prompt(
        &input.prompt,
        &cwd,
        pane_notice.as_deref(),
        None,
        agent_doc_preflight_command_io::PreflightInvocation::ClaudeCodeHook,
        Some(&input),
    );
    emit_not_a_trigger_context(admission.admission, &input, &cwd);
    Ok(())
}

/// Turn context for an exact same-turn repeat of an admitted Codex trigger.
///
/// Both shapes keep the turn's original admission authoritative and leave the
/// exact-thread binding untouched (no refusal receipt), so the Codex Stop hook
/// still owns the continuation edge.
///
/// `#fixrunturn`: when the turn's own closeout is in flight, the repeat is an
/// operator Run that arrived mid-finalize. It must neither start a second
/// response nor be refused: refusing stamped `preflight_admitted=false`, and the
/// Stop hook then retired the binding without the queue continuation, so the
/// operator's pending prompt was dropped. Coalesced, the closeout finishes and
/// the Stop hook re-dispatches the pending prompt (auto-queue continuation or
/// active-session-prompt writeback) once the cycle commits.
fn same_turn_repeat_context(
    existing: &agent_doc_codex_hook_io::SameTurnAdmittedInvocation,
) -> anyhow::Result<String> {
    use agent_doc_codex_hook_io::SameTurnRepeatKind;
    match existing.kind {
        SameTurnRepeatKind::OpenPreflight => {
            let reuse = serde_json::to_string_pretty(&serde_json::json!({
                "reused_admission": true,
                "kind": existing.kind.as_str(),
                "document": existing.doc_path,
                "cycle_id": existing.cycle_id,
                "required_action": "Continue the unresolved work in the current turn; the original cycle contract remains authoritative.",
            }))?;
            Ok(format!(
                "{reuse}\n{CONTRACT_MARKER}\n{CODEX_IN_PANE_ADMISSION_DIRECTIVE}"
            ))
        }
        SameTurnRepeatKind::CloseoutInFlight { phase } => {
            agent_doc_ops_log_io::log_op(
                &existing.doc_path,
                &format!(
                    "codex_same_turn_repeat_coalesced_into_closeout file={} cycle_id={} phase={} binding=preserved continuation_owner=codex_stop (#fixrunturn)",
                    existing.doc_path.display(),
                    existing.cycle_id,
                    phase.as_str(),
                ),
            );
            let reuse = serde_json::to_string_pretty(&serde_json::json!({
                "reused_admission": true,
                "kind": existing.kind.as_str(),
                "document": existing.doc_path,
                "cycle_id": existing.cycle_id,
                "cycle_phase": phase.as_str(),
                "required_action": "This turn already owns the document and its closeout for this cycle is still in flight. Let that closeout finish; do not start a second response, rerun finalize/write, recapture, or report a refusal. End the turn normally once the closeout returns: the Stop hook re-dispatches any pending operator prompt as a continuation of this turn.",
            }))?;
            Ok(format!(
                "{reuse}\n{CONTRACT_MARKER}\n{CODEX_CLOSEOUT_IN_FLIGHT_DIRECTIVE}"
            ))
        }
    }
}

/// Codex `UserPromptSubmit` entry point.
///
/// Codex installs one hook command, so admission and session tracking are kept
/// in this one binary-owned transaction. Tracking runs first: if it cannot be
/// made durable, preflight does not open a cycle that the Stop hook cannot find.
/// A successful preflight then writes the contract and its final marker to
/// stdout, which Codex injects as additional context for the arriving turn.
pub fn handle_codex_user_prompt_submit() -> anyhow::Result<()> {
    let payload = match read_stdin_payload() {
        Ok(payload) => payload,
        Err(err) => {
            eprintln!("[agent-doc] Codex user-prompt-submit payload read failed: {err:#}");
            return Ok(());
        }
    };
    let input =
        match serde_json::from_str::<agent_doc_codex_hook_io::UserPromptSubmitInput>(&payload) {
            Ok(input) => input,
            Err(err) => {
                eprintln!("[agent-doc] Codex user-prompt-submit JSON parse failed: {err}");
                return Ok(());
            }
        };
    // Before the same-turn check, so a repeated bare trigger compares as the
    // same canonical `<FILE>` prompt its first admission recorded.
    let Some((input, pane_notice)) = pane_resolved_input(input) else {
        return Ok(());
    };

    // Codex may deliver a second identical trigger as real-time steering into
    // the turn whose hook already admitted this document. Preserve that
    // admission before `apply_user_prompt_submit` replaces its receipt with a
    // fresh pending one. Exact turn/prompt/document identity keeps unrelated
    // and genuinely new prompts on the normal fail-closed path.
    if let Some(existing) = agent_doc_codex_hook_io::same_turn_admitted_invocation(&input)? {
        emit_user_prompt_submit_context(&same_turn_repeat_context(&existing)?);
        return Ok(());
    }

    if let Err(err) = agent_doc_codex_hook_io::apply_user_prompt_submit(&input) {
        eprintln!("[agent-doc] Codex session tracking failed: {err:#}");
        // Tracking failed, so preflight must not open a cycle the Stop hook
        // cannot find. When this prompt *was* an `agent-doc <FILE>` trigger the
        // agent would otherwise see silence, so name the refusal
        // (`#hookcontractlost`). Ordinary prompts stay untouched.
        if tracking_recognized_trigger(&input.prompt) {
            emit_admission_failure(&input.cwd, &err.context("Codex session tracking failed"));
        }
        return Ok(());
    }
    if invoked_document(&input.prompt).is_some() {
        // A process timeout must retain refusal, never reuse an older admission.
        agent_doc_codex_hook_io::record_preflight_admission(&input, false)?;
    }
    let admission = run_preflight_for_prompt(
        &input.prompt,
        Path::new(&input.cwd),
        pane_notice.as_deref(),
        Some(CODEX_IN_PANE_ADMISSION_DIRECTIVE),
        agent_doc_preflight_command_io::PreflightInvocation::CodexHook,
        Some(&input),
    );
    if admission.admission == HookAdmission::Admitted {
        agent_doc_codex_hook_io::record_preflight_outcome(
            &input,
            true,
            None,
            Some(admission.no_changes),
        )?;
    } else if admission.admission == HookAdmission::Failed
        && let Some(reason) = admission.refusal_reason.as_deref()
    {
        agent_doc_codex_hook_io::record_preflight_outcome(&input, false, Some(reason), None)?;
    }
    emit_not_a_trigger_context(admission.admission, &input, Path::new(&input.cwd));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        HOOK_ADMISSION_BUDGET_SECS, admission_budget_under_harness_deadline,
        repair_and_report_hook_deadline,
    };
    use std::time::Duration;

    fn default_budget() -> Duration {
        Duration::from_secs(HOOK_ADMISSION_BUDGET_SECS)
    }

    /// GH #127: an operator budget above the installed timeout used to be
    /// capped silently by the clamp. The repair now raises the timeout to fit
    /// the configured budget, so the next session gets the whole budget.
    #[test]
    fn a_larger_configured_budget_raises_the_installed_timeout_to_fit_it() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(
            &settings,
            serde_json::to_string_pretty(&serde_json::json!({
                "hooks": { "UserPromptSubmit": [{ "hooks": [{
                    "type": "command",
                    "command": "agent-doc hook preflight-user-prompt-submit",
                    "timeout": crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS
                }]}]}
            }))
            .unwrap(),
        )
        .unwrap();
        let configured = Duration::from_secs(300);
        let in_force = repair_and_report_hook_deadline(dir.path(), None, configured);
        assert_eq!(in_force, Some(crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS));
        // THIS turn is still clamped by the timeout in force...
        assert!(admission_budget_under_harness_deadline(configured, in_force) < configured);
        // ...but the repaired timeout admits the whole budget next session.
        let repaired = crate::skill::installed_preflight_hook_timeout_secs(
            &std::fs::read_to_string(&settings).unwrap(),
        );
        assert_eq!(repaired, Some(330));
        assert_eq!(
            admission_budget_under_harness_deadline(configured, repaired),
            configured
        );
        // The default budget keeps the default timeout.
        assert_eq!(
            crate::skill::preflight_hook_timeout_for_budget(default_budget()),
            crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS
        );
    }

    #[test]
    fn an_untimed_installed_hook_clamps_the_budget_under_claudes_own_deadline() {
        // `#hookcontractlost`, submodule half. A checkout wired by a binary that
        // predates the installed timeout gets Claude's 30s default, and Claude
        // DISCARDS the hook's output on expiry. A 90s budget under a 30s
        // deadline means the binary is killed before it can name its overrun, so
        // the agent sees the same silence as an unwired hook — which is exactly
        // what stalled a live `src/haiven-dev` session on 2026-09-11.
        let configured = Duration::from_secs(HOOK_ADMISSION_BUDGET_SECS);
        let clamped = admission_budget_under_harness_deadline(
            configured,
            Some(crate::skill::CLAUDE_DEFAULT_HOOK_TIMEOUT_SECS),
        );
        assert!(
            clamped < Duration::from_secs(crate::skill::CLAUDE_DEFAULT_HOOK_TIMEOUT_SECS),
            "the budget must leave room to print the refusal before the harness kills the hook, \
             got {clamped:?}"
        );
        assert_eq!(clamped, Duration::from_secs(25));
    }

    #[test]
    fn a_correctly_installed_hook_keeps_the_configured_budget() {
        let configured = Duration::from_secs(HOOK_ADMISSION_BUDGET_SECS);
        assert_eq!(
            admission_budget_under_harness_deadline(
                configured,
                Some(crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS)
            ),
            configured,
            "the installed 120s timeout already exceeds the budget; clamping must be a no-op"
        );
        assert_eq!(
            admission_budget_under_harness_deadline(configured, None),
            configured,
            "a hook wired in another settings layer has no known deadline to clamp against"
        );
        // A pathologically small deadline must not refuse turns a healthy
        // controller could still admit.
        assert_eq!(
            admission_budget_under_harness_deadline(configured, Some(2)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn a_session_repairs_the_stale_hook_timeout_it_ran_under() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        // The exact shape a pre-timeout binary left in `src/haiven-dev`.
        std::fs::write(
            &settings,
            serde_json::to_string_pretty(&serde_json::json!({
                "hooks": {
                    "UserPromptSubmit": [{
                        "hooks": [
                            { "type": "command", "command": "agent-doc turn-status active" },
                            { "type": "command", "command": "agent-doc hook preflight-user-prompt-submit" }
                        ]
                    }]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        // The deadline reported is the one still in force for THIS turn, not the
        // repaired value — Claude has not reloaded settings yet.
        assert_eq!(
            repair_and_report_hook_deadline(dir.path(), None, default_budget()),
            Some(crate::skill::CLAUDE_DEFAULT_HOOK_TIMEOUT_SECS)
        );

        let repaired = std::fs::read_to_string(&settings).unwrap();
        assert_eq!(
            crate::skill::installed_preflight_hook_timeout_secs(&repaired),
            Some(crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS),
            "the next session must get the full timeout"
        );
        assert!(
            repaired.contains("agent-doc turn-status active"),
            "the repair must not disturb the operator's other hooks"
        );
        // Idempotent: a second pass reports the repaired deadline and rewrites nothing.
        assert_eq!(
            repair_and_report_hook_deadline(dir.path(), None, default_budget()),
            Some(crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS)
        );
    }

    #[test]
    fn a_deliberately_larger_operator_timeout_is_never_lowered() {
        // Raise-only. A bigger deadline strengthens the `#hookcontractlost`
        // invariant, so the repair must leave it alone; only a deadline below
        // the default can produce the silent output-discard.
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(
            &settings,
            serde_json::to_string_pretty(&serde_json::json!({
                "hooks": { "UserPromptSubmit": [{ "hooks": [{
                    "type": "command",
                    "command": "agent-doc hook preflight-user-prompt-submit",
                    "timeout": 300
                }]}]}
            }))
            .unwrap(),
        )
        .unwrap();

        assert_eq!(
            repair_and_report_hook_deadline(dir.path(), None, default_budget()),
            Some(300)
        );
        assert_eq!(
            crate::skill::installed_preflight_hook_timeout_secs(
                &std::fs::read_to_string(&settings).unwrap()
            ),
            Some(300),
            "a larger operator-chosen deadline must survive the repair"
        );
    }

    #[test]
    fn a_settings_file_without_agent_doc_hooks_outside_a_project_is_left_alone() {
        // Not an agent-doc project (no `.agent-doc/`) and the file wires no
        // agent-doc hook: the reconcile must neither add hooks nor reformat it.
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let original = "{\"hooks\":{\"Stop\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"echo bye\"}]}]}}";
        std::fs::write(&settings, original).unwrap();

        assert_eq!(
            repair_and_report_hook_deadline(dir.path(), None, default_budget()),
            None
        );
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), original);
    }

    #[test]
    fn a_settings_file_wiring_only_turn_status_gains_the_rest_of_the_hook_set() {
        // `#nestedhookdrift` reverses the old "never add a hook the file does
        // not already wire" rule: an agent-doc settings file written by an older
        // binary is exactly the one missing hooks, and nothing else repairs it.
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(
            &settings,
            serde_json::to_string_pretty(&serde_json::json!({
                "hooks": { "UserPromptSubmit": [{ "hooks": [
                    { "type": "command", "command": "agent-doc turn-status active" }
                ]}]}
            }))
            .unwrap(),
        )
        .unwrap();

        // The preflight hook was wired in another layer, so no deadline here.
        assert_eq!(
            repair_and_report_hook_deadline(dir.path(), None, default_budget()),
            None
        );
        let repaired = std::fs::read_to_string(&settings).unwrap();
        for spec in
            crate::skill::required_claude_project_hooks(crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS)
        {
            assert_eq!(
                repaired.matches(spec.command).count(),
                if spec.command == "agent-doc turn-status idle" {
                    2
                } else {
                    1
                },
                "{} must be wired exactly once per event in {repaired}",
                spec.command
            );
        }
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(["-c", "user.email=t@example.com", "-c", "user.name=T"])
            .args([
                "-c",
                "protocol.file.allow=always",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }

    /// A superproject whose settings carry the full set, a submodule whose
    /// settings predate the steering and claude-stop hooks (the exact
    /// 2026-08-02 `src/haiven-dev` shape, operator tmux border hooks included),
    /// and a plain nested repo that is not an agent-doc project.
    struct NestedFixture {
        _tmp: tempfile::TempDir,
        superproject: std::path::PathBuf,
        submodule: std::path::PathBuf,
        plain: std::path::PathBuf,
    }

    const OPERATOR_STOP: &str = "tmux set-option -p pane-border-style 'fg=colour226' 2>/dev/null; \
                                 tmux set-option -pu pane-active-border-style 2>/dev/null";
    const OPERATOR_PROMPT: &str = "tmux set-option -p pane-border-style 'fg=colour39' 2>/dev/null; \
                                   tmux set-option -pu pane-active-border-style 2>/dev/null";

    /// Byte-for-byte the `src/haiven-dev/.claude/settings.json` that predates
    /// the steering and claude-stop hooks (haiven-dev 47f34642, 2026-08-02),
    /// including its non-alphabetical `type`/`timeout` key order.
    fn stale_submodule_settings() -> String {
        let entry = |command: &str| {
            format!(
                "      {{\n        \"hooks\": [\n          {{\n            \"command\": {},\n            \"type\": \"command\"\n          }}\n        ]\n      }}",
                serde_json::to_string(command).unwrap()
            )
        };
        let event = |name: &str, entries: &[String]| {
            format!("    \"{name}\": [\n{}\n    ]", entries.join(",\n"))
        };
        let preflight = "      {\n        \"hooks\": [\n          {\n            \"command\": \"agent-doc hook preflight-user-prompt-submit\",\n            \"type\": \"command\",\n            \"timeout\": 120\n          }\n        ]\n      }".to_string();
        let events = [
            event(
                "PreToolUse",
                &[entry("agent-doc hook coined-id-pre-tool-use")],
            ),
            event("SessionStart", &[entry("agent-doc turn-status idle")]),
            event(
                "Stop",
                &[entry(OPERATOR_STOP), entry("agent-doc turn-status idle")],
            ),
            event(
                "UserPromptSubmit",
                &[
                    entry(OPERATOR_PROMPT),
                    entry("agent-doc turn-status active"),
                    preflight,
                ],
            ),
        ];
        format!("{{\n  \"hooks\": {{\n{}\n  }}\n}}\n", events.join(",\n"))
    }

    /// Every line of `before` appears in `after`, in order: the reconcile only
    /// inserted lines (a trailing `}` gaining a `,` is the one allowed edit).
    fn assert_purely_additive(before: &str, after: &str) {
        let mut after_lines = after.lines();
        for line in before.lines() {
            assert!(
                after_lines.any(|candidate| candidate == line
                    || candidate.strip_suffix(',') == Some(line)),
                "line {line:?} of the original settings was rewritten or reordered:\n{after}"
            );
        }
    }

    fn nested_fixture() -> NestedFixture {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let superproject = base.join("super");
        let origin = base.join("sub-origin");
        for dir in [&superproject, &origin] {
            std::fs::create_dir_all(dir.join(".agent-doc")).unwrap();
            git(dir, &["init", "-q", "--initial-branch=main"]);
        }
        std::fs::create_dir_all(origin.join(".claude")).unwrap();
        std::fs::write(
            origin.join(".claude/settings.json"),
            stale_submodule_settings(),
        )
        .unwrap();
        std::fs::create_dir_all(origin.join("tasks")).unwrap();
        std::fs::write(origin.join("tasks/plan.md"), "# plan\n").unwrap();
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-q", "-m", "seed"]);
        crate::skill::merge_claude_turn_status_hooks(&superproject.join(".claude/settings.json"))
            .unwrap();
        git(&superproject, &["add", "-A"]);
        git(&superproject, &["commit", "-q", "-m", "seed"]);
        git(
            &superproject,
            &[
                "submodule",
                "add",
                "-q",
                origin.to_str().unwrap(),
                "src/sub",
            ],
        );
        let submodule = superproject.join("src/sub");
        // `.agent-doc/` is per-checkout state, never committed.
        std::fs::create_dir_all(submodule.join(".agent-doc")).unwrap();
        let plain = superproject.join("src/plain");
        std::fs::create_dir_all(plain.join("tasks")).unwrap();
        git(&plain, &["init", "-q", "--initial-branch=main"]);
        std::fs::write(plain.join("tasks/notes.md"), "# notes\n").unwrap();
        NestedFixture {
            _tmp: tmp,
            superproject,
            submodule,
            plain,
        }
    }

    fn hook_commands_for(settings: &serde_json::Value, event: &str) -> Vec<String> {
        settings["hooks"][event]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|entry| entry["hooks"].as_array().cloned().unwrap_or_default())
            .filter_map(|hook| hook["command"].as_str().map(str::to_string))
            .collect()
    }

    /// `#nestedhookdrift`: a preflight admission of a submodule document repairs
    /// the submodule's OWN settings (the file Claude Code and Grok load for a
    /// session rooted there), adding exactly the missing hooks, leaving operator
    /// hooks and their order untouched; a second run changes nothing.
    #[test]
    fn preflight_of_a_submodule_document_adds_exactly_the_missing_hooks_to_its_own_settings() {
        let fixture = nested_fixture();
        let sub_settings = fixture.submodule.join(".claude/settings.json");
        let super_settings = fixture.superproject.join(".claude/settings.json");
        let super_before = std::fs::read_to_string(&super_settings).unwrap();
        let before: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&sub_settings).unwrap()).unwrap();
        assert!(
            fixture.submodule.join(".git").is_file(),
            "the fixture must be a real submodule (gitfile)"
        );

        let document = fixture.submodule.join("tasks/plan.md");
        // Session launched from the superproject, document in the submodule.
        let in_force = repair_and_report_hook_deadline(
            &fixture.superproject,
            Some(&document),
            default_budget(),
        );
        assert_eq!(in_force, Some(crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS));

        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&sub_settings).unwrap()).unwrap();
        assert_eq!(
            hook_commands_for(&after, "PostToolUse"),
            vec![crate::skill::STEERING_POSTTOOLUSE_COMMAND.to_string()]
        );
        assert_eq!(
            hook_commands_for(&after, "SubagentStop"),
            vec!["agent-doc hook subagent-stop".to_string()]
        );
        assert_eq!(
            hook_commands_for(&after, "Stop"),
            vec![
                OPERATOR_STOP.to_string(),
                "agent-doc turn-status idle".to_string(),
                "agent-doc hook claude-stop".to_string(),
            ],
            "the operator Stop hook keeps its place; claude-stop is appended"
        );
        // Byte level: nothing was rewritten or reordered, only inserted.
        assert_purely_additive(
            &stale_submodule_settings(),
            &std::fs::read_to_string(&sub_settings).unwrap(),
        );
        // Everything else is exactly as it was: operator hooks untouched.
        for event in ["PreToolUse", "SessionStart", "UserPromptSubmit"] {
            assert_eq!(
                after["hooks"][event], before["hooks"][event],
                "{event} changed"
            );
        }
        let after_keys: Vec<_> = after["hooks"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let mut expected_keys: Vec<_> = before["hooks"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        expected_keys.push("PostToolUse".to_string());
        expected_keys.push("SubagentStop".to_string());
        expected_keys.push("PreCompact".to_string());
        expected_keys.sort();
        let mut sorted_after = after_keys.clone();
        sorted_after.sort();
        assert_eq!(
            sorted_after, expected_keys,
            "PostToolUse, SubagentStop, and PreCompact were added"
        );
        assert_eq!(
            std::fs::read_to_string(&super_settings).unwrap(),
            super_before,
            "the already-complete superproject file is not rewritten"
        );

        // Idempotent: a second admission writes nothing anywhere.
        let repaired = std::fs::read_to_string(&sub_settings).unwrap();
        let mtime = std::fs::metadata(&sub_settings)
            .unwrap()
            .modified()
            .unwrap();
        repair_and_report_hook_deadline(&fixture.superproject, Some(&document), default_budget());
        assert_eq!(std::fs::read_to_string(&sub_settings).unwrap(), repaired);
        assert_eq!(
            std::fs::metadata(&sub_settings)
                .unwrap()
                .modified()
                .unwrap(),
            mtime
        );
        assert_eq!(
            std::fs::read_to_string(&super_settings).unwrap(),
            super_before
        );
    }

    /// The same reconcile from the `agent-doc start` path, and the read-only
    /// drift check that names the fix.
    #[test]
    fn start_reconcile_repairs_the_submodule_and_the_check_reports_drift_read_only() {
        let fixture = nested_fixture();
        let sub_settings = fixture.submodule.join(".claude/settings.json");
        let stale = std::fs::read_to_string(&sub_settings).unwrap();

        let check = crate::skill::ensure_claude_project_hooks(
            &fixture.submodule,
            crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS,
            false,
            crate::skill::HookInstallPolicy::ScanForSessionDocument,
        )
        .unwrap();
        let crate::skill::ClaudeHookStatus::Drift(missing) = &check.status else {
            panic!("expected drift, got {:?}", check.status);
        };
        let missing: Vec<_> = missing.iter().map(ToString::to_string).collect();
        assert_eq!(
            missing,
            vec![
                "added Stop `agent-doc hook claude-stop` (timeout 15s)".to_string(),
                "added SubagentStop `agent-doc hook subagent-stop` (timeout 15s)".to_string(),
                "added PreCompact `agent-doc hook pre-compact` (timeout 15s)".to_string(),
                "added PostToolUse `agent-doc hook steering-post-tool-use` (timeout 10s)"
                    .to_string(),
            ]
        );
        assert_eq!(
            check.fix_command(),
            format!(
                "agent-doc skill hooks --fix --root {}",
                fixture.submodule.display()
            )
        );
        assert_eq!(
            std::fs::read_to_string(&sub_settings).unwrap(),
            stale,
            "the check is read-only"
        );

        crate::skill::reconcile_document_project_hooks(
            &fixture.submodule.join("tasks/plan.md"),
            "start",
        );
        let check = crate::skill::ensure_claude_project_hooks(
            &fixture.submodule,
            crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS,
            false,
            crate::skill::HookInstallPolicy::ScanForSessionDocument,
        )
        .unwrap();
        assert_eq!(check.status, crate::skill::ClaudeHookStatus::Current);
    }

    /// A nested repo with no `.agent-doc/` and no settings file is not an
    /// agent-doc project: neither preflight nor start creates a file there.
    #[test]
    fn a_non_agent_doc_repo_gets_no_settings_file() {
        let fixture = nested_fixture();
        let document = fixture.plain.join("tasks/notes.md");
        repair_and_report_hook_deadline(&fixture.plain, Some(&document), default_budget());
        crate::skill::reconcile_document_project_hooks(&document, "start");
        assert!(
            !fixture.plain.join(".claude").exists(),
            "a non-agent-doc repo must not gain a .claude directory"
        );
        let report = crate::skill::ensure_claude_project_hooks(
            &fixture.plain,
            crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS,
            true,
            crate::skill::HookInstallPolicy::Explicit,
        )
        .unwrap();
        assert_eq!(
            report.status,
            crate::skill::ClaudeHookStatus::NotAgentDocProject
        );
        // An explicit `--fix --root` creates one for an agent-doc project.
        let fresh = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(fresh.path().join(".agent-doc")).unwrap();
        let report = crate::skill::ensure_claude_project_hooks(
            fresh.path(),
            crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS,
            true,
            crate::skill::HookInstallPolicy::Explicit,
        )
        .unwrap();
        assert!(report.created);
        assert!(fresh.path().join(".claude/settings.json").is_file());
    }

    /// The known-project fan-out (`make install`) created settings in ~18
    /// submodules that merely carry `.agent-doc/` state. A discovered root with
    /// no session document is never created; one holding a session document
    /// (agent-doc frontmatter, or a `[documents] include` match) is.
    #[test]
    fn known_project_reconcile_creates_settings_only_where_a_session_document_lives() {
        fn ensure(
            dir: &std::path::Path,
            policy: crate::skill::HookInstallPolicy<'_>,
        ) -> crate::skill::ClaudeHookReport {
            crate::skill::ensure_claude_project_hooks(
                dir,
                crate::skill::PREFLIGHT_HOOK_TIMEOUT_SECS,
                true,
                policy,
            )
            .unwrap()
        }
        let scan = crate::skill::HookInstallPolicy::ScanForSessionDocument;

        // `.agent-doc/` state, markdown, but no session document. Session
        // documents hidden in skipped places (state dirs, `_quarantine`,
        // `target`, a nested repo) do not count either.
        let bare = tempfile::tempdir().unwrap();
        let bare = bare.path();
        std::fs::create_dir_all(bare.join(".agent-doc")).unwrap();
        std::fs::write(bare.join("README.md"), "# readme\n").unwrap();
        let session = "---\nagent_doc_format: template\n---\n\n# plan\n";
        for hidden in [
            "_quarantine-x/plan.md",
            "target/plan.md",
            ".agent-doc/plan.md",
            "nested/plan.md",
        ] {
            let path = bare.join(hidden);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, session).unwrap();
        }
        std::fs::create_dir_all(bare.join("nested/.git")).unwrap();
        assert!(!crate::skill::root_holds_session_document(bare));
        // `#decisionsearchnofile`: the list is the same walk, every document.
        let scan_docs = crate::skill::session_documents_under(bare);
        assert!(scan_docs.documents.is_empty() && !scan_docs.exhausted);
        for found in ["tasks/b.md", "a.md", "tasks/a.done.md"] {
            let path = bare.join(found);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, session).unwrap();
        }
        assert_eq!(
            crate::skill::session_documents_under(bare).documents,
            [bare.join("a.md"), bare.join("tasks/b.md")]
        );
        std::fs::remove_file(bare.join("a.md")).unwrap();
        std::fs::remove_dir_all(bare.join("tasks")).unwrap();
        assert_eq!(
            ensure(bare, scan).status,
            crate::skill::ClaudeHookStatus::NoSessionDocument
        );
        assert!(!bare.join(".claude").exists(), "no settings for bare state");
        // A document-driven path refuses too when its document lives elsewhere.
        let elsewhere = tempfile::tempdir().unwrap();
        let foreign = elsewhere.path().join("plan.md");
        std::fs::write(&foreign, session).unwrap();
        assert_eq!(
            ensure(
                bare,
                crate::skill::HookInstallPolicy::SessionDocument(&foreign)
            )
            .status,
            crate::skill::ClaudeHookStatus::NoSessionDocument
        );
        assert!(!bare.join(".claude").exists());
        // Same refusal for an existing operator file that wires no agent-doc hook.
        std::fs::create_dir_all(bare.join(".claude")).unwrap();
        let operator = "{\"permissions\":{\"allow\":[]}}\n";
        std::fs::write(bare.join(".claude/settings.json"), operator).unwrap();
        assert_eq!(
            ensure(bare, scan).status,
            crate::skill::ClaudeHookStatus::NoSessionDocument
        );
        assert_eq!(
            std::fs::read_to_string(bare.join(".claude/settings.json")).unwrap(),
            operator
        );

        // A session document by frontmatter: created.
        let with_doc = tempfile::tempdir().unwrap();
        let with_doc = with_doc.path();
        std::fs::create_dir_all(with_doc.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(with_doc.join("tasks")).unwrap();
        std::fs::write(with_doc.join("tasks/plan.md"), session).unwrap();
        let report = ensure(with_doc, scan);
        assert!(report.created, "{:?}", report.status);
        assert!(with_doc.join(".claude/settings.json").is_file());

        // A session document by `[documents] include`: created, also from the
        // document-driven path.
        let by_glob = tempfile::tempdir().unwrap();
        let by_glob = by_glob.path();
        std::fs::create_dir_all(by_glob.join(".agent-doc")).unwrap();
        std::fs::write(
            by_glob.join(".agent-doc/config.toml"),
            "[documents]\ninclude = [\"notes/*.md\"]\n",
        )
        .unwrap();
        std::fs::create_dir_all(by_glob.join("notes")).unwrap();
        std::fs::write(by_glob.join("notes/today.md"), "# today\n").unwrap();
        assert!(crate::skill::root_holds_session_document(by_glob));
        let report = ensure(
            by_glob,
            crate::skill::HookInstallPolicy::SessionDocument(&by_glob.join("notes/today.md")),
        );
        assert!(report.created, "{:?}", report.status);
    }

    /// Controller-registry roots are the process table: a stray controller for
    /// `<root>/.agent-doc` or a skill folder, and leaked `/tmp/.tmp*` fixture
    /// controllers, named "roots" `make install` then wrote settings into.
    #[test]
    fn known_project_roots_skip_state_dirs_skill_dirs_temp_dirs_and_non_git_roots() {
        // Not under a `.tmp*` tempfile component, so only the explicit
        // `temp_roots` decide what counts as temp here.
        let base = tempfile::Builder::new()
            .prefix("hookroots")
            .tempdir()
            .unwrap();
        let base = base.path().canonicalize().unwrap();
        let repo = base.join("work/repo");
        let fake_tmp = base.join("faketmp");
        let leaked = fake_tmp.join("fixture");
        let leaked_dot_tmp = base.join("other/.tmpAbC123");
        let not_git = base.join("work/plain");
        for dir in [&repo, &leaked, &leaked_dot_tmp, &not_git] {
            std::fs::create_dir_all(dir.join(".agent-doc")).unwrap();
        }
        for dir in [&repo, &leaked, &leaked_dot_tmp] {
            std::fs::create_dir_all(dir.join(".git")).unwrap();
        }
        let state = repo.join(".agent-doc");
        let skill = repo.join(".claude/skills/agent-doc/runbooks");
        let git_internal = repo.join(".git/modules/sub");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::create_dir_all(&git_internal).unwrap();

        let kept = crate::skill::filter_known_hook_project_dirs(
            [
                state.clone(),
                skill.clone(),
                git_internal.clone(),
                leaked.clone(),
                leaked_dot_tmp.clone(),
                not_git.clone(),
                repo.clone(),
                repo.clone(),
            ],
            std::slice::from_ref(&fake_tmp),
        );
        assert_eq!(kept, vec![repo.clone()]);
        let reason = |dir: &std::path::Path| {
            crate::skill::known_root_skip_reason(dir, std::slice::from_ref(&fake_tmp))
        };
        assert!(reason(&state).unwrap().contains(".agent-doc"));
        assert!(reason(&skill).unwrap().contains(".claude"));
        assert!(reason(&git_internal).unwrap().contains(".git"));
        assert!(reason(&leaked).unwrap().contains("temp"));
        assert!(reason(&leaked_dot_tmp).unwrap().contains("temp"));
        assert!(reason(&not_git).unwrap().contains("git working-tree root"));
        // A document-driven path never targets a state directory either.
        let doc = skill.join("plan.md");
        std::fs::write(&doc, "---\nagent_doc_format: template\n---\n").unwrap();
        let dirs = crate::skill::document_hook_project_dirs(&doc);
        assert!(
            dirs.iter()
                .all(|dir| crate::skill::state_dir_skip_reason(dir).is_none()),
            "{dirs:?}"
        );
    }

    /// GH #125 (`#chatprompt`): the operator typed a `prompt_presets` key in the
    /// Claude Code chat of a session bound to a document. The hook must tell the
    /// agent to record it, with the preset body, and the next trigger must say
    /// the cycle is not idle until the document records it.
    #[test]
    fn a_chat_preset_key_in_a_bound_session_is_surfaced_and_carried_to_the_next_trigger() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(
            &doc,
            "---\nprompt_presets:\n  '#upgrade': 'Upgrade agent-doc.'\n---\n\n<!-- agent:exchange -->\nhi\n<!-- /agent:exchange -->\n",
        )
        .unwrap();
        let input = |prompt: &str| agent_doc_codex_hook_io::UserPromptSubmitInput {
            session_id: "claude-session".to_string(),
            turn_id: String::new(),
            cwd: dir.path().display().to_string(),
            prompt: prompt.to_string(),
        };

        // Unbound session: an ordinary prompt stays silent.
        let unbound = input("#upgrade");
        agent_doc_codex_hook_io::apply_user_prompt_submit(&unbound).unwrap();
        assert_eq!(super::chat_prompt_hook_context(&unbound), None);

        let trigger = input("/agent-doc task.md");
        agent_doc_codex_hook_io::apply_user_prompt_submit(&trigger).unwrap();
        let chat = input("#upgrade");
        agent_doc_codex_hook_io::apply_user_prompt_submit(&chat).unwrap();
        let context = super::chat_prompt_hook_context(&chat).expect("bound chat prompt");
        assert!(context.starts_with(agent_doc_prompt_contract::chat_prompt::CHAT_PROMPT_MARKER));
        assert!(context.contains("`task.md`"));
        assert!(context.contains("agent:exchange"));
        assert!(context.contains("Upgrade agent-doc."));
        assert!(!context.contains(super::CONTRACT_MARKER));
        let surrogate_id = context
            .split("#chatprompt:")
            .nth(1)
            .and_then(|tail| tail.split(')').next())
            .expect("hook context carries a chat-prompt surrogate ID");
        assert_eq!(surrogate_id.len(), 12);
        assert!(surrogate_id.bytes().all(|byte| byte.is_ascii_hexdigit()));

        let next = input("/agent-doc task.md");
        agent_doc_codex_hook_io::apply_user_prompt_submit(&next).unwrap();
        let notice = super::unrecorded_chat_prompt_notice(&next, &doc).expect("unrecorded");
        assert!(notice.contains("not idle") && notice.contains("chat_prompts"));
        assert!(notice.contains("chat_prompt: \"#upgrade\""));
        assert!(notice.contains(&format!("#chatprompt:{surrogate_id}")));
    }

    /// `#hooktriggerunresolved`: a trigger whose document path does not resolve
    /// must FAIL LOUDLY, not read as an unrelated prompt.
    ///
    /// Both were `NotATrigger`, i.e. total silence — the exact state
    /// `#hookcontractlost` exists to prevent, and the one the agent is told to
    /// treat as an unfixable harness defect. Observed 2026-08-09: a
    /// `/loop agent-doc tasks/agent-doc/agent-doc-bugs2.md` turn produced no
    /// marker of either kind and no preflight activity at all.
    #[test]
    fn a_trigger_whose_path_does_not_resolve_fails_loudly() {
        let dir = tempfile::tempdir().unwrap();
        // The prompt IS a trigger; only the path is wrong for this cwd.
        assert_eq!(
            run_preflight_for_prompt(
                "/loop agent-doc tasks/missing.md",
                dir.path(),
                None,
                None,
                agent_doc_preflight_command_io::PreflightInvocation::ClaudeCodeHook,
                None,
            ),
            HookAdmission::Failed,
            "an unresolvable trigger must be a named failure, never silence"
        );

        // A genuinely unrelated prompt is still a silent no-op — the hook must
        // not start shouting about every prompt in the session.
        assert_eq!(
            run_preflight_for_prompt(
                "what does this function do?",
                dir.path(),
                None,
                None,
                agent_doc_preflight_command_io::PreflightInvocation::ClaudeCodeHook,
                None,
            ),
            HookAdmission::NotATrigger,
        );
        assert_eq!(
            run_preflight_for_prompt(
                "/loop check the deploy",
                dir.path(),
                None,
                None,
                agent_doc_preflight_command_io::PreflightInvocation::ClaudeCodeHook,
                None,
            ),
            HookAdmission::NotATrigger,
        );
    }

    #[test]
    fn loop_admission_claims_lease_before_preflight() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("task.md");
        std::fs::write(&file, "# Session\n").unwrap();
        let invocation = invoked_agent_doc("/loop agent-doc task.md").unwrap();

        claim_loop_drain_owner(&invocation, &file).unwrap();

        let lease =
            agent_doc_queue_io::drain_owner::read_drain_owner_lease(&file.to_string_lossy())
                .expect("loop admission must hold a drain-owner lease");
        assert_eq!(
            lease.owner,
            agent_doc_queue_io::drain_owner::DRAIN_OWNER_CLAUDE_LOOP
        );
    }
    use super::*;

    /// `#hookcontractlost`: a preflight that outruns its budget must produce a
    /// reason, not silence. Without this the harness kills the hook and discards
    /// its output, leaving the agent unable to tell a slow hook from an unwired
    /// one — the exact state the admission-failure marker exists to remove.
    #[test]
    fn budget_overrun_reports_a_reason_instead_of_hanging() {
        // The worker must provably not finish, or a fast-failing one wins the
        // race and this asserts the completion branch instead of the overrun.
        let release = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_release = std::sync::Arc::clone(&release);

        // 200ms budget => 150ms admission deadline, comfortably after both
        // phase boundaries below, so this exercises the backstop (a step that
        // blocks outside every clamped wait), not the deadline refusal.
        let err = run_within_budget(
            Path::new("/nonexistent/agent-doc-budget-probe.md"),
            std::time::Duration::from_millis(200),
            move || {
                agent_doc_preflight_command_io::progress::enter("resolve_initial_document")?;
                std::thread::sleep(std::time::Duration::from_millis(2));
                agent_doc_preflight_command_io::progress::enter("settle_debounce")?;
                while !worker_release.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(())
            },
        )
        .expect_err("a worker that outlives the budget cannot admit");
        release.store(true, std::sync::atomic::Ordering::SeqCst);

        let message = format!("{err:#}");
        assert!(
            message.contains("admission budget"),
            "overrun must name the budget: {message}"
        );
        assert!(
            message.contains(HOOK_ADMISSION_BUDGET_ENV),
            "overrun must name the override: {message}"
        );
        assert!(
            message.contains("raise both"),
            "GH #127: the overrun remedy must name the hook timeout cap: {message}"
        );
        // GH #78: the cause is measured, not asserted.
        assert!(
            message.contains("still in preflight phase `settle_debounce`"),
            "overrun must name the phase still running: {message}"
        );
        assert!(
            message.contains("resolve_initial_document:"),
            "overrun must list completed phases: {message}"
        );
        assert!(
            !message.contains("usually a wedged"),
            "the fixed guess must not survive a measured phase: {message}"
        );
        // GH #78: bare `agent-doc admin inspect` is rejected without a target.
        assert!(
            message.contains("`agent-doc admin inspect /nonexistent/agent-doc-budget-probe.md`"),
            "the remedy must name an accepted inspect invocation: {message}"
        );
        assert!(
            message.contains("stops when this hook process exits"),
            "the refusal must say what happens to the abandoned worker: {message}"
        );
    }

    /// `#preflightdeadline` (2): a run that crosses its admission deadline
    /// between phases stops at that boundary with the typed refusal naming the
    /// phase — before the backstop could abandon it — and the hook maps that
    /// refusal to the UNAVAILABLE output with a reason and a retryable remedy.
    #[test]
    fn crossing_the_deadline_at_a_phase_boundary_refuses_by_name_before_the_backstop() {
        use agent_doc_preflight_command_io::progress::{PreflightAdmissionRefused, RefusalPoint};
        // 2s budget => 1.5s deadline: the phase sleeps exactly to the deadline
        // (a 30s bound clamped to it), so the refusal lands ~0.5s before the
        // backstop would have fired.
        //
        // `#remainingwallclock`: "before the backstop" is proven by the typed
        // refusal, not by elapsed time: the backstop's overrun is an untyped
        // error, so the downcast below fails if it fired first.
        let err = run_within_budget(
            Path::new("/nonexistent/agent-doc-deadline-probe.md"),
            std::time::Duration::from_secs(2),
            || -> anyhow::Result<()> {
                agent_doc_preflight_command_io::progress::enter("commit_previous_cycle")?;
                std::thread::sleep(agent_doc_debounce::admission_deadline::clamp(
                    std::time::Duration::from_secs(30),
                ));
                agent_doc_preflight_command_io::progress::enter("settle_debounce")?;
                panic!("the phase after the deadline must never start");
            },
        )
        .expect_err("a run past its deadline cannot admit");

        let refusal = err
            .downcast_ref::<PreflightAdmissionRefused>()
            .unwrap_or_else(|| panic!("the refusal must stay typed: {err:#}"));
        assert_eq!(refusal.point, RefusalPoint::BeforePhase("settle_debounce"));

        let payload =
            admission_failure_payload_for_error("/nonexistent/agent-doc-deadline-probe.md", &err);
        assert!(payload.starts_with(ADMISSION_FAILURE_MARKER), "{payload}");
        assert!(
            payload.contains(
                "reason: preflight admission deadline reached at the boundary before phase \
                 `settle_debounce`"
            ),
            "{payload}"
        );
        assert!(
            payload.contains("the last phase, `commit_previous_cycle`"),
            "{payload}"
        );
        assert!(
            payload.contains("remedy: retryable") && payload.contains("phase `settle_debounce`"),
            "{payload}"
        );
        assert!(
            payload.contains("Do NOT shell `agent-doc preflight`"),
            "{payload}"
        );
        // GH #127: the budget override is capped by the hook's own timeout;
        // the remedy must say to raise both.
        assert!(
            payload.contains(HOOK_ADMISSION_BUDGET_ENV)
                && payload.contains("`timeout`")
                && payload.contains("raise both"),
            "{payload}"
        );
        assert!(
            !payload.contains("was abandoned"),
            "a boundary refusal is not the backstop overrun: {payload}"
        );
        assert!(!payload.contains(CONTRACT_MARKER), "{payload}");
    }

    /// GH #129: the deadline refusal sends the agent to `session-check`, so
    /// every repair `session-check` prescribes for a dropped queue head must be
    /// one the refusal permits. Before the fix the refusal forbade writing the
    /// document and the hint prescribed `agent-doc write --commit`, so an agent
    /// obeying both could only stop and the dropped head survived every
    /// refused turn.
    #[test]
    fn deadline_refusal_permits_every_repair_session_check_names_for_a_dropped_head() {
        let payload = admission_deadline_refusal_payload(
            "tasks/doc.md",
            "preflight admission deadline reached",
            "prompt_classification",
        );
        let remedy = payload
            .lines()
            .find(|line| line.starts_with("remedy:"))
            .unwrap_or_else(|| panic!("remedy line: {payload}"));
        for command in
            agent_doc_workflow::session_check::queue_head_removal_repair_commands("<FILE>", "<id>")
        {
            assert!(
                remedy.contains(&command),
                "the refusal must permit `{command}`: {remedy}"
            );
        }
        // The prohibition is narrowed to a response, never dropped.
        assert!(
            remedy.contains("do not start a response this turn"),
            "{remedy}"
        );
        assert!(
            remedy.contains("no `agent-doc write`/`commit`/`finalize`"),
            "{remedy}"
        );
        assert!(remedy.contains("no hand edit of the document"), "{remedy}");
        assert!(
            remedy.contains("Do NOT shell `agent-doc preflight`"),
            "{remedy}"
        );

        // And the hint session-check prints in that state names nothing the
        // refusal forbids.
        let hint = match agent_doc_workflow::session_check::queue_head_removal_guard_result(
            "tasks/doc.md",
            &["confirmwhethersoftwrap".to_string()],
            agent_doc_frontmatter::frontmatter::PendingCaptureGuardMode::Strict,
        ) {
            agent_doc_workflow::session_check::GuardResult::Error(message) => message,
            other => panic!("strict guard must interrupt: {other:?}"),
        };
        for forbidden in [
            "agent-doc write --commit tasks/doc.md",
            "agent-doc commit tasks/doc.md",
            "agent-doc finalize tasks/doc.md",
            "to the response",
            "agent-doc preflight",
        ] {
            assert!(
                !hint.contains(forbidden),
                "session-check hint names `{forbidden}`, which the refusal forbids: {hint}"
            );
        }
        assert!(
            hint.contains("agent-doc backlog tasks/doc.md requeue confirmwhethersoftwrap"),
            "{hint}"
        );
    }

    /// `#preflightdeadline` (1): a bounded wait inside a phase is clamped to
    /// the time remaining, so a 30s local bound ends at the deadline, and the
    /// error it ends with becomes the refusal naming the running phase.
    #[test]
    fn a_bounded_wait_is_clamped_to_the_deadline_and_refuses_in_its_phase() {
        use agent_doc_preflight_command_io::progress::{PreflightAdmissionRefused, RefusalPoint};
        // `#remainingwallclock`: "ends at the deadline, before the 800ms
        // backstop" is proven by the typed refusal (the backstop's overrun is
        // untyped) and by the clamped bound, not by elapsed time.
        let err = run_within_budget(
            Path::new("/nonexistent/agent-doc-deadline-probe.md"),
            std::time::Duration::from_millis(800),
            || {
                agent_doc_preflight_command_io::progress::enter("pre_mutation_debounce")?;
                let bound = agent_doc_debounce::admission_deadline::clamp(
                    std::time::Duration::from_secs(30),
                );
                assert!(bound <= std::time::Duration::from_millis(600), "{bound:?}");
                std::thread::sleep(bound);
                Err::<(), _>(anyhow::anyhow!(
                    "preflight deferred: Lazily current authority remained delivery_pending"
                ))
            },
        )
        .expect_err("a wait that hit the deadline cannot admit");
        let refusal = err
            .downcast_ref::<PreflightAdmissionRefused>()
            .unwrap_or_else(|| panic!("the refusal must stay typed: {err:#}"));
        assert_eq!(
            refusal.point,
            RefusalPoint::DuringPhase("pre_mutation_debounce")
        );
        let message = format!("{err:#}");
        assert!(
            message.contains("delivery_pending"),
            "the cause is kept: {message}"
        );
    }

    /// A preflight that never reached its first step says so instead of naming
    /// a phase it was not in.
    #[test]
    fn overrun_before_any_phase_says_no_phase_was_reached() {
        let snapshot =
            agent_doc_preflight_command_io::progress::PreflightProgress::new().snapshot();
        let clause = overrun_phase_clause(&snapshot);
        assert!(clause.contains("never reached its first step"), "{clause}");
    }

    /// The complementary branch: a worker that finishes inside its budget must
    /// admit, so the guard cannot refuse an ordinary fast preflight.
    #[test]
    fn work_that_finishes_inside_the_budget_admits() {
        run_within_budget(
            Path::new("/nonexistent/agent-doc-budget-probe.md"),
            std::time::Duration::from_secs(30),
            || Ok(()),
        )
        .expect("work completing inside its budget must admit");
    }

    /// A failing preflight must surface its own reason, not be relabelled as a
    /// budget overrun.
    #[test]
    fn work_that_fails_inside_the_budget_keeps_its_own_reason() {
        let err = run_within_budget(
            Path::new("/nonexistent/agent-doc-budget-probe.md"),
            std::time::Duration::from_secs(30),
            || Err::<(), _>(anyhow::anyhow!("preflight refused for its own reason")),
        )
        .expect_err("a failing worker must fail the admission");

        let message = format!("{err:#}");
        assert!(
            message.contains("preflight refused for its own reason"),
            "{message}"
        );
        assert!(
            !message.contains("admission budget"),
            "a real refusal must not be relabelled as an overrun: {message}"
        );
    }

    #[test]
    fn admission_budget_honours_the_operator_override() {
        // The parse half is exercised through the pure resolver: setting a
        // process-wide env var would race the rest of the suite, and reading
        // the real one made this test fail whenever the operator (or agent-doc's
        // own supervisor) had the override exported.
        for unusable in [None, Some(""), Some("  "), Some("not-a-number"), Some("0")] {
            assert_eq!(
                resolve_hook_admission_budget(unusable),
                std::time::Duration::from_secs(HOOK_ADMISSION_BUDGET_SECS),
                "the default budget applies when the override is unset, unparsable, or zero: {unusable:?}"
            );
        }
        assert_eq!(
            resolve_hook_admission_budget(Some(" 300 ")),
            std::time::Duration::from_secs(300),
            "a usable override replaces the default budget"
        );
    }

    /// The failure marker must stay distinguishable from the success seal: the
    /// skill greps for the seal, so an overrun that embedded it would read as an
    /// admitted cycle.
    #[test]
    fn admission_failure_payload_points_at_pending_steering() {
        let reason = "preflight refused admission: retained queue reconciliation is pending; \
                      recovery=retry_crdt_merge";
        let payload = admission_failure_payload("tasks/doc.md", reason);
        assert!(payload.starts_with(ADMISSION_FAILURE_MARKER), "{payload}");
        assert!(
            payload.contains("pending: operator steering may be waiting"),
            "{payload}"
        );
        assert!(
            payload.contains("agent-doc session-check tasks/doc.md"),
            "{payload}"
        );
        assert!(
            payload.contains("may not have been received yet"),
            "{payload}"
        );
        assert!(
            payload.contains("Do NOT shell `agent-doc preflight`"),
            "{payload}"
        );

        let other = admission_failure_payload("tasks/doc.md", "no project root found");
        assert!(
            other.contains("agent-doc session-check tasks/doc.md"),
            "{other}"
        );
        assert!(!other.contains("may not have been received yet"), "{other}");
    }

    #[test]
    fn admission_failure_marker_is_not_the_contract_marker() {
        assert_ne!(ADMISSION_FAILURE_MARKER, CONTRACT_MARKER);
        assert!(!ADMISSION_FAILURE_MARKER.contains(CONTRACT_MARKER));
    }

    #[test]
    fn codex_in_pane_directive_forbids_already_active_deflection() {
        assert!(CODEX_IN_PANE_ADMISSION_DIRECTIVE.contains("execute its unresolved work now"));
        assert!(CODEX_IN_PANE_ADMISSION_DIRECTIVE.contains("already active"));
        assert!(CODEX_IN_PANE_ADMISSION_DIRECTIVE.contains("do not"));
    }

    /// `#admissiontransportretry` — the message a recycled/replaced controller
    /// leaves behind. Observed 2026-09-27 ending an `agent-doc
    /// tasks/software/lazily.md` turn as if the controller had refused it.
    #[test]
    fn a_controller_transport_drop_earns_a_second_admission_attempt() {
        let err = anyhow::anyhow!("project controller closed connection without a response");
        assert_eq!(
            classify_admission_failure(&err, HOOK_ADMISSION_BUDGET_SECS_DURATION),
            AdmissionRetry::Retry
        );
    }

    /// A refusal the controller AUTHORED is a verdict, not a transport fact, and
    /// re-asking it would be the retry loop this hook must never become.
    #[test]
    fn a_controller_authored_refusal_is_never_retried() {
        for message in [
            "controller not authoritative",
            "admission_divergence: refusing to choose a winner",
            "`plan.md` did not resolve to a file",
        ] {
            let err = anyhow::anyhow!(message);
            assert_eq!(
                classify_admission_failure(&err, HOOK_ADMISSION_BUDGET_SECS_DURATION),
                AdmissionRetry::ControllerRefusal,
                "{message}"
            );
        }
    }

    /// With the budget nearly spent, a second attempt cannot finish — and an
    /// unnamed overrun is worse than a named refusal (`#hookcontractlost`).
    #[test]
    fn a_transport_drop_with_no_budget_left_keeps_the_named_refusal() {
        let err = anyhow::anyhow!("project controller closed connection without a response");
        assert_eq!(
            classify_admission_failure(&err, std::time::Duration::from_secs(1)),
            AdmissionRetry::InsufficientBudget
        );
        // The boundary itself: exactly the minimum retries, one below does not.
        assert_eq!(
            classify_admission_failure(&err, ADMISSION_RETRY_MIN_REMAINING),
            AdmissionRetry::Retry
        );
        assert_eq!(
            classify_admission_failure(
                &err,
                ADMISSION_RETRY_MIN_REMAINING - std::time::Duration::from_millis(1)
            ),
            AdmissionRetry::InsufficientBudget
        );
    }

    const HOOK_ADMISSION_BUDGET_SECS_DURATION: std::time::Duration =
        std::time::Duration::from_secs(HOOK_ADMISSION_BUDGET_SECS);

    /// Test fixture: a project whose registry binds
    /// `(pane, file)` pairs, with every named file present on disk.
    fn pane_claim_project(claims: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let mut registry = tmux_router::Registry::new();
        for (index, (pane, file)) in claims.iter().enumerate() {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "# Session\n").unwrap();
            let session = format!("session-{index}");
            agent_doc_session_registry::insert_registry_entry(
                root,
                &mut registry,
                agent_doc_session_registry::RegistryEntryFields {
                    session_id: &session,
                    pane_id: pane,
                    file,
                    pid: 1,
                    cwd: &root.display().to_string(),
                    started: "2026-10-26T00:00:00Z",
                    window: "@1",
                    supervisor_instance_id: "",
                },
            );
        }
        agent_doc_session_registry_io::save_in(root, &registry).unwrap();
        dir
    }

    fn prompt_input(cwd: &Path, prompt: &str) -> agent_doc_codex_hook_io::UserPromptSubmitInput {
        agent_doc_codex_hook_io::UserPromptSubmitInput {
            session_id: "pane-doc-session".to_string(),
            turn_id: String::new(),
            cwd: cwd.display().to_string(),
            prompt: prompt.to_string(),
        }
    }

    /// The bare entrypoint in either spelling becomes the ordinary `<FILE>`
    /// trigger for the pane's claimed document, so admission, session binding
    /// and the sealed contract all name that file.
    #[test]
    fn a_bare_trigger_in_a_claimed_pane_admits_the_claimed_document() {
        let dir = pane_claim_project(&[("%7", "tasks/plan.md"), ("%8", "tasks/other.md")]);
        for (prompt, expected) in [
            ("/agent-doc", "/agent-doc tasks/plan.md"),
            ("agent-doc", "agent-doc tasks/plan.md"),
            ("agent-doc\ndo #fix", "agent-doc tasks/plan.md\ndo #fix"),
        ] {
            let input = prompt_input(dir.path(), prompt);
            let PaneTriggerExpansion::Resolved { input, notice } =
                expand_pane_document_trigger(&input, Some("%7"))
            else {
                panic!("a claimed pane must resolve {prompt:?}");
            };
            assert_eq!(input.prompt, expected);
            assert!(notice.contains("`tasks/plan.md`"), "{notice}");
            assert!(notice.contains("pane %7"), "{notice}");
            let invocation = invoked_agent_doc(&input.prompt).expect("a FILE trigger");
            assert_eq!(
                resolve_document(dir.path(), &invocation.document),
                Some(dir.path().join("tasks/plan.md")),
                "admission must open the cycle on the claimed document"
            );
            assert_eq!(
                agent_doc_codex_hook_io::resolve_agent_doc_path(&input.prompt, dir.path()),
                Some(dir.path().join("tasks/plan.md")),
                "session tracking must bind the same document the contract names"
            );

            let context = admitted_context(Some(&notice), None, "{\"ok\":true}\n", None);
            assert!(context.starts_with(&notice), "{context}");
            assert!(
                context.ends_with(CONTRACT_MARKER),
                "the contract marker must stay the seal: {context}"
            );
        }
    }

    #[test]
    fn a_bare_trigger_without_a_single_claim_refuses_by_name() {
        let dir = pane_claim_project(&[("%5", "tasks/a.md"), ("%5", "tasks/b.md")]);
        let input = prompt_input(dir.path(), "/agent-doc");

        for (pane, needle) in [
            (None, "$TMUX_PANE"),
            (Some("%3"), "claims no document"),
            (Some("%5"), "refusing to guess"),
        ] {
            let PaneTriggerExpansion::Refused { reason } =
                expand_pane_document_trigger(&input, pane)
            else {
                panic!("{pane:?} must refuse");
            };
            assert!(reason.contains(needle), "{pane:?}: {reason}");
            let payload = pane_document_refusal_payload(&reason);
            assert!(payload.starts_with(ADMISSION_FAILURE_MARKER), "{payload}");
            assert!(!payload.contains(CONTRACT_MARKER), "{payload}");
            assert!(payload.contains("Do NOT guess"), "{payload}");
        }
    }

    #[test]
    fn an_unresolved_multi_line_paste_and_a_file_trigger_are_left_alone() {
        let dir = pane_claim_project(&[("%7", "tasks/plan.md")]);
        let paste = prompt_input(dir.path(), "agent-doc\nsome pasted log");
        assert!(matches!(
            expand_pane_document_trigger(&paste, None),
            PaneTriggerExpansion::Unchanged
        ));
        let explicit = prompt_input(dir.path(), "/agent-doc tasks/plan.md");
        assert!(matches!(
            expand_pane_document_trigger(&explicit, Some("%9")),
            PaneTriggerExpansion::Unchanged
        ));
    }
}
