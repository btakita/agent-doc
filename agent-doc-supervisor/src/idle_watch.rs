//! Pure supervisor idle-watch policy and messages.
//!
//! This module does not poll panes, run tmux, mutate files, or write ops logs.
//! Orchestration projects runtime facts into these helpers and performs the
//! effects itself.

use std::path::Path;
use std::time::Duration;

use agent_doc_state_scope::LocalProcessScope;
use lazily::{Computed, Source};

/// Scalar gate for a supervisor-owned captured-finalize resume. The effectful
/// idle watch supplies these facts. Recovery must remain live even while the
/// harness turn is blocked by its Stop hook, so the harness actor is diagnostic
/// only. A pending Lazily current transition, IPC, controller pressure,
/// maintenance, and another resume worker are the admission gates.
///
/// This gate admits an attempt; it does NOT grant the closeout lease
/// (`#closeoutleaseresume`). A durable capture does not own the lease — a live
/// `respond` closeout of the same cycle may hold it. The worker acquires the
/// lease through the controller actor's closeout-owner CAS before any document,
/// queue, snapshot or commit mutation, on every closeout path including the
/// legacy repair fallback. A pre-read of the owner here would be a stale copy of
/// that CAS, so the gate does not try. A refused claim comes back as a
/// `RetryAt` lease deadline (`retry_cooldown_elapsed` stays false until then),
/// and the foreground owner's release publishes a captured-finalize wake that
/// preempts the deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapturedFinalizeResumeFacts {
    pub captured_operation_present: bool,
    pub actor_ready: bool,
    pub current_transition_pending: bool,
    pub ipc_inflight: u64,
    pub worker_in_flight: bool,
    pub retry_cooldown_elapsed: bool,
    pub controller_pressure_cooldown: bool,
    /// A stale supervisor wants to recycle, but an open captured closeout is
    /// the boundary that makes that recycle safe. This is diagnostic input,
    /// never a reason to suppress the closeout that retires the stale process.
    pub stale_recycle_pending: bool,
    /// Maintenance that is mutually exclusive with a closeout effect (context
    /// reset/clear settlement or an already-admitted process re-exec).
    pub exclusive_supervisor_maintenance: bool,
}

pub fn captured_finalize_resume_should_start(facts: CapturedFinalizeResumeFacts) -> bool {
    facts.captured_operation_present
        && !facts.current_transition_pending
        && facts.ipc_inflight == 0
        && !facts.worker_in_flight
        && facts.retry_cooldown_elapsed
        && !facts.controller_pressure_cooldown
        && !facts.exclusive_supervisor_maintenance
}

/// Longest reason prefix a `needs_operator` diagnostic may carry.
///
/// The classifier reads an `anyhow` chain formatted with `{err:#}`, whose head is
/// code-authored context. The tail can quote document text, so the diagnostic
/// keeps the head and drops the rest — the full chain stays identified by its
/// `reason_sha256`.
const CAPTURED_FINALIZE_REASON_HEAD_CHARS: usize = 220;

