//! Subagent work pool (`#subagentworkpool`).
//!
//! A `subagents` / `fan-out` queue's workers are a pool, not a one-shot
//! batch. The pool has a size (the queue's `=N` cap, or a default derived
//! from the machine), and every event that frees a slot is a refill trigger:
//! a worker report (`queue report-complete`), a release or requeue, a lost
//! attempt, and a frozen worker. At each trigger the binary hands the
//! coordinator the next head's exact claim / brief / start commands, so the
//! refill happens in the same turn instead of waiting for another operator
//! prompt (live miss, 2026-11-05: 8 of 25 heads dispatched, the other 17 went
//! out only when the operator re-ran `/agent-doc`).
//!
//! Slot accounting, for one pool:
//!
//! * a `Claimed` attempt with no worker (dispatching) occupies a slot: the
//!   head is reserved, and the coordinator owes its spawn + `queue start`
//!   before anything else (the Grok sdk-dev miss, 2026-11-05: four claimed
//!   heads sat unspawned behind serial integration of sixteen reported rows,
//!   so the pool ran one worker);
//! * a `Running` attempt occupies a slot until it reports, is explicitly
//!   released, or the harness records that it stopped. Claim TTL is only an
//!   unbound dispatch-reservation lease; a bound worker has no runtime
//!   timeout (live miss, 2026-11-05: working workers went `lost` at the
//!   two-hour TTL because nothing refreshed them);
//! * a frozen worker frees its slot. Frozen means authoritative evidence the
//!   worker stopped: a recorded stop (`queue freeze`). A missing heartbeat is
//!   a coordinator reminder, never stop evidence.
//!   Work is proof of life while that wrapper remains open, so the coordinator
//!   records it as a heartbeat (`queue claim --refresh`). Once the wrapper exits
//!   and `queue freeze` records that stop, the command's immediate refill runs
//!   failed-continue recovery and offers the same row for a fresh generation
//!   (`#lostrunningcontinue`). The coordinator follows that refill's exact
//!   claim / brief / start sequence; it never rebinds the stopped generation.
//!   A lost-running attempt is likewise continued first. Elapsed time cannot
//!   fail that continue or offer a duplicate. An explicit `queue release
//!   --requeue` also abandons the current attempt;
//! * a worker that FINISHED but whose result is not reported yet is
//!   **report-owed** and holds its slot (`#finishedheadrefill`). The harness
//!   subagent-end hook freezes a worker that ended before the coordinator ran
//!   `queue report-complete`, and that freeze records the worker's terminal
//!   hand-back. The head is neither running nor free: the coordinator owes
//!   `queue report-complete` for that exact generation (or a continue of the
//!   same worker, or `queue release --requeue`), and the refill never offers
//!   it for a new claim (live miss, 2026-11-15: three finished workers on
//!   `agent-doc-bugs.md` were each offered as `Refill a free pool slot with
//!   queue item "do [#X]"` between the harness's `Agent ... finished` notice
//!   and the coordinator's report);
//! * `Reported` attempts, unbound lapsed attempts, and attempts abandoned with
//!   `queue release --requeue` hold no slot.
//!
//! A running worker's heartbeat falls due at half its claim window, well
//! before expiry, and every refill lists it with its exact refresh command.
//! A refill only reaches a coordinator through a boundary (a trigger command,
//! preflight, `plan`, or a tool call's PostToolUse), so a coordinator parked on
//! background work with no tool call running would never see one
//! (`#poolidleheartbeat`, 2026-11-05: 12 live workers' claims expired twice).
//! [`pool_heartbeat_wake`] is what the project controller's tick derives for
//! that coordinator. The tick only delivers the wake: a claim is refreshed by
//! the coordinator, which alone has evidence the worker is alive, so an
//! unattended refresh could never hide a worker that stopped.
//!
//! This module is pure policy. The machine probe (cores, build slots, env
//! override) lives in `agent-doc-queue-io::subagent_pool`, which feeds
//! [`PoolSizeInputs`]. The build-slot gate (`#buildconcurrencygate`) plugs in
//! through [`PoolSizeInputs::build_slots`]; this module never gates builds.

use std::num::NonZeroUsize;

use serde::{Deserialize, Serialize};

use crate::queue_claim::{QueueClaim, QueueClaimState};
use crate::subagent_intent::QueueSubagentsCapacity;

/// Lower bound of the derived default pool size.
pub const DEFAULT_SUBAGENT_POOL_FLOOR: usize = 8;
/// Upper bound of the derived default pool size.
pub const DEFAULT_SUBAGENT_POOL_CEILING: usize = 16;
/// Cores per pool slot when no build-slot count is known.
pub const CORES_PER_POOL_SLOT: usize = 4;
/// Pool slots per build slot when the build gate reports its slot count:
/// a worker spends most of its time reading, editing, and waiting, not in
/// heavy verification, so the pool runs ahead of the build gate.
pub const POOL_SLOTS_PER_BUILD_SLOT: usize = 2;

/// Legacy stale-heartbeat interval retained for API and persisted-config
/// compatibility. It no longer freezes a bound worker: elapsed time is not
/// evidence that a worker stopped.
pub const DEFAULT_WORKER_FROZEN_SECS: u64 =
    crate::queue_claim::DEFAULT_QUEUE_CLAIM_TTL_SECS * 3 / 2;

/// Inputs the pool default is derived from. Every field is injected so the
/// policy is deterministic under test; the IO adapter probes the machine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolSizeInputs {
    /// Operator override (`AGENT_DOC_SUBAGENT_POOL_SIZE`).
    pub override_size: Option<NonZeroUsize>,
    /// Concurrent heavy-verification slots reported by the build gate
    /// (`#buildconcurrencygate`). `None` until that gate is available.
    pub build_slots: Option<NonZeroUsize>,
    /// Available CPU parallelism.
    pub cores: Option<NonZeroUsize>,
}

/// Where a resolved pool size came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolSizeSource {
    /// The queue marker's explicit `subagents=N`.
    QueueCap,
    /// `AGENT_DOC_SUBAGENT_POOL_SIZE`.
    Override,
    /// Derived from the build gate's slot count.
    BuildSlots,
    /// Derived from CPU cores.
    Cores,
    /// No machine signal was available.
    Fallback,
}

impl PoolSizeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QueueCap => "queue_cap",
            Self::Override => "override",
            Self::BuildSlots => "build_slots",
            Self::Cores => "cores",
            Self::Fallback => "fallback",
        }
    }
}

/// A resolved pool size with its provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolSize {
    pub size: NonZeroUsize,
    pub source: PoolSizeSource,
}

fn clamp_default(size: usize) -> NonZeroUsize {
    let size = size.clamp(DEFAULT_SUBAGENT_POOL_FLOOR, DEFAULT_SUBAGENT_POOL_CEILING);
    NonZeroUsize::new(size).expect("pool floor is positive")
}

/// The default pool size for a bare `subagents` queue (no `=N`).
///
/// Precedence: operator override, then the build gate's slots
/// (`POOL_SLOTS_PER_BUILD_SLOT` per slot), then cores
/// (`CORES_PER_POOL_SLOT` per slot). Derived values are clamped to
/// `[DEFAULT_SUBAGENT_POOL_FLOOR, DEFAULT_SUBAGENT_POOL_CEILING]`; an
/// override is taken verbatim.
pub fn default_pool_size(inputs: PoolSizeInputs) -> PoolSize {
    if let Some(size) = inputs.override_size {
        return PoolSize {
            size,
            source: PoolSizeSource::Override,
        };
    }
    if let Some(slots) = inputs.build_slots {
        return PoolSize {
            size: clamp_default(slots.get().saturating_mul(POOL_SLOTS_PER_BUILD_SLOT)),
            source: PoolSizeSource::BuildSlots,
        };
    }
    if let Some(cores) = inputs.cores {
        return PoolSize {
            size: clamp_default(cores.get() / CORES_PER_POOL_SLOT),
            source: PoolSizeSource::Cores,
        };
    }
    PoolSize {
        size: clamp_default(DEFAULT_SUBAGENT_POOL_FLOOR),
        source: PoolSizeSource::Fallback,
    }
}

/// The pool size for one queue: its explicit `=N` cap, or the default.
pub fn resolve_pool_size(capacity: QueueSubagentsCapacity, default: PoolSize) -> PoolSize {
    match capacity {
        QueueSubagentsCapacity::Limited(size) => PoolSize {
            size,
            source: PoolSizeSource::QueueCap,
        },
        QueueSubagentsCapacity::AllEligible => default,
    }
}

/// Why a running worker no longer holds its pool slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum WorkerFrozen {
    /// `queue freeze`: the harness reported the worker stopped.
    HarnessReported { frozen_at_secs: u64, reason: String },
    /// Legacy wire value from binaries that treated heartbeat age as stop
    /// evidence. Current binaries never produce this variant.
    HeartbeatStale {
        last_heartbeat_secs: u64,
        stale_for_secs: u64,
    },
}

impl WorkerFrozen {
    pub fn describe(&self) -> String {
        match self {
            Self::HarnessReported { reason, .. } if !reason.is_empty() => {
                format!("harness reported stopped: {reason}")
            }
            Self::HarnessReported { .. } => "harness reported stopped".to_string(),
            Self::HeartbeatStale { stale_for_secs, .. } => {
                format!("no heartbeat for {stale_for_secs}s")
            }
        }
    }
}

/// The last heartbeat of a running attempt: its latest refresh, else when
/// its worker was bound.
pub fn last_heartbeat_secs(claim: &QueueClaim) -> Option<u64> {
    let started = claim.worker.as_ref().map(|worker| worker.started_at_secs);
    match (claim.heartbeat_at_secs, started) {
        (Some(beat), Some(started)) => Some(beat.max(started)),
        (beat, started) => beat.or(started),
    }
}

/// What one attempt means for its pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptSlot {
    /// Holds no slot: reported, abandoned, or lapsed with no worker bound.
    Free,
    /// Claimed with no worker yet; holds a slot and owes its spawn.
    Dispatching,
    /// A live worker; holds a slot.
    Running,
    /// A legacy lost attempt with its worker still bound and no evidence it
    /// stopped; holds a slot and its row is not offered again.
    Unconfirmed,
    /// Evidence the worker stopped; holds no slot, keeps its claim.
    Frozen(WorkerFrozen),
    /// The worker finished and its recorded hand-back is not reported yet
    /// (`#finishedheadrefill`): holds a slot, owes `queue report-complete`
    /// for this generation, and its row is never offered for a new claim.
    ReportOwed,
}

