//! The supervisor idle-queue watch thread and its two dedicated helpers, extracted
//! from `start.rs`. It polls the owned pane on a timer, and on each busy→idle
//! transition decides whether to drain a live `agent:queue` head, fire a context
//! reset, or (`#ctlrecycle` R3) hot-reload a stale supervisor. As a child module
//! of `start` it reaches the supervisor's private `SupervisorShared`, log/sleep
//! helpers, and `supervisor_perform_reexec` directly through `use super::*`.

use super::*;
use agent_doc_queue::queue::{
    CLEAR_COOLDOWN_RESUME_IDLE_TICKS, IdleQueueContextClearInFlightDecision,
    IdleQueueContextClearInFlightFacts, IdleQueueContextClearInFlightSettleFacts,
    IdleQueueContextResetDecision, IdleQueueDrainDecision, IdleQueueDrainDecisionFacts,
    between_turn_enqueue_plan, clean_session_head_forces_context_reset,
    clear_cooldown_resume_ready, drain_blocked_awaiting_clear_settle, drain_dispatch_dedup_skip,
    idle_queue_context_clear_in_flight_decision, idle_queue_context_clear_in_flight_settle_ticks,
    idle_queue_context_reset_decision_with_current_transition,
    idle_queue_drain_decision_with_current_transition, stale_drain_recycle_yield_requested,
};
#[cfg(test)]
use agent_doc_queue::queue::{idle_queue_context_reset_decision, idle_queue_drain_decision};
use agent_doc_supervisor::{
    agent_change::{AgentChangeRestartAction, agent_change_restart_decision_from_view},
    idle_reconcile::{
        ready_busy_conflict_reconcile_decision, reconcile_stale_busy_idle_queue_state,
        stale_busy_idle_reconcile_decision,
    },
    idle_revision::{ControllerProbeHealth, IdleRevisionState, RevisionObservation},
    idle_watch::{
        CapturedFinalizeResumeFacts, CapturedFinalizeResumeTriggers, IdleDrainSkip,
        IdleDrainSkipGate, IdleDrainSkipTracking, SupervisorAutoInstallPhase,
        captured_finalize_resume_retry_at_delay, captured_finalize_resume_retry_delay,
        captured_finalize_resume_should_start, idle_queue_context_reset_ops_log_message,
        paused_idle_watch_should_skip, supervisor_auto_install_pane_message,
    },
    lifecycle::{
        GenerationContinuity, MAX_REEXEC_ESCALATIONS, SupervisorInstallAction,
        SupervisorRecycleAction, SupervisorRecycleCheckpoint, SupervisorRestartAction,
        captured_cycle_generation_refresh_due, reexec_escalation_within_bound,
        supervisor_install_action, supervisor_recycle_action,
        supervisor_recycle_action_with_continuity, supervisor_restart_action,
    },
};
use agent_doc_turn::op_log::OpsLogEvent;

const CLEAN_SESSION_CONTEXT_RESET_REASON: &str = "active queue head is a [clean-session] item - clearing to give it a fresh agent context (#cleandrainsup)";
const FOCUSED_CYCLE_CONTEXT_RESET_REASON: &str = "active queue head is a [focused-cycle] item - clearing to continue in a fresh agent context (#qfocsup)";
const CONTEXT_CLEAR_SOURCE_OPERATOR_DEFERRED: &str = "operator_deferred_clear";
const CONTEXT_CLEAR_SOURCE_OPERATOR_LIVE_TURN_DEFERRED: &str =
    agent_doc_state_backbone::QUEUE_CONTEXT_CLEAR_SOURCE_OPERATOR_LIVE_TURN_DEFERRED;
const DEFERRED_CLEAR_SUPERSEDED_REASON_NEWER_PROMPT: &str =
    agent_doc_state_backbone::QUEUE_CONTEXT_CLEAR_RETIRED_NEWER_PROMPT;
const CONTEXT_CLEAR_SOURCE_QUEUE_SLASH: &str = "queue_slash_command";
const CONTEXT_CLEAR_SOURCE_BACKGROUND_RESET: &str = "supervisor_background_context_reset";
const ZERO_REPLICA_IDLE_WATCH_BACKOFF: std::time::Duration = std::time::Duration::from_secs(30);
/// `#gh179`: how many idle-watch ticks pass between orphaned-empty-preflight
/// reclaim probes. This cadence is deliberately independent of supervisor
/// recycle requests: a one-shot recycle deferral must not be the only wakeup
/// capable of closing an abandoned preflight.
///
/// The repair operation is authority-gated and only succeeds after the durable
/// owner-release and stall-deadline proofs hold. Throttling therefore limits
/// protected receipts while still reclaiming an orphan promptly after it becomes
/// eligible.
const EMPTY_PREFLIGHT_RECLAIM_TICK_INTERVAL: u32 = 30;
const REEXEC_DOCUMENT_VALIDATION_RETRY: std::time::Duration = std::time::Duration::from_secs(5);
/// A timed-out controller request continues executing after its client gives
/// up. Retrying the retained closeout every 2-30 seconds therefore queues more
/// copies behind the original and turns pressure into an event storm. State
/// edges still wake recovery immediately; this is only the no-edge watchdog.
const CAPTURED_FINALIZE_CONTROLLER_PRESSURE_RETRY: std::time::Duration =
    std::time::Duration::from_secs(120);

fn captured_finalize_effect_retry_delay(attempt: u32, reason: &str) -> std::time::Duration {
    let ordinary = captured_finalize_resume_retry_delay(attempt);
    let controller_request_continues = reason.contains("waiting for project controller response")
        || reason.contains("idempotent state-event retry failed after controller deadline")
        || reason.contains("controller deadline");
    if controller_request_continues {
        ordinary.max(CAPTURED_FINALIZE_CONTROLLER_PRESSURE_RETRY)
    } else {
        ordinary
    }
}

/// `#reclaimliveturn`: may the idle supervisor try to reclaim the empty
/// preflight on this tick?
///
/// The reclaim's `OwnerReleased` authority is vacuous in this path — no closeout
/// owner exists until finalize claims one — so its only remaining proof was the
/// 120s pre-capture stall, i.e. elapsed time. An agent turn doing repo work goes
/// far longer than that before its first capture. Live 2026-09-30 on
/// agent-doc-bugs.md: `cycle-1790733856564` (preflight 02:04:16) was abandoned
/// at 02:25:20 while the agent was mid-turn; finalize then found the cycle
/// `CycleSuperseded`, and its deferred queue write had no owner to resume it.
/// The harness turn-active marker (set by `UserPromptSubmit`, cleared by
/// `Stop`) is the durable proof that a run is still generating into the cycle,
/// so a live marker vetoes the reclaim; only an idle harness can have orphaned
/// the preflight.
/// `#routemistookclaude`: fold one drain observation into the skip tracking and
/// log the transition, if any, to the session log and ops.log. `None` means the
/// drain dispatched or holds no head. Returns whether a transition was logged.
fn observe_idle_drain_skip(
    tracking: &mut IdleDrainSkipTracking,
    session_log: &mut Option<SessionLog>,
    path: &Path,
    shared: &SupervisorShared,
    harness: &agent_doc_harness::HarnessConfig,
    skip: Option<IdleDrainSkip>,
) -> bool {
    let Some(transition) = tracking.observe(skip, std::time::Instant::now()) else {
        return false;
    };
    let event = transition.event(&format!(
        "file={} harness={} pane={}",
        path.display(),
        harness.binary,
        owned_pane_label(shared),
    ));
    log_event(session_log, &event);
    agent_doc_ops_log_io::log_op(path, &event);
    true
}

/// The `SkipNotIdle` detail: which prompt classification hid the pane, the
/// harness blocker for a hidden screen, and the actor state
/// (`#routemistookclaude`). Every value is stable while the state holds.
fn idle_drain_not_idle_detail(
    observation: Option<&(
        agent_doc_supervisor::detection::IdleQueuePromptObservation,
        Option<String>,
    )>,
    actor_ready: bool,
) -> String {
    let Some((observation, hidden_reason)) = observation else {
        // `ready_busy_reconciled` short-circuited the screen read.
        return format!("prompt=unobserved actor_ready={actor_ready}");
    };
    let blocker = hidden_reason
        .as_deref()
        .map(|reason| format!(" blocker={reason:?}"))
        .unwrap_or_default();
    format!(
        "prompt={}{blocker} actor_ready={actor_ready}",
        observation.label()
    )
}

/// The skip state a drain decision names (`#routemistookclaude`). `None` for the
/// decisions that dispatch or hold no head.
fn idle_drain_decision_skip(
    decision: IdleQueueDrainDecision,
    active_head: Option<&str>,
    prompt_observation: Option<&(
        agent_doc_supervisor::detection::IdleQueuePromptObservation,
        Option<String>,
    )>,
    actor_ready: bool,
) -> Option<IdleDrainSkip> {
    let (gate, detail) = match decision {
        IdleQueueDrainDecision::Dispatch | IdleQueueDrainDecision::SkipNoActiveHead => {
            return None;
        }
        IdleQueueDrainDecision::SkipNotIdle => (
            IdleDrainSkipGate::NotIdle,
            idle_drain_not_idle_detail(prompt_observation, actor_ready),
        ),
        IdleQueueDrainDecision::SkipTurnActive => (
            IdleDrainSkipGate::TurnActive,
            format!("actor_ready={actor_ready}"),
        ),
        IdleQueueDrainDecision::SkipCurrentTransition => {
            (IdleDrainSkipGate::CurrentTransition, String::new())
        }
        IdleQueueDrainDecision::SkipRouteSubmitInFlight => {
            (IdleDrainSkipGate::RouteSubmitInFlight, String::new())
        }
        // The cooldown is checked before the head, so it can name no head.
        IdleQueueDrainDecision::SkipClearCooldown if active_head.is_none() => return None,
        IdleQueueDrainDecision::SkipClearCooldown => {
            (IdleDrainSkipGate::ClearCooldown, String::new())
        }
        IdleQueueDrainDecision::SkipAlreadyDispatched => {
            (IdleDrainSkipGate::AlreadyDispatched, String::new())
        }
        IdleQueueDrainDecision::SkipSelfDrivingLoopOwner => {
            (IdleDrainSkipGate::SelfDrivingLoopOwner, String::new())
        }
    };
    Some(IdleDrainSkip::new(gate, active_head, detail))
}

/// What the skip tracking observes for this tick's decision
/// (`#routemistookclaude`). After an early `break 'drain` the decision ran on the
/// hoisted "nothing observed" defaults, so the gate the early exit named wins,
/// and an unnamed early exit that reaches a no-head decision observes nothing
/// rather than reporting the hold as ended. `None` means "do not observe".
fn idle_drain_skip_observation(
    drain_completed: bool,
    early_skip: Option<IdleDrainSkip>,
    decision_skip: Option<IdleDrainSkip>,
) -> Option<Option<IdleDrainSkip>> {
    if drain_completed {
        return Some(decision_skip);
    }
    early_skip.or(decision_skip).map(Some)
}

/// `#reexecdeadchild`: record a refused `execve_preserve_child` hot-reload.
fn log_reexec_child_refusal(
    session_log: &mut Option<SessionLog>,
    path: &Path,
    shared: &SupervisorShared,
    trigger: &str,
    refusal: agent_doc_controller::recycle::ReexecPreserveChildRefusal,
    logged: &mut Option<agent_doc_controller::recycle::ReexecPreserveChildRefusal>,
) {
    if *logged == Some(refusal) {
        return;
    }
    *logged = Some(refusal);
    let pane = shared.inject_pane.as_deref().unwrap_or("<pty>");
    log_event(
        session_log,
        &format!(
            "supervisor_reexec_preserve_child_refused trigger={trigger} pane={pane} reason={refusal} action=defer_to_host_loop (#reexecdeadchild)"
        ),
    );
    agent_doc_ops_log_io::log_op(
        path,
        &format!(
            "supervisor_reexec_preserve_child_refused file={} trigger={trigger} pane={pane} reason={refusal} action=defer_to_host_loop (#reexecdeadchild)",
            path.display(),
        ),
    );
}

/// `#runfrontenderror`: an in-place `execve` that returned (refused or failed)
/// never crossed the hot-reload boundary, yet `supervisor_recycle_started` was
/// already published for it. Nothing else settles that epoch: this process
/// keeps serving its current binary, so the watch-loop settle a re-entered
/// process would publish never comes, and the dispatch-only gate would see a
/// live owner past the TTL and refuse every reopen (`#netadv5` R9). Settle it
/// here, best effort, with the abort as the reason.
fn settle_recycle_after_aborted_reexec(path: &Path, trigger: &str, outcome: &str) {
    let result = agent_doc_controller_io::project_controller::supervisor_recycle_settled_for_file(
        path,
        "reexec_aborted",
    );
    agent_doc_ops_log_io::log_op(
        path,
        &format!(
            "supervisor_recycle_settled_after_aborted_reexec file={} trigger={trigger} outcome={outcome} settle={} (#runfrontenderror)",
            path.display(),
            match &result {
                Ok(projection) => format!("{:?}@{}", projection.phase, projection.recycle_epoch),
                Err(err) => format!("failed:{:?}", format!("{err:#}")),
            },
        ),
    );
}

fn supervisor_may_reclaim_empty_preflight(attempt_tick: bool, harness_turn_live: bool) -> bool {
    attempt_tick && !harness_turn_live
}

fn empty_preflight_reclaim_probe_due(tick: u32) -> bool {
    tick.is_multiple_of(EMPTY_PREFLIGHT_RECLAIM_TICK_INTERVAL)
}

/// `#fixthrashingbackground`: is there anything the gh179 reclaim could act on?
///
/// The reclaim itself only runs for an open cycle (`effective_cycle_open`: an
/// open durable cycle or an in-flight supervisor IPC handler), so a tick whose
/// cycle is closed has nothing to reclaim and must stay quiescent. An
/// unreadable cycle state is not evidence the cycle closed
/// (`#idlerevisionreactive`): keep probing, exactly as before.
fn empty_preflight_reclaim_candidate(cycle_open: Option<bool>, inflight_handlers: u64) -> bool {
    inflight_handlers > 0 || cycle_open.unwrap_or(true)
}

/// A same-child `execve` reentry reparses the editor-authoritative document
/// before it can adopt the preserved harness. Refuse the irreversible process
/// swap while that document is transiently malformed; the current supervisor
/// can keep serving the child and retry after the editor converges.
fn validate_supervisor_reexec_document(content: &str) -> Result<()> {
    agent_doc_frontmatter::frontmatter::parse(content).map(|_| ())
}

/// GH #279 / GH #285: a stale supervisor may be unable to resolve its
/// editor-owned document precisely because the editor already runs the
/// replacement build. The low-level build-mismatch refusal is consumed while
/// resolving the replica and reaches this boundary as the typed attached-editor
/// recovery decision, so inspect the error that this call site actually gets.
/// Keeping the stale sender alive cannot make that validation succeed;
/// replacing it is the recovery. Other resolution failures still defer,
/// preserving the malformed-document guard above.
fn supervisor_reexec_bypasses_document_failure(error: &anyhow::Error) -> bool {
    matches!(
        agent_doc_ipc_io::build_mismatch_recovery_refusal(error),
        Some(agent_doc_ipc_io::BuildMismatchRecoveryRefusal::SenderExecutableReplaced)
    ) || agent_doc_document_realtime_io::attached_editor_disk_read_refusal(error).is_some_and(
        |refusal| {
            matches!(
                refusal.recovery,
                agent_doc_turn::authority_recovery::AttachedEditorRecoveryDecision::WaitForSenderRecycle
            )
        },
    )
}

static ZERO_REPLICA_IDLE_WATCH_LAST_PROBE: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<std::path::PathBuf, std::time::Instant>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// `#idlewatchrevisiongate` — the last queue-head observation and the revision it
/// was derived from, per document.
///
/// [`agent_doc_crdt_relay_io::CurrentRevision`]'s own doc comment states the
/// contract: "The idle supervisor compares this value before asking the relay to
/// materialize the canonical markdown. It therefore keeps full-text queue parsing
/// lazy." Both halves shipped — the `crdt_revision` RPC, and `PartialEq` on the
/// revision so it can be compared — but [`idle_watch_active_queue_head`] never
/// made the comparison. It asked for the full canonical text on **every** tick.
///
/// Measured cost of that gap on this project (26 MB `ops.log`, 20k-line window):
/// `crdt_current_text` + `controller_crdt_current_text` were **63% of all
/// controller operations**, peaking at 11/second, and `idle_watch_active_queue_head`
/// plus `current_transition_for_idle_queue` accounted for 56% of them. Each one
/// materializes the whole document (90-128 KB here), SHA-256s it, holds the
/// document's relay-hub lock while doing so, and writes an `ops.log` line — every
/// 500 ms, per attached document, whether or not anything changed.
///
/// The revision is read *before* the text on a miss, so a document that changes
/// between the two reads stores the older revision and simply misses again next
/// tick. Storing the revision observed after the text could pair a new revision
/// with stale text, which is the one ordering that would be wrong.
#[derive(Clone)]
struct MemoizedQueueHead {
    revision: agent_doc_crdt_relay_io::CurrentRevision,
    claims: agent_doc_queue_io::queue_claim::QueueClaimSnapshot,
    content: std::sync::Arc<str>,
    observation: QueueHeadObservation,
}

static IDLE_WATCH_QUEUE_HEAD_BY_REVISION: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<std::path::PathBuf, MemoizedQueueHead>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// The memoized observation for `canonical`, if `revision` still matches.
fn memoized_queue_head(
    canonical: &Path,
    revision: &agent_doc_crdt_relay_io::CurrentRevision,
    claims: &agent_doc_queue_io::queue_claim::QueueClaimSnapshot,
) -> Option<QueueHeadObservation> {
    let mut cache = IDLE_WATCH_QUEUE_HEAD_BY_REVISION.lock();
    let cached = cache
        .get_mut(canonical)
        .filter(|cached| &cached.revision == revision)?;
    if &cached.claims != claims {
        let QueueHeadObservation::Observed { transition, .. } = cached.observation else {
            return None;
        };
        cached.observation = QueueHeadObservation::Observed {
            head: supervisor_drainable_head_from_snapshot(canonical, &cached.content, claims),
            transition,
        };
        cached.claims = claims.clone();
    }
    Some(cached.observation.clone())
}

fn memoize_queue_head(
    canonical: &Path,
    revision: Option<agent_doc_crdt_relay_io::CurrentRevision>,
    claims: Option<agent_doc_queue_io::queue_claim::QueueClaimSnapshot>,
    content: String,
    observation: &QueueHeadObservation,
) {
    let (Some(revision), Some(claims)) = (revision, claims) else {
        // No cheap revision to key on: drop any stale entry rather than let a
        // later probe match against authorities this observation never had.
        IDLE_WATCH_QUEUE_HEAD_BY_REVISION.lock().remove(canonical);
        return;
    };
    IDLE_WATCH_QUEUE_HEAD_BY_REVISION.lock().insert(
        canonical.to_path_buf(),
        MemoizedQueueHead {
            revision,
            claims,
            content: content.into(),
            observation: observation.clone(),
        },
    );
}

fn show_pane_message(
    pane: &str,
    delay: &str,
    message: &str,
) -> Result<(), agent_doc_tmux_io::TmuxIoError> {
    let runner = agent_doc_tmux_io::ProcessTmuxRunner::default_binary();
    agent_doc_tmux_io::show_message(&runner, pane, delay, message)
}

/// `#fbwire` / `#fullboundary` Phase 2 — bounded timeout for the inter-queue-item
/// convergence gate. While the prior turn has not proven a quiescent close
/// (committed + editor buffer converged to HEAD + IPC inflight drained + actor
/// idle) the supervisor defers the next dispatch; once this much wall-clock has
/// elapsed at the gate (editor IPC wedged — exactly the `inflight=5` /
/// `send_failed` state) the boundary fails closed and records a loud playback
/// artifact. The idle-watch polls every 500ms (`AUTO_TRIGGER_POLL_INTERVAL`), so
/// this is ~60 ticks.
const CONVERGENCE_GATE_TIMEOUT_MS: u64 = 30_000;

/// `#idlewatchctrlbackoff`: once the project controller is observed degraded
/// (its CRDT-model read RPCs time out), the idle-queue watch reads the queue
/// head from disk for this long before probing the controller again. Long
/// enough to let a saturated controller recover, short enough to keep
/// queue-drain readiness prompt (~one probe per window per document).
/// Holder contention, a route-owned lifecycle still awaiting delivery, and a
/// controller-response timeout do not use this window. Those retry through
/// `reconcile_tight_loop`.
const IDLE_WATCH_CONTROLLER_BACKOFF: std::time::Duration = std::time::Duration::from_secs(30);
/// A quiescent session keeps the cheap installed-binary probe at 500ms, but
/// bounds pane inspection and reconciliation to this interval. A stable blocked
/// queue head is quiescent too: retrying the same controller/model projection
/// twice a second cannot make it dispatchable.
const IDLE_WATCH_QUIESCENT_MAINTENANCE_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(5);

fn notify_open_cycle_live_turn_commit(path: &Path) {
    if let Err(error) =
        agent_doc_controller_io::project_controller::notify_live_turn_clean_commit(path)
    {
        agent_doc_ops_log_io::log_op(
            path,
            &format!(
                "live_turn_clean_commit_notify_failed file={} error={}",
                path.display(),
                format!("{error:#}").replace(['\n', '\r'], " | "),
            ),
        );
    }
}
/// Periodically re-observe the compact authoritative revision as a fail-safe
/// against missed external signals. An unchanged identity must not fan this
/// source check into full queue/frontmatter/pane projection work.
const IDLE_WATCH_SAFETY_REVISION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
const IDLE_WATCH_ZOMBIE_REAP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
const DOCUMENT_DELIVERY_WAKE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);
/// Queue/Todo repair is heavier than observing a delivery edge and may publish
/// a retained CAS. Give operator typing a real quiet window; every new edge
/// moves this deadline forward, so edits coalesce instead of racing repair.
const QUEUE_PROJECTION_SELF_HEAL_QUIET: std::time::Duration = std::time::Duration::from_secs(2);

/// Retain the self-heal and schedule its next attempt. A tight reconcile
/// error retries in tens to a few hundred milliseconds and may pull
/// `not_before` earlier than a document-wide typing quiet. Anything else,
/// including a degraded controller, keeps `degraded_backoff`.
fn defer_queue_projection_self_heal(
    schedule: &mut crate::idle_watch_schedules::QueueProjectionSelfHealSchedule,
    attempt: &crate::idle_watch_schedules::ScheduleAttempt,
    error: &str,
    now: std::time::Instant,
    not_before: &mut std::time::Instant,
    retry_at: &mut Option<std::time::Instant>,
) -> u128 {
    let timing = agent_doc_controller_io::reconcile_tight_loop::self_heal_defer_timing(
        now,
        *not_before,
        error,
        IDLE_WATCH_CONTROLLER_BACKOFF,
    );
    schedule.defer(attempt, error, timing.delay, now);
    *not_before = timing.not_before;
    *retry_at = timing.retry_at;
    timing.delay.as_millis()
}

fn idle_watch_poll_delay(retry_at: Option<std::time::Instant>) -> std::time::Duration {
    agent_doc_controller_io::reconcile_tight_loop::reconcile_poll_delay(
        std::time::Instant::now(),
        retry_at,
        AUTO_TRIGGER_POLL_INTERVAL,
    )
}

#[derive(Debug, Default)]
struct AgentChangeFrontmatterRefresh {
    revision: Option<String>,
    initialized: bool,
}

impl AgentChangeFrontmatterRefresh {
    fn due(&self, revision: Option<&str>) -> bool {
        !self.initialized || self.revision.as_deref() != revision
    }

    fn record(&mut self, revision: Option<&str>) {
        self.revision = revision.map(str::to_owned);
        self.initialized = true;
    }
}

/// Compact identity for project configuration that can change the effective
/// frontmatter without changing the session document revision. Metadata keeps
/// the idle path cheap while covering atomic replacements and edits to every
/// inherited ancestor project.
fn project_configuration_revision(file: &Path) -> String {
    let Some(nearest_root) = agent_doc_project_config_io::project_root_for_doc(file) else {
        return "no-project".to_string();
    };
    let mut evidence = String::new();
    for root in agent_doc_fs::ancestors_within_root_ceiling(&nearest_root) {
        for name in ["config.toml", "project.md"] {
            let path = root.join(".agent-doc").join(name);
            evidence.push_str(path.to_string_lossy().as_ref());
            match std::fs::metadata(&path) {
                Ok(metadata) => {
                    evidence.push(':');
                    evidence.push_str(&metadata.len().to_string());
                    if let Ok(modified) = metadata.modified()
                        && let Ok(elapsed) = modified.duration_since(std::time::UNIX_EPOCH)
                    {
                        evidence.push(':');
                        evidence.push_str(&elapsed.as_nanos().to_string());
                    }
                }
                Err(_) => evidence.push_str(":missing"),
            }
            evidence.push('\n');
        }
    }
    agent_doc_hash::content_hash(&evidence)
}

/// A hold without a wake edge can require a fresh observation on an otherwise
/// quiescent tick.
fn idle_watch_revision_observation_due(
    delivery_edge_pending: bool,
    skip_reprobe_due: bool,
    last_safety_revision_observation: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    delivery_edge_pending
        || skip_reprobe_due
        || last_safety_revision_observation
            .is_none_or(|last| now.duration_since(last) >= IDLE_WATCH_SAFETY_REVISION_INTERVAL)
}

/// A controller revision that identifies the document text, for the re-exec
/// preflight memo. `None` when the controller cannot
/// name one: detached (disk is the authority), no replica, or a controller that
/// predates `text_revision` (its state vector alone misses a late tombstone).
fn reexec_document_revision(file: &Path) -> Option<agent_doc_crdt_relay_io::CurrentRevision> {
    text_identifying_revision(
        agent_doc_controller_io::project_controller::revision_via_controller_model_read_for_doc(
            file,
            "idle_watch_supervisor_reexec_preflight_revision",
        )
        .ok()
        .flatten(),
    )
}

fn text_identifying_revision(
    revision: Option<agent_doc_crdt_relay_io::CurrentRevision>,
) -> Option<agent_doc_crdt_relay_io::CurrentRevision> {
    revision.filter(|revision| {
        matches!(
            revision,
            agent_doc_crdt_relay_io::CurrentRevision::Current { text_revision, .. }
                if *text_revision != 0
        )
    })
}

fn reexec_validation_memo_hit(
    current: Option<&agent_doc_crdt_relay_io::CurrentRevision>,
    validated: Option<&agent_doc_crdt_relay_io::CurrentRevision>,
) -> bool {
    current.is_some() && current == validated
}

/// A quiescent watch skips the drain when the observed revision is stable.
/// Reconcile anyway while the current hold needs an observation that does not
/// arrive through the document, such as an idle pane or a released edit lease.
fn idle_watch_projection_reconcile_due(
    queue_state_observed: bool,
    delivery_edge_pending: bool,
    revision_changed: bool,
    skip_reprobe_due: bool,
) -> bool {
    !queue_state_observed || delivery_edge_pending || revision_changed || skip_reprobe_due
}

/// `#autoclearbaseline` test seam: while
/// `AGENT_DOC_TEST_HOLD_IDLE_WATCH_QUEUE_OBSERVATION` names a file that does not
/// exist yet, the watch makes no queue observation at all, the way a slow first
/// tick or unavailable editor authority delays it. The live tmux suite uses it
/// to land an item's commit before the watch's first observation by handshake
/// rather than by timing. Unavailable in optimized production builds.
fn idle_watch_queue_observation_held_for_test() -> bool {
    cfg!(debug_assertions)
        && std::env::var_os("AGENT_DOC_TEST_HOLD_IDLE_WATCH_QUEUE_OBSERVATION")
            .is_some_and(|gate| !Path::new(&gate).exists())
}

/// `#clearqueuedciflake` debug-build seam. While
/// `AGENT_DOC_TEST_HOLD_DEFERRED_CLEAR_RECEIPT_PROBE` names a file that EXISTS,
/// the idle watch, having read a waiting deferred clear's dispatch receipts and
/// before deciding on them, writes `<file>.held` (with the tick's sampled
/// `prompt_visible` and `turn_active`) and waits until the test removes
/// `<file>`. The live tmux suite uses it to start a Run Agent Doc turn exactly
/// between the watch's pane sample and its delivery decision, by handshake
/// rather than by load.
/// Bounded and stop-aware; unavailable in optimized production builds.
fn hold_deferred_clear_receipt_probe_for_test(
    stop: &AtomicBool,
    prompt_visible: bool,
    turn_active: bool,
) {
    if !cfg!(debug_assertions) {
        return;
    }
    let Some(gate) = std::env::var_os("AGENT_DOC_TEST_HOLD_DEFERRED_CLEAR_RECEIPT_PROBE")
        .map(PathBuf::from)
        .filter(|gate| gate.exists())
    else {
        return;
    };
    let held = PathBuf::from(format!("{}.held", gate.display()));
    let _ = std::fs::write(
        &held,
        format!("prompt_visible={prompt_visible} turn_active={turn_active}\n"),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while gate.exists() && !stop.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn record_idle_watch_queue_observation_attempt(
    queue_state_observed: &mut bool,
    last_quiescent_maintenance: &mut Option<std::time::Instant>,
    actor_ready: bool,
    urgent_maintenance: bool,
    now: std::time::Instant,
) {
    // Unavailable authority is still a completed, fail-closed observation: it
    // cannot dispatch queue work. Treating it as "never observed" bypassed the
    // quiescent fast path and repeated the entire state/diff pipeline every
    // 500ms while a controller/editor was reattaching. A retained-delivery edge
    // now rearms the attempt immediately; the 60s reconcile covers missed edges.
    *queue_state_observed = true;
    if actor_ready && !urgent_maintenance {
        *last_quiescent_maintenance = Some(now);
    }
}

struct CapturedFinalizeResumeWorker {
    key: agent_doc_repair_command_io::CapturedFinalizeResumeKey,
    /// The Lazily attempt this worker runs; its outcome is recorded against it.
    attempt: crate::idle_watch_schedules::ScheduleAttempt,
    result: std::sync::mpsc::Receiver<agent_doc_repair_command_io::CapturedFinalizeResumeOutcome>,
}

/// One document-local queue projection repair owned by the supervisor.
///
/// The worker is deliberately outside the idle-watch thread: resolving editor
/// authority and landing a retained CAS can wait on a degraded controller, but
/// that must never stop stale-binary recycle, turn observation, or operator
/// input. A supervisor owns at most one worker, so a changed document creates
/// one repair edge instead of a retry storm.
struct QueueProjectionSelfHealWorker {
    /// The Lazily attempt this worker runs; its outcome is recorded against it.
    attempt: crate::idle_watch_schedules::ScheduleAttempt,
    result: std::sync::mpsc::Receiver<anyhow::Result<QueueProjectionSelfHealWorkerOutcome>>,
    cancel: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for QueueProjectionSelfHealWorker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct IdleQueueProjectionSelfHealEffects {
    cancel: Arc<AtomicBool>,
}

struct IdleQueueLifecycleEffects {
    cancel: Arc<AtomicBool>,
}

impl IdleQueueProjectionSelfHealEffects {
    fn ensure_active(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.cancel.load(Ordering::Acquire),
            "queue projection self-heal cancelled before mutation"
        );
        Ok(())
    }
}

impl IdleQueueLifecycleEffects {
    fn ensure_active(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.cancel.load(Ordering::Acquire),
            "queue lifecycle self-heal cancelled before mutation"
        );
        Ok(())
    }
}

impl agent_doc_queue_io::queue_cmd::QueueRuntimeProjectionEffects
    for IdleQueueProjectionSelfHealEffects
{
    /// Claim-marker projection CAS-es against the relay canonical. A retained
    /// read-through is not that canonical (`#claimprojectionretry`).
    fn current_document_content(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        self.ensure_active()?;
        agent_doc_document_realtime_io::resolve_queue_command_document_content(file, source)
    }

    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        self.ensure_active()?;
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

    fn converge_document_or_disk_for_generation(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
        generation: u64,
    ) -> anyhow::Result<bool> {
        self.ensure_active()?;
        let applied = matches!(
            agent_doc_controller_io::project_controller::converge_queue_projection_for_generation(
                file,
                target_content,
                source_content,
                reason,
                generation,
                agent_doc_controller_io::project_controller::QueueProjectionWriter::BackgroundSelfHeal,
            )?,
            agent_doc_controller_io::project_controller::QueueProjectionGenerationWriteOutcome::Applied
        );
        if applied {
            agent_doc_document_realtime_io::invalidate_current_document_projection(file);
        }
        Ok(applied)
    }
}

impl agent_doc_queue_io::queue_cmd::QueueCommandEffects for IdleQueueLifecycleEffects {
    /// Same document read as the CLI queue writers (`#composefault`,
    /// `#claimprojectionretry`).
    fn current_document_content(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        self.ensure_active()?;
        agent_doc_document_realtime_io::resolve_queue_command_document_content(file, source)
    }

    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        self.ensure_active()?;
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
    ) -> anyhow::Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        anyhow::bail!("route self-heal does not consume a free-text head by count")
    }

    fn consume_free_text_queue_prompts_with_outcome(
        &self,
        _file: &Path,
        _count: usize,
        _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        anyhow::bail!("route self-heal does not consume a free-text head by count")
    }

    fn strike_orphan_id_backed_queue_head(
        &self,
        _file: &Path,
        _id: &str,
        _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<bool> {
        anyhow::bail!("route self-heal does not strike an orphan head")
    }

    fn acknowledge_open_id_backed_queue_head(
        &self,
        file: &Path,
        id: &str,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<bool> {
        self.acknowledge_open_id_backed_queue_head_for_attempt(file, id, None, apply_guard)
    }

    fn acknowledge_open_id_backed_queue_head_for_attempt(
        &self,
        file: &Path,
        id: &str,
        attempt: Option<&agent_doc_document::queue_projection::QueueOwnerProjection>,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<bool> {
        self.ensure_active()?;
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
    ) -> anyhow::Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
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
    ) -> anyhow::Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        self.ensure_active()?;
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
    ) -> anyhow::Result<usize> {
        anyhow::bail!("route self-heal does not prune noise heads")
    }
}

/// Publish new document evidence to captured-finalize recovery, retire any
/// operator gate, and preempt a retry deadline derived from the previous
/// document state.
///
/// Both the closeout state plane and the retained-delivery plane can make a
/// previously deferred capture safe to resume. They must feed the same trigger:
/// delivery convergence without a cycle-phase change is still a real state edge.
fn observe_captured_finalize_document_edge(
    triggers: &CapturedFinalizeResumeTriggers,
    resume: &mut crate::idle_watch_schedules::CapturedFinalizeResumeSchedule,
    now: std::time::Instant,
) -> bool {
    triggers.observe_state_edge();
    // The document edge itself owns the next attempt. This also preempts a
    // live-owner lease deadline: an exact retained-delivery wake can authorize
    // captured-finalize handoff before that lease expires, so the deadline was
    // derived from evidence that is no longer current. Publishing a timed retry
    // on top of the state edge would turn one transition into two effects.
    resume.observe_document_edge(now)
}

struct CapturedFinalizeResumeSignalWatch {
    result: std::sync::mpsc::Receiver<()>,
}

struct DocumentDeliverySignalWatch {
    result: std::sync::mpsc::Receiver<()>,
    latest: Arc<std::sync::Mutex<Option<DocumentDeliverySignal>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DocumentDeliverySignal {
    cursor: agent_doc_controller_io::project_controller::ControllerStatePlaneCursor,
}

#[derive(Debug)]
struct QueueProjectionSelfHealWorkerOutcome {
    projection: agent_doc_queue_io::queue_cmd::QueueRuntimeProjectionOnceOutcome,
    request: agent_doc_queue::queue_repair_generation::QueueProjectionRepairRequest,
    mechanical_closeouts: usize,
    retained_projection_settled: bool,
    head_converged: bool,
    /// Controller delivery frontier observed after the projection attempt
    /// returned. A superseded attempt owns every delivery edge through this
    /// cursor; only a strictly newer edge may re-arm repair.
    terminal_delivery_cursor:
        Option<agent_doc_controller_io::project_controller::ControllerStatePlaneCursor>,
}

/// Settle the document lifecycle work that used to depend on a successful Stop
/// hook. The supervisor invokes this from its single-flight queue repair worker,
/// so a skipped, crashed, malformed, or harness-timed-out Stop cannot strand a
/// captured response or leave a mechanically-complete row reported forever.
fn reconcile_queue_lifecycle_without_stop(
    effects: &IdleQueueLifecycleEffects,
    file: &Path,
) -> anyhow::Result<(usize, bool, bool)> {
    effects.ensure_active()?;
    let mut retained_projection_settled =
        agent_doc_document_realtime_io::settle_retained_non_capture_projection_through_authority(
            file,
            "route_owned_queue_lifecycle_reconcile_pre_closeout",
        )?;
    if let Some(pending) = agent_doc_document_realtime_io::pending_document_write(file) {
        anyhow::bail!(
            "route-owned queue lifecycle remains in progress: retained projection {} ({}) is awaiting authority delivery; the supervisor will resume on the next delivery edge",
            pending.intent_id,
            format_args!("{:?}", pending.source),
        );
    }

    effects.ensure_active()?;
    let pass = agent_doc_queue_io::reported_closeout_exec::close_mechanical_reported_attempts(
        effects, file,
    )?;
    let mechanical_closeouts = pass
        .outcomes
        .iter()
        .filter(|outcome| outcome.closed())
        .count();
    if pass.document_changed || mechanical_closeouts > 0 {
        agent_doc_document_realtime_io::invalidate_current_document_projection(file);
        retained_projection_settled |= agent_doc_document_realtime_io::settle_retained_non_capture_projection_through_authority(
            file,
            "route_owned_queue_lifecycle_reconcile_post_closeout",
        )?;
    }
    if let Some(pending) = agent_doc_document_realtime_io::pending_document_write(file) {
        anyhow::bail!(
            "route-owned queue lifecycle remains in progress after mechanical closeout: retained projection {} ({}) is awaiting authority delivery; the supervisor will resume on the next delivery edge",
            pending.intent_id,
            format_args!("{:?}", pending.source),
        );
    }
    // The response/strike transition is not complete merely because editor and
    // disk agree. Use the normal document-scoped commit boundary so HEAD is the
    // durable third authority. `commit` durably records a deferred commit when
    // editor delivery is still converging, so an interrupted worker does not
    // have to recapture or duplicate this closeout on its next wake.
    //
    // `#closedcyclefeedbackcommit`: after that commit, a later completion cell
    // or queue-response record can still reach disk with this pass reporting
    // no closeout and no retained intent. That feedback is already attested.
    // Commit it. A pass that already changed the document uses the same commit.
    let attested_feedback_pending =
        if pass.document_changed || mechanical_closeouts > 0 || retained_projection_settled {
            false
        } else {
            agent_doc_commit_io::attested_queue_feedback_ahead_of_head(file)?
        };
    let head_converged = if pass.document_changed
        || mechanical_closeouts > 0
        || retained_projection_settled
        || attested_feedback_pending
    {
        effects.ensure_active()?;
        agent_doc_commit_io::commit(file)?
    } else {
        false
    };
    Ok((
        mechanical_closeouts,
        retained_projection_settled,
        head_converged,
    ))
}

fn document_delivery_signal_is_newer_than(
    signal: &DocumentDeliverySignal,
    terminal: agent_doc_controller_io::project_controller::ControllerStatePlaneCursor,
) -> bool {
    signal.cursor.controller_generation > terminal.controller_generation
        || (signal.cursor.controller_generation == terminal.controller_generation
            && signal.cursor.plane_version > terminal.plane_version)
}

#[derive(Debug, Default)]
struct DocumentDeliveryWakeDebounce {
    last_edge: Option<std::time::Instant>,
}

impl DocumentDeliveryWakeDebounce {
    fn observe_edge(&mut self, now: std::time::Instant) {
        self.last_edge = Some(now);
    }

    fn take_ready(&mut self, now: std::time::Instant) -> bool {
        if self
            .last_edge
            .is_some_and(|edge| now.duration_since(edge) >= DOCUMENT_DELIVERY_WAKE_DEBOUNCE)
        {
            self.last_edge = None;
            return true;
        }
        false
    }
}

/// Prevent an active go-mode queue from dispatching an item while the operator
/// is still typing it. Lazily delivery convergence proves that the latest CRDT
/// delta reached the editor; it does not prove that the operator finished the
/// next delta. The head itself must therefore remain unchanged for the
/// document's configured settle interval before pane injection is eligible.
#[derive(Debug, Default)]
struct QueueHeadDispatchSettle {
    head: Option<String>,
    stable_since: Option<std::time::Instant>,
}

impl QueueHeadDispatchSettle {
    fn observe(
        &mut self,
        head: Option<&str>,
        now: std::time::Instant,
        settle: std::time::Duration,
    ) -> bool {
        let Some(head) = head else {
            self.head = None;
            self.stable_since = None;
            return false;
        };
        if self.head.as_deref() != Some(head) {
            self.head = Some(head.to_string());
            self.stable_since = Some(now);
            return settle.is_zero();
        }
        self.stable_since
            .is_some_and(|since| now.duration_since(since) >= settle)
    }
}

fn spawn_document_delivery_signal_watch(
    file: PathBuf,
    stop: Arc<AtomicBool>,
) -> std::io::Result<DocumentDeliverySignalWatch> {
    // Capacity one is deliberate: a burst of keystrokes is one invalidation,
    // not a durable queue of redundant reconcile effects.
    let (send, result) = std::sync::mpsc::sync_channel(1);
    let latest = Arc::new(std::sync::Mutex::new(None));
    let publish_latest = Arc::clone(&latest);
    std::thread::Builder::new()
        .name("doc-deliv-sig".into())
        .spawn(move || {
            let mut cursor = None;
            while !stop.load(Ordering::Relaxed) {
                match agent_doc_controller_io::project_controller::subscribe_document_delivery_wakes_for_file(
                    &file,
                    cursor,
                    std::time::Duration::from_secs(30),
                ) {
                    Ok(subscription) => {
                        cursor = Some(
                            agent_doc_controller_io::project_controller::ControllerStatePlaneCursor {
                                controller_generation: subscription.controller_generation,
                                plane_version: subscription.latest_version,
                            },
                        );
                        if subscription.changed {
                            *publish_latest.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                Some(DocumentDeliverySignal {
                                    cursor: agent_doc_controller_io::project_controller::ControllerStatePlaneCursor {
                                        controller_generation: subscription.controller_generation,
                                        plane_version: subscription.latest_version,
                                    },
                                });
                            match send.try_send(()) {
                                Ok(()) | Err(std::sync::mpsc::TrySendError::Full(())) => {}
                                Err(std::sync::mpsc::TrySendError::Disconnected(())) => return,
                            }
                        }
                    }
                    Err(_) => {
                        // A transport failure is not a document change. The
                        // periodic full reconcile remains the covering fallback.
                        if !sleep_with_stop(&stop, std::time::Duration::from_secs(2)) {
                            return;
                        }
                    }
                }
            }
        })?;
    Ok(DocumentDeliverySignalWatch { result, latest })
}

/// `#idleclearrestart`: park on the controller's queued-operator-clear edge for
/// this document. Recording a deferred clear changes no document revision and
/// moves no actor, so a Ready, quiescent watch never re-derived it: the clear
/// queued behind a route-dispatched or abandoned turn waited for an unrelated
/// document edit. The edge only re-arms one reconcile; once the watch observes
/// the deferral it holds every tick urgent until delivery or retirement.
fn spawn_operator_clear_signal_watch(
    file: PathBuf,
    stop: Arc<AtomicBool>,
) -> std::io::Result<DocumentDeliverySignalWatch> {
    let (send, result) = std::sync::mpsc::sync_channel(1);
    let latest = Arc::new(std::sync::Mutex::new(None));
    std::thread::Builder::new()
        .name("op-clear-sig".into())
        .spawn(move || {
            let mut cursor = None;
            while !stop.load(Ordering::Relaxed) {
                match agent_doc_controller_io::project_controller::subscribe_operator_clear_wakes_for_file(
                    &file,
                    cursor,
                    std::time::Duration::from_secs(30),
                ) {
                    Ok(subscription) => {
                        cursor = Some(
                            agent_doc_controller_io::project_controller::ControllerStatePlaneCursor {
                                controller_generation: subscription.controller_generation,
                                plane_version: subscription.latest_version,
                            },
                        );
                        if subscription.changed {
                            match send.try_send(()) {
                                Ok(()) | Err(std::sync::mpsc::TrySendError::Full(())) => {}
                                Err(std::sync::mpsc::TrySendError::Disconnected(())) => return,
                            }
                        }
                    }
                    Err(_) => {
                        // A transport failure is not a queued clear. The
                        // watch's actor/document edges remain the fallback.
                        if !sleep_with_stop(&stop, std::time::Duration::from_secs(2)) {
                            return;
                        }
                    }
                }
            }
        })?;
    Ok(DocumentDeliverySignalWatch { result, latest })
}

fn spawn_captured_finalize_resume_signal_watch(
    file: PathBuf,
    stop: Arc<AtomicBool>,
) -> std::io::Result<CapturedFinalizeResumeSignalWatch> {
    let document_hash = agent_doc_hash::document_id_for_path(&file);
    let (send, result) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("captured-finalize-signal".into())
        .spawn(move || {
            let mut cursor = None;
            while !stop.load(Ordering::Relaxed) {
                match agent_doc_controller_io::project_controller::subscribe_captured_finalize_wakes_for_file(
                    &file,
                    cursor,
                    std::time::Duration::from_secs(30),
                ) {
                    Ok(subscription) => {
                        cursor = Some(
                            agent_doc_controller_io::project_controller::ControllerStatePlaneCursor {
                                controller_generation: subscription.controller_generation,
                                plane_version: subscription.latest_version,
                            },
                        );
                        if subscription
                            .wakes
                            .iter()
                            .any(|wake| wake.document_hash == document_hash)
                            && send.send(()).is_err()
                        {
                            return;
                        }
                    }
                    Err(_) => {
                        // Reconnect is an effect failure, not document-state
                        // convergence. Back off the transport without invoking
                        // finalize/session-check.
                        if !sleep_with_stop(&stop, std::time::Duration::from_secs(2)) {
                            return;
                        }
                    }
                }
            }
        })?;
    Ok(CapturedFinalizeResumeSignalWatch { result })
}

fn spawn_captured_finalize_resume_worker(
    file: PathBuf,
    key: agent_doc_repair_command_io::CapturedFinalizeResumeKey,
    attempt: crate::idle_watch_schedules::ScheduleAttempt,
) -> std::io::Result<CapturedFinalizeResumeWorker> {
    let (send, result) = std::sync::mpsc::channel();
    let worker_key = key.clone();
    std::thread::Builder::new()
        .name("captured-finalize-resume".into())
        .spawn(move || {
            let outcome = agent_doc_repair_command_io::resume_captured_finalize(&file, &worker_key);
            let _ = send.send(outcome);
        })?;
    Ok(CapturedFinalizeResumeWorker {
        key,
        attempt,
        result,
    })
}

fn spawn_queue_projection_self_heal_worker(
    file: PathBuf,
    request: agent_doc_queue::queue_repair_generation::QueueProjectionRepairRequest,
    attempt: crate::idle_watch_schedules::ScheduleAttempt,
) -> std::io::Result<QueueProjectionSelfHealWorker> {
    let (send, result) = std::sync::mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let thread = std::thread::Builder::new()
        .name("queue-projection-self-heal".into())
        .spawn(move || {
            let projection_cancel = Arc::clone(&worker_cancel);
            let lifecycle_effects = IdleQueueLifecycleEffects {
                cancel: Arc::clone(&worker_cancel),
            };
            let projection_effects = IdleQueueProjectionSelfHealEffects {
                cancel: worker_cancel,
            };
            let run = reconcile_queue_lifecycle_without_stop(&lifecycle_effects, &file).and_then(
                |(mechanical_closeouts, retained_projection_settled, head_converged)| {
                agent_doc_queue_io::queue_cmd::project_background_self_heal_runtime_state_once_for_generation_with_effects(
                    &projection_effects,
                    &file,
                    request.generation,
                )
                .map(|projection| {
                    (
                        projection,
                        mechanical_closeouts,
                        retained_projection_settled,
                        head_converged,
                    )
                })
            });
            let outcome = run.map(|(
                projection,
                mechanical_closeouts,
                retained_projection_settled,
                head_converged,
            )| {
                let terminal_delivery_cursor = matches!(
                    projection,
                    agent_doc_queue_io::queue_cmd::QueueRuntimeProjectionOnceOutcome::Superseded
                )
                .then(|| loop {
                    match agent_doc_controller_io::project_controller::subscribe_document_delivery_wakes_for_file(
                            &file,
                            None,
                            std::time::Duration::ZERO,
                        ) {
                        Ok(subscription) => {
                            break Some(agent_doc_controller_io::project_controller::ControllerStatePlaneCursor {
                                controller_generation: subscription.controller_generation,
                                plane_version: subscription.latest_version,
                            });
                        }
                        Err(_) if projection_cancel.load(Ordering::Relaxed) => break None,
                        Err(_) => std::thread::sleep(std::time::Duration::from_secs(1)),
                    }
                })
                .flatten();
                QueueProjectionSelfHealWorkerOutcome {
                    projection,
                    request,
                    mechanical_closeouts,
                    retained_projection_settled,
                    head_converged,
                    terminal_delivery_cursor,
                }
            });
            let _ = send.send(outcome);
        })?;
    Ok(QueueProjectionSelfHealWorker {
        attempt,
        result,
        cancel,
        thread: Some(thread),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapturedFinalizePresence {
    Unknown,
    Absent,
    Present,
}

fn queue_projection_self_heal_can_start(
    due: bool,
    retry_ready: bool,
    quiet_ready: bool,
    captured_finalize_presence: CapturedFinalizePresence,
) -> bool {
    due && retry_ready
        && quiet_ready
        && captured_finalize_presence == CapturedFinalizePresence::Absent
}

/// `#sdkclearwedge`: has the deferred clear's target pane already started an
/// empty conversation (a `SessionStart` clear/startup receipt) after the clear
/// was deferred?
fn deferred_clear_satisfied_by_harness(
    path: &Path,
    projection: &agent_doc_state_backbone::QueueContextClearProjection,
) -> bool {
    agent_doc_turn_status_io::last_harness_turn_end_for_pane_for_file(path, &projection.target)
        .is_some_and(|receipt| {
            agent_doc_turn::turn_status::harness_receipt_satisfies_deferred_clear(
                &receipt.reason,
                receipt.ended_at,
                projection.marked_secs,
            )
        })
}

/// The pre-`#bgclearpolicy` background resets — `[clean-session]` /
/// `[focused-cycle]` head tags and Codex accretion/threshold reasons — stay
/// off: they fired from head tags whether or not an item had completed, typed
/// `/clear` into Codex mid-task, and re-armed every tick (`45ff25f994`). Queue
/// auto-clear ([`queue_auto_clear_boundary`]) replaces them with one clear per
/// completed item, delivered per harness.
fn supervisor_background_context_clear_enabled() -> bool {
    false
}

fn context_clear_projection_source_allows_supervisor_action(
    projection: &agent_doc_state_backbone::QueueContextClearProjection,
) -> bool {
    matches!(
        projection.source.as_deref(),
        Some(
            CONTEXT_CLEAR_SOURCE_OPERATOR_DEFERRED
                | CONTEXT_CLEAR_SOURCE_OPERATOR_LIVE_TURN_DEFERRED
                | CONTEXT_CLEAR_SOURCE_QUEUE_SLASH
                | agent_doc_queue::queue_auto_clear::QUEUE_AUTO_CLEAR_SOURCE
        )
    )
}

/// `#bgclearpolicy`: the document's latest cycle as `(cycle_id, committed)`.
/// `None` when there is no cycle or it cannot be read (fail closed: no clear).
fn queue_auto_clear_latest_cycle(path: &Path) -> Option<(String, bool)> {
    agent_doc_cycle_state_io::load_with_closeout_projection(path)
        .ok()
        .flatten()
        .map(|state| {
            (
                state.cycle_id,
                state.phase == agent_doc_turn::CyclePhase::Committed,
            )
        })
}

/// Join the controller-owned handoff with the current cycle and the same
/// routing head that the supervisor observed from authoritative queue text.
fn pending_stop_queue_handoff_epoch(path: &Path, head: &str) -> Option<u64> {
    let projection =
        agent_doc_controller_io::project_controller::queue_drain_stall_continuation_pending_for_file(path)
            .ok()??;
    let (cycle_id, committed) = queue_auto_clear_latest_cycle(path)?;
    let head_sha256 = agent_doc_hash::content_hash(head);
    (committed
        && projection.cycle_id == cycle_id
        && projection.head_sha256.as_deref() == Some(head_sha256.as_str()))
    .then_some(projection.stall_epoch)
}

/// The committed cycle whose captured response explicitly deferred `head`.
///
/// The queue row intentionally remains pending after a scoped `**Deferred:**`
/// marker, so head identity alone cannot distinguish "the dispatched turn is
/// still running" from "that turn finished and requested a continuation".
fn committed_deferred_queue_cycle(path: &Path, head: &str) -> Option<String> {
    let state = agent_doc_cycle_state_io::load_with_closeout_projection(path)
        .ok()
        .flatten()?;
    if state.phase != agent_doc_turn::CyclePhase::Committed {
        return None;
    }
    let capture = agent_doc_cycle_state_io::load_closeout_projection(path)
        .ok()
        .flatten()?
        .captured_response?;
    if capture.cycle_id != state.cycle_id {
        return None;
    }
    // A nested leaf is deferred by a quote of its nest vector (`#nestvector`).
    // The document is optional: a missing read keeps the head-only check.
    let deferred = match std::fs::read_to_string(path) {
        Ok(content) => {
            let _goal_presets = agent_doc_queue_io::goal_terminal_presets_guard(path, &content);
            agent_doc_queue::queue_response::response_defers_queue_head(
                &content,
                &capture.response_body,
                head,
            )
        }
        Err(_) => agent_doc_queue::queue_response::response_defers_free_text_head(
            &capture.response_body,
            head,
        ),
    };
    if !deferred {
        return None;
    }
    Some(state.cycle_id)
}

fn queue_auto_clear_baseline_now(
    path: &Path,
    head: Option<&str>,
) -> agent_doc_queue::queue_auto_clear::QueueAutoClearBaseline {
    let latest = queue_auto_clear_latest_cycle(path);
    agent_doc_queue::queue_auto_clear::QueueAutoClearBaseline::observe(
        latest.as_ref().map(|(cycle_id, committed)| {
            agent_doc_queue::queue_auto_clear::LatestCycle {
                cycle_id,
                committed: *committed,
            }
        }),
        head,
    )
}

/// `#autoclearbaseline`: the queue auto-clear baseline for a harness
/// generation, recorded by the supervisor BEFORE it spawns (or adopts) the
/// child, so no item can be dispatched to — let alone complete in — this
/// context first. The head is read from disk: it is provisional, and the
/// watch's first authoritative observation replaces it unless a cycle has
/// committed by then
/// ([`QueueAutoClearBaseline::refine_with_first_observation`]).
///
/// [`QueueAutoClearBaseline::refine_with_first_observation`]: agent_doc_queue::queue_auto_clear::QueueAutoClearBaseline::refine_with_first_observation
pub(super) fn queue_auto_clear_generation_baseline(
    path: &Path,
) -> agent_doc_queue::queue_auto_clear::QueueAutoClearBaseline {
    let head = agent_doc_fs::read_optional_text(path)
        .ok()
        .flatten()
        .and_then(|content| supervisor_drainable_head(path, &content));
    queue_auto_clear_baseline_now(path, head.as_deref())
}

/// Where a harness generation's queue auto-clear baseline came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QueueAutoClearGenerationBaselineSource {
    /// Recorded now, before the child is spawned or adopted.
    Recorded,
    /// Continued from the outgoing image across a preserved-child `execve`.
    CarriedAcrossReexec,
    /// A handoff arrived but the preserved child did not survive to be
    /// adopted: the new child is a fresh context, so it was recorded instead.
    CarriedDiscardedForFreshChild,
}

impl QueueAutoClearGenerationBaselineSource {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Recorded => "recorded",
            Self::CarriedAcrossReexec => "carried_across_reexec",
            Self::CarriedDiscardedForFreshChild => "carried_discarded_fresh_child",
        }
    }
}

/// `#autoclearbaseline`: the baseline a harness generation's watch starts from.
///
/// The baseline belongs to the harness CONTEXT. An adopted child (the
/// supervisor re-`execve`d itself, `via=execve_preserve_child`) is the same
/// context, so the outgoing image's baseline — refined or not — continues: an
/// item that committed just before the re-exec but was not cleared yet is
/// still unseen in it. Recording a fresh one here would take that item's
/// committed cycle and the next head as already seen, and the next head would
/// be dispatched without its clear. A spawned child is a fresh context and
/// always gets a freshly recorded baseline.
pub(super) fn queue_auto_clear_generation_start(
    path: &Path,
    carried: Option<agent_doc_queue::queue_auto_clear::QueueAutoClearGenerationBaseline>,
    adopting_preserved_child: bool,
) -> (
    agent_doc_queue::queue_auto_clear::QueueAutoClearGenerationBaseline,
    QueueAutoClearGenerationBaselineSource,
) {
    match carried {
        Some(carried) if adopting_preserved_child => (
            carried,
            QueueAutoClearGenerationBaselineSource::CarriedAcrossReexec,
        ),
        carried => (
            agent_doc_queue::queue_auto_clear::QueueAutoClearGenerationBaseline::recorded(
                queue_auto_clear_generation_baseline(path),
            ),
            if carried.is_some() {
                QueueAutoClearGenerationBaselineSource::CarriedDiscardedForFreshChild
            } else {
                QueueAutoClearGenerationBaselineSource::Recorded
            },
        ),
    }
}

/// `#autoclearbaseline`: encode the watch's current baseline for a
/// preserved-child `execve`. `None` (the replacement records a fresh baseline)
/// when there is none or it is too large to pass through the environment.
fn queue_auto_clear_reexec_handoff(
    path: &Path,
    baseline: Option<&agent_doc_queue::queue_auto_clear::QueueAutoClearBaseline>,
    refined: bool,
) -> Option<String> {
    let state = agent_doc_queue::queue_auto_clear::QueueAutoClearGenerationBaseline {
        baseline: baseline?.clone(),
        refined,
    };
    match state.encode_reexec_handoff() {
        Ok(encoded) => Some(encoded),
        Err(len) => {
            agent_doc_ops_log_io::log_op(
                path,
                &format!(
                    "queue_auto_clear_baseline_not_carried file={} reason=handoff_oversize bytes={len} max_bytes={} (#autoclearbaseline)",
                    path.display(),
                    agent_doc_queue::queue_auto_clear::QUEUE_AUTO_CLEAR_REEXEC_HANDOFF_MAX_BYTES,
                ),
            );
            None
        }
    }
}

/// `#autoclearbaseline`: fold the watch's first resolved queue observation into
/// the generation baseline. A cycle that committed in between is kept unseen.
fn refine_queue_auto_clear_generation_baseline(
    path: &Path,
    baseline: agent_doc_queue::queue_auto_clear::QueueAutoClearBaseline,
    head: Option<&str>,
) -> agent_doc_queue::queue_auto_clear::QueueAutoClearBaseline {
    let latest = queue_auto_clear_latest_cycle(path);
    baseline.refine_with_first_observation(
        latest.as_ref().map(|(cycle_id, committed)| {
            agent_doc_queue::queue_auto_clear::LatestCycle {
                cycle_id,
                committed: *committed,
            }
        }),
        head,
    )
}

/// `#bgclearpolicy`: observe the facts for the queue auto-clear decision at a
/// proven idle drain boundary and decide. Reads are ordered cheapest-first and
/// the document/pane are only read once an item has actually completed in this
/// context, so an ordinary idle tick costs one cycle-state read.
fn queue_auto_clear_boundary(
    path: &Path,
    shared: &SupervisorShared,
    harness: &agent_doc_harness::HarnessConfig,
    baseline: &agent_doc_queue::queue_auto_clear::QueueAutoClearBaseline,
    head: &str,
    deferred_same_head_retry: bool,
) -> agent_doc_queue::queue_auto_clear::QueueAutoClearDecision {
    use agent_doc_queue::queue_auto_clear::{
        AutoClearComposer, LatestCycle, QueueAutoClearDecision, QueueAutoClearFacts,
        queue_auto_clear_decision,
    };
    let latest = queue_auto_clear_latest_cycle(path);
    let latest_cycle = latest.as_ref().map(|(cycle_id, committed)| LatestCycle {
        cycle_id,
        committed: *committed,
    });
    let mut facts = QueueAutoClearFacts {
        enabled: true,
        baseline,
        latest_cycle,
        active_head: Some(head),
        deferred_same_head_retry,
        composer: AutoClearComposer::default(),
        exchange_steering_pending: false,
        claims_in_flight: false,
    };
    // Boundary-only skips decide without the document or the pane.
    let preliminary = queue_auto_clear_decision(QueueAutoClearFacts {
        composer: AutoClearComposer {
            observed: true,
            dispatch_ready: true,
            busy: false,
            operator_draft: false,
        },
        ..facts
    });
    if preliminary != QueueAutoClearDecision::Clear {
        return preliminary;
    }
    let Ok(content) = agent_doc_document_realtime_io::try_resolve_current_document_content(
        path,
        "idle_watch_queue_auto_clear",
    ) else {
        // Unreadable document: the marker cannot be checked, so never clear.
        return QueueAutoClearDecision::SkipDisabled;
    };
    facts.enabled = agent_doc_queue::queue_auto_clear::queue_auto_clear_enabled(&content);
    facts.claims_in_flight =
        !agent_doc_queue_io::queue_claim::claimed_items_for_content(path, &content).is_empty();
    facts.exchange_steering_pending =
        agent_doc_session_check_io::midturn_steering::pending_steering_items(path, &content)
            .iter()
            .any(agent_doc_session_check_io::midturn_steering::is_exchange_item);
    if let Some(observation) =
        supervisor_pane_payload_observation(shared, harness.context_clear_command(), harness)
    {
        facts.composer = AutoClearComposer {
            observed: observation.frame_rendered,
            dispatch_ready: observation.dispatch_ready,
            busy: observation.pane_busy,
            operator_draft: agent_doc_harness::pane_composer_draft_at_cursor(
                harness,
                &observation.content,
                observation.cursor_y,
            )
            .is_some(),
        };
    }
    queue_auto_clear_decision(facts)
}

/// `#bgclearpolicy`: what the auto-clear delivery did to the harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QueueAutoClearEffect {
    /// The harness-native clear was typed into the live child.
    Typed,
    /// Typing the clear failed; nothing is retried (one attempt per boundary).
    TypeFailed(&'static str),
    /// The watch was stopped while delivering.
    Cancelled,
    /// A supervised fresh restart was requested (Codex).
    RestartRequested,
    RestartFailed(String),
}

impl QueueAutoClearEffect {
    fn result_label(&self) -> String {
        match self {
            Self::Typed => "sent".to_string(),
            Self::TypeFailed(outcome) => format!("send_failed:{outcome}"),
            Self::Cancelled => "cancelled".to_string(),
            Self::RestartRequested => "restart_requested".to_string(),
            Self::RestartFailed(err) => format!("restart_failed:{err:?}"),
        }
    }
}

/// `#bgclearpolicy`: reset the harness context the way the harness supports
/// without losing work: Claude Code and OpenCode get their native clear typed
/// into the SAME live process (background agents and shells survive, exactly
/// like an idle operator Clear, `#idleclearrestart`); Codex, whose `/clear`
/// exits the process, and Grok, whose `/clear` is an alias of `/new` and starts
/// a second live session in the same process (`#grokclearfork`), each get a
/// supervised fresh restart whose relaunch re-triggers the document. Codex and
/// Grok are never typed `/clear` — the Codex type was the June failure
/// (`'/clear' is disabled while a task is in progress`), and the Grok type left
/// two live conversations on one document.
pub(crate) fn deliver_queue_auto_clear_effect(
    shared: &SupervisorShared,
    stop: &AtomicBool,
    harness: &agent_doc_harness::HarnessConfig,
) -> (
    agent_doc_queue::queue_auto_clear::QueueAutoClearDelivery,
    QueueAutoClearEffect,
) {
    use agent_doc_queue::queue_auto_clear::QueueAutoClearDelivery;
    let delivery = agent_doc_queue::queue_auto_clear::queue_auto_clear_delivery(
        agent_doc_supervisor::lifecycle::native_clear_keeps_harness_process(&harness.binary),
    );
    let effect = match delivery {
        QueueAutoClearDelivery::TypeNativeClear => {
            match auto_trigger_clear_command(shared, stop, harness.context_clear_command()) {
                AutoTriggerOutcome::Sent => QueueAutoClearEffect::Typed,
                AutoTriggerOutcome::Cancelled => QueueAutoClearEffect::Cancelled,
                outcome => QueueAutoClearEffect::TypeFailed(outcome.as_str()),
            }
        }
        QueueAutoClearDelivery::RestartFresh => {
            match agent_doc_supervisor_io::ipc::request_supervisor_restart(
                shared,
                "fresh".to_string(),
            ) {
                Ok(_) => QueueAutoClearEffect::RestartRequested,
                Err(err) => QueueAutoClearEffect::RestartFailed(err),
            }
        }
    };
    (delivery, effect)
}

/// `#clearqueuedliveturn`: the inputs of a waiting deferred clear's delivery
/// gate ([`agent_doc_queue::queue_preemption::deferred_clear_delivery_ready`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeferredClearWaitGate {
    clear_epoch: u64,
    prompt_visible: bool,
    turn_active: bool,
    dispatch_turn_running: bool,
}

/// `#clearqueuedliveturn`: what delivering a deferred operator clear did.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DeferredOperatorClearEffect {
    /// The harness-native clear was typed into the live child.
    Typed,
    /// A supervised operator-Clear fresh restart was requested (Codex).
    RestartRequested,
    /// The watch was stopped while delivering.
    Cancelled,
    /// Nothing reached the harness; the deferral stays queued.
    Failed(String),
}

impl DeferredOperatorClearEffect {
    fn delivery_label(&self) -> &'static str {
        match self {
            Self::Typed => "native_clear",
            Self::RestartRequested => "restart_fresh",
            Self::Cancelled => "cancelled",
            Self::Failed(_) => "failed",
        }
    }
}

/// `#clearqueuedliveturn`: deliver a deferred operator clear the way an idle
/// operator Clear reaches the same harness (`#idleclearrestart`): typed into
/// the live child when its native clear keeps the one conversation, otherwise
/// a supervised fresh restart tagged as operator-Clear provenance, so the
/// relaunch re-triggers the document only when work is pending. That restart
/// covers Codex, whose `/clear` exits the process (`#clear-ready-restart`), and
/// Grok, whose `/clear` forks a second live session (`#grokclearfork`). Typing
/// `/clear` into Codex here raced Codex's own exit; typing it into Grok left
/// the previous conversation running.
fn deliver_deferred_operator_clear(
    shared: &SupervisorShared,
    stop: &AtomicBool,
    harness: &agent_doc_harness::HarnessConfig,
    clear_cmd: &str,
) -> DeferredOperatorClearEffect {
    if agent_doc_supervisor::lifecycle::native_clear_keeps_harness_process(&harness.binary) {
        return match auto_trigger_clear_command(shared, stop, clear_cmd) {
            AutoTriggerOutcome::Sent => DeferredOperatorClearEffect::Typed,
            AutoTriggerOutcome::Cancelled => DeferredOperatorClearEffect::Cancelled,
            outcome => DeferredOperatorClearEffect::Failed(outcome.as_str().to_string()),
        };
    }
    match agent_doc_supervisor_io::ipc::request_supervisor_restart(
        shared,
        agent_doc_supervisor_io::ipc::RestartIntent::operator_clear_fresh().encode(),
    ) {
        Ok(_) => DeferredOperatorClearEffect::RestartRequested,
        Err(err) => DeferredOperatorClearEffect::Failed(format!("{err:?}")),
    }
}

fn idle_watch_fast_path_can_sleep(
    queue_state_observed: bool,
    actor_ready: bool,
    urgent_maintenance: bool,
    maintenance_due: bool,
) -> bool {
    queue_state_observed && actor_ready && !urgent_maintenance && !maintenance_due
}

fn stale_recycle_reconcile_due(
    awaiting_turn_boundary: bool,
    last_reconcile: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    !awaiting_turn_boundary
        || last_reconcile.is_none_or(|last| {
            now.duration_since(last) >= IDLE_WATCH_QUIESCENT_MAINTENANCE_INTERVAL
        })
}

fn stale_recycle_safe_checkpoint(supervisor_stale: bool, inflight_handlers: u64) -> bool {
    supervisor_stale && inflight_handlers == 0
}

/// Lazy invalidation key for the supervisor's expensive queue-head projection.
#[derive(Debug, Clone, PartialEq, Eq)]
enum IdleWatchDocumentRevision {
    Disk {
        len: u64,
        modified_nanos: u128,
        controller_observation_suppressed: bool,
    },
    Controller(agent_doc_crdt_relay_io::CurrentRevision),
}

fn idle_watch_disk_revision(
    file: &Path,
    controller_observation_suppressed: bool,
) -> Option<IdleWatchDocumentRevision> {
    let metadata = std::fs::metadata(file).ok()?;
    let modified_nanos = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(IdleWatchDocumentRevision::Disk {
        len: metadata.len(),
        modified_nanos,
        controller_observation_suppressed,
    })
}

/// Probe the document's revision, keeping the three outcomes distinct
/// (`#idlerevisionreactive`).
///
/// This used to return `Option<IdleWatchDocumentRevision>`, and every caller read
/// `None` as "changed" — so a controller that could not answer the *cheap* probe
/// was immediately asked several *expensive* ones, every 500ms instead of every
/// 60s. See [`agent_doc_supervisor::idle_revision`] for the full shape.
fn idle_watch_revision_observation(
    file: &Path,
    controller_observation_suppressed: bool,
) -> RevisionObservation {
    fn from_disk(file: &Path, suppressed: bool) -> RevisionObservation {
        match idle_watch_disk_revision(file, suppressed) {
            Some(revision) => RevisionObservation::observed(format!("{revision:?}")),
            // No readable metadata is a real unknown, not a change.
            None => RevisionObservation::Unresolved,
        }
    }

    let editor_attached =
        agent_doc_document_realtime_io::live_editor_endpoint_attached_for_file(file);
    if !editor_attached {
        return from_disk(file, controller_observation_suppressed);
    }
    if controller_observation_suppressed {
        // We deliberately did not ask. That is the cooldown working, so it must
        // not be reported as a change.
        return RevisionObservation::Suppressed;
    }

    match agent_doc_controller_io::project_controller::revision_via_controller_model_read_for_doc(
        file,
        "idle_watch_document_revision",
    ) {
        Ok(Some(agent_doc_crdt_relay_io::CurrentRevision::Detached)) => from_disk(file, false),
        Ok(Some(revision)) => RevisionObservation::observed(format!(
            "{:?}",
            IdleWatchDocumentRevision::Controller(revision)
        )),
        Ok(None) | Err(_) => RevisionObservation::Unresolved,
    }
}

/// `#fbwire` Phase 2 — has the retained editor-delivery projection from the
/// completed queue item settled?
///
/// This deliberately does **not** compare the current document with Git
/// `HEAD`. The operator is allowed to append the next queue item, change queue
/// control, or otherwise advance the live editor immediately after closeout;
/// those facts are input for the next cycle, not evidence that the previous
/// response failed delivery. Only an actually-unsettled retained write blocks
/// the boundary. `Unobserved` remains fail-open here, matching the preflight
/// new-cycle policy so a transport blip cannot wedge the drain.
fn retained_editor_delivery_converged(file: &std::path::Path) -> bool {
    retained_settlement_allows_queue_boundary(
        &agent_doc_document_realtime_io::retained_write_settlement(
            file,
            "idle_watch_queue_boundary",
        ),
    )
}

fn retained_settlement_allows_queue_boundary(
    verdict: &agent_doc_state_backbone::retained_write::SettlementVerdict,
) -> bool {
    !verdict.blocks_new_cycle()
}

/// `#fbwire` Phase 2 — gather the four [`agent_doc_document_realtime::convergence_gate::ConvergenceFacts`]
/// the inter-item dispatch boundary needs from live runtime state. `deferring_since`
/// is the instant the gate FIRST deferred for the current pending dispatch (reset to
/// `None` on every `Dispatch`), so `elapsed_ms` measures only the
/// current boundary's wait. A missing cycle-state file (first drain) or a load error
/// defaults `committed` to `true` so a brand-new drain is never blocked.
fn gather_convergence_facts(
    file: &std::path::Path,
    shared: &SupervisorShared,
    deferring_since: Option<std::time::Instant>,
    timeout_ms: u64,
) -> agent_doc_document_realtime::convergence_gate::ConvergenceFacts {
    let committed = match agent_doc_cycle_state_io::load_with_closeout_projection(file) {
        Ok(Some(state)) => matches!(
            state.phase,
            agent_doc_turn::CyclePhase::Committed | agent_doc_turn::CyclePhase::Abandoned
        ),
        _ => true,
    };
    let elapsed_ms = deferring_since
        .map(|since| since.elapsed().as_millis() as u64)
        .unwrap_or(0);
    agent_doc_document_realtime::convergence_gate::ConvergenceFacts {
        committed,
        editor_converged: retained_editor_delivery_converged(file),
        inflight: agent_doc_ipc_io::inflight_connection_handlers(),
        actor_idle: !actor_state_is_busy_or_starting(shared),
        elapsed_ms,
        timeout_ms,
    }
}

/// Accepted-only delivery is not dispatch proof. A queue continuation starts
/// only when the controller projects a new concrete cycle identity.
fn queue_dispatch_cycle_advanced(
    baseline_cycle_id: Option<&str>,
    current_cycle_id: Option<&str>,
) -> bool {
    current_cycle_id.is_some() && current_cycle_id != baseline_cycle_id
}

/// Outcome of the idle-watch document-transition check.
///
/// `Unresolved` is deliberately distinct from `Pending`: "the document is
/// mid-sync" and "we could not find out" are different facts, and only the first
/// one justifies skipping the drain indefinitely. See
/// [`agent_doc_supervisor::idle_reconcile::unresolved_transition_blocks_dispatch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdleQueueTransition {
    Converged,
    Pending,
    Unresolved,
}

/// A missing editor replica makes queue text unavailable, but it must not also
/// hide the live pane edge that settles an already-delivered context clear.
/// The clear owns no document mutation, so its completion is provable from the
/// dispatch-ready pane without consulting editor or disk text.
fn queue_authority_unavailable_blocks_idle_tick(
    clear_cooldown_active: bool,
    awaiting_clear_settle: bool,
    context_reset_in_flight: bool,
) -> bool {
    !(clear_cooldown_active || awaiting_clear_settle || context_reset_in_flight)
}

impl IdleQueueTransition {
    fn from_converged(delivery_converged: bool) -> Self {
        if delivery_converged {
            Self::Converged
        } else {
            Self::Pending
        }
    }
}

/// `#recycletransitionwedge` — resolve whether a document transition is still in
/// flight, through the CONTROLLER, which is the process that actually owns the
/// CRDT hub.
///
/// This must not use the crdt-relay `current_text` file helpers. Those
/// resolve against `hub_registry()`, a process-local map that only the project
/// controller ever populates (`replica_register` is served by the controller RPC,
/// and the supervisor's IPC protocol explicitly rejects the replica methods). A
/// supervisor asking its own registry can only ever miss, and once durable
/// liveness reports the editor as attached that miss reads as
/// `EditorAttachedMissingReplica` — permanently, for the life of the process.
///
/// That is exactly the wedge this fixes: the local read pinned "pending", the
/// drain skipped every tick with `reason=current_transition_pending`, and because
/// the skip log is one-shot the session went silent with a queue head still owed.
/// Route it the same way `idle_watch_active_queue_head` and
/// `idle_watch_document_revision` already do, and report an unanswerable read as
/// `Unresolved` so the caller can bound it instead of blocking forever.
fn current_transition_for_idle_queue(file: &std::path::Path) -> IdleQueueTransition {
    // `#idlewatchtransitionrevision`: this needs exactly one boolean —
    // `delivery_converged` — and used to obtain it by asking the relay to
    // materialize the whole document, SHA-256 it, and write an `ops.log` line
    // carrying its length and hash, then discard the text (`..`). The compact
    // revision already carries `delivery_converged`, which is what
    // `CurrentRevision` exists for. Second-largest idle-watch read source in the
    // measured window (935 of ~6,300 full-text reads).
    //
    // The two `Current` shapes are deliberately identical here: `live_editors`
    // does not change the transition, only convergence does.
    match agent_doc_controller_io::project_controller::revision_via_controller_model_read_for_doc(
        file,
        "current_transition_for_idle_queue",
    ) {
        Ok(Some(agent_doc_crdt_relay_io::CurrentRevision::Detached)) => {
            IdleQueueTransition::Converged
        }
        Ok(Some(agent_doc_crdt_relay_io::CurrentRevision::Current {
            delivery_converged, ..
        })) => {
            if delivery_converged {
                IdleQueueTransition::Converged
            } else {
                IdleQueueTransition::Pending
            }
        }
        Ok(Some(agent_doc_crdt_relay_io::CurrentRevision::EditorAttachedMissingReplica))
        | Ok(None)
        | Err(_) => IdleQueueTransition::Unresolved,
    }
}

/// Fail-closed single-shot view for callers that have no tick budget to spend
/// (the captured-finalize resume diagnostic). An unresolved read counts as
/// pending here; that path retries on its own cadence and never gates the drain.
fn current_transition_pending_for_idle_queue(file: &std::path::Path) -> bool {
    !matches!(
        current_transition_for_idle_queue(file),
        IdleQueueTransition::Converged
    )
}

/// `#fbwire` / `#fullboundary` Phase 2 - the convergence gate could not be
/// satisfied within `CONVERGENCE_GATE_TIMEOUT_MS` (editor IPC wedged). Persist a
/// replayable [`agent_doc_workflow_io::convergence_playback::ConvergencePlayback`] artifact and
/// emit the ERROR-level `convergence_gate_blocked` ops-log line so a later agent
/// can root-cause the wedge from the logs alone. Best-effort: a failure to persist
/// the artifact is logged (never silently swallowed), but the boundary still fails
/// closed.
fn record_convergence_gate_blocked(
    file: &std::path::Path,
    facts: &agent_doc_document_realtime::convergence_gate::ConvergenceFacts,
    unmet: &[&'static str],
) {
    let state = agent_doc_cycle_state_io::load_with_closeout_projection(file)
        .ok()
        .flatten();
    let cycle_id = state
        .as_ref()
        .map(|s| s.cycle_id.clone())
        .unwrap_or_else(|| "unknown".to_string());
    let run_id = state.as_ref().and_then(|s| s.turn_id.clone());
    let playback = agent_doc_workflow_io::convergence_playback::ConvergencePlayback::new(
        file.display().to_string(),
        cycle_id,
        facts.inflight,
        facts.timeout_ms,
        unmet.iter().map(|s| (*s).to_string()).collect(),
    )
    .with_run_id(run_id)
    .with_state_transitions(vec![
        format!("committed={}", facts.committed),
        format!("editor_converged={}", facts.editor_converged),
        format!("inflight={}", facts.inflight),
        format!("actor_idle={}", facts.actor_idle),
        format!("elapsed_ms={}", facts.elapsed_ms),
        format!("timeout_ms={}", facts.timeout_ms),
    ]);
    match agent_doc_workflow_io::convergence_playback::record_blocked_boundary_with_logger(
        file,
        &playback,
        agent_doc_ops_log_io::log_op,
    ) {
        // `record_blocked_boundary_with_logger` already emits the canonical ERROR-level
        // `convergence_gate_blocked severity=error ... playback=<path>`
        // ops-log line referencing the persisted artifact, so a successful persist
        // needs no additional ops record here (avoid double-logging the wedge).
        Ok(_) => {}
        Err(err) => {
            eprintln!(
                "[agent-doc] warning: failed to persist convergence blocked-boundary playback for {}: {err}",
                file.display()
            );
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "{} severity=error file={} reason=editor_ipc_convergence_boundary_failed action=fail_closed unmet={} inflight={} elapsed_ms={} timeout_ms={} playback=unwritten playback_error={} (#fbwire)",
                    OpsLogEvent::ConvergenceGateBlocked,
                    file.display(),
                    unmet.join(","),
                    facts.inflight,
                    facts.elapsed_ms,
                    facts.timeout_ms,
                    err
                ),
            );
        }
    }
}

/// Press Enter when the owned pane is holding queued steering through a wait.
///
/// Returns the new cooldown instant when a key was sent or the send failed,
/// and the previous instant when this capture was not that stall. A failed
/// send still starts the cooldown so a 500ms poll cannot hammer the pane.
fn release_held_steering_queue(
    file: &Path,
    pane: &str,
    harness: &agent_doc_harness::HarnessConfig,
    last_release: Option<std::time::Instant>,
    session_log: &mut Option<agent_doc_start_io::SessionLog>,
) -> Option<std::time::Instant> {
    let tmux = agent_doc_tmux_io::configured_tmux();
    let capture = match agent_doc_tmux_io::capture_pane_with_ansi(&tmux, pane) {
        Ok(capture) => capture,
        Err(err) => {
            let event = format!(
                "held_queue_enter_release file={} pane={pane} harness={} outcome=capture_failed error={} (#heldqueueenter)",
                file.display(),
                harness.binary,
                err
            );
            log_event(session_log, &event);
            agent_doc_ops_log_io::log_op(file, &event);
            return Some(std::time::Instant::now());
        }
    };
    match agent_doc_supervisor_io::held_queue::release_held_queue_enter(
        &tmux,
        pane,
        &harness.binary,
        &capture,
    ) {
        Ok(Some(reason)) => {
            let event = format!(
                "held_queue_enter_release file={} pane={pane} harness={} outcome=enter reason={reason:?} (#heldqueueenter)",
                file.display(),
                harness.binary,
            );
            log_event(session_log, &event);
            agent_doc_ops_log_io::log_op(file, &event);
            Some(std::time::Instant::now())
        }
        Ok(None) => last_release,
        Err(err) => {
            let event = format!(
                "held_queue_enter_release file={} pane={pane} harness={} outcome=send_failed error={} (#heldqueueenter)",
                file.display(),
                harness.binary,
                err
            );
            log_event(session_log, &event);
            agent_doc_ops_log_io::log_op(file, &event);
            Some(std::time::Instant::now())
        }
    }
}

/// Surface the auto-install status on the owned tmux pane so the long blocking
/// rebuild does not read as a stall (`#supinstallfeedback`). Best-effort: no owned
/// pane (PTY-only) or a tmux failure falls back to stderr. The `Started` phase
/// persists (`-d 0`, until the next message/keypress) so it stays visible for the
/// whole compile; terminal phases use a bounded display time.
fn surface_supervisor_auto_install_status(
    shared: &SupervisorShared,
    phase: SupervisorAutoInstallPhase,
) {
    let message = supervisor_auto_install_pane_message(phase);
    let Some(pane) = shared.inject_pane.as_deref() else {
        eprintln!("{message}");
        return;
    };
    let delay = if matches!(phase, SupervisorAutoInstallPhase::Started) {
        "0"
    } else {
        "5000"
    };
    if let Err(err) = show_pane_message(pane, delay, message) {
        eprintln!(
            "[agent-doc] warning: failed to surface auto-install status on pane {pane}: {err}"
        );
    }
}

fn record_context_clear_prompt_for_hooks(
    shared: &SupervisorShared,
    path: &Path,
    harness: &agent_doc_harness::HarnessConfig,
    clear_cmd: &str,
) {
    if !matches!(harness.binary.as_str(), "codex" | "opencode") {
        return;
    }
    let Some(runtime) = shared.actor_runtime.as_ref() else {
        return;
    };
    if let Err(err) = agent_doc_codex_hook_io::record_external_prompt_for_file(
        path,
        &runtime.session_id,
        clear_cmd,
    ) {
        eprintln!(
            "[agent-doc] idle-queue watch: failed to record context clear prompt for {}: {err:#}",
            path.display()
        );
    }
}

/// Read the live `queue_active: true` ready head for the owned document, if any.
///
/// Thin wrapper over [`agent_doc_queue::queue_continuation::live_drainable_continuation_head`]
/// so the supervisor idle-watch dispatch agrees with `session-check`'s continuation
/// decision: it returns a head only when there is **agent-drainable** work at the
/// queue head, skipping inert artifact/log noise lines and
/// deferred `[clean-session]`/`[operator-verify]` heads. Otherwise the watch would
/// re-inject a no-op `/agent-doc` drain trigger every idle boundary for a queue
/// that has no continuation required (#qchurn / #goqueuestall / #goqstall2).
#[derive(Debug, Clone, PartialEq, Eq)]
enum QueueHeadObservation {
    /// The drainable head plus the delivery-transition state observed by the SAME
    /// authority read. Keeping them together is deliberate: they must agree, and
    /// resolving them separately meant a second per-tick controller round-trip
    /// (`#idlewatchctrlbackoff`) or — worse — a process-local relay read that the
    /// supervisor can never satisfy (`#recycletransitionwedge`).
    Observed {
        head: Option<String>,
        transition: IdleQueueTransition,
    },
    AuthorityUnavailable,
}

fn disk_queue_authority_allowed(editor_attached: bool) -> bool {
    !editor_attached
}

fn idle_watch_active_queue_head(file: &Path) -> QueueHeadObservation {
    // `#idlewatchdetacheddisk`: when no live editor plugin owns the document,
    // disk is authoritative — a controller CRDT model read resolves back to disk
    // anyway (`live_editors == 0`), so the round-trip is pure overhead. Skip it
    // and read the on-disk queue head directly. Without this, an idle,
    // editorless supervisor polls the project controller every
    // `AUTO_TRIGGER_POLL_INTERVAL`; a slow/degraded controller then times out
    // each probe and pins the idle-watch in a permanent timeout→backoff cycle
    // even though the queue is fully drained (observed on a fully-committed
    // recruit session whose controller had grown too slow to answer the 750ms
    // model read). Only when a live editor is attached do we consult the
    // controller so an unsaved editor-buffer queue edit is still observed.
    let editor_attached =
        agent_doc_document_realtime_io::live_editor_endpoint_attached_for_file(file);
    if disk_queue_authority_allowed(editor_attached) {
        return idle_watch_disk_queue_head(file);
    }
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    {
        let mut probes = ZERO_REPLICA_IDLE_WATCH_LAST_PROBE.lock();
        if probes
            .get(&canonical)
            .is_some_and(|last| last.elapsed() < ZERO_REPLICA_IDLE_WATCH_BACKOFF)
        {
            return QueueHeadObservation::AuthorityUnavailable;
        }
        probes.remove(&canonical);
    }
    // `#idlewatchrevisiongate`: honour the contract `CurrentRevision` already
    // documents — compare the compact revision before asking the relay to
    // materialize canonical markdown. A quiescent document (the common case at a
    // 500 ms poll) now costs one small state-vector comparison instead of a
    // full-document materialization, SHA-256, hub-lock hold, and `ops.log` write.
    //
    // Read first, on purpose: on a miss the revision observed *before* the text
    // is what gets stored, so a document that changes between the two reads
    // simply misses again next tick. Storing the revision observed after the
    // text could pair a fresh revision with stale text.
    let mut claim_snapshot = None;
    let revision = match agent_doc_controller_io::project_controller::revision_via_controller_model_read_for_doc(
        file,
        "idle_watch_queue_head_revision_gate",
    ) {
        Ok(Some(revision @ agent_doc_crdt_relay_io::CurrentRevision::Current { .. })) => {
            match agent_doc_queue_io::queue_claim::snapshot(file) {
                Ok(snapshot) => {
                    if let Some(cached) = memoized_queue_head(&canonical, &revision, &snapshot) {
                        return cached;
                    }
                    claim_snapshot = Some(snapshot);
                }
                Err(err) => {
                    eprintln!(
                        "[queue-claim] WARNING: could not snapshot queue claims for {}: {err:#}",
                        file.display()
                    );
                }
            }
            Some(revision)
        }
        // `#fixthrashingbackground`: the controller already answered that no
        // live editor holds the document, so disk is the authority. The full
        // read below would ask the controller the same question again only to
        // be told `Detached` and read disk anyway — two extra RPCs per
        // reconcile (`idle_watch_active_queue_head` + `durable_buffer_state`)
        // for a document whose plugin endpoint is registered but whose replica
        // is not (haiven-dev `frontend.md`/`fpe.md`, 2026-10-12).
        Ok(Some(agent_doc_crdt_relay_io::CurrentRevision::Detached)) => {
            return idle_watch_disk_queue_head(file);
        }
        // Missing-replica / unavailable: fall through to the full read, which
        // owns those cases and their backoff bookkeeping. Failing open keeps a
        // degraded revision probe from changing the supervisor's decisions.
        _ => None,
    };
    let current =
        agent_doc_controller_io::project_controller::current_text_via_controller_model_read_for_doc(
            file,
            "idle_watch_active_queue_head",
        );
    // Missing relay state is observed, never repaired imperatively from the
    // idle watcher. The retained projection and stable editor replica drive the
    // same Computed on their next state edge.
    let (content, transition, queue_unresolved_prompts) = match current {
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::Current {
            text,
            live_editors,
            delivery_converged,
            semantics,
            ..
        })) if live_editors > 0 => {
            ZERO_REPLICA_IDLE_WATCH_LAST_PROBE.lock().remove(&canonical);
            (
                text,
                IdleQueueTransition::from_converged(delivery_converged),
                semantics.map(|semantics| semantics.queue_unresolved_prompts),
            )
        }
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::Current {
            text,
            delivery_converged,
            semantics,
            ..
        })) => {
            ZERO_REPLICA_IDLE_WATCH_LAST_PROBE
                .lock()
                .insert(canonical.clone(), std::time::Instant::now());
            (
                text,
                IdleQueueTransition::from_converged(delivery_converged),
                semantics.map(|semantics| semantics.queue_unresolved_prompts),
            )
        }
        Ok(Some(agent_doc_crdt_relay_io::CurrentText::Detached)) => {
            return idle_watch_disk_queue_head(file);
        }
        Ok(Some(
            agent_doc_crdt_relay_io::CurrentText::EditorAttachedMissingReplica
            | agent_doc_crdt_relay_io::CurrentText::EditorSyncPending,
        ))
        | Ok(None)
        | Err(_) => {
            ZERO_REPLICA_IDLE_WATCH_LAST_PROBE
                .lock()
                .insert(canonical.clone(), std::time::Instant::now());
            return QueueHeadObservation::AuthorityUnavailable;
        }
    };
    let observation = QueueHeadObservation::Observed {
        head: if queue_unresolved_prompts == Some(0) {
            None
        } else if let Some(snapshot) = &claim_snapshot {
            supervisor_drainable_head_from_snapshot(file, &content, snapshot)
        } else {
            supervisor_drainable_head(file, &content)
        },
        transition,
    };
    // `#queueschedule`: a scheduled queue's drainability also depends on its
    // pass window, which lives in `state.db` and opens without any document
    // revision change. Never memoize it by revision.
    let revision =
        revision.filter(|_| !agent_doc_queue::queue_schedule::content_is_scheduled(&content));
    memoize_queue_head(&canonical, revision, claim_snapshot, content, &observation);
    observation
}

/// Resolve the drainable active-queue continuation head straight from the
/// on-disk document, bypassing the project controller. Shared by the
/// controller-paused / degraded-cooldown path and the no-live-editor fast path
/// (`#idlewatchdetacheddisk`); in every one of those states disk is the
/// authoritative replica for the supervisor's continuation decision.
fn idle_watch_disk_queue_head(file: &Path) -> QueueHeadObservation {
    // Disk IS the authority on this path, so there is no editor delivery in
    // flight to wait for — the transition is converged by construction.
    QueueHeadObservation::Observed {
        head: memoized_disk_drainable_head(file),
        transition: IdleQueueTransition::Converged,
    }
}

/// `#idlewatchcpu`: the disk-authority counterpart of
/// [`IDLE_WATCH_QUEUE_HEAD_BY_REVISION`].
///
/// The disk path used to read and re-derive the whole document on every
/// 500 ms tick. The derivation is not a text scan: its claim holds read the
/// claim, lineage and receipt ledgers and plan every queue block, so on a
/// large session it cost hundreds of milliseconds per tick for a document
/// nobody had touched. The file's `(len, mtime)` is the disk analogue of the
/// CRDT revision. It is read before the text, so a write that lands between
/// the two stores the older identity and simply misses next tick. The claim
/// snapshot is keyed exactly as the revision memo keys it, so a claim
/// mutation re-derives from the cached text without another read.
struct MemoizedDiskQueueHead {
    identity: DiskTextIdentity,
    /// Project presets feed the derivation (GH #381) without touching the file.
    project_configuration: String,
    claims: agent_doc_queue_io::queue_claim::QueueClaimSnapshot,
    content: std::sync::Arc<str>,
    head: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiskTextIdentity {
    len: u64,
    modified_nanos: u128,
}

impl DiskTextIdentity {
    fn of(file: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(file).ok()?;
        Some(Self {
            len: metadata.len(),
            modified_nanos: metadata
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_nanos(),
        })
    }
}

#[cfg(test)]
thread_local! {
    /// Full queue-head derivations on this thread (`#idlewatchcpu` regression).
    static QUEUE_HEAD_DERIVATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

static IDLE_WATCH_DISK_QUEUE_HEAD: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<std::path::PathBuf, MemoizedDiskQueueHead>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

fn memoized_disk_drainable_head(file: &Path) -> Option<String> {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let identity = DiskTextIdentity::of(file);
    let project_configuration = project_configuration_revision(file);
    let claims = identity.and_then(|_| agent_doc_queue_io::queue_claim::snapshot(file).ok());
    if let (Some(identity), Some(claims)) = (identity, claims.as_ref()) {
        let mut cache = IDLE_WATCH_DISK_QUEUE_HEAD.lock();
        if let Some(cached) = cache.get_mut(&canonical).filter(|cached| {
            cached.identity == identity && cached.project_configuration == project_configuration
        }) {
            if &cached.claims != claims {
                let content = std::sync::Arc::clone(&cached.content);
                drop(cache);
                let head = supervisor_drainable_head(file, &content);
                if let Some(cached) = IDLE_WATCH_DISK_QUEUE_HEAD
                    .lock()
                    .get_mut(&canonical)
                    .filter(|cached| {
                        cached.identity == identity
                            && cached.project_configuration == project_configuration
                    })
                {
                    cached.claims = claims.clone();
                    cached.head = head.clone();
                }
                return head;
            }
            return cached.head.clone();
        }
    }
    let content = agent_doc_fs::read_optional_text(file).ok().flatten();
    let head = content
        .as_deref()
        .and_then(|content| supervisor_drainable_head(file, content));
    match (identity, claims, content) {
        // `#queueschedule`: a scheduled queue's drainability also moves with
        // its pass window, which no file identity observes.
        (Some(identity), Some(claims), Some(content))
            if !agent_doc_queue::queue_schedule::content_is_scheduled(&content) =>
        {
            IDLE_WATCH_DISK_QUEUE_HEAD.lock().insert(
                canonical,
                MemoizedDiskQueueHead {
                    identity,
                    project_configuration,
                    claims,
                    content: content.into(),
                    head: head.clone(),
                },
            );
        }
        _ => {
            IDLE_WATCH_DISK_QUEUE_HEAD.lock().remove(&canonical);
        }
    }
    head
}

/// The supervisor's drainable head, skipping heads a worker still has in
/// flight (`#queueclaim`, `#steeringwake`). A `Claimed` or `Running` head is
/// active elsewhere, so waking the idle parent for it is a double dispatch.
/// A `Reported` head is instead coordinator integration/writeback debt and
/// must wake the idle parent (`#reportedwritebackdebt`).
fn supervisor_drainable_head(file: &Path, content: &str) -> Option<String> {
    #[cfg(test)]
    QUEUE_HEAD_DERIVATIONS.with(|count| count.set(count.get() + 1));
    let claimed =
        agent_doc_queue_io::queue_claim::in_flight_claimed_items_for_content(file, content);
    // GH #381: a head naming a `.agent-doc/project.md` preset wakes the idle
    // supervisor exactly as a document-local preset head does.
    agent_doc_queue::queue_continuation::live_drainable_continuation_head_excluding_claimed_with_presets(
        content,
        agent_doc_queue::queue_continuation::DrainScope::Supervisor,
        &claimed,
        &agent_doc_frontmatter_io::session::effective_prompt_presets_for_drain(content, file),
    )
}

fn supervisor_drainable_head_from_snapshot(
    file: &Path,
    content: &str,
    snapshot: &agent_doc_queue_io::queue_claim::QueueClaimSnapshot,
) -> Option<String> {
    #[cfg(test)]
    QUEUE_HEAD_DERIVATIONS.with(|count| count.set(count.get() + 1));
    let claimed = snapshot.claimed_items_for_content(file, content);
    agent_doc_queue::queue_continuation::live_drainable_continuation_head_excluding_claimed(
        content,
        agent_doc_queue::queue_continuation::DrainScope::Supervisor,
        &claimed,
    )
}

fn idle_watch_paused_queue_head(file: &Path) -> QueueHeadObservation {
    if disk_queue_authority_allowed(
        agent_doc_document_realtime_io::live_editor_endpoint_attached_for_file(file),
    ) {
        idle_watch_disk_queue_head(file)
    } else {
        QueueHeadObservation::AuthorityUnavailable
    }
}

fn log_idle_queue_context_reset_submit(
    file: &Path,
    shared: &SupervisorShared,
    harness: &agent_doc_harness::HarnessConfig,
    clear_cmd: &str,
    active_head: &str,
    reason: &str,
) {
    let target = shared.inject_pane.as_deref().unwrap_or("child_pty");
    agent_doc_ops_log_io::log_op(
        file,
        &idle_queue_context_reset_ops_log_message(
            file,
            &harness.binary,
            clear_cmd,
            target,
            active_head,
            reason,
        ),
    );
}

fn forced_context_reset_reason_for_head(file: &Path, head: &str) -> Option<&'static str> {
    let content = agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        "idle_watch_forced_context_reset_reason",
    )
    .ok()?;
    if agent_doc_queue::queue_continuation::head_requires_focused_cycle_in(&content, head) {
        Some(FOCUSED_CYCLE_CONTEXT_RESET_REASON)
    } else if agent_doc_queue::queue_continuation::head_requires_clean_session_in(&content, head) {
        Some(CLEAN_SESSION_CONTEXT_RESET_REASON)
    } else {
        None
    }
}

fn record_context_clear_in_flight_projection(
    file: &Path,
    shared: &SupervisorShared,
    harness: &agent_doc_harness::HarnessConfig,
    clear_cmd: &str,
    source: &str,
    active_head: Option<&str>,
) {
    let target = shared
        .inject_pane
        .as_deref()
        .or_else(|| {
            shared
                .actor_runtime
                .as_ref()
                .map(|runtime| runtime.pane_id.as_str())
        })
        .unwrap_or("child_pty");
    if let Err(err) =
        agent_doc_controller_io::project_controller::queue_context_clear_started_for_file(
            file,
            target,
            &harness.binary,
            clear_cmd,
            source,
            active_head,
        )
    {
        eprintln!(
            "[agent-doc] idle-queue watch: failed to record context-clear projection for {}: {err:#}",
            file.display()
        );
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "idle_queue_watch_context_clear_projection_failed file={} harness={} error={:?}",
                file.display(),
                harness.binary,
                err.to_string()
            ),
        );
    }
}

fn log_between_turn_enqueue_delivery(file: &Path, clear_cmd: &str, drain_payload: &str) {
    let plan = between_turn_enqueue_plan([clear_cmd, drain_payload], clear_cmd, drain_payload);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "between_turn_enqueue deduped={} kept={} result=delivered",
            plan.deduped,
            plan.kept_labels()
        ),
    );
}

fn idle_queue_pending_payload_needs_enter_resubmit(
    harness_binary: &str,
    payload_already_pending: Option<bool>,
    already_resubmitted: bool,
) -> bool {
    agent_doc_tmux_commands::tmux_submit_profile_for_harness(harness_binary)
        .pending_draft_enter_resubmit()
        && drain_dispatch_dedup_skip(payload_already_pending)
        && !already_resubmitted
}

/// `#30p6`: policy for the only safe actions after one live pane sample.
///
/// A missing capture or a non-ready composer is not permission to write. A
/// matching draft is either submitted once or treated as already owned, while a
/// same-sample empty composer authorizes a fresh dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleQueuePendingPayloadAction {
    ResubmitEnter,
    SkipProvenPending,
    DispatchFresh,
    DeferUnobservable,
    DeferComposerOwned,
    /// (`#unrenderedframestorm`) The capture succeeded but is not a rendered
    /// harness frame, so it answers nothing about the composer.
    DeferUnrenderedFrame,
    /// (`#unrenderedframestorm`) The harness is mid-turn. The drain had no busy
    /// input at all before this, so it could not defer an active turn.
    DeferPaneBusy,
    /// (`#unrenderedframestorm`) This exact payload has been injected without
    /// proof up to its budget. Stop writing the same text into the pane and wait
    /// for an observation or document edge to change.
    DeferInjectionBudgetSpent,
}

impl IdleQueuePendingPayloadAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::ResubmitEnter => "resubmit_enter",
            Self::SkipProvenPending => "skip_proven_pending",
            Self::DispatchFresh => "dispatch_fresh",
            Self::DeferUnobservable => "defer_unobservable",
            Self::DeferComposerOwned => "defer_composer_owned",
            Self::DeferUnrenderedFrame => "defer_unrendered_frame",
            Self::DeferPaneBusy => "defer_pane_busy",
            Self::DeferInjectionBudgetSpent => "defer_injection_budget_spent",
        }
    }

    /// Every deferral ends the tick without touching the pane.
    fn defers(self) -> bool {
        matches!(
            self,
            Self::DeferUnobservable
                | Self::DeferComposerOwned
                | Self::DeferUnrenderedFrame
                | Self::DeferPaneBusy
                | Self::DeferInjectionBudgetSpent
        )
    }
}

/// (`#unrenderedframestorm`) How many times the drain may inject one byte-
/// identical payload without ever obtaining dispatch-start proof.
///
/// Eleven identical triggers reached a live composer before anything stopped.
/// Two is enough to cover a genuinely dropped first send while making an
/// unbounded storm impossible: after that, the payload is not the problem and
/// re-typing it cannot become the fix. The budget is per (head, payload) and is
/// reset by a new head or a proven dispatch.
const IDLE_QUEUE_UNPROVEN_INJECTION_BUDGET: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IdleQueuePendingPayloadFacts<'a> {
    harness_binary: &'a str,
    payload_already_pending: Option<bool>,
    dispatch_ready: Option<bool>,
    already_resubmitted: bool,
    /// `None` when the pane could not be captured at all.
    frame_rendered: Option<bool>,
    pane_busy: Option<bool>,
    /// Unproven injections of this exact payload so far.
    unproven_injections: usize,
    injection_budget: usize,
}

/// `#30p6`: policy for the only safe actions after one live pane sample.
///
/// `#unrenderedframestorm` adds the three preconditions the original policy was
/// missing, in the order that matters. Nothing about the composer may be read
/// from a frame that is not rendered; a mid-turn pane is never a dispatch
/// target; and a payload that has been written without proof up to its budget
/// stops being rewritten.
fn idle_queue_pending_payload_action(
    facts: IdleQueuePendingPayloadFacts<'_>,
) -> IdleQueuePendingPayloadAction {
    // Order is load-bearing: an unrendered frame must be rejected BEFORE its
    // `payload_already_pending` / `dispatch_ready` values are consulted, because
    // both are computed from that same meaningless capture.
    if facts.frame_rendered == Some(false) {
        return IdleQueuePendingPayloadAction::DeferUnrenderedFrame;
    }
    if facts.pane_busy == Some(true) {
        return IdleQueuePendingPayloadAction::DeferPaneBusy;
    }
    match facts.payload_already_pending {
        Some(true)
            if idle_queue_pending_payload_needs_enter_resubmit(
                facts.harness_binary,
                Some(true),
                facts.already_resubmitted,
            ) =>
        {
            IdleQueuePendingPayloadAction::ResubmitEnter
        }
        Some(true) => IdleQueuePendingPayloadAction::SkipProvenPending,
        Some(false) if facts.dispatch_ready == Some(true) => {
            if facts.unproven_injections >= facts.injection_budget {
                IdleQueuePendingPayloadAction::DeferInjectionBudgetSpent
            } else {
                IdleQueuePendingPayloadAction::DispatchFresh
            }
        }
        Some(false) => IdleQueuePendingPayloadAction::DeferComposerOwned,
        None => IdleQueuePendingPayloadAction::DeferUnobservable,
    }
}

fn record_idle_queue_payload_observation(
    file: &Path,
    harness: &agent_doc_harness::HarnessConfig,
    head: &str,
    payload: &str,
    observation: Option<&SupervisorPanePayloadObservation>,
    action: IdleQueuePendingPayloadAction,
) {
    let (
        pane,
        cursor_y,
        pending,
        dispatch_ready,
        capture_len,
        capture_hash,
        snapshot_path,
        frame_rendered,
        pane_busy,
    ) = if let Some(observation) = observation {
        let outcome = agent_doc_controller_io::route_snapshot::preserve_route_pane_snapshot(
            file,
            &observation.pane_id,
            &harness.binary,
            "idle_queue_payload_observation",
            &observation.content,
            agent_doc_ops_log_io::log_op,
        );
        (
            observation.pane_id.as_str(),
            observation
                .cursor_y
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            observation.payload_already_pending.to_string(),
            observation.dispatch_ready.to_string(),
            outcome.snapshot.len.to_string(),
            outcome.snapshot.hash,
            outcome
                .snapshot
                .path
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "none".to_string()),
            observation.frame_rendered.to_string(),
            observation.pane_busy.to_string(),
        )
    } else {
        (
            "unknown",
            "unknown".to_string(),
            "unknown".to_string(),
            "unknown".to_string(),
            "unknown".to_string(),
            "unknown".to_string(),
            "none".to_string(),
            "unknown".to_string(),
            "unknown".to_string(),
        )
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "idle_queue_payload_observation file={} harness={} pane={} head_bytes={} head_sha256={} payload_bytes={} payload_sha256={} cursor_y={} payload_already_pending={} dispatch_ready={} frame_rendered={} pane_busy={} action={} capture_len={} capture_hash={} snapshot_path={}",
            file.display(),
            harness.binary,
            pane,
            head.len(),
            agent_doc_hash::content_hash(head),
            payload.len(),
            agent_doc_hash::content_hash(payload),
            cursor_y,
            pending,
            dispatch_ready,
            frame_rendered,
            pane_busy,
            action.as_str(),
            capture_len,
            capture_hash,
            snapshot_path,
        ),
    );
}

fn context_reset_dedupe_head<'a>(
    active_head: Option<&'a str>,
    last_context_reset_head: Option<&'a str>,
    context_reset_in_flight: bool,
) -> Option<&'a str> {
    if context_reset_in_flight {
        active_head
    } else {
        last_context_reset_head
    }
}

fn idle_queue_resubmit_pending_payload(
    file: &Path,
    shared: &SupervisorShared,
    harness: &agent_doc_harness::HarnessConfig,
    payload_kind: &str,
    active_head: &str,
    payload: &str,
) -> AutoTriggerOutcome {
    let Some(pane) = shared
        .inject_pane
        .clone()
        .or_else(|| shared.actor_runtime.as_ref().map(|r| r.pane_id.clone()))
    else {
        return AutoTriggerOutcome::SendFailed;
    };
    let submit_key = agent_doc_tmux_commands::tmux_submit_key_for_harness(&harness.binary);
    agent_doc_tmux_io::input_diag::log_text_submit(
        agent_doc_tmux_io::input_diag::InputDiagSink::new(Some(file), agent_doc_ops_log_io::log_op),
        "supervisor.idle_queue_resubmit",
        &format!("pane:{pane}"),
        "",
        Some(&harness.binary),
        "idle_queue_pending_payload_submit_key",
        submit_key,
    );
    let tmux = agent_doc_tmux_io::configured_tmux();
    match agent_doc_tmux_io::send_submitted_text_for_harness_logged(
        &tmux,
        &pane,
        "",
        &harness.binary,
        agent_doc_tmux_io::input_diag::InputDiagSink::new(None, agent_doc_ops_log_io::log_op),
        "sessions.send_submitted_text_for_harness",
    ) {
        Ok(()) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "idle_queue_watch_resubmit file={} harness={} action=submit_key key={} result=sent target={} payload_kind={} head_bytes={} head_sha256={} payload_bytes={}",
                    file.display(),
                    harness.binary,
                    submit_key,
                    pane,
                    payload_kind,
                    active_head.len(),
                    agent_doc_hash::content_hash(active_head),
                    payload.len()
                ),
            );
            AutoTriggerOutcome::Sent
        }
        Err(err) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "idle_queue_watch_resubmit file={} harness={} action=submit_key key={} result=send_failed target={} payload_kind={} head_bytes={} head_sha256={} error={:?}",
                    file.display(),
                    harness.binary,
                    submit_key,
                    pane,
                    payload_kind,
                    active_head.len(),
                    agent_doc_hash::content_hash(active_head),
                    err.to_string()
                ),
            );
            eprintln!(
                "[agent-doc] idle-queue watch: {} pending payload {} re-submit failed for pane {}: {err:#}",
                harness.binary, submit_key, pane
            );
            AutoTriggerOutcome::SendFailed
        }
    }
}

fn duplicate_retirement_authority_still_matches(file: &Path, authoritative_owner: &str) -> bool {
    agent_doc_project_root_io::project_root_or_file_parent(file)
        .ok()
        .and_then(|root| {
            agent_doc_controller_io::project_controller::authoritative_actor_binding(&root, file)
                .ok()
                .flatten()
        })
        .is_some_and(|record| record.pane_id == authoritative_owner)
}

fn duplicate_retirement_protection(
    pane: &str,
    harness: &agent_doc_harness::HarnessConfig,
    turn_boundary: bool,
) -> agent_doc_supervisor::session_owner::SupersededOwnerProtection {
    let tmux = agent_doc_tmux_io::configured_tmux();
    let capture = agent_doc_tmux_io::capture_pane_with_ansi(&tmux, pane).ok();
    let cursor_y = agent_doc_tmux_io::pane_cursor_y(&tmux, pane);
    let protected_input_reason = capture
        .as_deref()
        .and_then(|text| harness.protected_prompt_input_reason_at_cursor(text, cursor_y));
    agent_doc_supervisor::session_owner::SupersededOwnerProtection {
        active_turn: !turn_boundary,
        protected_input_reason,
        // Both input capture and client placement must be positively readable
        // before a destructive boundary effect is allowed.
        client_visible_or_unobservable: capture.is_none()
            || agent_doc_tmux_io::unwatched_pane(&tmux, pane).is_none(),
    }
}

pub(super) fn spawn_idle_queue_watch_thread(
    shared: Arc<SupervisorShared>,
    stop: Arc<AtomicBool>,
    file: String,
    harness: agent_doc_harness::HarnessConfig,
    mut session_log: Option<agent_doc_start_io::SessionLog>,
    generation_auto_clear_baseline: agent_doc_queue::queue_auto_clear::QueueAutoClearGenerationBaseline,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("idle-queue-watch".into())
        .spawn(move || {
            let path = PathBuf::from(&file);
            // GH #280: a busy state database during a recycle burst must not
            // strand the supervisor's durable registry row. The failed startup
            // target is stable process input; idle ticks are the retry event
            // source, and the effect publishes success/failure receipts back to
            // the process-scoped graph with bounded exponential backoff.
            // The closure captures `target` by move, so clearing the mutex
            // after unclaim does not stop an effect that is already armed.
            let registry_guard = Arc::clone(&shared);
            let _registry_publication_retry_effect = shared
                .registry_publication_retry_target()
                .map(|target| {
                    let registry_guard = Arc::clone(&registry_guard);
                    shared.registry_publication_retry.on_due(move |attempt| {
                        if registry_guard.document_unclaimed() {
                            return Ok(());
                        }
                        match agent_doc_start_io::retry_start_supervisor_registry(&target) {
                            Ok(()) => {
                                agent_doc_ops_log_io::log_op(
                                    &target.file,
                                    &format!(
                                        "start_registry_publish_retry_succeeded file={} pane={} session={} project_root={} attempt={} (#gh280)",
                                        target.canonical.display(),
                                        target.pane_id,
                                        target.session_id,
                                        target.project_root.display(),
                                        attempt,
                                    ),
                                );
                                Ok(())
                            }
                            Err(err) => {
                                if attempt == 1 || attempt.is_power_of_two() {
                                    let message = format!(
                                        "start_registry_publish_retry_failed file={} pane={} session={} project_root={} attempt={} err={err:#} (#gh280)",
                                        target.canonical.display(),
                                        target.pane_id,
                                        target.session_id,
                                        target.project_root.display(),
                                        attempt,
                                    );
                                    agent_doc_ops_log_io::log_op(&target.file, &message);
                                    eprintln!("[agent-doc] warning: {message}");
                                }
                                Err(format!("{err:#}"))
                            }
                        }
                    })
                });
            // `#jbdisprecycle`: a freshly-started (post-recycle) supervisor
            // publishes the CP graph settle transition so route waiters reopen.
            // `#recyclesettleretry`: retried every tick (with backoff) until the
            // controller accepts it — an install recycles the controller at the
            // same moment, so a one-shot publish was lost in its restart gap.
            let watch_started_at = std::time::Instant::now();
            let mut recycle_settle_publish =
                agent_doc_supervisor::idle_watch::RecycleSettlePublish::default();
            let publish_recycle_settled = |publish: &mut agent_doc_supervisor::idle_watch::RecycleSettlePublish| {
                let now = watch_started_at.elapsed();
                if !publish.due(now) {
                    return;
                }
                match agent_doc_controller_io::project_controller::supervisor_recycle_settled_for_file(
                    &path,
                    "watch_loop_started",
                ) {
                    Ok(_) => {
                        if publish.failures() > 0 {
                            agent_doc_ops_log_io::log_op(
                                &path,
                                "supervisor_recycle_settle_published_after_retry (#recyclesettleretry)",
                            );
                        }
                        publish.record_success();
                    }
                    Err(err) => {
                        let failures = publish.record_failure(now);
                        if failures == 1 || failures.is_power_of_two() {
                            eprintln!(
                                "[agent-doc] warning: failed to publish supervisor recycle settled (attempt {failures}; retrying): {err:#}"
                            );
                        }
                    }
                }
            };
            publish_recycle_settled(&mut recycle_settle_publish);
            let mut last_dispatched: Option<String> = None;
            // Head text plus the unix second its trigger was submitted. A Codex
            // receipt older than that second belongs to a previous head.
            let mut codex_head_sent_at: Option<(String, u64)> = None;
            let mut codex_receipt_hold_key: Option<String> = None;
            // A committed explicit deferral retains the same head, so head-only
            // dedup cannot notice the new continuation edge. Fence the retry by
            // cycle id: one committed deferral schedules one fresh drain.
            let mut last_scheduled_deferred_cycle_id: Option<String> = None;
            let queue_head_settle_duration = std::time::Duration::from_millis(
                agent_doc_preflight_io::debounce::authority_settle_ms(&path),
            );
            let mut queue_head_dispatch_settle = QueueHeadDispatchSettle::default();
            let queue_continuation_triggers =
                agent_doc_supervisor::idle_watch::QueueContinuationTriggers::new();
            let stale_busy_reconcile_effects =
                agent_doc_supervisor::idle_reconcile::StaleBusyReconcileEffects::new();
            let mut stale_busy_reconcile_unlanded_logged = false;
            let mut last_context_reset_head: Option<String> = None;
            let mut last_context_clear_at: Option<u64> = None;
            let mut context_reset_in_flight = false;
            let mut last_pending_enter_resubmitted: Option<String> = None;
            let mut last_go_payload_observation_key: Option<String> = None;
            // `#unrenderedframestorm`: per-(head, payload) unproven-injection
            // budget, so a byte-identical trigger cannot be written into the
            // pane without bound.
            let mut unproven_injection_key: Option<String> = None;
            let mut unproven_injections: usize = 0;
            let mut clear_cooldown_logged = false;
            // `#stalereexecstarve`: one-shot latch for the drain-fallthrough receipt.
            let mut stale_drain_fallthrough_logged = false;
            let mut route_submit_in_flight_logged = false;
            let mut context_clear_route_wait_logged = false;
            let mut current_transition_pending_logged = false;
            // `#routemistookclaude`: the gate currently holding the queue head, so
            // each skip state logs once when it starts and once when it ends.
            // `#routemistookclaude`: a pane-answered gate also keeps the
            // quiescent fast path re-running the drain.
            let mut drain_skip_tracking = IdleDrainSkipTracking::default();
            let mut context_reset_policy_error_logged = false;
            let mut idle_busy_ticks: u32 = 0;
            // `#heldqueueenter`: last Enter that released a prompt a wait was holding.
            let mut last_held_queue_enter: Option<std::time::Instant> = None;
            let mut ready_busy_ticks: u32 = 0;
            let mut ready_busy_logged_key: Option<(String, String)> = None;
            // `#gh179`: independent bounded wakeup for orphaned empty preflights.
            // This must advance on idle-watch ticks, not recycle deferrals: the
            // request that caused a single deferral may disappear before the cycle
            // reaches its stall deadline.
            let mut empty_preflight_reclaim_ticks: u32 = 0;
            // `#agentbehaviorcontract`: last epoch already handed to the agent.
            // Cleared when the contract holds, so a later violation is delivered
            // once per check period rather than on every cadence tick.
            let mut behavior_contract_epoch: u64 = 0;
            // `#clearcontresume`: consecutive idle-prompt polls observed while a
            // manual clear cooldown is active and a go-mode head is waiting.
            // Used to debounce the cooldown auto-expiry so a resumed drain never
            // injects into an in-flight `/clear`.
            let mut clear_cooldown_idle_ticks: u32 = 0;
            // `#qflood2`: after this watch sends its OWN `/clear` (an opt-in
            // context reset or a `/clear` queue head), block the next drain
            // trigger until the cleared pane settles to a fresh idle prompt for
            // `CLEAR_COOLDOWN_RESUME_IDLE_TICKS` consecutive polls. Without this
            // the trigger was injected into the still-in-flight `/clear` and the
            // harness saw one concatenated line (`/clear /agent-doc <FILE>`).
            // Tracked in memory because the supervisor's own clears never record
            // the manual cooldown projection.
            let mut awaiting_clear_settle = false;
            let mut clear_settle_idle_ticks: u32 = 0;
            // `#clearqueuedliveturn`: the turn a deferred operator clear waits
            // behind, so a newer prompt retires it instead of being wiped by it.
            let mut deferred_clear_turn_baseline =
                agent_doc_queue::queue_preemption::DeferredClearTurnBaseline::default();
            // `#clearqueuedliveturn`: once a deferred clear is observed, every
            // tick reaches the delivery decision until it is delivered or
            // retired, so the clear lands at the turn's idle boundary rather
            // than at the next quiescent-maintenance probe.
            let mut deferred_clear_armed = false;
            // `#clearqueuedliveturn`: the delivery gate last reported for the
            // waiting deferred clear, so the wait is logged once per change of
            // its inputs instead of silently (2026-10-20 haiven-dev `tasks/fpe.md`:
            // a queued clear sat five minutes past its turn with no receipt of
            // which gate held it).
            let mut deferred_clear_wait_logged: Option<DeferredClearWaitGate> = None;
            // `#bgclearpolicy`: the context state this watch last saw as fresh
            // (latest committed cycle + queue head), re-taken after every clear.
            // Queue auto-clear fires once an item completes past it.
            // `#autoclearbaseline`: it starts as the generation baseline the
            // supervisor recorded before spawning the child, never as whatever
            // the first observed tick sees: on a slow first tick an item
            // dispatched externally may already have committed, and taking the
            // baseline then counted that completion as seen (CI 39463326025).
            // The first resolved observation only refines its head.
            let mut auto_clear_baseline: Option<
                agent_doc_queue::queue_auto_clear::QueueAutoClearBaseline,
            > = Some(generation_auto_clear_baseline.baseline);
            // A baseline carried across a preserved-child `execve` may already
            // have been refined by the outgoing image's watch.
            let mut auto_clear_baseline_refined = generation_auto_clear_baseline.refined;
            let mut auto_clear_logged_key: Option<String> = None;
            // `#fbwire` Phase 2: the instant the convergence gate FIRST deferred the
            // current pending inter-item dispatch. `None` ⇒ not currently deferring;
            // set on the first `Defer`, cleared on `Dispatch`.
            // Drives `elapsed_ms` so a wedged editor IPC reaches the bounded
            // `CONVERGENCE_GATE_TIMEOUT_MS` → loud fail-closed block (`#fullboundary`).
            let mut convergence_gate_deferring_since: Option<std::time::Instant> = None;
            let mut convergence_gate_blocked_reported = false;
            // R3 (#ctlrecycle): stale probes compare this supervisor process against
            // the installed binary via `SupervisorShared::refresh_binary_stale`.
            // That covers both a later `cargo install` and a process already
            // mapping an old executable at start.
            let recycle_auto_enabled =
                agent_doc_supervisor_io::config::supervisor_auto_recycle_enabled(&path);
            // Freshness is process-scoped, not a project-wide flag or a title
            // refreshed only by the next harness hook. Adoption runs this effect
            // immediately without resetting the surviving child's turn status.
            let _freshness_title_effect = shared.inject_pane.clone().map(|pane| {
                let base = agent_doc_project_root_io::resolve_ipc_project_root(&path);
                shared.binary_freshness.on_change(move |stale| {
                    agent_doc_turn_status_io::project_supervisor_freshness(&base, &pane, stale).map_err(|error| {
                        eprintln!("[idle-watch] warning: freshness projection for {pane} failed: {error:#}");
                        format!("{error:#}")
                    })
                })
            });
            let recycle_grace = agent_doc_controller_io::project_controller::recycle_idle_grace();
            let mut recycle_stale_since: Option<std::time::Instant> = None;
            let mut recycle_detected_logged = false;
            // `#processesawaycomputer`: stale-binary discovery stays on the cheap
            // 500ms local-stat path. Once the full policy says a routine recycle
            // must await a turn boundary, however, that unchanged fact is
            // quiescent: reconcile it at the bounded maintenance cadence and log
            // only the transition into the deferral.
            let mut stale_recycle_deferral =
                agent_doc_supervisor::idle_watch::StaleRecycleDeferralTracking::default();
            let mut last_stale_recycle_reconcile: Option<std::time::Instant> = None;
            // `#suprecyclestall` — set once a self-`execve` recycle has failed so we
            // do not re-attempt a hopeless hot-reload (which orphans the child / hangs
            // the pane) on every later idle boundary. The supervisor keeps running on
            // its current binary until the operator restarts it.
            let mut reexec_recycle_disabled = false;
            // `#reexecdeadchild`: last logged preserved-child refusal (log on change).
            let mut reexec_child_refusal_logged: Option<
                agent_doc_controller::recycle::ReexecPreserveChildRefusal,
            > = None;
            // A malformed editor buffer is a transient reentry blocker, not
            // authority to replace the still-serving supervisor. Log once per
            // blocked interval and retry after the document becomes valid.
            let mut reexec_document_invalid_logged = false;
            let mut reexec_document_validation_retry_at: Option<std::time::Instant> = None;
            // The controller revision the last successful
            // re-exec document validation read. An unchanged revision proves the
            // same text, so the preflight skips the full-document read.
            let mut reexec_document_validated_revision: Option<
                agent_doc_crdt_relay_io::CurrentRevision,
            > = None;
            // `#supautoinstall`: dogfood auto-install rung that PRECEDES the recycle rung.
            // When this supervisor hosts an agent-doc session editing agent-doc's OWN
            // source and a finalize committed an edit, build+install at the idle boundary
            // so the installed binary catches up — then the recycle block below hot-reloads
            // onto it. Resolved ONCE: a disabled path does zero extra work (no source
            // walk, no crate-root probe), and only an agent-doc dogfood document may
            // resolve a crate root.
            // `#agentreloadrestart`: capture the harness this supervisor launched
            // with + the agent-change-restart knob. A later frontmatter `agent:`
            // change (e.g. claude->opencode) makes the freshly-resolved harness
            // differ; at a quiet dispatch-ready boundary the watch logs the
            // detected change + the gate decision (`harness_change_detected` /
            // `agent_restart_boundary_gate`) so the operator can prove detection
            // live. Executing the restart (Phase 1b) is the focused-cycle wiring.
            let agent_change_restart_enabled =
                agent_doc_supervisor_io::config::agent_change_restart_enabled(&path);
            let launch_harness_binary = harness.binary.clone();
            let mut agent_change_logged_for: Option<String> = None;
            // `#restartagentharness`: log the hold's suppression once per pin.
            let mut operator_restart_hold_logged = false;
            // `#agentreloadrestart` Phase 1b — dedup the actual restart TRIGGER
            // separately from the per-harness detection log: a change can be
            // detected mid-turn (`WaitForBoundary`, logged once) and only later
            // reach a quiet boundary (`Restart`), so the trigger must not be
            // suppressed by the logging dedup.
            let mut agent_change_restart_requested_for: Option<String> = None;
            // `#harnessswitchstorm` — a detected change whose evidence is a
            // non-authoritative (disk-fallback) read is logged once and held, not
            // acted on. Separate from the two dedupes above so the eventual
            // authoritative answer still requests exactly one restart.
            let mut agent_change_restart_deferred_for: Option<String> = None;
            // `#codexcapacityretry`: Codex can settle at a ready composer after
            // rendering a transient provider-capacity error, without producing
            // another event that would wake the stalled turn. Submit the same
            // short continuation an operator uses, but cap attempts for this
            // supervisor generation so a provider outage cannot prompt-loop.
            let mut codex_model_capacity_recovery_attempts: u8 = 0;
            let mut codex_model_capacity_recovery_exhausted_logged = false;
            let mut codex_model_capacity_error_armed = true;
            let mut codex_model_capacity_draft_refused_logged = false;
            let auto_install_enabled =
                agent_doc_supervisor_io::config::supervisor_auto_install_enabled(&path);
            let install_crate_root = if auto_install_enabled {
                agent_doc_controller_io::project_controller::dogfood_agent_doc_crate_root(&path)
            } else {
                None
            };
            let mut install_stale_since: Option<std::time::Instant> = None;
            let mut install_detected_logged = false;
            let mut install_dirty_logged = false;
            // `#supautoinstall` — one-shot latch: a failed build must not be re-attempted
            // every idle boundary (it would block the watch on a hopeless multi-minute
            // build each tick). After one failure the supervisor logs once and leaves the
            // refresh to the operator, exactly like `reexec_recycle_disabled`.
            let mut auto_install_disabled = false;
            // `#supselfheal` Phase 3 (`#supselfheal-reexecescalate`): set true once an
            // in-place `execve` recycle has failed, so the recycle policy escalates to
            // a bounded kill+relaunch (`EscalateKillRelaunch`) instead of re-logging
            // `continue_current_binary` on every later idle boundary. The escalation
            // counter caps the kill+relaunches (`MAX_REEXEC_ESCALATIONS`) so a relaunch
            // that never clears the staleness cannot spin into an unbounded kill loop.
            let mut reexec_failed = false;
            let mut reexec_escalation_attempts: u32 = 0;
            let mut reexec_escalation_exhausted_logged = false;
            // `#wd40` / `#staleloop-recycle-restart`: one-shot log latch for the
            // stale-binary recycle-yield projection. A continuously self-draining
            // `/loop` holds the harness `turn_active` back-to-back so this
            // supervisor never reaches its own recycle boundary; when it is stale
            // AND that loop owns the drain we publish a controller recycle-yield
            // projection that the in-session loop reads at its next inter-item
            // boundary and yields, letting the `execve` recycle fire on its own.
            // The projection is refreshed every tick while the condition holds;
            // the log line fires once so the watch loop stays quiet.
            let mut recycle_yield_requested_logged = false;
            // `#idlewatchctrlbackoff`: when the controller is degraded (its RPCs
            // are timing out), the idle-watch would otherwise hammer it with a
            // CRDT-model read every poll — paying the full read timeout each
            // time AND saturating the controller further (observed live: three
            // supervisors × 2 reads/s pinned the controller at ~82% CPU and
            // produced multi-hour controller-lookup timeout storms). Instead,
            // once a controller failure is observed we pause queue observation
            // for a cooldown, then probe the controller once per cooldown window.
            // We never substitute disk while an editor is attached because that
            // would resurrect operator-deleted unsaved queue items.
            let mut controller_degraded_until: Option<std::time::Instant> = None;
            let mut controller_backoff_logged = false;
            let mut queue_state_observed = false;
            let mut last_quiescent_maintenance: Option<std::time::Instant> = None;
            // `#idlerevisionreactive`: the revision baseline, staleness, and
            // controller probe health used to be loop-local `mut` bindings that
            // whichever branch remembered to update. They are now one state
            // machine cell and two `Computed`s in a process-lifetime scope, so a
            // derived fact cannot be left behind by a branch that forgot it.
            let revision_state = IdleRevisionState::new();
            // `#steeringwake`: unsurfaced operator steering is a Computed wake
            // subject over the steering observation; the idle-queue dispatch
            // below is its Effect, and each submitted wake records a durable,
            // fingerprint-fenced receipt back into the graph.
            let steering_wake = agent_doc_supervisor::steering_wake::SteeringWakeState::new();
            match agent_doc_session_check_io::midturn_steering::load_wake_receipt(&path) {
                Ok(Some(receipt)) => steering_wake
                    .send(agent_doc_supervisor::steering_wake::SteeringWakeEvent::Delivered(receipt)),
                Ok(None) => {}
                Err(err) => agent_doc_ops_log_io::log_op(
                    &path,
                    &format!(
                        "steering_wake_receipt_load_failed file={} error={err:#} (#steeringwake)",
                        path.display()
                    ),
                ),
            }
            let wake_log_path = path.clone();
            let _steering_wake_effect = steering_wake.on_subject_change(move |subject| {
                if let Some(subject) = subject {
                    agent_doc_ops_log_io::log_op(
                        &wake_log_path,
                        &format!(
                            "steering_wake_due file={} subject={subject:?} (#steeringwake)",
                            wake_log_path.display()
                        ),
                    );
                }
            });
            let mut steering_recheck_at: Option<std::time::Instant> = None;
            // `#bgclearpolicy`: a drainable head first seen inside its settle
            // window asks for exactly one re-observation once the window can
            // have elapsed. Without it, a quiescent document (no further edit or
            // delivery edge — e.g. right after the closeout that advanced the
            // queue) never re-reads the head, so it never settles and the drain
            // the in-session loop handed over never dispatches.
            let mut queue_head_settle_recheck_at: Option<std::time::Instant> = None;
            // `#fixthrashingbackground`: settle evidence for held steering
            // candidates. Without it a held candidate under a live editor was
            // "first seen" on every observation, never settled, and re-armed
            // `steering_recheck_at` forever — a full-text read per recheck.
            let mut steering_wake_carry =
                agent_doc_session_check_io::midturn_steering::WakeSettleCarry::default();
            let mut steering_wake_error_logged = false;
            let mut prev_actor_ready = false;
            // The ONE thing here that is genuinely an effect: writing a
            // diagnostic. Gated on derived health, so it fires on the transition
            // and never per tick.
            //
            // The backoff deliberately is NOT an effect. An effect whose whole job
            // is to set a variable is a `Computed` in disguise, and stamping a
            // deadline from a clock reading puts the answer somewhere the graph
            // cannot derive or invalidate. `should_probe_controller` counts
            // skipped observations instead, so the backoff is a pure function of
            // the observation stream.
            let health_log_path = path.clone();
            let _probe_health_effect = revision_state.on_probe_health_change(move |health| {
                if let ControllerProbeHealth::Degraded { unresolved_streak } = health {
                    agent_doc_ops_log_io::log_op(
                        &health_log_path,
                        &format!(
                            "idle_watch_controller_probe_degraded file={} unresolved_streak={} retry_after_observations={} action=hold_projection_and_back_off",
                            health_log_path.display(),
                            unresolved_streak,
                            agent_doc_supervisor::idle_revision::SUPPRESSED_OBSERVATIONS_BEFORE_RETRY,
                        ),
                    );
                }
            });
            let mut last_safety_revision_observation: Option<std::time::Instant> = None;
            let mut last_zombie_reap: Option<std::time::Instant> = None;
            let mut agent_change_frontmatter_refresh = AgentChangeFrontmatterRefresh::default();
        // `#binaryownedfinalize`: once finalize has durably captured a
        // response, this supervisor owns event-driven resumption of that exact
        // operation. A dedicated worker keeps repair/commit latency off the
        // queue-watch thread; `resume_worker` is the local keyed-single-flight
        // latch. Only a failed effect receives a timed retry edge.
    let mut resume_worker: Option<CapturedFinalizeResumeWorker> = None;
    // `#sdkdocumentselfheal`: queue markers are derived state. Reconcile them
    // once on supervisor start and after quiet document-delivery edges, but keep the
    // potentially slow editor/controller round trips off this watch thread.
    // The repair is one Lazily retained intent (`#implementlazilyowned`): the
    // schedule owns whether it is desired, when it is due, and its single
    // flight; the worker holds the claimed attempt.
    let mut queue_projection_self_heal_worker: Option<QueueProjectionSelfHealWorker> = None;
    let mut queue_projection_self_heal =
        crate::idle_watch_schedules::QueueProjectionSelfHealSchedule::new();
    let mut queue_projection_self_heal_superseded_through: Option<
        agent_doc_controller_io::project_controller::ControllerStatePlaneCursor,
    > = None;
    let mut queue_projection_self_heal_not_before =
        std::time::Instant::now() + QUEUE_PROJECTION_SELF_HEAL_QUIET;
    // A tight holder/controller retry. `None` keeps the 500ms poll and the
    // 2s typing quiet. Set only for a deferred reconcile of this document.
    let mut tight_reconcile_wake_at: Option<std::time::Instant> = None;
    // A retained closeout owns the document before derived queue repair. This
    // latch is refreshed from the authoritative captured-finalize key below;
    // it prevents two background writers from racing the same operator cut.
    let mut captured_finalize_presence = CapturedFinalizePresence::Unknown;
    // The retained resume is a Lazily intent (`#implementlazilyowned`): its
    // attempt number, due time, and per-outcome resets live in the schedule.
    let mut resume_retry = crate::idle_watch_schedules::CapturedFinalizeResumeSchedule::new();
    let resume_triggers = CapturedFinalizeResumeTriggers::new();
    let resume_signal_watch =
        spawn_captured_finalize_resume_signal_watch(path.clone(), Arc::clone(&stop)).ok();
    let document_delivery_signal_watch =
        spawn_document_delivery_signal_watch(path.clone(), Arc::clone(&stop)).ok();
    let operator_clear_signal_watch =
        spawn_operator_clear_signal_watch(path.clone(), Arc::clone(&stop)).ok();
    let mut document_delivery_debounce = DocumentDeliveryWakeDebounce::default();
    let mut document_delivery_reconcile_pending = false;
    // Cold-start inspection is the covering snapshot for a capture that
    // predates this supervisor. Afterwards, only controller state edges or an
    // effect-retry receipt re-arm inspection.
    let mut resume_key_refresh_pending = true;
    let mut last_resume_key_error_hash: Option<String> = None;
    let mut last_codex_terminal_probe = None;
    loop {
                if !sleep_with_stop(
                    &stop,
                    idle_watch_poll_delay(tight_reconcile_wake_at),
                ) {
                    return;
                }
                if shared.document_unclaimed() {
                    continue;
                }
                shared.registry_publication_retry.observe_idle_tick();
                publish_recycle_settled(&mut recycle_settle_publish);
                // `#adturnscopehotloop`: one turn-attribution memo per tick.
                //
                // Every `log_op` resolves a `turn=` id, and outside a scope that
                // resolution is `load_document_projection` — which, from this
                // process, is a **controller IPC round trip with a 5s timeout**.
                // A poll loop that logs several lines per tick was therefore
                // issuing several controller round trips per tick purely to
                // decorate its own log lines, feeding the saturation that then
                // made those round trips time out. Diagnostics must not perturb
                // the system they measure.
                //
                // A tick cannot span two turns, so the scope is exact rather
                // than a TTL guess, and it drops at the end of each iteration.
                let _turn_attribution = agent_doc_ops_log_io::begin_turn_attribution_scope();
                // A transcript-proven interrupt is a one-tick lifecycle edge.
                // Carry it across both turn probes so the queue drain can rearm
                // the exact head whose prior owner was canceled.
                let mut interrupted_turn_reclaimed = false;
                // `#lostrunningcontinue`: continue a lost running claim on every
                // tick, including while this pane's turn is in progress. The
                // flag records that fact and must not suppress recovery. This
                // is a claim-ledger read, not a cycle-state load.
                let _ = agent_doc_queue_io::lost_running::recover_lost_running_automatically(
                    &path, true,
                );
                // `#fixthrashingbackground`: the scope opens every tick, but the
                // attribution is resolved lazily — a quiescent tick that logs
                // nothing must not read the document projection at all. Priming
                // (`#0.35.413`, resolve before domain dispatch) happens below,
                // once the tick has passed the quiescent gates and is about to
                // dispatch.
                // `#idlequiet`: stale-binary convergence is the one check that
                // must remain prompt at every stage of a turn. Keep it ahead of
                // every quiescent fast-path gate; it is a local inode/stat probe
                // and does not touch the controller or editor.
        let supervisor_stale_fast = shared.refresh_binary_stale();
        let now = std::time::Instant::now();
        // Codex can write a terminal rollout record without a hook or a
        // document/actor revision. Probe the bounded external transcript even
        // when the otherwise quiet actor would skip the queue pipeline.
        if harness.binary == "codex"
            && last_codex_terminal_probe.is_none_or(|last| {
                now.duration_since(last) >= IDLE_WATCH_QUIESCENT_MAINTENANCE_INTERVAL
            })
        {
            last_codex_terminal_probe = Some(now);
            let generation = shared.child_turn_generation.lock().clone();
            observe_terminal_failure_for_owned_pane(
                &path,
                &shared,
                agent_doc_turn_status_io::HarnessFailureObservation::CodexTranscript {
                    generation: generation.as_deref(),
                },
                &mut session_log,
            );
        }
        if let Some(worker) = queue_projection_self_heal_worker.as_ref() {
            let attempt = worker.attempt.clone();
            match worker.result.try_recv() {
                Ok(Ok(QueueProjectionSelfHealWorkerOutcome {
                    projection:
                        agent_doc_queue_io::queue_cmd::QueueRuntimeProjectionOnceOutcome::Settled {
                            changed,
                        },
                    request,
                    mechanical_closeouts,
                    retained_projection_settled,
                    head_converged,
                    ..
                })) => {
                    queue_projection_self_heal_worker = None;
                    queue_projection_self_heal_superseded_through = None;
                    match agent_doc_queue_io::queue_cmd::clear_queue_projection_repair_request(
                        &path,
                        &request,
                    ) {
                        Ok(true) => queue_projection_self_heal.settled(&attempt),
                        Ok(false) => {
                            queue_projection_self_heal.settled(&attempt);
                            if agent_doc_queue_io::queue_cmd::load_queue_projection_repair_request(
                                &path,
                            )
                            .ok()
                            .flatten()
                            .is_some()
                            {
                                queue_projection_self_heal.request();
                            } else {
                                queue_projection_self_heal
                                    .withdraw("queue_projection_repair_request_absent", now);
                            }
                        }
                        Err(error) => {
                            let error = format!("{error:#}");
                            let retry_after_ms = defer_queue_projection_self_heal(
                                &mut queue_projection_self_heal,
                                &attempt,
                                &error,
                                now,
                                &mut queue_projection_self_heal_not_before,
                                &mut tight_reconcile_wake_at,
                            );
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "queue_projection_repair_request_clear_deferred file={} retry_after_ms={retry_after_ms} error={error}",
                                    path.display(),
                                ),
                            );
                        }
                    }
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "queue_projection_self_heal_completed file={} changed={} mechanical_closeouts={} retained_projection_settled={} head_converged={} authority=editor_crdt single_flight=true stop_independent=true",
                            path.display(), changed, mechanical_closeouts, retained_projection_settled, head_converged,
                        ),
                    );
                    if changed
                        || mechanical_closeouts > 0
                        || retained_projection_settled
                        || head_converged
                    {
                        document_delivery_reconcile_pending = true;
                        last_quiescent_maintenance = None;
                    }
                }
                Ok(Ok(QueueProjectionSelfHealWorkerOutcome {
                    projection:
                        agent_doc_queue_io::queue_cmd::QueueRuntimeProjectionOnceOutcome::Superseded,
                    terminal_delivery_cursor: Some(terminal_delivery_cursor),
                    ..
                })) => {
                    queue_projection_self_heal_worker = None;
                    // The operator's newer cut is authoritative. Retire every
                    // delivery edge through the losing CAS watermark, then run
                    // one new one-shot attempt after the full quiet window.
                    // Requiring yet another delivery edge loses the operator's
                    // final keystroke forever; immediate retry competes with
                    // typing. The durable request generation stays unchanged.
                    tight_reconcile_wake_at = None;
                    queue_projection_self_heal_not_before = queue_projection_self_heal
                        .superseded_after_quiet(
                            &attempt,
                            &format!(
                                "controller_generation={} plane_version={}",
                                terminal_delivery_cursor.controller_generation,
                                terminal_delivery_cursor.plane_version,
                            ),
                            QUEUE_PROJECTION_SELF_HEAL_QUIET,
                            now,
                        );
                    queue_projection_self_heal_superseded_through =
                        Some(terminal_delivery_cursor);
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "queue_projection_self_heal_superseded file={} action=retry_after_quiet authority=editor_crdt losing_edge_retired=true controller_generation={} plane_version={} retry_after_ms={}",
                            path.display(),
                            terminal_delivery_cursor.controller_generation,
                            terminal_delivery_cursor.plane_version,
                            QUEUE_PROJECTION_SELF_HEAL_QUIET.as_millis(),
                        ),
                    );
                }
                Ok(Ok(QueueProjectionSelfHealWorkerOutcome {
                    projection:
                        agent_doc_queue_io::queue_cmd::QueueRuntimeProjectionOnceOutcome::Superseded,
                    terminal_delivery_cursor: None,
                    ..
                })) => {
                    queue_projection_self_heal_worker = None;
                    tight_reconcile_wake_at = None;
                    queue_projection_self_heal.cancelled(
                        &attempt,
                        "missing_superseded_controller_watermark",
                        now,
                    );
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "queue_projection_self_heal_cancelled file={} action=await_new_document_edge error=missing_superseded_controller_watermark",
                            path.display(),
                        ),
                    );
                }
                Ok(Err(error)) => {
                    queue_projection_self_heal_worker = None;
                    let error = format!("{error:#}");
                    let retry_after_ms = defer_queue_projection_self_heal(
                        &mut queue_projection_self_heal,
                        &attempt,
                        &error,
                        now,
                        &mut queue_projection_self_heal_not_before,
                        &mut tight_reconcile_wake_at,
                    );
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "queue_projection_self_heal_deferred file={} retry_after_ms={retry_after_ms} error={error}",
                            path.display(),
                        ),
                    );
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    queue_projection_self_heal_worker = None;
                    let retry_after_ms = defer_queue_projection_self_heal(
                        &mut queue_projection_self_heal,
                        &attempt,
                        "queue projection self-heal worker disconnected",
                        now,
                        &mut queue_projection_self_heal_not_before,
                        &mut tight_reconcile_wake_at,
                    );
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "queue_projection_self_heal_deferred file={} retry_after_ms={retry_after_ms} error=queue projection self-heal worker disconnected",
                            path.display(),
                        ),
                    );
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if !supervisor_stale_fast {
            stale_recycle_deferral.observe(false);
            last_stale_recycle_reconcile = None;
        }
        let document_delivery_signal = document_delivery_signal_watch.as_ref().and_then(|watch| {
            let mut observed = false;
            while watch.result.try_recv().is_ok() {
                observed = true;
            }
            observed.then(|| {
                watch
                    .latest
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            })
            .flatten()
        });
        if let Some(signal) = document_delivery_signal {
            let newer_than_superseded = queue_projection_self_heal_superseded_through
                .is_none_or(|terminal| {
                    document_delivery_signal_is_newer_than(&signal, terminal)
                });
            if newer_than_superseded {
                queue_projection_self_heal_superseded_through = None;
                document_delivery_debounce.observe_edge(now);
            } else {
                agent_doc_ops_log_io::log_op(
                    &path,
                    &format!(
                        "queue_projection_self_heal_delivery_edge_retired file={} controller_generation={} plane_version={} reason=superseded_attempt_watermark",
                        path.display(),
                        signal.cursor.controller_generation,
                        signal.cursor.plane_version,
                    ),
                );
            }
        }
        if document_delivery_debounce.take_ready(now) {
            notify_open_cycle_live_turn_commit(&path);
            document_delivery_reconcile_pending = true;
            queue_projection_self_heal.request();
            let quiet_until = now + QUEUE_PROJECTION_SELF_HEAL_QUIET;
            // A holder retry already in progress is not blocked by typing in
            // an unrelated component. A superseded operator cut clears
            // `tight_reconcile_wake_at` before this, so that quiet stays the full window.
            queue_projection_self_heal_not_before = match tight_reconcile_wake_at {
                Some(retry_at) => quiet_until.min(retry_at),
                None => quiet_until,
            };
            let operator_gate_cleared = observe_captured_finalize_document_edge(
                &resume_triggers,
                &mut resume_retry,
                now,
            );
            resume_key_refresh_pending = true;
            last_quiescent_maintenance = None;
            if operator_gate_cleared
                && let Some(retained) = resume_retry.retained_key()
            {
                let event = format!(
                    "captured_finalize_resume_operator_gate_cleared file={} cycle_id={} capture_id={} response_sha256={} reason=controller_document_delivery_edge (#deliveryresumewake)",
                    path.display(),
                    retained.cycle_id,
                    retained.capture_id,
                    retained.response_sha256,
                );
                log_event(&mut session_log, &event);
                agent_doc_ops_log_io::log_op(&path, &event);
            }
        }
        // `#idleclearrestart`: a queued operator clear is a reconcile edge, so
        // the drain observes the deferral now rather than at the next document
        // edit.
        if operator_clear_signal_watch.as_ref().is_some_and(|watch| {
            let mut observed = false;
            while watch.result.try_recv().is_ok() {
                observed = true;
            }
            observed
        }) {
            document_delivery_reconcile_pending = true;
            last_quiescent_maintenance = None;
        }
        // `#steeringwake`: a held (still-being-typed) steering item asked for
        // exactly one re-observation once its settle window can elapse.
        if steering_recheck_at.is_some_and(|at| now >= at) {
            steering_recheck_at = None;
            document_delivery_reconcile_pending = true;
            last_quiescent_maintenance = None;
        }
        if queue_head_settle_recheck_at.is_some_and(|at| now >= at) {
            queue_head_settle_recheck_at = None;
            document_delivery_reconcile_pending = true;
            last_quiescent_maintenance = None;
        }
        let document_delivery_edge_due = document_delivery_reconcile_pending;
        if resume_signal_watch.as_ref().is_some_and(|watch| {
            let mut observed = false;
            while watch.result.try_recv().is_ok() {
                observed = true;
            }
            observed
        }) {
            let operator_gate_cleared = observe_captured_finalize_document_edge(
                &resume_triggers,
                &mut resume_retry,
                now,
            );
            // `#needsoperatorstateedge`: the trigger graph retires the
            // operator-required verdict on a document transition, so the
            // orchestration's own copy of that latch must retire with it.
            // `retry_cooldown_elapsed && !needs_operator` below is a second,
            // independent gate — leaving it set would keep
            // `captured_finalize_resume_should_start` false and reproduce the
            // deadlock the trigger fix removes.
            if operator_gate_cleared
                && let Some(retained) = resume_retry.retained_key()
            {
                let event = format!(
                    "captured_finalize_resume_operator_gate_cleared file={} cycle_id={} capture_id={} response_sha256={} reason=controller_document_state_edge (#needsoperatorstateedge)",
                    path.display(),
                    retained.cycle_id,
                    retained.capture_id,
                    retained.response_sha256,
                );
                log_event(&mut session_log, &event);
                agent_doc_ops_log_io::log_op(&path, &event);
            }
            resume_key_refresh_pending = true;
            last_quiescent_maintenance = None;
        }
        let finished_resume = resume_worker.as_ref().and_then(|worker| {
                    match worker.result.try_recv() {
                        Ok(outcome) => Some((worker.key.clone(), worker.attempt.clone(), outcome)),
                        Err(std::sync::mpsc::TryRecvError::Empty) => None,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => Some((
                            worker.key.clone(),
                            worker.attempt.clone(),
                    agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::RetryableEffect {
                        reason: "captured finalize resume worker disconnected".to_string(),
                    },
                        )),
                    }
                });
                if let Some((key, attempt, outcome)) = finished_resume {
                    resume_worker = None;
                    last_quiescent_maintenance = None;
                    match outcome {
                        agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed {
                            repair_outcome,
                } => {
                    captured_finalize_presence = CapturedFinalizePresence::Unknown;
                    resume_key_refresh_pending = true;
                    resume_retry.completed(&attempt, "committed");
                    resume_triggers.observe_operation(None);
                    let event = format!(
                                "captured_finalize_resume_committed file={} cycle_id={} capture_id={} response_sha256={} repair_outcome={} authority=editor_crdt",
                                path.display(),
                                key.cycle_id,
                                key.capture_id,
                                key.response_sha256,
                                repair_outcome,
                            );
                            log_event(&mut session_log, &event);
                            agent_doc_ops_log_io::log_op(&path, &event);
                        }
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Superseded => {
                    captured_finalize_presence = CapturedFinalizePresence::Unknown;
                    resume_key_refresh_pending = true;
                    resume_retry.completed(&attempt, "controller_superseded");
                    resume_triggers.observe_operation(None);
                            let event = format!(
                                "captured_finalize_resume_superseded file={} cycle_id={} capture_id={} response_sha256={}",
                                path.display(),
                                key.cycle_id,
                                key.capture_id,
                                key.response_sha256,
                            );
                            log_event(&mut session_log, &event);
                            agent_doc_ops_log_io::log_op(&path, &event);
                        }
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::RetainedDeliverySettled => {
                    captured_finalize_presence = CapturedFinalizePresence::Unknown;
                    resume_key_refresh_pending = true;
                    resume_retry.completed(&attempt, "retained_delivery_settled");
                    resume_triggers.observe_operation(None);
                    let event = format!(
                        "captured_finalize_retained_delivery_settled file={} cycle_id={} capture_id={} response_sha256={}",
                        path.display(), key.cycle_id, key.capture_id, key.response_sha256,
                    );
                    log_event(&mut session_log, &event);
                    agent_doc_ops_log_io::log_op(&path, &event);
                }
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::ClosedIgnoredPath => {
                    captured_finalize_presence = CapturedFinalizePresence::Unknown;
                    resume_key_refresh_pending = true;
                    // `#splicectlcommit`: terminal without a commit — stop
                    // retrying this capture, exactly like a commit receipt.
                    resume_retry.completed(&attempt, "closed_ignored_path");
                    resume_triggers.observe_operation(None);
                    let event = format!(
                        "captured_finalize_resume_closed_ignored_path file={} cycle_id={} capture_id={} response_sha256={} outcome=terminal_without_commit",
                        path.display(),
                        key.cycle_id,
                        key.capture_id,
                        key.response_sha256,
                    );
                    log_event(&mut session_log, &event);
                    agent_doc_ops_log_io::log_op(&path, &event);
                }
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::WaitingForSignal {
                    reason,
                } => {
                    resume_retry.awaiting_state_edge(&attempt);
                    let event = format!(
                        "captured_finalize_resume_waiting_for_state file={} cycle_id={} capture_id={} response_sha256={} reason_bytes={} reason_sha256={} action=await_controller_state_edge",
                        path.display(),
                        key.cycle_id,
                        key.capture_id,
                        key.response_sha256,
                        reason.len(),
                        agent_doc_hash::content_hash(&reason),
                    );
                    log_event(&mut session_log, &event);
                    agent_doc_ops_log_io::log_op(&path, &event);
                }
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::RetryAt {
                    reason,
                    retry_at_secs,
                } => {
                    let delay = captured_finalize_resume_retry_at_delay(
                        current_epoch_secs(),
                        retry_at_secs,
                    );
                    resume_retry.lease_held(&attempt, &key, delay, now);
                    let event = format!(
                        "captured_finalize_resume_lease_retry_scheduled file={} cycle_id={} capture_id={} response_sha256={} retry_at_secs={} delay_ms={} reason_bytes={} reason_sha256={} authority=editor_crdt no_force_disk=true",
                        path.display(),
                        key.cycle_id,
                        key.capture_id,
                        key.response_sha256,
                        retry_at_secs,
                        delay.as_millis(),
                        reason.len(),
                        agent_doc_hash::content_hash(&reason),
                    );
                    log_event(&mut session_log, &event);
                    agent_doc_ops_log_io::log_op(&path, &event);
                }
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::RetryableEffect {
                    reason,
                } => {
                            let (attempts, delay) = resume_retry.retry_after(
                                &attempt,
                                &key,
                                &reason,
                                |attempt| captured_finalize_effect_retry_delay(attempt, &reason),
                                now,
                            );
                            let event = format!(
                                "captured_finalize_resume_retry_scheduled file={} cycle_id={} capture_id={} response_sha256={} attempt={} delay_ms={} reason_bytes={} reason_sha256={} authority=editor_crdt no_force_disk=true controller_pressure_single_flight={}",
                                path.display(),
                                key.cycle_id,
                                key.capture_id,
                                key.response_sha256,
                                attempts,
                                delay.as_millis(),
                                reason.len(),
                                agent_doc_hash::content_hash(&reason),
                                delay >= CAPTURED_FINALIZE_CONTROLLER_PRESSURE_RETRY,
                            );
                            log_event(&mut session_log, &event);
                            agent_doc_ops_log_io::log_op(&path, &event);
                        }
                        agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Unlandable {
                            reason,
                            recovery,
                        } => {
                    // GH 90: the captured bytes can never land. Stop retrying
                    // this key — a state edge cannot change the verdict — and
                    // say exactly what unblocks it, once.
                    let already_reported = resume_retry.unlandable(&attempt, &key, &reason);
                    let reason_head =
                        agent_doc_supervisor::idle_watch::captured_finalize_resume_reason_head(
                            &reason,
                        );
                    let event = format!(
                        "captured_finalize_resume_unlandable file={} cycle_id={} capture_id={} response_sha256={} reason_bytes={} reason_sha256={} action=stop_retrying recovery=\"{recovery}\" reason_head=\"{reason_head}\"",
                        path.display(),
                        key.cycle_id,
                        key.capture_id,
                        key.response_sha256,
                        reason.len(),
                        agent_doc_hash::content_hash(&reason),
                    );
                    log_event(&mut session_log, &event);
                    agent_doc_ops_log_io::log_op(&path, &event);
                    if !already_reported {
                        eprintln!("[agent-doc] {reason}");
                    }
                        }
                        agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::NeedsOperator {
                            reason,
                        } => {
                    // `#retainconv`: the verdict declines to latch when a
                    // controller state edge landed while this attempt was in
                    // flight — that edge can never retire a verdict recorded
                    // after it. The retained intent holds the only latch.
                    let latched = resume_triggers.operator_verdict_latches();
                    // Either the operator gate owns the next attempt, or the
                    // already-pending state edge does. Neither wants a backoff
                    // edge published on top of it.
                    resume_retry.needs_operator_verdict(&attempt, &key, latched, &reason, now);
                    // `#needsoperatorstateedge`: carry a bounded, redacted head
                    // of the reason. A `reason_sha256` alone identifies the
                    // failure without ever explaining it, which is why the
                    // 2026-08-08 `haiven-dev.md` latch could not be diagnosed
                    // from 27 logged occurrences.
                    let reason_head =
                        agent_doc_supervisor::idle_watch::captured_finalize_resume_reason_head(
                            &reason,
                        );
                            let event = if latched {
                                format!(
                                    "captured_finalize_resume_needs_operator file={} cycle_id={} capture_id={} response_sha256={} reason_bytes={} reason_sha256={} action=retain_without_mutation retry_on=controller_document_state_edge reason_head=\"{reason_head}\"",
                                    path.display(),
                                    key.cycle_id,
                                    key.capture_id,
                                    key.response_sha256,
                                    reason.len(),
                                    agent_doc_hash::content_hash(&reason),
                                )
                            } else {
                                format!(
                                    "captured_finalize_resume_operator_gate_declined file={} cycle_id={} capture_id={} response_sha256={} reason_bytes={} reason_sha256={} action=retry_on_pending_state_edge reason=controller_document_state_edge_during_attempt reason_head=\"{reason_head}\" (#retainconv)",
                                    path.display(),
                                    key.cycle_id,
                                    key.capture_id,
                                    key.response_sha256,
                                    reason.len(),
                                    agent_doc_hash::content_hash(&reason),
                                )
                            };
                            log_event(&mut session_log, &event);
                            agent_doc_ops_log_io::log_op(&path, &event);
                            // Only a verdict that actually latched is the
                            // operator's problem; a declined one retries itself
                            // on the edge already pending (`#retainconv`).
                            if latched {
                                eprintln!(
                                    "{}",
                                    agent_doc_supervisor::idle_watch::captured_finalize_resume_operator_message(
                                        &path,
                                        &reason_head,
                                    )
                                );
                            }
                        }
                    }
                }
                let zombie_reap_due = last_zombie_reap
                    .is_none_or(|last| last.elapsed() >= IDLE_WATCH_ZOMBIE_REAP_INTERVAL);
                if zombie_reap_due {
                    let reaped = agent_doc_supervisor_process::detached_child::reap_historical_agent_doc_zombies();
                    last_zombie_reap = Some(now);
                    if reaped > 0 {
                        log_event(
                            &mut session_log,
                            &format!("idle_queue_watch_reaped_historical_controller_zombies count={reaped}"),
                        );
                    }
                }
                let actor_ready_fast = actor_state_is_ready(&shared);
                // `#steeringwake`: the busy→ready edge is a reconcile edge. Edits
                // made while the agent was busy were observed against a busy
                // pane; without this the idle pane re-derived nothing until the
                // next document revision or the 60s safety probe.
                if actor_ready_fast && !prev_actor_ready {
                    document_delivery_reconcile_pending = true;
                }
                prev_actor_ready = actor_ready_fast;
                let stale_recycle_reconcile_due = supervisor_stale_fast
                    && stale_recycle_reconcile_due(
                        stale_recycle_deferral.awaiting_turn_boundary(),
                        last_stale_recycle_reconcile,
                        now,
                    );
                // `#fixthrashingbackground`: the gh179 cadence only matters while
                // a cycle is open, and it is urgent maintenance — it bypasses
                // every quiescent gate and runs the whole idle pipeline (queue
                // head, steering wake, frontmatter refresh: full-document reads).
                // Unconditionally that was a full pipeline every 30 ticks (~17s
                // under load) on every idle supervisor. One cheap closeout read
                // per cadence decides whether there is anything to reclaim.
                let empty_preflight_reclaim_probe_due =
                    empty_preflight_reclaim_probe_due(empty_preflight_reclaim_ticks)
                        && empty_preflight_reclaim_candidate(
                            agent_doc_cycle_state_io::load_with_closeout_projection(&path)
                                .map(|state| state.is_some_and(|state| state.is_open()))
                                .ok(),
                            agent_doc_ipc_io::inflight_connection_handlers(),
                        );
                empty_preflight_reclaim_ticks = empty_preflight_reclaim_ticks.wrapping_add(1);
                let exclusive_supervisor_maintenance = context_reset_in_flight
                    || awaiting_clear_settle
                    || deferred_clear_armed
                    || shared.restart_reexec.load(Ordering::Relaxed);
                let urgent_maintenance = stale_recycle_reconcile_due
                    || empty_preflight_reclaim_probe_due
                    || exclusive_supervisor_maintenance;
        let maintenance_due = document_delivery_edge_due
            || last_quiescent_maintenance.is_none_or(|last| {
                last.elapsed() >= IDLE_WATCH_QUIESCENT_MAINTENANCE_INTERVAL
            });
        if resume_retry.take_due_edge(now) {
            resume_triggers.observe_effect_retry_due();
            resume_key_refresh_pending = true;
            last_quiescent_maintenance = None;
        }
        if maintenance_due && (resume_key_refresh_pending || resume_triggers.ready()) {
            match agent_doc_repair_command_io::captured_finalize_resume_key(&path) {
                Ok(Some(key)) => {
                    captured_finalize_presence = CapturedFinalizePresence::Present;
                    if queue_projection_self_heal_worker.is_some() {
                        // A newly retained closeout preempts derived repair.
                        // Dropping the worker cancels it and joins its thread,
                        // so captured-finalize admission cannot overlap the
                        // older queue projection CAS.
                        if let Some(worker) = queue_projection_self_heal_worker.take() {
                            queue_projection_self_heal.defer(
                                &worker.attempt,
                                "preempted by captured finalize",
                                std::time::Duration::ZERO,
                                now,
                            );
                        }
                        tight_reconcile_wake_at = None;
                        queue_projection_self_heal_not_before =
                            now + QUEUE_PROJECTION_SELF_HEAL_QUIET;
                        agent_doc_ops_log_io::log_op(
                            &path,
                            &format!(
                                "queue_projection_self_heal_preempted file={} reason=captured_finalize_present authority=controller",
                                path.display(),
                            ),
                        );
                    }
                    resume_key_refresh_pending = false;
                    last_resume_key_error_hash = None;
                    resume_triggers.observe_operation(Some(format!(
                        "{}:{}:{}",
                        key.cycle_id, key.capture_id, key.response_sha256
                    )));
                    // A different operation key is a fresh Lazily epoch.
                    resume_retry.observe_operation(&key);
                            let needs_operator = resume_retry.needs_operator();
                            let retry_cooldown_elapsed = resume_retry.is_due(now);
                            // GH 90: a deterministically unlandable capture
                            // is never re-attempted under the same key.
                            let unlandable = resume_retry.is_unlandable(&key);
                let facts = CapturedFinalizeResumeFacts {
                    captured_operation_present: true,
                    // Diagnostic only: a captured finalize must recover even
                    // while the Stop hook keeps the harness actor active. The
                    // worker acquires the closeout lease itself before any
                    // mutation (`#closeoutleaseresume`).
                    actor_ready: actor_ready_fast,
                                current_transition_pending: current_transition_pending_for_idle_queue(&path),
                                ipc_inflight: agent_doc_ipc_io::inflight_connection_handlers(),
                                worker_in_flight: resume_worker.is_some(),
                                retry_cooldown_elapsed: retry_cooldown_elapsed
                                    && !needs_operator
                                    && !unlandable,
                                controller_pressure_cooldown: agent_doc_controller_io::project_controller::controller_model_pressure_cooldown_active_for_doc(&path),
                        // A stale recycle is deferred while this capture's cycle
                        // is open. Blocking captured-finalize on that deferred
                        // recycle creates a closed wait: closeout waits for
                        // recycle while recycle waits for closeout. Keep the
                        // stale fact visible to policy, but only already-admitted
                        // exclusive maintenance suppresses the recovery effect.
                        stale_recycle_pending: stale_recycle_reconcile_due,
                        exclusive_supervisor_maintenance,
                    };
                    if resume_triggers.ready()
                        && captured_finalize_resume_should_start(facts)
                        && let Some(claimed) = resume_retry.claim(now)
                    {
                        match spawn_captured_finalize_resume_worker(
                            path.clone(),
                            key.clone(),
                            claimed.clone(),
                                ) {
                                    Ok(worker) => {
                                        let attempt = claimed.attempt();
                                        let event = format!(
                                            "captured_finalize_resume_started file={} cycle_id={} capture_id={} response_sha256={} attempt={} authority=editor_crdt no_force_disk=true",
                                            path.display(),
                                            key.cycle_id,
                                            key.capture_id,
                                            key.response_sha256,
                                            attempt,
                                        );
                                log_event(&mut session_log, &event);
                                agent_doc_ops_log_io::log_op(&path, &event);
                                resume_triggers.consume_attempt();
                                resume_worker = Some(worker);
                            }
                                    Err(err) => {
                                        resume_retry.retry_after(
                                            &claimed,
                                            &key,
                                            &format!("{err}"),
                                            captured_finalize_resume_retry_delay,
                                            now,
                                        );
                                        eprintln!(
                                            "[agent-doc] warning: failed to spawn captured finalize resume worker: {err}"
                                        );
                                    }
                                }
                            }
                }
                Ok(None) => {
                    captured_finalize_presence = CapturedFinalizePresence::Absent;
                    resume_key_refresh_pending = false;
                    last_resume_key_error_hash = None;
                    if resume_worker.is_none() {
                        resume_retry.clear(now);
                        resume_triggers.observe_operation(None);
                    }
                }
                Err(err) => {
                    captured_finalize_presence = CapturedFinalizePresence::Unknown;
                    resume_key_refresh_pending = false;
                    let reason = format!("{err:#}");
                            let reason_hash = agent_doc_hash::content_hash(&reason);
                            if last_resume_key_error_hash.as_deref() != Some(&reason_hash) {
                                last_resume_key_error_hash = Some(reason_hash.clone());
                                let event = format!(
                                    "captured_finalize_resume_key_error file={} reason_bytes={} reason_sha256={} action=retain_without_mutation",
                                    path.display(),
                                    reason.len(),
                                    reason_hash,
                                );
                                log_event(&mut session_log, &event);
                                agent_doc_ops_log_io::log_op(&path, &event);
                            }
                        }
                    }
                }
                // `#codexcapacityretry`: this observation must precede the
                // quiescent fast path. A capacity-stalled Codex pane is otherwise
                // exactly the stable/idle state that sleeps here forever.
                let capacity_observation = (harness.binary == "codex")
                    .then(|| {
                        supervisor_pane_payload_observation(&shared, "continue", &harness)
                    })
                    .flatten();
                let capacity_error_visible = capacity_observation.as_ref().is_some_and(
                    |observation| {
                        agent_doc_supervisor::detection::codex_model_capacity_error_visible(
                            &observation.content,
                        )
                    },
                );
                // One renderer error presentation authorizes one continuation.
                // A positive rendered observation without the error is the only
                // re-arm proof; a failed/partial capture must not duplicate it.
                if capacity_observation
                    .as_ref()
                    .is_some_and(|observation| observation.frame_rendered)
                    && !capacity_error_visible
                {
                    codex_model_capacity_error_armed = true;
                    codex_model_capacity_draft_refused_logged = false;
                }
                match agent_doc_supervisor::detection::codex_model_capacity_recovery_decision(
                    &harness.binary,
                    capacity_observation
                        .as_ref()
                        .map(|observation| observation.content.as_str()),
                    capacity_observation
                        .as_ref()
                        .map(|observation| observation.frame_rendered),
                    codex_model_capacity_error_armed,
                    codex_model_capacity_recovery_attempts,
                ) {
                    agent_doc_supervisor::detection::CodexModelCapacityRecoveryDecision::Retry => {
                        codex_model_capacity_error_armed = false;
                        codex_model_capacity_recovery_attempts =
                            codex_model_capacity_recovery_attempts.saturating_add(1);
                        // The same short recovery may already have a durable
                        // admission left by a prior accepted write. The exact
                        // renderer error plus a rendered frame independently
                        // prove that write did not recover this turn, so retire
                        // the matching projection before retrying.
                        let recovered_projection = shared
                            .clear_matching_prompt_dispatch_projection_for_retry(
                                "auto_trigger",
                                "continue",
                            );
                        let outcome =
                            auto_trigger_inject_command(&shared, &stop, "continue", &harness);
                        if outcome == AutoTriggerOutcome::DraftRefused {
                            // The composer held a draft. Do not spend one of the
                            // two recovery attempts, and keep the error armed so
                            // the same continue is sent once the draft is gone.
                            codex_model_capacity_recovery_attempts =
                                codex_model_capacity_recovery_attempts.saturating_sub(1);
                            codex_model_capacity_error_armed = true;
                            if !codex_model_capacity_draft_refused_logged {
                                codex_model_capacity_draft_refused_logged = true;
                                let event = format!(
                                    "codex_model_capacity_recovery_draft_refused file={} pane={} action=wait_for_clear_composer (#autotriggerdraftguard)",
                                    path.display(),
                                    shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                );
                                log_event(&mut session_log, &event);
                                agent_doc_ops_log_io::log_op(&path, &event);
                            }
                            continue;
                        }
                        let event = format!(
                            "codex_model_capacity_recovery file={} pane={} attempt={} max_attempts={} recovered_projection={} action=submit_continue result={:?} (#codexcapacityretry)",
                            path.display(),
                            shared.inject_pane.as_deref().unwrap_or("<pty>"),
                            codex_model_capacity_recovery_attempts,
                            agent_doc_supervisor::detection::CODEX_MODEL_CAPACITY_RECOVERY_MAX_ATTEMPTS,
                            recovered_projection,
                            outcome,
                        );
                        log_event(&mut session_log, &event);
                        agent_doc_ops_log_io::log_op(&path, &event);
                        if outcome == AutoTriggerOutcome::Cancelled {
                            return;
                        }
                        // Whether accepted or failed, do not mix ordinary queue
                        // drain/recycle effects into the same observation tick.
                        continue;
                    }
                    agent_doc_supervisor::detection::CodexModelCapacityRecoveryDecision::Exhausted
                        if !codex_model_capacity_recovery_exhausted_logged =>
                    {
                        codex_model_capacity_recovery_exhausted_logged = true;
                        let event = format!(
                            "codex_model_capacity_recovery_exhausted file={} pane={} attempts={} action=await_operator (#codexcapacityretry)",
                            path.display(),
                            shared.inject_pane.as_deref().unwrap_or("<pty>"),
                            codex_model_capacity_recovery_attempts,
                        );
                        log_event(&mut session_log, &event);
                        agent_doc_ops_log_io::log_op(&path, &event);
                    }
                    _ => {}
                }

                if idle_watch_fast_path_can_sleep(
                    queue_state_observed,
                    actor_ready_fast,
                    urgent_maintenance,
                    maintenance_due,
                ) {
                    continue;
                }
                if !actor_ready_fast {
                    last_quiescent_maintenance = None;
                }
                let skip_reprobe_due = drain_skip_tracking.needs_quiescent_reprobe();
                if actor_ready_fast && !urgent_maintenance && maintenance_due {
                    let safety_revision_due = last_safety_revision_observation.is_none_or(|last| {
                        now.duration_since(last) >= IDLE_WATCH_SAFETY_REVISION_INTERVAL
                    });
                    // Stable live documents arrive here for other bounded
                    // maintenance every five seconds. That is not evidence the
                    // queue projection changed, so do not probe the controller.
                    if !idle_watch_revision_observation_due(
                        document_delivery_edge_due,
                        skip_reprobe_due,
                        last_safety_revision_observation,
                        now,
                    ) {
                        last_quiescent_maintenance = Some(now);
                        continue;
                    }
                    // Receipt for the coalesced edge. From here this iteration
                    // owns the authoritative reconcile attempt; failures fall
                    // back to the bounded controller cooldown/full-reconcile path.
                    document_delivery_reconcile_pending = false;
                    let queue_controller_paused = agent_doc_queue_io::controller_pause::document_queue_controller_pause_reason(
                        &path,
                    )
                    .is_some();
                    let controller_in_cooldown = controller_degraded_until
                        .is_some_and(|until| now < until)
                        || agent_doc_controller_io::project_controller::controller_model_pressure_cooldown_active_for_doc(&path);
                    // `#idlerevisionreactive`: feed the observation in and read
                    // the derived answer back. Staleness and controller health are
                    // `Computed`s over this one write, so neither can drift out of
                    // step with the observation that produced it.
                    // `#idlerevisionreactive`: the derived backoff joins the
                    // caller's own suppression reasons. The cheap probe failing is
                    // already evidence the controller is struggling, so it backs
                    // off here rather than waiting for an expensive probe to fail
                    // too — and because the answer is derived from the observation
                    // stream, obeying it feeds the same stream that will clear it.
                    let suppress_controller_observation = queue_controller_paused
                        || controller_in_cooldown
                        || !revision_state.should_probe_controller();
                    revision_state.observe(idle_watch_revision_observation(
                        &path,
                        suppress_controller_observation,
                    ));
                    let revision_changed = revision_state.projection_stale();
                    if !idle_watch_projection_reconcile_due(
                        queue_state_observed,
                        document_delivery_edge_due,
                        revision_changed,
                        skip_reprobe_due,
                    ) {
                        if safety_revision_due {
                            last_safety_revision_observation = Some(now);
                        }
                        last_quiescent_maintenance = Some(now);
                        continue;
                    }
                    last_safety_revision_observation = Some(now);
                }
                // Turn attribution is resolved before domain dispatch, never on a
                // quiescent tick (`#fixthrashingbackground`): priming at the top
                // of every 500ms tick was a document-projection RPC per tick per
                // supervisor whether or not anything was logged or dispatched.
                agent_doc_ops_log_io::prime_turn_attribution(&path);
                // `#capproofbg`: a *pending* managed-capability proof no longer
                // stalls the idle-queue dispatch. Drain dispatch proceeds
                // immediately while the proof runs in the background; only a proven
                // FAILURE gates dispatch (via `capability_dispatch_blocker` in the
                // shared inject path), and that failure is surfaced asynchronously
                // through the session log + tmux `display-message`.
                let clear_cooldown_active = clear_cooldown_blocks_auto_dispatch(
                    &path,
                    &harness,
                    "idle_queue_watch",
                    &mut session_log,
                    &mut clear_cooldown_logged,
                );

                // `#stale-busy-after-auto-inject-no-clear`: poll-based self-heal
                // for a stale busy actor wedged over an idle pane. The
                // edge-triggered pty completion transition can miss an
                // injected turn's composer redraw after it returns, leaving the
                // actor `busy` with no further output to retrigger ready.
                // Re-derive ready from direct pane evidence so the session
                // never gets "truly stuck" needing a pane kill or
                // `session clear`.
                let actor_busy = actor_state_is_busy_or_starting(&shared);
                let pane_busy_cue = if actor_busy && !clear_cooldown_active {
                    supervisor_pane_has_busy_cue(&shared, &harness)
                } else {
                    None
                };
                // `#heldqueueenter`: a blocked wait holds prompts that are already
                // in the harness queue. Enter on the empty composer sends the top
                // one now. Only the owned pane, and only while that pane is busy.
                if pane_busy_cue == Some(true)
                    && agent_doc_supervisor_io::held_queue::held_queue_enter_due(
                        last_held_queue_enter,
                        std::time::Instant::now(),
                    )
                    && let Some(pane) = owned_pane_id(&shared)
                {
                    last_held_queue_enter = release_held_steering_queue(
                        &path,
                        pane,
                        &harness,
                        last_held_queue_enter,
                        &mut session_log,
                    );
                }
                let turn_active = actor_busy
                    && turn_active_for_owned_pane_with_idle_evidence(
                        &path,
                        &shared,
                        false,
                        &mut session_log,
                        &mut interrupted_turn_reclaimed,
                    );
                let dispatch_grace_active = actor_busy
                    && shared.prompt_dispatch_grace_active(std::time::Duration::from_secs(15));
                // `#watcherbusyrestart`: a probe that timed out is unknown, not
                // busy; it holds the debounce instead of restarting it.
                idle_busy_ticks = agent_doc_supervisor::idle_reconcile::next_stale_busy_idle_ticks(
                    idle_busy_ticks,
                    actor_busy,
                    clear_cooldown_active,
                    pane_busy_cue,
                    turn_active,
                    dispatch_grace_active,
                );
                let stale_busy_reconcile_due = stale_busy_idle_reconcile_decision(
                    actor_busy,
                    pane_busy_cue == Some(true),
                    turn_active,
                    dispatch_grace_active,
                    clear_cooldown_active,
                    idle_busy_ticks,
                    STALE_BUSY_RECONCILE_TICKS,
                );
                let stale_busy_reconcile_attempt = if stale_busy_reconcile_due {
                    attempt_stale_busy_idle_reconcile(
                        &shared,
                        &stale_busy_reconcile_effects,
                        |shared| {
                            shared.transition_actor_state(
                                agent_doc_controller::actor::ActorState::Ready,
                                "supervisor",
                                "idle_pane_reconcile",
                            )
                        },
                    )
                } else {
                    agent_doc_supervisor::idle_reconcile::StaleBusyReconcileAttempt::NotLicensed
                };
                if stale_busy_reconcile_attempt
                    == agent_doc_supervisor::idle_reconcile::StaleBusyReconcileAttempt::Unlanded
                {
                    // `#drainbusymask`: the repair write did not land, so the
                    // actor is still `Busy` over the idle pane. The key stays
                    // licensed; restart the debounce so the retry is paced, and
                    // log the first unlanded attempt of the episode only.
                    idle_busy_ticks = 0;
                    if !stale_busy_reconcile_unlanded_logged {
                        stale_busy_reconcile_unlanded_logged = true;
                        log_event(
                            &mut session_log,
                            &format!(
                                "idle_queue_watch_stale_busy_reconcile_unlanded harness={} pane={} action=retry_after_debounce",
                                harness.binary,
                                shared.inject_pane.as_deref().unwrap_or("<pty>"),
                            ),
                        );
                    }
                } else if stale_busy_reconcile_attempt
                    == agent_doc_supervisor::idle_reconcile::StaleBusyReconcileAttempt::Landed
                {
                    stale_busy_reconcile_unlanded_logged = false;
                    // Reset the one-shot prompt latch so a later genuine
                    // busy→ready edge still fires normally. Preserve the
                    // dispatch dedup: if the injected command returned without
                    // consuming the same active head, re-firing it every
                    // stale-busy reconcile tick loops the owner pane.
                    shared.prompt_visible_once.store(false, Ordering::Relaxed);
                    last_dispatched = reconcile_stale_busy_idle_queue_state(
                        last_dispatched,
                        &mut idle_busy_ticks,
                    );
                    log_event(
                        &mut session_log,
                        &format!(
                            "idle_queue_watch_stale_busy_reconciled harness={} pane={} after_ticks={}",
                            harness.binary,
                            shared.inject_pane.as_deref().unwrap_or("<pty>"),
                            STALE_BUSY_RECONCILE_TICKS
                        ),
                    );
                } else if stale_busy_reconcile_due {
                    idle_busy_ticks = 0;
                }

                let queue_pause_reason =
                    agent_doc_queue_io::controller_pause::document_queue_controller_pause_reason(
                        &path,
                    );
                let queue_controller_paused = queue_pause_reason.is_some();
                // A controller pause is the unattended flood guard. During a
                // pause/cooldown, disk may be consulted only when the editor is
                // detached. An attached editor with unavailable Lazily authority
                // yields `AuthorityUnavailable` and the drain simply waits.
                let now = std::time::Instant::now();
                let shared_controller_cooldown = agent_doc_controller_io::project_controller::controller_model_pressure_cooldown_active_for_doc(&path);
                let controller_in_cooldown = controller_degraded_until
                    .is_some_and(|until| now < until)
                    || shared_controller_cooldown;
                if shared_controller_cooldown {
                    controller_degraded_until = Some(now + IDLE_WATCH_CONTROLLER_BACKOFF);
                }
                let active_head_observation = if queue_controller_paused || controller_in_cooldown {
                    idle_watch_paused_queue_head(&path)
                } else {
                    let observation = idle_watch_active_queue_head(&path);
                    if agent_doc_document_realtime_io::controller_failed_within(
                        std::time::Duration::from_secs(2),
                    ) {
                        controller_degraded_until =
                            Some(now + IDLE_WATCH_CONTROLLER_BACKOFF);
                        if !controller_backoff_logged {
                            controller_backoff_logged = true;
                            log_event(
                                &mut session_log,
                                &format!(
                                    "idle_queue_watch_controller_backoff pane={} cooldown_secs={} reason=controller_degraded",
                                    shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                    IDLE_WATCH_CONTROLLER_BACKOFF.as_secs(),
                                ),
                            );
                            eprintln!(
                                "[agent-doc] idle-queue watch: backing off degraded project controller for {}s (attached editor queue authority paused)",
                                IDLE_WATCH_CONTROLLER_BACKOFF.as_secs()
                            );
                        }
                    } else {
                        // Controller responded cleanly — clear the one-shot
                        // latch so a *later* degradation logs again.
                        controller_backoff_logged = false;
                    }
                    observation
                };
                // `#stalereexecstarve`: the queue-drain section below has several
                // legitimate early exits — unavailable queue authority, an
                // in-flight context clear, a settling clear cooldown. Each one
                // used to `continue` the whole TICK, which also skipped the
                // binary-staleness publication and the stale-supervisor recycle
                // decision further down. A supervisor whose document authority
                // stayed unavailable therefore mapped a deleted binary
                // indefinitely: no recycle, no `⚠ STALE SUPERVISOR` marker, and
                // no `supervisor_binary_stale_*` receipt to diagnose it from.
                // Observed live on `src/sample-app/tasks/sampleorders.md`
                // (PID 4069526, four days on a deleted image while its
                // controller projection was unavailable and 227 CP recycle
                // requests went unanswered).
                //
                // The drain now runs inside a labeled block: an early exit
                // leaves the DRAIN, not the tick, and the recycle evaluation
                // below always runs. The facts the drain would have produced are
                // hoisted with conservative "nothing observed" defaults, which
                // is exactly what the recycle policy needs — a stale supervisor
                // at a safe checkpoint (`stale_recycle_safe_checkpoint`) does not
                // need a turn boundary or a pending head to recycle.
                let mut active_head: Option<String> = None;
                let mut prompt_visible = false;
                let mut prompt_observation: Option<(
                    agent_doc_supervisor::detection::IdleQueuePromptObservation,
                    Option<String>,
                )> = None;
                let mut turn_active = false;
                let mut route_submit_in_flight = false;
                let mut current_transition_pending = false;
                let mut turn_boundary = false;
                let mut head_pending = false;
                let mut drain_completed = false;
                // `#routemistookclaude`: the gate behind an early `break 'drain`.
                // The decision below still runs on the hoisted "nothing
                // observed" defaults, so it reads this instead of reporting
                // `SkipNoActiveHead` as a cleared skip.
                let mut drain_early_skip: Option<IdleDrainSkip> = None;
                let mut queue_head_settled = false;
                let mut deferred_same_head_retry = false;
                'drain: {
                if idle_watch_queue_observation_held_for_test() {
                    break 'drain;
                }
                // The head and its delivery-transition state come out of ONE
                // authority read (`#recycletransitionwedge`).
            record_idle_watch_queue_observation_attempt(
                &mut queue_state_observed,
                &mut last_quiescent_maintenance,
                actor_ready_fast,
                urgent_maintenance,
                now,
            );
            let active_transition = match active_head_observation {
                QueueHeadObservation::Observed { head, transition } => {
                    active_head = head;
                    transition
                }
                QueueHeadObservation::AuthorityUnavailable => {
                    if queue_authority_unavailable_blocks_idle_tick(
                        clear_cooldown_active,
                        awaiting_clear_settle,
                        context_reset_in_flight,
                    ) {
                        drain_early_skip = Some(IdleDrainSkip::new(
                            IdleDrainSkipGate::QueueAuthorityUnavailable,
                            None,
                            "",
                        ));
                        break 'drain;
                    }
                    IdleQueueTransition::Unresolved
                }
            };
            // `#steeringwake`: with no drainable head, unsurfaced settled
            // steering becomes the drain subject, so the same guarded dispatch
            // (prompt-ready per harness, no busy turn, drain-owner lease,
            // convergence gate, dedup) wakes the idle pane for it.
            if active_head.is_none()
                && actor_ready_fast
                && active_transition != IdleQueueTransition::Unresolved
            {
                match agent_doc_session_check_io::midturn_steering::observe_for_wake_with(
                    &path,
                    &mut steering_wake_carry,
                ) {
                    Ok(observation) => {
                        steering_wake_error_logged = false;
                        steering_recheck_at = observation
                            .recheck_after_ms
                            .map(|ms| now + std::time::Duration::from_millis(ms));
                        steering_wake.send(
                            agent_doc_supervisor::steering_wake::SteeringWakeEvent::Observed(
                                (!observation.items.is_empty()).then(|| {
                                    agent_doc_supervisor::steering_wake::SteeringWakeSet {
                                        fingerprint: observation.fingerprint.clone(),
                                        items: observation.items.len(),
                                    }
                                }),
                            ),
                        );
                    }
                    Err(err) => {
                        if !steering_wake_error_logged {
                            steering_wake_error_logged = true;
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "steering_wake_observe_failed file={} error={err:#} (#steeringwake)",
                                    path.display()
                                ),
                            );
                        }
                    }
                }
                active_head = agent_doc_supervisor::steering_wake::idle_drain_subject(
                    active_head,
                    steering_wake.subject(),
                );
            }
            let deferred_cycle_id = active_head
                .as_deref()
                .and_then(|head| committed_deferred_queue_cycle(&path, head));
            let previously_scheduled_deferred_cycle_id =
                last_scheduled_deferred_cycle_id.clone();
            (last_dispatched, last_scheduled_deferred_cycle_id) =
                agent_doc_queue::queue::rearm_queue_dispatch_for_deferred_cycle(
                    last_dispatched,
                    active_head.as_deref(),
                    deferred_cycle_id.as_deref(),
                    last_scheduled_deferred_cycle_id.as_deref(),
                );
            if last_scheduled_deferred_cycle_id
                != previously_scheduled_deferred_cycle_id
                && let (Some(cycle_id), Some(head)) = (
                    last_scheduled_deferred_cycle_id.as_deref(),
                    active_head.as_deref(),
                )
            {
                agent_doc_ops_log_io::log_op(
                    &path,
                    &format!(
                        "queue_deferred_continuation_scheduled file={} cycle_id={} next_action=clear_or_restart_then_redispatch head_sha256={} (#deferredliveness)",
                        path.display(),
                        cycle_id,
                        agent_doc_hash::content_hash(head),
                    ),
                );
            }
            deferred_same_head_retry = deferred_cycle_id.is_some()
                && deferred_cycle_id.as_deref()
                    == last_scheduled_deferred_cycle_id.as_deref();
            if !auto_clear_baseline_refined
                && active_transition != IdleQueueTransition::Unresolved
            {
                auto_clear_baseline_refined = true;
                auto_clear_baseline = auto_clear_baseline.take().map(|baseline| {
                    refine_queue_auto_clear_generation_baseline(
                        &path,
                        baseline,
                        active_head.as_deref(),
                    )
                });
            }
            queue_continuation_triggers.observe_head(
                active_head.as_deref().map(agent_doc_hash::content_hash),
            );
            if last_scheduled_deferred_cycle_id != previously_scheduled_deferred_cycle_id {
                queue_continuation_triggers.observe_committed_deferral();
            }
            if active_head.is_none() {
                    context_reset_in_flight = false;
                    last_context_reset_head = None;
                }
                let actor_ready = actor_ready_fast;
                let ready_busy_reason = if active_head.is_some()
                    && actor_ready
                    && !clear_cooldown_active
                {
                    ready_busy_blocker_reason(&shared, &harness)
                } else {
                    None
                };
                if ready_busy_reason.is_some() {
                    ready_busy_ticks = ready_busy_ticks.saturating_add(1);
                } else {
                    ready_busy_ticks = 0;
                    ready_busy_logged_key = None;
                }
                let ready_busy_reconciled = ready_busy_conflict_reconcile_decision(
                    actor_ready,
                    ready_busy_reason.as_deref(),
                    clear_cooldown_active,
                    ready_busy_ticks,
                    STALE_BUSY_RECONCILE_TICKS,
                );
                if ready_busy_reconciled {
                    let reason = ready_busy_reason.as_deref().unwrap_or("unknown");
                    let head = active_head.as_deref().unwrap_or("unknown");
                    let key = (head.to_string(), reason.to_string());
                    if ready_busy_logged_key.as_ref() != Some(&key) {
                        let event = format!(
                            "owned_pane_ready_busy_conflict source=idle_queue_watch harness={} pane={} reason={:?} after_ticks={} head={:?}",
                            harness.binary,
                            owned_pane_label(&shared),
                            reason,
                            STALE_BUSY_RECONCILE_TICKS,
                            head
                        );
                        log_event(&mut session_log, &event);
                        agent_doc_ops_log_io::log_op(&path, &event);
                        ready_busy_logged_key = Some(key);
                    }
                }
                // `#routemistookclaude`: keep the classification, not only the
                // boolean, so a `SkipNotIdle` hold names what hid the prompt.
                prompt_observation = (!ready_busy_reconciled)
                    .then(|| idle_queue_prompt_observation(&shared, &harness));
                prompt_visible = ready_busy_reconciled
                    || prompt_observation
                        .as_ref()
                        .is_some_and(|(observation, _)| observation.visible());
                turn_active = turn_active_for_owned_pane_with_idle_evidence(
                    &path,
                    &shared,
                    prompt_visible,
                    &mut session_log,
                    &mut interrupted_turn_reclaimed,
                );

                // The old dispatch consumed this head's observation, but
                // Stop may have handed the still-live work to the supervisor.
                // Read the actor's receipt only at that stalled idle boundary.
                if prompt_visible
                    && !turn_active
                    && active_transition == IdleQueueTransition::Converged
                    && let Some(head) = active_head.as_deref()
                    && last_dispatched.as_deref() == Some(head)
                    && let Some(epoch) = pending_stop_queue_handoff_epoch(&path, head)
                    && queue_continuation_triggers.observe_stop_handoff(
                        &agent_doc_hash::content_hash(head), epoch,
                    )
                {
                    last_dispatched = None;
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!("stop_queue_handoff_rearmed stall_epoch={epoch} action=dispatch_same_head"),
                    );
                }

                let pending_explicit_send = if interrupted_turn_reclaimed {
                    match agent_doc_session_check_io::midturn_steering::current_cycle_has_pending_explicit_send(&path) {
                        Ok(pending) => pending,
                        Err(error) => {
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "interrupted_turn_queue_redrive_refused file={} reason=pending_explicit_send_unreadable error={} (#staleharnessturnlive #runsteer)",
                                    path.display(),
                                    format!("{error:#}").replace('\n', "\\n"),
                                ),
                            );
                            false
                        }
                    }
                } else {
                    false
                };
                let (rearmed_last_dispatched, interrupted_head_rearmed) =
                    agent_doc_queue::queue::rearm_queue_dispatch_after_interrupted_turn(
                        last_dispatched,
                        active_head.as_deref(),
                        interrupted_turn_reclaimed,
                        pending_explicit_send,
                    );
                last_dispatched = rearmed_last_dispatched;
                if interrupted_head_rearmed {
                    let head = active_head.as_deref().expect("rearmed queue head");
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "interrupted_turn_queue_redrive_armed file={} head_sha256={} action=rearm_same_head_dispatch (#staleharnessturnlive #runsteer)",
                            path.display(),
                            agent_doc_hash::content_hash(head),
                        ),
                    );
                }

                // `#agentreloadrestart` Phase 1a: detect a frontmatter `agent:`
                // change and log the boundary-gate decision. Re-resolve the
                // harness from CURRENT frontmatter and compare to the one this
                // supervisor launched with; on a change (deduped per new harness),
                // emit `harness_change_detected` + `agent_restart_boundary_gate`.
                // The restart execution itself (spawn the new harness fresh) is the
                // focused-cycle Phase 1b wiring; until then a detected change is
                // surfaced so `agent:` edits are observable + operator-verifiable.
                // `#harnessswitchstorm`: resolve `agent:` from the SAME authority the
                // restart executor re-resolves it from. This read used to be a bare
                // `std::fs::read_to_string`, i.e. the disk projection — while
                // `run.rs` re-reads the live editor buffer via
                // `try_resolve_current_document_content`. While an operator's `agent:`
                // edit sits in the editor buffer and has not landed on disk, the two
                // views disagree, and the disagreement is self-sustaining: the
                // detector reads the stale harness, requests a fresh restart, the
                // executor re-resolves the live one and logs
                // `agent_restart_respec_inert note=no_harness_change`, the relaunch
                // resets this thread's dedupe, and it all repeats. Observed
                // 2026-08-23 on `haiven-dev/tasks/backend.md`: an operator switched
                // codex -> claude and hit Restart Agent, and the supervisor relaunched
                // Claude Code six times in 30s (`old=claude new=codex` every ~5s)
                // until the buffer happened to reach disk. Disk stays the fallback
                // for a detached document, which is what the authority resolver
                // already returns for one.
                // `#agentfrontmatterrevisiongate`: materializing that authority is
                // a full CRDT/controller read. Reuse the idle watch's cheap revision
                // fingerprint so an unavailable queue authority cannot pull the same
                // unchanged text twice a second. The periodic reconcile re-observes
                // the compact revision as its fail-safe; it must not bypass an
                // unchanged identity and fan full-document reads across every idle
                // supervisor.
                let document_revision = revision_state.tracking().last_observed;
                let agent_change_revision = format!(
                    "document={};project={}",
                    document_revision.as_deref().unwrap_or("none"),
                    project_configuration_revision(&path)
                );
                let agent_change_refresh_due = agent_change_frontmatter_refresh
                    .due(Some(&agent_change_revision));
                let agent_change_view = (agent_change_restart_enabled && agent_change_refresh_due).then(|| {
                    match agent_doc_document_realtime_io::try_resolve_current_document_content(
                        &path,
                        "idle_watch_agent_change_frontmatter",
                    ) {
                        Ok(content) => (content, true),
                        Err(_) => (
                            std::fs::read_to_string(&path).unwrap_or_default(),
                            false,
                        ),
                    }
                });
                if agent_change_view.is_some() {
                    agent_change_frontmatter_refresh
                        .record(Some(&agent_change_revision));
                }
                if let Some((content, authoritative_view)) = agent_change_view
                    && let Ok((fm, _)) =
                        agent_doc_frontmatter_io::session::parse_for_file(&content, &path)
                {
                    let global = agent_doc_project_config_io::apply_project_defaults(
                        agent_doc_config::load().unwrap_or_default(),
                        &agent_doc_project_config_io::load_project_for_doc(&path),
                    );
                    let resolved = shared.resolve_document_harness(
                        fm.agent.as_deref(),
                        global.default_agent.as_deref(),
                    );
                    // `#restartagentharness`: a Restart Agent that launched the
                    // editor harness must not be undone by this watch while
                    // authority is still the harness that restart left behind.
                    // Convergence, or a newer authority, drops the hold and the
                    // comparison below follows that read.
                    let hold = shared.operator_restart_hold();
                    let decision = hold.as_ref().map(|hold| {
                        agent_doc_supervisor::harness_authority::operator_restart_hold_decision(
                            hold,
                            &resolved.binary,
                        )
                    });
                    let suppress_stale_authority = matches!(
                        decision,
                        Some(
                            agent_doc_supervisor::harness_authority::OperatorRestartHoldDecision::KeepEditor
                        )
                    );
                    if matches!(
                        decision,
                        Some(
                            agent_doc_supervisor::harness_authority::OperatorRestartHoldDecision::Converged
                                | agent_doc_supervisor::harness_authority::OperatorRestartHoldDecision::FollowAuthority
                        )
                    ) {
                        shared.set_operator_restart_hold(None);
                        operator_restart_hold_logged = false;
                    }
                    if suppress_stale_authority && !operator_restart_hold_logged {
                        operator_restart_hold_logged = true;
                        let editor_binary = hold
                            .as_ref()
                            .map(|hold| hold.editor_binary.as_str())
                            .unwrap_or("?");
                        agent_doc_ops_log_io::log_op(
                            &path,
                            &format!(
                                "restart_agent_editor_harness file={} editor_agent={} authority_agent={} action=hold_editor_agent #restartagentharness",
                                path.display(),
                                editor_binary,
                                resolved.binary,
                            ),
                        );
                    }
                    let harness_changed =
                        !suppress_stale_authority && resolved.binary != launch_harness_binary;
                    if harness_changed {
                        let decision = agent_change_restart_decision_from_view(
                            harness_changed,
                            agent_change_restart_enabled,
                            prompt_visible,
                            turn_active,
                            authoritative_view,
                        );
                        let already_logged =
                            agent_change_logged_for.as_deref() == Some(resolved.binary.as_str());
                        if !already_logged {
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "harness_change_detected file={} old={} new={} gate={:?}",
                                    path.display(),
                                    launch_harness_binary,
                                    resolved.binary,
                                    decision,
                                ),
                            );
                            log_event(
                                &mut session_log,
                                &format!(
                                    "agent_restart_boundary_gate old={} new={} decision={:?} prompt_visible={} turn_active={} note=phase1b_restart_triggered",
                                    launch_harness_binary,
                                    resolved.binary,
                                    decision,
                                    prompt_visible,
                                    turn_active,
                                ),
                            );
                            // Dedupe logging: only re-log when the resolved harness
                            // changes again (avoid per-tick spam for a standing change).
                            agent_change_logged_for = Some(resolved.binary.clone());
                        }

                        // `#agentreloadrestart` Phase 1b execution: at a quiet
                        // dispatch-ready boundary the policy returns `Restart` — fire
                        // the SAME restart signal the IPC restart uses. The supervisor
                        // restart loop (run.rs) then re-reads current frontmatter,
                        // re-resolves the harness spec, sees the changed binary, and
                        // spawns the new harness FRESH (`agent_restart_performed`).
                        // Never interrupt an in-flight turn: `WaitForBoundary` waits
                        // for the next idle tick. Deduped so a standing change cannot
                        // re-request a restart every tick.
                        let already_requested = agent_change_restart_requested_for.as_deref()
                            == Some(resolved.binary.as_str());
                        // `#harnessswitchstorm`: a respawn kills the operator's live
                        // agent, so a detection the policy will not stand behind is
                        // logged once and held rather than acted on.
                        if decision == AgentChangeRestartAction::AwaitAuthoritativeView
                            && agent_change_restart_deferred_for.as_deref()
                                != Some(resolved.binary.as_str())
                        {
                            agent_change_restart_deferred_for = Some(resolved.binary.clone());
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "agent_restart_deferred file={} old={} new={} reason=non_authoritative_document_view action=await_editor_authority (#harnessswitchstorm)",
                                    path.display(),
                                    launch_harness_binary,
                                    resolved.binary,
                                ),
                            );
                        }
                        if decision == AgentChangeRestartAction::Restart
                            && !already_requested
                        {
                            shared.restart_reexec.store(false, Ordering::Relaxed);
                            // A harness change has no prior session in the NEW harness:
                            // request a FRESH restart (no `--continue`/`resume` args)
                            // rather than the default continue mode.
                            *shared.restart_mode.lock() = "fresh".to_string();
                            shared.restart_requested.store(true, Ordering::Relaxed);
                            agent_change_restart_requested_for = Some(resolved.binary.clone());
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "agent_restart_triggered file={} old={} new={} action=request_fresh_restart",
                                    path.display(),
                                    launch_harness_binary,
                                    resolved.binary,
                                ),
                            );
                            log_event(
                                &mut session_log,
                                &format!(
                                    "agent_restart_triggered old={} new={} action=request_fresh_restart",
                                    launch_harness_binary, resolved.binary,
                                ),
                            );
                        }
                    }
                }
                route_submit_in_flight =
                    match agent_doc_controller_io::project_controller::route_submit_in_flight_for_file(
                        &path,
                    ) {
                        Ok(active) => active,
                        Err(err) => {
                            if !route_submit_in_flight_logged {
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "idle_queue_watch_skipped harness={} reason=route_submit_projection_error file={} error={:?}",
                                        harness.binary,
                                        path.display(),
                                        err.to_string()
                                    ),
                                );
                                eprintln!(
                                    "[agent-doc] idle-queue watch: failed to inspect route-submit projection for {}: {err:#}",
                                    path.display()
                                );
                                route_submit_in_flight_logged = true;
                            }
                            true
                        }
                    };
                if route_submit_in_flight {
                    if !route_submit_in_flight_logged {
                        log_event(
                            &mut session_log,
                            &format!(
                                "idle_queue_watch_skipped harness={} reason=route_submit_in_flight file={}",
                                harness.binary,
                                path.display()
                            ),
                        );
                        agent_doc_ops_log_io::log_op(
                            &path,
                            &format!(
                                "idle_queue_watch_skipped file={} harness={} reason=route_submit_in_flight",
                                path.display(),
                                harness.binary
                            ),
                        );
                        route_submit_in_flight_logged = true;
                    }
            } else {
                route_submit_in_flight_logged = false;
            }
            // `#recycletransitionwedge`: the transition comes from the SAME
            // controller model read that produced `active_head` this tick — never a
            // second read (a per-tick extra controller round-trip is what
            // `#idlewatchctrlbackoff` exists to prevent) and never the supervisor's
            // own process-local relay registry, which can only ever miss.
            current_transition_pending =
                active_head.is_some() && active_transition == IdleQueueTransition::Pending;
            queue_head_settled = queue_head_dispatch_settle.observe(
                active_head.as_deref(),
                now,
                queue_head_settle_duration,
            );
            if current_transition_pending {
                if !current_transition_pending_logged {
                    log_event(
                        &mut session_log,
                        &format!(
                            "idle_queue_watch_skipped harness={} reason=current_transition_pending file={}",
                            harness.binary,
                            path.display()
                        ),
                    );
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "idle_queue_watch_skipped file={} harness={} reason=current_transition_pending",
                            path.display(),
                            harness.binary
                        ),
                    );
                    current_transition_pending_logged = true;
                }
            } else {
                current_transition_pending_logged = false;
            }
            let mut context_clear_projection =
                match agent_doc_controller_io::project_controller::queue_context_clear_in_flight_for_file(&path) {
                    Ok(projection) => projection,
                    Err(err) => {
                        log_event(
                            &mut session_log,
                            &format!(
                                "idle_queue_watch_skipped harness={} reason=context_clear_projection_error file={} error={:?}",
                                harness.binary,
                                path.display(),
                                err.to_string()
                            ),
                        );
                        eprintln!(
                            "[agent-doc] idle-queue watch: failed to inspect context-clear projection for {}: {err:#}",
                            path.display()
                        );
                        None
                    }
            };
    if let Some(projection) = context_clear_projection.as_ref()
        && !supervisor_background_context_clear_enabled()
        && !context_clear_projection_source_allows_supervisor_action(projection)
    {
                let source = projection.source.as_deref().unwrap_or("legacy");
                log_event(
                    &mut session_log,
                    &format!(
                        "idle_queue_watch_context_clear_projection_dropped harness={} reason=background_context_clear_disabled source={} target={} cmd=\"{}\"",
                        harness.binary, source, projection.target, projection.command
                    ),
                );
                agent_doc_ops_log_io::log_op(
                    &path,
                    &format!(
                        "idle_queue_watch_context_clear_projection_dropped file={} harness={} reason=background_context_clear_disabled source={} target={} cmd={:?}",
                        path.display(),
                        harness.binary,
                        source,
                        projection.target,
                        projection.command
                    ),
                );
                if let Err(err) =
                    agent_doc_controller_io::project_controller::clear_queue_context_clear_in_flight_for_file(&path)
                {
                    eprintln!(
                        "[agent-doc] idle-queue watch: failed to drop unsupported context-clear projection for {}: {err:#}",
                        path.display()
                    );
                }
                context_clear_projection = None;
            }
            let context_clear_pending = context_clear_projection.as_ref().and_then(|projection| {
                supervisor_pane_payload_already_pending(&shared, &projection.command, &harness)
            });
            if route_submit_in_flight && context_clear_projection.is_some() {
                if !context_clear_route_wait_logged {
                    if let Some(projection) = context_clear_projection.as_ref() {
                        log_event(
                            &mut session_log,
                            &format!(
                                "idle_queue_watch_context_clear_projection_wait harness={} reason=route_submit_in_flight target={} cmd=\"{}\" prompt_visible={} turn_active={}",
                                harness.binary,
                                projection.target,
                                projection.command,
                                prompt_visible,
                                turn_active
                            ),
                        );
                        agent_doc_ops_log_io::log_op(
                            &path,
                            &format!(
                                "idle_queue_watch_context_clear_projection_wait file={} harness={} reason=route_submit_in_flight target={} cmd={:?} prompt_visible={} turn_active={}",
                                path.display(),
                                harness.binary,
                                projection.target,
                                projection.command,
                                prompt_visible,
                                turn_active
                            ),
                        );
                    }
                    context_clear_route_wait_logged = true;
                }
            } else {
                context_clear_route_wait_logged = false;
            }
            if let Some(projection) = context_clear_projection.as_ref() {
                context_reset_in_flight = true;
                awaiting_clear_settle = true;
                last_context_clear_at = Some(projection.marked_secs);
            }
            // `#qflood2`: advance the post-`/clear` settle debounce. Require
            // consecutive fresh-idle polls (reset on any busy/non-idle tick)
            // so the next drain trigger is never injected into an in-flight
            // `/clear`. Once the cleared pane has settled, drop the gate so
            // the normal drain dispatches the head.
            let clear_settle = idle_queue_context_clear_in_flight_settle_ticks(
                IdleQueueContextClearInFlightSettleFacts {
                    awaiting_clear_settle,
                    prompt_visible,
                    turn_active,
                    route_submit_in_flight,
                    clear_already_pending: context_clear_pending,
                    settled_idle_ticks: clear_settle_idle_ticks,
                    settle_threshold: CLEAR_COOLDOWN_RESUME_IDLE_TICKS,
                },
            );
            clear_settle_idle_ticks = clear_settle.settled_idle_ticks;
            if let Some(projection) = context_clear_projection.as_ref() {
                let projection_key = projection
                    .head_sha256
                    .clone()
                    .unwrap_or_else(|| projection.marked_secs.to_string());
                let resubmit_key = format!("context_clear_projection:{projection_key}");
                match idle_queue_context_clear_in_flight_decision(
                    IdleQueueContextClearInFlightFacts {
                        projection_active: true,
                        prompt_visible,
                        turn_active,
                        route_submit_in_flight,
                        clear_already_pending: context_clear_pending,
                        already_resubmitted: last_pending_enter_resubmitted.as_deref()
                            == Some(resubmit_key.as_str()),
                        settled_idle_ticks: clear_settle_idle_ticks,
                        settle_threshold: CLEAR_COOLDOWN_RESUME_IDLE_TICKS,
                    },
                ) {
                    IdleQueueContextClearInFlightDecision::ResubmitPendingClear => {
                        let head_label = active_head
                            .as_deref()
                            .or(projection.head_sha256.as_deref())
                            .unwrap_or("<unknown>");
                        match idle_queue_resubmit_pending_payload(
                            &path,
                            &shared,
                            &harness,
                            "context_clear",
                            head_label,
                            &projection.command,
                        ) {
                            AutoTriggerOutcome::Sent => {
                                last_pending_enter_resubmitted = Some(resubmit_key);
                                context_reset_in_flight = true;
                                awaiting_clear_settle = true;
                                clear_settle_idle_ticks = 0;
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "idle_queue_watch_context_clear_projection_resubmit harness={} reason=clear_already_pending target={} cmd=\"{}\"",
                                        harness.binary, projection.target, projection.command
                                    ),
                                );
                                break 'drain;
                            }
                            AutoTriggerOutcome::Cancelled => return,
                            outcome => {
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "idle_queue_watch_context_clear_projection_resubmit_failed harness={} outcome={}",
                                        harness.binary,
                                        outcome.as_str()
                                    ),
                                );
                                break 'drain;
                            }
                        }
                    }
                    decision @ (IdleQueueContextClearInFlightDecision::WaitForIdle
                    | IdleQueueContextClearInFlightDecision::WaitForPendingClear
                    | IdleQueueContextClearInFlightDecision::AwaitSettle) => {
                        drain_early_skip = Some(IdleDrainSkip::new(
                            IdleDrainSkipGate::ContextClearInFlight,
                            active_head.as_deref(),
                            format!("wait={decision:?} cmd={:?}", projection.command),
                        ));
                        break 'drain;
                    }
                    IdleQueueContextClearInFlightDecision::Settled => {
                        if let Err(err) =
                            agent_doc_controller_io::project_controller::clear_queue_context_clear_in_flight_for_file(&path)
                        {
                            eprintln!(
                                "[agent-doc] idle-queue watch: failed to clear context-clear projection for {}: {err:#}",
                                path.display()
                            );
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "idle_queue_watch_context_clear_projection_clear_failed file={} error={:?}",
                                    path.display(),
                                    err.to_string()
                                ),
                            );
                        } else {
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "idle_queue_watch_context_clear_projection_cleared file={} harness={} after_ticks={}",
                                    path.display(),
                                    harness.binary,
                                    CLEAR_COOLDOWN_RESUME_IDLE_TICKS
                                ),
                            );
                        }
                    }
                    IdleQueueContextClearInFlightDecision::Ignore => {}
                }
            }
            if clear_settle.settled_now {
                // `#bgclearpolicy`: any settled clear (operator, queued `/clear`,
                // or auto-clear) leaves a fresh context.
                auto_clear_baseline =
                    Some(queue_auto_clear_baseline_now(&path, active_head.as_deref()));
                awaiting_clear_settle = false;
                clear_settle_idle_ticks = 0;
                shared.transition_actor_state(
                    agent_doc_controller::actor::ActorState::Ready,
                    "supervisor",
                    "context_clear_settled",
                );
                log_event(
                    &mut session_log,
                    &format!(
                            "idle_queue_watch_clear_settled harness={} after_ticks={}",
                            harness.binary, CLEAR_COOLDOWN_RESUME_IDLE_TICKS
                        ),
                    );
                }

                // `#clearcontresume`: a lingering manual clear cooldown projection must not
                // suppress an active go-mode queue drain forever. The cooldown's
                // only job is to avoid dispatching into an in-flight `/clear`;
                // once the cleared pane has settled to a fresh idle prompt for
                // `CLEAR_COOLDOWN_RESUME_IDLE_TICKS` consecutive polls and a head
                // is waiting (and no operator-deferred clear is pending — that
                // path owns its own resume), auto-expire the cooldown so the
                // recycle + clear is a continuation step, not a stall.
                if clear_cooldown_active
                    && active_head.is_some()
                    && prompt_visible
                    && !turn_active
                    && !route_submit_in_flight
                {
                    clear_cooldown_idle_ticks = clear_cooldown_idle_ticks.saturating_add(1);
                } else {
                    clear_cooldown_idle_ticks = 0;
                }
                let deferred_operator_clear_pending =
                    agent_doc_controller_io::project_controller::queue_context_clear_deferred_operator_for_file(&path)
                        .ok()
                        .flatten()
                        .is_some();
                if clear_cooldown_resume_ready(
                    clear_cooldown_active,
                    active_head.is_some(),
                    prompt_visible,
                    turn_active,
                    deferred_operator_clear_pending,
                    clear_cooldown_idle_ticks,
                    CLEAR_COOLDOWN_RESUME_IDLE_TICKS,
                ) {
                    match agent_doc_controller_io::project_controller::clear_queue_context_clear_manual_cooldown_for_file(&path) {
                        Ok(_) => {
                            clear_cooldown_idle_ticks = 0;
                            clear_cooldown_logged = false;
                            last_dispatched = None;
                            log_event(
                                &mut session_log,
                                &format!(
                                    "idle_queue_watch_clear_cooldown_resumed harness={} head={:?} after_ticks={}",
                                    harness.binary,
                                    active_head.as_deref().unwrap_or("<unknown>"),
                                    CLEAR_COOLDOWN_RESUME_IDLE_TICKS
                                ),
                            );
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "idle_queue_watch_clear_cooldown_resumed file={} harness={} head={:?}",
                                    path.display(),
                                    harness.binary,
                                    active_head.as_deref().unwrap_or("<unknown>")
                                ),
                            );
                            eprintln!(
                                "[agent-doc] idle-queue watch: clear cooldown settled — resuming active go-mode queue drain for {}",
                                path.display()
                            );
                            // Re-evaluate next tick with the cooldown cleared so
                            // the normal drain decision dispatches the head.
                            break 'drain;
                        }
                        Err(err) => {
                            eprintln!(
                                "[agent-doc] idle-queue watch: failed to settle clear cooldown projection for {}: {err:#}",
                                path.display()
                            );
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "idle_queue_watch_clear_cooldown_resume_failed file={} error={:?}",
                                    path.display(),
                                    err.to_string()
                                ),
                            );
                        }
                    }
                }

                // R3 (#ctlrecycle) / #suprecyclequeue / #supselfheal: recycle this
                // supervisor onto a freshly-installed binary at a turn boundary. On unix
                // the recycle is a blue/green `execve`-preserve-child hot-reload that
                // keeps the live agent child + pane, so it now defaults ON
                // (`resolve_supervisor_auto_recycle`): a stale supervisor self-retires at
                // the next turn/queue boundary instead of re-filing File Cache Conflict /
                // IPC-drift dialogs forever. Operators opt out with a falsey
                // `AGENT_DOC_SUPERVISOR_AUTO_RECYCLE` / frontmatter / project knob, which
                // drops back to surfacing staleness once (`Detect`) for a deliberate
                // restart. A turn boundary is a dispatch-ready prompt with no turn
                // running. When a queue
                // head is still waiting to drain, the *next* queue item is the
                // deliberate restart point, so we recycle immediately (the re-exec'd
                // image re-dispatches the pending head on the fresh binary); with no
                // head waiting we debounce so a brief idle gap between unrelated turns
                // never trips it.
                turn_boundary = prompt_visible && !turn_active;
                head_pending = active_head.is_some();
                // Derived queue/Todo state repairs after the delivery quiet
                // window, even while a long foreground turn remains active.
                // Captured-finalize and retained-write state still fence the
                // controller CAS. Before this supervisor auto-dispatches
                // another row, the
                // repair itself is background single-flight; while it owns the
                // projection edge, leave auto-dispatch parked but continue the
                // outer watch loop so recycle, operator input, and health
                // observation remain live.
                if queue_projection_self_heal_worker.is_some() {
                    drain_early_skip = Some(IdleDrainSkip::new(
                        IdleDrainSkipGate::QueueProjectionRepairInFlight,
                        active_head.as_deref(),
                        "",
                    ));
                    break 'drain;
                }
                if queue_projection_self_heal_can_start(
                    queue_projection_self_heal.is_pending(),
                    queue_projection_self_heal.is_due(now),
                    now >= queue_projection_self_heal_not_before,
                    captured_finalize_presence,
                ) && let Some(attempt) = queue_projection_self_heal.claim(now)
                {
                    let generation =
                        match agent_doc_queue_io::queue_cmd::queue_repair_generation(&path) {
                            Ok(generation) => generation,
                            Err(error) => {
                                let error = format!("{error:#}");
                                let retry_after_ms = defer_queue_projection_self_heal(
                                    &mut queue_projection_self_heal,
                                    &attempt,
                                    &error,
                                    now,
                                    &mut queue_projection_self_heal_not_before,
                                    &mut tight_reconcile_wake_at,
                                );
                                agent_doc_ops_log_io::log_op(
                                    &path,
                                    &format!(
                                        "queue_projection_self_heal_request_deferred file={} retry_after_ms={retry_after_ms} error={error}",
                                        path.display(),
                                    ),
                                );
                                break 'drain;
                            }
                        };
                    let request = match agent_doc_queue_io::queue_cmd::ensure_queue_projection_repair_request_without_wake(
                            &path,
                            generation,
                            "ordinary_projection_reconcile",
                        ) {
                        Ok(request) => request,
                        Err(error) => {
                            let error = format!("{error:#}");
                            let retry_after_ms = defer_queue_projection_self_heal(
                                &mut queue_projection_self_heal,
                                &attempt,
                                &error,
                                now,
                                &mut queue_projection_self_heal_not_before,
                                &mut tight_reconcile_wake_at,
                            );
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "queue_projection_self_heal_request_deferred file={} retry_after_ms={retry_after_ms} error={error}",
                                    path.display(),
                                ),
                            );
                            break 'drain;
                        }
                    };
                    match spawn_queue_projection_self_heal_worker(
                        path.clone(),
                        request,
                        attempt.clone(),
                    ) {
                        Ok(worker) => {
                            tight_reconcile_wake_at = None;
                            queue_projection_self_heal_worker = Some(worker);
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "queue_projection_self_heal_started file={} boundary=document_delivery_quiet authority=editor_crdt single_flight=true cas_attempts=1 quiet_ms={}",
                                    path.display(),
                                    QUEUE_PROJECTION_SELF_HEAL_QUIET.as_millis(),
                                ),
                            );
                        }
                        Err(error) => {
                            let error = error.to_string();
                            let retry_after_ms = defer_queue_projection_self_heal(
                                &mut queue_projection_self_heal,
                                &attempt,
                                &error,
                                now,
                                &mut queue_projection_self_heal_not_before,
                                &mut tight_reconcile_wake_at,
                            );
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "queue_projection_self_heal_spawn_deferred file={} retry_after_ms={retry_after_ms} error={error}",
                                    path.display(),
                                ),
                            );
                        }
                    }
                    drain_early_skip = Some(IdleDrainSkip::new(
                        IdleDrainSkipGate::QueueProjectionRepairInFlight,
                        active_head.as_deref(),
                        "",
                    ));
                    break 'drain;
                }
                // GH #243: a route that finds a protected duplicate supervisor
                // leaves a process-targeted request for this exact pid/pane. The
                // existing idle watcher is the lifecycle boundary that can safely
                // consume it: revalidate the authoritative owner and every live
                // protection before tearing down the harness and exiting. No route
                // retry or new polling loop is required.
                if let Some(pane) = shared.inject_pane.as_deref()
                    && let Some(request) = agent_doc_supervisor_io::duplicate_retirement::duplicate_retirement_request_for_current_process(
                        &path,
                        pane,
                    )
                {
                    let authority_matches = request.authoritative_owner != pane
                        && duplicate_retirement_authority_still_matches(
                            &path,
                            &request.authoritative_owner,
                        );
                    let protection =
                        duplicate_retirement_protection(pane, &harness, turn_boundary);
                    match agent_doc_supervisor::session_owner::deferred_duplicate_retirement_action(
                        authority_matches,
                        protection,
                    ) {
                        agent_doc_supervisor::session_owner::DeferredDuplicateRetirementAction::CancelAuthorityChanged => {
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "{}_deferred_cancelled file={} pane={} window={} owner={} reason=authoritative_owner_changed",
                                    request.event,
                                    path.display(),
                                    pane,
                                    request.window,
                                    request.authoritative_owner,
                                ),
                            );
                            agent_doc_supervisor_io::duplicate_retirement::clear_duplicate_retirement_request(
                                &path,
                                shared.supervisor_pid,
                            );
                        }
                        agent_doc_supervisor::session_owner::DeferredDuplicateRetirementAction::Wait(_) => {}
                        agent_doc_supervisor::session_owner::DeferredDuplicateRetirementAction::Retire => {
                            let child_pid = shared.child_pid.load(Ordering::Relaxed);
                            let event = format!(
                                "{}_closed file={} pane={} window={} owner={} supervisor_pid={} boundary=idle child_pid={}",
                                request.event,
                                path.display(),
                                pane,
                                request.window,
                                request.authoritative_owner,
                                shared.supervisor_pid,
                                child_pid,
                            );
                            log_event(&mut session_log, &event);
                            agent_doc_ops_log_io::log_op(&path, &event);
                            eprintln!(
                                "[agent-doc] closing duplicate supervisor pane {pane} (window {}) for {} at its safe idle boundary; authoritative owner pane {}",
                                request.window,
                                path.display(),
                                request.authoritative_owner,
                            );
                            agent_doc_supervisor_io::duplicate_retirement::clear_duplicate_retirement_request(
                                &path,
                                shared.supervisor_pid,
                            );
                            if let Some(identity) = shared.intentional_exit_identity() {
                                let marker = match agent_doc_supervisor_io::intentional_exit::record_intentional_exit(
                                    &identity,
                                    "duplicate_supervisor_retirement",
                                ) {
                                    Ok(decision) => decision.as_str().to_string(),
                                    Err(err) => format!(
                                        "failed error={}",
                                        format!("{err:#}").replace('\n', "\\n")
                                    ),
                                };
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "supervisor_intentional_exit signal=duplicate_supervisor_retirement marker={marker}"
                                    ),
                                );
                            }
                            #[cfg(unix)]
                            if child_pid > 0 {
                                unsafe {
                                    libc::kill(child_pid as libc::pid_t, libc::SIGTERM);
                                }
                            }
                            std::process::exit(0);
                        }
                    }
                }
                // `#supkill-a` — graceful, idle-gated self-kill. An external driver
                // (the CP / `admin kill-supervisor`) records a per-document request;
                // the supervisor honors it at a turn boundary by tearing down its
                // harness child and exiting cleanly (no relaunch — this is a kill, not
                // a recycle). A wedged supervisor that never reaches this point is
                // force-killed externally instead (`#supkill-b`). Checked before the
                // recycle decision so a kill request wins over a hot-reload.
                if agent_doc_supervisor::selfkill::supervisor_self_kill_action(
                    agent_doc_supervisor_io::selfkill::self_kill_requested(&path),
                    turn_boundary,
                ) {
                    let child_pid = shared.child_pid.load(Ordering::Relaxed);
                    log_event(
                        &mut session_log,
                        &format!(
                            "supervisor_self_killed file={} boundary=turn child_pid={} caller=self_watchdog",
                            path.display(),
                            child_pid,
                        ),
                    );
                    eprintln!(
                        "[agent-doc] supervisor self-kill requested; tearing down the harness child and exiting"
                    );
                    agent_doc_supervisor_io::selfkill::clear_self_kill_request(&path);
                    // `#gh133sigterm`: a requested kill is deliberate — record it so
                    // the controller watchdog does not resurrect this supervisor. A
                    // controller replacement that drove this kill clears it before
                    // cold-starting its successor.
                    if let Some(identity) = shared.intentional_exit_identity() {
                        let marker = match agent_doc_supervisor_io::intentional_exit::record_intentional_exit(
                            &identity,
                            "self_kill_request",
                        ) {
                            Ok(decision) => decision.as_str().to_string(),
                            Err(err) => format!("failed error={}", format!("{err:#}").replace('\n', "\\n")),
                        };
                        log_event(
                            &mut session_log,
                            &format!("supervisor_intentional_exit signal=self_kill_request marker={marker}"),
                        );
                    }
                    #[cfg(unix)]
                    if child_pid > 0 {
                        unsafe {
                            libc::kill(child_pid as libc::pid_t, libc::SIGTERM);
                        }
                    }
                    std::process::exit(0);
                }
                // `#supautoinstall` — dogfood auto-install rung. Default ON, but only for
                // an agent-doc dogfood session document (`install_crate_root` resolved). When a
                // finalize has committed a source edit (source mtime > installed binary
                // mtime), build+install at this turn boundary so the binary catches up; the
                // recycle block immediately below then sees the now-newer binary
                // (`process_binary_is_stale`) and hot-reloads onto it. The build runs HERE,
                // in the idle supervisor — never in the finalize client — which is what
                // root-fixes the mid-session-install drift (`#no-mid-session-install`).
                if !auto_install_disabled
                    && let Some(crate_root) = install_crate_root.as_ref()
                {
                    {
                        let source_newer = match (
                            agent_doc_fs::install_freshness::newest_crate_source_mtime_secs(
                                crate_root,
                            ),
                            agent_doc_controller_io::project_controller::current_binary_identity().ok(),
                        ) {
                            (Some(src), Some(bin)) => {
                                agent_doc_supervisor::config::source_newer_than_installed_binary(
                                    src,
                                    bin.modified_secs,
                                )
                            }
                            // Fail-open: any unreadable source/binary → not newer.
                            _ => false,
                        };
                        // An auto-install is a promotion boundary, not a build
                        // scratchpad. Installing from an in-progress dirty
                        // worktree can publish a half-edited binary and recycle
                        // every live session while its author is still typing.
                        // Wait for the source commit, then promote that stable
                        // checkout on the next idle boundary.
                        let source_ready = if source_newer {
                            match agent_doc_controller_io::project_controller::supervisor_auto_install_worktree_clean(crate_root) {
                                Ok(true) => {
                                    install_dirty_logged = false;
                                    true
                                }
                                Ok(false) => {
                                    if !install_dirty_logged {
                                        install_dirty_logged = true;
                                        log_event(
                                            &mut session_log,
                                            &format!(
                                                "supervisor_auto_install_deferred reason=source_worktree_dirty crate_root={}",
                                                crate_root.display()
                                            ),
                                        );
                                        eprintln!(
                                            "[agent-doc] supervisor auto-install deferred: {} has uncommitted changes; waiting for the source commit before promoting a binary",
                                            crate_root.display()
                                        );
                                    }
                                    false
                                }
                                Err(err) => {
                                    if !install_dirty_logged {
                                        install_dirty_logged = true;
                                        log_event(
                                            &mut session_log,
                                            &format!(
                                                "supervisor_auto_install_deferred reason=source_cleanliness_unproven crate_root={} error={err}",
                                                crate_root.display()
                                            ),
                                        );
                                        eprintln!(
                                            "[agent-doc] supervisor auto-install deferred: could not prove {} is a clean committed checkout ({err:#})",
                                            crate_root.display()
                                        );
                                    }
                                    false
                                }
                            }
                        } else {
                            install_dirty_logged = false;
                            false
                        };
                        let install_action = supervisor_install_action(
                            source_ready,
                            auto_install_enabled,
                            turn_boundary,
                        );
                        // A build is heavy → always debounce (no head-pending immediate
                        // path): a momentary idle gap mid-edit must never trip it.
                        let (do_install, next_install_since) =
                            agent_doc_controller::recycle::recycle_debounce_decision(
                                matches!(install_action, SupervisorInstallAction::Install),
                                install_stale_since,
                                std::time::Instant::now(),
                                recycle_grace,
                            );
                        install_stale_since = next_install_since;
                        if matches!(install_action, SupervisorInstallAction::Detect)
                            && !install_detected_logged
                        {
                            install_detected_logged = true;
                            log_event(
                                &mut session_log,
                                &format!(
                                    "supervisor_source_newer_detected pane={} auto_install=opted_out hint=set_AGENT_DOC_SUPERVISOR_AUTO_INSTALL_or_run_dogfood_refresh crate_root={}",
                                    shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                    crate_root.display(),
                                ),
                            );
                            eprintln!(
                                "[agent-doc] agent-doc source is newer than the installed binary and supervisor auto-install is opted OUT; set AGENT_DOC_SUPERVISOR_AUTO_INSTALL=1 or run the dogfood refresh to rebuild+install"
                            );
                        }
                        if do_install {
                            install_stale_since = None;
                            // Compilation leaves the existing supervisor and child
                            // dispatchable. Publish InFlight only at the guarded
                            // reexec boundary below; a failed/slow build must not
                            // block every document in this project from reopening.
                            log_event(
                                &mut session_log,
                                &format!(
                                    "supervisor_auto_install_started pane={} boundary=turn crate_root={}",
                                    shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                    crate_root.display(),
                                ),
                            );
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "supervisor_auto_install_started file={} crate_root={} caller=idle_watch",
                                    path.display(),
                                    crate_root.display(),
                                ),
                            );
                            eprintln!(
                                "[agent-doc] supervisor auto-install: rebuilding + installing agent-doc from {} so the next queue item runs on the freshly-committed source",
                                crate_root.display()
                            );
                            // #supinstallfeedback: tell the operator the pane is
                            // rebuilding (not stalled at the restart keepalive).
                            surface_supervisor_auto_install_status(
                                &shared,
                                SupervisorAutoInstallPhase::Started,
                            );
                            match agent_doc_controller_io::project_controller::run_supervisor_auto_install(crate_root) {
                                Ok(()) => {
                                    log_event(
                                        &mut session_log,
                                        "supervisor_auto_install_succeeded next=recycle_onto_fresh_binary",
                                    );
                                    agent_doc_ops_log_io::log_op(
                                        &path,
                                        &format!(
                                            "supervisor_auto_install_succeeded file={} next=recycle_onto_fresh_binary",
                                            path.display(),
                                        ),
                                    );
                                    eprintln!(
                                        "[agent-doc] supervisor auto-install succeeded; recycling onto the freshly-installed binary"
                                    );
                                    surface_supervisor_auto_install_status(
                                &shared,
                                        SupervisorAutoInstallPhase::Succeeded,
                                    );
                                }
                                Err(err) => {
                                    auto_install_disabled = true;
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "supervisor_auto_install_failed fallback=operator_refresh auto_install_disabled=true error={err}"
                                        ),
                                    );
                                    agent_doc_ops_log_io::log_op(
                                        &path,
                                        &format!(
                                            "supervisor_auto_install_failed file={} fallback=operator_refresh error={:?}",
                                            path.display(),
                                            err.to_string(),
                                        ),
                                    );
                                    eprintln!(
                                        "[agent-doc] supervisor auto-install failed ({err}); leaving the rebuild to the operator (run the dogfood refresh) — not re-attempting this session"
                                    );
                                    surface_supervisor_auto_install_status(
                                &shared,
                                        SupervisorAutoInstallPhase::Failed,
                                    );
                                }
                            }
                        }
                    }
                }
                    drain_completed = true;
                }
                let supervisor_stale = supervisor_stale_fast;
                // `#stalereexecstarve`: receipt for the fallthrough itself. Emitted
                // only when the drain bailed early AND the supervisor is stale —
                // exactly the state that used to starve silently — so a live check
                // can prove the guard is exercised without reading the source.
                if !drain_completed && supervisor_stale && !stale_drain_fallthrough_logged {
                    stale_drain_fallthrough_logged = true;
                    let event = format!(
                        "supervisor_stale_recycle_drain_fallthrough file={} pane={} reason=drain_early_exit_no_longer_skips_recycle (#stalereexecstarve)",
                        path.display(),
                        shared.inject_pane.as_deref().unwrap_or("<pty>"),
                    );
                    log_event(&mut session_log, &event);
                    agent_doc_ops_log_io::log_op(&path, &event);
                }
                // `#supkill-bg` blue/green drain-and-supersede: an explicit
                // `restart-supervisor` routed to the in-place reexec path
                // (`restart_reexec`, stamped stale by the IPC handler) drains its
                // in-flight turn, then hot-reloads onto the fresh binary IN PLACE at
                // the turn boundary — the default healthy restart that fixes the
                // `generation closed` / stale-supervisor `#fcc0` case without dropping
                // the live turn. Checked before the opt-in auto-recycle decision so a
                // deliberate operator restart always supersedes (no env opt-in needed).
                // `#midturn-recycle-resume`: a stale operator-requested replacement may
                // reexec during an open cycle only with an exact adopt-only child/PTY
                // handoff at a drained IPC/I/O checkpoint. Without that continuity it
                // still waits for the durable document cycle to close.
                // Cycle state is the durable topology edge. The idle watcher may
                // observe it but must not infer abandonment from elapsed time or a
                // scraped prompt: both api.md and fpe.md disproved that inference.
                let inflight = agent_doc_ipc_io::inflight_connection_handlers();
                let cycle_state = agent_doc_cycle_state_io::load_with_closeout_projection(&path)
                    .ok()
                    .flatten();
                let cycle_open = cycle_state.as_ref().is_some_and(|state| state.is_open())
                    || inflight > 0;
                let durable_response_captured = cycle_state
                    .as_ref()
                    .is_some_and(|state| state.has_durable_response_capture());
                // A durable open cycle is the generation-transition interlock. Prompt
                // idleness, supervisor staleness, and elapsed watch ticks cannot weaken
                // it: an uncaptured preflight may move only with the exact live child,
                // never through a kill/relaunch fallback.
                let effective_cycle_open = cycle_open;
                // `#gh179`: reclaim scheduling belongs to the idle supervisor,
                // not to the optional recycle path below. A recycle request can
                // produce one `DeferCycleOpen` and then disappear. The bounded
                // watch cadence keeps observing the cycle for a terminal harness
                // receipt without requiring a recycle request. A live-turn observation remains
                // an unconditional veto (`#reclaimliveturn`).
                if empty_preflight_reclaim_probe_due && effective_cycle_open {
                    let harness_turn_live = turn_active_for_owned_pane_with_idle_evidence(
                        &path,
                        &shared,
                        false,
                        &mut session_log,
                        &mut interrupted_turn_reclaimed,
                    );
                    let reclaim_outcome = if supervisor_may_reclaim_empty_preflight(
                        true,
                        harness_turn_live,
                    ) {
                        // The closeout-owner bit can be empty while a harness
                        // is still working. Reclaim only from its terminal receipt.
                        match agent_doc_repair_command_io::cancel_preflight_cycle_after_harness_turn_end(
                            &path,
                        ) {
                            Ok(outcome) => format!("{outcome:?}"),
                            Err(err) => {
                                eprintln!(
                                    "[agent-doc] warning: idle supervisor empty-preflight reclaim failed: {err:#}"
                                );
                                "error".to_string()
                            }
                        }
                    } else {
                        "protected_live_turn".to_string()
                    };
                    let event = format!(
                        "supervisor_empty_preflight_reclaim_probe file={} pane={} outcome={} harness_turn_live={} cadence_ticks={} (#gh179) (#reclaimliveturn)",
                        path.display(),
                        shared.inject_pane.as_deref().unwrap_or("<pty>"),
                        reclaim_outcome,
                        harness_turn_live,
                        EMPTY_PREFLIGHT_RECLAIM_TICK_INTERVAL,
                    );
                    log_event(&mut session_log, &event);
                    agent_doc_ops_log_io::log_op(&path, &event);
                }
                let stale_restart_safe_checkpoint =
                    stale_recycle_safe_checkpoint(supervisor_stale, inflight);
                let restart_action = supervisor_restart_action(
                    shared.restart_requested.load(Ordering::Relaxed),
                    shared.restart_reexec.load(Ordering::Relaxed),
                    turn_boundary,
                    stale_restart_safe_checkpoint,
                    effective_cycle_open,
                );
                // `#agentbehaviorcontract`: evaluate outside the reclaim probe.
                // Injection is once per delivery epoch, and only into a claimed
                // idle composer when this harness has a supervisor trigger.
                if empty_preflight_reclaim_probe_due {
                    if let Some(notice) = agent_doc_session_check_io::behavior_contract::idle_enforcement(
                        &path,
                        turn_boundary,
                        inflight,
                        None,
                    ) {
                        if notice.epoch != behavior_contract_epoch {
                            behavior_contract_epoch = notice.epoch;
                            let delivery = agent_doc_harness::behavior_contract::deliver_behavior_contract(
                                &harness.binary,
                                &notice.prompt,
                            );
                            let event = format!(
                                "behavior_contract_violation file={} harness={} idle={} epoch={} (#agentbehaviorcontract)",
                                path.display(),
                                delivery.harness,
                                delivery.idle_label(),
                                notice.epoch,
                            );
                            log_event(&mut session_log, &event);
                            agent_doc_ops_log_io::log_op(&path, &event);
                            if turn_boundary
                                && !head_pending
                                && !shared.document_unclaimed()
                                && delivery.injects_when_idle()
                            {
                                // A composer that still shows this reminder is
                                // handled inside the inject. An empty composer
                                // is a new epoch and must still be typed.
                                let outcome_label = auto_trigger_inject_command(
                                    &shared,
                                    &stop,
                                    &notice.prompt,
                                    &harness,
                                )
                                .as_str()
                                .to_string();
                                let injected = format!(
                                    "behavior_contract_inject file={} outcome={} (#agentbehaviorcontract)",
                                    path.display(),
                                    outcome_label,
                                );
                                log_event(&mut session_log, &injected);
                                agent_doc_ops_log_io::log_op(&path, &injected);
                            }
                        }
                    } else {
                        behavior_contract_epoch = 0;
                    }
                }
                #[cfg(unix)]
                let restart_reexec_child_refusal = if !reexec_recycle_disabled
                    && matches!(restart_action, SupervisorRestartAction::ReexecInPlace)
                {
                    shared.reexec_preserve_child_refusal()
                } else {
                    None
                };
                #[cfg(not(unix))]
                let restart_reexec_child_refusal: Option<
                    agent_doc_controller::recycle::ReexecPreserveChildRefusal,
                > = None;
                if let Some(refusal) = restart_reexec_child_refusal {
                    log_reexec_child_refusal(
                        &mut session_log,
                        &path,
                        &shared,
                        "restart_drain",
                        refusal, &mut reexec_child_refusal_logged);
                }
                if !reexec_recycle_disabled
                    && restart_reexec_child_refusal.is_none()
                    && matches!(restart_action, SupervisorRestartAction::ReexecInPlace)
                {
                    #[cfg(unix)]
                    {
                        let candidate_notes = supervisor_reexec_candidates()
                            .iter()
                            .map(|(path, note)| format!("{note}={}", path.display()))
                            .collect::<Vec<_>>()
                            .join(", ");
                        log_event(
                            &mut session_log,
                            &format!(
                                "supervisor_restart_drain_reexec via=execve_preserve_child boundary=turn pane={} child_pid={} master_fd={} current_exe={:?} candidates=[{candidate_notes}]",
                                shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                shared.child_pid.load(Ordering::Relaxed),
                                shared.master_fd.load(Ordering::Relaxed),
                                std::env::current_exe().ok(),
                            ),
                        );
                        agent_doc_ops_log_io::log_op(
                            &path,
                            &format!(
                                "supervisor_restart_drain_reexec file={} pane={} action=drain_and_supersede caller=operator",
                                path.display(),
                                shared.inject_pane.as_deref().unwrap_or("<pty>"),
                            ),
                        );
                        eprintln!(
                            "[agent-doc] supervisor restart: draining complete, hot-reloading onto freshly-installed agent-doc binary; preserving the live agent child via execve"
                        );
                        // `#jbdisprecycle`: refresh the CP recycle-in-flight graph
                        // immediately before the `execve` so a concurrent dispatch
                        // defers across the hot-reload boundary.
                        if let Err(err) =
                            agent_doc_controller_io::project_controller::supervisor_recycle_started_for_file(
                            &path,
                            agent_doc_supervisor::recycle_inflight::RECYCLE_INFLIGHT_RESTART,
                        ) {
                            eprintln!(
                                "[agent-doc] warning: failed to publish recycle-inflight before restart reexec: {err:#}"
                            );
                        }
                        let queue_auto_clear_handoff = queue_auto_clear_reexec_handoff(
                            &path,
                            auto_clear_baseline.as_ref(),
                            auto_clear_baseline_refined,
                        );
                        match supervisor_perform_reexec(
                            &shared,
                            true,
                            queue_auto_clear_handoff.as_deref(),
                        ) {
                            Ok(never) => match never {},
                            Err(SupervisorReexecError::Refused(refusal)) => {
                                log_reexec_child_refusal(
                                    &mut session_log,
                                    &path,
                                    &shared,
                                    "restart_drain",
                                    refusal, &mut reexec_child_refusal_logged);
                                settle_recycle_after_aborted_reexec(&path, "restart_drain", "refused");
                            }
                            Err(SupervisorReexecError::UnsafeIoHandoff(reason)) => {
                                settle_recycle_after_aborted_reexec(
                                    &path,
                                    "restart_drain",
                                    reason,
                                );
                                agent_doc_ops_log_io::log_op(
                                    &path,
                                    &format!(
                                        "supervisor_restart_reexec_deferred file={} pane={} reason={reason} action=retry_safe_io_boundary",
                                        path.display(),
                                        shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                    ),
                                );
                            }
                            Err(SupervisorReexecError::Io(err)) => {
                                settle_recycle_after_aborted_reexec(&path, "restart_drain", "io_error");
                                // A failed execve must NOT strand the restart. Clear the
                                // reexec intent so the in-process host loop's restart-kill
                                // condition fires and relaunches the child on the current
                                // binary (the restart still happens, pane survives), and
                                // disable further reexec attempts this lifetime.
                                shared.restart_reexec.store(false, Ordering::Relaxed);
                                reexec_recycle_disabled = true;
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "supervisor_restart_reexec_failed fallback=relaunch_current_binary error={err}"
                                    ),
                                );
                                agent_doc_ops_log_io::log_op(
                                    &path,
                                    &format!(
                                        "supervisor_restart_reexec_failed file={} pane={} fallback=relaunch_current_binary error={:?}",
                                        path.display(),
                                        shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                        err.to_string(),
                                    ),
                                );
                                eprintln!(
                                    "[agent-doc] supervisor restart execve hot-reload failed ({err}); relaunching on the current binary"
                                );
                            }
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        // No execve on non-unix: fall back to the normal relaunch.
                        shared.restart_reexec.store(false, Ordering::Relaxed);
                    }
                }
                // `#supselfheal` Phase 1: the policy owner now accepts an
                // `explicit_admin` override (an `agent-doc admin recycle` request
                // recycles a stale supervisor even when auto-recycle is opted OUT).
                // The `admin recycle` → route-owned-supervisor IPC adapter that flips
                // this to `true` is the queued follow-up (`#supselfheal-adminwire`);
                // until it lands the idle path keeps its current behavior.
                // `#turnsaferecycle` Goal 1 — an install fan-out
                // (`recycle_supervisors_all_projects_force`) writes a per-document
                // recycle-request marker so EVERY open supervisor observes the
                // install intent at its next idle boundary. The policy owner below
                // rechecks binary staleness before admission: fan-out delivery can
                // race the first reexec and must not recycle the fresh generation.
                // A consumed marker is cleared immediately before the `execve` below.
                // GH #121: a stale-supervisor request does not lapse while this
                // supervisor still runs replaced bytes; it used to expire during a
                // long open cycle and the requested recycle never executed.
                let own_binary_replaced =
                    agent_doc_fs::running_exe_build_for_pid(std::process::id())
                        .is_some_and(|build| build.unlinked);
                let recycle_request =
                    agent_doc_supervisor_io::recycle_request::live_recycle_request(
                        &file,
                        current_epoch_secs(),
                        supervisor_stale || own_binary_replaced,
                    );
                let recycle_requested = recycle_request.is_some();
                let stale_editor_replica_requested = recycle_request.as_ref().is_some_and(|request| {
                    request.reason
                        == agent_doc_supervisor::recycle_request::RECYCLE_REQUEST_STALE_EDITOR_REPLICA_TURN_STAGE
                });
                // `#lazily-recycle-request`: mirror the pending recycle/restart request
                // onto the lazily statechart (phase `Requested`) so route callers and
                // the editor observe the intent through the state subscription instead
                // of polling this marker file. Best-effort and idempotent — the
                // controller handler no-ops unless the chart is `Settled`, so
                // re-emitting while the request stays pending is cheap and burns no
                // epochs. Every recycle cause (admin, stale-preflight, install fan-out,
                // wedge) writes this marker, so this single point covers them all.
                if recycle_requested
                    && let Ok(canonical) = path.canonicalize()
                {
                    let reason = recycle_request
                        .as_ref()
                        .map(|request| request.reason.clone())
                        .unwrap_or_else(|| "supervisor_recycle_requested".to_string());
                    if let Err(err) =
                        agent_doc_controller_io::project_controller::supervisor_recycle_requested_for_file(
                            &canonical, &reason,
                        )
                    {
                        eprintln!(
                            "[agent-doc] idle-queue watch: failed to record recycle request on lazily statechart for {}: {err:#}",
                            canonical.display()
                        );
                    }
                }
                // `#supselfheal` Phase 2 (`#supselfheal-wedgetrigger`): read the
                // persisted editor-IPC wedge fact for the owned document. The
                // write/converge closeout path latches `degraded` after repeated
                // `send_failed`/`no_ack` against a nominally-active JB listener and
                // logs `write_wedged_supervisor_recycle_requested`; the supervisor
                // reads that latch here and combines it with its own staleness probe,
                // so a wedge against a stale binary recycles immediately instead of
                // waiting for an opt-in or an idle boundary that may never come.
                // `#midturn-wedge-recycle`: use the once-per-episode signal. It is
                // true only while the wedge is latched AND no recycle has yet been
                // attempted for this episode, so the recycle fires mid-turn (even on a
                // fresh binary) but at most once — the guard is latched on the marker
                // right before the execve below.
                let wedge_needs_recycle = path
                    .canonicalize()
                    .ok()
                    .map(|canonical| {
                        let project_root =
                            agent_doc_project_root_io::resolve_ipc_project_root(&canonical);
                        agent_doc_write_converge_io::editor_ipc_write_wedge_needs_recycle(
                            &project_root,
                            &canonical,
                        )
                    })
                    .unwrap_or(false);
                // A durable request carries an intent, not an unconditional proof
                // that its producer's cause still holds. Install fan-out and editor
                // health work can complete after this process has already reexeced;
                // admitting that late request as `explicit_admin` makes the fresh
                // generation reexec again. Re-observe the named cause here, at the
                // policy-owner boundary. True operator/force requests remain
                // unconditional.
                let recycle_request_cause_live = recycle_request.as_ref().is_some_and(|request| {
                    agent_doc_supervisor::recycle_request::recycle_request_cause_is_live(
                        &request.reason,
                        supervisor_stale || own_binary_replaced,
                        wedge_needs_recycle,
                        stale_editor_replica_requested,
                    )
                });
                if recycle_requested && !recycle_request_cause_live {
                    agent_doc_supervisor_io::recycle_request::clear_recycle_request(&file);
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "supervisor_recycle_request_settled_without_reexec file={} pane={} reason={} cause=no_longer_live",
                            path.display(),
                            shared.inject_pane.as_deref().unwrap_or("<pty>"),
                            recycle_request
                                .as_ref()
                                .map(|request| request.reason.as_str())
                                .unwrap_or("unknown"),
                        ),
                    );
                }
                let explicit_admin_recycle = recycle_request_cause_live;
                // Recycle a wedged OR stale supervisor at the FIRST AVAILABLE SAFE
                // intra-turn checkpoint, not merely at an idle prompt. A tick is a safe checkpoint when no
                // editor/controller or supervisor IPC connection is being handled:
                // an `execve` recycle there cannot sever an active patch apply or
                // prompt injection mid-flight. The effect rechecks under the IPC
                // handoff gate to close the decision-to-exec race. The wedge is already
                // capture-backed (the write closeout parked the response + retry patch
                // before latching the wedge), so an in-flight handler is the only unsafe
                // window. Off a safe checkpoint the recycle defers to the next tick and
                // re-checks — it still fires mid-turn (no wait for the full turn
                // boundary), just at the earliest point that cannot corrupt in-flight IO.
                let inflight_handlers = inflight;
                let inflight_supervisor_handlers =
                    agent_doc_supervisor_io::ipc::inflight_supervisor_handler_count();
                let output_filter_at_boundary = shared.io_handoff.output_filter_at_boundary();
                let at_safe_checkpoint = inflight_handlers == 0
                    && inflight_supervisor_handlers == 0
                    && output_filter_at_boundary;
                let stale_safe_checkpoint = stale_restart_safe_checkpoint;
                let recycle_checkpoint = SupervisorRecycleCheckpoint::from_observation(
                    turn_boundary || stale_safe_checkpoint,
                    at_safe_checkpoint,
                );
                let write_wedged = wedge_needs_recycle && at_safe_checkpoint;
                // `#stalesupresumedeadlock`: this generation's own captured
                // resume latched `needs_operator` while a recycle is already
                // due. Hand the retained capture to the replacement instead of
                // deferring on the open cycle that only the replacement can close.
                let stale_capture_resume_latched =
                    agent_doc_supervisor::lifecycle::stale_generation_capture_resume_needs_recycle(
                        supervisor_stale || own_binary_replaced,
                        resume_retry.needs_operator(),
                    );
                // `#gh181`: the cycle's own typed durable capture is already the
                // replay checkpoint accepted by generation-transition policy. A
                // stale/install-requested generation must not wait for a second
                // incidental signal after the one-shot wedge latch was spent or
                // when no editor replica exists to emit a stale-delivery request.
                let captured_cycle_refresh = captured_cycle_generation_refresh_due(
                    supervisor_stale || own_binary_replaced,
                    recycle_auto_enabled,
                    explicit_admin_recycle,
                    at_safe_checkpoint,
                    durable_response_captured,
                );
                let capture_backed_refresh = ((stale_editor_replica_requested
                    || stale_capture_resume_latched)
                    && at_safe_checkpoint)
                    || captured_cycle_refresh;
                // Only Unix can preserve the harness PTY child across the
                // supervisor's execve recycle. Non-Unix supervisors must not
                // advertise continuity that their replacement path cannot
                // provide (`reexec_preserve_child_refusal` is Unix-only).
                #[cfg(unix)]
                let live_child_handoff_ready =
                    shared.reexec_preserve_child_refusal().is_none();
                #[cfg(not(unix))]
                let live_child_handoff_ready = false;
                let generation_continuity = if write_wedged || capture_backed_refresh {
                    GenerationContinuity::CapturedResponse
                } else if effective_cycle_open && live_child_handoff_ready {
                    GenerationContinuity::PreservedHarnessChild
                } else {
                    GenerationContinuity::None
                };
                if captured_cycle_refresh {
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "supervisor_stale_captured_cycle_recycle file={} pane={} stale={} recycle_requested={} inflight={} action=recycle_at_safe_checkpoint reason=durable_response_capture_generation_transition (#gh181)",
                            path.display(),
                            shared.inject_pane.as_deref().unwrap_or("<pty>"),
                            supervisor_stale || own_binary_replaced,
                            explicit_admin_recycle,
                            inflight_handlers,
                        ),
                    );
                }
                if stale_capture_resume_latched {
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "supervisor_stale_capture_resume_recycle file={} pane={} stale={} recycle_requested={} inflight={} action={} reason=latched_resume_in_replaceable_generation (#stalesupresumedeadlock)",
                            path.display(),
                            shared.inject_pane.as_deref().unwrap_or("<pty>"),
                            supervisor_stale,
                            recycle_requested,
                            inflight_handlers,
                            if at_safe_checkpoint {
                                "recycle_at_safe_checkpoint"
                            } else {
                                "defer_until_safe_checkpoint"
                            },
                        ),
                    );
                }
                if wedge_needs_recycle && !at_safe_checkpoint {
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "supervisor_wedge_recycle_deferred_unsafe_checkpoint file={} pane={} inflight={} reason=await_safe_intra_turn_checkpoint (#midturn-wedge-recycle)",
                            path.display(),
                            shared.inject_pane.as_deref().unwrap_or("<pty>"),
                            inflight_handlers,
                        ),
                    );
                }
                if stale_editor_replica_requested {
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "supervisor_stale_editor_replica_recycle file={} pane={} inflight={} action={} reason=refresh_delivery_worker_preserve_capture (#editor-delivery-liveness)",
                            path.display(),
                            shared.inject_pane.as_deref().unwrap_or("<pty>"),
                            inflight_handlers,
                            if capture_backed_refresh {
                                "recycle_at_safe_checkpoint"
                            } else {
                                "defer_until_safe_checkpoint"
                            },
                        ),
                    );
                }
                let recycle_action = supervisor_recycle_action_with_continuity(
                    supervisor_stale,
                    recycle_auto_enabled,
                    recycle_checkpoint,
                    head_pending,
                    explicit_admin_recycle,
                    write_wedged,
                    capture_backed_refresh,
                    reexec_failed,
                    effective_cycle_open,
                    generation_continuity,
                );
                let open_cycle_preserved_child_refresh = effective_cycle_open
                    && matches!(
                        generation_continuity,
                        GenerationContinuity::PreservedHarnessChild
                    )
                    && matches!(recycle_action, SupervisorRecycleAction::RecycleImmediate);
                if open_cycle_preserved_child_refresh {
                    agent_doc_ops_log_io::log_op(
                        &path,
                        &format!(
                            "supervisor_open_cycle_child_preserving_recycle file={} pane={} cycle_open=true child_pid={} inflight={} output_filter_boundary={} action=execve_adopt_only (#midturn-live-child-recycle)",
                            path.display(),
                            shared.inject_pane.as_deref().unwrap_or("<pty>"),
                            shared.child_pid.load(Ordering::Relaxed),
                            inflight_handlers,
                            output_filter_at_boundary,
                        ),
                    );
                }
                match recycle_action {
                    SupervisorRecycleAction::DeferCycleOpen => {
                        if empty_preflight_reclaim_probe_due {
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "supervisor_recycle_deferred_cycle_open file={} pane={} stale={} inflight={} durable_response_captured={} reason=agent_doc_cycle_open reclaim_scheduled_independently=true (#midturn-recycle-resume) (#gh179)",
                                    path.display(),
                                    shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                    supervisor_stale,
                                    inflight_handlers,
                                    durable_response_captured,
                                ),
                            );
                        }
                    }
                    SupervisorRecycleAction::DeferUnsafeCheckpoint => {
                        agent_doc_ops_log_io::log_op(
                            &path,
                            &format!(
                                "supervisor_recycle_deferred_unsafe_checkpoint file={} pane={} stale={} cycle_open={} inflight={} reason=supervisor_ipc_inflight (#supboundarylivelock)",
                                path.display(),
                                shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                supervisor_stale,
                                effective_cycle_open,
                                inflight_handlers,
                            ),
                        );
                    }
                    _ => {}
                }
                // `#installstrandsreplica`: an install that landed mid-cycle
                // deferred its `reload_library` fan-out rather than retiring the
                // native generation that owns this document's Lazily replica.
                // The cycle is closed now, so publish it — this is the same
                // boundary the recycle gate above waits for, and it is what
                // keeps the deferral from needing an operator `admin reload-lib`.
                if !effective_cycle_open {
                    agent_doc_controller_io::project_controller::publish_pending_native_reload(
                        &path,
                    );
                }
                // `#midturn-wedge-recycle`: if this tick's recycle is being driven by a
                // proven editor-IPC wedge, latch the once-per-episode guard on the
                // dewedge marker BEFORE any recycle path runs — the `execve` below never
                // returns, so the fresh supervisor must not re-read the still-latched
                // wedge and recycle-loop. Latching for both the in-place recycle and the
                // kill+relaunch escalation covers every wedge-driven recycle path.
                if write_wedged
                    && matches!(
                        recycle_action,
                        SupervisorRecycleAction::RecycleImmediate
                            | SupervisorRecycleAction::EscalateKillRelaunch
                    )
                    && let Ok(canonical) = path.canonicalize()
                {
                    let project_root =
                        agent_doc_project_root_io::resolve_ipc_project_root(&canonical);
                    if let Err(err) = agent_doc_write_converge_io::mark_ipc_wedge_recycle_attempted(
                        &project_root,
                        &canonical,
                    ) {
                        eprintln!(
                            "[agent-doc] idle-queue watch: failed to latch wedge recycle guard for {}: {err:#}",
                            path.display()
                        );
                    }
                }
                // `#wd40` / `#staleloop-recycle-restart`: automate the manual
                // `make install` + `admin recycle` + end-turn the operator had to
                // run to force a stale supervisor onto a fresh binary during a
                // continuously self-draining session. The recycle above only fires
                // at a `turn_boundary` (`prompt_visible && !turn_active`), but a
                // self-driving `/loop` holds a fresh drain-owner lease AND keeps
                // the harness `turn_active` back-to-back, so the boundary is never
                // reached. When this supervisor is stale, a loop owns the drain,
                // and a recycle WOULD fire at a boundary, publish a controller
                // recycle-yield projection: the in-session loop reads it at its next
                // inter-item boundary (via `queue_continuation::detect` /
                // `session-check` / preflight), yields one boundary instead of
                // re-triggering, and the resulting idle turn lets the `execve`
                // recycle fire on its own. After the recycle the fresh supervisor
                // (no longer stale) clears the projection and the drain resumes.
                {
                    let drain_owner_active = agent_doc_queue_io::drain_owner::fresh_loop_drain_owner_lease(
                        &file,
                        current_epoch_secs(),
                    )
                    .is_some();
                    // Would a real recycle (or the Phase-3 escalation) fire if the
                    // boundary were reachable? A bare `Detect` (auto-recycle opted
                    // out, no admin/wedge) does NOT hot-reload, so yielding the loop
                    // for it would only stall the drain.
                    // `#midturn-recycle-resume`: this is the stale-intent question
                    // ("would a recycle EVER fire at a boundary?"), not the live-tick
                    // gate, so pass `cycle_open=false`. A transiently-open cycle must
                    // not suppress the yield request — the cycle closes momentarily and
                    // then the deferred recycle fires; suppressing the yield here would
                    // stall the drain for a stale binary that genuinely needs the loop
                    // to yield a boundary.
                    let would_recycle_at_boundary = !matches!(
                        supervisor_recycle_action(
                            supervisor_stale,
                            recycle_auto_enabled,
                            SupervisorRecycleCheckpoint::TurnBoundary,
                            head_pending,
                            explicit_admin_recycle,
                            write_wedged,
                            capture_backed_refresh,
                            reexec_failed,
                            false,
                        ),
                        SupervisorRecycleAction::None | SupervisorRecycleAction::Detect
                    );
                    // Never yield-loop a supervisor that can no longer converge: once
                    // the bounded kill+relaunch escalation is exhausted the recycle
                    // will never fire, so asking the loop to keep yielding would stall
                    // the drain forever. Fall through to the one-time operator-restart
                    // hint instead (`#supselfheal` Phase 3 exhaustion).
                    if !reexec_escalation_exhausted_logged
                        && stale_drain_recycle_yield_requested(
                            would_recycle_at_boundary,
                            drain_owner_active,
                            turn_boundary,
                        )
                    {
                        // Refresh the request every tick so it stays live until the
                        // loop yields; log once. The reason distinguishes a stale-binary
                        // swap from a fresh-binary state flush (`#wd40`: an explicit
                        // `admin recycle` restarts the process to clear a lagging CRDT
                        // projection even when the installed binary already matches).
                        let yield_reason = if supervisor_stale {
                            agent_doc_supervisor::recycle_yield::RECYCLE_YIELD_STALE_BINARY
                        } else {
                            agent_doc_supervisor::recycle_yield::RECYCLE_YIELD_STATE_FLUSH
                        };
                        if let Err(err) =
                            agent_doc_controller_io::project_controller::supervisor_recycle_yield_requested_for_file(
                                &path,
                                yield_reason,
                            )
                        {
                            eprintln!(
                                "[agent-doc] idle-queue watch: failed to publish recycle-yield request for {}: {err:#}",
                                path.display()
                            );
                        } else if !recycle_yield_requested_logged {
                            recycle_yield_requested_logged = true;
                            log_event(
                                &mut session_log,
                                &format!(
                                    "supervisor_recycle_yield_requested pane={} reason={yield_reason} turn_active={} drain_owner=loop note=loop_yields_to_let_execve_recycle_fire",
                                    shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                    turn_active,
                                ),
                            );
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "supervisor_recycle_yield_requested file={} pane={} reason={yield_reason} action=signal_loop_yield",
                                    path.display(),
                                    shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                ),
                            );
                            let cause = if supervisor_stale {
                                "supervisor binary is stale"
                            } else {
                                "an explicit admin recycle wants stale in-memory state flushed"
                            };
                            eprintln!(
                                "[agent-doc] {cause} while a self-draining loop owns the drain; requesting the in-session loop to yield one boundary so the recycle can hot-reload/restart at a clean boundary"
                            );
                        }
                    } else if !supervisor_stale {
                        // Post-recycle (or no longer stale): drop any leftover
                        // request so the loop resumes draining on the fresh binary.
                        // Reset the log latch so a later staleness can re-request.
                        if let Err(err) =
                            agent_doc_controller_io::project_controller::clear_supervisor_recycle_yield_for_file(&path)
                        {
                            eprintln!(
                                "[agent-doc] idle-queue watch: failed to clear recycle-yield request for {}: {err:#}",
                                path.display()
                            );
                        }
                        recycle_yield_requested_logged = false;
                    }
                }
                // `#supselfheal` Phase 3 (`#supselfheal-reexecescalate`): a stale
                // supervisor whose in-place `execve` already failed cannot converge by
                // re-execing again. Escalate to a bounded kill+relaunch of the harness
                // child — reusing the `#supkill-bg` drain-and-relaunch path (request a
                // non-reexec restart; it drains the in-flight turn first, so no live
                // turn is dropped) — instead of looping `continue_current_binary`
                // forever (the indefinite wedge this plan fixes). Bounded so a relaunch
                // that never clears the staleness cannot spin into an unbounded kill
                // loop; past the bound, fall back to continuing on the current binary
                // with a one-time operator-restart hint.
                if matches!(recycle_action, SupervisorRecycleAction::EscalateKillRelaunch) {
                    if reexec_escalation_within_bound(
                        reexec_escalation_attempts,
                        MAX_REEXEC_ESCALATIONS,
                    ) {
                        reexec_escalation_attempts += 1;
                        shared.restart_reexec.store(false, Ordering::Relaxed);
                        shared.restart_requested.store(true, Ordering::Relaxed);
                        log_event(
                            &mut session_log,
                            &format!(
                                "supervisor_reexec_escalate_kill_relaunch pane={} attempt={}/{} reason=reexec_failed",
                                shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                reexec_escalation_attempts,
                                MAX_REEXEC_ESCALATIONS,
                            ),
                        );
                        agent_doc_ops_log_io::log_op(
                            &path,
                            &format!(
                                "supervisor_reexec_escalate_kill_relaunch file={} pane={} attempt={}/{} action=request_kill_relaunch reason=reexec_failed",
                                path.display(),
                                shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                reexec_escalation_attempts,
                                MAX_REEXEC_ESCALATIONS,
                            ),
                        );
                        eprintln!(
                            "[agent-doc] supervisor in-place hot-reload failed; escalating to a kill+relaunch of the harness child (attempt {}/{}) to clear the wedge",
                            reexec_escalation_attempts, MAX_REEXEC_ESCALATIONS,
                        );
                    } else if !reexec_escalation_exhausted_logged {
                        reexec_escalation_exhausted_logged = true;
                        log_event(
                            &mut session_log,
                            &format!(
                                "supervisor_reexec_escalation_exhausted pane={} attempts={} fallback=continue_current_binary",
                                shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                reexec_escalation_attempts,
                            ),
                        );
                        agent_doc_ops_log_io::log_op(
                            &path,
                            &format!(
                                "supervisor_reexec_escalation_exhausted file={} pane={} attempts={} fallback=continue_current_binary",
                                path.display(),
                                shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                reexec_escalation_attempts,
                            ),
                        );
                        eprintln!(
                            "[agent-doc] supervisor kill+relaunch escalation exhausted after {} attempts; continuing on the current binary — restart this session to pick up the new build",
                            reexec_escalation_attempts,
                        );
                        if let Some(pane) = shared.inject_pane.as_deref() {
                            let _ = show_pane_message(
                                pane,
                                "3000",
                                "agent-doc: binary hot-reload + relaunch failed; restart this session to pick up the new build",
                            );
                        }
                    }
                    // The escalation owns this tick's recycle decision; the requested
                    // restart is consumed at the next tick's restart-action boundary.
                    continue;
                }
                // The idle-grace debounce only gates the no-head-pending path; an
                // inter-queue-item recycle bypasses it.
                let (recycle_debounced, next_recycle_since) =
                    agent_doc_controller::recycle::recycle_debounce_decision(
                        matches!(recycle_action, SupervisorRecycleAction::RecycleDebounced),
                        recycle_stale_since,
                        std::time::Instant::now(),
                        recycle_grace,
                    );
                recycle_stale_since = next_recycle_since;
                if matches!(recycle_action, SupervisorRecycleAction::Detect)
                    && !recycle_detected_logged
                {
                    recycle_detected_logged = true;
                    log_event(
                        &mut session_log,
                        &format!(
                            "supervisor_binary_stale_detected pane={} auto_recycle=opted_out hint=restart_or_unset_AGENT_DOC_SUPERVISOR_AUTO_RECYCLE",
                            shared.inject_pane.as_deref().unwrap_or("<pty>"),
                        ),
                    );
                    eprintln!(
                        "[agent-doc] supervisor is running a prior agent-doc binary and turn-boundary self-recycle is opted OUT; restart this session (or clear the falsey AGENT_DOC_SUPERVISOR_AUTO_RECYCLE / frontmatter / project knob) to pick up the new build"
                    );
                }
                // `#recycleidleonly` / `#eqmv`: a ROUTINE stale-binary recycle must
                // wait for a real turn boundary — a pending queue head does NOT
                // license recycling mid-turn (it only bypasses the idle-grace
                // debounce above). Policy + rationale live in
                // `agent_doc_controller::recycle`.
                let routine_recycle_deferred_intra_turn =
                    agent_doc_controller::recycle::routine_stale_recycle_deferred_intra_turn(
                        matches!(recycle_action, SupervisorRecycleAction::RecycleDebounced),
                        turn_boundary,
                    );
                let deferral_transition = stale_recycle_deferral
                    .observe(routine_recycle_deferred_intra_turn);
                if routine_recycle_deferred_intra_turn {
                    last_stale_recycle_reconcile = Some(std::time::Instant::now());
                } else {
                    last_stale_recycle_reconcile = None;
                }
                if matches!(
                    deferral_transition,
                    agent_doc_supervisor::idle_watch::StaleRecycleDeferralTransition::EnteredAwaitTurnBoundary
                ) {
                    log_event(
                        &mut session_log,
                        &format!(
                            "supervisor_binary_stale_recycle_deferred pane={} reason=await_turn_boundary (#recycleidleonly)",
                            shared.inject_pane.as_deref().unwrap_or("<pty>"),
                        ),
                    );
                }
                let do_recycle = !reexec_recycle_disabled
                    && !routine_recycle_deferred_intra_turn
                    && match recycle_action {
                        SupervisorRecycleAction::RecycleImmediate => true,
                        SupervisorRecycleAction::RecycleDebounced => recycle_debounced,
                        _ => false,
                    };
                // `#reexecdeadchild`: never hand a dead or about-to-be-replaced
                // child across `execve`. The host loop owns that exit/restart;
                // the next generation's watch recycles onto the fresh binary.
                #[cfg(unix)]
                let reexec_child_refusal = if do_recycle {
                    shared.reexec_preserve_child_refusal()
                } else {
                    None
                };
                #[cfg(not(unix))]
                let reexec_child_refusal: Option<
                    agent_doc_controller::recycle::ReexecPreserveChildRefusal,
                > = None;
                if let Some(refusal) = reexec_child_refusal {
                    log_reexec_child_refusal(&mut session_log, &path, &shared, "stale_recycle", refusal, &mut reexec_child_refusal_logged);
                }
                let mut reexec_document_ready = true;
                if do_recycle && reexec_child_refusal.is_none() {
                    if reexec_document_validation_retry_at.is_some_and(|retry_at| now < retry_at) {
                        reexec_document_ready = false;
                    } else {
                        // A recycle that stays pending
                        // re-ran this full read every tick — 354 reads of the
                        // 659 KB haiven-dev `sdk-dev.md` in one window, most
                        // of one unchanged revision. Probe the compact revision
                        // first (observed BEFORE the read, so a concurrent edit
                        // can only cost a re-read, never pair new text with a
                        // stale revision).
                        let revision = reexec_document_revision(&path);
                        let validation = if reexec_validation_memo_hit(
                            revision.as_ref(),
                            reexec_document_validated_revision.as_ref(),
                        ) {
                            Ok(())
                        } else {
                            let validation =
                                agent_doc_document_realtime_io::try_resolve_current_document_content(
                                    &path,
                                    "idle_watch_supervisor_reexec_preflight",
                                )
                                .and_then(|content| validate_supervisor_reexec_document(&content));
                            reexec_document_validated_revision =
                                validation.is_ok().then_some(revision).flatten();
                            validation
                        };
                        match validation {
                            Ok(()) => {
                                reexec_document_invalid_logged = false;
                                reexec_document_validation_retry_at = None;
                            }
                            Err(err) if supervisor_reexec_bypasses_document_failure(&err) =>
                            {
                                reexec_document_invalid_logged = false;
                                reexec_document_validation_retry_at = None;
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "supervisor_reexec_document_preflight_bypassed reason=sender_executable_replaced action=reexec_fresh_binary error={err:#} (#gh279)"
                                    ),
                                );
                                agent_doc_ops_log_io::log_op(
                                    &path,
                                    &format!(
                                        "supervisor_reexec_document_preflight_bypassed file={} pane={} reason=sender_executable_replaced action=reexec_fresh_binary error={err:#} (#gh279)",
                                        path.display(),
                                        shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                    ),
                                );
                            }
                            Err(err) => {
                                reexec_document_ready = false;
                                reexec_document_validation_retry_at =
                                    Some(now + REEXEC_DOCUMENT_VALIDATION_RETRY);
                                if !reexec_document_invalid_logged {
                                    reexec_document_invalid_logged = true;
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "supervisor_reexec_deferred reason=reentry_document_invalid action=continue_current_binary error={err:#}"
                                        ),
                                    );
                                    agent_doc_ops_log_io::log_op(
                                        &path,
                                        &format!(
                                            "supervisor_reexec_deferred file={} pane={} reason=reentry_document_invalid action=continue_current_binary error={err:#}",
                                            path.display(),
                                            shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
                if do_recycle
                    && reexec_child_refusal.is_none()
                    && reexec_document_ready
                {
                    // `#ctlrecycle` R3 — hot-reload onto the fresh binary IN PLACE via
                    // `execve`, preserving the live harness child + tmux pane. Falls
                    // back to a clean exit (child restarts) if the in-place swap cannot
                    // start.
                    let recycle_boundary = if matches!(
                        recycle_checkpoint,
                        SupervisorRecycleCheckpoint::SafeIntraTurn
                    ) {
                        "safe_intra_turn"
                    } else if head_pending {
                        "next_queue_item"
                    } else {
                        "idle"
                    };
                    #[cfg(unix)]
                    {
                        // Pre-attempt provenance so a recurring recycle failure is
                        // diagnosable even if the exec wedges: record the launch
                        // identity, current_exe, and the ordered candidate ladder
                        // the exec will walk.
                        let candidate_notes = supervisor_reexec_candidates()
                            .iter()
                            .map(|(path, note)| format!("{note}={}", path.display()))
                            .collect::<Vec<_>>()
                            .join(", ");
                        log_event(
                            &mut session_log,
                            &format!(
                                "supervisor_binary_stale_self_recycled via=execve_preserve_child boundary={} pane={} child_pid={} master_fd={} current_exe={:?} candidates=[{candidate_notes}]",
                                recycle_boundary,
                                shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                shared.child_pid.load(Ordering::Relaxed),
                                shared.master_fd.load(Ordering::Relaxed),
                                std::env::current_exe().ok(),
                            ),
                        );
                        agent_doc_ops_log_io::log_op(
                            &path,
                            &format!(
                                "supervisor_binary_stale_self_recycled file={} pane={} boundary={} via=execve_preserve_child child_pid={} master_fd={} candidates=[{candidate_notes}]",
                                path.display(),
                                shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                recycle_boundary,
                                shared.child_pid.load(Ordering::Relaxed),
                                shared.master_fd.load(Ordering::Relaxed),
                            ),
                        );
                        eprintln!(
                            "[agent-doc] supervisor hot-reloading onto freshly-installed agent-doc binary ({recycle_boundary}); preserving the live agent child via execve"
                        );
                        // `#jbdisprecycle`: refresh the CP recycle-in-flight graph
                        // immediately before the `execve` so a concurrent dispatch
                        // defers across the hot-reload boundary (this is the path
                        // that emits the `(next_queue_item)`/`(idle)` hot-reload
                        // lines seen in the live repro).
                        if let Err(err) =
                            agent_doc_controller_io::project_controller::supervisor_recycle_started_for_file(
                            &path,
                            agent_doc_supervisor::recycle_inflight::RECYCLE_INFLIGHT_AUTO_INSTALL,
                        ) {
                            eprintln!(
                                "[agent-doc] warning: failed to publish recycle-inflight before self-recycle reexec: {err:#}"
                            );
                        }
                        // `#turnsaferecycle` Goal 1 — consume any install-fanout
                        // recycle-request marker BEFORE the `execve` so the fresh
                        // process (now serving the current binary) does not immediately
                        // re-recycle in a loop.
                        agent_doc_supervisor_io::recycle_request::clear_recycle_request(&file);
                        let queue_auto_clear_handoff = queue_auto_clear_reexec_handoff(
                            &path,
                            auto_clear_baseline.as_ref(),
                            auto_clear_baseline_refined,
                        );
                        match supervisor_perform_reexec(
                            &shared,
                            !open_cycle_preserved_child_refresh,
                            queue_auto_clear_handoff.as_deref(),
                        ) {
                            Ok(never) => match never {},
                            Err(SupervisorReexecError::Refused(refusal)) => {
                                // Lost the race to the host loop's reap: a
                                // deferral, not an exec failure.
                                log_reexec_child_refusal(
                                    &mut session_log,
                                    &path,
                                    &shared,
                                    "stale_recycle",
                                    refusal, &mut reexec_child_refusal_logged);
                                settle_recycle_after_aborted_reexec(&path, "stale_recycle", "refused");
                            }
                            Err(SupervisorReexecError::UnsafeIoHandoff(reason)) => {
                                settle_recycle_after_aborted_reexec(
                                    &path,
                                    "stale_recycle",
                                    reason,
                                );
                                agent_doc_ops_log_io::log_op(
                                    &path,
                                    &format!(
                                        "supervisor_reexec_deferred file={} pane={} reason={reason} action=retry_safe_io_boundary (#midturn-live-child-recycle)",
                                        path.display(),
                                        shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                    ),
                                );
                            }
                            Err(SupervisorReexecError::Io(err)) => {
                                settle_recycle_after_aborted_reexec(&path, "stale_recycle", "io_error");
                                // `#suprecyclestall` — a failed execve must NOT kill
                                // the session. Previously we `process::exit(0)` here,
                                // which orphaned the live harness child and hung the
                                // tmux pane (no relaunch exists). Instead log the full
                                // per-candidate diagnostics, disable further recycle
                                // attempts for this supervisor (so we don't re-spam a
                                // hopeless execve every idle boundary), surface a
                                // one-time operator hint, and keep running on the
                                // current binary. The operator restarts deliberately
                                // to pick up the new build.
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "supervisor_reexec_failed fallback=continue_current_binary recycle_disabled=true error={err}"
                                    ),
                                );
                                agent_doc_ops_log_io::log_op(
                                    &path,
                                    &format!(
                                        "supervisor_reexec_failed file={} pane={} boundary={} fallback=continue_current_binary error={:?}",
                                        path.display(),
                                        shared.inject_pane.as_deref().unwrap_or("<pty>"),
                                        recycle_boundary,
                                        err.to_string(),
                                    ),
                                );
                                eprintln!(
                                    "[agent-doc] supervisor execve hot-reload failed ({err}); escalating to a bounded kill+relaunch on the next idle boundary"
                                );
                                if let Some(pane) = shared.inject_pane.as_deref() {
                                    let _ = show_pane_message(
                                        pane,
                                        "3000",
                                        "agent-doc: binary hot-reload failed; escalating to kill+relaunch",
                                    );
                                }
                                reexec_recycle_disabled = true;
                                // `#supselfheal` Phase 3: the in-place execve cannot
                                // start (deleted inode / syscall error). Mark the
                                // failure so the recycle policy returns
                                // `EscalateKillRelaunch` next tick instead of sitting
                                // forever on `continue_current_binary`.
                                reexec_failed = true;
                            }
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        log_event(
                            &mut session_log,
                            &format!(
                                "supervisor_binary_stale_self_recycled via=process_exit boundary={} pane={}",
                                recycle_boundary,
                                shared.inject_pane.as_deref().unwrap_or("<pty>"),
                            ),
                        );
                        eprintln!(
                            "[agent-doc] supervisor recycling onto freshly-installed agent-doc binary ({recycle_boundary}); the next launch uses the new build"
                        );
                        std::process::exit(0);
                    }
                }

                // `#autoloop-command-preemption` Phase 2b: a non-interrupting
                // `session clear` against this busy auto-loop deferred itself
                // (recorded a context-clear deferred projection). Deliver that
                // clear here at the idle gap, then promote the projection to
                // in-flight. When no projection exists this is a complete no-op, so
                // the existing drain path below is unchanged.
                let deferred_clear =
                    agent_doc_controller_io::project_controller::queue_context_clear_deferred_operator_for_file(&path)
                        .ok()
                        .flatten();
                // `#sdkclearwedge`: a deferred clear that the harness already
                // satisfied (the operator typed `/clear`, or the harness
                // restarted, after the deferral) is retired, never delivered:
                // delivering it would wipe the newer conversation.
                let deferred_clear = match deferred_clear {
                    Some(projection)
                        if deferred_clear_satisfied_by_harness(&path, &projection) =>
                    {
                        let settled = agent_doc_controller_io::project_controller::clear_queue_context_clear_deferred_for_file(&path);
                        let event = format!(
                            "idle_queue_watch_deferred_clear_satisfied file={} target={} clear_epoch={} deferred_at={} settled={} (#sdkclearwedge)",
                            path.display(),
                            projection.target,
                            projection.clear_epoch,
                            projection.marked_secs,
                            settled.as_ref().map_or_else(|err| format!("error:{err:#}"), |ok| ok.to_string()),
                        );
                        log_event(&mut session_log, &event);
                        agent_doc_ops_log_io::log_op(&path, &event);
                        None
                    }
                    other => other,
                };
                // `#clearqueuedliveturn`: a deferred clear belongs to the turn it
                // was queued behind. A newer prompt on the pane (operator typed
                // or routed one, or the harness ran a composer-queued message)
                // means the operator continued the conversation; delivering the
                // clear after that turn would wipe the context it depends on.
                let deferred_clear = match deferred_clear {
                    Some(projection) => {
                        let current_turn_started_at =
                            agent_doc_turn_status_io::turn_active_marker_for_pane_for_file(
                                &path,
                                &projection.target,
                            )
                            .map(|marker| marker.written_at);
                        let newer_prompt = deferred_clear_turn_baseline
                            .observe(projection.clear_epoch, current_turn_started_at);
                        // `#clearqueuedliveturn`: a newer prompt the operator
                        // started BEFORE the (latest) press — Run Agent Doc,
                        // then Clear — is the turn the clear belongs after, not
                        // a continuation that supersedes it. Its dispatch was
                        // accepted at or before the deferral was (re-)armed.
                        let dispatched_before_press = newer_prompt
                            && deferred_clear_turn_baseline.turn_started_at().is_some_and(
                                |own_turn_started_at| {
                                    agent_doc_controller_io::project_controller::dispatch_open_accepted_between_for_file(
                                        &path,
                                        own_turn_started_at,
                                        projection.marked_secs,
                                    )
                                    .unwrap_or(false)
                                },
                            );
                        if dispatched_before_press
                            && let Some(turn_started_at) = current_turn_started_at
                        {
                            deferred_clear_turn_baseline.adopt(turn_started_at);
                            let event = format!(
                                "idle_queue_watch_deferred_clear_adopted_turn file={} target={} clear_epoch={} deferred_at={} turn_started_at={} reason=dispatched_before_press (#clearqueuedliveturn)",
                                path.display(),
                                projection.target,
                                projection.clear_epoch,
                                projection.marked_secs,
                                turn_started_at,
                            );
                            log_event(&mut session_log, &event);
                            agent_doc_ops_log_io::log_op(&path, &event);
                            Some(projection)
                        } else if newer_prompt {
                            // `#clearsupersedenotice`: retire WITH the reason so the
                            // controller projects a dropped-clear notice onto the
                            // editor's document-turn authority stream; the operator
                            // pressed Clear and must learn it was not sent.
                            let settled = agent_doc_controller_io::project_controller::retire_superseded_queue_context_clear_deferred_for_file(
                                &path,
                                DEFERRED_CLEAR_SUPERSEDED_REASON_NEWER_PROMPT,
                            );
                            let event = format!(
                                "idle_queue_watch_deferred_clear_superseded file={} target={} clear_epoch={} deferred_at={} source={} reason={} turn_started_at={} settled={} notice=editor_stream (#clearqueuedliveturn #clearsupersedenotice)",
                                path.display(),
                                projection.target,
                                projection.clear_epoch,
                                projection.marked_secs,
                                projection.source.as_deref().unwrap_or("none"),
                                DEFERRED_CLEAR_SUPERSEDED_REASON_NEWER_PROMPT,
                                current_turn_started_at.map_or_else(|| "none".to_string(), |at| at.to_string()),
                                settled.as_ref().map_or_else(|err| format!("error:{err:#}"), |ok| ok.to_string()),
                            );
                            log_event(&mut session_log, &event);
                            agent_doc_ops_log_io::log_op(&path, &event);
                            deferred_clear_turn_baseline.reset();
                            None
                        } else {
                            Some(projection)
                        }
                    }
                    None => {
                        deferred_clear_turn_baseline.reset();
                        None
                    }
                };
                deferred_clear_armed = deferred_clear.is_some();
                let live_turn_deferral = deferred_clear
                    .as_ref()
                    .is_some_and(|projection| projection.is_live_turn_deferred_operator_clear());
                // A clear queued behind a live turn may have been proven live by
                // its `running` dispatch receipt alone; wait that receipt out too,
                // and an accepted dispatch whose turn has not started yet (the
                // clear was queued behind it: a prompt redrawn before the trigger
                // lands is not the turn's end). An unreadable receipt store fails
                // closed (keep waiting).
                //
                // `#clearqueuedciflake`: running and pending are ONE snapshot.
                // The pane facts above were sampled earlier in this tick; a Run
                // Agent Doc turn starting since then promotes its receipt
                // `accepted` -> `running`, and read as two separate queries that
                // promotion fell between them, read as neither, and the clear
                // was typed into the turn that had just started (main CI
                // 40485993738). Either half of one snapshot holds the clear.
                let dispatch_turn_running = live_turn_deferral
                    && agent_doc_controller_io::project_controller::open_dispatch_turn_for_file(&path)
                        .map(|open| {
                            hold_deferred_clear_receipt_probe_for_test(
                                &stop,
                                prompt_visible,
                                turn_active,
                            );
                            open.is_some()
                        })
                        .unwrap_or_else(|err| {
                            let event = format!(
                                "idle_queue_watch_deferred_clear_dispatch_probe_failed file={} action=keep_waiting error={:?} (#clearqueuedliveturn)",
                                path.display(),
                                format!("{err:#}"),
                            );
                            log_event(&mut session_log, &event);
                            true
                        });
                match agent_doc_queue::queue_preemption::plan_deferred_clear_step(
                    deferred_clear.is_some(),
                    agent_doc_queue::queue_preemption::deferred_clear_delivery_ready(
                        prompt_visible,
                        turn_active,
                        live_turn_deferral,
                        dispatch_turn_running,
                    ),
                ) {
                    agent_doc_queue::queue_preemption::DeferredClearStep::None => {
                        deferred_clear_wait_logged = None;
                    }
                    agent_doc_queue::queue_preemption::DeferredClearStep::WaitForIdle => {
                        // Pending clear, pane still mid-turn: do not interrupt
                        // in-flight work; wait for the next idle tick.
                        if let Some(projection) = deferred_clear.as_ref() {
                            let gate = DeferredClearWaitGate {
                                clear_epoch: projection.clear_epoch,
                                prompt_visible,
                                turn_active,
                                dispatch_turn_running: live_turn_deferral
                                    && dispatch_turn_running,
                            };
                            if deferred_clear_wait_logged != Some(gate) {
                                let event = format!(
                                    "idle_queue_watch_deferred_clear_waiting file={} target={} harness={} clear_epoch={} prompt_visible={} turn_active={} dispatch_turn_running={} (#clearqueuedliveturn)",
                                    path.display(),
                                    projection.target,
                                    harness.binary,
                                    gate.clear_epoch,
                                    gate.prompt_visible,
                                    gate.turn_active,
                                    gate.dispatch_turn_running,
                                );
                                log_event(&mut session_log, &event);
                                agent_doc_ops_log_io::log_op(&path, &event);
                                deferred_clear_wait_logged = Some(gate);
                            }
                        }
                        continue;
                    }
                    agent_doc_queue::queue_preemption::DeferredClearStep::Deliver => {
                        deferred_clear_wait_logged = None;
                        let clear_cmd = deferred_clear
                            .as_ref()
                            .map(|d| d.command.clone())
                            .unwrap_or_default();
                        let effect =
                            deliver_deferred_operator_clear(&shared, &stop, &harness, &clear_cmd);
                        if effect == DeferredOperatorClearEffect::Cancelled {
                            return;
                        }
                        if let DeferredOperatorClearEffect::Failed(reason) = &effect {
                            // Delivery failed: keep the marker and retry on
                            // the next idle tick (do not resume yet).
                            log_event(
                                &mut session_log,
                                &format!(
                                    "idle_queue_watch_deferred_clear_failed harness={} reason={reason}",
                                    harness.binary
                                ),
                            );
                            continue;
                        }
                        // Resume: the started projection below supersedes the
                        // deferred projection, so a later tick (or, after a
                        // Codex restart, the next generation's watch) drains
                        // normally once the clear settles.
                        last_dispatched = None;
                        awaiting_clear_settle = true;
                        context_reset_in_flight = true;
                        clear_settle_idle_ticks = 0;
                        if let Some(head) = active_head.clone() {
                            last_context_reset_head = Some(head);
                        }
                        last_context_clear_at = Some(current_epoch_secs());
                        if effect == DeferredOperatorClearEffect::Typed {
                            record_context_clear_prompt_for_hooks(
                                &shared,
                                &path,
                                &harness,
                                &clear_cmd,
                            );
                        }
                        if let Some(projection) = deferred_clear.as_ref() {
                            if let Err(err) = agent_doc_controller_io::project_controller::queue_context_clear_started_for_file(
                                &path,
                                &projection.target,
                                &projection.harness,
                                &projection.command,
                                projection
                                    .source
                                    .as_deref()
                                    .unwrap_or(CONTEXT_CLEAR_SOURCE_OPERATOR_DEFERRED),
                                active_head.as_deref(),
                            ) {
                                eprintln!(
                                    "[agent-doc] idle-queue watch: failed to promote deferred clear projection: {err:#}"
                                );
                            }
                        } else {
                            record_context_clear_in_flight_projection(
                                &path,
                                &shared,
                                &harness,
                                &clear_cmd,
                                CONTEXT_CLEAR_SOURCE_OPERATOR_DEFERRED,
                                active_head.as_deref(),
                            );
                        }
                        clear_cooldown_logged = false;
                        let event = format!(
                            "idle_queue_watch_deferred_clear_delivered file={} target={} harness={} clear_epoch={} delivery={} cmd={:?} (#clearqueuedliveturn)",
                            path.display(),
                            deferred_clear
                                .as_ref()
                                .map_or("<pty>", |projection| projection.target.as_str()),
                            harness.binary,
                            deferred_clear
                                .as_ref()
                                .map_or(0, |projection| projection.clear_epoch),
                            effect.delivery_label(),
                            clear_cmd,
                        );
                        log_event(&mut session_log, &event);
                        agent_doc_ops_log_io::log_op(&path, &event);
                        eprintln!(
                            "[agent-doc] idle-queue watch: delivered deferred operator clear and resumed the loop"
                        );
                        // Let the clear run; resume drains on a later tick.
                        continue;
                    }
                }

                // Background context-reset injection used to live here for
                // `[clean-session]`, `[focused-cycle]`, and opted-in Codex
                // accretion/threshold resets. It stays disabled. Between-item
                // resets are queue auto-clear's job (`#bgclearpolicy`, in the
                // drain-dispatch path below): one clear per completed item, at
                // the proven boundary, Codex restarted rather than typed into.
                let context_reset_reason = if supervisor_background_context_clear_enabled() {
                    let forced_context_reset_reason = active_head
                        .as_deref()
                        .and_then(|head| forced_context_reset_reason_for_head(&path, head));
                    if clean_session_head_forces_context_reset(
                        forced_context_reset_reason.is_some(),
                        clear_cooldown_active,
                    ) {
                        context_reset_policy_error_logged = false;
                        forced_context_reset_reason.map(str::to_string)
                    } else if harness.binary == "codex" {
                        match agent_doc_codex_hook_io::codex_queue_context_reset_reason(
                            &path,
                            last_context_clear_at,
                        ) {
                            Ok(reason) => {
                                context_reset_policy_error_logged = false;
                                reason
                            }
                            Err(err) => {
                                if !context_reset_policy_error_logged {
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "idle_queue_watch_context_reset_policy_failed harness={} file={} error={:?}",
                                            harness.binary,
                                            path.display(),
                                            err.to_string()
                                        ),
                                    );
                                    eprintln!(
                                        "[agent-doc] idle-queue watch: failed to resolve Codex queue context reset for {}: {err:#}",
                                        path.display()
                                    );
                                    context_reset_policy_error_logged = true;
                                }
                                None
                            }
                        }
                    } else {
                        context_reset_policy_error_logged = false;
                        None
                    }
                } else {
                    context_reset_policy_error_logged = false;
                    None
                };
                let reset_already_sent_for_active_slot = context_reset_dedupe_head(
                    active_head.as_deref(),
                    last_context_reset_head.as_deref(),
                    context_reset_in_flight,
                );
                match idle_queue_context_reset_decision_with_current_transition(
                    prompt_visible,
                    turn_active,
                    route_submit_in_flight,
                    current_transition_pending,
                    active_head.as_deref(),
                    reset_already_sent_for_active_slot,
                    context_reset_reason.is_some(),
                ) {
                    IdleQueueContextResetDecision::Reset => {
                        let head = active_head.as_deref().unwrap_or("<unknown>");
                        let clear_cmd = harness.context_clear_command();
                        // `#qflood2`: never stack a second `/clear` when one is
                        // already pending in the composer. For Enter-key
                        // profiles, a proven pending draft can be recovered by
                        // pressing Enter once instead of declaring the queue
                        // handled.
                        let clear_already_pending =
                            supervisor_pane_payload_already_pending(&shared, clear_cmd, &harness);
                        let resubmit_key = format!("context_reset:{head}");
                        if idle_queue_pending_payload_needs_enter_resubmit(
                            &harness.binary,
                            clear_already_pending,
                            last_pending_enter_resubmitted.as_deref()
                                == Some(resubmit_key.as_str()),
                        ) {
                            match idle_queue_resubmit_pending_payload(
                                &path,
                                &shared,
                                &harness,
                                "context_clear",
                                head,
                                clear_cmd,
                            ) {
                                AutoTriggerOutcome::Sent => {
                                    last_pending_enter_resubmitted = Some(resubmit_key);
                                    last_context_reset_head = active_head.clone();
                                    last_context_clear_at = Some(current_epoch_secs());
                                    context_reset_in_flight = true;
                                    awaiting_clear_settle = true;
                                    clear_settle_idle_ticks = 0;
                                    record_context_clear_in_flight_projection(
                                        &path,
                                        &shared,
                                        &harness,
                                        clear_cmd,
                                        CONTEXT_CLEAR_SOURCE_BACKGROUND_RESET,
                                        Some(head),
                                    );
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "idle_queue_watch_context_reset_resubmit harness={} reason=clear_already_pending head={:?}",
                                            harness.binary, head
                                        ),
                                    );
                                    continue;
                                }
                                AutoTriggerOutcome::Cancelled => return,
                                outcome => {
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "idle_queue_watch_context_reset_resubmit_failed harness={} outcome={}",
                                            harness.binary,
                                            outcome.as_str()
                                        ),
                                    );
                                    continue;
                                }
                            }
                        }
                        if drain_dispatch_dedup_skip(clear_already_pending) {
                            last_context_reset_head = active_head.clone();
                            context_reset_in_flight = true;
                            awaiting_clear_settle = true;
                            clear_settle_idle_ticks = 0;
                            log_event(
                                &mut session_log,
                                &format!(
                                    "idle_queue_watch_context_reset_skipped harness={} reason=clear_already_pending head={:?}",
                                    harness.binary, head
                                ),
                            );
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "queue_dispatch_skipped file={} harness={} reason=clear_already_pending",
                                    path.display(),
                                    harness.binary
                                ),
                            );
                            continue;
                        }
                        match auto_trigger_clear_command(&shared, &stop, clear_cmd) {
                            AutoTriggerOutcome::Cancelled => return,
                            AutoTriggerOutcome::Sent => {
                                last_context_reset_head = active_head.clone();
                                last_context_clear_at = Some(current_epoch_secs());
                                context_reset_in_flight = true;
                                last_dispatched = None;
                                awaiting_clear_settle = true;
                                clear_settle_idle_ticks = 0;
                                // `#qcontdrain` retired the `#freshgrant` fresh-context
                                // grant: the in-session `/loop` now drains
                                // `[clean-session]` heads in place, so the supervisor no
                                // longer needs to write a grant to un-defer the
                                // freshly-cleared agent. The force-`/clear` for a
                                // clean-session head (`#cleandrainsup`) still happens
                                // above (`active_head_is_clean_session`); it just no
                                // longer records a grant sidecar.
                                record_context_clear_prompt_for_hooks(
                                    &shared,
                                    &path,
                                    &harness,
                                    clear_cmd,
                                );
                                record_context_clear_in_flight_projection(
                                    &path,
                                    &shared,
                                    &harness,
                                    clear_cmd,
                                    CONTEXT_CLEAR_SOURCE_BACKGROUND_RESET,
                                    Some(head),
                                );
                                log_idle_queue_context_reset_submit(
                                    &path,
                                    &shared,
                                    &harness,
                                    clear_cmd,
                                    head,
                                    context_reset_reason.as_deref().unwrap_or(""),
                                );
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "idle_queue_watch_context_reset harness={} cmd=\"{}\" head={:?} reason={:?}",
                                        harness.binary,
                                        clear_cmd,
                                        head,
                                        context_reset_reason.as_deref().unwrap_or("")
                                    ),
                                );
                                eprintln!(
                                    "[agent-doc] idle-queue watch: interleaved {} before active queue head {:?}: {}",
                                    clear_cmd,
                                    head,
                                    context_reset_reason.as_deref().unwrap_or("fresh context required")
                                );
                                continue;
                            }
                            outcome => {
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "idle_queue_watch_context_reset_failed harness={} cmd=\"{}\" outcome={}",
                                        harness.binary,
                                        clear_cmd,
                                        outcome.as_str()
                                    ),
                                );
                                continue;
                            }
                        }
                    }
                    IdleQueueContextResetDecision::SkipNoActiveHead
                    | IdleQueueContextResetDecision::SkipNotIdle
                    | IdleQueueContextResetDecision::SkipTurnActive
                    | IdleQueueContextResetDecision::SkipCurrentTransition
                    | IdleQueueContextResetDecision::SkipRouteSubmitInFlight
                    | IdleQueueContextResetDecision::SkipAlreadyResetHead
                    | IdleQueueContextResetDecision::SkipNoResetNeeded => {}
                }

                if supervisor_background_context_clear_enabled() {
                    // A visible `/clear`/`/new` draft is an input-ownership hazard even when its
                    // in-flight marker was lost across recycle or aged out. This recovery is
                    // disabled with background context clears because an unproven draft must not
                    // be converted into a supervisor-owned clear.
                    if let Some(head) = active_head.as_deref() {
                        let clear_cmd = harness.context_clear_command();
                        let clear_already_pending =
                            supervisor_pane_payload_already_pending(&shared, clear_cmd, &harness);
                        let resubmit_key = format!("orphan_context_clear:{head}");
                        if route_submit_in_flight
                            && drain_dispatch_dedup_skip(clear_already_pending)
                        {
                            log_event(
                                &mut session_log,
                                &format!(
                                    "idle_queue_watch_orphan_context_clear_wait harness={} reason=route_submit_in_flight head={:?}",
                                    harness.binary, head
                                ),
                            );
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "idle_queue_watch_orphan_context_clear_wait file={} harness={} reason=route_submit_in_flight head_bytes={} head_sha256={} cmd={:?}",
                                    path.display(),
                                    harness.binary,
                                    head.len(),
                                    agent_doc_hash::content_hash(head),
                                    clear_cmd
                                ),
                            );
                            continue;
                        }
                        if !route_submit_in_flight
                            && idle_queue_pending_payload_needs_enter_resubmit(
                                &harness.binary,
                                clear_already_pending,
                                last_pending_enter_resubmitted.as_deref()
                                    == Some(resubmit_key.as_str()),
                            )
                        {
                            match idle_queue_resubmit_pending_payload(
                                &path,
                                &shared,
                                &harness,
                                "context_clear",
                                head,
                                clear_cmd,
                            ) {
                                AutoTriggerOutcome::Sent => {
                                    last_pending_enter_resubmitted = Some(resubmit_key);
                                    last_context_reset_head = active_head.clone();
                                    last_context_clear_at = Some(current_epoch_secs());
                                    context_reset_in_flight = true;
                                    awaiting_clear_settle = true;
                                    clear_settle_idle_ticks = 0;
                                    record_context_clear_in_flight_projection(
                                        &path,
                                        &shared,
                                        &harness,
                                        clear_cmd,
                                        CONTEXT_CLEAR_SOURCE_BACKGROUND_RESET,
                                        Some(head),
                                    );
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "idle_queue_watch_orphan_context_clear_resubmit harness={} reason=clear_draft_pending head={:?}",
                                            harness.binary, head
                                        ),
                                    );
                                    continue;
                                }
                                AutoTriggerOutcome::Cancelled => return,
                                outcome => {
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "idle_queue_watch_orphan_context_clear_resubmit_failed harness={} outcome={}",
                                            harness.binary,
                                            outcome.as_str()
                                        ),
                                    );
                                    continue;
                                }
                            }
                        }
                    }
                }

                // `#qpausego`: an accepted `admin queue pause` records a durable
                // controller pause the dispatch RPC already honors, but the
                // idle-watch injects triggers straight into the pane and so
                // historically ignored it — a `go`-mode auto-queue kept
                // re-dispatching after an accepted pause (the unattended flood
                // this fixes). Defer the *supervisor's* auto-injection while the
                // pause is active. This suppresses only the unattended injector:
                // the attended in-session `/loop` continues to drain via
                // `queue_continuation_required` (a pause does not stall it).
                // `resume`/`drain` are not `paused` and do not block here.
                // Single-owner tie-break: only a fresh self-driving `/loop` lease
                // defers the supervisor. A supervisor-side failsafe dispatch is not
                // a competing owner; treating it as one stranded paused queues behind
                // the lease TTL after a clean closeout (#qstallguard Layer D).
                let drain_owner_lease =
                    agent_doc_queue_io::drain_owner::fresh_loop_drain_owner_lease(&file, current_epoch_secs());

                let mut paused_failsafe_active = false;
                if active_head.is_some() && queue_controller_paused {
                    // `#qstallguard` Layer C/D: pause throttles to the in-session
                    // loop owner; it does not disable the supervisor failsafe. Skip
                    // when a real `/loop` lease exists or nothing is drainable. With
                    // no loop owner and a drainable head, fall through to the normal
                    // dispatch decision. Do not claim a drain-owner lease here: a
                    // later gate may still skip dispatch, and a self-lease would
                    // suppress the next valid attempt until TTL expiry.
                    if paused_idle_watch_should_skip(
                        true,
                        active_head.is_some(),
                        drain_owner_lease.is_some(),
                    ) {
                        log_event(
                            &mut session_log,
                            &format!(
                                "idle_queue_watch_drain_skipped harness={} reason=queue_control_paused file={}",
                                harness.binary,
                                path.display()
                            ),
                        );
                        agent_doc_ops_log_io::log_op(
                            &path,
                            &format!(
                                "queue_dispatch_skipped file={} harness={} reason=queue_control_paused",
                                path.display(),
                                harness.binary
                            ),
                        );
                        observe_idle_drain_skip(
                            &mut drain_skip_tracking,
                            &mut session_log,
                            &path,
                            &shared,
                            &harness,
                            Some(IdleDrainSkip::new(
                                IdleDrainSkipGate::QueueControlPaused,
                                active_head.as_deref(),
                                format!("loop_owner={}", drain_owner_lease.is_some()),
                            )),
                        );
                        continue;
                    }
                    // fall through to the guarded drain decision below.
                    paused_failsafe_active = true;
                }

                // #sqedit-race Phase 2: a direct `queue prune-noise` / `queue
                // consume` is mid read-modify-write. Defer this tick so the
                // idle-watch never reads (and re-dispatches against) a torn
                // intermediate queue head. A foreign process can release the
                // lease after the last document edge, so recheck at the next
                // quiescent maintenance tick.
                if let Some(holder_pid) =
                    agent_doc_queue_io::queue_edit_owner::foreign_queue_edit_in_flight(&file)
                {
                    if observe_idle_drain_skip(
                        &mut drain_skip_tracking,
                        &mut session_log,
                        &path,
                        &shared,
                        &harness,
                        Some(IdleDrainSkip::new(
                            IdleDrainSkipGate::QueueEditInFlight,
                            active_head.as_deref(),
                            format!("holder_pid={holder_pid}"),
                        )),
                    ) {
                        log_event(
                            &mut session_log,
                            &format!(
                                "idle_queue_watch_drain_skipped reason=queue_edit_in_flight holder_pid={holder_pid} (#sqedit-race)"
                            ),
                        );
                    }
                    continue;
                }
                if active_head.is_some()
                    && let Some(failure) = terminal_failure_for_owned_pane(&path, &shared)
                {
                    observe_idle_drain_skip(
                        &mut drain_skip_tracking,
                        &mut session_log,
                        &path,
                        &shared,
                        &harness,
                        Some(IdleDrainSkip::new(
                            IdleDrainSkipGate::TerminalHarnessFailure,
                            active_head.as_deref(),
                            failure.receipt_reason(),
                        )),
                    );
                    continue;
                }
                match idle_queue_drain_decision_with_current_transition(IdleQueueDrainDecisionFacts {
                    clear_cooldown_active,
                    prompt_visible,
                    turn_active,
                    self_driving_loop_active: drain_owner_lease.is_some(),
                    route_submit_in_flight,
                    current_transition_pending,
                    active_head: active_head.as_deref(),
                    last_dispatched: last_dispatched.as_deref(),
            }) {
                IdleQueueDrainDecision::Dispatch => {
                    if !queue_head_settled {
                        if queue_head_settle_recheck_at.is_none() {
                            queue_head_settle_recheck_at = Some(
                                std::time::Instant::now()
                                    + queue_head_settle_duration
                                    + std::time::Duration::from_millis(100),
                            );
                        }
                        continue;
                    }
                    queue_head_settle_recheck_at = None;
                    if !queue_continuation_triggers.ready() {
                        observe_idle_drain_skip(
                            &mut drain_skip_tracking,
                            &mut session_log,
                            &path,
                            &shared,
                            &harness,
                            Some(IdleDrainSkip::new(
                                IdleDrainSkipGate::ContinuationEdgeConsumed,
                                active_head.as_deref(),
                                "",
                            )),
                        );
                        continue;
                    }
                        // `#qflood2`: hold the trigger until a just-sent `/clear`
                        // has settled, so it is never injected into the in-flight
                        // clear (the concatenated `/clear /agent-doc <FILE>`).
                        if drain_blocked_awaiting_clear_settle(
                            awaiting_clear_settle,
                            prompt_visible,
                            turn_active,
                            clear_settle_idle_ticks,
                            CLEAR_COOLDOWN_RESUME_IDLE_TICKS,
                        ) {
                            log_event(
                                &mut session_log,
                                &format!(
                                    "idle_queue_watch_drain_skipped harness={} reason=awaiting_clear_settle settle_ticks={}",
                                    harness.binary, clear_settle_idle_ticks
                                ),
                            );
                            observe_idle_drain_skip(
                                &mut drain_skip_tracking,
                                &mut session_log,
                                &path,
                                &shared,
                                &harness,
                                Some(IdleDrainSkip::new(
                                    IdleDrainSkipGate::AwaitingClearSettle,
                                    active_head.as_deref(),
                                    "",
                                )),
                            );
                            continue;
                        }
                        // `#fbwire` / `#fullboundary` Phase 2: convergence-gated full
                        // boundary between queue items. Even though the pure drain
                        // decision says Dispatch (prompt visible, no active turn, lease
                        // owned), do NOT inject item N+1's trigger until item N proves a
                        // quiescent close — cycle committed AND the retained editor
                        // delivery settled AND this doc's IPC inflight drained to 0
                        // AND the actor idle. This caps inflight at ~1 and removes the
                        // concurrent-writer windows that produced the `content_ours` /
                        // `postcommit_worktree_check match=false` / `inflight=5
                        // send_failed` drift family. Composes with (does not replace) the
                        // drain-owner lease + clear-settle guards above.
                        {
                            let facts = gather_convergence_facts(
                                &path,
                                &shared,
                                convergence_gate_deferring_since,
                                CONVERGENCE_GATE_TIMEOUT_MS,
                            );
                            match agent_doc_document_realtime::convergence_gate::convergence_gate_decision(&facts) {
                                agent_doc_document_realtime::convergence_gate::ConvergenceGateDecision::Dispatch => {
                                    // `#j9ja` / `#optverify`: distinctive SUCCESS marker so the
                                    // `#fbwireverify` slow-ACK live test auto-verifies. Emit it
                                    // ONLY when the gate had been deferring (the meaningful
                                    // "the boundary converged after waiting on the editor/IPC"
                                    // signal) — a steady-state quiescent dispatch needs no marker,
                                    // keeping ops.log quiet on the common path.
                                    if let Some(since) = convergence_gate_deferring_since {
                                        agent_doc_ops_log_io::log_op(
                                            &path,
                                            &format!(
                                                "convergence_gate_converged_dispatch file={} waited_ms={} inflight={} editor_converged={} (#fbwire #j9ja)",
                                                path.display(),
                                                since.elapsed().as_millis(),
                                                facts.inflight,
                                                facts.editor_converged
                                            ),
                                        );
                                    }
                                    convergence_gate_deferring_since = None;
                                    convergence_gate_blocked_reported = false;
                                    // fall through to the existing dispatch path below
                                }
                                agent_doc_document_realtime::convergence_gate::ConvergenceGateDecision::Defer {
                                    unmet,
                                } => {
                                    if convergence_gate_deferring_since.is_none() {
                                        convergence_gate_deferring_since =
                                            Some(std::time::Instant::now());
                                        convergence_gate_blocked_reported = false;
                                    }
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "idle_queue_watch_drain_deferred reason=convergence_gate unmet={} inflight={} elapsed_ms={} (#fbwire)",
                                            unmet.join(","),
                                            facts.inflight,
                                            facts.elapsed_ms
                                        ),
                                    );
                                    agent_doc_ops_log_io::log_op(
                                        &path,
                                        &format!(
                                            "convergence_gate_defer file={} unmet={} committed={} editor_converged={} inflight={} actor_idle={} elapsed_ms={} timeout_ms={} (#fbwire)",
                                            path.display(),
                                            unmet.join(","),
                                            facts.committed,
                                            facts.editor_converged,
                                            facts.inflight,
                                            facts.actor_idle,
                                            facts.elapsed_ms,
                                            facts.timeout_ms
                                        ),
                                    );
                                    continue;
                                }
                                agent_doc_document_realtime::convergence_gate::ConvergenceGateDecision::Blocked {
                                    unmet,
                                } => {
                                    if convergence_gate_deferring_since.is_none() {
                                        convergence_gate_deferring_since =
                                            Some(std::time::Instant::now());
                                    }
                                    if !convergence_gate_blocked_reported {
                                        record_convergence_gate_blocked(&path, &facts, &unmet);
                                        convergence_gate_blocked_reported = true;
                                    }
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "idle_queue_watch_drain_blocked reason=convergence_gate_timeout unmet={} inflight={} elapsed_ms={} (#fbwire)",
                                            unmet.join(","),
                                            facts.inflight,
                                            facts.elapsed_ms
                                        ),
                                    );
                                    continue;
                                }
                            }
                    }
                    // `#bgclearpolicy`: queue auto-clear. Every gate above has
                    // proven the item boundary (idle prompt, no live turn or route
                    // submit, prior cycle committed and converged, no `/loop` owner);
                    // reset the agent context once before dispatching the next head.
                    if let (Some(head), Some(baseline)) =
                        (active_head.as_deref(), auto_clear_baseline.as_ref())
                        && idle_queue_head_slash_command(head).is_none()
                        && !agent_doc_supervisor::steering_wake::is_steering_wake_subject(head)
                    {
                        use agent_doc_queue::queue_auto_clear::QueueAutoClearDecision;
                        let decision =
                            queue_auto_clear_boundary(
                                &path,
                                &shared,
                                &harness,
                                baseline,
                                head,
                                deferred_same_head_retry,
                            );
                        if decision == QueueAutoClearDecision::Clear {
                            let committed_cycle = queue_auto_clear_latest_cycle(&path)
                                .map(|(cycle_id, _)| cycle_id)
                                .unwrap_or_default();
                            // At most one clear attempt per completed item: the
                            // baseline moves before the effect, so a failed or
                            // unobserved clear is never retried into the pane.
                            auto_clear_baseline =
                                Some(queue_auto_clear_baseline_now(&path, Some(head)));
                            let head_owned = head.to_string();
                            let (delivery, effect) =
                                deliver_queue_auto_clear_effect(&shared, &stop, &harness);
                            let event = format!(
                                "queue_auto_clear file={} harness={} delivery={} result={} committed_cycle={} head_bytes={} head_sha256={} (#bgclearpolicy)",
                                path.display(),
                                harness.binary,
                                delivery.as_str(),
                                effect.result_label(),
                                committed_cycle,
                                head_owned.len(),
                                agent_doc_hash::content_hash(&head_owned),
                            );
                            log_event(&mut session_log, &event);
                            agent_doc_ops_log_io::log_op(&path, &event);
                            match effect {
                                QueueAutoClearEffect::Cancelled => return,
                                QueueAutoClearEffect::Typed => {
                                    let clear_cmd = harness.context_clear_command();
                                    last_dispatched = None;
                                    awaiting_clear_settle = true;
                                    context_reset_in_flight = true;
                                    clear_settle_idle_ticks = 0;
                                    last_context_reset_head = Some(head_owned.clone());
                                    last_context_clear_at = Some(current_epoch_secs());
                                    record_context_clear_prompt_for_hooks(
                                        &shared, &path, &harness, clear_cmd,
                                    );
                                    record_context_clear_in_flight_projection(
                                        &path,
                                        &shared,
                                        &harness,
                                        clear_cmd,
                                        agent_doc_queue::queue_auto_clear::QUEUE_AUTO_CLEAR_SOURCE,
                                        Some(&head_owned),
                                    );
                                    // Let the clear settle; the next head
                                    // dispatches to the fresh context.
                                    continue;
                                }
                                QueueAutoClearEffect::RestartRequested => {
                                    // The relaunch re-triggers the document, which
                                    // dispatches this head to the fresh child; hold
                                    // this generation's drain until it exits.
                                    last_dispatched = Some(head_owned);
                                    awaiting_clear_settle = true;
                                    clear_settle_idle_ticks = 0;
                                    continue;
                                }
                                // A failed clear falls through: the head still
                                // dispatches, to the current context.
                                QueueAutoClearEffect::TypeFailed(_)
                                | QueueAutoClearEffect::RestartFailed(_) => {}
                            }
                        } else if !decision.is_not_a_boundary() {
                            // A clear is due but unsafe now (operator draft, pending
                            // steering, subagent claim, busy or unobservable composer).
                            // Never clear over it; the dispatch path below decides
                            // whether the head can go to the current context.
                            let key = format!(
                                "{}:{}",
                                agent_doc_hash::content_hash(head),
                                decision.as_str()
                            );
                            if auto_clear_logged_key.as_deref() != Some(key.as_str()) {
                                let event = format!(
                                    "queue_auto_clear_skipped file={} harness={} reason={} head_sha256={} (#bgclearpolicy)",
                                    path.display(),
                                    harness.binary,
                                    decision.as_str(),
                                    agent_doc_hash::content_hash(head),
                                );
                                log_event(&mut session_log, &event);
                                agent_doc_ops_log_io::log_op(&path, &event);
                                auto_clear_logged_key = Some(key);
                            }
                        }
                    }
                    let head = active_head.expect("dispatch implies an active head");
                    let continuation_prompt =
                        agent_doc_supervisor::idle_watch::owned_pane_queue_continuation_prompt(
                            &path, &harness,
                        );
                    let drain_payload = idle_queue_drain_payload(&head, continuation_prompt);
                        let payload_kind = idle_queue_drain_payload_kind(&head);
                        let slash_command = idle_queue_head_slash_command(&head);
                    // `#qflood2` / `#30p6`: classify the pending payload and
                    // composer readiness from one capture. An unavailable or
                    // operator-owned composer is a defer state, never implicit
                    // permission to append text or claim a dispatch.
                    let payload_observation =
                        supervisor_pane_payload_observation(&shared, &drain_payload, &harness);
                    let payload_already_pending = payload_observation
                        .as_ref()
                        .map(|observation| observation.payload_already_pending);
                    let dispatch_ready = payload_observation
                        .as_ref()
                        .map(|observation| observation.dispatch_ready);
                    let resubmit_key = format!("drain:{head}");
                    // `#unrenderedframestorm`: the injection budget is keyed by
                    // (head, payload) so a new head or an edited payload starts
                    // fresh, and a byte-identical retry does not.
                    let injection_key = format!(
                        "{}:{}",
                        agent_doc_hash::content_hash(&head),
                        agent_doc_hash::content_hash(&drain_payload)
                    );
                    if unproven_injection_key.as_deref() != Some(injection_key.as_str()) {
                        unproven_injection_key = Some(injection_key.clone());
                        unproven_injections = 0;
                    }
                    let pending_action =
                        idle_queue_pending_payload_action(IdleQueuePendingPayloadFacts {
                            harness_binary: &harness.binary,
                            payload_already_pending,
                            dispatch_ready,
                            already_resubmitted: last_pending_enter_resubmitted.as_deref()
                                == Some(resubmit_key.as_str()),
                            frame_rendered: payload_observation
                                .as_ref()
                                .map(|observation| observation.frame_rendered),
                            pane_busy: payload_observation
                                .as_ref()
                                .map(|observation| observation.pane_busy),
                            unproven_injections,
                            injection_budget: IDLE_QUEUE_UNPROVEN_INJECTION_BUDGET,
                        });
                    if harness.binary == "codex" {
                        if codex_head_sent_at
                            .as_ref()
                            .is_some_and(|(seen, _)| seen != &head)
                        {
                            codex_head_sent_at = None;
                            codex_receipt_hold_key = None;
                        }
                        let head_sent_at = codex_head_sent_at
                            .as_ref()
                            .and_then(|(seen, at)| (seen == &head).then_some(*at));
                        let receipt = match codex_matching_receipt(&path, &drain_payload) {
                            Ok(receipt) => receipt,
                            Err(err) => {
                                eprintln!(
                                    "[agent-doc] warning: Codex prompt receipt lookup failed: {err:#}"
                                );
                                None
                            }
                        };
                        let gate = agent_doc_supervisor::codex_turn_boundary::codex_idle_receipt_gate(
                            receipt.as_ref().map(|receipt| receipt.updated_at),
                            head_sent_at,
                            payload_already_pending == Some(true),
                        );
                        if gate
                            != agent_doc_supervisor::codex_turn_boundary::CodexIdleReceiptGate::Continue
                        {
                            let hold_key = format!(
                                "{}:{}:{}",
                                agent_doc_hash::content_hash(&head),
                                agent_doc_hash::content_hash(&drain_payload),
                                match gate {
                                    agent_doc_supervisor::codex_turn_boundary::CodexIdleReceiptGate::ReceivedThisHead => {
                                        "received"
                                    }
                                    agent_doc_supervisor::codex_turn_boundary::CodexIdleReceiptGate::HoldOldEcho => {
                                        "old_echo"
                                    }
                                    agent_doc_supervisor::codex_turn_boundary::CodexIdleReceiptGate::Continue => {
                                        "continue"
                                    }
                                }
                            );
                            if codex_receipt_hold_key.as_deref() != Some(hold_key.as_str()) {
                                if let Some(receipt) = receipt.as_ref() {
                                    note_codex_prompt_already_received(&path, &receipt.notice);
                                }
                                let reason = match gate {
                                    agent_doc_supervisor::codex_turn_boundary::CodexIdleReceiptGate::ReceivedThisHead => {
                                        "codex_already_received"
                                    }
                                    agent_doc_supervisor::codex_turn_boundary::CodexIdleReceiptGate::HoldOldEcho => {
                                        "codex_old_echo"
                                    }
                                    agent_doc_supervisor::codex_turn_boundary::CodexIdleReceiptGate::Continue => {
                                        "codex_continue"
                                    }
                                };
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "idle_queue_watch_drain_skipped harness={} reason={reason} payload_kind={payload_kind}",
                                        harness.binary
                                    ),
                                );
                                agent_doc_ops_log_io::log_op(
                                    &path,
                                    &format!(
                                        "queue_dispatch_skipped file={} harness={} reason={reason} #gh589",
                                        path.display(),
                                        harness.binary
                                    ),
                                );
                                codex_receipt_hold_key = Some(hold_key);
                            }
                            if gate
                                == agent_doc_supervisor::codex_turn_boundary::CodexIdleReceiptGate::ReceivedThisHead
                            {
                                last_dispatched = Some(head.clone());
                            }
                            continue;
                        }
                    }
                    let observation_key = format!(
                        "{}:{}:{}:{}:{}",
                        agent_doc_hash::content_hash(&head),
                        payload_observation
                            .as_ref()
                            .map(|observation| agent_doc_hash::content_hash(&observation.content))
                            .unwrap_or_else(|| "uncapturable".to_string()),
                        payload_already_pending
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "unknown".to_string()),
                        dispatch_ready
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "unknown".to_string()),
                        pending_action.as_str(),
                    );
                    if last_go_payload_observation_key.as_deref()
                        != Some(observation_key.as_str())
                    {
                        record_idle_queue_payload_observation(
                            &path,
                            &harness,
                            &head,
                            &drain_payload,
                            payload_observation.as_ref(),
                            pending_action,
                        );
                        last_go_payload_observation_key = Some(observation_key);
                    }
                    if pending_action == IdleQueuePendingPayloadAction::ResubmitEnter {
                            if harness.binary == "codex"
                                && codex_head_sent_at
                                    .as_ref()
                                    .is_none_or(|(seen, _)| seen != &head)
                            {
                                codex_head_sent_at = Some((head.clone(), unix_secs_now()));
                            }
                            match idle_queue_resubmit_pending_payload(
                                &path,
                                &shared,
                                &harness,
                                payload_kind,
                                &head,
                                &drain_payload,
                            ) {
                                AutoTriggerOutcome::Sent => {
                                    if paused_failsafe_active {
                                        log_event(
                                            &mut session_log,
                                            &format!(
                                                "idle_queue_watch_paused_failsafe_drain harness={} reason=queue_paused_no_loop_owner action=resubmit file={}",
                                                harness.binary,
                                                path.display()
                                            ),
                                        );
                                        agent_doc_ops_log_io::log_op(
                                            &path,
                                            &format!(
                                                "queue_paused_failsafe_single_owner_drain file={} harness={} reason=no_in_session_loop_owner action=resubmit (#qstallguard Layer D)",
                                                path.display(),
                                                harness.binary
                                            ),
                                        );
                                    }
                                    last_pending_enter_resubmitted = Some(resubmit_key);
                                    last_dispatched = Some(head.clone());
                                    if slash_command
                                        .as_deref()
                                        .is_some_and(agent_doc_queue::queue_command::is_context_clear_command)
                                    {
                                        record_context_clear_in_flight_projection(
                                            &path,
                                            &shared,
                                            &harness,
                                            &drain_payload,
                                            CONTEXT_CLEAR_SOURCE_QUEUE_SLASH,
                                            Some(&head),
                                        );
                                    }
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "idle_queue_watch_drain_resubmit harness={} reason=trigger_already_pending payload_kind={}",
                                            harness.binary, payload_kind
                                        ),
                                    );
                                    continue;
                                }
                                AutoTriggerOutcome::Cancelled => return,
                                outcome => {
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "idle_queue_watch_drain_resubmit_failed harness={} outcome={}",
                                            harness.binary,
                                            outcome.as_str()
                                        ),
                                    );
                                    continue;
                                }
                            }
                        }
                    if pending_action == IdleQueuePendingPayloadAction::SkipProvenPending {
                        last_dispatched = Some(head.clone());
                        log_event(
                            &mut session_log,
                                &format!(
                                    "idle_queue_watch_drain_skipped harness={} reason=trigger_already_pending payload_kind={}",
                                    harness.binary, payload_kind
                                ),
                            );
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "queue_dispatch_skipped file={} harness={} reason=trigger_already_pending payload_kind={}",
                                    path.display(),
                                    harness.binary,
                                    payload_kind
                                ),
                        );
                        continue;
                    }
                    if pending_action.defers() {
                        // `#routemistookclaude`: a deferral re-probes every
                        // quiescent interval, so its per-attempt lines log only
                        // when the deferral starts or changes reason.
                        let deferral_started = observe_idle_drain_skip(
                            &mut drain_skip_tracking,
                            &mut session_log,
                            &path,
                            &shared,
                            &harness,
                            Some(IdleDrainSkip::new(
                                IdleDrainSkipGate::DispatchDeferred,
                                Some(head.as_str()),
                                format!("reason={}", pending_action.as_str()),
                            )),
                        );
                        if !deferral_started {
                            continue;
                        }
                        log_event(
                            &mut session_log,
                            &format!(
                                "idle_queue_watch_drain_deferred harness={} reason={} payload_kind={}",
                                harness.binary,
                                pending_action.as_str(),
                                payload_kind,
                            ),
                        );
                        // `#unrenderedframestorm`: the three new deferrals are
                        // the ones that used to be silent injections, so they
                        // reach ops.log where the storm was diagnosed from.
                        if matches!(
                            pending_action,
                            IdleQueuePendingPayloadAction::DeferUnrenderedFrame
                                | IdleQueuePendingPayloadAction::DeferPaneBusy
                                | IdleQueuePendingPayloadAction::DeferInjectionBudgetSpent
                        ) {
                            agent_doc_ops_log_io::log_op(
                                &path,
                                &format!(
                                    "idle_queue_dispatch_deferred file={} harness={} reason={} payload_kind={} unproven_injections={} head_sha256={} payload_sha256={} (#unrenderedframestorm)",
                                    path.display(),
                                    harness.binary,
                                    pending_action.as_str(),
                                    payload_kind,
                                    unproven_injections,
                                    agent_doc_hash::content_hash(&head),
                                    agent_doc_hash::content_hash(&drain_payload),
                                ),
                            );
                        }
                        continue;
                    }
                    debug_assert_eq!(
                        pending_action,
                        IdleQueuePendingPayloadAction::DispatchFresh
                    );
                    // A prior accepted write may have left the local projection
                    // behind even though this exact pane capture proves an empty
                    // composer. Clear only that matching projection; otherwise
                    // `auto_trigger_inject_command` would suppress the real retry
                    // as a duplicate and falsely return `Sent`.
                    if shared.clear_matching_prompt_dispatch_projection_for_retry(
                        "auto_trigger",
                        &drain_payload,
                    ) {
                        agent_doc_ops_log_io::log_op(
                            &path,
                            &format!(
                                "idle_queue_dispatch_projection_recovered file={} harness={} reason=same_capture_dispatch_ready payload_kind={} head_sha256={} payload_sha256={}",
                                path.display(),
                                harness.binary,
                                payload_kind,
                                agent_doc_hash::content_hash(&head),
                                agent_doc_hash::content_hash(&drain_payload),
                            ),
                        );
                    }
                    let dispatch_start_proof_required =
                        slash_command.is_none() && shared.inject_pane.is_some();
                    let dispatch_admission_baseline = if dispatch_start_proof_required {
                            agent_doc_controller_io::project_controller::current_turn_admission_projection_for_file(
                                &path,
                            )
                            .ok()
                            .map(|projection| {
                                projection.map(|projection| projection.cycle_id)
                            })
                        } else {
                            None
                        };
                    queue_continuation_triggers.begin_dispatch_effect();
                    if harness.binary == "codex"
                        && codex_head_sent_at
                            .as_ref()
                            .is_none_or(|(seen, _)| seen != &head)
                    {
                        codex_head_sent_at = Some((head.clone(), unix_secs_now()));
                    }
                    match auto_trigger_submit_queue_command(&shared, &stop, &drain_payload, &harness) {
                        AutoTriggerOutcome::Sent => {
                            let current_dispatch_admission =
                                agent_doc_controller_io::project_controller::current_turn_admission_projection_for_file(
                                    &path,
                                )
                                .ok();
                            let admission_advanced = dispatch_admission_baseline
                                .as_ref()
                                .zip(current_dispatch_admission.as_ref())
                                .is_some_and(|(baseline, current)| {
                                    queue_dispatch_cycle_advanced(
                                        baseline.as_deref(),
                                        current
                                            .as_ref()
                                            .map(|projection| projection.cycle_id.as_str()),
                                    )
                                });
                            // `#strandeddraftresubmit`: when the admission
                            // projection cannot prove the dispatch started, ask
                            // the pane. A busy cue is accept-only proof; a
                            // payload still visible in the composer is the only
                            // positive evidence that nothing was submitted.
                            // Everything else stays UNOBSERVABLE and must not
                            // rearm a blind retry that would append a second
                            // trigger to the first (`#idlerevisionreactive`).
                            let post_dispatch_observation = if dispatch_start_proof_required
                                && !admission_advanced
                            {
                                supervisor_pane_payload_observation(
                                    &shared,
                                    &drain_payload,
                                    &harness,
                                )
                            } else {
                                None
                            };
                            let dispatch_start_observation =
                                agent_doc_supervisor::idle_watch::classify_queue_dispatch_start_observation(
                                    agent_doc_supervisor::idle_watch::QueueDispatchStartFacts {
                                        proof_required: dispatch_start_proof_required,
                                        admission_advanced,
                                        pane_observed: post_dispatch_observation.is_some(),
                                        pane_busy: post_dispatch_observation
                                            .as_ref()
                                            .is_some_and(|observation| {
                                                harness.has_busy_cue(&observation.content)
                                            }),
                                        payload_still_pending: post_dispatch_observation
                                            .as_ref()
                                            .is_some_and(|observation| {
                                                observation.payload_already_pending
                                            }),
                                    },
                                );
                            if dispatch_start_observation
                                != agent_doc_supervisor::idle_watch::QueueDispatchStartObservation::Proven
                            {
                                match dispatch_start_observation {
                                    agent_doc_supervisor::idle_watch::QueueDispatchStartObservation::Unproven => {
                                        queue_continuation_triggers.observe_effect_failed();
                                    }
                                    _ => {
                                        queue_continuation_triggers
                                            .observe_effect_unobservable();
                                    }
                                }
                                // `#unrenderedframestorm`: an injection that
                                // never proved a dispatch start spends budget.
                                // This counts UNPROVEN and UNOBSERVABLE alike:
                                // the pane got the text either way, and the
                                // eleven-trigger storm was made entirely of
                                // outcomes that were not proof.
                                unproven_injections = unproven_injections.saturating_add(1);
                                agent_doc_ops_log_io::log_op(
                                    &path,
                                    &format!(
                                        "idle_queue_dispatch_not_consumed file={} harness={} reason=dispatch_start_{} unproven_injections={} budget={} head_sha256={} payload_sha256={}",
                                        path.display(),
                                        harness.binary,
                                        dispatch_start_observation.as_str(),
                                        unproven_injections,
                                        IDLE_QUEUE_UNPROVEN_INJECTION_BUDGET,
                                        agent_doc_hash::content_hash(&head),
                                        agent_doc_hash::content_hash(&drain_payload),
                                    ),
                                );
                                continue;
                            }
                            unproven_injections = 0;
                            // Consume the Lazily state edge at dispatch-start
                            // proof, never merely because text was written to
                            // tmux or an accepted-only receipt was returned.
                            queue_continuation_triggers.observe_dispatch_started();
                            observe_idle_drain_skip(
                                &mut drain_skip_tracking,
                                &mut session_log,
                                &path,
                                &shared,
                                &harness,
                                None,
                            );
                            // Admission can already clear the predecessor
                            // through preflight. Otherwise acknowledge only
                            // the exact head and predecessor this send proved.
                            if let Some(Some(predecessor)) = dispatch_admission_baseline.as_ref()
                                && let Err(error) = agent_doc_controller_io::project_controller::clear_queue_drain_stall_continuation_for_dispatch(
                                    &path, predecessor, &head,
                                )
                            {
                                agent_doc_ops_log_io::log_op(
                                    &path,
                                    &format!("stop_queue_handoff_ack_failed error={error:#}"),
                                );
                            }
                                if paused_failsafe_active {
                                    log_event(
                                        &mut session_log,
                                        &format!(
                                            "idle_queue_watch_paused_failsafe_drain harness={} reason=queue_paused_no_loop_owner action=dispatch file={}",
                                            harness.binary,
                                            path.display()
                                        ),
                                    );
                                    agent_doc_ops_log_io::log_op(
                                        &path,
                                        &format!(
                                            "queue_paused_failsafe_single_owner_drain file={} harness={} reason=no_in_session_loop_owner action=dispatch (#qstallguard Layer D)",
                                            path.display(),
                                            harness.binary
                                        ),
                                    );
                                }
                                context_reset_in_flight = false;
                                if last_context_reset_head.as_deref() == Some(head.as_str())
                                    && !agent_doc_queue::queue_command::is_context_clear_command(
                                        &drain_payload,
                                    )
                                {
                                    log_between_turn_enqueue_delivery(
                                        &path,
                                        harness.context_clear_command(),
                                        &drain_payload,
                                    );
                                }
                                log_idle_queue_drain_submit(
                                    &path,
                                    &shared,
                                    &harness,
                                    payload_kind,
                                    &head,
                                    &drain_payload,
                                );
                                if let Some(command) = slash_command.as_deref() {
                                    let completed = complete_idle_queue_slash_command_head(
                                        &path,
                                        &head,
                                        command,
                                        &mut session_log,
                                    );
                                    if agent_doc_queue::queue_command::is_context_clear_command(command) {
                                        last_context_reset_head = Some(head.clone());
                                        last_context_clear_at = Some(current_epoch_secs());
                                        context_reset_in_flight = true;
                                        // `#qflood2`: a dispatched `/clear` head
                                        // must settle before the next head's
                                        // trigger fires, same as the context-reset
                                        // path, so they cannot concatenate.
                                        awaiting_clear_settle = true;
                                        clear_settle_idle_ticks = 0;
                                        record_context_clear_prompt_for_hooks(
                                            &shared,
                                            &path,
                                            &harness,
                                            command,
                                        );
                                        record_context_clear_in_flight_projection(
                                            &path,
                                            &shared,
                                            &harness,
                                            command,
                                            CONTEXT_CLEAR_SOURCE_QUEUE_SLASH,
                                            Some(&head),
                                        );
                                    }
                                    last_dispatched = if completed { None } else { Some(head) };
                                } else {
                                    if agent_doc_supervisor::steering_wake::is_steering_wake_subject(&head)
                                        && let Some(fingerprint) = steering_wake.fingerprint_for(&head)
                                    {
                                        let items = steering_wake
                                            .tracking()
                                            .observed
                                            .map_or(0, |set| set.items);
                                        steering_wake.send(
                                            agent_doc_supervisor::steering_wake::SteeringWakeEvent::Delivered(
                                                fingerprint.clone(),
                                            ),
                                        );
                                        if let Err(err) = agent_doc_session_check_io::midturn_steering::record_wake_receipt(
                                            &path,
                                            &fingerprint,
                                            items,
                                        ) {
                                            agent_doc_ops_log_io::log_op(
                                                &path,
                                                &format!(
                                                    "steering_wake_receipt_failed file={} error={err:#} (#steeringwake)",
                                                    path.display()
                                                ),
                                            );
                                        }
                                    }
                                    last_dispatched = Some(head);
                                }
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "idle_queue_watch_drain harness={} payload_kind={} submit_mode={}",
                                        harness.binary,
                                        payload_kind,
                                        agent_doc_supervisor::idle_watch::idle_queue_submit_mode(
                                            shared.inject_pane.is_some(),
                                            &harness.binary,
                                        )
                                    ),
                                );
                                // Already recorded in session_log above; only
                                // surface on stderr under verbose input diag so it
                                // does not bleed in front of a full-screen harness
                                // TUI (e.g. OpenCode). (#opencode-stdout-bleed)
                                if agent_doc_tmux_commands::input_diag::verbose_enabled() {
                                    eprintln!(
                                        "[agent-doc] idle-queue watch: drained active queue head via {payload_kind}",
                                    );
                                }
                            }
                        AutoTriggerOutcome::Cancelled => return,
                        outcome => {
                            queue_continuation_triggers.observe_effect_failed();
                            // Do NOT record the head: a failed inject must be
                            // retried on the next quiescent maintenance tick
                            // (`#routemistookclaude`), not suppressed. The
                            // retry repeats the same outcome while the pane
                            // holds (for example `composer_unfocused` behind
                            // Claude's focused agents panel), so it logs once
                            // per outcome (`#routemistookclaude`).
                            let failure_started = observe_idle_drain_skip(
                                &mut drain_skip_tracking,
                                &mut session_log,
                                &path,
                                &shared,
                                &harness,
                                Some(IdleDrainSkip::new(
                                    IdleDrainSkipGate::DispatchFailed,
                                    Some(head.as_str()),
                                    format!("outcome={}", outcome.as_str()),
                                )),
                            );
                            if failure_started {
                                log_event(
                                    &mut session_log,
                                    &format!(
                                        "idle_queue_watch_drain_failed harness={} outcome={}",
                                        harness.binary,
                                        outcome.as_str()
                                    ),
                                );
                            }
                            }
                        }
                    }
                    IdleQueueDrainDecision::SkipNoActiveHead => {
                        // Head drained (or never present): clear dedup so a later
                        // re-enqueue of the same prompt text fires again.
                        last_dispatched = None;
                        last_pending_enter_resubmitted = None;
                        // `#routemistookclaude`: an early `break 'drain` reaches
                        // here on the "nothing observed" defaults. That is the
                        // gate it named, not a cleared skip; an unnamed early
                        // exit keeps the current state.
                        if let Some(skip) = idle_drain_skip_observation(
                            drain_completed,
                            drain_early_skip.take(),
                            None,
                        ) {
                            observe_idle_drain_skip(
                                &mut drain_skip_tracking,
                                &mut session_log,
                                &path,
                                &shared,
                                &harness,
                                skip,
                            );
                        }
                    }
                    IdleQueueDrainDecision::SkipSelfDrivingLoopOwner => {
                        observe_idle_drain_skip(
                            &mut drain_skip_tracking,
                            &mut session_log,
                            &path,
                            &shared,
                            &harness,
                            Some(IdleDrainSkip::new(
                                IdleDrainSkipGate::SelfDrivingLoopOwner,
                                active_head.as_deref(),
                                drain_owner_lease
                                    .as_ref()
                                    .map(|lease| format!("owner={}", lease.owner))
                                    .unwrap_or_default(),
                            )),
                        );
                        // The Claude Code `/loop` owns the drain — proof the
                        // supervisor deferred (the live-verify signal for #kp5z).
                        if let Some(lease) = &drain_owner_lease {
                            let lease_age =
                                current_epoch_secs().saturating_sub(lease.heartbeat_secs);
                            log_event(
                                &mut session_log,
                                &format!(
                                    "idle_queue_drain_decision decision=SkipSelfDrivingLoopOwner owner={} lease_age={}",
                                    lease.owner, lease_age
                                ),
                            );
                        }
                    }
                    // `#routemistookclaude`: these arms used to be silent, so a head
                    // held here for twenty minutes left no trace in ops.log.
                    decision @ (IdleQueueDrainDecision::SkipNotIdle
                    | IdleQueueDrainDecision::SkipTurnActive
                    | IdleQueueDrainDecision::SkipCurrentTransition
                    | IdleQueueDrainDecision::SkipRouteSubmitInFlight
                    | IdleQueueDrainDecision::SkipClearCooldown
                    | IdleQueueDrainDecision::SkipAlreadyDispatched) => {
                        if let Some(skip) = idle_drain_skip_observation(
                            drain_completed,
                            drain_early_skip.take(),
                            idle_drain_decision_skip(
                                decision,
                                active_head.as_deref(),
                                prompt_observation.as_ref(),
                                actor_state_is_ready(&shared),
                            ),
                        ) {
                            observe_idle_drain_skip(
                                &mut drain_skip_tracking,
                                &mut session_log,
                                &path,
                                &shared,
                                &harness,
                                skip,
                            );
                        }
                    }
                }
            }
        })
        .expect("spawn idle-queue watch thread")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The re-exec preflight skips its full-document
    /// read only for an unchanged revision that names the text. A delete-only
    /// edit moves `text_revision` while the state vector can hold still, and a
    /// controller without the field (zero) never short-circuits the read.
    #[test]
    fn reexec_preflight_memo_hits_only_an_unchanged_text_revision() {
        let revision = |text_revision| agent_doc_crdt_relay_io::CurrentRevision::Current {
            lineage: "lineage-a".to_string(),
            state_vector: b"sv-1".to_vec(),
            text_revision,
            live_editors: 1,
            delivery_converged: true,
        };
        let validated = text_identifying_revision(Some(revision(7)));
        assert!(reexec_validation_memo_hit(
            text_identifying_revision(Some(revision(7))).as_ref(),
            validated.as_ref(),
        ));
        assert!(
            !reexec_validation_memo_hit(
                text_identifying_revision(Some(revision(8))).as_ref(),
                validated.as_ref(),
            ),
            "same state vector, new text revision: the text changed"
        );
        assert_eq!(text_identifying_revision(Some(revision(0))), None);
        assert_eq!(
            text_identifying_revision(Some(agent_doc_crdt_relay_io::CurrentRevision::Detached)),
            None
        );
        assert!(!reexec_validation_memo_hit(None, None));
        assert!(!reexec_validation_memo_hit(validated.as_ref(), None));
    }

    fn reported_closeout_fixture() -> (tempfile::TempDir, PathBuf, IdleQueueLifecycleEffects) {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("task.md");
        let prompt = "review the pull request";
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
        std::fs::write(&doc, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.email", "agent-doc@example.invalid"],
            vec!["config", "user.name", "Agent Doc Test"],
            vec!["add", "task.md"],
            vec!["commit", "-m", "initial"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(&args)
                    .current_dir(dir.path())
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "git {args:?}"
            );
        }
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
        let effects = IdleQueueLifecycleEffects {
            cancel: Arc::new(AtomicBool::new(false)),
        };
        agent_doc_queue_io::queue_cmd::project_claim_runtime_state_with_effects(
            &effects, &doc, None,
        )
        .unwrap();
        (dir, doc, effects)
    }

    #[test]
    fn route_supervisor_reconciles_reported_closeout_without_any_stop_hook() {
        let (_dir, doc, effects) = reported_closeout_fixture();
        let before = std::fs::read_to_string(&doc).unwrap();
        assert!(before.contains('☑'), "{before}");
        assert!(!before.contains("The discussion is already resolved."));

        let (closed, settled, head_converged) =
            reconcile_queue_lifecycle_without_stop(&effects, &doc).unwrap();
        assert_eq!(closed, 1);
        assert!(head_converged);
        let after = std::fs::read_to_string(&doc).unwrap();
        assert!(
            after.contains("The discussion is already resolved."),
            "{after}"
        );
        assert!(after.contains("### Re: Subagent completed"), "{after}");
        assert!(after.contains("~~"), "{after}");
        assert!(!after.contains('☑'), "{after}");
        let head = std::process::Command::new("git")
            .args(["show", "HEAD:task.md"])
            .current_dir(doc.parent().unwrap())
            .output()
            .unwrap();
        assert!(head.status.success());
        assert_eq!(String::from_utf8(head.stdout).unwrap(), after);

        let (closed_again, settled_again, head_converged_again) =
            reconcile_queue_lifecycle_without_stop(&effects, &doc).unwrap();
        assert_eq!(closed_again, 0);
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), after);
        assert!(!settled_again);
        assert!(!head_converged_again);
        let _ = settled;
    }

    /// `#closedcyclefeedbackcommit`: the self-heal used to skip commit when
    /// this pass closed nothing and no retained intent was waiting, even
    /// though disk already held a completion cell HEAD did not.
    #[test]
    fn reconcile_commits_attested_feedback_when_the_pass_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("task.md");
        let committed = "\
---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Exchange\n\n\
<!-- agent:exchange patch=append -->\n\
### Re: already committed — agent-doc\n\n\
Done.\n\
<!-- /agent:exchange -->\n\n\
## Queue\n\n\
<!-- agent:queue -->\n\
- leave this row\n\
<!-- /agent:queue -->\n";
        std::fs::write(&doc, committed).unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.email", "agent-doc@example.invalid"],
            vec!["config", "user.name", "Agent Doc Test"],
            vec!["add", "task.md"],
            vec!["commit", "-m", "initial"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(&args)
                    .current_dir(dir.path())
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "git {args:?}"
            );
        }
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let cell = agent_doc_document::subagent_completion::cell(
            "subagent:work",
            "finish the row",
            "abc123",
        );
        let live = committed.replace(
            "<!-- /agent:exchange -->",
            &format!("{cell}\n<!-- /agent:exchange -->"),
        );
        std::fs::write(&doc, &live).unwrap();
        let effects = IdleQueueLifecycleEffects {
            cancel: Arc::new(AtomicBool::new(false)),
        };

        let (closed, settled, head_converged) =
            reconcile_queue_lifecycle_without_stop(&effects, &doc).unwrap();
        assert_eq!(closed, 0);
        assert!(!settled);
        assert!(head_converged);
        let head = std::process::Command::new("git")
            .args(["show", "HEAD:task.md"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(head.status.success());
        let head = String::from_utf8(head.stdout).unwrap();
        assert!(
            head.contains("<!-- agent-doc-subagent-completion key=abc123 -->"),
            "{head}"
        );
        assert!(head.contains("- leave this row"), "{head}");
    }

    #[test]
    fn cancelled_route_reconcile_preserves_reported_work_for_a_later_wake() {
        let (_dir, doc, effects) = reported_closeout_fixture();
        effects.cancel.store(true, Ordering::Release);
        let before = std::fs::read_to_string(&doc).unwrap();
        let error = reconcile_queue_lifecycle_without_stop(&effects, &doc).unwrap_err();
        assert!(
            error.to_string().contains("cancelled before mutation"),
            "{error:#}"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), before);
        assert!(before.contains('☑'));
    }

    #[test]
    fn queue_projection_self_heal_fails_closed_until_closeout_absence_is_proven() {
        for presence in [
            CapturedFinalizePresence::Unknown,
            CapturedFinalizePresence::Present,
        ] {
            assert!(!queue_projection_self_heal_can_start(
                true, true, true, presence
            ));
        }
        assert!(queue_projection_self_heal_can_start(
            true,
            true,
            true,
            CapturedFinalizePresence::Absent,
        ));
    }

    #[test]
    fn queue_projection_self_heal_runs_after_quiet_delivery_during_a_long_turn() {
        // There is deliberately no turn-boundary input: a foreground turn may
        // stay active for minutes. The quiet delivery debounce plus CAS is the
        // boundary for derived projection repair.
        assert!(queue_projection_self_heal_can_start(
            true,
            true,
            true,
            CapturedFinalizePresence::Absent,
        ));
        assert!(!queue_projection_self_heal_can_start(
            true,
            true,
            false,
            CapturedFinalizePresence::Absent,
        ));
    }

    #[test]
    fn superseded_projection_retires_edges_through_terminal_watermark() {
        let terminal = agent_doc_controller_io::project_controller::ControllerStatePlaneCursor {
            controller_generation: 41,
            plane_version: 900,
        };
        for plane_version in [899, 900] {
            let signal = DocumentDeliverySignal {
                cursor: agent_doc_controller_io::project_controller::ControllerStatePlaneCursor {
                    controller_generation: 41,
                    plane_version,
                },
            };
            assert!(!document_delivery_signal_is_newer_than(&signal, terminal));
        }
        let newer = DocumentDeliverySignal {
            cursor: agent_doc_controller_io::project_controller::ControllerStatePlaneCursor {
                controller_generation: 41,
                plane_version: 901,
            },
        };
        assert!(document_delivery_signal_is_newer_than(&newer, terminal));

        let replacement_controller = DocumentDeliverySignal {
            cursor: agent_doc_controller_io::project_controller::ControllerStatePlaneCursor {
                controller_generation: 42,
                plane_version: 1,
            },
        };
        assert!(document_delivery_signal_is_newer_than(
            &replacement_controller,
            terminal
        ));

        let older_controller = DocumentDeliverySignal {
            cursor: agent_doc_controller_io::project_controller::ControllerStatePlaneCursor {
                controller_generation: 40,
                plane_version: u64::MAX,
            },
        };
        assert!(!document_delivery_signal_is_newer_than(
            &older_controller,
            terminal
        ));
    }

    #[test]
    fn final_operator_edit_gets_one_quiet_retry_without_another_delivery_edge() {
        let terminal = agent_doc_controller_io::project_controller::ControllerStatePlaneCursor {
            controller_generation: 41,
            plane_version: 900,
        };
        let final_operator_edge = DocumentDeliverySignal { cursor: terminal };
        assert!(
            !document_delivery_signal_is_newer_than(&final_operator_edge, terminal),
            "the losing CAS watermark retires the final edit edge itself"
        );

        let now = std::time::Instant::now();
        let mut schedule = crate::idle_watch_schedules::QueueProjectionSelfHealSchedule::new();
        let attempt = schedule.claim(now).expect("start reconciles once");
        let not_before = schedule.superseded_after_quiet(
            &attempt,
            "controller_generation=41 plane_version=900",
            QUEUE_PROJECTION_SELF_HEAL_QUIET,
            now,
        );
        assert!(schedule.is_pending(), "Lazily retains one new attempt");
        assert!(!queue_projection_self_heal_can_start(
            schedule.is_pending(),
            schedule.is_due(now),
            now >= not_before,
            CapturedFinalizePresence::Absent,
        ));
        assert!(queue_projection_self_heal_can_start(
            schedule.is_pending(),
            schedule.is_due(not_before),
            true,
            CapturedFinalizePresence::Absent,
        ));
    }

    #[test]
    fn controller_timeout_retries_are_watchdogs_not_pressure_loops() {
        assert_eq!(
            captured_finalize_effect_retry_delay(
                1,
                "timed out after 5.0s waiting for project controller response",
            ),
            CAPTURED_FINALIZE_CONTROLLER_PRESSURE_RETRY,
        );
        assert_eq!(
            captured_finalize_effect_retry_delay(
                7,
                "idempotent state-event retry failed after controller deadline",
            ),
            CAPTURED_FINALIZE_CONTROLLER_PRESSURE_RETRY,
        );
        assert_eq!(
            captured_finalize_effect_retry_delay(1, "editor endpoint disconnected"),
            captured_finalize_resume_retry_delay(1),
        );
    }

    /// `#reportedwritebackdebt`: api.md accumulated `☑️` rows in both its
    /// `main` and `contracts-prs` runs after workers reported while the
    /// coordinator was idle. The idle selector excluded every ledger claim,
    /// including `Reported`, so no document revision arrived to wake the
    /// coordinator that owed integration. Only `Claimed`/`Running` attempts
    /// suppress that wake; a reported attempt must expose the same head again.
    #[test]
    fn supervisor_drainable_head_wakes_for_reported_claim_writeback_debt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        for (file_name, run_id) in [("main", "main"), ("contracts-prs", "\"contracts-prs\"")] {
            let doc = dir.path().join(format!("{file_name}.md"));
            let item_id = format!("reported-{file_name}");
            let item = format!("#{item_id}");
            let owner = format!("subagent:{file_name}");
            let worker = format!("worker:{file_name}");
            let content = format!(
                "<!-- agent:run id={run_id} subagents priority keep go -->\n\
- integrate worker result [{item}]\n\
<!-- /agent:run -->\n"
            );
            std::fs::write(&doc, &content).unwrap();

            let expected = supervisor_drainable_head(&doc, &content)
                .expect("an unclaimed run head must wake the supervisor");
            let (_, claim) = agent_doc_queue_io::queue_claim::claim_with_session(
                &doc, &item, &owner, 3600, None,
            )
            .unwrap();
            assert_eq!(
                supervisor_drainable_head(&doc, &content),
                None,
                "a claimed attempt is still in flight"
            );

            let running = agent_doc_queue_io::queue_claim::start_attempt(
                &doc,
                &item,
                &owner,
                &worker,
                3600,
                claim.generation,
            )
            .unwrap();
            assert_eq!(
                supervisor_drainable_head(&doc, &content),
                None,
                "a running attempt is still in flight"
            );

            agent_doc_queue_io::queue_claim::report_attempt(&doc, &item, Some(running.generation))
                .unwrap();
            assert_eq!(
                supervisor_drainable_head(&doc, &content),
                Some(expected),
                "reported work must wake its coordinator for integration"
            );

            // Exercise the editor-visible shape from the incident as well as
            // the ledger-only shape above. The report projection decorates the
            // row with `☑️ [#owner#generation]`; that UI state is not a
            // terminal queue state and must not hide a later `agent:run` or
            // turn the whole document into "no supervisor-drainable head".
            let projected = format!(
                "## Primary <!-- agent:run id={run_id} subagents priority keep go -->\n\
- ☑️ [#{owner}#{}] integrate worker result [{item}]\n\
<!-- /agent:run -->\n\n\
## Secondary <!-- agent:run id=secondary subagents priority keep go -->\n\
- later sibling\n\
<!-- /agent:run -->\n",
                running.generation,
            );
            assert_eq!(
                supervisor_drainable_head(&doc, &projected),
                Some(item_id),
                "a visible reported marker in one of several runs remains coordinator debt"
            );
        }
    }

    #[test]
    fn codex_capacity_recovery_precedes_the_quiescent_fast_path() {
        let source = include_str!("idle_watch.rs")
            .rsplit_once("\n#[cfg(test)]\nmod tests {")
            .map(|(production, _)| production)
            .expect("tests must remain behind cfg(test)");
        let recovery = source
            .find("codex_model_capacity_recovery_decision(")
            .expect("the idle watch must decide capacity recovery");
        let injection = source[recovery..]
            .find("auto_trigger_inject_command(&shared, &stop, \"continue\", &harness)")
            .map(|offset| recovery + offset)
            .expect("capacity recovery must submit a continuation through the shared path");
        let projection_recovery = source[recovery..injection]
            .find("clear_matching_prompt_dispatch_projection_for_retry(")
            .map(|offset| recovery + offset)
            .expect("capacity recovery must retire a stale matching dispatch projection");
        let fast_path = source[injection..]
            .find("if idle_watch_fast_path_can_sleep(")
            .map(|offset| injection + offset)
            .expect("capacity recovery must run before the quiescent fast path");

        assert!(recovery < injection);
        assert!(projection_recovery < injection);
        assert!(injection < fast_path);
        let refusal = source[injection..fast_path]
            .find("if outcome == AutoTriggerOutcome::DraftRefused {")
            .map(|offset| injection + offset)
            .expect("a refused continue must be handled before the quiescent fast path");
        let between = &source[refusal..fast_path];
        assert!(
            between.contains("saturating_sub(1)")
                && between.contains("codex_model_capacity_error_armed = true"),
            "a draft refusal must not spend the capacity attempt and must stay armed"
        );
    }

    #[test]
    fn stale_supervisor_reexec_refuses_transiently_unterminated_frontmatter() {
        let content = "---\nagent_doc_session: session-api\nagent: codex\nqueue: go\n9---\nBody\n";
        let error = validate_supervisor_reexec_document(content).unwrap_err();

        assert_eq!(format!("{error:#}"), "Unterminated frontmatter block");
    }

    #[test]
    fn stale_supervisor_reexec_allows_valid_frontmatter() {
        let content = "---\nagent_doc_session: session-api\nagent: codex\nqueue: go\n---\nBody\n";

        validate_supervisor_reexec_document(content).unwrap();
    }

    #[test]
    fn stale_supervisor_reexec_bypasses_real_replaced_sender_resolve_error() {
        use agent_doc_turn::authority_recovery::AttachedEditorRecoveryDecision::{
            ReloadEditor, WaitForSenderRecycle,
        };

        let resolve_error = anyhow::Error::new(
            agent_doc_document_realtime_io::AttachedEditorDiskReadRefused {
                file: std::path::PathBuf::from("sample-session.md"),
                reason: "missing_replica".into(),
                remedy: "wait for the route-owned supervisor recycle".into(),
                recovery: WaitForSenderRecycle,
            },
        )
        .context("failed to resolve current document");
        assert!(supervisor_reexec_bypasses_document_failure(&resolve_error));

        let reload_error = anyhow::Error::new(
            agent_doc_document_realtime_io::AttachedEditorDiskReadRefused {
                file: std::path::PathBuf::from("sample-session.md"),
                reason: "missing_replica".into(),
                remedy: "reload the editor".into(),
                recovery: ReloadEditor,
            },
        );
        assert!(!supervisor_reexec_bypasses_document_failure(&reload_error));
        assert!(!supervisor_reexec_bypasses_document_failure(
            &anyhow::anyhow!("unrelated")
        ));
    }

    /// GH #98: foreground start owns the managed pane's tty. Diagnostics from
    /// idle watch belong in the structured event log, never that stderr stream.
    #[test]
    fn stale_busy_reconcile_diagnostic_never_targets_foreground_stderr() {
        let source = include_str!("idle_watch.rs");
        let foreground_notice = [
            "[agent-doc] idle-queue watch:",
            " reconciled stale busy actor",
        ]
        .concat();
        assert!(source.contains("idle_queue_watch_stale_busy_reconciled harness="));
        assert!(
            !source.contains(&foreground_notice),
            "the diagnostic would be typed into the managed pane composer"
        );
    }

    #[test]
    fn agent_change_frontmatter_refresh_is_revision_gated_across_safety_reconciles() {
        let mut refresh = AgentChangeFrontmatterRefresh::default();

        assert!(refresh.due(Some("sv-1")));
        refresh.record(Some("sv-1"));
        assert!(!refresh.due(Some("sv-1")));
        assert!(
            !refresh.due(Some("sv-1")),
            "a bounded safety reconcile must not bypass unchanged content identity"
        );
        assert!(refresh.due(Some("sv-2")));
        refresh.record(Some("sv-2"));
        assert!(!refresh.due(Some("sv-2")));

        let mut unavailable = AgentChangeFrontmatterRefresh::default();
        assert!(unavailable.due(None));
        unavailable.record(None);
        assert!(!unavailable.due(None));
        assert!(unavailable.due(Some("sv-1")));
    }

    #[test]
    fn project_configuration_revision_tracks_both_live_project_files() {
        let dir = tempfile::TempDir::new().unwrap();
        let config_dir = dir.path().join(".agent-doc");
        std::fs::create_dir_all(&config_dir).unwrap();
        let doc = dir.path().join("work.md");
        std::fs::write(&doc, "body\n").unwrap();

        let initial = project_configuration_revision(&doc);
        std::fs::write(config_dir.join("project.md"), "---\nagent: claude\n---\n").unwrap();
        let project_changed = project_configuration_revision(&doc);
        assert_ne!(project_changed, initial);

        std::fs::write(
            config_dir.join("config.toml"),
            "default_agent = \"codex\"\n",
        )
        .unwrap();
        let config_changed = project_configuration_revision(&doc);
        assert_ne!(config_changed, project_changed);
    }

    #[test]
    fn retained_delivery_edge_rearms_captured_finalize_and_retires_operator_gate() {
        let triggers = CapturedFinalizeResumeTriggers::new();
        let key = agent_doc_repair_command_io::CapturedFinalizeResumeKey {
            cycle_id: "cycle-a".to_string(),
            capture_id: "capture-a".to_string(),
            response_sha256: "response-a".to_string(),
        };
        triggers.observe_operation(Some("cycle-a:capture-a:response-a".to_string()));
        triggers.consume_attempt();
        let latched = triggers.operator_verdict_latches();
        let now = std::time::Instant::now();
        let mut retry = crate::idle_watch_schedules::CapturedFinalizeResumeSchedule::new();
        retry.observe_operation(&key);
        let attempt = retry.claim(now).expect("a fresh operation claims");
        retry.needs_operator_verdict(&attempt, &key, latched, "conflict", now);
        assert!(retry.needs_operator());
        // The retained intent holds the only operator latch (plan step 10):
        // it withholds the effect-retry edge however long the verdict stands,
        // so the trigger graph stays quiet without a latch of its own.
        assert!(
            !retry.take_due_edge(now + std::time::Duration::from_secs(3600)),
            "a blind backoff must not retry an operator-required verdict"
        );
        assert!(!triggers.ready());

        assert!(observe_captured_finalize_document_edge(
            &triggers, &mut retry, now,
        ));
        assert!(triggers.ready());
        assert!(!retry.needs_operator());
        assert!(retry.is_due(now));
        assert!(
            !retry.take_due_edge(now),
            "the state edge owns the next attempt"
        );
    }

    /// GH 90: a deterministically unlandable capture is not retired by a
    /// document-state edge (unlike `needs_operator`), and the start gate
    /// refuses to re-attempt it under the same key.
    #[test]
    fn gh90_unlandable_capture_survives_state_edges_and_blocks_reattempts() {
        let triggers = CapturedFinalizeResumeTriggers::new();
        let key = agent_doc_repair_command_io::CapturedFinalizeResumeKey {
            cycle_id: "cycle-a".to_string(),
            capture_id: "capture-a".to_string(),
            response_sha256: "response-a".to_string(),
        };
        triggers.observe_operation(Some("cycle-a:capture-a:response-a".to_string()));
        triggers.consume_attempt();
        let now = std::time::Instant::now();
        let mut retry = crate::idle_watch_schedules::CapturedFinalizeResumeSchedule::new();
        retry.observe_operation(&key);
        let attempt = retry.claim(now).expect("a fresh operation claims");
        retry.unlandable(&attempt, &key, "refused bytes");
        assert!(
            !observe_captured_finalize_document_edge(&triggers, &mut retry, now),
            "an unlandable verdict is not an operator gate a state edge clears"
        );
        assert!(retry.is_unlandable(&key));
        assert!(!retry.is_due(now), "Lazily rejected the unlandable intent");

        assert!(
            include_str!("idle_watch_schedules.rs").contains(&["unlandable: ", "true,"].concat()),
            "the resume schedule lost the GH 90 unlandable latch"
        );
        let source = include_str!("idle_watch.rs");
        for needle in [
            ["CapturedFinalizeResumeOutcome::", "Unlandable {"].concat(),
            ["resume_retry.", "unlandable(&attempt, &key, &reason)"].concat(),
            [
                "&& !needs_operator\n",
                "                                    && !unlandable,",
            ]
            .concat(),
            ["action=stop_retrying recovery=", "\\\"{recovery}\\\""].concat(),
        ] {
            assert!(
                source.contains(needle.as_str()),
                "idle watch lost the GH 90 unlandable wiring: missing `{needle}`"
            );
        }
    }

    #[test]
    fn retained_delivery_edge_preempts_a_live_owner_lease_retry() {
        let triggers = CapturedFinalizeResumeTriggers::new();
        let key = agent_doc_repair_command_io::CapturedFinalizeResumeKey {
            cycle_id: "cycle-a".to_string(),
            capture_id: "capture-a".to_string(),
            response_sha256: "response-a".to_string(),
        };
        triggers.observe_operation(Some("cycle-a:capture-a:response-a".to_string()));
        triggers.consume_attempt();
        let now = std::time::Instant::now();
        let mut retry = crate::idle_watch_schedules::CapturedFinalizeResumeSchedule::new();
        retry.observe_operation(&key);
        let attempt = retry.claim(now).expect("a fresh operation claims");
        retry.lease_held(&attempt, &key, std::time::Duration::from_secs(300), now);
        assert!(!retry.is_due(now));

        assert!(
            !observe_captured_finalize_document_edge(&triggers, &mut retry, now),
            "preempting a lease retry must not claim that an operator gate cleared"
        );
        assert!(triggers.ready());
        assert!(retry.is_due(now));
        assert!(
            !retry.take_due_edge(now),
            "the state edge owns the next attempt"
        );
    }

    #[test]
    fn captured_closeout_precedes_stale_recycle_at_an_open_cycle_boundary() {
        let resume = CapturedFinalizeResumeFacts {
            captured_operation_present: true,
            actor_ready: false,
            current_transition_pending: false,
            ipc_inflight: 0,
            worker_in_flight: false,
            retry_cooldown_elapsed: true,
            controller_pressure_cooldown: false,
            stale_recycle_pending: true,
            exclusive_supervisor_maintenance: false,
        };
        assert!(
            captured_finalize_resume_should_start(resume),
            "the captured closeout is the operation that creates the recycle-safe boundary"
        );
        assert_eq!(
            supervisor_recycle_action(
                true,
                true,
                SupervisorRecycleCheckpoint::TurnBoundary,
                true,
                false,
                false,
                false,
                false,
                true,
            ),
            SupervisorRecycleAction::DeferCycleOpen,
            "stale recycle must wait while the captured closeout owns the open cycle"
        );
        assert_eq!(
            supervisor_recycle_action(
                true,
                true,
                SupervisorRecycleCheckpoint::TurnBoundary,
                true,
                false,
                false,
                false,
                false,
                false,
            ),
            SupervisorRecycleAction::RecycleImmediate,
            "once closeout retires the cycle, the deferred stale recycle becomes eligible"
        );
    }

    #[test]
    fn stable_document_maintenance_does_not_schedule_controller_reconcile() {
        let observed = std::time::Instant::now();

        assert!(!idle_watch_revision_observation_due(
            false,
            false,
            Some(observed),
            observed + IDLE_WATCH_QUIESCENT_MAINTENANCE_INTERVAL,
        ));
        assert!(idle_watch_revision_observation_due(
            true,
            false,
            Some(observed),
            observed + IDLE_WATCH_QUIESCENT_MAINTENANCE_INTERVAL,
        ));
        assert!(idle_watch_revision_observation_due(
            false,
            false,
            Some(observed),
            observed + IDLE_WATCH_SAFETY_REVISION_INTERVAL,
        ));
    }

    #[test]
    fn unchanged_safety_revision_does_not_force_projection_reconcile() {
        assert!(!idle_watch_projection_reconcile_due(
            true, false, false, false
        ));
        assert!(idle_watch_projection_reconcile_due(
            false, false, false, false
        ));
        assert!(idle_watch_projection_reconcile_due(
            true, true, false, false
        ));
        assert!(idle_watch_projection_reconcile_due(
            true, false, true, false
        ));
    }

    /// `#routemistookclaude`: every decision arm that holds a head names its gate,
    /// and `SkipNotIdle` says what hid the prompt. Replaying one held state for
    /// an hour of 500ms ticks logs exactly one start line.
    #[test]
    fn silent_drain_decision_arms_log_their_skip_once_per_transition() {
        use agent_doc_supervisor::detection::{
            IdleQueuePromptObservation, IdleQueuePromptVisibility,
        };
        let head = "/agent-doc tasks/sdk/sdk-dev.md";
        let refused = (
            IdleQueuePromptObservation {
                visibility: IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer,
                live_pane_dispatch_ready: Some(Some(false)),
            },
            None,
        );
        let skip = idle_drain_decision_skip(
            IdleQueueDrainDecision::SkipNotIdle,
            Some(head),
            Some(&refused),
            true,
        )
        .expect("SkipNotIdle holds the head");
        assert_eq!(skip.gate, IdleDrainSkipGate::NotIdle);
        assert_eq!(
            skip.detail,
            "prompt=screen_composer_occupied_live_pane_refused actor_ready=true"
        );
        let hidden = (
            IdleQueuePromptObservation {
                visibility: IdleQueuePromptVisibility::Hidden,
                live_pane_dispatch_ready: None,
            },
            Some("active claude turn".to_string()),
        );
        assert_eq!(
            idle_drain_decision_skip(
                IdleQueueDrainDecision::SkipNotIdle,
                Some(head),
                Some(&hidden),
                false,
            )
            .unwrap()
            .detail,
            "prompt=screen_hidden blocker=\"active claude turn\" actor_ready=false"
        );
        assert_eq!(
            idle_drain_decision_skip(IdleQueueDrainDecision::SkipNotIdle, Some(head), None, true)
                .unwrap()
                .detail,
            "prompt=unobserved actor_ready=true"
        );
        for (decision, gate) in [
            (
                IdleQueueDrainDecision::SkipTurnActive,
                IdleDrainSkipGate::TurnActive,
            ),
            (
                IdleQueueDrainDecision::SkipCurrentTransition,
                IdleDrainSkipGate::CurrentTransition,
            ),
            (
                IdleQueueDrainDecision::SkipRouteSubmitInFlight,
                IdleDrainSkipGate::RouteSubmitInFlight,
            ),
            (
                IdleQueueDrainDecision::SkipClearCooldown,
                IdleDrainSkipGate::ClearCooldown,
            ),
            (
                IdleQueueDrainDecision::SkipAlreadyDispatched,
                IdleDrainSkipGate::AlreadyDispatched,
            ),
            (
                IdleQueueDrainDecision::SkipSelfDrivingLoopOwner,
                IdleDrainSkipGate::SelfDrivingLoopOwner,
            ),
        ] {
            assert_eq!(
                idle_drain_decision_skip(decision, Some(head), Some(&refused), true)
                    .map(|skip| skip.gate),
                Some(gate),
                "{decision:?}"
            );
        }
        for decision in [
            IdleQueueDrainDecision::Dispatch,
            IdleQueueDrainDecision::SkipNoActiveHead,
        ] {
            assert_eq!(
                idle_drain_decision_skip(decision, Some(head), Some(&refused), true),
                None
            );
        }
        assert_eq!(
            idle_drain_decision_skip(IdleQueueDrainDecision::SkipClearCooldown, None, None, true),
            None,
            "a cooldown with no head holds nothing"
        );

        let t0 = std::time::Instant::now();
        let mut tracking = IdleDrainSkipTracking::default();
        let mut logged = Vec::new();
        for tick in 0..7200u64 {
            let observation = idle_drain_skip_observation(
                true,
                None,
                idle_drain_decision_skip(
                    IdleQueueDrainDecision::SkipNotIdle,
                    Some(head),
                    Some(&refused),
                    true,
                ),
            )
            .expect("a completed drain always observes");
            if let Some(transition) =
                tracking.observe(observation, t0 + Duration::from_millis(500 * tick))
            {
                logged.push(transition.event("file=sdk-dev.md harness=claude pane=%2"));
            }
        }
        assert_eq!(logged.len(), 1, "{logged:#?}");
        assert!(logged[0].contains("gate=not_idle"), "{}", logged[0]);
        assert!(
            logged[0].contains("prompt=screen_composer_occupied_live_pane_refused"),
            "{}",
            logged[0]
        );
        let ended = tracking
            .observe(
                idle_drain_skip_observation(true, None, None).unwrap(),
                t0 + Duration::from_secs(3600),
            )
            .expect("the dispatch that clears the hold logs once");
        assert!(
            ended.event("file=f").contains("gate=not_idle"),
            "{}",
            ended.event("file=f")
        );
        assert!(ended.event("file=f").contains("held_ms=3600000"));
    }

    /// `#routemistookclaude`: an early `break 'drain` reaches the decision on the
    /// hoisted "nothing observed" defaults (`SkipNoActiveHead`). The gate the
    /// early exit named wins; an unnamed early exit does not end the state.
    #[test]
    fn an_early_drain_exit_names_its_gate_instead_of_ending_the_skip() {
        let early = IdleDrainSkip::new(IdleDrainSkipGate::QueueAuthorityUnavailable, None, "");
        let decision = IdleDrainSkip::new(IdleDrainSkipGate::NotIdle, Some("h"), "");
        assert_eq!(
            idle_drain_skip_observation(false, Some(early.clone()), None),
            Some(Some(early.clone()))
        );
        assert_eq!(
            idle_drain_skip_observation(false, Some(early.clone()), Some(decision.clone())),
            Some(Some(early))
        );
        assert_eq!(idle_drain_skip_observation(false, None, None), None);
        assert_eq!(
            idle_drain_skip_observation(false, None, Some(decision.clone())),
            Some(Some(decision.clone()))
        );
        assert_eq!(idle_drain_skip_observation(true, None, None), Some(None));
        assert_eq!(
            idle_drain_skip_observation(true, None, Some(decision.clone())),
            Some(Some(decision))
        );
    }

    /// `#routemistookclaude` (sdk-dev.md, pane `%2`, 2026-12-06 19:35–19:58Z):
    /// route queued a trigger behind what it read as a foreign draft and the
    /// controller left the drain to this watch. The actor was `ready`, so after
    /// the one drain that followed the queue edge returned `SkipNotIdle` the
    /// watch sat on its quiescent fast path: no document edge, no revision
    /// change, no busy→ready edge, so the drain never ran again and the pane
    /// was never re-read. A head held by a pane-answered gate re-runs the drain
    /// on every quiescent maintenance tick, with an unchanged document.
    #[test]
    fn a_hold_without_a_document_edge_reprobes_on_the_quiescent_interval() {
        let observed = std::time::Instant::now();
        let next_maintenance = observed + IDLE_WATCH_QUIESCENT_MAINTENANCE_INTERVAL;
        let mut tracking = IdleDrainSkipTracking::default();
        for gate in [
            IdleDrainSkipGate::NotIdle,
            IdleDrainSkipGate::QueueEditInFlight,
        ] {
            tracking.observe(Some(IdleDrainSkip::new(gate, Some("h"), "")), observed);
            let skip_reprobe_due = tracking.needs_quiescent_reprobe();
            assert!(
                idle_watch_revision_observation_due(
                    false,
                    skip_reprobe_due,
                    Some(observed),
                    next_maintenance,
                ),
                "{gate:?}"
            );
            assert!(
                idle_watch_projection_reconcile_due(true, false, false, skip_reprobe_due),
                "an unchanged revision must not park a head held by {gate:?}"
            );
        }

        // A head held by document/controller state keeps waiting for its edge.
        tracking.observe(
            Some(IdleDrainSkip::new(
                IdleDrainSkipGate::AlreadyDispatched,
                Some("/agent-doc tasks/sdk/sdk-dev.md"),
                "",
            )),
            next_maintenance,
        );
        let skip_reprobe_due = tracking.needs_quiescent_reprobe();
        assert!(!idle_watch_revision_observation_due(
            false,
            skip_reprobe_due,
            Some(observed),
            next_maintenance,
        ));
        assert!(!idle_watch_projection_reconcile_due(
            true,
            false,
            false,
            skip_reprobe_due
        ));
    }

    #[test]
    fn unavailable_queue_authority_enters_fail_closed_quiescence() {
        let now = std::time::Instant::now();
        let mut queue_state_observed = false;
        let mut last_quiescent_maintenance = None;

        record_idle_watch_queue_observation_attempt(
            &mut queue_state_observed,
            &mut last_quiescent_maintenance,
            true,
            false,
            now,
        );

        assert!(queue_state_observed);
        assert_eq!(last_quiescent_maintenance, Some(now));
        assert!(idle_watch_fast_path_can_sleep(
            queue_state_observed,
            true,
            false,
            false,
        ));
    }

    #[test]
    fn document_delivery_wake_debounce_coalesces_a_burst() {
        let first = std::time::Instant::now();
        let second = first + std::time::Duration::from_millis(300);
        let mut debounce = DocumentDeliveryWakeDebounce::default();

        debounce.observe_edge(first);
        assert!(!debounce.take_ready(second));

        debounce.observe_edge(second);
        assert!(!debounce.take_ready(
            second + DOCUMENT_DELIVERY_WAKE_DEBOUNCE - std::time::Duration::from_millis(1)
        ));
        assert!(debounce.take_ready(second + DOCUMENT_DELIVERY_WAKE_DEBOUNCE));
        assert!(
            !debounce.take_ready(
                second + DOCUMENT_DELIVERY_WAKE_DEBOUNCE + std::time::Duration::from_secs(1)
            ),
            "one burst must produce one reconcile receipt"
        );
    }

    #[test]
    fn queue_head_must_remain_stable_for_the_typing_settle_interval() {
        let first = std::time::Instant::now();
        let settle = std::time::Duration::from_secs(2);
        let mut gate = QueueHeadDispatchSettle::default();

        assert!(!gate.observe(Some("We just"), first, settle));
        assert!(!gate.observe(
            Some("We just"),
            first + std::time::Duration::from_millis(1900),
            settle,
        ));
        assert!(gate.observe(
            Some("We just"),
            first + std::time::Duration::from_secs(2),
            settle,
        ));

        assert!(!gate.observe(
            Some("We just had an excessive logging spike. Please assess."),
            first + std::time::Duration::from_millis(2100),
            settle,
        ));
        assert!(!gate.observe(None, first + std::time::Duration::from_secs(5), settle,));
        assert!(!gate.observe(
            Some("next item"),
            first + std::time::Duration::from_secs(6),
            settle,
        ));
    }

    fn large_session_document(rows: &str) -> String {
        // ~1.3 MB of exchange, which quotes a stage token the way a long
        // session's replies do (`#idlewatchcpu`, haiven-dev `sdk-dev.md`).
        let mut content = format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n<!-- agent:queue go -->\n{rows}<!-- /agent:queue -->\n\n## Exchange <!-- agent:exchange patch=append -->\n"
        );
        for turn in 0..9_000 {
            content.push_str(&format!(
                "### Re: turn {turn}\n\nThe worker reran `#review agent=codex` and reported a long, ordinary paragraph of findings for turn {turn} that nobody edits again.\n\n"
            ));
        }
        content.push_str("<!-- /agent:exchange -->\n");
        content
    }

    fn queue_head_derivations() -> u64 {
        QUEUE_HEAD_DERIVATIONS.with(std::cell::Cell::get)
    }

    /// `#idlewatchcpu`: a detached (disk-authority) supervisor polls every
    /// 500 ms. An unchanged document must be derived once, not once per tick:
    /// the derivation reads the claim, lineage and receipt ledgers and plans
    /// every queue block, which measured ~0.5-0.7 s per derivation on a copy
    /// of the 2 MB haiven-dev `sdk-dev.md` session. A claim change re-derives
    /// from the cached text; a file change re-reads it.
    #[test]
    fn an_unchanged_disk_document_is_derived_once_across_idle_ticks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("large-session.md");
        let content = large_session_document("- do [#alpha]\n- do [#beta]\n");
        assert!(content.len() > 1_000_000, "fixture is a large session");
        std::fs::write(&doc, &content).unwrap();
        let head = |doc: &Path| match idle_watch_disk_queue_head(doc) {
            QueueHeadObservation::Observed { head, transition } => {
                assert_eq!(transition, IdleQueueTransition::Converged);
                head
            }
            QueueHeadObservation::AuthorityUnavailable => panic!("disk is the authority"),
        };

        let before = queue_head_derivations();
        for _ in 0..20 {
            assert_eq!(head(&doc).as_deref(), Some("alpha"));
        }
        assert_eq!(
            queue_head_derivations() - before,
            1,
            "twenty idle ticks over an unchanged document derive it once"
        );

        agent_doc_queue_io::queue_claim::claim(&doc, "#alpha", "subagent:alpha", 600).unwrap();
        for _ in 0..5 {
            assert_eq!(head(&doc).as_deref(), Some("beta"), "the claim hides alpha");
        }
        assert_eq!(
            queue_head_derivations() - before,
            2,
            "a claim mutation re-derives once from the cached text"
        );

        let edited = large_session_document("- do [#gamma]\n- do [#alpha]\n- do [#beta]\n");
        std::fs::write(&doc, &edited).unwrap();
        for _ in 0..5 {
            assert_eq!(head(&doc).as_deref(), Some("gamma"), "the edit is observed");
        }
        assert_eq!(
            queue_head_derivations() - before,
            3,
            "an edit re-derives once"
        );
    }

    /// `#idlewatchcpu`: every path through the idle-queue watch, including each
    /// skip that `continue`s, re-enters the loop at its interval sleep. Nothing
    /// may precede it in the loop body, or a skip path could spin.
    #[test]
    fn every_idle_watch_tick_starts_with_the_interval_sleep() {
        let source = include_str!("idle_watch.rs")
            .rsplit_once("\n#[cfg(test)]\nmod tests {")
            .map(|(production, _)| production)
            .unwrap();
        let watch = &source[source
            .find("pub(super) fn spawn_idle_queue_watch_thread(")
            .unwrap()..];
        let body = &watch[watch.find("\n    loop {\n").unwrap() + "\n    loop {\n".len()..];
        let start = body.trim_start();
        let open = start.find('{').unwrap_or(start.len());
        assert!(
            start.starts_with("if !sleep_with_stop(")
                && start[..open].contains("idle_watch_poll_delay("),
            "the idle watch loop must sleep before any work"
        );
        assert!(
            !start[..open].contains(';'),
            "nothing but the interval sleep may precede the loop body"
        );
    }

    /// `#idlewatchrevisiongate`: the memo answers only for the revision it was
    /// built from.
    ///
    /// `CurrentRevision`'s doc comment already promised this ("the idle
    /// supervisor compares this value before asking the relay to materialize the
    /// canonical markdown"), and the RPC and `PartialEq` both shipped — the call
    /// site just never compared. This pins the comparison itself: same revision
    /// serves the cached head, any moved field forces a fresh read.
    #[test]
    fn the_queue_head_memo_only_answers_for_the_revision_it_was_built_from() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("memo.md");
        std::fs::write(&doc, "# memo\n").unwrap();

        let revision = |lineage: &str, sv: &[u8], live: usize, converged: bool| {
            agent_doc_crdt_relay_io::CurrentRevision::Current {
                lineage: lineage.to_string(),
                state_vector: sv.to_vec(),
                text_revision: 0,
                live_editors: live,
                delivery_converged: converged,
            }
        };
        let observed = QueueHeadObservation::Observed {
            head: Some("do [#alpha]".to_string()),
            transition: IdleQueueTransition::Converged,
        };
        let claims = agent_doc_queue_io::queue_claim::snapshot(&doc).unwrap();

        let base = revision("lineage-a", b"sv-1", 1, true);
        memoize_queue_head(
            &doc,
            Some(base.clone()),
            Some(claims.clone()),
            "# memo\n".to_string(),
            &observed,
        );
        assert_eq!(
            memoized_queue_head(&doc, &base, &claims),
            Some(observed.clone()),
            "an unchanged revision must be served from the memo, not a full-text read"
        );

        // Every field of the revision is part of the identity: lineage prevents
        // a canonical replacement from colliding with an earlier state vector,
        // while `live_editors` / `delivery_converged` change the transition the
        // drain acts on even when the text has not moved.
        for moved in [
            revision("lineage-b", b"sv-1", 1, true),
            revision("lineage-a", b"sv-2", 1, true),
            revision("lineage-a", b"sv-1", 2, true),
            revision("lineage-a", b"sv-1", 1, false),
        ] {
            assert_eq!(
                memoized_queue_head(&doc, &moved, &claims),
                None,
                "a moved revision must force a fresh read: {moved:?}"
            );
        }

        // Without a cheap revision to key on, the entry is dropped rather than
        // left where a later probe could match it against a revision this
        // observation never had.
        memoize_queue_head(
            &doc,
            None,
            Some(claims.clone()),
            "# memo\n".to_string(),
            &observed,
        );
        assert_eq!(memoized_queue_head(&doc, &base, &claims), None);
    }

    /// `#idlewatchclaimrevisiongate`: a long-lived worker claim must not disable
    /// the document-revision memo. A claim mutation re-evaluates the cached
    /// canonical text once, then subsequent ticks serve the new observation.
    #[test]
    fn the_queue_head_memo_reconciles_claim_changes_without_a_document_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("memo-claims.md");
        let content = "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n<!-- agent:queue go -->\n- do [#alpha]\n- do [#beta]\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, content).unwrap();
        let revision = agent_doc_crdt_relay_io::CurrentRevision::Current {
            lineage: "lineage-a".to_string(),
            state_vector: b"sv-1".to_vec(),
            text_revision: 0,
            live_editors: 1,
            delivery_converged: true,
        };
        let before = agent_doc_queue_io::queue_claim::snapshot(&doc).unwrap();
        let observed = QueueHeadObservation::Observed {
            head: Some("alpha".to_string()),
            transition: IdleQueueTransition::Converged,
        };
        memoize_queue_head(
            &doc,
            Some(revision.clone()),
            Some(before),
            content.to_string(),
            &observed,
        );

        agent_doc_queue_io::queue_claim::claim(&doc, "#alpha", "subagent:alpha", 60).unwrap();
        let claimed = agent_doc_queue_io::queue_claim::snapshot(&doc).unwrap();
        assert_eq!(
            memoized_queue_head(&doc, &revision, &claimed),
            Some(QueueHeadObservation::Observed {
                head: Some("beta".to_string()),
                transition: IdleQueueTransition::Converged,
            }),
            "the claim change must reveal the next head from cached text"
        );
        assert_eq!(
            memoized_queue_head(&doc, &revision, &claimed),
            Some(QueueHeadObservation::Observed {
                head: Some("beta".to_string()),
                transition: IdleQueueTransition::Converged,
            }),
            "a stable live claim must remain memoized"
        );
    }

    #[test]
    fn idle_queue_transition_maps_delivery_convergence() {
        assert_eq!(
            IdleQueueTransition::from_converged(true),
            IdleQueueTransition::Converged
        );
        assert_eq!(
            IdleQueueTransition::from_converged(false),
            IdleQueueTransition::Pending
        );
    }

    #[test]
    fn missing_queue_authority_does_not_block_context_clear_settlement() {
        assert!(queue_authority_unavailable_blocks_idle_tick(
            false, false, false
        ));
        assert!(!queue_authority_unavailable_blocks_idle_tick(
            true, false, false
        ));
        assert!(!queue_authority_unavailable_blocks_idle_tick(
            false, true, false
        ));
        assert!(!queue_authority_unavailable_blocks_idle_tick(
            false, false, true
        ));
    }

    #[test]
    fn disk_queue_head_reports_converged_transition() {
        // `#recycletransitionwedge`: on the disk-authority path there is no editor
        // delivery in flight, so the drain must never be told a transition is
        // pending — that is what used to skip the drain on every tick.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("d.md");
        std::fs::write(&doc, "---\nqueue_active: true\n---\n\n").unwrap();
        match idle_watch_disk_queue_head(&doc) {
            QueueHeadObservation::Observed { transition, .. } => {
                assert_eq!(transition, IdleQueueTransition::Converged);
            }
            QueueHeadObservation::AuthorityUnavailable => {
                panic!("disk authority must always observe")
            }
        }
    }

    #[test]
    fn idle_watch_transition_never_reads_the_process_local_relay() {
        // The regression guard (`#recycletransitionwedge`). The supervisor process
        // never hosts a CRDT hub — only the project controller registers replicas,
        // and the supervisor IPC protocol rejects the replica methods outright. So
        // any `current_text_for_file*` read from this module resolves against an
        // always-empty local `hub_registry()`; once durable liveness says an editor
        // is attached that miss reads as `EditorAttachedMissingReplica` forever,
        // pinning `current_transition_pending` true and wedging the queue drain
        // with no self-heal (observed live after an execve self-recycle).
        //
        // Transition state must be resolved through the controller instead. Assert
        // the source has no local-relay read left in it, so a future edit cannot
        // silently reintroduce the wedge.
        // Built from fragments so this guard never matches its own source text.
        let needle = ["agent_doc_crdt_relay_io", "::", "current_text", "_for_file"].concat();
        let offenders: Vec<&str> = include_str!("idle_watch.rs")
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .filter(|line| line.contains(needle.as_str()))
            .collect();
        assert!(
            offenders.is_empty(),
            "idle_watch must resolve document text/transition state through the \
             project controller, never the supervisor-local relay registry; found: {offenders:#?}"
        );
    }

    /// `#fixthrashingbackground`: a quiescent idle tick reads nothing.
    ///
    /// The loop primed turn attribution at the top of every 500ms tick, which is
    /// a document-projection read (a controller RPC) per tick per supervisor
    /// even when the tick then sleeps through the quiescent fast path. Priming
    /// must stay ahead of domain dispatch (`#0.35.413`) but behind every
    /// quiescent `continue`; and the steering wake must carry settle evidence,
    /// or a held candidate re-arms its recheck (a full-text read) forever.
    #[test]
    fn quiescent_idle_ticks_read_no_projection_and_steering_wake_carries_settle_evidence() {
        let source = include_str!("idle_watch.rs");
        let loop_body = &source[source
            .find("let _turn_attribution = agent_doc_ops_log_io::begin_turn_attribution_scope();")
            .expect("tick scope")..];
        let prime = ["agent_doc_ops_log_io::", "prime_turn_attribution(&path);"].concat();
        let prime_at = loop_body.find(&prime).expect("priming before dispatch");
        assert_eq!(
            loop_body.matches(&prime).count(),
            1,
            "the idle tick primes turn attribution exactly once"
        );
        for quiescent_exit in [
            "if idle_watch_fast_path_can_sleep(",
            "if !idle_watch_revision_observation_due(",
            "if !idle_watch_projection_reconcile_due(",
        ] {
            let at = loop_body.find(quiescent_exit).expect(quiescent_exit);
            assert!(
                at < prime_at,
                "`{quiescent_exit}` must exit a quiescent tick before turn attribution is primed"
            );
        }
        let dispatch_at = loop_body
            .find("let clear_cooldown_active = clear_cooldown_blocks_auto_dispatch(")
            .expect("domain dispatch");
        assert!(
            prime_at < dispatch_at,
            "attribution is primed before domain dispatch"
        );

        let wake = ["midturn_steering::", "observe_for_wake("].concat();
        assert!(
            !source.contains(&wake),
            "the idle wake must use `observe_for_wake_with` and its settle carry"
        );
        assert!(source.contains("observe_for_wake_with("));
    }

    #[test]
    fn generation_transition_never_weakens_an_uncaptured_open_cycle() {
        let source = include_str!("idle_watch.rs");
        assert!(source.contains("let effective_cycle_open = cycle_open;"));
        let forbidden = [
            ["cycle_open && !", "escalate"].concat(),
            ["effective_cycle_open && !", "stale_safe_checkpoint"].concat(),
            ["!effective_cycle_open || ", "stale_restart_safe_checkpoint"].concat(),
            ["supervisor_cycle_", "stale_resolved"].concat(),
            ["pipeline_frontmatter::", "mark_abandoned"].concat(),
        ];
        for forbidden in forbidden {
            assert!(
                !source.contains(&forbidden),
                "idle-watch must not weaken or retire an open cycle via `{forbidden}`"
            );
        }
    }

    /// A harness terminal receipt can arrive after an idle tick. Recovery
    /// must see it even when no restart or recycle has been requested.
    #[test]
    fn idle_watch_reclaims_an_orphaned_empty_preflight_independently_of_recycle() {
        let source = include_str!("idle_watch.rs");
        let probe_start = source
            .find("if empty_preflight_reclaim_probe_due && effective_cycle_open {")
            .expect("independent reclaim cadence must exist");
        let restart_position = source
            .find("let restart_action = supervisor_restart_action(")
            .expect("restart policy must exist");
        let recycle_position = source
            .find("let recycle_action = supervisor_recycle_action(")
            .expect("recycle policy must exist");
        assert!(
            probe_start < restart_position && probe_start < recycle_position,
            "empty-preflight recovery must run before restart and recycle policy"
        );

        let probe = &source[probe_start..restart_position.min(recycle_position)];
        let terminal_recovery = probe
            .find("cancel_preflight_cycle_after_harness_turn_end(")
            .expect("reclaim must require the authoritative terminal receipt");
        let receipt = probe
            .find("supervisor_empty_preflight_reclaim_probe file=")
            .expect("independent reclaim receipt must exist");
        assert!(
            terminal_recovery < receipt,
            "log the outcome of terminal recovery"
        );
        for fallback in [
            "cancel_preflight_cycle_after_owner_release(",
            "stalled_before_response_capture_cycle(",
            "STALLED_CYCLE_RESOLVE_SECS",
            "mark_abandoned",
        ] {
            assert!(
                !probe.contains(fallback),
                "an idle tick must not retire an unanswered cycle through {fallback}"
            );
        }

        let recycle_owned_counter = ["recycle_cycle_", "open_deferrals"].concat();
        assert!(
            !source.contains(&recycle_owned_counter),
            "reclaim cadence must not depend on recycle deferral state"
        );
    }

    #[test]
    fn behavior_contract_check_follows_restart_policy_and_stays_out_of_reclaim_probe() {
        let source = include_str!("idle_watch.rs");
        let probe_start = source
            .find("if empty_preflight_reclaim_probe_due && effective_cycle_open {")
            .expect("reclaim probe");
        let restart_position = source
            .find("let restart_action = supervisor_restart_action(")
            .expect("restart policy");
        let check = source
            .find("behavior_contract::idle_enforcement(")
            .expect("behavior-contract cadence");
        assert!(restart_position < check, "check after restart policy");
        let probe = &source[probe_start..restart_position];
        assert!(
            !probe.contains("idle_enforcement("),
            "the behavior check is not part of empty-preflight reclaim"
        );
        assert!(!probe.contains("behavior_contract_violation"));
        let check_body = &source[check..check + 4500];
        assert!(check_body.contains("deliver_behavior_contract("));
        assert!(check_body.contains("injects_when_idle()"));
        assert!(check_body.contains("auto_trigger_inject_command("));
    }

    /// `#stalesupresumedeadlock`: a latched captured-resume verdict in a
    /// generation whose running image is already due for replacement must feed the
    /// capture-backed recycle slot, or the open cycle holds the recycle that
    /// alone could close it (2026-09-30 06:17-06:35 UTC, agent-doc-bugs.md). A
    /// generic request marker is not generation staleness: a delayed producer
    /// may write one after the replacement has already started.
    #[test]
    fn latched_capture_resume_requires_actual_generation_staleness() {
        let source = include_str!("idle_watch.rs");
        // Built from fragments so this guard never matches its own source text.
        let join = ["stale_generation_capture_resume", "_needs_recycle("].concat();
        let stale_generation = ["supervisor_stale || ", "own_binary_replaced,"].concat();
        let generic_request = ["supervisor_stale || ", "recycle_requested,"].concat();
        let latch = ["resume_retry.", "needs_operator(),"].concat();
        let slot = ["|| stale_capture_resume", "_latched)"].concat();
        for needle in [&join, &stale_generation, &latch, &slot] {
            assert!(
                source.contains(needle.as_str()),
                "idle watch lost the stale capture-resume recycle wiring: missing `{needle}`"
            );
        }
        assert!(
            !source.contains(&generic_request),
            "a generic marker must not make an already-fresh generation capture-recycle again"
        );
    }

    #[test]
    fn empty_preflight_reclaim_is_vetoed_by_a_live_harness_turn() {
        // #reclaimliveturn: a live turn marker protects the cycle however long
        // the agent has been working; only an idle harness may be reclaimed.
        assert!(!supervisor_may_reclaim_empty_preflight(true, true));
        assert!(supervisor_may_reclaim_empty_preflight(true, false));
        assert!(!supervisor_may_reclaim_empty_preflight(false, false));

        let source = include_str!("idle_watch.rs");
        // Built from fragments so this guard never matches its own source text.
        let gate = [
            "let reclaim_outcome = if ",
            "supervisor_may_reclaim",
            "_empty_preflight(",
        ]
        .concat();
        assert!(
            source.contains(&gate),
            "the idle-watch reclaim must go through the live-turn veto"
        );
        assert!(
            source.contains("harness_turn_live={}"),
            "the reclaim receipt must report whether a live turn vetoed the reclaim"
        );
    }

    /// `#fixthrashingbackground`: the reclaim cadence must not wake a closed,
    /// idle document's whole pipeline; only an open (or unknown) cycle or an
    /// in-flight handler makes the probe due.
    #[test]
    fn empty_preflight_reclaim_probe_is_due_only_when_something_could_be_reclaimed() {
        assert!(!empty_preflight_reclaim_candidate(Some(false), 0));
        assert!(empty_preflight_reclaim_candidate(Some(true), 0));
        assert!(empty_preflight_reclaim_candidate(Some(false), 1));
        assert!(
            empty_preflight_reclaim_candidate(None, 0),
            "an unreadable cycle state is not proof the cycle closed"
        );
        let source = include_str!("idle_watch.rs");
        let gate = [
            "empty_preflight_reclaim_probe_due(empty_preflight_reclaim_ticks)\n",
            "                        && empty_preflight_reclaim_candidate(",
        ]
        .concat();
        assert!(
            source.contains(&gate),
            "the urgent reclaim cadence must be gated on a reclaimable cycle"
        );
    }

    #[test]
    fn empty_preflight_reclaim_probe_has_a_bounded_independent_cadence() {
        assert!(empty_preflight_reclaim_probe_due(0));
        assert!(!empty_preflight_reclaim_probe_due(
            EMPTY_PREFLIGHT_RECLAIM_TICK_INTERVAL - 1
        ));
        assert!(empty_preflight_reclaim_probe_due(
            EMPTY_PREFLIGHT_RECLAIM_TICK_INTERVAL
        ));
    }

    #[test]
    fn idle_watch_fast_path_requires_observed_ready_nonurgent_state() {
        assert!(idle_watch_fast_path_can_sleep(true, true, false, false));
        assert!(!idle_watch_fast_path_can_sleep(false, true, false, false));
        assert!(!idle_watch_fast_path_can_sleep(true, false, false, false));
        assert!(!idle_watch_fast_path_can_sleep(true, true, true, false));
        assert!(!idle_watch_fast_path_can_sleep(true, true, false, true));
    }

    #[test]
    fn stale_recycle_deferral_reconciles_on_the_quiescent_cadence() {
        let now = std::time::Instant::now();
        assert!(stale_recycle_reconcile_due(false, None, now));
        assert!(stale_recycle_reconcile_due(true, None, now));
        assert!(!stale_recycle_reconcile_due(
            true,
            Some(now),
            now + IDLE_WATCH_QUIESCENT_MAINTENANCE_INTERVAL / 2,
        ));
        assert!(stale_recycle_reconcile_due(
            true,
            Some(now),
            now + IDLE_WATCH_QUIESCENT_MAINTENANCE_INTERVAL,
        ));
    }

    #[test]
    fn stale_supervisor_recycles_at_any_handler_safe_turn_stage() {
        assert!(stale_recycle_safe_checkpoint(true, 0));
        assert!(!stale_recycle_safe_checkpoint(true, 1));
        assert!(!stale_recycle_safe_checkpoint(false, 0));
    }

    /// `#idlerevisionreactive`. This test previously asserted that a *failed*
    /// probe invalidates the projection, on fail-safe grounds: better to redo the
    /// expensive work than to miss a change.
    ///
    /// The intent was right and the mechanism was wrong. Missing a change is
    /// already covered — [`IDLE_WATCH_SAFETY_REVISION_INTERVAL`] reruns the
    /// compact authoritative identity observation every 60s. So the
    /// invalidate-on-failure rule bought no safety that was not already there,
    /// and it cost a feedback loop: an unanswerable probe means the controller
    /// is struggling, and the response was to issue the expensive controller
    /// RPCs every 500ms instead of every 60s, up to 120x the intended load,
    /// aimed at the process that was already failing to keep up.
    #[test]
    fn an_unanswerable_probe_does_not_invalidate_the_full_projection() {
        let first = IdleWatchDocumentRevision::Disk {
            len: 42,
            modified_nanos: 7,
            controller_observation_suppressed: false,
        };
        let changed = IdleWatchDocumentRevision::Disk {
            len: 43,
            modified_nanos: 8,
            controller_observation_suppressed: false,
        };
        let fingerprint = |revision: &IdleWatchDocumentRevision| format!("{revision:?}");

        let state = IdleRevisionState::new();
        state.observe(RevisionObservation::observed(fingerprint(&first)));
        assert!(state.projection_stale(), "a first observation is a change");

        state.observe(RevisionObservation::observed(fingerprint(&first)));
        assert!(
            !state.projection_stale(),
            "an equal revision is not a change"
        );

        state.observe(RevisionObservation::observed(fingerprint(&changed)));
        assert!(state.projection_stale(), "a different revision is a change");

        state.observe(RevisionObservation::Unresolved);
        assert!(
            !state.projection_stale(),
            "an unanswered probe must not invalidate: the 60s compact revision \
             observation is the fail-safe, and escalating here feeds the wedge instead"
        );

        state.observe(RevisionObservation::Suppressed);
        assert!(
            !state.projection_stale(),
            "a cooldown-suppressed probe must not invalidate the path the cooldown \
             exists to avoid"
        );

        state.observe(RevisionObservation::observed(fingerprint(&first)));
        assert!(
            state.projection_stale(),
            "the baseline survives the unanswered stretch, so a real change after \
             it is still seen"
        );
    }

    #[test]
    fn attached_editor_never_allows_disk_queue_authority() {
        assert!(disk_queue_authority_allowed(false));
        assert!(!disk_queue_authority_allowed(true));
    }

    /// `#sdkclearwedge` replay: sdk.md's operator clear was deferred at 04:30:30
    /// (`clear_epoch=87`) behind a cancelled turn's stale lease; the operator then
    /// typed `/clear` by hand (`session_start_clear` receipt at 04:34:25) and
    /// re-ran. The pending deferral is satisfied and must be retired instead of
    /// wiping the re-run at its next idle gap.
    #[test]
    fn deferred_clear_is_satisfied_only_by_a_newer_fresh_conversation_on_its_pane() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("sdk.md");
        std::fs::write(&doc, "doc").unwrap();
        let deferred_at =
            agent_doc_turn::turn_status::parse_rfc3339_utc_secs("2026-10-11T04:30:30Z").unwrap();
        let projection = agent_doc_state_backbone::QueueContextClearProjection {
            phase: agent_doc_state_backbone::QueueContextClearPhase::Deferred,
            file: doc.display().to_string(),
            target: "%180".to_string(),
            harness: "claude-code".to_string(),
            command: "/clear".to_string(),
            source: Some(CONTEXT_CLEAR_SOURCE_OPERATOR_DEFERRED.to_string()),
            head_sha256: None,
            head_bytes: None,
            clear_epoch: 87,
            marked_secs: deferred_at,
            superseded: None,
        };
        assert!(
            !deferred_clear_satisfied_by_harness(&doc, &projection),
            "no receipt: the deferred clear is still owed"
        );
        // The startup receipt that predates the deferral does not satisfy it.
        agent_doc_turn_status_io::record_harness_turn_end_at(
            dir.path(),
            "%180",
            deferred_at - 3_600,
            "session_start_startup",
        )
        .unwrap();
        assert!(!deferred_clear_satisfied_by_harness(&doc, &projection));
        // A clear on another pane says nothing about this one.
        agent_doc_turn_status_io::record_harness_turn_end_at(
            dir.path(),
            "%181",
            deferred_at + 235,
            "session_start_clear",
        )
        .unwrap();
        assert!(!deferred_clear_satisfied_by_harness(&doc, &projection));
        agent_doc_turn_status_io::record_harness_turn_end_at(
            dir.path(),
            "%180",
            deferred_at + 235,
            "session_start_clear",
        )
        .unwrap();
        assert!(deferred_clear_satisfied_by_harness(&doc, &projection));
    }

    /// `#sdkclearwedge` 2026-10-12 replay (haiven-dev sdk.md, pane %180): Run
    /// Agent Doc at 09:07:10 whose prompt Claude Code dropped before persisting
    /// it (lease 09:07:11, snapshot 09:07:15, no prompt record), so both Clear
    /// presses (09:07:19, 09:07:26) were queued behind that phantom turn
    /// (`clear_epoch=92`, deferred at 09:07:20). A new turn starting on the pane
    /// (Run Agent Doc, `UserPromptSubmit` lease, a `running` dispatch receipt)
    /// is NEVER proof the context was cleared: only a harness `SessionStart`
    /// `clear`/`startup` receipt newer than the deferral is. Here that proof was
    /// real — the operator typed `/clear` by hand at 09:07:32 (new transcript
    /// `16b3dbee…` opens with the `/clear` command, `session_start_clear`
    /// receipt at 09:07:33) — so retiring the deferral at 09:07:46 was correct.
    #[test]
    fn a_new_turn_never_satisfies_a_deferred_clear_only_a_fresh_conversation_does() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("sdk.md");
        std::fs::write(&doc, "doc").unwrap();
        let at = |rfc: &str| agent_doc_turn::turn_status::parse_rfc3339_utc_secs(rfc).unwrap();
        let deferred_at = at("2026-10-12T09:07:20Z");
        let projection = agent_doc_state_backbone::QueueContextClearProjection {
            phase: agent_doc_state_backbone::QueueContextClearPhase::Deferred,
            file: doc.display().to_string(),
            target: "%180".to_string(),
            harness: "claude-code".to_string(),
            command: "/clear".to_string(),
            source: Some(CONTEXT_CLEAR_SOURCE_OPERATOR_DEFERRED.to_string()),
            head_sha256: None,
            head_bytes: None,
            clear_epoch: 92,
            marked_secs: deferred_at,
            superseded: None,
        };
        // Run Agent Doc → the new turn's `UserPromptSubmit` lease. A prompt
        // hook payload proves no turn end.
        agent_doc_turn_status_io::apply_turn_status_hook_at(
            dir.path(),
            "%180",
            true,
            Some(r#"{"hook_event_name":"UserPromptSubmit","session_id":"16b3dbee"}"#),
            at("2026-10-12T09:07:36Z"),
        )
        .unwrap();
        assert!(
            !deferred_clear_satisfied_by_harness(&doc, &projection),
            "a new turn is not a cleared context: the clear stays owed"
        );
        // An ordinary `Stop` at the new turn's end is not a fresh conversation.
        agent_doc_turn_status_io::apply_turn_status_hook_at(
            dir.path(),
            "%180",
            false,
            Some(r#"{"hook_event_name":"Stop","session_id":"16b3dbee"}"#),
            at("2026-10-12T09:07:50Z"),
        )
        .unwrap();
        assert!(
            !deferred_clear_satisfied_by_harness(&doc, &projection),
            "a turn end is not a cleared context either"
        );
        // A `SessionStart` `resume` restores context; it never satisfies.
        agent_doc_turn_status_io::apply_turn_status_hook_at(
            dir.path(),
            "%180",
            false,
            Some(r#"{"hook_event_name":"SessionStart","source":"resume","session_id":"16b3dbee"}"#),
            at("2026-10-12T09:07:51Z"),
        )
        .unwrap();
        assert!(!deferred_clear_satisfied_by_harness(&doc, &projection));
        // The operator's hand-typed `/clear` is the proof.
        agent_doc_turn_status_io::apply_turn_status_hook_at(
            dir.path(),
            "%180",
            false,
            Some(r#"{"hook_event_name":"SessionStart","source":"clear","session_id":"16b3dbee"}"#),
            at("2026-10-12T09:07:52Z"),
        )
        .unwrap();
        assert!(deferred_clear_satisfied_by_harness(&doc, &projection));
    }

    fn context_clear_projection_with_source(
        source: Option<&str>,
    ) -> agent_doc_state_backbone::QueueContextClearProjection {
        agent_doc_state_backbone::QueueContextClearProjection {
            phase: agent_doc_state_backbone::QueueContextClearPhase::InFlight,
            file: "plan.md".to_string(),
            target: "%1".to_string(),
            harness: "codex".to_string(),
            command: "/clear".to_string(),
            source: source.map(str::to_string),
            head_sha256: None,
            head_bytes: None,
            clear_epoch: 1,
            marked_secs: 42,
            superseded: None,
        }
    }

    #[test]
    fn context_clear_projection_source_allows_only_operator_and_queue_actions() {
        assert!(context_clear_projection_source_allows_supervisor_action(
            &context_clear_projection_with_source(Some(CONTEXT_CLEAR_SOURCE_OPERATOR_DEFERRED))
        ));
        assert!(context_clear_projection_source_allows_supervisor_action(
            &context_clear_projection_with_source(Some(CONTEXT_CLEAR_SOURCE_QUEUE_SLASH))
        ));
        assert!(!context_clear_projection_source_allows_supervisor_action(
            &context_clear_projection_with_source(Some(CONTEXT_CLEAR_SOURCE_BACKGROUND_RESET))
        ));
        assert!(!context_clear_projection_source_allows_supervisor_action(
            &context_clear_projection_with_source(None)
        ));
        assert!(!supervisor_background_context_clear_enabled());
    }

    #[test]
    fn paused_queue_head_uses_saved_document_drainability() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(
            &doc,
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:backlog -->\n",
                "<!-- /agent:backlog -->\n\n",
                "<!-- agent:queue preset=\"#spec-test-commit-push\" go -->\n",
                "- 🚧 [#missing]\n",
                "<!-- /agent:queue -->\n",
            ),
        )
        .unwrap();
        assert_eq!(
            idle_watch_paused_queue_head(&doc),
            QueueHeadObservation::Observed {
                head: None,
                transition: IdleQueueTransition::Converged
            },
            "undefined backlog ids in a paused queue must not force a live editor probe"
        );

        std::fs::write(
            &doc,
            concat!(
                "---\nqueue_active: true\n---\n\n",
                "<!-- agent:backlog -->\n",
                "- [ ] [#a] saved backlog work\n",
                "<!-- /agent:backlog -->\n\n",
                "<!-- agent:queue preset=\"#spec-test-commit-push\" go -->\n",
                "- 🚧 [#a]\n",
                "<!-- /agent:queue -->\n",
            ),
        )
        .unwrap();
        assert_eq!(
            idle_watch_paused_queue_head(&doc),
            QueueHeadObservation::Observed {
                head: Some("a".to_string()),
                transition: IdleQueueTransition::Converged
            }
        );
    }

    #[test]
    fn open_agent_doc_cycle_defers_self_recycle_committed_cycle_allows_it() {
        // `#midturn-recycle-resume` regression: a recycle in the preflight→finalize
        // window must NOT fire (it would `execve` mid-cycle, sever the in-flight IPC
        // ack connection, and drive the next finalize into
        // `live_prompt_drift_after_preflight`). This exercises the EXACT `cycle_open`
        // expression the idle-watch computes from live `cycle_state` and feeds into
        // `supervisor_recycle_action`, proving the wiring — not just the pure policy.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        std::fs::write(&file, "# plan\n").unwrap();

        // Open a cycle on disk (preflight taken, finalize not committed). The
        // production `cycle_open` reads this via `cycle_state::load(..).is_open()`.
        let opened =
            agent_doc_cycle_state_io::start_preflight(&file, Some("# plan\n"), Some("# plan\n"))
                .unwrap();
        assert!(opened.is_open(), "fresh preflight cycle must be open");

        let cycle_open_while_open = agent_doc_cycle_state_io::load(&file)
            .ok()
            .flatten()
            .map(|state| state.is_open())
            .unwrap_or(false)
            || test_cycle_open_from_inflight(0);
        assert!(
            cycle_open_while_open,
            "an open agent-doc cycle on disk must compute cycle_open=true"
        );

        // Stale binary + auto-recycle + a head pending at a harness turn boundary —
        // the exact #supautoinstall self-recycle inputs — must DEFER while the cycle
        // is open.
        assert_eq!(
            supervisor_recycle_action(
                /* stale */ true,
                /* auto_recycle */ true,
                /* checkpoint */ SupervisorRecycleCheckpoint::TurnBoundary,
                /* head_pending */ true,
                /* explicit_admin */ false,
                /* write_wedged */ false,
                /* editor_delivery_stale */ false,
                /* reexec_failed */ false,
                cycle_open_while_open,
            ),
            SupervisorRecycleAction::DeferCycleOpen,
            "an open cycle must defer the execve recycle so it cannot sever the live finalize"
        );

        // GH #181: once that same cycle durably captures its complete response,
        // the capture itself is the replay checkpoint. There is no editor
        // registration in this test and the wedge producer is false, so this
        // proves the idle-watch producer does not require either incidental
        // signal before a stale generation can refresh.
        let captured = agent_doc_cycle_state_io::mark_response_captured(
            &file,
            "response_captured",
            Some("# plan\n"),
            Some("# plan\n"),
            "response-sha",
            Some(&opened.cycle_id),
        )
        .unwrap();
        assert!(captured.has_durable_response_capture());
        let captured_cycle_refresh = captured_cycle_generation_refresh_due(
            /* generation_stale */ true,
            /* auto_recycle */ true,
            /* explicit_admin */ false,
            /* supervisor_ipc_drained */ true,
            captured.has_durable_response_capture(),
        );
        assert!(captured_cycle_refresh);
        assert_eq!(
            supervisor_recycle_action(
                /* stale */ true,
                /* auto_recycle */ true,
                /* checkpoint */ SupervisorRecycleCheckpoint::SafeIntraTurn,
                /* head_pending */ false,
                /* explicit_admin */ false,
                /* write_wedged */ false,
                /* capture_backed_refresh */ captured_cycle_refresh,
                /* reexec_failed */ false,
                /* cycle_open */ captured.is_open(),
            ),
            SupervisorRecycleAction::RecycleImmediate,
            "a stale generation must cross an open durable capture without an editor or fresh wedge"
        );

        // A stale editor delivery worker is different: the open cycle is waiting
        // for that worker to ACK, so deferring recycle on the cycle would be a
        // circular wait. At a handler-safe checkpoint the exact idle-watch wiring
        // must recycle immediately while the capture-backed cycle remains durable.
        assert_eq!(
            supervisor_recycle_action(
                /* stale */ false,
                /* auto_recycle */ false,
                /* checkpoint */ SupervisorRecycleCheckpoint::SafeIntraTurn,
                /* head_pending */ false,
                /* explicit_admin */ true,
                /* write_wedged */ false,
                /* editor_delivery_stale */ true,
                /* reexec_failed */ false,
                cycle_open_while_open,
            ),
            SupervisorRecycleAction::RecycleImmediate,
            "stale editor delivery must break the open-cycle circular wait at a safe checkpoint"
        );

        // Commit the cycle: now it is no longer open and (in this single-threaded
        // test) no IPC handler is in flight, so cycle_open is false. An explicit
        // fresh-binary recycle must now fire at the safe intra-turn checkpoint even
        // while the enclosing harness turn marker remains active.
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &file,
            "committed",
            Some("# plan\n"),
            Some("# plan\n"),
        )
        .unwrap();
        let cycle_open_after_commit = agent_doc_cycle_state_io::load(&file)
            .ok()
            .flatten()
            .map(|state| state.is_open())
            .unwrap_or(false)
            || test_cycle_open_from_inflight(0);
        assert!(
            !cycle_open_after_commit,
            "a committed cycle with no in-flight IPC must compute cycle_open=false"
        );
        assert_eq!(
            supervisor_recycle_action(
                false,
                false,
                SupervisorRecycleCheckpoint::SafeIntraTurn,
                false,
                true,
                false,
                false,
                false,
                cycle_open_after_commit,
            ),
            SupervisorRecycleAction::RecycleImmediate,
            "once the cycle commits and IPC drains, the explicit recycle does not wait on the harness turn marker"
        );
    }

    fn test_cycle_open_from_inflight(inflight: u64) -> bool {
        inflight > 0
    }

    #[test]
    fn cycle_open_expression_treats_inflight_ipc_as_open() {
        assert!(test_cycle_open_from_inflight(1));
        assert!(!test_cycle_open_from_inflight(0));
    }

    #[test]
    fn pending_payload_enter_resubmit_is_scoped_and_one_shot() {
        assert!(idle_queue_pending_payload_needs_enter_resubmit(
            "codex",
            Some(true),
            false
        ));
        assert!(idle_queue_pending_payload_needs_enter_resubmit(
            "claude",
            Some(true),
            false
        ));
        assert!(idle_queue_pending_payload_needs_enter_resubmit(
            "opencode",
            Some(true),
            false
        ));
        assert!(!idle_queue_pending_payload_needs_enter_resubmit(
            "codex",
            Some(false),
            false
        ));
        assert!(!idle_queue_pending_payload_needs_enter_resubmit(
            "codex", None, false
        ));
        assert!(!idle_queue_pending_payload_needs_enter_resubmit(
            "codex",
            Some(true),
            true
        ));
    }

    /// A rendered, idle frame -- the baseline every case below varies from.
    fn rendered_idle_facts() -> IdleQueuePendingPayloadFacts<'static> {
        IdleQueuePendingPayloadFacts {
            harness_binary: "codex",
            payload_already_pending: Some(false),
            dispatch_ready: Some(true),
            already_resubmitted: false,
            frame_rendered: Some(true),
            pane_busy: Some(false),
            unproven_injections: 0,
            injection_budget: IDLE_QUEUE_UNPROVEN_INJECTION_BUDGET,
        }
    }

    #[test]
    fn pending_payload_action_fails_closed_without_same_capture_readiness() {
        assert_eq!(
            idle_queue_pending_payload_action(IdleQueuePendingPayloadFacts {
                payload_already_pending: None,
                dispatch_ready: None,
                frame_rendered: None,
                pane_busy: None,
                ..rendered_idle_facts()
            }),
            IdleQueuePendingPayloadAction::DeferUnobservable
        );
        assert_eq!(
            idle_queue_pending_payload_action(IdleQueuePendingPayloadFacts {
                dispatch_ready: Some(false),
                ..rendered_idle_facts()
            }),
            IdleQueuePendingPayloadAction::DeferComposerOwned
        );
        assert_eq!(
            idle_queue_pending_payload_action(rendered_idle_facts()),
            IdleQueuePendingPayloadAction::DispatchFresh
        );
    }

    #[test]
    fn pending_payload_action_resubmits_once_then_keeps_proven_draft_owned() {
        assert_eq!(
            idle_queue_pending_payload_action(IdleQueuePendingPayloadFacts {
                payload_already_pending: Some(true),
                dispatch_ready: Some(false),
                ..rendered_idle_facts()
            }),
            IdleQueuePendingPayloadAction::ResubmitEnter
        );
        assert_eq!(
            idle_queue_pending_payload_action(IdleQueuePendingPayloadFacts {
                payload_already_pending: Some(true),
                dispatch_ready: Some(false),
                already_resubmitted: true,
                ..rendered_idle_facts()
            }),
            IdleQueuePendingPayloadAction::SkipProvenPending
        );
    }

    /// `#unrenderedframestorm`: the live storm shape. A 22-byte prompt-glyph-only
    /// capture reported `payload_already_pending=false dispatch_ready=true` for a
    /// pane that was 19 minutes into a turn, and the drain injected 11 times.
    ///
    /// The unrendered-frame rejection MUST come before those two values are
    /// consulted, because both are computed from that same meaningless capture --
    /// so this asserts the deferral even while they still say "empty and ready".
    #[test]
    fn pending_payload_action_never_trusts_an_unrendered_frame() {
        assert_eq!(
            idle_queue_pending_payload_action(IdleQueuePendingPayloadFacts {
                frame_rendered: Some(false),
                ..rendered_idle_facts()
            }),
            IdleQueuePendingPayloadAction::DeferUnrenderedFrame
        );
        // Even a frame that claims a pending draft answers nothing, so it must
        // not reach the Enter-resubmit path either.
        assert_eq!(
            idle_queue_pending_payload_action(IdleQueuePendingPayloadFacts {
                frame_rendered: Some(false),
                payload_already_pending: Some(true),
                ..rendered_idle_facts()
            }),
            IdleQueuePendingPayloadAction::DeferUnrenderedFrame
        );
    }

    /// `#unrenderedframestorm`: the drain had no busy input at all, so it could
    /// not defer a mid-turn pane even from a fully rendered frame.
    #[test]
    fn pending_payload_action_never_dispatches_into_an_active_turn() {
        assert_eq!(
            idle_queue_pending_payload_action(IdleQueuePendingPayloadFacts {
                pane_busy: Some(true),
                ..rendered_idle_facts()
            }),
            IdleQueuePendingPayloadAction::DeferPaneBusy
        );
    }

    /// `#unrenderedframestorm`: the backstop. Even if some other frame shape
    /// slips past the two guards above, one payload cannot be written into the
    /// pane without bound -- 11 identical triggers reached a live composer.
    #[test]
    fn pending_payload_action_stops_reinjecting_the_same_payload() {
        for spent in 0..IDLE_QUEUE_UNPROVEN_INJECTION_BUDGET {
            assert_eq!(
                idle_queue_pending_payload_action(IdleQueuePendingPayloadFacts {
                    unproven_injections: spent,
                    ..rendered_idle_facts()
                }),
                IdleQueuePendingPayloadAction::DispatchFresh,
                "an injection within budget still dispatches"
            );
        }
        assert_eq!(
            idle_queue_pending_payload_action(IdleQueuePendingPayloadFacts {
                unproven_injections: IDLE_QUEUE_UNPROVEN_INJECTION_BUDGET,
                ..rendered_idle_facts()
            }),
            IdleQueuePendingPayloadAction::DeferInjectionBudgetSpent
        );
    }

    #[test]
    fn every_deferral_ends_the_tick_without_touching_the_pane() {
        for action in [
            IdleQueuePendingPayloadAction::DeferUnobservable,
            IdleQueuePendingPayloadAction::DeferComposerOwned,
            IdleQueuePendingPayloadAction::DeferUnrenderedFrame,
            IdleQueuePendingPayloadAction::DeferPaneBusy,
            IdleQueuePendingPayloadAction::DeferInjectionBudgetSpent,
        ] {
            assert!(action.defers(), "{} must defer", action.as_str());
        }
        for action in [
            IdleQueuePendingPayloadAction::ResubmitEnter,
            IdleQueuePendingPayloadAction::SkipProvenPending,
            IdleQueuePendingPayloadAction::DispatchFresh,
        ] {
            assert!(!action.defers(), "{} must not defer", action.as_str());
        }
    }

    #[test]
    fn context_reset_in_flight_dedupes_active_head_edits() {
        let edited_head = Some("operator is still typing the active queue head");
        let previous_head = Some("operator is still typing");

        assert_eq!(
            context_reset_dedupe_head(edited_head, previous_head, true),
            edited_head
        );
        assert_eq!(
            idle_queue_context_reset_decision(
                true,
                false,
                false,
                edited_head,
                context_reset_dedupe_head(edited_head, previous_head, true),
                true,
            ),
            IdleQueueContextResetDecision::SkipAlreadyResetHead
        );
        assert_eq!(
            idle_queue_context_reset_decision(
                true,
                false,
                false,
                edited_head,
                context_reset_dedupe_head(edited_head, previous_head, false),
                true,
            ),
            IdleQueueContextResetDecision::Reset
        );
    }

    #[test]
    fn codex_opted_in_context_reset_is_suppressed_for_ordinary_head() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("task.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        std::fs::write(
            dir.path().join(".agent-doc/config.toml"),
            "agent_doc_queue_context_reset = true\n",
        )
        .unwrap();
        std::fs::write(&doc, "doc\n").unwrap();
        agent_doc_session_accretion_io::record_recent_exchange_compaction(&doc).unwrap();
        // Hermetic: never scan the operator's real `~/.codex/sessions`.
        let _codex_home = agent_doc_codex_hook_io::override_codex_home_for_current_thread(
            &dir.path().join("codex-home"),
        );

        let head = "ordinary queue head";
        let reason = agent_doc_codex_hook_io::codex_queue_context_reset_reason(&doc, None)
            .unwrap()
            .expect("opted-in compaction should require fresh Codex context");
        assert!(
            reason.contains("exchange was compacted"),
            "unexpected reset reason: {reason}"
        );
        assert_eq!(
            idle_queue_context_reset_decision(
                true,
                false,
                false,
                Some(head),
                None,
                supervisor_background_context_clear_enabled() && !reason.is_empty(),
            ),
            IdleQueueContextResetDecision::SkipNoResetNeeded
        );

        let ops_log =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            !ops_log.contains("idle_queue_watch_context_reset"),
            "ordinary opted-in reset reason must not send automatic /clear:\n{ops_log}"
        );
    }

    #[test]
    fn clean_session_head_drains_without_background_clear() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("task.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        std::fs::write(&doc, "doc\n").unwrap();

        let head = "do [#cleandrainsup-agent]";
        let harness = agent_doc_harness::HarnessConfig::codex();
        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "codex",
            None,
            None,
            Some("%25".to_string()),
        );

        assert!(clean_session_head_forces_context_reset(true, false,));
        assert_eq!(
            idle_queue_context_reset_decision(
                true,
                false,
                false,
                Some(head),
                None,
                supervisor_background_context_clear_enabled(),
            ),
            IdleQueueContextResetDecision::SkipNoResetNeeded
        );

        assert_eq!(
            idle_queue_drain_decision(false, true, false, false, false, Some(head), None,),
            IdleQueueDrainDecision::Dispatch
        );
        log_idle_queue_drain_submit(
            &doc,
            &shared,
            &harness,
            "trigger",
            head,
            &format!("agent-doc {}", doc.display()),
        );

        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !ops_log.contains("idle_queue_watch_context_reset"),
            "clean-session/focused-cycle tags must not send automatic /clear: {ops_log}"
        );
        assert!(ops_log.contains("idle_queue_watch_drain"));
        assert!(ops_log.contains("proof=go_drain_dispatch"));
        assert!(ops_log.contains("head_sha256="));
    }

    #[test]
    fn focused_cycle_head_drains_without_background_clear() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("task.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        std::fs::write(
            &doc,
            "## Queue\n\n<!-- agent:queue go -->\n- do [#focus]\n<!-- /agent:queue -->\n\n## Pending\n\n<!-- agent:backlog -->\n- [ ] [#focus] [focused-cycle] dedicated proof\n<!-- /agent:backlog -->\n",
        )
        .unwrap();

        let head = "do [#focus]";
        let reason =
            forced_context_reset_reason_for_head(&doc, head).expect("focused-cycle reason");
        assert_eq!(reason, FOCUSED_CYCLE_CONTEXT_RESET_REASON);

        let harness = agent_doc_harness::HarnessConfig::codex();
        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "codex",
            None,
            None,
            Some("%25".to_string()),
        );
        log_idle_queue_drain_submit(
            &doc,
            &shared,
            &harness,
            "trigger",
            head,
            &format!("agent-doc {}", doc.display()),
        );

        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            !ops_log.contains("idle_queue_watch_context_reset"),
            "focused-cycle must not send automatic /clear: {ops_log}"
        );
        assert!(ops_log.contains("idle_queue_watch_drain"));
        assert!(ops_log.contains("proof=go_drain_dispatch"));
        assert!(ops_log.contains("head_sha256="));
    }

    // ----- `#fbwire` / `#fullboundary` Phase 2: convergence-gated boundary -----

    use agent_doc_document_realtime::convergence_gate::{
        ConvergenceFacts, ConvergenceGateDecision, convergence_gate_decision,
    };

    fn quiescent_facts() -> ConvergenceFacts {
        ConvergenceFacts {
            committed: true,
            editor_converged: true,
            inflight: 0,
            actor_idle: true,
            elapsed_ms: 0,
            timeout_ms: CONVERGENCE_GATE_TIMEOUT_MS,
        }
    }

    #[test]
    fn queue_boundary_defaults_converged_without_a_retained_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(&doc, "hello\n").unwrap();
        assert!(retained_editor_delivery_converged(&doc));
    }

    #[test]
    fn operator_queue_state_ahead_of_head_does_not_block_the_next_cycle() {
        // The next queue edit is intentionally ahead of HEAD. With no retained
        // delivery intent, that is new operator state rather than a closeout
        // failure and must not wedge the drain.
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        for args in [
            vec!["init"],
            vec!["config", "user.email", "t@t.com"],
            vec!["config", "user.name", "T"],
        ] {
            std::process::Command::new("git")
                .current_dir(repo)
                .args(&args)
                .output()
                .unwrap();
        }
        let doc = repo.join("task.md");
        std::fs::write(&doc, "committed body\n").unwrap();
        std::process::Command::new("git")
            .current_dir(repo)
            .args(["add", "--", "task.md"])
            .output()
            .unwrap();
        std::process::Command::new("git")
            .current_dir(repo)
            .args(["commit", "-m", "c", "--no-verify"])
            .output()
            .unwrap();
        std::fs::write(
            &doc,
            "committed body\n## Queue\n\nHow about self-hosting Temporal?\n",
        )
        .unwrap();
        assert!(retained_editor_delivery_converged(&doc));
    }

    #[test]
    fn genuinely_unsettled_retained_delivery_still_blocks_the_queue_boundary() {
        use agent_doc_state_backbone::retained_write::{SettlementVerdict, UnsettledCause};

        assert!(!retained_settlement_allows_queue_boundary(
            &SettlementVerdict::Unsettled {
                intent_id: "intent-1".to_string(),
                cause: UnsettledCause::AuthorityDiskDiverged,
            },
        ));
        assert!(retained_settlement_allows_queue_boundary(
            &SettlementVerdict::NoRetainedIntent,
        ));
    }

    #[test]
    fn convergence_gate_slow_ack_drain_never_dispatches_while_inflight_positive() {
        // SimWorld acceptance: a slow editor ACK keeps `inflight` positive for
        // several ticks; item N+1 must keep deferring (never dispatch, so inflight
        // never piles past ~1) until the ACK drains it to 0, then dispatch.
        let mut decisions = Vec::new();
        for inflight in [3_u64, 2, 1] {
            let facts = ConvergenceFacts {
                inflight,
                elapsed_ms: 1_000,
                ..quiescent_facts()
            };
            decisions.push(convergence_gate_decision(&facts));
        }
        // Drained — quiescent.
        decisions.push(convergence_gate_decision(&quiescent_facts()));

        for d in &decisions[..3] {
            match d {
                ConvergenceGateDecision::Defer { unmet } => {
                    assert!(unmet.contains(
                        &agent_doc_document_realtime::convergence_gate::proof::INFLIGHT_DRAINED
                    ));
                }
                other => panic!("inflight>0 must Defer, not dispatch: {other:?}"),
            }
        }
        assert!(matches!(decisions[3], ConvergenceGateDecision::Dispatch));
    }

    #[test]
    fn convergence_gate_wedged_editor_blocks_after_timeout() {
        // SimWorld acceptance: a wedged editor never ACKs (editor_converged=false,
        // inflight pinned). Within the timeout the gate Defers; once elapsed crosses
        // the bound it blocks dispatch naming the unmet proofs.
        let within = ConvergenceFacts {
            editor_converged: false,
            inflight: 5,
            elapsed_ms: CONVERGENCE_GATE_TIMEOUT_MS - 1,
            ..quiescent_facts()
        };
        assert!(matches!(
            convergence_gate_decision(&within),
            ConvergenceGateDecision::Defer { .. }
        ));
        let wedged = ConvergenceFacts {
            elapsed_ms: CONVERGENCE_GATE_TIMEOUT_MS,
            ..within
        };
        match convergence_gate_decision(&wedged) {
            ConvergenceGateDecision::Blocked { unmet } => {
                assert!(unmet.contains(
                    &agent_doc_document_realtime::convergence_gate::proof::EDITOR_CONVERGED
                ));
                assert!(unmet.contains(
                    &agent_doc_document_realtime::convergence_gate::proof::INFLIGHT_DRAINED
                ));
            }
            other => panic!("wedged editor past timeout must block dispatch: {other:?}"),
        }
    }

    #[test]
    fn record_convergence_gate_blocked_emits_loud_error_and_loadable_playback() {
        // The blocked boundary must be loud + fully diagnosable: an ERROR-level ops.log line
        // referencing a persisted, loadable playback artifact under
        // `.agent-doc/playback/<hash>/<cycle>.json`.
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("task.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        std::fs::write(&doc, "body\n").unwrap();
        let facts = ConvergenceFacts {
            committed: true,
            editor_converged: false,
            inflight: 5,
            actor_idle: true,
            elapsed_ms: CONVERGENCE_GATE_TIMEOUT_MS,
            timeout_ms: CONVERGENCE_GATE_TIMEOUT_MS,
        };
        let unmet = vec![
            agent_doc_document_realtime::convergence_gate::proof::EDITOR_CONVERGED,
            agent_doc_document_realtime::convergence_gate::proof::INFLIGHT_DRAINED,
        ];
        record_convergence_gate_blocked(&doc, &facts, &unmet);

        let ops_log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops_log.contains("convergence_gate_blocked severity=error"),
            "must emit the loud ERROR line: {ops_log}"
        );
        assert!(
            ops_log.contains("action=fail_closed"),
            "blocked boundary must not be reported as a disk fallback: {ops_log}"
        );
        assert!(ops_log.contains("playback="), "must reference the artifact");

        // The referenced artifact must exist and deserialize back into a playback.
        let playback_path = ops_log
            .lines()
            .find_map(|l| l.split("playback=").nth(1))
            .map(|s| s.split_whitespace().next().unwrap_or("").to_string())
            .filter(|s| s != "unwritten")
            .expect("ERROR line must name a written playback path");
        let raw = std::fs::read_to_string(&playback_path).unwrap();
        let loaded: agent_doc_workflow_io::convergence_playback::ConvergencePlayback =
            serde_json::from_str(&raw).expect("playback artifact must be loadable");
        assert_eq!(loaded.inflight, 5);
        assert!(loaded.unmet_proofs.iter().any(|p| p == "editor_converged"));
    }

    /// `#bgclearpolicy`: the auto-clear boundary is read from durable cycle
    /// state and the document. Mid-turn never clears; once the item's cycle
    /// commits and the head advances, every document gate passes and only the
    /// composer is left to prove (no pane here, so the clear is withheld as
    /// unobservable rather than typed blind); `disable-auto-clear` and an
    /// already-taken boundary never clear.
    #[test]
    fn queue_auto_clear_boundary_reads_cycle_state_and_queue_marker() {
        use agent_doc_queue::queue_auto_clear::QueueAutoClearDecision;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("task.md");
        let both = "<!-- agent:queue go -->\n- do [#a]\n- do [#b]\n<!-- /agent:queue -->\n";
        let advanced = "<!-- agent:queue go -->\n- do [#b]\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, both).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            both,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "claude",
            None,
            None,
            None,
        );
        let harness = agent_doc_harness::HarnessConfig::claude();

        // Item A's turn is running when the watch takes its baseline.
        agent_doc_cycle_state_io::start_preflight(&doc, Some(both), Some(both)).unwrap();
        let baseline = queue_auto_clear_baseline_now(&doc, Some("do [#a]"));
        assert_eq!(baseline.committed_cycle_id, None);
        assert_eq!(
            queue_auto_clear_boundary(&doc, &shared, &harness, &baseline, "do [#a]", false),
            QueueAutoClearDecision::SkipCycleOpen,
            "never clear mid-turn"
        );

        // A commits and the queue advances to B.
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(both),
            Some(advanced),
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(advanced),
            Some(advanced),
        )
        .unwrap();
        std::fs::write(&doc, advanced).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            advanced,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        assert_eq!(
            queue_auto_clear_boundary(&doc, &shared, &harness, &baseline, "do [#b]", false),
            QueueAutoClearDecision::SkipComposerUnobservable,
            "a completed item passes every document gate; only the composer remains"
        );

        // The boundary is taken once: re-baselining (as a delivered clear does)
        // makes the same boundary a no-op.
        let after_clear = queue_auto_clear_baseline_now(&doc, Some("do [#b]"));
        assert!(after_clear.committed_cycle_id.is_some());
        assert_eq!(
            queue_auto_clear_boundary(&doc, &shared, &harness, &after_clear, "do [#b]", false),
            QueueAutoClearDecision::SkipNoCompletedItem
        );

        // Unanswered operator steering in the exchange keeps the context.
        let exchange = "<!-- agent:exchange -->\n### Re: a\n\ndone\n<!-- /agent:exchange -->\n";
        let committed_with_exchange = format!("{exchange}{advanced}");
        std::fs::write(&doc, &committed_with_exchange).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &committed_with_exchange,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let steered = committed_with_exchange.replace(
            "done\n<!-- /agent:exchange -->",
            "done\n\nwait, keep the cache warm for the next item\n<!-- /agent:exchange -->",
        );
        std::fs::write(&doc, &steered).unwrap();
        assert_eq!(
            queue_auto_clear_boundary(&doc, &shared, &harness, &baseline, "do [#b]", false),
            QueueAutoClearDecision::SkipSteeringPending,
            "never clear over unanswered operator steering"
        );

        // `disable-auto-clear` suppresses it.
        let disabled = advanced.replace("agent:queue go", "agent:queue go disable-auto-clear");
        std::fs::write(&doc, &disabled).unwrap();
        assert_eq!(
            queue_auto_clear_boundary(&doc, &shared, &harness, &baseline, "do [#b]", false),
            QueueAutoClearDecision::SkipDisabled
        );
    }

    #[test]
    fn committed_deferred_queue_cycle_reads_the_exact_captured_response() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("sdk-demo.md");
        let head = "When I load Boss Room, claim an item, stop Boss Room, start Boss Room, the item is not claimed.";
        let content = format!("<!-- agent:queue go -->\n- 📥 {head}\n<!-- /agent:queue -->\n");
        std::fs::write(&doc, &content).unwrap();
        let started =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&content), Some(&content))
                .unwrap();
        agent_doc_cycle_state_io::mark_response_captured(
            &doc,
            "response_captured",
            Some(&content),
            Some(&content),
            "response-sha",
            Some(&started.cycle_id),
        )
        .unwrap();
        agent_doc_cycle_state_io::append_response_captured_body(
            &doc,
            agent_doc_cycle_state_io::CapturedResponseFactInput {
                cycle_id: &started.cycle_id,
                capture_id: &started.cycle_id,
                response_sha256: "response-sha",
                response_body: &format!(
                    "> **Queue prompt:** {head}\n\n**Deferred:** restart the API before retrying.\n"
                ),
                intent_body: None,
                mutation_plan_json: None,
                file_hash: None,
                snapshot_hash: None,
                baseline_content: Some(&content),
            },
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(&content),
            Some(&content),
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(&content),
            Some(&content),
        )
        .unwrap();

        assert_eq!(
            committed_deferred_queue_cycle(&doc, head).as_deref(),
            Some(started.cycle_id.as_str())
        );
        assert_eq!(
            committed_deferred_queue_cycle(&doc, "a different pending head"),
            None
        );
    }

    /// `#autoclearbaseline` (CI 39463326025): the generation baseline is
    /// recorded before the child exists; an item dispatched externally then
    /// commits before the watch's first resolved observation. That observation
    /// must not swallow the completion the way a baseline re-observed at that
    /// tick did.
    #[test]
    fn queue_auto_clear_generation_baseline_keeps_a_completion_before_the_first_observation() {
        use agent_doc_queue::queue_auto_clear::QueueAutoClearDecision;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("task.md");
        let both = "<!-- agent:queue go -->\n- do [#a]\n- do [#b]\n<!-- /agent:queue -->\n";
        let advanced = "<!-- agent:queue go -->\n- do [#b]\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, both).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            both,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "claude",
            None,
            None,
            None,
        );
        let harness = agent_doc_harness::HarnessConfig::claude();

        // Heads as the watch observes them.
        let head_a = supervisor_drainable_head(&doc, both).unwrap();
        let head_b = supervisor_drainable_head(&doc, advanced).unwrap();
        assert_ne!(head_a, head_b);

        let generation = queue_auto_clear_generation_baseline(&doc);
        assert_eq!(generation.committed_cycle_id, None);
        assert_eq!(generation.head.as_deref(), Some(head_a.as_str()));

        // Item A runs and commits before the watch has observed the queue.
        agent_doc_cycle_state_io::start_preflight(&doc, Some(both), Some(both)).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(both),
            Some(advanced),
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(advanced),
            Some(advanced),
        )
        .unwrap();
        std::fs::write(&doc, advanced).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            advanced,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // The pre-fix first-tick baseline counted A as already seen.
        let first_tick = queue_auto_clear_baseline_now(&doc, Some(&head_b));
        assert_eq!(
            queue_auto_clear_boundary(&doc, &shared, &harness, &first_tick, &head_b, false),
            QueueAutoClearDecision::SkipNoCompletedItem
        );

        let refined =
            refine_queue_auto_clear_generation_baseline(&doc, generation.clone(), Some(&head_b));
        assert_eq!(refined, generation);
        assert_eq!(
            queue_auto_clear_boundary(&doc, &shared, &harness, &refined, &head_b, false),
            QueueAutoClearDecision::SkipComposerUnobservable,
            "A's completion is due a clear; only the composer gate remains"
        );
    }

    /// `#autoclearbaseline`: the supervisor re-`execve`s itself and adopts the
    /// live harness child (`via=execve_preserve_child`) after item A committed
    /// but before its watch reached A's boundary. The adopted child is the
    /// same context, so the replacement image continues the outgoing
    /// baseline; re-recording one at reentry swallowed A's clear.
    #[test]
    fn queue_auto_clear_generation_start_carries_the_baseline_across_a_preserved_child_reexec() {
        use agent_doc_queue::queue_auto_clear::{
            QueueAutoClearDecision, QueueAutoClearGenerationBaseline,
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("task.md");
        let both = "<!-- agent:queue go -->\n- do [#a]\n- do [#b]\n<!-- /agent:queue -->\n";
        let advanced = "<!-- agent:queue go -->\n- do [#b]\n<!-- /agent:queue -->\n";
        std::fs::write(&doc, both).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            both,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "claude",
            None,
            None,
            None,
        );
        let harness = agent_doc_harness::HarnessConfig::claude();
        let head_a = supervisor_drainable_head(&doc, both).unwrap();
        let head_b = supervisor_drainable_head(&doc, advanced).unwrap();

        // The outgoing image: its generation baseline, refined by the watch's
        // first observation while item A was the head.
        let (outgoing, source) = queue_auto_clear_generation_start(&doc, None, false);
        assert_eq!(source, QueueAutoClearGenerationBaselineSource::Recorded);
        let outgoing = QueueAutoClearGenerationBaseline {
            baseline: refine_queue_auto_clear_generation_baseline(
                &doc,
                outgoing.baseline,
                Some(&head_a),
            ),
            refined: true,
        };

        // Item A commits; the supervisor re-execs before its watch acts on it.
        agent_doc_cycle_state_io::start_preflight(&doc, Some(both), Some(both)).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(both),
            Some(advanced),
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(advanced),
            Some(advanced),
        )
        .unwrap();
        std::fs::write(&doc, advanced).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            advanced,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let handoff = queue_auto_clear_reexec_handoff(&doc, Some(&outgoing.baseline), true)
            .expect("a small baseline is carried");
        let carried = QueueAutoClearGenerationBaseline::decode_reexec_handoff(&handoff);

        // The replacement adopts the preserved child: the baseline continues,
        // already refined, and A's completion is still due its clear.
        let (continued, source) = queue_auto_clear_generation_start(&doc, carried.clone(), true);
        assert_eq!(
            source,
            QueueAutoClearGenerationBaselineSource::CarriedAcrossReexec
        );
        assert_eq!(continued, outgoing);
        assert_eq!(
            queue_auto_clear_boundary(&doc, &shared, &harness, &continued.baseline, &head_b, false),
            QueueAutoClearDecision::SkipComposerUnobservable,
            "A's completion is due a clear; only the composer gate remains"
        );

        // A baseline re-recorded at reentry (the pre-fix behavior) — and
        // refined at the replacement watch's first observation — swallows it.
        let (rerecorded, _) = queue_auto_clear_generation_start(&doc, None, true);
        let rerecorded =
            refine_queue_auto_clear_generation_baseline(&doc, rerecorded.baseline, Some(&head_b));
        assert_eq!(
            queue_auto_clear_boundary(&doc, &shared, &harness, &rerecorded, &head_b, false),
            QueueAutoClearDecision::SkipNoCompletedItem
        );

        // The preserved child died across the exec: the new child is a fresh
        // context and gets a freshly recorded baseline, never the carried one.
        let (fresh, source) = queue_auto_clear_generation_start(&doc, carried, false);
        assert_eq!(
            source,
            QueueAutoClearGenerationBaselineSource::CarriedDiscardedForFreshChild
        );
        assert!(!fresh.refined);
        assert_eq!(fresh.baseline, queue_auto_clear_generation_baseline(&doc));
    }

    /// `#autoclearbaseline`: a head too large for one environment string is
    /// not carried (an `E2BIG` exec would disable the hot-reload); the
    /// replacement records a fresh baseline instead.
    #[test]
    fn queue_auto_clear_reexec_handoff_refuses_an_oversized_baseline() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(&doc, "").unwrap();
        assert_eq!(queue_auto_clear_reexec_handoff(&doc, None, false), None);
        let huge = agent_doc_queue::queue_auto_clear::QueueAutoClearBaseline {
            committed_cycle_id: None,
            head: Some("x".repeat(
                agent_doc_queue::queue_auto_clear::QUEUE_AUTO_CLEAR_REEXEC_HANDOFF_MAX_BYTES,
            )),
        };
        assert_eq!(
            queue_auto_clear_reexec_handoff(&doc, Some(&huge), true),
            None
        );
        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            ops.contains("queue_auto_clear_baseline_not_carried")
                && ops.contains("reason=handoff_oversize"),
            "{ops}"
        );
    }

    #[test]
    fn convergence_facts_use_committed_ledger_projection() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("task.md");
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        std::fs::write(&doc, "body\n").unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            "body\n",
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_cycle_state_io::start_preflight(&doc, Some("body\n"), Some("body\n")).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some("body\n"),
            Some("body\n"),
        )
        .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some("body\n"),
            Some("body\n"),
        )
        .unwrap();
        assert_eq!(
            agent_doc_cycle_state_io::load(&doc).unwrap().unwrap().phase,
            agent_doc_turn::CyclePhase::Committed
        );

        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "codex",
            None,
            None,
            Some("%25".to_string()),
        );
        let facts = gather_convergence_facts(&doc, &shared, None, CONVERGENCE_GATE_TIMEOUT_MS);
        assert!(
            facts.committed,
            "stale open JSON must not make the convergence gate wait after lazily commit"
        );
    }

    #[test]
    fn convergence_facts_treat_abandoned_recovery_as_a_terminal_queue_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("task.md");
        std::fs::write(&doc, "body\n").unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some("body\n"), Some("body\n")).unwrap();
        agent_doc_cycle_state_io::mark_abandoned(
            &doc,
            "force_recovery_replaced",
            Some("body\n"),
            Some("body\n"),
        )
        .unwrap();

        let shared = SupervisorShared::with_actor_runtime(
            "test",
            "test-instance".to_string(),
            None,
            "codex",
            None,
            None,
            Some("%25".to_string()),
        );
        let facts = gather_convergence_facts(&doc, &shared, None, CONVERGENCE_GATE_TIMEOUT_MS);
        assert!(
            facts.committed,
            "an abandoned recovery is terminal and must not wedge a later queue head"
        );
    }

    #[test]
    fn accepted_only_queue_delivery_does_not_prove_dispatch_start() {
        assert!(!queue_dispatch_cycle_advanced(None, None));
        assert!(!queue_dispatch_cycle_advanced(
            Some("cycle-a"),
            Some("cycle-a")
        ));
        assert!(!queue_dispatch_cycle_advanced(Some("cycle-a"), None));
        assert!(queue_dispatch_cycle_advanced(None, Some("cycle-a")));
        assert!(queue_dispatch_cycle_advanced(
            Some("cycle-a"),
            Some("cycle-b")
        ));
    }
}