/// A bounded, single-line, secret-redacted prefix of a resume failure reason.
///
/// Until 0.35.163 the `needs_operator` diagnostic logged only `reason_bytes` and
/// `reason_sha256` (`#needsoperatorstateedge`). That is enough to tell two
/// failures apart and nothing else: when the 2026-08-08 `haiven-dev.md` deadlock
/// was investigated, the reason that latched the closeout 27 times was
/// unrecoverable from any log, `state.db` row, or playback record. A hash is an
/// identity, not a diagnosis.
///
/// The prefix is the classifier's own input, so a reason that keeps landing in
/// [`crate::idle_watch`]'s default arm can be read directly and given a real
/// classification instead of the operator-required fallback.
pub fn captured_finalize_resume_reason_head(reason: &str) -> String {
    let redacted = agent_doc_secret_redact::redact(reason);
    let flattened = redacted
        .chars()
        .map(|ch| {
            if ch.is_control() || ch == '"' {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>();
    let mut head = flattened.split_whitespace().collect::<Vec<_>>().join(" ");
    if head.chars().count() > CAPTURED_FINALIZE_REASON_HEAD_CHARS {
        head = head
            .chars()
            .take(CAPTURED_FINALIZE_REASON_HEAD_CHARS)
            .collect::<String>()
            + "…";
    }
    head
}

/// The operator-facing message for a latched captured-finalize resume.
///
/// `write_ownership`'s rule applies here too: a site that stands down must name
/// the recovery rather than only announce that it stood down. The previous text
/// ("needs operator resolution; response retained without mutation") told the
/// operator a decision had been made and gave them no command to run, while
/// `session-check` was concurrently telling the agent that the controller owned
/// the next closeout. Neither side named an action, so neither side took one.
pub fn captured_finalize_resume_operator_message(file: &Path, reason_head: &str) -> String {
    format!(
        "[agent-doc] captured finalize for {} needs operator resolution; response retained without mutation. \
         Reason: {reason_head}. A later controller document-state edge retries this automatically; \
         if none arrives, recover from the pane that OWNS this session with `agent-doc write --commit {}` \
         (or `agent-doc commit {}` when the response body is already written). Do NOT use `--force-disk` \
         while an editor holds authority.",
        file.display(),
        file.display(),
        file.display(),
    )
}

/// Reactive trigger for one captured-finalize attempt.
///
/// State convergence is an input edge, not an error to retry. After an attempt
/// consumes the current edge, the graph remains quiet until either the
/// controller publishes a newer document-state edge or a genuinely failed
/// effect's backoff expires.
///
/// The operator-required verdict is not held here. Its only latch is the
/// idle watch's Lazily-owned retained intent (`CapturedFinalizeResumeSchedule`
/// in `agent-doc-start-runtime-io`), which withholds the effect-retry edge
/// while the verdict stands; a second copy of it in this graph was duplicate
/// state (`#implementlazilyowned` plan step 10).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct CapturedFinalizeResumeTriggerProjection {
    operation_key: Option<String>,
    state_epoch: u64,
    consumed_state_epoch: u64,
    effect_retry_epoch: u64,
    consumed_effect_retry_epoch: u64,
}

impl CapturedFinalizeResumeTriggerProjection {
    fn ready(&self) -> bool {
        self.operation_key.is_some()
            && (self.state_epoch > self.consumed_state_epoch
                || self.effect_retry_epoch > self.consumed_effect_retry_epoch)
    }
}

/// Process-scoped Lazily graph separating document-state wakeups from effect
/// retries for captured finalize.
pub struct CapturedFinalizeResumeTriggers {
    scope: LocalProcessScope,
    projection: Source<CapturedFinalizeResumeTriggerProjection>,
    ready: Computed<bool>,
}

impl Default for CapturedFinalizeResumeTriggers {
    fn default() -> Self {
        Self::new()
    }
}

impl CapturedFinalizeResumeTriggers {
    pub fn new() -> Self {
        let scope = LocalProcessScope::new();
        let projection = scope
            .ctx()
            .source(CapturedFinalizeResumeTriggerProjection::default());
        let projection_for_ready = projection;
        let ready = scope
            .ctx()
            .computed(move |ctx| ctx.get(&projection_for_ready).ready());
        Self {
            scope,
            projection,
            ready,
        }
    }

    /// Observe the durable identity currently eligible for recovery. A newly
    /// observed operation carries its own initial state edge.
    pub fn observe_operation(&self, operation_key: Option<String>) {
        let mut projection = self.scope.ctx().get(&self.projection);
        if projection.operation_key == operation_key {
            return;
        }
        projection.operation_key = operation_key;
        projection.state_epoch = projection.state_epoch.saturating_add(1);
        projection.consumed_state_epoch = projection.state_epoch.saturating_sub(1);
        projection.consumed_effect_retry_epoch = projection.effect_retry_epoch;
        self.scope.ctx().set(&self.projection, projection);
    }

    /// Publish a controller-owned document-state edge.
    ///
    /// A state edge re-arms the attempt, and the idle watch feeds the same edge
    /// to its retained intent, which **retires** a prior `needs_operator`
    /// verdict there (`#needsoperatorstateedge`). That verdict means "this effect failed on the
    /// document state as it was", not "this capture is unrecoverable forever":
    /// the classifier's default arm produces it for any error string it does not
    /// recognize, so an unfamiliar transient failure latched exactly like a real
    /// operator conflict. Because `needs_operator` also suppressed the state
    /// edge, no later controller transition could ever re-arm the attempt, and
    /// the only thing that clears the flag otherwise is a *different* operation
    /// key — which a retained capture never gets.
    ///
    /// Observed 2026-08-08 on `src/haiven-dev/tasks/haiven-dev.md`: the resume
    /// latched at 03:51:25, the controller published `ResumeSettledDelivery` with
    /// `proof=exact_target` at 03:55:48 (`delivery_converged=true`,
    /// `editor_converged=true`, `inflight=0`, `actor_idle=true`), and the
    /// supervisor ignored it. The cycle stayed open with `unmet=committed`
    /// forever while `session-check` told the agent the controller owned the next
    /// closeout — a deadlock by mutual deferral.
    ///
    /// This does not reintroduce blind retries: the retained intent never
    /// publishes `observe_effect_retry_due` while its `needs_operator` verdict
    /// stands, so only a real controller-published document transition can
    /// re-arm the attempt, and obeying that edge feeds the same observation
    /// stream that clears it (`#idlerevisionreactive`).
    pub fn observe_state_edge(&self) {
        let mut projection = self.scope.ctx().get(&self.projection);
        projection.state_epoch = projection.state_epoch.saturating_add(1);
        self.scope.ctx().set(&self.projection, projection);
    }

    /// Publish expiry of a backoff for a failed effect. This is intentionally a
    /// different Source edge from document convergence. The due time itself is
    /// Lazily's: the idle watch publishes this edge once when its retained
    /// captured-finalize intent becomes claimable (`#implementlazilyowned`).
    pub fn observe_effect_retry_due(&self) {
        let mut projection = self.scope.ctx().get(&self.projection);
        projection.effect_retry_epoch = projection.effect_retry_epoch.saturating_add(1);
        self.scope.ctx().set(&self.projection, projection);
    }

    pub fn consume_attempt(&self) {
        let mut projection = self.scope.ctx().get(&self.projection);
        projection.consumed_state_epoch = projection.state_epoch;
        projection.consumed_effect_retry_epoch = projection.effect_retry_epoch;
        self.scope.ctx().set(&self.projection, projection);
    }

    /// Whether an operator-required verdict of the last attempt latches: the
    /// attempt failed on evidence a blind retry cannot change. The caller
    /// records the decision on its retained intent, which then suppresses the
    /// effect-retry edge only; see [`Self::observe_state_edge`] for why a
    /// document transition retires it.
    ///
    /// `#retainconv`: the verdict describes the document state the attempt ran
    /// *against*. When the controller publishes a newer state edge while that
    /// attempt is still in flight, `state_epoch` has already moved past the
    /// epoch the attempt consumed — and latching here would mask an edge that
    /// arrived before the latch existed, because `observe_state_edge` cannot
    /// retire a verdict recorded after it ran. That is a lost wakeup, not an
    /// operator conflict: `#needsoperatorstateedge` retires the latch on the
    /// *next* edge, and here there is no next edge to wait for. Observed
    /// 2026-08-23 on `agent-doc-bugs.md` (cycle-1787510294962): delivery
    /// converged at 18:49:16 with `ResumeSettledDelivery proof=exact_target`,
    /// the resume latched at 18:49:17, nothing moved again, and the cycle stayed
    /// open until an operator ran `agent-doc commit`. Decline the latch so
    /// `ready()` fires on the edge that is already pending.
    pub fn operator_verdict_latches(&self) -> bool {
        let projection = self.scope.ctx().get(&self.projection);
        projection.state_epoch <= projection.consumed_state_epoch
    }

    pub fn ready(&self) -> bool {
        self.scope.ctx().get(&self.ready)
    }
}

/// Lazily-owned state for one queue-continuation edge.
///
/// A queue head is state, not a command to recursively invoke `agent-doc`.
/// The supervisor observes the head identity, derives whether an effect is due,
/// and consumes that edge only after the harness proves dispatch admission.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct QueueContinuationProjection {
    head_key: Option<String>,
    last_handoff_epoch: Option<u64>,
    state_epoch: u64,
    consumed_state_epoch: u64,
    effect_retry_epoch: u64,
    consumed_effect_retry_epoch: u64,
    dispatch_effect_in_flight: bool,
}

impl QueueContinuationProjection {
    fn ready(&self) -> bool {
        self.head_key.is_some()
            && !self.dispatch_effect_in_flight
            && (self.state_epoch > self.consumed_state_epoch
                || self.effect_retry_epoch > self.consumed_effect_retry_epoch)
    }
}

/// Process-scoped Lazily graph for an owned pane's queue continuation.
///
/// Document/head observations and failed-effect retries are intentionally
/// separate source edges. Merely writing text into a pane does not consume the
/// document edge; a proven dispatch start does.
pub struct QueueContinuationTriggers {
    scope: LocalProcessScope,
    projection: Source<QueueContinuationProjection>,
    ready: Computed<bool>,
}

impl Default for QueueContinuationTriggers {
    fn default() -> Self {
        Self::new()
    }
}

impl QueueContinuationTriggers {
    pub fn new() -> Self {
        let scope = LocalProcessScope::new();
        let projection = scope.ctx().source(QueueContinuationProjection::default());
        let projection_for_ready = projection;
        let ready = scope
            .ctx()
            .computed(move |ctx| ctx.get(&projection_for_ready).ready());
        Self {
            scope,
            projection,
            ready,
        }
    }

    /// Observe the current queue-head identity. Clearing and later re-adding the
    /// same text creates a new state edge because the intervening `None` is
    /// itself observed.
    pub fn observe_head(&self, head_key: Option<String>) {
        let mut projection = self.scope.ctx().get(&self.projection);
        if projection.head_key == head_key {
            return;
        }
        projection.head_key = head_key;
        projection.state_epoch = projection.state_epoch.saturating_add(1);
        projection.dispatch_effect_in_flight = false;
        if projection.head_key.is_none() {
            projection.consumed_state_epoch = projection.state_epoch;
            projection.consumed_effect_retry_epoch = projection.effect_retry_epoch;
        }
        self.scope.ctx().set(&self.projection, projection);
    }

    /// A controller-accepted handoff is a new state edge even when the
    /// routing head is unchanged. Replaying the same receipt never rearms it.
    pub fn observe_stop_handoff(&self, head_key: &str, epoch: u64) -> bool {
        let mut projection = self.scope.ctx().get(&self.projection);
        if projection.head_key.as_deref() != Some(head_key)
            || projection
                .last_handoff_epoch
                .is_some_and(|seen| seen >= epoch)
        {
            return false;
        }
        projection.last_handoff_epoch = Some(epoch);
        projection.state_epoch = projection.state_epoch.saturating_add(1);
        self.scope.ctx().set(&self.projection, projection);
        true
    }

    /// A committed deferral requests another dispatch of the same head.
    /// The caller fences this edge by the exact committed cycle.
    pub fn observe_committed_deferral(&self) {
        let mut projection = self.scope.ctx().get(&self.projection);
        if projection.head_key.is_some() {
            projection.state_epoch = projection.state_epoch.saturating_add(1);
            self.scope.ctx().set(&self.projection, projection);
        }
    }

    /// Mark the tmux/PTY delivery effect as started without claiming that the
    /// harness accepted it.
    pub fn begin_dispatch_effect(&self) {
        let mut projection = self.scope.ctx().get(&self.projection);
        projection.dispatch_effect_in_flight = true;
        self.scope.ctx().set(&self.projection, projection);
    }

    /// Consume the current state edge only after dispatch-start proof.
    pub fn observe_dispatch_started(&self) {
        let mut projection = self.scope.ctx().get(&self.projection);
        projection.dispatch_effect_in_flight = false;
        projection.consumed_state_epoch = projection.state_epoch;
        projection.consumed_effect_retry_epoch = projection.effect_retry_epoch;
        self.scope.ctx().set(&self.projection, projection);
    }

    /// A failed boundary effect rearms independently of document state.
    pub fn observe_effect_failed(&self) {
        let mut projection = self.scope.ctx().get(&self.projection);
        projection.dispatch_effect_in_flight = false;
        projection.effect_retry_epoch = projection.effect_retry_epoch.saturating_add(1);
        self.scope.ctx().set(&self.projection, projection);
    }

    /// (`#strandeddraftresubmit`) The effect finished but nothing could observe
    /// whether it started a turn.
    ///
    /// Distinct from [`Self::observe_effect_failed`] on purpose: bumping the
    /// retry epoch is a claim that a blind retry is warranted, and a retry here
    /// means writing a SECOND trigger into a composer that may already hold the
    /// first one. Releasing the in-flight flag without that bump keeps the
    /// un-consumed document edge live, so the next tick re-observes the pane and
    /// reaches the pending-payload resubmit instead of re-injecting
    /// (`#idlerevisionreactive`).
    pub fn observe_effect_unobservable(&self) {
        let mut projection = self.scope.ctx().get(&self.projection);
        projection.dispatch_effect_in_flight = false;
        self.scope.ctx().set(&self.projection, projection);
    }

    pub fn ready(&self) -> bool {
        self.scope.ctx().get(&self.ready)
    }
}

/// Whether an idle-queue dispatch proved that it started a turn.
///
/// `Unobservable` is deliberately distinct from `Unproven`: "the controller
/// projected no admission and the pane told us nothing" and "the trigger is
/// visibly still sitting in the composer" are different facts, and only the
/// second one is evidence that nothing was submitted (`#idlerevisionreactive`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueDispatchStartObservation {
    Proven,
    Unproven,
    Unobservable,
}