/// Classify one attempt. Callers may pass an attempt whose expiry was already
/// projected to `Lost`, or one still `Running` past its expiry.
pub fn classify_attempt(claim: &QueueClaim, now_secs: u64, _frozen_secs: u64) -> AttemptSlot {
    // `#harnessquotaexhausted`: an exhausted worker holds no slot and is not
    // frozen. Whether its harness may refill the slot is
    // `worker_quota::pool_refill_quota_block`.
    if matches!(
        claim.state,
        QueueClaimState::Reported | QueueClaimState::QuotaBlocked
    ) {
        return AttemptSlot::Free;
    }
    // A lost running attempt whose continue failed no longer holds a slot:
    // the replacement generation has to be able to start (`#lostrunningcontinue`).
    if crate::lost_running_recovery::retry_authorized(claim) {
        return AttemptSlot::Free;
    }
    let lapsed =
        claim.state == QueueClaimState::Lost || claim.unbound_reservation_expired(now_secs);
    if claim.worker.is_none() {
        return if lapsed || claim.state != QueueClaimState::Claimed {
            AttemptSlot::Free
        } else {
            AttemptSlot::Dispatching
        };
    }
    // `#finishedheadrefill`: a finished worker's unreported result is not a
    // stopped worker. It keeps its slot until the coordinator reports it.
    if crate::lost_running_recovery::report_owed(claim) {
        return AttemptSlot::ReportOwed;
    }
    if let Some(freeze) = &claim.frozen {
        // An explicit requeue is recovery debt once the attempt has lapsed.
        // A recorded harness stop remains a frozen ledger entry only until the
        // failed-continue recovery pass offers its fresh replacement; slot
        // classification itself must not erase the evidence.
        if freeze.is_abandon() && lapsed {
            return AttemptSlot::Free;
        }
        return AttemptSlot::Frozen(WorkerFrozen::HarnessReported {
            frozen_at_secs: freeze.frozen_at_secs,
            reason: freeze.reason.clone(),
        });
    }
    if lapsed {
        AttemptSlot::Unconfirmed
    } else {
        AttemptSlot::Running
    }
}

/// ` ("<excerpt>")` for a recorded hand-back opening, or empty.
fn quoted_excerpt(excerpt: &str) -> String {
    if excerpt.trim().is_empty() {
        String::new()
    } else {
        format!(" ({:?})", excerpt.trim())
    }
}

/// Whether `claim` is a frozen worker.
pub fn worker_frozen(claim: &QueueClaim, now_secs: u64, frozen_secs: u64) -> Option<WorkerFrozen> {
    match classify_attempt(claim, now_secs, frozen_secs) {
        AttemptSlot::Frozen(frozen) => Some(frozen),
        _ => None,
    }
}

/// Whether `claim` holds a pool slot right now.
pub fn occupies_pool_slot(claim: &QueueClaim, now_secs: u64, frozen_secs: u64) -> bool {
    matches!(
        classify_attempt(claim, now_secs, frozen_secs),
        AttemptSlot::Dispatching
            | AttemptSlot::Running
            | AttemptSlot::Unconfirmed
            | AttemptSlot::ReportOwed
    )
}

/// Whether a bound worker's heartbeat is due: half its claim window has passed.
/// A due heartbeat is a coordinator reminder, not a runtime deadline.
pub fn heartbeat_due(claim: &QueueClaim, now_secs: u64, frozen_secs: u64) -> bool {
    match classify_attempt(claim, now_secs, frozen_secs) {
        AttemptSlot::Unconfirmed => true,
        AttemptSlot::Running => last_heartbeat_secs(claim).is_some_and(|last| {
            let window = claim.expires_at_secs.saturating_sub(last);
            now_secs.saturating_sub(last) >= window / 2
        }),
        _ => false,
    }
}

/// Seconds past the moment a bound worker's heartbeat fell due; zero before it.
pub fn heartbeat_overdue_secs(claim: &QueueClaim, now_secs: u64) -> u64 {
    last_heartbeat_secs(claim).map_or(0, |last| {
        let window = claim.expires_at_secs.saturating_sub(last);
        now_secs.saturating_sub(last).saturating_sub(window / 2)
    })
}

/// Whether any attempt in `claims` could have a due heartbeat, from the claim
/// ledger alone. The project controller's tick asks this before it reads a
/// document, so a quiescent document costs a ledger read and no text. It
/// The exact answer needs the document's live rows; a long-running worker must
/// never be hidden from that answer.
pub fn heartbeat_may_be_due<'a>(
    claims: impl IntoIterator<Item = &'a QueueClaim>,
    now_secs: u64,
) -> bool {
    claims
        .into_iter()
        .any(|claim| heartbeat_due(claim, now_secs, u64::MAX))
}

/// How long a due heartbeat waits for its siblings before an idle coordinator
/// is woken for it. Workers spawned minutes apart fall due minutes apart, and
/// each wake costs a coordinator turn, so one wake carries the whole batch.
/// Well inside the half claim window between due and expiry, and an expired
/// claim never waits.
pub const POOL_HEARTBEAT_WAKE_COALESCE_SECS: u64 = 300;

/// What the project controller's tick hands an idle coordinator: one wake for
/// one distinct set of due heartbeats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolHeartbeatWake {
    /// Identity of the due set. A refresh moves `last_heartbeat_secs` and an
    /// expiry flips `expired`, so either is a new set and a fresh wake; an
    /// unchanged set is delivered once.
    pub fingerprint: String,
    pub due: usize,
    pub expired: usize,
    /// `#subagentstallwatch`: stalled or dead running workers in this wake.
    #[serde(default)]
    pub stalled: usize,
    /// `#poolidleheartbeat`: settled, unclaimed heads a free slot would take
    /// now, which no running turn will dispatch.
    #[serde(default)]
    pub dispatchable: usize,
}

/// The wake `refresh_due` calls for, or `None` while nothing is due or the due
/// set is still inside [`POOL_HEARTBEAT_WAKE_COALESCE_SECS`].
pub fn pool_heartbeat_wake(refresh_due: &[RefreshDue]) -> Option<PoolHeartbeatWake> {
    pool_liveness_wake(refresh_due, &[])
}

/// [`pool_heartbeat_wake`] that also wakes an idle coordinator for stalled or
/// dead running workers (`#subagentstallwatch`). A stall is already past its
/// silence threshold, so it does not wait for the heartbeat coalesce window.
/// A refresh or new transcript activity moves a stall's fingerprint, so an
/// unchanged stall is delivered once.
pub fn pool_liveness_wake(
    refresh_due: &[RefreshDue],
    stalled: &[crate::worker_stall::StalledWorker],
) -> Option<PoolHeartbeatWake> {
    pool_idle_wake(refresh_due, stalled, &[])
}

/// [`pool_liveness_wake`] that also wakes an idle coordinator for the
/// refill's `next_heads` (`#poolidleheartbeat`).
///
/// A head the refill offers is dispatched by the coordinator's next turn, and
/// nothing else reaches that turn once the coordinator has stopped. The live
/// miss (2026-12-04): the operator typed a nested `#address | #push` row under
/// a pull-request heading while the coordinator's turn was closing. The
/// closeout refill held it as still being typed (`#typingrow`), the closeout
/// steering report had already acknowledged it, and the turn ended. The row
/// sat for 13 minutes until the operator pressed Run. A head is already past
/// its typing gate and bounded by free slots, so it never waits for the
/// heartbeat coalesce window. The set is fingerprinted by item, so an
/// unchanged set wakes once.
pub fn pool_idle_wake(
    refresh_due: &[RefreshDue],
    stalled: &[crate::worker_stall::StalledWorker],
    dispatchable: &[RefillHead],
) -> Option<PoolHeartbeatWake> {
    let expired = refresh_due.iter().filter(|entry| entry.expired).count();
    let held_past_coalesce = refresh_due
        .iter()
        .any(|entry| entry.overdue_secs >= POOL_HEARTBEAT_WAKE_COALESCE_SECS);
    if expired == 0 && !held_past_coalesce && stalled.is_empty() && dispatchable.is_empty() {
        return None;
    }
    let mut parts = refresh_due
        .iter()
        .map(|entry| {
            format!(
                "{}:{}:{}:{}",
                entry.generation, entry.last_heartbeat_secs, entry.expired, entry.item
            )
        })
        .chain(
            stalled
                .iter()
                .map(crate::worker_stall::StalledWorker::fingerprint_part),
        )
        .chain(dispatchable.iter().map(|head| format!("n:{}", head.item)))
        .collect::<Vec<_>>();
    parts.sort();
    Some(PoolHeartbeatWake {
        fingerprint: agent_doc_hash::content_hash(&parts.join("\n")),
        due: refresh_due.len(),
        expired,
        stalled: stalled.len(),
        dispatchable: dispatchable.len(),
    })
}

/// Slot accounting for one pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolOccupancy {
    pub size: usize,
    pub source: PoolSizeSource,
    /// Running workers that hold a slot.
    pub running: usize,
    /// Claimed heads with no worker bound yet (dispatching); they hold a slot.
    pub dispatching: usize,
    /// Attempts that expired with their worker still bound; they hold a slot.
    pub unconfirmed: usize,
    /// Workers with evidence they stopped; they hold no slot.
    pub frozen: usize,
    /// Finished workers whose result is not reported yet
    /// (`#finishedheadrefill`); they hold a slot until `queue report-complete`.
    #[serde(default)]
    pub report_owed: usize,
    /// Slots a refill may fill now.
    pub free: usize,
}

/// Account `claims` (the pool's live attempts) against `size`.
pub fn pool_occupancy<'a>(
    size: PoolSize,
    claims: impl IntoIterator<Item = &'a QueueClaim>,
    now_secs: u64,
    frozen_secs: u64,
) -> PoolOccupancy {
    let mut running = 0;
    let mut dispatching = 0;
    let mut unconfirmed = 0;
    let mut frozen = 0;
    let mut report_owed = 0;
    for claim in claims {
        match classify_attempt(claim, now_secs, frozen_secs) {
            AttemptSlot::Free => {}
            AttemptSlot::Dispatching => dispatching += 1,
            AttemptSlot::Running => running += 1,
            AttemptSlot::Unconfirmed => unconfirmed += 1,
            AttemptSlot::Frozen(_) => frozen += 1,
            AttemptSlot::ReportOwed => report_owed += 1,
        }
    }
    PoolOccupancy {
        size: size.size.get(),
        source: size.source,
        running,
        dispatching,
        unconfirmed,
        frozen,
        report_owed,
        free: size
            .size
            .get()
            .saturating_sub(running + dispatching + unconfirmed + report_owed),
    }
}

/// The event that freed (or may have freed) a pool slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolRefillTrigger {
    ReportComplete,
    Release,
    Lost,
    Frozen,
    /// A worker stopped on a harness usage limit (`#workerquotaautodetect`).
    /// The attempt holds no pool slot.
    QuotaBlocked,
    /// A planning boundary (preflight, `plan`, steering, `queue pool`).
    Plan,
    /// Heads were added, or claims are still unstarted, while the owner turn
    /// is running. Hookless harnesses receive this as a composer follow-up
    /// (`#subagentworkpool`).
    RunningTurn,
}

impl PoolRefillTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReportComplete => "report_complete",
            Self::Release => "release",
            Self::Lost => "lost",
            Self::Frozen => "frozen",
            Self::QuotaBlocked => "quota_blocked",
            Self::Plan => "plan",
            Self::RunningTurn => "running_turn",
        }
    }
}

/// One claimed head with no worker bound: urgent dispatch debt that comes
/// before any reported-result integration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnstartedDispatch {
    pub item: String,
    pub owner: String,
    pub generation: u64,
    pub claimed_for_secs: u64,
    pub brief_command: String,
    pub start_command: String,
    pub release_command: String,
    /// `#stageagentharness`: the claim runs on a harness this coordinator
    /// cannot spawn natively; this generation-filled `queue launch` replaces
    /// the native spawn and the `queue start`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_command: Option<String>,
    /// `#agentownagent`: the `queue watch` that follows the launched worker
    /// one line per step; the coordinator attaches it to a monitor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_command: Option<String>,
}

/// One frozen worker whose slot was freed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenWorker {
    pub item: String,
    pub owner: String,
    pub generation: u64,
    pub worker_id: String,
    pub frozen: WorkerFrozen,
}

/// A finished worker whose result the coordinator has not reported
/// (`#finishedheadrefill`). Its head holds a slot and is never offered for a
/// new claim; the coordinator reports the worker's hand-back for this exact
/// generation, or explicitly abandons it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportOwedWorker {
    pub item: String,
    pub owner: String,
    pub generation: u64,
    pub worker_id: String,
    /// The opening of the hand-back the harness recorded at the worker's end.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hand_back_excerpt: String,
    /// `queue report-complete` for this exact generation; the caller fills
    /// `--response` with the worker's complete hand-back.
    pub report_command: String,
    /// The explicit abandon, only when the result must be discarded.
    pub release_command: String,
    /// `#interimhandback`: set when the recorded hand-back is only an interim
    /// note ([`crate::queue_claim::hand_back_defers_result`]). The worker is
    /// not finished, so the coordinator owes a continue of it (or, when it no
    /// longer exists, a restart from its worktree and branch), never a report
    /// of the note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continue_owed: Option<ContinueOwed>,
}

/// How a worker that ended on an interim note is recovered (`#interimhandback`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinueOwed {
    /// The coordinator session that spawned the worker is still live, so its
    /// harness worker can be continued in place (Claude Code: `SendMessage`
    /// to the worker id). `false` when that session ended: the worker cannot
    /// be reached, and only a restart from its worktree and branch recovers it.
    pub worker_reachable: bool,
    /// `queue claim --refresh` for this exact generation, run once the worker
    /// has resumed; it clears the end freeze.
    pub refresh_command: String,
    /// `queue lineage --verbose` for this exact attempt: its worktree, branch,
    /// and head for a restart.
    pub lineage_command: String,
}

/// A bound worker whose heartbeat is due. The coordinator confirms it is alive
/// (a harness "waiting on its own background work" notice counts, but that
/// worker is parked and is continued first, `#parkedworkerstop`) and refreshes
/// it, or records that it stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshDue {
    pub item: String,
    pub owner: String,
    pub generation: u64,
    pub worker_id: String,
    pub last_heartbeat_secs: u64,
    pub heartbeat_age_secs: u64,
    /// Seconds past the moment this heartbeat fell due.
    #[serde(default)]
    pub overdue_secs: u64,
    /// The claim already expired; the attempt is unconfirmed, not freed.
    pub expired: bool,
    pub refresh_command: String,
    pub freeze_command: String,
}

/// The next head a refill dispatches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefillHead {
    pub item: String,
    pub claim_command: String,
    pub brief_command: String,
    pub start_command: String,
    /// `#stageagentharness`: the harness that must run this head (`claude`,
    /// `codex`), from the head's dispatch authorization. `None` keeps the
    /// coordinator's own harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// `#stageagentharness`: set when [`Self::agent`] names a harness this
    /// coordinator cannot spawn natively. After the claim, this `queue launch`
    /// (label and generation filled in) replaces the native spawn and the
    /// `queue start`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_command: Option<String>,
    /// `#agentownagent`: the `queue watch` that follows the launched worker
    /// one line per step; the coordinator attaches it to a monitor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_command: Option<String>,
}

/// Why a refill withheld `next_heads` (`#poolquotarefillgate`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaRefillBlock {
    /// Canonical harness the refill refused. `None` when the caller named
    /// none: the gate then refuses rather than guessing a different harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// [`crate::worker_quota::quota_blocked_next_step`] for the blocking attempt.
    pub reason: String,
}

/// `#agentownagent`: a running claim bound to a `queue launch` worker
/// (`queue-launch:<harness>:<pid>`), listed like a native subagent. Proof of
/// life is the launcher pid plus the freshness of its progress journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchedWorker {
    pub item: String,
    pub owner: String,
    pub generation: u64,
    /// The worker harness (`claude`, `codex`).
    pub harness: String,
    pub worker_id: String,
    /// The launcher process (0 when unknown).
    pub pid: u32,
    /// Whether the launcher process still exists.
    pub pid_alive: bool,
    /// Seconds since the journal's newest record (heartbeats included).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_age_secs: Option<u64>,
    /// The journal's newest step or message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_step: Option<String>,
    /// Set once the journal recorded the attempt's end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<crate::launch_journal::LaunchExitClass>,
    /// `agent-doc queue watch` for this attempt.
    pub watch_command: String,
    /// Records a launcher that died without an `exit` record as stopped.
    pub freeze_command: String,
}

impl LaunchedWorker {
    /// True when the launcher is gone and the journal never recorded an end:
    /// the worker is stopped, never alive.
    pub fn stopped(&self) -> bool {
        !self.pid_alive
            && self.exit.is_none()
            && crate::stage_launch::hub_native_worker(&self.worker_id).is_none()
    }

    /// One pool-view line.
    pub fn describe(&self) -> String {
        let step = self
            .current_step
            .as_deref()
            .map(|step| format!(", step: {step}"))
            .unwrap_or_default();
        let age = self
            .last_event_age_secs
            .map(|age| format!(", last event {age}s ago"))
            .unwrap_or_else(|| ", no journal yet".to_string());
        if self.stopped() {
            return format!(
                "launched: {:?} ({} worker {}, generation {}): STOPPED, launcher pid {} is gone and no exit was recorded{age}{step}. Record it with `{}`; the refill then offers the row again",
                self.item,
                self.harness,
                self.worker_id,
                self.generation,
                self.pid,
                self.freeze_command,
            );
        }
        let state = match self.exit {
            Some(class) => format!("exited ({})", class.as_str()),
            None if !self.pid_alive => {
                format!(
                    "launcher pid {} exited; native hub worker needs reconciliation",
                    self.pid
                )
            }
            None => format!("pid {} alive", self.pid),
        };
        format!(
            "launched: {:?} ({} worker {}, generation {}): {state}{age}{step}; watch: `{}`",
            self.item, self.harness, self.worker_id, self.generation, self.watch_command,
        )
    }
}

/// One pool's status line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolStatus {
    pub queue_id: String,
    pub occupancy: PoolOccupancy,
}

/// Re-prompt an offered head that has had no claim progress for this long
/// (`#offeredheadnudge`).
///
/// The idle-watch maintenance interval is 5 seconds. Nudging on that tick
/// interrupts a coordinator that is still finishing the task. A 5-minute wait
/// is how a deliberation loop sits unclaimed. 90 seconds of no claim progress
/// is the window. If the head is still unclaimed after the nudge, nudge again
/// after another 90 seconds. Do not nudge while that head's claim, brief, or
/// start is still in progress. Compaction pauses the same window on every
/// harness that compacts: that time does not count, and the clock starts
/// from zero when compaction finishes. A document edit that does not add a
/// dispatch head does not start that head's window over.
pub const OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS: u64 = 90;

/// The claim/start text a live hookless turn is pasted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolRunningTurnRefill {
    /// Unstarted claims and next heads only. A heartbeat change is not a new paste.
    pub fingerprint: String,
    pub text: String,
    pub next_heads: usize,
    pub unstarted: usize,
    /// Dispatch-debt identities in this paste. A document edit that leaves
    /// this set unchanged does not reset the 90-second claim clock.
    pub heads: Vec<String>,
}

/// Everything a refill trigger hands the coordinator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolRefill {
    pub trigger: PoolRefillTrigger,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pools: Vec<PoolStatus>,
    /// Claimed heads with no worker: spawn + start these FIRST.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unstarted: Vec<UnstartedDispatch>,
    /// Bound workers whose heartbeat is due: refresh them before they expire.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refresh_due: Vec<RefreshDue>,
    /// `#subagentstallwatch`: running workers the liveness watch classified
    /// stalled or dead, each with its one next step. A worker listed here is
    /// not also listed in `refresh_due`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stalled: Vec<crate::worker_stall::StalledWorker>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frozen: Vec<FrozenWorker>,
    /// Finished workers whose result is owed a `queue report-complete`
    /// (`#finishedheadrefill`). Their heads are never in `next_heads`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub report_owed: Vec<ReportOwedWorker>,
    /// The next heads to dispatch now, already bounded by free slots.
    /// Empty when [`Self::quota_refill_block`] withheld them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_heads: Vec<RefillHead>,
    /// Set when a harness usage limit withholds `next_heads`
    /// (`#poolquotarefillgate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_refill_block: Option<QuotaRefillBlock>,
    /// Heads still waiting for a slot after this refill.
    pub waiting_for_slot: usize,
    /// `#agentownagent`: running workers launched on another harness with
    /// `queue launch`, listed like native subagents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launched: Vec<LaunchedWorker>,
}