impl QueueDispatchStartObservation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proven => "proven",
            Self::Unproven => "unproven",
            Self::Unobservable => "unobservable",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueDispatchStartFacts {
    /// Whether this payload needs dispatch-start proof at all. A slash command
    /// or a non-pane delivery has no admission projection to advance.
    pub proof_required: bool,
    /// Whether the controller's turn-admission projection advanced past the
    /// pre-dispatch baseline.
    pub admission_advanced: bool,
    /// Whether the pane could be captured after the send.
    pub pane_observed: bool,
    /// Whether the harness shows a busy cue. Accept-only evidence: a pane that
    /// is working right after a send from a proven-idle prompt is running our
    /// turn, which is why the auto-trigger path already races this against the
    /// admission RPC (`#autotriggeradmissionstall`).
    pub pane_busy: bool,
    /// Whether the payload is still visible unsubmitted in the current input.
    /// This is the ONLY positive evidence that the dispatch did not start.
    pub payload_still_pending: bool,
}

/// (`#strandeddraftresubmit`) Classify an idle-queue dispatch from the admission
/// projection plus one post-send pane observation.
///
/// The live failure this replaces: a null `turn_admission_projection`
/// (`controller_response_missing_data command=turn_admission_projection raw data
/// null ok true`) was read as `dispatch_start_unproven`, which bumped the
/// effect-retry epoch and rearmed the drain. A legitimately no-op turn never
/// projects an admission at all, so that inverted "could not observe" into "was
/// not submitted" and turned it into a fresh injection on top of whatever was
/// already in the composer.
pub const fn classify_queue_dispatch_start_observation(
    facts: QueueDispatchStartFacts,
) -> QueueDispatchStartObservation {
    if !facts.proof_required
        || facts.admission_advanced
        // Accept-only pane proof.
        || (facts.pane_observed && facts.pane_busy)
    {
        QueueDispatchStartObservation::Proven
    } else if facts.pane_observed && facts.payload_still_pending {
        QueueDispatchStartObservation::Unproven
    } else {
        QueueDispatchStartObservation::Unobservable
    }
}

/// Render the continuation delivered to an already-owned pane.
///
/// `#qcontprose`: this is the harness's own reopen trigger, not prose.
///
/// `#runpromptverbose`: it is the *harness-native* trigger, not a hardcoded bare
/// one. `specs/07-session-tmux-commands.md` has always specified the split —
/// "Claude/OpenCode drains inject the normal slash-command harness reopen, and
/// Codex drains inject the bare `agent-doc <FILE>` reopen" — and
/// `idle_queue_drain_payload_keeps_trigger_for_non_codex_harnesses` asserts
/// exactly that against `HarnessConfig::trigger_command`. This function ignored
/// the harness and hardcoded the bare form, so every Claude/OpenCode drain
/// silently violated both. `agent-doc <file>` does get admitted by the
/// `UserPromptSubmit` hook, which is why the divergence was invisible — but only
/// `/agent-doc <file>` also loads the skill deterministically, which matters in a
/// freshly-`/clear`ed pane where the agent has no prior workflow context. Codex
/// keeps the bare form because that is its harness-native entrypoint.
///
/// It used to render a five-line paragraph ("Agent Doc queue state advanced for
/// … do not invoke `agent-doc` recursively … Execute the current active queue
/// head: …"), on the theory that the bare trigger would recurse into the
/// session that already owns the document. It does not: in an owned pane the
/// harness is the process reading input, so `agent-doc <file>` is a *prompt*
/// that the harness `UserPromptSubmit` hook admits and answers with an
/// in-binary preflight — the same session continues. The route path has always
/// dispatched exactly this trigger into live owned panes after route admission,
/// and
/// `agent_doc_queue::idle_drain`'s own contract test already asserted the
/// payload is `agent-doc <file>`.
///
/// The paragraph was also redundant: naming the active head told the agent
/// nothing preflight does not already select and hand it as
/// `selected_queue_prompts`. Its only effects were a ~280-byte injection into
/// the operator's console and two dispatch paths that disagreed about what a
/// queue continuation looks like.
/// `#qcontabspath`: the path is absolutized because this string is now
/// **executed**, not merely read.
///
/// The paragraph this replaced embedded the same path descriptively, so a
/// relative one was harmless. As a trigger it is resolved against the **pane's**
/// working directory, which is not guaranteed to equal the supervisor's — the
/// pane's shell can be anywhere, including inside a submodule. Observed
/// immediately after `#qcontprose` shipped: the supervisor dispatched
/// `agent-doc tasks/agent-doc/agent-doc-bugs2.md`, the pane's cwd had moved to
/// `src/agent-doc`, the path did not resolve, and the harness admission hook
/// produced no cycle contract at all — a silently dead queue continuation.
///
/// `std::path::absolute` is lexical plus the supervisor's cwd, which is exactly
/// the directory the relative `file` was expressed against. Doing it here rather
/// than at the call site makes the guarantee unconditional: a caller cannot
/// forget it, and every dispatch path emits the same absolute form the route
/// path already sends.
pub fn owned_pane_queue_continuation_prompt(
    file: &Path,
    harness: &agent_doc_harness::HarnessConfig,
) -> String {
    let path = std::path::absolute(file).unwrap_or_else(|_| file.to_path_buf());
    harness.trigger_command(&path.to_string_lossy())
}

/// Exponential retry capped at one attempt per 30 seconds. Transient editor or
/// controller recovery can therefore complete unattended without recreating the
/// high-frequency finalize/backpressure loop it is intended to heal.
///
/// This is only the pace curve: `attempt` is the Lazily attempt number of the
/// retained intent, and Lazily owns its due time (`#implementlazilyowned`).
pub fn captured_finalize_resume_retry_delay(attempt: u32) -> Duration {
    const BASE_SECS: u64 = 2;
    const MAX_SECS: u64 = 30;
    let shift = attempt.saturating_sub(1).min(4);
    Duration::from_secs((BASE_SECS << shift).min(MAX_SECS))
}

/// Convert an epoch lease expiry into the supervisor's monotonic retry edge.
/// A past deadline still waits one tick so a stale projection cannot hot-loop.
/// The idle watch retains a fresh Lazily epoch due after this delay.
pub fn captured_finalize_resume_retry_at_delay(now_secs: u64, retry_at_secs: u64) -> Duration {
    Duration::from_secs(retry_at_secs.saturating_sub(now_secs).max(1))
}

/// `#supinstallfeedback` phases of the supervisor dogfood auto-install, used to
/// build the user-visible owned-pane status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorAutoInstallPhase {
    Started,
    Succeeded,
    Failed,
}