impl PoolRefill {
    /// Identities of the claim-and-dispatch debt in this refill.
    ///
    /// Heartbeats and quota refusals are not identities: they change the
    /// surfaced fingerprint without being a new head to claim or start.
    pub fn dispatch_debt_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for entry in &self.unstarted {
            ids.push(format!("u:{}:{}", entry.generation, entry.item));
        }
        for head in &self.next_heads {
            ids.push(format!("n:{}", head.item));
        }
        for entry in self.continue_owed() {
            ids.push(format!(
                "c:{}:{}:{}",
                entry.generation,
                entry.item,
                agent_doc_hash::content_hash(&entry.hand_back_excerpt)
            ));
        }
        for entry in &self.stalled {
            ids.push(entry.fingerprint_part());
        }
        ids.sort();
        ids.dedup();
        ids
    }

    /// Identity of the dispatch debt a running-turn paste must not repeat.
    pub fn dispatch_fingerprint(&self) -> String {
        let mut parts = Vec::new();
        for entry in &self.unstarted {
            parts.push(format!("u:{}:{}", entry.generation, entry.item));
        }
        for head in &self.next_heads {
            parts.push(format!("n:{}", head.item));
        }
        // `#interimhandback`: each interim end is its own continue debt; a
        // worker that resumes and ends on a new note is a new paste.
        for entry in self.continue_owed() {
            parts.push(format!(
                "c:{}:{}:{}",
                entry.generation,
                entry.item,
                agent_doc_hash::content_hash(&entry.hand_back_excerpt)
            ));
        }
        // `#subagentstallwatch`: each distinct stall is its own paste.
        for entry in &self.stalled {
            parts.push(entry.fingerprint_part());
        }
        agent_doc_hash::content_hash(&parts.join("\n"))
    }

    /// Report-owed workers whose hand-back is only an interim note: the
    /// coordinator owes a continue of each, not a report (`#interimhandback`).
    pub fn continue_owed(&self) -> impl Iterator<Item = &ReportOwedWorker> {
        self.report_owed
            .iter()
            .filter(|entry| entry.continue_owed.is_some())
    }

    /// Claim/start steps for a turn that is already running, when this refill
    /// has dispatch debt. Heartbeats and quota refusals stay on their own paths.
    pub fn running_turn_refill(&self) -> Option<PoolRunningTurnRefill> {
        // `#interimhandback`: a worker that ended on an interim note is
        // continued while the turn runs, like dispatch debt (`#lostrunningcontinue`).
        // `#subagentstallwatch`: a stalled or dead worker is checked while the
        // turn runs, like a continue owed to an interim end.
        if self.unstarted.is_empty()
            && self.next_heads.is_empty()
            && self.continue_owed().next().is_none()
            && self.stalled.is_empty()
        {
            return None;
        }
        let text = self.render()?;
        Some(PoolRunningTurnRefill {
            fingerprint: self.dispatch_fingerprint(),
            next_heads: self.next_heads.len(),
            unstarted: self.unstarted.len(),
            heads: self.dispatch_debt_ids(),
            text,
        })
    }

    /// Whether the coordinator has pool work to do now. A quota refusal is
    /// actionable so the reason is surfaced, not only the heads it removed.
    pub fn is_actionable(&self) -> bool {
        !self.unstarted.is_empty()
            || !self.refresh_due.is_empty()
            || !self.stalled.is_empty()
            || !self.next_heads.is_empty()
            || !self.report_owed.is_empty()
            || self.quota_refill_block.is_some()
            || !self.stopped_launches().is_empty()
    }

    /// `#agentownagent`: launched workers whose launcher died without an
    /// `exit` record, unless the stall watch already names that attempt.
    pub fn stopped_launches(&self) -> Vec<&LaunchedWorker> {
        self.launched
            .iter()
            .filter(|worker| worker.stopped())
            .filter(|worker| {
                !self.stalled.iter().any(|stalled| {
                    stalled.item == worker.item && stalled.generation == worker.generation
                })
            })
            .collect()
    }

    /// One line per due heartbeat.
    pub fn refresh_due_steps(&self) -> Vec<String> {
        self.refresh_due
            .iter()
            .map(|entry| {
                format!(
                    "Heartbeat due: queue item {:?} (worker {}, generation {}) has no heartbeat \
                     for {}s{}. If the worker is alive (a harness \"waiting on its own background \
                     work\" notice is proof of life), run `{}`. Only if the harness reported it \
                     ended without a result, run `{}`. Expiry alone neither frees its slot nor \
                     offers its row again.",
                    entry.item,
                    entry.worker_id,
                    entry.generation,
                    entry.heartbeat_age_secs,
                    if entry.expired {
                        " and its claim expired"
                    } else {
                        ""
                    },
                    entry.refresh_command,
                    entry.freeze_command,
                )
            })
            .collect()
    }

    /// One line per finished worker whose result is owed a report.
    pub fn report_owed_steps(&self) -> Vec<String> {
        self.report_owed
            .iter()
            .filter(|entry| entry.continue_owed.is_none())
            .map(|entry| {
                format!(
                    "Report the finished worker of queue item {:?} (worker {}, generation {}): it \
                     ended with a hand-back that is not reported yet{}, so its head is \
                     report-owed, not a free slot. Run `{}` with the worker's complete \
                     hand-back. If that hand-back is only an interim note (the worker says it \
                     is waiting or will finish later), it is not finished: continue worker {} \
                     now under this generation (Claude Code: `SendMessage` to `{}`). Only to \
                     discard its result, run `{}`. Never run `queue claim` for this item: a new \
                     generation would redo finished work.",
                    entry.item,
                    entry.worker_id,
                    entry.generation,
                    quoted_excerpt(&entry.hand_back_excerpt),
                    entry.report_command,
                    entry.worker_id,
                    entry.worker_id,
                    entry.release_command,
                )
            })
            .collect()
    }

    /// One line per worker that ended on an interim note (`#interimhandback`):
    /// continue that same worker now, during the turn, or restart it from its
    /// worktree and branch when its coordinator session is gone.
    pub fn continue_owed_steps(&self) -> Vec<String> {
        self.report_owed
            .iter()
            .filter_map(|entry| Some((entry, entry.continue_owed.as_ref()?)))
            .map(|(entry, owed)| {
                if owed.worker_reachable {
                    format!(
                        "URGENT, continue now, during this turn: the worker of queue item {:?} \
                         (worker {}, generation {}) ended on an interim note, not its result{}. \
                         It is not finished and its row shows lost. Continue that same worker \
                         now: Claude Code `SendMessage` to `{}` (another harness: its native \
                         continue of that worker) telling it to finish the task and hand back \
                         its complete result, then run `{}`. If the harness says that worker no \
                         longer exists, restart it: run `{}`, dispatch the fresh generation the \
                         refill offers, and point the new worker at the prior attempt's worktree \
                         and branch from `{}`. Never `queue report-complete` this note and never \
                         end the turn with this row lost.",
                        entry.item,
                        entry.worker_id,
                        entry.generation,
                        quoted_excerpt(&entry.hand_back_excerpt),
                        entry.worker_id,
                        owed.refresh_command,
                        entry.release_command,
                        owed.lineage_command,
                    )
                } else {
                    format!(
                        "URGENT, restart now, during this turn: the worker of queue item {:?} \
                         (worker {}, generation {}) ended on an interim note, not its result{}, \
                         and the coordinator session that spawned it ended, so that worker \
                         cannot be continued. Restart it: run `{}`, dispatch the fresh \
                         generation the refill offers, and point the new worker at the prior \
                         attempt's worktree and branch from `{}` so it continues that work \
                         instead of redoing it. Never `queue report-complete` this note and \
                         never end the turn with this row lost.",
                        entry.item,
                        entry.worker_id,
                        entry.generation,
                        quoted_excerpt(&entry.hand_back_excerpt),
                        entry.release_command,
                        owed.lineage_command,
                    )
                }
            })
            .collect()
    }

    /// One line per stalled or dead running worker (`#subagentstallwatch`).
    pub fn stalled_steps(&self) -> Vec<String> {
        self.stalled
            .iter()
            .map(crate::worker_stall::StalledWorker::render_step)
            .collect()
    }

    /// Ordered commands: unstarted spawn/start first, then continues owed to
    /// workers that ended on an interim note, then stalled or dead workers,
    /// then due heartbeats, then refill heads, then reports owed by finished
    /// workers.
    pub fn ordered_steps(&self) -> Vec<String> {
        let mut steps = Vec::new();
        for entry in &self.unstarted {
            if let Some(launch) = &entry.launch_command {
                steps.push(format!(
                    "URGENT, before any reported-result integration: queue item {:?} is claimed by {} \
                     at generation {} with no worker bound ({}s). It runs on another harness in its \
                     own agent (`#agentownagent`): launch it now: {}; never spawn it natively. Only \
                     if it cannot be launched, release it for redispatch: `{}`.",
                    entry.item,
                    entry.owner,
                    entry.generation,
                    entry.claimed_for_secs,
                    crate::stage_launch::launch_and_watch_guidance(
                        launch,
                        entry.watch_command.as_deref()
                    ),
                    entry.release_command,
                ));
                continue;
            }
            steps.push(format!(
                "URGENT, before any reported-result integration: queue item {:?} is claimed by {} \
                 at generation {} with no worker bound ({}s). Spawn its worker now with the \
                 preamble from `{}`, then immediately run `{}` with the returned worker id. Only \
                 if it cannot be spawned, release it for redispatch: `{}`.",
                entry.item,
                entry.owner,
                entry.generation,
                entry.claimed_for_secs,
                entry.brief_command,
                entry.start_command,
                entry.release_command,
            ));
        }
        steps.extend(self.continue_owed_steps());
        steps.extend(self.stalled_steps());
        for worker in self.stopped_launches() {
            steps.push(format!(
                "Queue item {:?}: its launched `{}` worker stopped (#agentownagent): launcher pid {} is gone and its journal recorded no exit. Record it now with `{}`; the refill then offers the row again.",
                worker.item, worker.harness, worker.pid, worker.freeze_command,
            ));
        }
        steps.extend(self.refresh_due_steps());
        for head in &self.next_heads {
            if let (Some(agent), Some(launch)) = (&head.agent, &head.launch_command) {
                steps.push(format!(
                    "Refill a free pool slot with queue item {:?}: run `{}`; after it succeeds, with \
                     the printed generation, {}. It launches the headless `{agent}` worker in its own \
                     agent (`#agentownagent`; never another harness, never a native spawn), binds it \
                     like `queue start`, and feeds its final report to `queue report-complete`; then \
                     integrate that reported result as usual.",
                    head.item,
                    head.claim_command,
                    crate::stage_launch::launch_and_watch_guidance(
                        launch,
                        head.watch_command.as_deref()
                    ),
                ));
                continue;
            }
            let harness = head
                .agent
                .as_deref()
                .map(|agent| {
                    format!(" on the `{agent}` harness (`#stageagentharness`; never another)")
                })
                .unwrap_or_default();
            steps.push(format!(
                "Refill a free pool slot with queue item {:?}: run `{}`; after it succeeds spawn \
                 one background worker{harness} with the preamble from `{}`; then immediately run `{}` with \
                 the printed generation and the returned worker id.",
                head.item, head.claim_command, head.brief_command, head.start_command,
            ));
        }
        steps.extend(self.report_owed_steps());
        steps
    }

    /// Text for a command's output or a steering context. `None` when there
    /// is neither pool work nor a pool to report.
    pub fn render(&self) -> Option<String> {
        if self.pools.is_empty()
            && !self.is_actionable()
            && self.frozen.is_empty()
            && self.report_owed.is_empty()
            && self.launched.is_empty()
        {
            return None;
        }
        let mut out = format!(
            "[queue] subagent work pool (#subagentworkpool, trigger={}):",
            self.trigger.as_str()
        );
        for pool in &self.pools {
            let o = pool.occupancy;
            out.push_str(&format!(
                "\n  pool `{}`: size {} ({}), running {}, dispatching {}, unconfirmed {}, report-owed {}, frozen {}, free {}{}",
                pool.queue_id,
                o.size,
                o.source.as_str(),
                o.running,
                o.dispatching,
                o.unconfirmed,
                o.report_owed,
                o.frozen,
                o.free,
                stalled_count_suffix(&self.stalled),
            ));
        }
        for worker in &self.launched {
            out.push_str("\n  ");
            out.push_str(&worker.describe());
        }
        for worker in &self.frozen {
            out.push_str(&format!(
                "\n  frozen: {:?} (worker {}, generation {}): {}; its slot is free. This refill owns failed-continue recovery: follow the fresh claim / brief / start commands when the item is offered, and do not refresh or rebind this stopped generation",
                worker.item,
                worker.worker_id,
                worker.generation,
                worker.frozen.describe(),
            ));
        }
        if let Some(block) = &self.quota_refill_block {
            let on = block
                .harness
                .as_deref()
                .map(|harness| format!(" on {harness}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "\n  quota: next heads withheld ({}{on}): {}",
                crate::worker_quota::WORKER_QUOTA_EXHAUSTED_REASON,
                block.reason,
            ));
        }
        let steps = self.ordered_steps();
        if steps.is_empty() {
            if self.quota_refill_block.is_some() {
                out.push_str("\n  no refill head is offered while that harness is out of usage.");
                if self.waiting_for_slot > 0 {
                    out.push_str(&format!(
                        "\n  {} more head(s) stay held.",
                        self.waiting_for_slot
                    ));
                }
            } else if self.waiting_for_slot > 0 {
                out.push_str(&format!(
                    "\n  no free slot; {} head(s) wait. Refill on the next report-complete, release, lost, or frozen worker.",
                    self.waiting_for_slot
                ));
            } else {
                out.push_str("\n  no head waits for a slot.");
                // `#grokspawnnow`: that line is the free-slot offer, not the
                // queue tree. sdk-dev.md 2026-12-14 read it as the whole queue.
                // A quota refusal does not take this branch.
                out.push_str(GROK_SPAWN_NOW_NOTE);
            }
            out.push_str(REPORTED_CLOSEOUT_SAME_STEP_NOTE);
            return Some(out);
        }
        out.push_str(
            "\n  Do these NOW, in this order, in this turn (spawn and start every claimed head before integrating any reported result):",
        );
        out.push_str(GROK_SPAWN_NOW_NOTE);
        if !self.next_heads.is_empty() {
            // `#subagentworkpool`: an offered head has no claim, so no running
            // worker covers it (sdk-dev.md, 2026-11-23).
            out.push_str(
                "\n  No worker has claimed the offered heads below. A worker running on another row, or one you are waiting on in the background, does not cover them; claim and start them before any wait.",
            );
        }
        for (index, step) in steps.iter().enumerate() {
            out.push_str(&format!("\n  {}. {step}", index + 1));
        }
        if self.waiting_for_slot > 0 {
            out.push_str(&format!(
                "\n  {} more head(s) wait for a slot; the next trigger hands them out.",
                self.waiting_for_slot
            ));
        }
        out.push_str(REPORTED_CLOSEOUT_SAME_STEP_NOTE);
        Some(out)
    }
}

/// `, stalled N, dead M` for the pool status line, or empty
/// (`#subagentstallwatch`).
fn stalled_count_suffix(stalled: &[crate::worker_stall::StalledWorker]) -> String {
    use crate::worker_stall::WorkerProgress;
    let dead = stalled
        .iter()
        .filter(|entry| entry.progress == WorkerProgress::Dead)
        .count();
    let quiet = stalled.len() - dead;
    let mut out = String::new();
    if quiet > 0 {
        out.push_str(&format!(", stalled {quiet}"));
    }
    if dead > 0 {
        out.push_str(&format!(", dead {dead}"));
    }
    out
}

/// Refill text names `#reportedmidturn` so "before integrating" is not read as
/// holding every ready `☑️` until Stop.
const REPORTED_CLOSEOUT_SAME_STEP_NOTE: &str = "\n  A reported row that is already ready still closes in this same step, before the turn ends (`#reportedmidturn`). Refill does not hold it until Stop.";

/// `#dispatchnow`: every harness spawns listed heads in the turn that prints
/// their claim, brief, and start commands. A string literal so guidance can
/// `concat!` it. Must not contain `no head waits for a slot` or `queue claim`:
/// a quota refusal asserts both are absent.
#[macro_export]
macro_rules! dispatch_now_rule {
    () => {
        "Every harness (`#dispatchnow`). When `queue_subagent_dispatch` or the pool prints claim, brief, or start commands, spawn every listed head before answering (`#grokspawnnow`). Those commands are the next tool calls. Do not read the session document, do not consume a steering token, and do not explain or ponder first. A pool line that says no head is waiting does not cover nested Open leaves in `queue tree`. Claim each such leaf with its parent nest vector (`parent: leaf`), not the bare leaf tag such as `#address |> #adversarial | #push`. A claim rollback or a replica refusal is retried or reported for that one item and does not abandon the rest of the list. A stall or deliberation loop is a follow-up, not a reason to stop: if this turn is reading, briefing, or saying it will spawn without calling `spawn_subagent`, follow up in this same turn and spawn every listed head."
    };
}

/// Same text as [`dispatch_now_rule!`], with a trailing newline for banners
/// that append the next sentence.
pub const DISPATCH_NOW_RULE: &str = concat!(crate::dispatch_now_rule!(), "\n");