/// Build the owned-pane status message for an auto-install phase. The `Started`
/// line explicitly tells the operator not to press Enter because the visible
/// keepalive prompt can make the rebuild look like it is waiting on a keypress.
pub fn supervisor_auto_install_pane_message(phase: SupervisorAutoInstallPhase) -> &'static str {
    match phase {
        SupervisorAutoInstallPhase::Started => {
            "agent-doc: rebuilding the freshly-committed binary (~1 min) — do NOT press Enter; the supervisor auto-restarts when the build finishes"
        }
        SupervisorAutoInstallPhase::Succeeded => {
            "agent-doc: rebuild complete — recycling onto the fresh binary"
        }
        SupervisorAutoInstallPhase::Failed => {
            "agent-doc: auto-install failed — run the dogfood refresh to rebuild; staying on the current binary"
        }
    }
}

/// `#qstallguard` Layer C: should the supervisor idle-watch skip dispatch on a
/// queue under an accepted `admin queue pause`?
///
/// A pause suppresses unattended reinjection floods, not all draining. Skip only
/// when an in-session `/loop` owns the drain or there is no drainable head. With
/// no loop owner and a drainable head, the supervisor may perform the bounded
/// failsafe drain.
pub fn paused_idle_watch_should_skip(
    paused: bool,
    has_drainable_head: bool,
    loop_owner_lease_fresh: bool,
) -> bool {
    if !paused {
        return false;
    }
    loop_owner_lease_fresh || !has_drainable_head
}

/// Select the submit-mode diagnostic for an idle-queue dispatch from scalar
/// supervisor facts.
pub fn idle_queue_submit_mode(has_inject_pane: bool, harness_binary: &str) -> &'static str {
    if has_inject_pane {
        agent_doc_tmux_commands::tmux_submit_mode_for_harness(harness_binary)
    } else {
        "pty_cr"
    }
}

pub fn idle_queue_context_reset_ops_log_message(
    file: &Path,
    harness_binary: &str,
    clear_cmd: &str,
    target: &str,
    active_head: &str,
    reason: &str,
) -> String {
    format!(
        "idle_queue_watch_context_reset file={} harness={} cmd={:?} target={} head_bytes={} head_sha256={} reason={:?}",
        file.display(),
        harness_binary,
        clear_cmd,
        target,
        active_head.len(),
        agent_doc_hash::content_hash(active_head),
        reason,
    )
}

/// Transition emitted by [`StaleRecycleDeferralTracking`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleRecycleDeferralTransition {
    EnteredAwaitTurnBoundary,
    Unchanged,
    Cleared,
}

/// Process-scoped history for a routine stale-binary recycle that cannot yet
/// cross a turn boundary.
///
/// Polling the same deferred fact is not a new diagnostic or maintenance edge.
/// The runtime adapter uses this state to emit one receipt on entry and to
/// reduce expensive reconciliation while the unchanged deferral remains true.
#[derive(Debug, Default)]
pub struct StaleRecycleDeferralTracking {
    awaiting_turn_boundary: bool,
}

impl StaleRecycleDeferralTracking {
    pub fn awaiting_turn_boundary(&self) -> bool {
        self.awaiting_turn_boundary
    }

    pub fn observe(&mut self, awaiting_turn_boundary: bool) -> StaleRecycleDeferralTransition {
        let transition = match (self.awaiting_turn_boundary, awaiting_turn_boundary) {
            (false, true) => StaleRecycleDeferralTransition::EnteredAwaitTurnBoundary,
            (true, false) => StaleRecycleDeferralTransition::Cleared,
            _ => StaleRecycleDeferralTransition::Unchanged,
        };
        self.awaiting_turn_boundary = awaiting_turn_boundary;
        transition
    }
}

/// Why the idle-queue watch is holding a queue head instead of dispatching it
/// (`#routemistookclaude`).
///
/// Every early exit of the drain that leaves a head undispatched names one of
/// these gates. The 2026-12-06 `sdk-dev.md` gap (19:35–19:58Z, pane `%2`) was
/// unexplainable because most of these exits were silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleDrainSkipGate {
    /// `SkipNotIdle`: the prompt is not visible (screen hidden, or a
    /// `NeedsLivePane*` read that refused or could not be taken).
    NotIdle,
    /// `SkipTurnActive`: a turn owns the pane.
    TurnActive,
    /// `SkipCurrentTransition`: the head's delivery transition is pending.
    CurrentTransition,
    /// `SkipRouteSubmitInFlight`: a route submit owns the pane input.
    RouteSubmitInFlight,
    /// `SkipClearCooldown`: a just-sent context clear is cooling down.
    ClearCooldown,
    /// `SkipAlreadyDispatched`: the head was dispatched and is not consumed yet.
    AlreadyDispatched,
    /// `SkipSelfDrivingLoopOwner`: an in-session `/loop` owns the drain.
    SelfDrivingLoopOwner,
    /// The decision said `Dispatch`, but this head's continuation edge was
    /// already consumed (no new document state and no failed-effect retry).
    ContinuationEdgeConsumed,
    /// The queue authority could not be read this tick.
    QueueAuthorityUnavailable,
    /// The supervisor's own queue projection repair owns the projection edge.
    QueueProjectionRepairInFlight,
    /// A queue context clear (`/clear`) is in flight and has not settled.
    ContextClearInFlight,
    /// An accepted `admin queue pause` with an in-session loop owner.
    QueueControlPaused,
    /// A foreign `queue` read-modify-write is in flight.
    QueueEditInFlight,
    /// A dispatched `/clear` has not settled yet.
    AwaitingClearSettle,
    /// The pre-dispatch pane read deferred (operator draft, unrendered frame,
    /// busy pane, uncapturable pane, or a spent injection budget).
    DispatchDeferred,
    /// The inject ran and failed or refused (for example `composer_unfocused`
    /// while Claude's agents panel holds the cursor).
    DispatchFailed,
}

impl IdleDrainSkipGate {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotIdle => "not_idle",
            Self::TurnActive => "turn_active",
            Self::CurrentTransition => "current_transition",
            Self::RouteSubmitInFlight => "route_submit_in_flight",
            Self::ClearCooldown => "clear_cooldown",
            Self::AlreadyDispatched => "already_dispatched",
            Self::SelfDrivingLoopOwner => "self_driving_loop_owner",
            Self::ContinuationEdgeConsumed => "continuation_edge_consumed",
            Self::QueueAuthorityUnavailable => "queue_authority_unavailable",
            Self::QueueProjectionRepairInFlight => "queue_projection_repair_in_flight",
            Self::ContextClearInFlight => "context_clear_in_flight",
            Self::QueueControlPaused => "queue_control_paused",
            Self::QueueEditInFlight => "queue_edit_in_flight",
            Self::AwaitingClearSettle => "awaiting_clear_settle",
            Self::DispatchDeferred => "dispatch_deferred",
            Self::DispatchFailed => "dispatch_failed",
        }
    }

    /// Whether the gate's answer comes from the pane, which can change with no
    /// document edge and no actor transition (`#routemistookclaude`).
    ///
    /// A ready actor puts the watch on its quiescent fast path, which re-runs
    /// the drain only on a document edge, a revision change, or a busy→ready
    /// edge. A head held by one of these gates must instead be re-probed every
    /// quiescent maintenance interval, or an operator who closes the agents
    /// panel, clears a draft, or ends a turn without an actor edge leaves the
    /// head queued until the document next changes.
    pub const fn awaits_pane(self) -> bool {
        matches!(
            self,
            Self::NotIdle | Self::TurnActive | Self::DispatchDeferred | Self::DispatchFailed
        )
    }
}

/// One idle-watch skip state: the gate, the head it holds, and a stable detail
/// (`#routemistookclaude`). Two observations with equal values are the same
/// state, so the detail must never carry per-tick text such as a timer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleDrainSkip {
    pub gate: IdleDrainSkipGate,
    pub head_sha256: Option<String>,
    pub detail: String,
}

impl IdleDrainSkip {
    pub fn new(gate: IdleDrainSkipGate, head: Option<&str>, detail: impl Into<String>) -> Self {
        Self {
            gate,
            head_sha256: head.map(agent_doc_hash::content_hash),
            detail: detail.into(),
        }
    }
}

/// A logged edge of [`IdleDrainSkipTracking`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdleDrainSkipTransition {
    /// The watch entered `skip`, from no skip or from a different one.
    Started {
        skip: IdleDrainSkip,
        previous: Option<(IdleDrainSkipGate, Duration)>,
    },
    /// The watch left `skip` because it dispatched or the head is gone.
    Ended { skip: IdleDrainSkip, held: Duration },
}