/// Coordinator prompt on every pool offer and on the idle "no head waits" line
/// (`#grokspawnnow`, `#dispatchnow`). A deliberation loop is not a stop.
/// Not attached to a quota refusal.
const GROK_SPAWN_NOW_NOTE: &str = concat!("\n  ", crate::dispatch_now_rule!());

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue_claim::{QueueWorkerBinding, QueueWorkerFreeze, claim_identity};

    fn nz(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    fn claim(item: &str, state: QueueClaimState, worker_started: Option<u64>) -> QueueClaim {
        QueueClaim {
            identity: claim_identity(item),
            item_text: item.to_string(),
            owner: format!("subagent:{item}"),
            generation: 1,
            state,
            lost_from: None,
            completion_recovered_after_loss: false,
            publication_state: None,
            native_spawn_pending: Some(false),
            worker: worker_started.map(|started_at_secs| QueueWorkerBinding {
                worker_id: format!("w-{item}"),
                started_at_secs,
            }),
            dispatch_policy: None,
            tracked_item_aliases: Vec::new(),
            claimed_at_secs: 0,
            expires_at_secs: 1_000_000,
            owner_session: None,
            anchor: None,
            followed_from: Vec::new(),
            followed_generation: 0,
            claim_time_row: None,
            stage: None,
            reported_at_secs: None,
            heartbeat_at_secs: None,
            frozen: None,
            parked: None,
            quota_block: None,
            lost_continue: None,
        }
    }

    #[test]
    fn default_pool_size_precedence_and_clamp() {
        let base = PoolSizeInputs::default();
        assert_eq!(
            default_pool_size(base),
            PoolSize {
                size: nz(8),
                source: PoolSizeSource::Fallback
            }
        );
        let cores = PoolSizeInputs {
            cores: Some(nz(32)),
            ..base
        };
        assert_eq!(default_pool_size(cores).size, nz(8));
        assert_eq!(default_pool_size(cores).source, PoolSizeSource::Cores);
        let big = PoolSizeInputs {
            cores: Some(nz(128)),
            ..base
        };
        assert_eq!(
            default_pool_size(big).size,
            nz(16),
            "clamped to the ceiling"
        );
        let small = PoolSizeInputs {
            cores: Some(nz(2)),
            ..base
        };
        assert_eq!(default_pool_size(small).size, nz(8), "clamped to the floor");
        let slots = PoolSizeInputs {
            build_slots: Some(nz(6)),
            ..cores
        };
        assert_eq!(
            default_pool_size(slots),
            PoolSize {
                size: nz(12),
                source: PoolSizeSource::BuildSlots
            },
            "the build gate seam outranks cores"
        );
        let over = PoolSizeInputs {
            override_size: Some(nz(3)),
            ..slots
        };
        assert_eq!(
            default_pool_size(over),
            PoolSize {
                size: nz(3),
                source: PoolSizeSource::Override
            },
            "an operator override is verbatim, never clamped"
        );
    }

    #[test]
    fn an_explicit_cap_is_the_pool_size() {
        let default = default_pool_size(PoolSizeInputs::default());
        assert_eq!(
            resolve_pool_size(QueueSubagentsCapacity::Limited(nz(3)), default),
            PoolSize {
                size: nz(3),
                source: PoolSizeSource::QueueCap
            }
        );
        assert_eq!(
            resolve_pool_size(QueueSubagentsCapacity::AllEligible, default),
            default
        );
    }

    #[test]
    fn only_recorded_stops_free_workers_while_dispatching_claims_hold_one() {
        let now = 10_000;
        let frozen_secs = 600;
        let live = claim("live", QueueClaimState::Running, Some(now - 10));
        let stale = claim("stale", QueueClaimState::Running, Some(now - 700));
        let mut beat = claim("beat", QueueClaimState::Running, Some(now - 700));
        beat.heartbeat_at_secs = Some(now - 5);
        let mut stopped = claim("stopped", QueueClaimState::Running, Some(now - 1));
        stopped.frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: now,
            reason: "ended without a result".to_string(),
            abandoned: false,
        });
        let dispatching = claim("dispatching", QueueClaimState::Claimed, None);
        let reported = claim("reported", QueueClaimState::Reported, Some(1));
        let lost = claim("lost", QueueClaimState::Lost, None);

        assert!(worker_frozen(&live, now, frozen_secs).is_none());
        assert!(
            worker_frozen(&stale, now, frozen_secs).is_none(),
            "heartbeat age is a reminder, not stop evidence"
        );
        assert!(
            worker_frozen(&beat, now, frozen_secs).is_none(),
            "a refresh is a heartbeat"
        );
        assert!(matches!(
            worker_frozen(&stopped, now, frozen_secs),
            Some(WorkerFrozen::HarnessReported { .. })
        ));
        assert!(worker_frozen(&dispatching, now, frozen_secs).is_none());

        let occupancy = pool_occupancy(
            PoolSize {
                size: nz(4),
                source: PoolSizeSource::QueueCap,
            },
            [
                &live,
                &stale,
                &beat,
                &stopped,
                &dispatching,
                &reported,
                &lost,
            ],
            now,
            frozen_secs,
        );
        assert_eq!(occupancy.running, 3, "{occupancy:?}");
        assert_eq!(occupancy.dispatching, 1, "{occupancy:?}");
        assert_eq!(occupancy.frozen, 1, "{occupancy:?}");
        assert_eq!(occupancy.free, 0, "{occupancy:?}");
        assert!(occupies_pool_slot(&dispatching, now, frozen_secs));
        assert!(occupies_pool_slot(&stale, now, frozen_secs));
        assert!(!occupies_pool_slot(&reported, now, frozen_secs));
    }

    #[test]
    fn refill_orders_unstarted_spawns_before_new_heads() {
        let refill = PoolRefill {
            launched: Vec::new(),
            stalled: Vec::new(),
            trigger: PoolRefillTrigger::ReportComplete,
            pools: Vec::new(),
            unstarted: vec![UnstartedDispatch {
                item: "do [#a]".to_string(),
                owner: "subagent:a".to_string(),
                generation: 2,
                claimed_for_secs: 400,
                brief_command: "agent-doc queue brief f --item a".to_string(),
                start_command: "agent-doc queue start f --item a --generation 2".to_string(),
                release_command: "agent-doc queue release f --item a --requeue".to_string(),
                launch_command: None,
                watch_command: None,
            }],
            refresh_due: vec![RefreshDue {
                item: "do [#r]".to_string(),
                owner: "subagent:r".to_string(),
                generation: 1,
                worker_id: "w".to_string(),
                last_heartbeat_secs: 0,
                heartbeat_age_secs: 3700,
                overdue_secs: 100,
                expired: false,
                refresh_command: "agent-doc queue claim f --item r --refresh".to_string(),
                freeze_command: "agent-doc queue freeze f --item r".to_string(),
            }],
            frozen: vec![FrozenWorker {
                item: "do [#stopped]".to_string(),
                owner: "subagent:stopped".to_string(),
                generation: 4,
                worker_id: "worker-stopped".to_string(),
                frozen: WorkerFrozen::HarnessReported {
                    frozen_at_secs: 400,
                    reason: "wrapper ended".to_string(),
                },
            }],
            report_owed: Vec::new(),
            quota_refill_block: None,
            next_heads: vec![RefillHead {
                item: "do [#b]".to_string(),
                claim_command: "agent-doc queue claim f --item b".to_string(),
                brief_command: "agent-doc queue brief f --item b".to_string(),
                start_command: "agent-doc queue start f --item b".to_string(),
                agent: Some("codex".to_string()),
                launch_command: None,
                watch_command: None,
            }],
            waiting_for_slot: 3,
        };
        let steps = refill.ordered_steps();
        assert_eq!(steps.len(), 3);
        assert!(steps[0].starts_with("URGENT"), "{steps:?}");
        assert!(steps[1].starts_with("Heartbeat due"), "{steps:?}");
        assert!(steps[2].contains("on the `codex` harness"), "{steps:?}");
        assert!(steps[1].contains("proof of life"), "{steps:?}");
        assert!(steps[0].contains("queue start f --item a --generation 2"));
        assert!(steps[2].contains("queue claim f --item b"));
        let text = refill.render().unwrap();
        assert!(text.contains("trigger=report_complete"), "{text}");
        assert!(
            text.contains("This refill owns failed-continue recovery"),
            "{text}"
        );
        assert!(
            text.contains("follow the fresh claim / brief / start commands"),
            "{text}"
        );
        assert!(
            text.contains("do not refresh or rebind this stopped generation"),
            "{text}"
        );
        assert!(!text.contains(concat!(
            "queue claim --refresh` with this owner and generation revives",
            " a transcript resume"
        )));
        assert!(
            text.contains("before integrating any reported result"),
            "{text}"
        );
        assert!(text.contains("#reportedmidturn"), "{text}");
        assert!(text.contains("3 more head(s) wait"), "{text}");
    }

    /// `#finishedheadrefill`: the subagent-end hook froze a worker that
    /// finished, before the coordinator ran `queue report-complete`. Its head
    /// is report-owed: it keeps its slot (never counted free, so the pool
    /// line no longer reads `running 0 ... frozen 0` for it), owes no
    /// heartbeat, and is not frozen. A stop with no captured hand-back stays
    /// frozen and frees its slot.
    #[test]
    fn a_finished_worker_awaiting_its_report_holds_its_slot() {
        let now = 10_000;
        let frozen_secs = 600;
        let mut finished = claim("finished", QueueClaimState::Running, Some(now - 30));
        finished.frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: now - 5,
            reason: crate::queue_claim::subagent_end_freeze_reason(Some(
                "**Summary** done. **What changed** commit abc.",
            )),
            abandoned: false,
        });
        let mut no_hand_back = claim("crashed", QueueClaimState::Running, Some(now - 30));
        no_hand_back.frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: now - 5,
            reason: crate::queue_claim::subagent_end_freeze_reason(None),
            abandoned: false,
        });
        assert_eq!(
            classify_attempt(&finished, now, frozen_secs),
            AttemptSlot::ReportOwed
        );
        assert!(occupies_pool_slot(&finished, now, frozen_secs));
        assert!(!heartbeat_due(&finished, now, frozen_secs));
        assert!(worker_frozen(&finished, now, frozen_secs).is_none());
        // Long after the frozen bound, it is still owed a report.
        assert_eq!(
            classify_attempt(&finished, now + 100_000, frozen_secs),
            AttemptSlot::ReportOwed
        );
        let mut lost = finished.clone();
        lost.mark_lost();
        assert_eq!(
            classify_attempt(&lost, now, frozen_secs),
            AttemptSlot::ReportOwed
        );
        assert!(matches!(
            classify_attempt(&no_hand_back, now, frozen_secs),
            AttemptSlot::Free | AttemptSlot::Frozen(_)
        ));

        let occupancy = pool_occupancy(
            PoolSize {
                size: nz(2),
                source: PoolSizeSource::QueueCap,
            },
            [&finished, &no_hand_back],
            now,
            frozen_secs,
        );
        assert_eq!(occupancy.report_owed, 1, "{occupancy:?}");
        assert_eq!(occupancy.running, 0, "{occupancy:?}");
        assert_eq!(occupancy.free, 1, "{occupancy:?}");

        let mut reported = finished.clone();
        reported.state = QueueClaimState::Reported;
        assert_eq!(
            classify_attempt(&reported, now, frozen_secs),
            AttemptSlot::Free
        );
    }

    /// `#finishedheadrefill`: the refill tells the coordinator to report the
    /// finished worker for its exact generation, never to claim it again.
    #[test]
    fn a_report_owed_refill_says_report_complete_not_claim() {
        let refill = PoolRefill {
            launched: Vec::new(),
            stalled: Vec::new(),
            trigger: PoolRefillTrigger::Plan,
            pools: vec![PoolStatus {
                queue_id: "main".to_string(),
                occupancy: PoolOccupancy {
                    size: 8,
                    source: PoolSizeSource::QueueCap,
                    running: 2,
                    dispatching: 0,
                    unconfirmed: 0,
                    frozen: 0,
                    report_owed: 1,
                    free: 5,
                },
            }],
            unstarted: Vec::new(),
            refresh_due: Vec::new(),
            frozen: Vec::new(),
            report_owed: vec![ReportOwedWorker {
                item: "do [#done]".to_string(),
                owner: "subagent:done".to_string(),
                generation: 1,
                worker_id: "worker-done".to_string(),
                hand_back_excerpt: "**Summary** done.".to_string(),
                report_command:
                    "agent-doc queue report-complete f --item 'done' --generation 1 --response '<complete worker hand-back>'"
                        .to_string(),
                release_command: "agent-doc queue release f --item 'done' --generation 1 --requeue"
                    .to_string(),
                continue_owed: None,
            }],
            next_heads: Vec::new(),
            quota_refill_block: None,
            waiting_for_slot: 0,
        };
        assert!(refill.is_actionable());
        assert!(
            refill.running_turn_refill().is_none(),
            "a report is not dispatch debt for a hookless paste"
        );
        let steps = refill.ordered_steps();
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert!(
            steps[0].starts_with("Report the finished worker"),
            "{steps:?}"
        );
        assert!(
            steps[0].contains("queue report-complete f --item 'done' --generation 1"),
            "{steps:?}"
        );
        assert!(steps[0].contains("Never run `queue claim`"), "{steps:?}");
        let text = refill.render().unwrap();
        assert!(text.contains("report-owed 1"), "{text}");
        assert!(!text.contains("Refill a free pool slot"), "{text}");
    }

    /// `#interimhandback` (haiven-dev `subagent:adv929#1`, 2026-11-23): a
    /// worker that ended on "I'm waiting for that" is not finished. The refill
    /// names the exact continue of that worker during the running turn, or the
    /// restart from its worktree and branch once its coordinator is gone, and
    /// never asks for a report of the note.
    #[test]
    fn an_interim_hand_back_refill_continues_the_same_worker_during_the_turn() {
        let entry = |reachable| {
            ReportOwedWorker {
            item: "#adversarial-pr".to_string(),
            owner: "subagent:adv929".to_string(),
            generation: 1,
            worker_id: "a13b608bbd1400b23".to_string(),
            hand_back_excerpt: "After they land it will finish the fix and return its full result. I'm waiting for that.".to_string(),
            report_command: "agent-doc queue report-complete f --item 'adv' --generation 1 --response '<complete worker hand-back>'".to_string(),
            release_command: "agent-doc queue release f --item 'adv' --generation 1 --requeue".to_string(),
            continue_owed: Some(ContinueOwed {
                worker_reachable: reachable,
                refresh_command: "agent-doc queue claim f --item 'adv' --owner 'subagent:adv929' --refresh --generation 1".to_string(),
                lineage_command: "agent-doc queue lineage f --item 'adv' --generation 1 --verbose".to_string(),
            }),
        }
        };
        let refill = |reachable| PoolRefill {
            launched: Vec::new(),
            stalled: Vec::new(),
            trigger: PoolRefillTrigger::Plan,
            pools: Vec::new(),
            unstarted: Vec::new(),
            refresh_due: Vec::new(),
            frozen: Vec::new(),
            report_owed: vec![entry(reachable)],
            next_heads: Vec::new(),
            quota_refill_block: None,
            waiting_for_slot: 0,
        };

        let live = refill(true);
        assert!(live.is_actionable());
        let steps = live.ordered_steps();
        assert_eq!(steps.len(), 1, "{steps:?}");
        let step = &steps[0];
        assert!(
            step.contains("`SendMessage` to `a13b608bbd1400b23`"),
            "{step}"
        );
        assert!(step.contains("--refresh --generation 1"), "{step}");
        assert!(step.contains("I'm waiting for that."), "{step}");
        assert!(
            step.contains("Never `queue report-complete` this note"),
            "{step}"
        );
        assert!(!step.starts_with("Report the finished worker"), "{step}");
        let paste = live
            .running_turn_refill()
            .expect("a continue owed is pasted into the running turn");
        assert!(paste.text.contains("SendMessage"), "{}", paste.text);
        assert_ne!(
            paste.fingerprint,
            PoolRefill {
                launched: Vec::new(),
                stalled: Vec::new(),
                report_owed: Vec::new(),
                ..live.clone()
            }
            .dispatch_fingerprint(),
            "the continue debt is part of the paste identity"
        );

        let gone = refill(false).ordered_steps();
        assert_eq!(gone.len(), 1, "{gone:?}");
        assert!(gone[0].contains("cannot be continued"), "{}", gone[0]);
        assert!(gone[0].contains("--generation 1 --requeue"), "{}", gone[0]);
        assert!(gone[0].contains("--generation 1 --verbose"), "{}", gone[0]);
        assert!(gone[0].contains("worktree and branch"), "{}", gone[0]);
        assert!(!gone[0].contains("SendMessage"), "{}", gone[0]);
    }

    /// `#poolquotarefillgate`: a refusal is the report, not an empty pool.
    #[test]
    fn a_quota_refusal_names_the_reason_and_offers_no_head() {
        let refill = PoolRefill {
            launched: Vec::new(),
            stalled: Vec::new(),
            trigger: PoolRefillTrigger::ReportComplete,
            pools: Vec::new(),
            unstarted: Vec::new(),
            refresh_due: Vec::new(),
            frozen: Vec::new(),
            report_owed: Vec::new(),
            next_heads: Vec::new(),
            quota_refill_block: Some(QuotaRefillBlock {
                harness: Some("claude-code".to_string()),
                reason: "do not start another worker on claude-code".to_string(),
            }),
            waiting_for_slot: 2,
        };
        assert!(refill.is_actionable());
        let text = refill.render().unwrap();
        assert!(
            text.contains("next heads withheld (worker_quota_exhausted on claude-code)"),
            "{text}"
        );
        assert!(
            text.contains("do not start another worker on claude-code"),
            "{text}"
        );
        assert!(text.contains("no refill head is offered"), "{text}");
        assert!(text.contains("2 more head(s) stay held"), "{text}");
        assert!(!text.contains("no head waits for a slot"), "{text}");
        assert!(
            !text.contains("spawn every listed head before answering"),
            "a quota refusal offers no head to spawn: {text}"
        );
        assert!(!text.contains("queue claim"), "{text}");
    }

    fn idle_pool() -> PoolRefill {
        PoolRefill {
            launched: Vec::new(),
            stalled: Vec::new(),
            trigger: PoolRefillTrigger::Plan,
            pools: vec![PoolStatus {
                queue_id: "main".to_string(),
                occupancy: PoolOccupancy {
                    size: 8,
                    source: PoolSizeSource::QueueCap,
                    running: 0,
                    dispatching: 0,
                    unconfirmed: 0,
                    frozen: 0,
                    report_owed: 0,
                    free: 8,
                },
            }],
            unstarted: Vec::new(),
            refresh_due: Vec::new(),
            frozen: Vec::new(),
            report_owed: Vec::new(),
            next_heads: Vec::new(),
            quota_refill_block: None,
            waiting_for_slot: 0,
        }
    }

    /// `#grokspawnnow` (haiven-dev sdk-dev.md, 2026-12-14): "no head waits" is
    /// not the queue tree, and a printed claim/brief/start list is spawned
    /// before the turn answers. One rollback does not drop the rest.
    #[test]
    fn an_idle_pool_line_does_not_cover_nested_open_leaves() {
        let text = idle_pool().render().unwrap();
        assert!(text.contains("no head waits for a slot."), "{text}");
        assert!(text.contains("Every harness (`#dispatchnow`)"), "{text}");
        assert!(text.contains("do not consume a steering token"), "{text}");
        assert!(!DISPATCH_NOW_RULE.contains("no head waits for a slot"));
        assert!(!DISPATCH_NOW_RULE.contains("queue claim"));
        assert!(text.contains("does not cover nested Open leaves"), "{text}");
        assert!(
            text.contains("parent nest vector (`parent: leaf`)"),
            "{text}"
        );
        assert!(text.contains("#address |> #adversarial | #push"), "{text}");
        assert!(
            text.contains("does not abandon the rest of the list"),
            "{text}"
        );
        assert!(
            text.contains("A stall or deliberation loop is a follow-up, not a reason to stop"),
            "{text}"
        );
    }

    #[test]
    fn a_printed_refill_says_to_spawn_every_listed_head_before_answering() {
        let mut refill = idle_pool();
        refill.next_heads.push(RefillHead {
            item: "https://github.com/haiven-dev/haiven-docs/pull/137: #address |> #adversarial | #push".to_string(),
            claim_command: "agent-doc queue claim f --item 'parent: leaf'".to_string(),
            brief_command: "agent-doc queue brief f --item 'parent: leaf'".to_string(),
            start_command: "agent-doc queue start f --item 'parent: leaf'".to_string(),
            agent: None,
            launch_command: None,
            watch_command: None,
        });
        let text = refill.render().unwrap();
        assert!(text.contains("Do these NOW"), "{text}");
        assert!(
            text.contains("spawn every listed head before answering"),
            "{text}"
        );
        assert!(
            text.contains("Those commands are the next tool calls"),
            "{text}"
        );
        assert!(
            text.contains("A stall or deliberation loop is a follow-up, not a reason to stop"),
            "{text}"
        );
        assert!(text.contains("Refill a free pool slot"), "{text}");
    }

    /// Expiry and heartbeat age are not evidence the worker stopped: a bound
    /// attempt keeps its state and slot for arbitrarily long work.
    #[test]
    fn a_long_running_attempt_has_no_runtime_timeout() {
        let frozen_secs = 1_000;
        let mut claim = claim("worker", QueueClaimState::Running, Some(100));
        claim.expires_at_secs = 500;
        let expired_at = 600;
        assert_eq!(
            classify_attempt(&claim, expired_at, frozen_secs),
            AttemptSlot::Running
        );
        assert_eq!(
            classify_attempt(&claim, u64::MAX, frozen_secs),
            AttemptSlot::Running
        );
        claim.mark_lost();
        assert_eq!(
            classify_attempt(&claim, expired_at, frozen_secs),
            AttemptSlot::Unconfirmed
        );
        assert!(occupies_pool_slot(&claim, expired_at, frozen_secs));
        assert!(heartbeat_due(&claim, expired_at, frozen_secs));
        assert_eq!(
            classify_attempt(&claim, u64::MAX, frozen_secs),
            AttemptSlot::Unconfirmed
        );
        claim.frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: 600,
            reason: crate::queue_claim::ABANDONED_REQUEUE_REASON.to_string(),
            abandoned: true,
        });
        assert_eq!(
            classify_attempt(&claim, expired_at, frozen_secs),
            AttemptSlot::Free
        );
        claim.frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: 600,
            reason: "ended without a result".to_string(),
            abandoned: false,
        });
        assert!(
            matches!(
                classify_attempt(&claim, expired_at, frozen_secs),
                AttemptSlot::Frozen(WorkerFrozen::HarnessReported { .. })
            ),
            "a harness freeze stays frozen after the TTL"
        );
        assert!(!occupies_pool_slot(&claim, expired_at, frozen_secs));
        assert!(claim.blocks_dispatch(expired_at));
    }

    /// A heartbeat falls due halfway through the claim window, not at expiry.
    #[test]
    fn a_heartbeat_falls_due_well_before_expiry() {
        let mut claim = claim("worker", QueueClaimState::Running, Some(1_000));
        claim.expires_at_secs = 8_200;
        assert!(!heartbeat_due(&claim, 4_599, u64::MAX));
        assert!(heartbeat_due(&claim, 4_600, u64::MAX));
        claim.heartbeat_at_secs = Some(4_600);
        claim.expires_at_secs = 11_800;
        assert!(
            !heartbeat_due(&claim, 4_601, u64::MAX),
            "a refresh restarts the window"
        );
    }

    fn due(item: &str, overdue_secs: u64, expired: bool) -> RefreshDue {
        RefreshDue {
            item: item.to_string(),
            owner: format!("subagent:{item}"),
            generation: 1,
            worker_id: format!("w-{item}"),
            last_heartbeat_secs: 100,
            heartbeat_age_secs: 3_600 + overdue_secs,
            overdue_secs,
            expired,
            refresh_command: String::new(),
            freeze_command: String::new(),
        }
    }

    /// `#poolidleheartbeat`: workers spawned minutes apart coalesce into one
    /// wake, the oldest one sets the deadline, and expiry never waits.
    #[test]
    fn a_heartbeat_wake_holds_for_its_siblings_until_the_oldest_is_past_the_window() {
        assert_eq!(pool_heartbeat_wake(&[]), None);
        let just_due = [due("a", 0, false), due("b", 60, false)];
        assert_eq!(pool_heartbeat_wake(&just_due), None);

        let oldest_past = [
            due("a", POOL_HEARTBEAT_WAKE_COALESCE_SECS, false),
            due("b", 60, false),
        ];
        let wake = pool_heartbeat_wake(&oldest_past).expect("the batch wakes");
        assert_eq!((wake.due, wake.expired), (2, 0));

        let expired = pool_heartbeat_wake(&[due("a", 0, true)]).expect("expiry never waits");
        assert_eq!((expired.due, expired.expired), (1, 1));
    }

    /// `#stageagentharness`: a head or unstarted claim on a harness the
    /// coordinator cannot spawn natively is launched, never spawned natively.
    #[test]
    fn a_cross_vendor_head_is_launched_not_spawned() {
        let launch =
            "agent-doc queue launch f --item b --owner subagent:<label> --generation <generation>";
        let refill = PoolRefill {
            launched: Vec::new(),
            stalled: Vec::new(),
            trigger: PoolRefillTrigger::ReportComplete,
            pools: Vec::new(),
            unstarted: vec![UnstartedDispatch {
                item: "do [#a]".to_string(),
                owner: "subagent:a".to_string(),
                generation: 2,
                claimed_for_secs: 400,
                brief_command: "agent-doc queue brief f --item a".to_string(),
                start_command: "agent-doc queue start f --item a --generation 2".to_string(),
                release_command: "agent-doc queue release f --item a --requeue".to_string(),
                launch_command: Some(
                    "agent-doc queue launch f --item a --owner subagent:a --generation 2"
                        .to_string(),
                ),
                watch_command: None,
            }],
            refresh_due: Vec::new(),
            frozen: Vec::new(),
            report_owed: Vec::new(),
            quota_refill_block: None,
            next_heads: vec![RefillHead {
                item: "do [#b]".to_string(),
                claim_command: "agent-doc queue claim f --item b".to_string(),
                brief_command: "agent-doc queue brief f --item b".to_string(),
                start_command: "agent-doc queue start f --item b".to_string(),
                agent: Some("codex".to_string()),
                launch_command: Some(launch.to_string()),
                watch_command: Some("agent-doc queue watch f --item b".to_string()),
            }],
            waiting_for_slot: 0,
        };
        let steps = refill.ordered_steps();
        assert_eq!(steps.len(), 2, "{steps:?}");
        assert!(steps[0].contains("queue launch f --item a --owner subagent:a --generation 2"));
        assert!(steps[0].contains("never spawn it natively"), "{steps:?}");
        assert!(!steps[0].contains("queue start"), "{steps:?}");
        assert!(steps[1].contains("queue claim f --item b"), "{steps:?}");
        assert!(steps[1].contains(launch), "{steps:?}");
        assert!(steps[1].contains("headless `codex` worker"), "{steps:?}");
        // `#agentownagent`: the head's watch goes under a monitor.
        assert!(
            steps[1].contains("attach `agent-doc queue watch f --item b` to `Monitor`"),
            "{steps:?}"
        );
        assert!(steps[1].contains("run_in_background"), "{steps:?}");
        assert!(!steps[1].contains("queue start f --item b"), "{steps:?}");
        assert!(!steps[1].contains("preamble from"), "{steps:?}");
    }

    /// `#agentownagent`: a launched worker is listed like a native subagent;
    /// a dead launcher with no recorded exit is stopped, never alive, and
    /// owes the freeze that frees its row.
    #[test]
    fn launched_workers_are_listed_and_a_dead_launcher_is_stopped() {
        let worker = |pid_alive: bool| LaunchedWorker {
            item: "do [#a]".to_string(),
            owner: "subagent:a".to_string(),
            generation: 3,
            harness: "codex".to_string(),
            worker_id: "queue-launch:codex:77".to_string(),
            pid: 77,
            pid_alive,
            last_event_age_secs: Some(12),
            current_step: Some("run: cargo test".to_string()),
            exit: None,
            watch_command: "agent-doc queue watch f --item a".to_string(),
            freeze_command: "agent-doc queue freeze f --item a --generation 3 --reason x"
                .to_string(),
        };
        let refill = |launched: Vec<LaunchedWorker>| PoolRefill {
            launched,
            stalled: Vec::new(),
            trigger: PoolRefillTrigger::Plan,
            pools: Vec::new(),
            unstarted: Vec::new(),
            refresh_due: Vec::new(),
            frozen: Vec::new(),
            report_owed: Vec::new(),
            quota_refill_block: None,
            next_heads: Vec::new(),
            waiting_for_slot: 0,
        };
        let alive = refill(vec![worker(true)]);
        assert!(!alive.is_actionable());
        let text = alive.render().expect("a launched worker is pool status");
        assert!(
            text.contains("launched: \"do [#a]\" (codex worker queue-launch:codex:77, generation 3): pid 77 alive, last event 12s ago, step: run: cargo test; watch: `agent-doc queue watch f --item a`"),
            "{text}"
        );
        let dead = refill(vec![worker(false)]);
        assert!(dead.is_actionable());
        let text = dead.render().unwrap();
        assert!(text.contains("STOPPED, launcher pid 77 is gone"), "{text}");
        assert!(!text.contains("pid 77 alive"), "{text}");
        let steps = dead.ordered_steps();
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert!(
            steps[0].contains("queue freeze f --item a --generation 3"),
            "{steps:?}"
        );
        // A recorded exit is not a stop, even after the launcher is gone.
        let mut exited = worker(false);
        exited.exit = Some(crate::launch_journal::LaunchExitClass::Reported);
        assert!(!exited.stopped());
        assert!(refill(vec![exited]).ordered_steps().is_empty());
    }

    fn refill_head(item: &str) -> RefillHead {
        RefillHead {
            item: item.to_string(),
            claim_command: String::new(),
            brief_command: String::new(),
            start_command: String::new(),
            agent: None,
            launch_command: None,
            watch_command: None,
        }
    }

    /// `#poolidleheartbeat`: a settled head no running turn will dispatch wakes
    /// an idle coordinator without waiting for a heartbeat or the coalesce
    /// window, once per distinct set of heads.
    #[test]
    fn a_dispatchable_head_wakes_an_idle_coordinator_once_per_head_set() {
        assert_eq!(pool_idle_wake(&[], &[], &[]), None);
        let head = "https://github.com/example/repo/pull/1: #address | #push";
        let wake = pool_idle_wake(&[], &[], &[refill_head(head)]).expect("the head wakes");
        assert_eq!(
            (wake.due, wake.expired, wake.stalled, wake.dispatchable),
            (0, 0, 0, 1)
        );
        // A heartbeat still inside its coalesce window rides along.
        let with_due = pool_idle_wake(&[due("a", 0, false)], &[], &[refill_head(head)])
            .expect("the head still wakes");
        assert_eq!((with_due.due, with_due.dispatchable), (1, 1));
        assert_eq!(
            wake.fingerprint,
            pool_idle_wake(&[], &[], &[refill_head(head)])
                .unwrap()
                .fingerprint,
            "an unchanged head set is the same wake"
        );
        let two =
            pool_idle_wake(&[], &[], &[refill_head(head), refill_head("fix the build")]).unwrap();
        assert_ne!(
            wake.fingerprint, two.fingerprint,
            "a new head is a new wake"
        );
        assert_eq!(
            pool_liveness_wake(&[], &[]),
            None,
            "the liveness-only wake is unchanged"
        );
    }

    /// One wake per distinct due set: order is not identity, a refresh and an
    /// expiry are.
    #[test]
    fn a_heartbeat_wake_fingerprint_follows_the_due_set() {
        let aged = POOL_HEARTBEAT_WAKE_COALESCE_SECS;
        let fingerprint =
            |entries: &[RefreshDue]| pool_heartbeat_wake(entries).unwrap().fingerprint;
        let base = fingerprint(&[due("a", aged, false), due("b", aged, false)]);
        assert_eq!(
            base,
            fingerprint(&[due("b", aged + 60, false), due("a", aged + 60, false)]),
            "a later tick over the same set is the same wake"
        );
        assert_ne!(
            base,
            fingerprint(&[due("a", aged, false)]),
            "a partial refresh"
        );
        assert_ne!(
            base,
            fingerprint(&[due("a", aged, true), due("b", aged, false)]),
            "an expiry"
        );
        let mut refreshed = due("a", aged, false);
        refreshed.last_heartbeat_secs = 3_700;
        assert_ne!(
            base,
            fingerprint(&[refreshed, due("b", aged, false)]),
            "a refresh"
        );
    }

    #[test]
    fn overdue_counts_from_half_the_claim_window() {
        let mut running = claim("do [#a]", QueueClaimState::Running, Some(1_000));
        running.expires_at_secs = 8_200;
        assert_eq!(heartbeat_overdue_secs(&running, 4_599), 0);
        assert_eq!(heartbeat_overdue_secs(&running, 4_600), 0);
        assert_eq!(heartbeat_overdue_secs(&running, 4_900), 300);
        assert!(heartbeat_due(&running, 4_600, DEFAULT_WORKER_FROZEN_SECS));
    }

    /// The ledger gate may only ever say "maybe": a worker the exact projection
    /// calls due must pass it, frozen-stale workers included.
    #[test]
    fn the_ledger_gate_never_hides_a_due_heartbeat() {
        let mut running = claim("do [#a]", QueueClaimState::Running, Some(1_000));
        running.expires_at_secs = 8_200;
        let claims = [running];
        assert!(!heartbeat_may_be_due(&claims, 4_599));
        for now in [4_600, 8_200, 8_201, 1_000_000] {
            assert!(heartbeat_may_be_due(&claims, now), "{now}");
        }
        let unbound = [claim("do [#b]", QueueClaimState::Claimed, None)];
        assert!(!heartbeat_may_be_due(&unbound, 1_000_000));
    }
}