impl IdleDrainSkipTransition {
    /// The ops/session log line. `context` carries the caller's `file=`,
    /// `harness=`, and `pane=` fields.
    pub fn event(&self, context: &str) -> String {
        match self {
            Self::Started { skip, previous } => {
                let previous = previous.map_or_else(
                    || "previous=none".to_string(),
                    |(gate, held)| {
                        format!(
                            "previous={} previous_held_ms={}",
                            gate.as_str(),
                            held.as_millis()
                        )
                    },
                );
                let detail = if skip.detail.is_empty() {
                    String::new()
                } else {
                    format!(" {}", skip.detail)
                };
                format!(
                    "idle_queue_watch_skip_started {context} gate={} head_sha256={}{detail} reprobe={} {previous} (#routemistookclaude)",
                    skip.gate.as_str(),
                    skip.head_sha256.as_deref().unwrap_or("none"),
                    if skip.gate.awaits_pane() {
                        "quiescent_interval"
                    } else {
                        "on_edge"
                    },
                )
            }
            Self::Ended { skip, held } => format!(
                "idle_queue_watch_skip_ended {context} gate={} head_sha256={} held_ms={} (#routemistookclaude)",
                skip.gate.as_str(),
                skip.head_sha256.as_deref().unwrap_or("none"),
                held.as_millis(),
            ),
        }
    }
}

/// Process-scoped history of the idle watch's current skip state
/// (`#routemistookclaude`).
///
/// A pure fold over drain observations: `observe` returns a transition only
/// when the state changes, so a head held for an hour by one gate logs one
/// `idle_queue_watch_skip_started` line and, when it clears, one
/// `idle_queue_watch_skip_ended` line, not one per 500ms tick.
#[derive(Debug, Default)]
pub struct IdleDrainSkipTracking {
    current: Option<(IdleDrainSkip, std::time::Instant)>,
}

impl IdleDrainSkipTracking {
    pub fn current(&self) -> Option<&IdleDrainSkip> {
        self.current.as_ref().map(|(skip, _)| skip)
    }

    /// See [`IdleDrainSkipGate::awaits_pane`].
    pub fn awaits_pane(&self) -> bool {
        self.current().is_some_and(|skip| skip.gate.awaits_pane())
    }

    /// Fold one drain observation. `None` means the watch dispatched or holds
    /// no head.
    pub fn observe(
        &mut self,
        skip: Option<IdleDrainSkip>,
        now: std::time::Instant,
    ) -> Option<IdleDrainSkipTransition> {
        match (self.current.take(), skip) {
            (None, None) => None,
            (Some((current, since)), Some(next)) if current == next => {
                self.current = Some((current, since));
                None
            }
            (previous, Some(next)) => {
                self.current = Some((next.clone(), now));
                Some(IdleDrainSkipTransition::Started {
                    skip: next,
                    previous: previous
                        .map(|(skip, since)| (skip.gate, now.saturating_duration_since(since))),
                })
            }
            (Some((current, since)), None) => Some(IdleDrainSkipTransition::Ended {
                skip: current,
                held: now.saturating_duration_since(since),
            }),
        }
    }
}

/// `#recyclesettleretry`: retry state for a freshly (re)started supervisor's
/// "recycle settled" publish to the project controller.
///
/// The publish used to run once when the idle watch started. `make install`
/// recycles the controller at the same moment the supervisor re-execs onto the
/// new binary, so that single RPC routinely landed in the controller's restart
/// gap (`Connection refused`, or a 5s timeout) and the recycle graph stayed
/// `InFlight` forever, with every recycle-gated route waiter waiting on it.
/// Retry with capped exponential backoff until the controller accepts it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecycleSettlePublish {
    settled: bool,
    failures: u32,
    next_attempt_at: Option<Duration>,
}

impl RecycleSettlePublish {
    pub const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
    pub const MAX_BACKOFF: Duration = Duration::from_secs(30);

    /// `now` is elapsed time since the watch started.
    pub fn due(&self, now: Duration) -> bool {
        !self.settled && self.next_attempt_at.is_none_or(|at| now >= at)
    }

    pub fn record_success(&mut self) {
        self.settled = true;
        self.next_attempt_at = None;
    }

    /// Records a failed attempt; returns the consecutive failure count so the
    /// caller can log the first failure loudly and later ones sparsely.
    pub fn record_failure(&mut self, now: Duration) -> u32 {
        let shift = self.failures.min(5);
        let backoff = (Self::INITIAL_BACKOFF * (1u32 << shift)).min(Self::MAX_BACKOFF);
        self.failures = self.failures.saturating_add(1);
        self.next_attempt_at = Some(now + backoff);
        self.failures
    }

    pub fn settled(&self) -> bool {
        self.settled
    }

    pub fn failures(&self) -> u32 {
        self.failures
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proof_required_facts() -> QueueDispatchStartFacts {
        QueueDispatchStartFacts {
            proof_required: true,
            admission_advanced: false,
            pane_observed: true,
            pane_busy: false,
            payload_still_pending: false,
        }
    }

    #[test]
    fn stale_recycle_deferral_is_a_transition_not_a_poll_effect() {
        let mut tracking = StaleRecycleDeferralTracking::default();

        assert_eq!(
            tracking.observe(true),
            StaleRecycleDeferralTransition::EnteredAwaitTurnBoundary
        );
        assert!(tracking.awaiting_turn_boundary());
        assert_eq!(
            tracking.observe(true),
            StaleRecycleDeferralTransition::Unchanged,
            "an unchanged poll must not re-emit the diagnostic"
        );
        assert_eq!(
            tracking.observe(false),
            StaleRecycleDeferralTransition::Cleared
        );
        assert!(!tracking.awaiting_turn_boundary());
        assert_eq!(
            tracking.observe(true),
            StaleRecycleDeferralTransition::EnteredAwaitTurnBoundary,
            "clearing the deferral rearms a later episode"
        );
    }

    #[test]
    fn queue_dispatch_start_proof_is_not_required_without_a_pane_admission_edge() {
        assert_eq!(
            classify_queue_dispatch_start_observation(QueueDispatchStartFacts {
                proof_required: false,
                ..proof_required_facts()
            }),
            QueueDispatchStartObservation::Proven
        );
    }

    #[test]
    fn queue_dispatch_start_is_proven_by_an_advanced_admission_or_a_busy_pane() {
        assert_eq!(
            classify_queue_dispatch_start_observation(QueueDispatchStartFacts {
                admission_advanced: true,
                ..proof_required_facts()
            }),
            QueueDispatchStartObservation::Proven
        );
        // Accept-only pane proof: a harness working right after the send is
        // running our turn (`#autotriggeradmissionstall`).
        assert_eq!(
            classify_queue_dispatch_start_observation(QueueDispatchStartFacts {
                pane_busy: true,
                ..proof_required_facts()
            }),
            QueueDispatchStartObservation::Proven
        );
    }

    /// `#strandeddraftresubmit`: only a visibly pending payload proves the
    /// dispatch did not start. Every other unproven shape is UNOBSERVABLE, so a
    /// null admission projection can never rearm a blind retry that appends a
    /// second trigger to the first (`#idlerevisionreactive`).
    #[test]
    fn queue_dispatch_start_separates_unobservable_from_unproven() {
        assert_eq!(
            classify_queue_dispatch_start_observation(QueueDispatchStartFacts {
                payload_still_pending: true,
                ..proof_required_facts()
            }),
            QueueDispatchStartObservation::Unproven
        );
        // Controller projected nothing and the pane shows an idle, empty
        // composer: this is the legitimate no-op turn shape as much as it is a
        // strand, so it must not be called unproven.
        assert_eq!(
            classify_queue_dispatch_start_observation(proof_required_facts()),
            QueueDispatchStartObservation::Unobservable
        );
        // Pane could not be captured at all.
        assert_eq!(
            classify_queue_dispatch_start_observation(QueueDispatchStartFacts {
                pane_observed: false,
                payload_still_pending: true,
                ..proof_required_facts()
            }),
            QueueDispatchStartObservation::Unobservable
        );
    }

    /// The load-bearing difference between the two non-proven closeouts: a
    /// failed effect rearms a retry, an unobservable one must not.
    #[test]
    fn unobservable_dispatch_release_does_not_rearm_a_blind_retry() {
        let triggers = QueueContinuationTriggers::new();
        triggers.observe_head(Some("do [#head]".to_string()));
        assert!(triggers.ready());

        triggers.begin_dispatch_effect();
        assert!(!triggers.ready());
        triggers.observe_effect_unobservable();
        let after_unobservable = triggers.scope.ctx().get(&triggers.projection);
        assert_eq!(
            after_unobservable.effect_retry_epoch, 0,
            "an unobservable dispatch must not bump the effect-retry epoch"
        );
        assert!(
            triggers.ready(),
            "the un-consumed document edge keeps the next tick re-observing"
        );

        triggers.begin_dispatch_effect();
        triggers.observe_effect_failed();
        assert_eq!(
            triggers
                .scope
                .ctx()
                .get(&triggers.projection)
                .effect_retry_epoch,
            1,
            "a proven-failed dispatch still rearms"
        );
    }

    fn ready_resume_facts() -> CapturedFinalizeResumeFacts {
        CapturedFinalizeResumeFacts {
            captured_operation_present: true,
            actor_ready: true,
            current_transition_pending: false,
            ipc_inflight: 0,
            worker_in_flight: false,
            retry_cooldown_elapsed: true,
            controller_pressure_cooldown: false,
            stale_recycle_pending: false,
            exclusive_supervisor_maintenance: false,
        }
    }

    #[test]
    fn captured_finalize_resume_requires_a_quiet_single_flight_boundary() {
        assert!(captured_finalize_resume_should_start(ready_resume_facts()));
        assert!(captured_finalize_resume_should_start(
            CapturedFinalizeResumeFacts {
                actor_ready: false,
                ..ready_resume_facts()
            }
        ));
        for blocked in [
            CapturedFinalizeResumeFacts {
                current_transition_pending: true,
                ..ready_resume_facts()
            },
            CapturedFinalizeResumeFacts {
                ipc_inflight: 1,
                ..ready_resume_facts()
            },
            CapturedFinalizeResumeFacts {
                worker_in_flight: true,
                ..ready_resume_facts()
            },
            CapturedFinalizeResumeFacts {
                controller_pressure_cooldown: true,
                ..ready_resume_facts()
            },
            CapturedFinalizeResumeFacts {
                exclusive_supervisor_maintenance: true,
                ..ready_resume_facts()
            },
        ] {
            assert!(!captured_finalize_resume_should_start(blocked));
        }
    }

    #[test]
    fn stale_recycle_cannot_block_the_captured_closeout_that_makes_recycle_safe() {
        // Observed 2026-09-25 on haiven-dev/tasks/api.md: exact-target
        // ResumeSettledDelivery wakes repeated for over four minutes while a
        // stale recycle repeated DeferCycleOpen. No resume worker started until
        // session-check bypassed this mutually deferred pair.
        assert!(captured_finalize_resume_should_start(
            CapturedFinalizeResumeFacts {
                stale_recycle_pending: true,
                ..ready_resume_facts()
            }
        ));
    }

    #[test]
    fn captured_finalize_resume_backoff_is_bounded() {
        assert_eq!(
            captured_finalize_resume_retry_delay(1),
            Duration::from_secs(2)
        );
        assert_eq!(
            captured_finalize_resume_retry_delay(2),
            Duration::from_secs(4)
        );
        assert_eq!(
            captured_finalize_resume_retry_delay(5),
            Duration::from_secs(30)
        );
        assert_eq!(
            captured_finalize_resume_retry_delay(99),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn captured_finalize_lease_retry_uses_deadline_and_avoids_hot_loop() {
        assert_eq!(
            captured_finalize_resume_retry_at_delay(100, 145),
            Duration::from_secs(45)
        );
        assert_eq!(
            captured_finalize_resume_retry_at_delay(145, 145),
            Duration::from_secs(1)
        );
        assert_eq!(
            captured_finalize_resume_retry_at_delay(200, 145),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn captured_finalize_resume_waits_for_a_new_state_edge_instead_of_retrying() {
        let triggers = CapturedFinalizeResumeTriggers::new();
        triggers.observe_operation(Some("cycle:capture:response".to_string()));
        assert!(triggers.ready());
        triggers.consume_attempt();
        assert!(!triggers.ready(), "a consumed state edge must stay quiet");

        triggers.observe_state_edge();
        assert!(
            triggers.ready(),
            "a new controller state edge rearms recovery"
        );
        triggers.consume_attempt();
        assert!(!triggers.ready());

        triggers.observe_effect_retry_due();
        assert!(
            triggers.ready(),
            "effect failure backoff is an explicit, separate trigger"
        );
    }

    /// `#needsoperatorstateedge` — the 2026-08-08 `haiven-dev.md` deadlock.
    ///
    /// An operator-required verdict must suppress the blind effect-retry timer
    /// and nothing else. A controller-published document transition is new
    /// evidence, so it retires the verdict and re-arms the attempt; otherwise the
    /// only thing that ever clears the flag is a different operation key, which a
    /// retained capture never gets, and the cycle stays open forever.
    ///
    /// The verdict itself is latched on the idle watch's retained intent (see
    /// `agent-doc-start-runtime-io`); this graph contributes the re-arm.
    #[test]
    fn a_state_edge_retires_an_operator_required_verdict() {
        let triggers = CapturedFinalizeResumeTriggers::new();
        triggers.observe_operation(Some("cycle:capture:response".to_string()));
        triggers.consume_attempt();

        assert!(triggers.operator_verdict_latches());
        assert!(!triggers.ready(), "a latched verdict publishes no edge");

        triggers.observe_state_edge();
        assert!(
            triggers.ready(),
            "the controller's settled-delivery edge must re-arm the resume"
        );
    }

    /// `#retainconv` — the 2026-08-23 `agent-doc-bugs.md` lost wakeup.
    ///
    /// `#needsoperatorstateedge` retires a latch on the *next* state edge. It
    /// cannot retire one recorded after the edge already fired, and a resume
    /// attempt takes long enough (a full write + commit against the controller)
    /// for convergence to land mid-flight — which is exactly what happened:
    /// `ResumeSettledDelivery proof=exact_target` at 18:49:16, the latch at
    /// 18:49:17, then nothing until an operator ran `agent-doc commit`.
    #[test]
    fn a_state_edge_during_the_attempt_declines_the_operator_verdict() {
        let triggers = CapturedFinalizeResumeTriggers::new();
        triggers.observe_operation(Some("cycle:capture:response".to_string()));
        triggers.consume_attempt();
        assert!(!triggers.ready());

        // The controller publishes convergence while the attempt is in flight.
        triggers.observe_state_edge();

        assert!(
            !triggers.operator_verdict_latches(),
            "a verdict computed against a superseded document state must not latch"
        );
        assert!(
            triggers.ready(),
            "the edge that landed mid-attempt must still re-arm the resume"
        );
    }

    /// The decline is scoped to a genuinely pending edge — with no new evidence
    /// the verdict must still latch, or `#needsoperatorstateedge`'s blind-retry
    /// suppression is gone. (The retained intent then withholds the
    /// effect-retry edge; `agent-doc-start-runtime-io` asserts that half.)
    #[test]
    fn a_verdict_with_no_pending_edge_still_latches() {
        let triggers = CapturedFinalizeResumeTriggers::new();
        triggers.observe_operation(Some("cycle:capture:response".to_string()));
        triggers.consume_attempt();

        assert!(triggers.operator_verdict_latches());
        assert!(!triggers.ready());
    }

    /// A hash identifies a failure; it never explains one. The diagnostic must
    /// carry readable, bounded, single-line evidence (`#needsoperatorstateedge`).
    #[test]
    fn the_reason_head_is_bounded_single_line_and_readable() {
        let head = captured_finalize_resume_reason_head(
            "closeout blocked\n  by: visible user-authored content diverged\tfrom the \"captured\" baseline",
        );

        assert!(head.contains("closeout blocked by: visible user-authored content diverged"));
        assert!(
            !head.contains('\n') && !head.contains('\t') && !head.contains('"'),
            "must stay one unquoted ops-log field: {head}"
        );

        let long = captured_finalize_resume_reason_head(&"é".repeat(4096));
        assert_eq!(
            long.chars().count(),
            CAPTURED_FINALIZE_REASON_HEAD_CHARS + 1,
            "truncation must land on a char boundary and mark the elision"
        );
    }

    /// The stand-down message must name the recovery, exactly like
    /// `agent_doc_turn::write_ownership`'s unowned remedy. Announcing a decision
    /// without an action is what let both sides of the 2026-08-08 deadlock wait
    /// on each other.
    #[test]
    fn the_operator_message_names_the_recovery_and_the_automatic_retry() {
        let message = captured_finalize_resume_operator_message(
            Path::new("tasks/haiven-dev.md"),
            "editor authority conflict",
        );

        assert!(message.contains("editor authority conflict"));
        assert!(message.contains("agent-doc write --commit tasks/haiven-dev.md"));
        assert!(message.contains("agent-doc commit tasks/haiven-dev.md"));
        assert!(
            message.contains("controller document-state edge retries this automatically"),
            "the operator must know a state edge re-arms it: {message}"
        );
        assert!(
            message.contains("Do NOT use `--force-disk`"),
            "the live-editor guard stays: {message}"
        );
    }

    #[test]
    fn queue_continuation_is_a_state_edge_consumed_only_by_dispatch_start() {
        let triggers = QueueContinuationTriggers::new();
        triggers.observe_head(Some("head:a".to_string()));
        assert!(triggers.ready());

        triggers.begin_dispatch_effect();
        assert!(!triggers.ready(), "one delivery effect owns the edge");

        triggers.observe_effect_failed();
        assert!(triggers.ready(), "effect failure is a separate retry edge");

        triggers.begin_dispatch_effect();
        triggers.observe_dispatch_started();
        assert!(!triggers.ready(), "dispatch-start proof consumes the edge");
        triggers.observe_head(Some("head:a".to_string()));
        assert!(!triggers.ready(), "polling identical state must stay quiet");
    }

    #[test]
    fn queue_continuation_rearms_exact_stop_handoff_after_admission() {
        let triggers = QueueContinuationTriggers::new();
        triggers.observe_head(Some("head:a".to_string()));
        triggers.begin_dispatch_effect();
        triggers.observe_dispatch_started();
        assert!(!triggers.ready());

        assert!(!triggers.observe_stop_handoff("head:b", 7));
        assert!(!triggers.ready());
        assert!(triggers.observe_stop_handoff("head:a", 7));
        assert!(
            triggers.ready(),
            "supervisor owns the next attempt after Stop"
        );
        triggers.begin_dispatch_effect();
        assert!(
            !triggers.ready(),
            "same handoff cannot start two deliveries"
        );
        triggers.observe_dispatch_started();
        for _ in 0..10 {
            assert!(!triggers.observe_stop_handoff("head:a", 7));
            assert!(
                !triggers.ready(),
                "repeated Stops do not spend another epoch"
            );
        }

        triggers.observe_committed_deferral();
        assert!(
            triggers.ready(),
            "a distinct committed deferral rearms the same head"
        );
    }

    #[test]
    fn queue_continuation_rearms_for_a_new_or_reenqueued_head() {
        let triggers = QueueContinuationTriggers::new();
        triggers.observe_head(Some("head:a".to_string()));
        triggers.begin_dispatch_effect();
        triggers.observe_dispatch_started();

        triggers.observe_head(Some("head:b".to_string()));
        assert!(triggers.ready(), "a new head is a new state edge");
        triggers.begin_dispatch_effect();
        triggers.observe_dispatch_started();

        triggers.observe_head(None);
        assert!(!triggers.ready());
        triggers.observe_head(Some("head:b".to_string()));
        assert!(triggers.ready(), "clear then re-enqueue must rearm");
    }

    #[test]
    fn owner_pane_continuation_is_the_plain_trigger_not_prose() {
        // #qcontprose: the operator sees this text in their console. It must be
        // the same one-line trigger the route path dispatches, not a paragraph
        // restating what preflight already selects.
        for harness in [
            agent_doc_harness::HarnessConfig::claude(),
            agent_doc_harness::HarnessConfig::codex(),
            agent_doc_harness::HarnessConfig::opencode(),
        ] {
            let prompt = owned_pane_queue_continuation_prompt(
                Path::new("/repo/tasks/sampleorders.md"),
                &harness,
            );

            assert!(!prompt.contains('\n'), "a queue continuation is one line");
            assert!(
                prompt.ends_with(" /repo/tasks/sampleorders.md"),
                "the continuation dispatches the document: {prompt}"
            );
            for prose in [
                "queue state advanced",
                "do not invoke",
                "recursively",
                "Execute the current active queue head",
                "Persist and finalize",
            ] {
                assert!(
                    !prompt.contains(prose),
                    "queue continuation must not carry prose: {prose}"
                );
            }
        }
    }

    /// `#runpromptverbose`: the continuation is the HARNESS-NATIVE trigger.
    ///
    /// `specs/07-session-tmux-commands.md` specifies "Claude/OpenCode drains
    /// inject the normal slash-command harness reopen, and Codex drains inject the
    /// bare `agent-doc <FILE>` reopen". This function used to hardcode the bare
    /// form for every harness, silently violating that split — and the bare form
    /// is admitted by the hook, so nothing failed loudly.
    #[test]
    fn owner_pane_continuation_uses_the_harness_native_trigger() {
        let doc = Path::new("/repo/tasks/sampleorders.md");

        assert_eq!(
            owned_pane_queue_continuation_prompt(doc, &agent_doc_harness::HarnessConfig::claude()),
            "/agent-doc /repo/tasks/sampleorders.md",
            "Claude Code takes the slash-command reopen so a cleared pane loads the skill"
        );
        assert_eq!(
            owned_pane_queue_continuation_prompt(
                doc,
                &agent_doc_harness::HarnessConfig::opencode()
            ),
            "/agent-doc /repo/tasks/sampleorders.md",
            "OpenCode takes the slash-command reopen too"
        );
        assert_eq!(
            owned_pane_queue_continuation_prompt(doc, &agent_doc_harness::HarnessConfig::codex()),
            "agent-doc /repo/tasks/sampleorders.md",
            "Codex's harness-native entrypoint IS the bare trigger"
        );
    }

    #[test]
    fn owner_pane_continuation_absolutizes_the_trigger_path() {
        // #qcontabspath: this string is executed in the pane, whose cwd is not
        // guaranteed to be the supervisor's. A relative path silently produced
        // no cycle contract at all — the continuation just died.
        let prompt = owned_pane_queue_continuation_prompt(
            Path::new("tasks/sampleorders.md"),
            &agent_doc_harness::HarnessConfig::claude(),
        );
        let dispatched = prompt
            .strip_prefix("/agent-doc ")
            .expect("continuation is the harness trigger");

        assert!(
            Path::new(dispatched).is_absolute(),
            "a dispatched trigger path must not depend on the pane's cwd: {prompt}"
        );
        assert!(
            dispatched.ends_with("tasks/sampleorders.md"),
            "absolutizing must preserve the document: {prompt}"
        );
    }

    #[test]
    fn supervisor_auto_install_pane_message_started_warns_against_keypress() {
        let started = supervisor_auto_install_pane_message(SupervisorAutoInstallPhase::Started);
        assert!(started.contains("rebuild"), "must mention the rebuild");
        assert!(
            started.contains("do NOT press Enter"),
            "must warn against the misleading keepalive keypress"
        );
        assert!(
            started.contains("auto-restart"),
            "must promise the supervisor restarts itself"
        );

        let ok = supervisor_auto_install_pane_message(SupervisorAutoInstallPhase::Succeeded);
        let fail = supervisor_auto_install_pane_message(SupervisorAutoInstallPhase::Failed);
        assert!(ok.contains("complete") && ok.contains("recycling"));
        assert!(fail.contains("failed") && fail.contains("current binary"));
        assert_ne!(started, ok);
        assert_ne!(ok, fail);
    }

    #[test]
    fn paused_failsafe_drains_only_when_no_loop_owner_holds_a_drainable_head() {
        assert!(
            paused_idle_watch_should_skip(true, true, true),
            "loop owner present -> defer (skip)"
        );
        assert!(
            paused_idle_watch_should_skip(true, false, false),
            "no drainable head -> skip"
        );
        assert!(
            !paused_idle_watch_should_skip(true, true, false),
            "paused + drainable + no loop owner -> drain"
        );
        assert!(!paused_idle_watch_should_skip(false, true, false));
        assert!(!paused_idle_watch_should_skip(false, false, true));
    }

    #[test]
    fn idle_queue_submit_mode_uses_enter_for_codex_owner_pane() {
        assert_eq!(idle_queue_submit_mode(true, "codex"), "tmux_text_enter");
    }

    #[test]
    fn idle_queue_submit_mode_uses_pty_cr_without_owner_pane() {
        assert_eq!(idle_queue_submit_mode(false, "codex"), "pty_cr");
    }

    #[test]
    fn context_reset_ops_log_message_keeps_stable_fields() {
        let active_head = "agent:queue item";
        let message = idle_queue_context_reset_ops_log_message(
            Path::new("plan.md"),
            "codex",
            "/clear",
            "%1",
            active_head,
            "fresh context",
        );

        assert_eq!(
            message,
            format!(
                "idle_queue_watch_context_reset file=plan.md harness=codex cmd=\"/clear\" target=%1 head_bytes=16 head_sha256={} reason=\"fresh context\"",
                agent_doc_hash::content_hash(active_head)
            )
        );
    }

    #[test]
    fn recycle_settle_publish_retries_with_capped_backoff_until_it_lands() {
        let mut publish = RecycleSettlePublish::default();
        let t = Duration::from_secs;
        assert!(publish.due(t(0)), "the first attempt runs immediately");

        // Controller restart gap: refused attempts back off 1s, 2s, 4s, ...
        assert_eq!(publish.record_failure(t(0)), 1);
        assert!(!publish.due(Duration::from_millis(500)));
        assert!(publish.due(t(1)));
        publish.record_failure(t(1));
        assert!(!publish.due(t(2)));
        assert!(publish.due(t(3)));

        // ... capped, never abandoned: an unsettled graph pins InFlight forever.
        for _ in 0..20 {
            publish.record_failure(t(100));
        }
        assert!(!publish.due(t(129)));
        assert!(publish.due(t(130)));

        publish.record_success();
        assert!(publish.settled());
        assert!(
            !publish.due(t(10_000)),
            "a settled publish is never repeated"
        );
    }

    fn not_idle_skip(detail: &str) -> IdleDrainSkip {
        IdleDrainSkip::new(
            IdleDrainSkipGate::NotIdle,
            Some("/agent-doc tasks/sdk/sdk-dev.md"),
            detail,
        )
    }

    /// `#routemistookclaude`: a skip state logs once when it starts. The same
    /// state observed on every later tick is silent, so an hour-long hold costs
    /// one ops.log line instead of 7200.
    #[test]
    fn idle_drain_skip_logs_once_when_it_starts_and_not_per_tick() {
        let t0 = std::time::Instant::now();
        let mut tracking = IdleDrainSkipTracking::default();
        let skip = not_idle_skip("prompt=screen_composer_occupied_live_pane_refused");

        let started = tracking
            .observe(Some(skip.clone()), t0)
            .expect("entering a skip state is a transition");
        let event = started.event("file=tasks/sdk/sdk-dev.md harness=claude pane=%2");
        assert!(
            event.starts_with(
                "idle_queue_watch_skip_started file=tasks/sdk/sdk-dev.md harness=claude pane=%2 gate=not_idle head_sha256="
            ),
            "{event}"
        );
        assert!(
            event.contains("prompt=screen_composer_occupied_live_pane_refused"),
            "{event}"
        );
        assert!(
            event.contains("reprobe=quiescent_interval previous=none"),
            "{event}"
        );

        for tick in 1..=7200u64 {
            assert_eq!(
                tracking.observe(Some(skip.clone()), t0 + Duration::from_millis(500 * tick)),
                None,
                "tick {tick}: an unchanged skip state is not logged again"
            );
        }
        assert_eq!(tracking.current(), Some(&skip));
    }

    /// `#routemistookclaude`: a different gate or reason is a new state and logs
    /// once, naming the state it replaced; clearing logs how long it held, and
    /// re-entering the first state afterwards logs again.
    #[test]
    fn idle_drain_skip_logs_again_when_the_state_changes_or_clears() {
        let t0 = std::time::Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut tracking = IdleDrainSkipTracking::default();
        let hidden = not_idle_skip("prompt=screen_hidden blocker=\"active claude turn\"");
        let refused = not_idle_skip("prompt=screen_composer_occupied_live_pane_refused");
        let turn = IdleDrainSkip::new(
            IdleDrainSkipGate::TurnActive,
            Some("/agent-doc tasks/sdk/sdk-dev.md"),
            "",
        );

        assert!(tracking.observe(Some(hidden.clone()), at(0)).is_some());
        assert_eq!(
            tracking.observe(Some(refused.clone()), at(30)),
            Some(IdleDrainSkipTransition::Started {
                skip: refused.clone(),
                previous: Some((IdleDrainSkipGate::NotIdle, Duration::from_secs(30))),
            }),
            "the same gate with a new reason is a new state"
        );
        let to_turn = tracking.observe(Some(turn.clone()), at(40)).unwrap();
        assert!(
            to_turn
                .event("file=f")
                .contains("gate=turn_active head_sha256="),
            "{}",
            to_turn.event("file=f")
        );
        assert!(
            to_turn
                .event("file=f")
                .contains("previous=not_idle previous_held_ms=10000"),
            "{}",
            to_turn.event("file=f")
        );

        let ended = tracking.observe(None, at(100)).expect("clearing logs");
        assert_eq!(
            ended,
            IdleDrainSkipTransition::Ended {
                skip: turn,
                held: Duration::from_secs(60),
            }
        );
        assert!(
            ended
                .event("file=f")
                .starts_with("idle_queue_watch_skip_ended file=f gate=turn_active"),
            "{}",
            ended.event("file=f")
        );
        assert!(ended.event("file=f").contains("held_ms=60000"));
        assert_eq!(tracking.observe(None, at(101)), None, "no skip, no line");

        assert!(
            tracking.observe(Some(hidden), at(200)).is_some(),
            "re-entering a skip after it cleared logs again"
        );
    }

    /// A new head under the same gate is a new state: the line names which head
    /// waits.
    #[test]
    fn idle_drain_skip_is_keyed_by_head() {
        let t0 = std::time::Instant::now();
        let mut tracking = IdleDrainSkipTracking::default();
        let first = IdleDrainSkip::new(IdleDrainSkipGate::AlreadyDispatched, Some("a"), "");
        let second = IdleDrainSkip::new(IdleDrainSkipGate::AlreadyDispatched, Some("b"), "");
        assert!(tracking.observe(Some(first), t0).is_some());
        assert!(tracking.observe(Some(second), t0).is_some());
    }

    /// `#routemistookclaude`: only gates answered by the pane keep the watch
    /// re-probing on its quiescent interval; document- and controller-gated
    /// skips wait for their own edges.
    #[test]
    fn only_pane_gated_skips_await_a_pane_reprobe() {
        use IdleDrainSkipGate::*;
        for gate in [NotIdle, TurnActive, DispatchDeferred, DispatchFailed] {
            assert!(gate.awaits_pane(), "{gate:?}");
        }
        for gate in [
            CurrentTransition,
            RouteSubmitInFlight,
            ClearCooldown,
            AlreadyDispatched,
            SelfDrivingLoopOwner,
            ContinuationEdgeConsumed,
            QueueAuthorityUnavailable,
            QueueProjectionRepairInFlight,
            ContextClearInFlight,
            QueueControlPaused,
            QueueEditInFlight,
            AwaitingClearSettle,
        ] {
            assert!(!gate.awaits_pane(), "{gate:?}");
        }

        let t0 = std::time::Instant::now();
        let mut tracking = IdleDrainSkipTracking::default();
        assert!(!tracking.awaits_pane());
        tracking.observe(Some(not_idle_skip("prompt=screen_hidden")), t0);
        assert!(tracking.awaits_pane());
        tracking.observe(
            Some(IdleDrainSkip::new(AlreadyDispatched, Some("h"), "")),
            t0,
        );
        assert!(!tracking.awaits_pane());
        tracking.observe(Some(not_idle_skip("prompt=screen_hidden")), t0);
        tracking.observe(None, t0);
        assert!(!tracking.awaits_pane(), "a cleared skip stops the re-probe");
    }
}
