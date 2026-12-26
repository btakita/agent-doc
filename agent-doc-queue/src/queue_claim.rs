//! Pure queue-item claim policy (`#queueclaim`).
//!
//! A queue head reserved for a worker outside the in-session loop — a
//! background subagent under a `#subagents` preset, for example — is
//! **claimed** and therefore not drainable by the in-session loop. A claim is
//! dispatch intent, not evidence that a worker is running. After a successful
//! harness spawn, `queue start` binds that claim generation to the concrete
//! worker identity and advances it to `Running`. Without a claim, the Stop hook saw the dispatched
//! head as the next "drainable head" and forced a `/loop` re-entry while the
//! parent turn was only waiting on its subagents. The re-entry then either
//! churned a no-op cycle or consumed the queue item before the work landed.
//! Observed 2026-10-02 on tasks/agent-doc/agent-doc-bugs.md (`#gh-fix` heads
//! for GH #109/#110/#111 dispatched to subagents).
//!
//! # Identity
//!
//! A claim keys on [`queue_prompt_stable_identity`], the queue head's **work
//! identity** that dispatch, mid-turn steering, drainability and preflight
//! selection share (`#claimdispatchidentity`): `#id` for id-backed heads,
//! otherwise the normalized text left after lifecycle markers (`🚧`, `⏭️`,
//! pins) and leading intent/preset tags (`#subagents`, `#subagent:`,
//! `#gh-fix`) are stripped. So `🚧 do [#a]`, `#subagents do [#a]` and `[#a]`
//! are one claim, and an operator edit of a claimed
//! `#subagents: <url>` into `#subagents: #gh-fix <url>` keeps its claim
//! instead of re-appearing as new, unclaimed dispatch work.
//!
//! # Line binding (`#claimfollowedit`)
//!
//! The identity names the work, but a claim is bound to the queue LINE that
//! carries it. Each claim stores a [`ClaimAnchor`] (the queue's heads and the
//! claimed line indexes), and [`QueueClaimLedger::follow_edits`] aligns it
//! with the live heads by the edit rule mid-turn steering reports
//! ([`crate::queue_head_alignment`]). An edit of a claimed row (the same
//! tracked id with rewritten prose, a corrected URL, an appended note,
//! reworded text) carries the claim to the edited line, and steering forwards
//! that edit to the claim's owner. A different row added in the claimed row's
//! slot is not an edit (`#krwr`): the claim stays on the deleted row, closes,
//! and steering cancels its owner. Observed 2026-10-15 on
//! agent-doc-bugs.md: the operator corrected `…/agent-foc/issues/272` to
//! `…/agent-doc/issues/272`; the text-keyed claim matched nothing, was pruned
//! at closeout, and the edited line was offered to a second worker. A claimed
//! line deleted while a similar one is added elsewhere is still distinct and
//! does not inherit the claim. The narrow cross-hunk exception is an id-backed
//! mirror replaced by the exact tracked item prose captured with the claim
//! (`#claimtrackedalias`).
//!
//! # Lifetime
//!
//! A claim ends on whichever comes first:
//!
//! * **closure** — the item is no longer a live head in the queue, even after
//!   following edits of its line (it was answered and struck, reaped, or
//!   deleted by the operator). A claim on an
//!   item that no longer exists is meaningless, so it is ignored on read and
//!   pruned at closeout reconciliation;
//! * **explicit release** — `agent-doc queue release` when the worker reports
//!   back, so the in-session loop can take the item again and close it;
//! * **pre-start expiry** — a TTL ([`DEFAULT_QUEUE_CLAIM_TTL_SECS`],
//!   overridable per claim) ends only an unbound `Claimed` reservation. Once
//!   `queue start` binds the worker, elapsed time and heartbeat age never end
//!   tracking. `queue claim --refresh` ([`QueueClaimLedger::refresh`]) records
//!   proof of life and advances the reminder window, but is not required to
//!   prevent loss. A bound attempt ends only on an authoritative report,
//!   explicit release/requeue, recorded harness stop, quota evidence, or row
//!   closure. A low-level frozen entry retains its generation only until
//!   recovery; the public `queue freeze` command immediately runs
//!   failed-continue recovery and directs a fresh generation.
//!
//! # Owner session liveness (`#claimownerliveness`)
//!
//! A claim also records the **coordinator session** that made it
//! ([`ClaimOwnerSession`]: harness session id, tmux pane, harness pid), read
//! from the claiming process's environment. A background subagent has no
//! observable heartbeat, but the coordinator session that dispatched it does.
//! Observed 2026-10-11 on haiven-dev `tasks/sdk.md`: `#cligenport` was claimed
//! by a subagent dispatched before the coordinator `/clear`ed; the subagent
//! finished a different item and never started this one, yet for the rest of
//! the 2h TTL preflight told the post-`/clear` coordinator the work was "in
//! flight elsewhere ... do NOT release", and the coordinator reported a
//! subagent it had no record of as running.
//!
//! [`owner_session_liveness`] judges a claim against what the caller can see:
//!
//! * the recorded harness **pid exited** — the coordinator process is gone;
//! * the document's supervisor proved a new Claude conversation start in the
//!   claim's pane (`/clear` or startup), after the claim bound to its owner;
//! * otherwise the owner session is **live**, or **unrecorded** (a claim made
//!   outside a harness, or before this field existed) and judged as before.
//!
//! An ended owner session does NOT release the claim. A subagent spawned
//! before `/clear` can legitimately outlive it and report back (that happened
//! in the same coordinator session that hit the stale claim), so the claim
//! keeps holding the head out of inline drainage until an explicit lifecycle
//! event ends it. What changes is
//! what agent-doc asserts: the claim is reported as `owner_session_ended` —
//! unverifiable, not "in flight" — with the two concrete exits for the new
//! coordinator: for an already-started worker, **adopt** it (`queue claim
//! --refresh` under the same `--owner` rebinds the claim to the caller's
//! session, for a subagent it still hears from); for an unstarted claim, run
//! `queue start` with the worker identity returned by the successful spawn; or
//! **release** it (`queue release`, so the head is dispatched again).
//!
//! `#markdrift`: the visible `🚧` follows that assertion. An ended owner
//! session, or a recorded freeze with no hand-back, paints `⚠️` while the
//! ledger stays `Running`, so the head is not redispatched and a `🚧` scan
//! does not count the worker. A freeze that recorded the worker's hand-back
//! paints `☑️` (`#reportowedmarker`): the process has ended, the claim stays
//! `Running`, and dispatch stays blocked until `queue report-complete`. A
//! live or unrecorded owner keeps `🚧`. Heartbeat age does not clear it.
//! Adopt restores a live owner, and the next projection restores `🚧`.
//!
//! This module is pure: no clock, no storage. The caller supplies `now`.

use std::collections::{HashMap, HashSet};

use agent_doc_element_queue::{
    QueueItemIdentity, QueueReportState, queue_prompt_stable_id, queue_prompt_stable_identity,
    strip_queue_prompt_stable_id_annotation,
};
use serde::{Deserialize, Serialize};

/// Default claim TTL: two hours. Long enough for a background subagent to fix
/// and verify one issue; short enough that a crashed one strands the queue for
/// a bounded, visible interval rather than indefinitely.
pub const DEFAULT_QUEUE_CLAIM_TTL_SECS: u64 = 2 * 60 * 60;

/// One durable claim on a queue item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueClaim {
    pub identity: QueueItemIdentity,
    /// The item text as given when claimed, for diagnostics.
    pub item_text: String,
    /// Who holds the claim, e.g. `subagent:gh109`.
    pub owner: String,
    /// Monotonic attempt generation for this queue-item identity. Zero denotes
    /// a legacy pre-generation claim and is accepted only by legacy-unfenced
    /// transitions during rolling upgrades.
    #[serde(default)]
    pub generation: u64,
    /// Typed lifecycle for this exact `(identity, owner, generation)` attempt.
    #[serde(default)]
    pub state: QueueClaimState,
    /// Lifecycle phase immediately preceding `Lost`. New transitions persist
    /// it so loss remains an additive boundary instead of erasing whether the
    /// attempt was claimed, running, or already reported. Legacy records omit
    /// it and fall back to their durable worker binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lost_from: Option<QueueClaimState>,
    /// Exact, generation-fenced completion evidence was recovered only after
    /// this attempt had already entered `Lost`. The attempt is now reportable
    /// and closeable, while this bit preserves the loss boundary for a
    /// lossless visible `lost + completed outbox` projection.
    #[serde(default, skip_serializing_if = "is_false")]
    pub completion_recovered_after_loss: bool,
    /// Explicit local/published state supplied by the worker when reporting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication_state: Option<QueueReportState>,
    /// The concrete harness worker that accepted this exact attempt. A claim
    /// is merely dispatching until `queue start` binds this field; labels in
    /// `owner` are coordinator-chosen and are not worker-liveness evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<QueueWorkerBinding>,
    /// `Some(true)` records an issued spawn handoff and `Some(false)` records
    /// an attempt protected by reserve-before-spawn without an open handoff.
    /// Older unbound attempts omitted this field and may have launched before
    /// any reservation could be recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_spawn_pending: Option<bool>,
    /// Resolved subagent launch policy captured when this attempt was claimed.
    /// `None` preserves the historical inherit-the-coordinator behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_policy: Option<SubagentDispatchPolicy>,
    /// Exact tracked-item prose resolved when an id-backed queue head was
    /// claimed. If queue synchronization later replaces the id directive with
    /// that same prose, the claim follows the alias instead of disappearing
    /// with the retired id (`#claimtrackedalias`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracked_item_aliases: Vec<String>,
    pub claimed_at_secs: u64,
    pub expires_at_secs: u64,
    /// The coordinator session that made (or last adopted) the claim
    /// (`#claimownerliveness`). `None` for a claim made outside a harness or
    /// written before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_session: Option<ClaimOwnerSession>,
    /// Where the claimed line sits in the queue (`#claimfollowedit`): the
    /// queue's heads when the claim was made or last followed, and which of
    /// them the claim holds. Modern repeated free-text effects have distinct
    /// visible `⟦effect:N⟧` identities; a legacy unannotated claim can still
    /// hold several identical slots until preflight migrates it. An operator
    /// edit of a claimed line carries the claim to the edited line by aligning
    /// this snapshot with the live heads
    /// (the same edit rule mid-turn steering reports). `None` for a claim
    /// stored before the field existed; it is anchored on the next read that
    /// sees its line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<ClaimAnchor>,
    /// Earlier `item_text`s this claim followed from, oldest first
    /// (`#claimfollowedit`), so `release` and `--refresh` by the text the
    /// worker was handed still find the claim after an operator edit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub followed_from: Vec<String>,
    /// The attempt generation that last recorded a `followed_from` entry
    /// (`#claimfollowstruck`). A re-claim keeps the line history but starts a
    /// new attempt on the row as it is now, so only this generation's own
    /// follows are evidence against it. `0` for a claim stored before the
    /// field existed: its follows are unattributable and never repaired.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub followed_generation: u64,
    /// Authored row when this attempt was claimed.
    ///
    /// A nest-vector `item_text` is the claim key and has no sub-prompt block.
    /// Legacy folded-entry steering may measure children against this row;
    /// canonical leaf-only parsing never transfers the claim to descendants.
    /// `None` when `item_text` is already that row, or for an older claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_time_row: Option<String>,
    /// `#pipeprompt` stage indicator: the 1-based statement row the worker
    /// last reported running (`queue claim --refresh --stage N`). The head is
    /// stage 1. Claim projection paints `▶️` on that row and `✅` on earlier
    /// rows. `None` until the worker reports a stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<u32>,
    /// When this attempt first became `Reported` (`#reportedcloseout`): the
    /// moment its result became coordinator closeout debt. `None` for an
    /// attempt reported before the field existed, or not reported yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_at_secs: Option<u64>,
    /// Last generation-fenced coordinator heartbeat for a running worker
    /// (`queue claim --refresh`). `None` falls back to the worker binding's
    /// `started_at_secs`. Heartbeats prompt an idle coordinator to check the
    /// worker, but elapsed time alone never freezes a bound running attempt or
    /// frees its pool slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_at_secs: Option<u64>,
    /// Recorded evidence that this exact worker wrapper stopped
    /// (`#subagentworkpool`): the subagent-end hook or `queue freeze` records
    /// the end, while `queue release --requeue` abandons the attempt. A live
    /// wrapper waiting on its own background work is a heartbeat, never a
    /// freeze: the subagent-end hook records that stop through
    /// [`QueueClaimLedger::record_worker_proof_of_life`], which also clears a
    /// freeze an earlier stop recorded on the same generation
    /// (`#waitingfreezelive`). At this low-level ledger boundary the claim, generation,
    /// and worker binding remain intact only until recovery runs. The public
    /// `queue freeze` command synchronously runs failed-continue recovery and
    /// emits a fresh claim / brief / start refill; its replacement claim retires
    /// this attempt. Same-generation `start` / refresh and late-report support
    /// are pre-refill ledger operations, not coordinator continuation guidance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen: Option<QueueWorkerFreeze>,
    /// The bound worker ended its turn while its own background work was
    /// still in flight (`#parkedworkerstop`). The subagent-end hook records
    /// it with the proof of life ([`QueueClaimLedger::record_worker_proof_of_life`]),
    /// so the attempt keeps its slot and is never offered again, but no
    /// worker turn is running: the coordinator owes a continue of that worker
    /// so it blocks on the wait in the foreground, and the closeout gate
    /// refuses to end the coordinator's turn until it does
    /// ([`QueueClaim::parked_on_own_background_work`]). The coordinator's
    /// `queue claim --refresh` after that continue, a fresh `queue start`, a
    /// freeze, or a report clears it. A stop while a nested agent the worker
    /// started is still running is not a park (`#childagentlive`): that child
    /// is a running agent turn and the harness resumes the worker when it
    /// stops, so the stop clears an earlier park instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked: Option<QueueWorkerParked>,
    /// What stopped the attempt, while `state` is
    /// [`QueueClaimState::QuotaBlocked`] (`#harnessquotaexhausted`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_block: Option<crate::worker_quota::WorkerQuotaBlock>,
    /// Automatic continue of a lost running attempt (`#lostrunningcontinue`).
    /// `failed` authorizes a new generation. Absent on attempts stored before
    /// the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lost_continue: Option<LostContinueRecord>,
}

/// One automatic continue of a lost running attempt (`#lostrunningcontinue`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostContinueRecord {
    pub attempted_at_secs: u64,
    /// Continue could not resume this generation. The row may be retried.
    #[serde(default, skip_serializing_if = "is_false")]
    pub failed: bool,
    /// Why continue failed. Empty when it restored the same worker.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// The observation that ran continue happened while a turn was in progress.
    /// Recorded only; it does not gate the attempt.
    #[serde(default, skip_serializing_if = "is_false")]
    pub during_turn: bool,
}

/// Reason recorded by `queue release --requeue`. A harness `queue freeze`
/// uses the reported text and is not an abandon.
pub const ABANDONED_REQUEUE_REASON: &str = "abandoned for requeue";
const NATIVE_SPAWN_NO_LAUNCH_PREFIX: &str = "native harness confirmed no spawn: ";

/// Recorded stop of one bound worker (`#subagentworkpool`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueWorkerFreeze {
    pub frozen_at_secs: u64,
    pub reason: String,
    /// Explicit `queue release --requeue`. Absent on a harness freeze and on
    /// ledgers written before the field existed; those still count as an
    /// abandon when `reason` is [`ABANDONED_REQUEUE_REASON`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub abandoned: bool,
}

impl QueueWorkerFreeze {
    /// Whether this record abandons the attempt instead of holding it for a
    /// transcript resume.
    pub fn is_abandon(&self) -> bool {
        self.abandoned || self.reason == ABANDONED_REQUEUE_REASON
    }

    /// The worker's hand-back excerpt a harness end-freeze recorded
    /// (`#lostrowreportreopen`), whitespace-normalized and at most
    /// [`SUBAGENT_END_HANDBACK_EXCERPT_CHARS`] characters. `None` for an
    /// abandon, a wrapper exit, or an end that captured no hand-back.
    pub fn recorded_end_handback(&self) -> Option<&str> {
        if self.is_abandon() {
            return None;
        }
        let excerpt = self
            .reason
            .strip_prefix(SUBAGENT_END_HANDBACK_REASON_PREFIX)?
            .trim();
        (!excerpt.is_empty() && excerpt != NO_TERMINAL_HANDBACK_CAPTURED).then_some(excerpt)
    }
}

/// The background work a bound worker's waiting stop left in flight
/// (`#waitingfreezelive`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkerBackgroundWait<'a> {
    /// The worker's own in-flight background task ids.
    pub task_ids: &'a [String],
    /// The subset that are nested agents the worker started
    /// (`#childagentlive`): running agent turns the harness resumes it from.
    pub child_agent_ids: &'a [String],
}

/// A bound worker that ended its turn on its own background work
/// (`#parkedworkerstop`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueWorkerParked {
    pub parked_at_secs: u64,
    /// The worker's own in-flight background task ids at that stop.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_ids: Vec<String>,
}

/// How a harness end-freeze reason opens when the worker ended with a
/// hand-back the coordinator has not reported yet (`#subagentworkpool`).
pub const SUBAGENT_END_HANDBACK_REASON_PREFIX: &str =
    "subagent ended before coordinator integration: ";

/// The hand-back text an end-freeze records when the harness captured none.
pub const NO_TERMINAL_HANDBACK_CAPTURED: &str = "no terminal handback was captured";

/// How many characters of the worker's last message an end-freeze keeps.
pub const SUBAGENT_END_HANDBACK_EXCERPT_CHARS: usize = 240;

/// The freeze reason for a worker that ended with `message` as its last
/// message. The message is whitespace-normalized and cut to
/// [`SUBAGENT_END_HANDBACK_EXCERPT_CHARS`] characters. A message that says a
/// child task is still running is a wrapper exit, not a hand-back.
pub fn subagent_end_freeze_reason(message: Option<&str>) -> String {
    let message = normalize_hand_back_whitespace(message.unwrap_or(NO_TERMINAL_HANDBACK_CAPTURED));
    let message = message
        .chars()
        .take(SUBAGENT_END_HANDBACK_EXCERPT_CHARS)
        .collect::<String>();
    if message.contains(" is still running") {
        format!("wrapper exited while a child task was still running: {message}")
    } else {
        format!("{SUBAGENT_END_HANDBACK_REASON_PREFIX}{message}")
    }
}

/// Whether a recorded end hand-back is only an interim note that defers the
/// worker's result to work still in flight (`#interimhandback`).
///
/// A worker can end its turn with a progress line instead of its result: "The
/// fixer is re-running the sqlc steps. After they land it will finish the fix
/// and return its full result. I'm waiting for that." (haiven-dev
/// `subagent:adv929#1`, 2026-11-23). That worker is not finished, so the
/// coordinator owes a continue of that same worker, not a `queue
/// report-complete` of the note or a new generation. Only first-person
/// deferrals count: a final report that says a pull request is "waiting for
/// review" is a result with an external wait, not this case.
pub fn hand_back_defers_result(excerpt: &str) -> bool {
    let text = excerpt
        .replace(['\u{2019}', '\u{2018}'], "'")
        .to_lowercase();
    const DEFERRALS: &[&str] = &[
        "i'm waiting",
        "i am waiting",
        "i'm still waiting",
        "i'll wait",
        "i will wait",
        "waiting for that",
        "waiting for it to",
        "waiting for them to",
        "before i push",
        "before i commit",
        "before i report",
        "before i hand back",
        "before i return",
        "i'll report back",
        "i will report back",
        "i'll hand back",
        "i will hand back",
        "i'll return",
        "i will return",
        "i'll finish",
        "i will finish",
        "i'll continue",
        "i will continue",
        "i'll resume",
        "i will resume",
        "return its full result",
        "return my full result",
    ];
    DEFERRALS.iter().any(|phrase| text.contains(phrase))
}

fn normalize_hand_back_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `response` is the hand-back an end-freeze recorded as `excerpt`
/// (`#lostrowreportreopen`): after whitespace normalization the response
/// begins with the whole excerpt.
pub fn hand_back_matches_recorded_end(excerpt: &str, response: &str) -> bool {
    let excerpt = normalize_hand_back_whitespace(excerpt);
    !excerpt.is_empty() && normalize_hand_back_whitespace(response).starts_with(&excerpt)
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Durable audit tombstone for one exact response-free claim attempt.
///
/// This is deliberately separate from live claims: cancellation never
/// projects lifecycle state onto a queue row. Keeping the full fenced attempt
/// preserves worker/artifact provenance and supplies the generation floor if
/// the operator later re-adds identical text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueClaimCancellationReceipt {
    pub claim: QueueClaim,
    pub cancelled_at_secs: u64,
    /// Exact completion-cell key for a bound worker attempt. A missing key
    /// means the attempt never reached a keyable worker binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_key: Option<String>,
    /// Typed proof that this exact terminal attempt intentionally carries no
    /// response payload. Absence of a response is never terminal evidence by
    /// itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_free_proof: Option<QueueResponseFreeTerminalProof>,
}

/// Explicit proof for a terminal queue outcome that has no response body.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueResponseFreeTerminalProof {
    /// The operator deleted/cancelled the exact fenced attempt.
    #[default]
    OperatorCancelled,
    /// The originating harness confirmed the exact launch did not occur.
    NativeSpawnNotLaunched,
}

impl QueueClaimCancellationReceipt {
    /// Whether this tombstone retires the exact attempt that produced a
    /// reported-release receipt. Identity alone is insufficient because the
    /// operator may later re-add the same work under a fresh generation.
    pub fn cancels_attempt(&self, identity: &QueueItemIdentity, generation: u64) -> bool {
        self.claim.identity == *identity && self.claim.generation == generation
    }

    /// Whether this tombstone retires one exact binary completion cell.
    pub fn cancels_completion_key(&self, key: &str) -> bool {
        self.completion_key.as_deref() == Some(key)
    }
}

/// Optional per-dispatch harness launch overrides recorded for cost attribution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentDispatchPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Worker harness named by `queue claim --harness` (`#claimworkerharness`).
    /// `None` means the worker runs on the claiming coordinator's harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// Positive acknowledgement that one concrete harness worker accepted one
/// fenced queue attempt (`#queueclaimworker`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueWorkerBinding {
    /// Stable worker/session identity returned by the harness spawn primitive.
    pub worker_id: String,
    /// When the coordinator acknowledged successful dispatch.
    pub started_at_secs: u64,
}

/// Lifecycle of one fenced worker attempt (`#queueclaimstate`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueClaimState {
    /// Claimed/dispatching; no positive worker-liveness evidence yet.
    #[default]
    Claimed,
    /// A concrete harness worker is durably bound to this attempt.
    Running,
    /// The worker reported; integration/verification is still pending.
    Reported,
    /// The attempt expired or was explicitly abandoned. It does not block a
    /// new claim, but remains visible until reclaimed or the queue head closes.
    Lost,
    /// The worker stopped on a harness usage or credit limit
    /// (`#harnessquotaexhausted`). No worker is running and the attempt never
    /// expires into `Lost`: it holds its row, worktree, and branch until the
    /// coordinator resumes the same worker or requeues it explicitly.
    QuotaBlocked,
}

/// What the invariant detector can prove about the worker for an attempt.
/// `Unknown` is first-class: process discovery must never invent a heartbeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerLivenessEvidence {
    /// A generation-fenced worker binding or report receipt exists.
    Proven,
    /// The owner/session is known gone or an unbound reservation expired.
    Absent,
    /// No worker observation is available.
    Unknown,
}

/// Typed real-time queue invariant failures (`#queuedogfood`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueLifecycleInvariant {
    /// The visible prefix disagrees with the durable attempt state. Re-projecting
    /// the expected marker is uniquely safe because prefixes carry no authority.
    ProjectionDrift,
    /// Dispatch was claimed but no generation-fenced start/heartbeat receipt
    /// arrived within the grace period. Worker state remains Unknown.
    DispatchEvidenceMissing,
}

/// How long a newly-created claim may remain unbound while its coordinator is
/// completing the harness spawn boundary. After this grace, `Claimed` is a
/// coordinator obligation rather than evidence that work is in flight.
pub const DISPATCH_EVIDENCE_GRACE_SECS: u64 = 10;

/// Whether this exact attempt has missed its required `queue start`
/// acknowledgement. This predicate is independent of the visible lifecycle
/// marker: projection drift and a missing worker binding can coexist, and the
/// latter must remain visible at preflight/closeout boundaries.
pub fn dispatch_evidence_missing(claim: &QueueClaim, now_secs: u64, grace_secs: u64) -> bool {
    claim.state == QueueClaimState::Claimed
        && claim.worker.is_none()
        && !claim.native_spawn_result_required()
        && !claim.is_expired(now_secs)
        && now_secs.saturating_sub(claim.claimed_at_secs) >= grace_secs
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueInvariantCorrection {
    ProjectExpectedMarker,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueLifecycleDiagnosis {
    pub invariant: QueueLifecycleInvariant,
    pub expected: agent_doc_document::queue_projection::QueueLifecycleMarker,
    pub observed: Option<agent_doc_document::queue_projection::QueueLifecycleMarker>,
    pub worker_liveness: WorkerLivenessEvidence,
    pub correction: QueueInvariantCorrection,
}

/// Diagnose one live queue attempt from authoritative state.
///
/// Formal policy, for attempt `a` and visible row `q`:
///
/// * `Expected(q) = visible_projection(a)` ([`QueueClaim::lifecycle_projection_marker`]),
///   the same marker the document projector paints, so a correction converges.
/// * `Visible(q) != Expected(q) => ProjectionDrift` and projection is safe.
/// * `state(a)=Claimed && age(a)>=grace => DispatchEvidenceMissing`.
/// * A stopped `Running` worker projects `⚠️`, except one whose recorded end
///   hand-back is still owed, which projects `☑️` (`#reportowedmarker`).
///   `🚧` counts only a worker that is still running.
/// * Before failed-continue replacement, a transient low-level freeze keeps
///   its projection after the TTL. This retained ledger evidence is
///   not a coordinator-visible old-generation continuation contract.
/// * Missing worker evidence is `Unknown`; it never authorizes a lifecycle
///   transition. Only a generation-fenced start/heartbeat/report can prove work.
pub fn diagnose_lifecycle(
    claim: &QueueClaim,
    observed: Option<agent_doc_document::queue_projection::QueueLifecycleMarker>,
    now_secs: u64,
    dispatch_grace_secs: u64,
) -> Option<QueueLifecycleDiagnosis> {
    diagnose_lifecycle_for_owner(claim, observed, now_secs, dispatch_grace_secs, |_| {
        ClaimOwnerLiveness::Unrecorded
    })
}

/// [`diagnose_lifecycle`] against the owner-session verdict the document
/// projector uses (`#reportowedmarker`). `Expected(q)` is
/// [`QueueClaim::lifecycle_projection_marker`], the exact marker the projector
/// paints, so `ProjectExpectedMarker` converges after one projection.
pub fn diagnose_lifecycle_for_owner(
    claim: &QueueClaim,
    observed: Option<agent_doc_document::queue_projection::QueueLifecycleMarker>,
    now_secs: u64,
    dispatch_grace_secs: u64,
    owner_liveness: impl FnOnce(&QueueClaim) -> ClaimOwnerLiveness,
) -> Option<QueueLifecycleDiagnosis> {
    let expected = claim.lifecycle_projection_marker(now_secs, owner_liveness);
    let worker_liveness = match claim.state {
        QueueClaimState::Running if claim.frozen.is_some() => WorkerLivenessEvidence::Absent,
        QueueClaimState::Running | QueueClaimState::Reported => WorkerLivenessEvidence::Proven,
        QueueClaimState::Lost | QueueClaimState::QuotaBlocked => WorkerLivenessEvidence::Absent,
        QueueClaimState::Claimed if claim.is_expired(now_secs) => WorkerLivenessEvidence::Absent,
        QueueClaimState::Claimed => WorkerLivenessEvidence::Unknown,
    };
    if observed != Some(expected) {
        return Some(QueueLifecycleDiagnosis {
            invariant: QueueLifecycleInvariant::ProjectionDrift,
            expected,
            observed,
            worker_liveness,
            correction: QueueInvariantCorrection::ProjectExpectedMarker,
        });
    }
    if dispatch_evidence_missing(claim, now_secs, dispatch_grace_secs) {
        return Some(QueueLifecycleDiagnosis {
            invariant: QueueLifecycleInvariant::DispatchEvidenceMissing,
            expected,
            observed,
            worker_liveness: WorkerLivenessEvidence::Unknown,
            correction: QueueInvariantCorrection::None,
        });
    }
    None
}

/// `#strikeisterminal`: the one rule for whether durable state may reopen a
/// struck (`~~...~~`) queue row.
///
/// A strike is operator-visible terminal authority regardless of the claim's
/// expiry-adjusted state. Durable state is still reconciled and retired, but
/// it never rewrites the row live. Only the operator can reopen the item by
/// removing its strike in the document.
///
/// Keeping this predicate centralized makes every projection path share the
/// same fail-closed answer and preserves a stable API for reconciliation.
pub fn struck_row_reopened_by_claim(_claim: Option<&QueueClaim>) -> bool {
    false
}

/// The work identities carried by the live (unstruck) rows of one queue body.
///
/// Feed it to [`struck_row_reopened_in_queue`]; struck rows are excluded, so a
/// struck row never vouches for itself.
pub fn live_row_identities(
    entries: &[crate::document_queue::QueueEntry],
) -> HashSet<QueueItemIdentity> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match entry {
            crate::document_queue::QueueEntry::Prompt(_) => claim_identity_at(entries, index),
            _ => None,
        })
        .collect()
}

/// `#strikeisterminal`, per queue: terminal rows remain terminal. The queue
/// identity inputs are retained for call-site/API stability and diagnostics;
/// they cannot authorize an automatic reopen.
pub fn struck_row_reopened_in_queue(
    _claim: Option<&QueueClaim>,
    _identity: &QueueItemIdentity,
    _live_rows: &HashSet<QueueItemIdentity>,
) -> bool {
    false
}

impl QueueClaimState {
    pub fn blocks_dispatch(self) -> bool {
        matches!(
            self,
            Self::Claimed | Self::Running | Self::Reported | Self::QuotaBlocked
        )
    }

    pub fn projection_marker(self) -> agent_doc_document::queue_projection::QueueLifecycleMarker {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;
        match self {
            Self::Claimed => QueueLifecycleMarker::Claimed,
            Self::Running => QueueLifecycleMarker::Running,
            Self::Reported => QueueLifecycleMarker::Reported,
            Self::Lost => QueueLifecycleMarker::Lost,
            // Never `Running`: nothing is working on the row.
            Self::QuotaBlocked => QueueLifecycleMarker::Blocked,
        }
    }
}

impl QueueClaim {
    /// Move this attempt into lost state without erasing its previous phase.
    pub fn mark_lost(&mut self) {
        if self.state != QueueClaimState::Lost && !self.native_spawn_result_required() {
            self.lost_from = Some(self.state);
            self.state = QueueClaimState::Lost;
        }
    }

    /// Visible lifecycle projection for this exact attempt. A completion
    /// recovered after loss remains reported state for closeout, but keeps the
    /// lost boundary visible instead of silently rewriting history.
    pub fn projection_marker(&self) -> agent_doc_document::queue_projection::QueueLifecycleMarker {
        if self.state == QueueClaimState::Reported && self.completion_recovered_after_loss {
            agent_doc_document::queue_projection::QueueLifecycleMarker::LostReported
        } else if self.state == QueueClaimState::Lost {
            match self.lost_from {
                Some(QueueClaimState::Reported) => {
                    agent_doc_document::queue_projection::QueueLifecycleMarker::LostReported
                }
                Some(QueueClaimState::Running | QueueClaimState::QuotaBlocked) => {
                    agent_doc_document::queue_projection::QueueLifecycleMarker::LostRunning
                }
                Some(QueueClaimState::Claimed) => {
                    agent_doc_document::queue_projection::QueueLifecycleMarker::LostClaimed
                }
                Some(QueueClaimState::Lost) | None if self.worker.is_some() => {
                    agent_doc_document::queue_projection::QueueLifecycleMarker::LostRunning
                }
                Some(QueueClaimState::Lost) | None => {
                    agent_doc_document::queue_projection::QueueLifecycleMarker::LostClaimed
                }
            }
        } else {
            self.state.projection_marker()
        }
    }

    /// Visible marker for this attempt (`#markdrift`).
    ///
    /// `worker_not_running` is positive evidence a `Running` worker has
    /// stopped. The ledger stays `Running`, so the head is not redispatched.
    /// The row paints `⚠️`, not `⚠️🚧`: a scan for `🚧` must not count a
    /// stopped worker. Unknown liveness passes `false` and keeps
    /// [`Self::projection_marker`].
    ///
    /// `#reportowedmarker`: a stopped worker that ended with a hand-back the
    /// coordinator has not reported ([`Self::ended_hand_back_owed`]) is not
    /// lost and is not still running. The claim state stays `Running` (or
    /// `Lost`) and still blocks dispatch. The visible row is `☑️`, or `⚠️☑️`
    /// once the attempt is `Lost`, so a scan for `🚧` counts only a worker
    /// that is still running. The coordinator owes `queue report-complete`
    /// for a finished hand-back, or a continue of that worker for an interim
    /// note, or an explicit requeue. An end with no hand-back, a wrapper
    /// exit, or an abandon paints `⚠️` (an abandon that authorizes a
    /// replacement paints `📥`). haiven-dev `sdk-dev.md` showed more `🚧`
    /// rows than live subagents because this hand-back kept the running glyph
    /// until report-complete (2026-12-02). An earlier `subagent:jwtq#1`
    /// (2026-11-24) was painted bare `⚠️` while the invariant expected the
    /// report-owed glyph.
    pub fn visible_projection_marker(
        &self,
        worker_not_running: bool,
    ) -> agent_doc_document::queue_projection::QueueLifecycleMarker {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;
        if self.replacement_pending() {
            QueueLifecycleMarker::Pending
        } else if self.ended_hand_back_owed().is_some() {
            if self.state == QueueClaimState::Lost {
                QueueLifecycleMarker::LostReported
            } else {
                QueueLifecycleMarker::Reported
            }
        } else if self.state == QueueClaimState::Running && worker_not_running {
            QueueLifecycleMarker::Lost
        } else {
            self.projection_marker()
        }
    }

    /// The one visible lifecycle marker for this exact attempt, as the
    /// document projector paints it and as the lifecycle invariant expects it
    /// (`#reportowedmarker`). TTL expiry of an unbound reservation is
    /// projected first. `owner_liveness` is consulted only for an unfrozen
    /// `Running` attempt: a recorded freeze already proves the worker stopped.
    ///
    /// Painter and invariant must share this derivation. When they disagreed,
    /// the invariant logged `ProjectionDrift … correction=ProjectExpectedMarker`
    /// on every pass while the painter kept repainting its own marker, so the
    /// correction never converged.
    pub fn lifecycle_projection_marker(
        &self,
        now_secs: u64,
        owner_liveness: impl FnOnce(&QueueClaim) -> ClaimOwnerLiveness,
    ) -> agent_doc_document::queue_projection::QueueLifecycleMarker {
        let mut claim = self.clone();
        claim.project_expiry(now_secs);
        let owner = if claim.state == QueueClaimState::Running && claim.frozen.is_none() {
            owner_liveness(&claim)
        } else {
            ClaimOwnerLiveness::Unrecorded
        };
        claim.visible_projection_for_owner(owner)
    }

    /// The old generation stays in the ledger as audit and fencing evidence.
    /// Recorded abandonment and failed continuation leave a replacement owed.
    pub fn replacement_pending(&self) -> bool {
        crate::lost_running_recovery::authorized_running_requeue(self)
            && crate::lost_running_recovery::retry_authorized(self)
    }

    /// Whether a `Running` attempt's worker is positively not running.
    ///
    /// An ended owner session or a recorded freeze counts. A live or
    /// unrecorded owner without a freeze does not: a long task does not
    /// refresh continuously, and a missing probe must not clear `🚧`.
    pub fn worker_not_running(&self, owner: ClaimOwnerLiveness) -> bool {
        self.state == QueueClaimState::Running
            && (self.frozen.is_some() || matches!(owner, ClaimOwnerLiveness::Ended(_)))
    }

    /// [`Self::visible_projection_marker`] for an owner-session verdict.
    pub fn visible_projection_for_owner(
        &self,
        owner: ClaimOwnerLiveness,
    ) -> agent_doc_document::queue_projection::QueueLifecycleMarker {
        self.visible_projection_marker(self.worker_not_running(owner))
    }
}

/// A claim's position in its queue (`#claimfollowedit`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimAnchor {
    /// The resolved id of the queue that holds the claimed row
    /// (`#claimfollowstruck`). A claim is aligned only against this queue's
    /// rows, never against a sibling queue the document happens to select.
    /// `None` for an anchor written before the field existed, or by the
    /// single-list [`QueueClaimLedger::follow_edits`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_id: Option<String>,
    /// The queue's live heads, normalized
    /// ([`crate::queue_head_alignment::normalize_queue_head_text`]), in order.
    pub heads: Vec<String>,
    /// Indexes into `heads` of the lines the claim holds: the exact effect line,
    /// plus every line edited from it since the claim was made. A legacy claim
    /// made before effect annotations can temporarily contain every identical
    /// slot so migration deterministically follows the first descendant.
    pub slots: Vec<usize>,
}

/// One queue of a document, as the claim ledger's edit follow reads it
/// (`#claimfollowstruck`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaimQueueRows {
    /// The queue's resolved id; `None` for the unnamed single-list view.
    pub queue_id: Option<String>,
    /// Live head rows in queue order, each still carrying its binary-owned
    /// lifecycle and `[#owner#generation]` projection (`#claimrowmigrate`).
    pub rows: Vec<String>,
    /// Claim keys parallel to `rows` (`#nestlistlineage`). Empty when the
    /// view was built from display rows only; follow then keys `rows`.
    pub claim_texts: Vec<String>,
    /// Claim keys for rows that are now context-only because they have live
    /// descendants. A claim anchored on one of these rows must not follow onto
    /// its first child when the row ceases to be executable.
    pub context_claim_texts: Vec<String>,
    /// Work texts of the queue's struck (completed) rows, markers and any
    /// baked-in auto-struck note removed.
    pub struck: Vec<String>,
}

/// Every queue of a document, for [`QueueClaimLedger::follow_edits_in_view`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaimQueueView {
    pub queues: Vec<ClaimQueueRows>,
}

/// Whether a live queue row claimed as `identity` has nothing beneath it but
/// its own generated response (`#losefollowrows`).
///
/// [`ClaimQueueView::is_context_only`] counts such a row as context, because it
/// is no longer dispatchable. It is still the row its attempt worked: a
/// repeated report must reach it, not be filed as history of a parent the
/// operator split into children.
pub fn live_row_holds_only_its_response(content: &str, identity: &QueueItemIdentity) -> bool {
    use crate::document_queue::{self, QueueEntry};
    let Ok(components) = agent_doc_element::element::parse(content) else {
        return false;
    };
    let Ok(graph) = crate::queue_graph::QueueGraph::parse(content, &components) else {
        return false;
    };
    graph.blocks().iter().any(|block| {
        block.entries.iter().enumerate().any(|(index, entry)| {
            matches!(entry, QueueEntry::Prompt(_))
                && document_queue::entry_is_group_parent(&block.entries, index)
                && !document_queue::entry_has_work_descendant(&block.entries, index)
                && document_queue::lineage_claim_text(&block.entries, index)
                    .is_some_and(|claim| claim_identity(&claim) == *identity)
        })
    })
}

impl ClaimQueueView {
    /// An originally executable row that still exists as queue context,
    /// including a structural parent struck after its last leaf settles.
    pub fn contains_context_identity(&self, identity: &QueueItemIdentity) -> bool {
        self.queues
            .iter()
            .flat_map(|queue| &queue.context_claim_texts)
            .any(|text| claim_identity(text) == *identity)
    }

    /// Whether the identity remains only as a structural row.
    pub fn is_context_only(&self, identity: &QueueItemIdentity) -> bool {
        self.contains_context_identity(identity)
            && self
                .queues
                .iter()
                .flat_map(|queue| &queue.claim_texts)
                .all(|text| claim_identity(text) != *identity)
    }

    /// One unnamed queue with no struck rows.
    pub fn single(rows: &[String]) -> Self {
        Self {
            queues: vec![ClaimQueueRows {
                queue_id: None,
                rows: rows.to_vec(),
                claim_texts: Vec::new(),
                context_claim_texts: Vec::new(),
                struck: Vec::new(),
            }],
        }
    }

    /// Every queue component of `content`, by resolved queue id. `None` when
    /// the queue graph does not parse (the same condition under which
    /// [`crate::queue_continuation::live_queue_head_rows`] is `None`).
    pub fn from_content(content: &str) -> Option<Self> {
        // A pure function of the text (no installed steer: it reads the raw
        // block rows). One admission derives it from the same cut once per
        // claim-ledger read, which re-derived every row's lineage each time
        // (`#q-8383c546c6ca`).
        thread_local! {
            static MEMO: std::cell::RefCell<
                agent_doc_element::content_memo::ContentMemo<
                    std::sync::Arc<Option<ClaimQueueView>>,
                >,
            > = const {
                std::cell::RefCell::new(agent_doc_element::content_memo::ContentMemo::new(
                    4 * 1024,
                    8,
                    16 * 1024 * 1024,
                ))
            };
        }
        let Ok(view) = agent_doc_element::content_memo::memoized(&MEMO, content, |content| {
            Ok::<_, std::convert::Infallible>(std::sync::Arc::new(Self::from_content_uncached(
                content,
            )))
        });
        view.as_ref().clone()
    }

    fn from_content_uncached(content: &str) -> Option<Self> {
        use crate::document_queue::{self, QueueEntry};
        let components = agent_doc_element::element::parse(content).ok()?;
        let graph = crate::queue_graph::QueueGraph::parse(content, &components).ok()?;
        let queues = graph
            .blocks()
            .iter()
            .map(|block| {
                let paired = document_queue::executable_prompt_indexes(&block.entries)
                    .into_iter()
                    .filter_map(|index| {
                        let QueueEntry::Prompt(prompt) = &block.entries[index] else {
                            return None;
                        };
                        let claim = document_queue::lineage_claim_text(&block.entries, index)?;
                        Some((prompt.text.trim().to_string(), claim))
                    })
                    .collect::<Vec<_>>();
                let (rows, claim_texts) = paired.into_iter().unzip();
                let context_claim_texts = block
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(index, entry)| {
                        // A struck leaf with only generated response rows is
                        // not structural context (`#queueechoboundary`). A live
                        // group, and a parent with a real child, still is.
                        document_queue::entry_is_group_parent(&block.entries, *index)
                            && (matches!(entry, QueueEntry::Prompt(_))
                                || document_queue::entry_has_work_descendant(
                                    &block.entries,
                                    *index,
                                ))
                    })
                    .flat_map(|(index, entry)| match entry {
                        QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
                            let bare = document_queue::lineage_claim_text(&block.entries, index);
                            let nested = document_queue::nest_vector_at(
                                &block.entries,
                                index,
                                prompt.text.trim(),
                            );
                            [bare, nested].into_iter().flatten().collect::<Vec<_>>()
                        }
                        _ => Vec::new(),
                    })
                    .collect();
                ClaimQueueRows {
                    queue_id: Some(block.id.clone()),
                    rows,
                    claim_texts,
                    context_claim_texts,
                    // A completed nested leaf closes its full nest-vector
                    // claim, not the same bare leaf under every parent. Keep
                    // the lineage while collecting strike evidence so edit
                    // following cannot move that claim onto a new sibling.
                    struck: block
                        .entries
                        .iter()
                        .enumerate()
                        .filter_map(|(index, entry)| match entry {
                            QueueEntry::Completed(_) => {
                                document_queue::lineage_claim_text(&block.entries, index).map(
                                    |lineage| crate::queue_consume::struck_row_work_text(&lineage),
                                )
                            }
                            _ => None,
                        })
                        .filter(|text| !text.is_empty())
                        .collect(),
                }
            })
            .collect();
        Some(Self { queues })
    }

    /// Every queue's live rows, in document order.
    pub fn rows(&self) -> Vec<String> {
        self.queues
            .iter()
            .flat_map(|queue| queue.rows.iter().cloned())
            .collect()
    }

    /// Claim keys parallel to [`Self::rows`] (`#nestlistlineage`).
    ///
    /// A queue built with [`Self::single`] has no claim texts; its display
    /// rows, markers stripped, are the keys.
    pub fn claim_keys(&self) -> Vec<String> {
        self.queues
            .iter()
            .flat_map(|queue| {
                if queue.claim_texts.len() == queue.rows.len() {
                    queue.claim_texts.clone()
                } else {
                    queue
                        .rows
                        .iter()
                        .map(|row| {
                            agent_doc_document::queue_projection::strip_in_progress_marker(
                                row.trim(),
                            )
                        })
                        .collect::<Vec<_>>()
                }
            })
            .collect()
    }
}

/// What [`QueueClaimLedger::follow_edits_in_view`] changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaimFollowOutcome {
    /// `(previous item_text, new item_text)` per claim that followed an edit.
    pub followed: Vec<(String, String)>,
    /// `(live row text it held, struck predecessor it was restored to)` per
    /// claim that had followed off a struck row (`#claimfollowstruck`).
    pub unfollowed_struck: Vec<(String, String)>,
}

/// How many earlier texts a claim remembers in `followed_from`.
const FOLLOWED_FROM_LIMIT: usize = 8;

impl QueueClaim {
    /// An unbound attempt that may already have launched. Only a concrete
    /// start receipt or a harness-confirmed no-launch can release this fence.
    pub fn native_spawn_result_required(&self) -> bool {
        self.worker.is_none()
            && self.native_spawn_pending != Some(false)
            && matches!(self.state, QueueClaimState::Claimed | QueueClaimState::Lost)
            && self
                .lost_from
                .is_none_or(|prior| prior == QueueClaimState::Claimed)
            && !self.native_spawn_confirmed_failed()
    }

    /// Whether the exact attempt carries binary-owned no-launch evidence.
    /// Older binaries omitted a false reservation bit, but recorded this
    /// positive proof in an abandoned, never-bound claim.
    pub fn native_spawn_confirmed_failed(&self) -> bool {
        self.native_spawn_pending != Some(true)
            && self.state == QueueClaimState::Lost
            && self.lost_from == Some(QueueClaimState::Claimed)
            && self.worker.is_none()
            && self.frozen.as_ref().is_some_and(|freeze| {
                freeze.is_abandon()
                    && freeze
                        .reason
                        .strip_prefix(NATIVE_SPAWN_NO_LAUNCH_PREFIX)
                        .is_some_and(|evidence| !evidence.trim().is_empty())
            })
    }

    pub fn is_expired(&self, now_secs: u64) -> bool {
        !self.native_spawn_result_required()
            && !matches!(
                self.state,
                QueueClaimState::Reported | QueueClaimState::QuotaBlocked
            )
            && now_secs >= self.expires_at_secs
    }

    /// Whether the pre-start reservation elapsed before any worker was bound.
    ///
    /// Claim TTL is a dispatch-boundary lease, not a worker runtime limit.
    /// Once `queue start` binds a worker, only an authoritative report,
    /// release, or harness stop changes its lifecycle; wall-clock age alone
    /// never loses the attempt.
    pub fn unbound_reservation_expired(&self, now_secs: u64) -> bool {
        self.state == QueueClaimState::Claimed && self.worker.is_none() && self.is_expired(now_secs)
    }

    pub fn blocks_dispatch(&self, now_secs: u64) -> bool {
        // An explicit requeue of a started worker stays `Running` and does not
        // block: continue cannot resume it, so one replacement may be claimed
        // without painting `⚠️🚧`. A failed continue is the same opening,
        // including a stopped harness freeze that is still `Running`
        // (`#transientcloseout`).
        if crate::lost_running_recovery::authorized_running_requeue(self)
            || crate::lost_running_recovery::retry_authorized(self)
        {
            return false;
        }
        // Any other bound running worker holds its generation, including after
        // the TTL. `claim` does not run recovery, so expiry alone must not
        // open a second generation while this worker is still the live one.
        if self.state == QueueClaimState::Running
            && self
                .worker
                .as_ref()
                .is_some_and(|worker| !worker.worker_id.trim().is_empty())
        {
            return true;
        }
        if self.retains_frozen_worker_claim() {
            return true;
        }
        self.native_spawn_result_required()
            || (self.state.blocks_dispatch() && !self.is_expired(now_secs))
    }

    /// Whether this attempt still owns its worker id against `start` of a
    /// different item. [`Self::blocks_dispatch`] keeps a bound running
    /// generation indefinitely, so elapsed time cannot let another attempt
    /// steal its worker id.
    fn blocks_worker_reuse(&self, now_secs: u64) -> bool {
        self.blocks_dispatch(now_secs)
    }

    /// A harness freeze whose worker is still bound. Expiry and a projected
    /// `Lost` do not drop it: the same attempt is revived by `queue claim
    /// --refresh`, or rebound to a continuation wrapper by `queue start`. An
    /// explicit requeue abandon does not hold the row.
    pub fn retains_frozen_worker_claim(&self) -> bool {
        self.worker.is_some()
            && self
                .frozen
                .as_ref()
                .is_some_and(|freeze| !freeze.is_abandon())
            && matches!(self.state, QueueClaimState::Running | QueueClaimState::Lost)
    }

    /// The hand-back excerpt of a `Lost` attempt whose worker ended with a
    /// hand-back the harness recorded, when nothing abandoned the attempt
    /// since (`#lostrowreportreopen`). Such an attempt is reportable: the
    /// coordinator owes `queue report-complete` with that hand-back, not a
    /// continue of the ended worker or a new generation. `None` for a quota
    /// stop, a recovered completion, an abandon, or an end with no hand-back.
    pub fn lost_end_hand_back(&self) -> Option<&str> {
        if self.state != QueueClaimState::Lost {
            return None;
        }
        self.ended_hand_back_owed()
    }

    /// The hand-back excerpt of a current-generation worker that ended with a
    /// hand-back the harness recorded and no report has consumed yet
    /// (`#finishedheadrefill`), whether the attempt is still `Running` (the
    /// subagent-end hook froze it before the coordinator ran `queue
    /// report-complete`) or already `Lost` ([`Self::lost_end_hand_back`]).
    ///
    /// Such an attempt is report-owed: the worker finished, so the
    /// coordinator owes `queue report-complete` for this exact generation
    /// (or a continue of the same worker, or an explicit `queue release
    /// --requeue`). It is not a stopped worker whose row may be offered for a
    /// new claim. `None` for a quota stop, a recovered completion, an abandon,
    /// a reported attempt, or an end with no hand-back.
    pub fn ended_hand_back_owed(&self) -> Option<&str> {
        if !matches!(self.state, QueueClaimState::Running | QueueClaimState::Lost)
            || self.worker.is_none()
            || self.completion_recovered_after_loss
            || self.quota_block.is_some()
            || self.lost_from == Some(QueueClaimState::QuotaBlocked)
        {
            return None;
        }
        self.frozen.as_ref()?.recorded_end_handback()
    }

    /// [`Self::ended_hand_back_owed`] when that hand-back is only an interim
    /// note ([`hand_back_defers_result`], `#interimhandback`). The attempt
    /// still holds its slot and is never offered for a new claim, but the
    /// coordinator owes a continue of the same worker, not a report.
    pub fn interim_end_hand_back(&self) -> Option<&str> {
        self.ended_hand_back_owed()
            .filter(|excerpt| hand_back_defers_result(excerpt))
    }

    /// The current-generation worker ended its turn on its own background
    /// work and nothing has continued it since (`#parkedworkerstop`). The
    /// attempt is alive (it keeps its claim and slot), but no worker turn is
    /// running, so the coordinator owes a continue of that same worker that
    /// tells it to block on the wait in the foreground. `None` once a
    /// refresh, start, freeze, report, or quota stop moved the attempt on.
    pub fn parked_on_own_background_work(&self) -> Option<&QueueWorkerParked> {
        if self.state != QueueClaimState::Running
            || self.worker.is_none()
            || self.frozen.is_some()
            || self.quota_block.is_some()
        {
            return None;
        }
        self.parked.as_ref()
    }

    /// The bound worker still owns this attempt, so a lapsed refresh must not
    /// call the head dispatchable. An explicit abandon does not.
    pub fn worker_binding_holds_attempt(&self) -> bool {
        self.worker.is_some()
            && !self
                .frozen
                .as_ref()
                .is_some_and(QueueWorkerFreeze::is_abandon)
    }

    /// Project TTL expiry onto an unbound pre-start reservation. A bound
    /// worker has no runtime timeout: it stays tracked until an authoritative
    /// report, release, or harness stop. The public `queue freeze` command
    /// immediately runs failed-continue recovery for a recorded stop and
    /// directs a fresh generation (`#freezefreshretry`).
    pub fn project_expiry(&mut self, now_secs: u64) {
        if self.unbound_reservation_expired(now_secs) {
            self.mark_lost();
        }
    }
}

/// The harness session a claim was made from (`#claimownerliveness`). Every
/// field is optional: each one only adds a liveness signal when present.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimOwnerSession {
    /// Which harness `session_id` came from (`claude`, `codex`, `grok`). Session
    /// ids are only compared within one harness. A conversation id does not
    /// resume another harness's worker (`#crossagenthandoff`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// The harness session id (`GROK_SESSION_ID`, `CLAUDE_CODE_SESSION_ID`,
    /// `CODEX_THREAD_ID`).
    /// A subagent inherits its coordinator's, so a claim a subagent makes is
    /// still bound to the coordinator session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The tmux pane the harness runs in (`TMUX_PANE`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
    /// The harness process (`CLAUDE_PID`). It survives `/clear`; it does not
    /// survive the harness exiting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

impl ClaimOwnerSession {
    /// `None` when no field carries a value, so a claim made outside any
    /// harness stays unrecorded instead of looking recorded-but-empty.
    pub fn non_empty(self) -> Option<Self> {
        (self.session_id.is_some() || self.pane.is_some() || self.pid.is_some()).then_some(self)
    }

    /// The harness session named by `var` (`#claimownerliveness`). Grok wins
    /// when several session ids are set. A subagent inherits its coordinator's
    /// variables, so a claim it makes stays bound to that coordinator session.
    pub fn from_env_lookup(var: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let present = |key: &str| {
            var(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let (harness, session_id) = if let Some(id) = present("GROK_SESSION_ID") {
            (Some("grok".to_string()), Some(id))
        } else if let Some(id) = present("CLAUDE_CODE_SESSION_ID") {
            (Some("claude".to_string()), Some(id))
        } else if let Some(id) = present("CODEX_THREAD_ID") {
            (Some("codex".to_string()), Some(id))
        } else {
            (None, None)
        };
        Self {
            harness,
            session_id,
            pane: present("TMUX_PANE"),
            pid: present("CLAUDE_PID").and_then(|pid| pid.parse().ok()),
        }
        .non_empty()
    }
}

/// Whether `pid` names a live process. Signal 0 probes existence without
/// delivering anything; `EPERM` still means the process exists. Without a
/// probe the caller treats the pid as alive.
#[cfg(unix)]
pub fn owner_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Without a signal-0 probe the owner pid cannot be judged, so it is treated
/// as alive.
#[cfg(not(unix))]
pub fn owner_process_alive(pid: u32) -> bool {
    pid != 0
}

/// What the caller can observe about a claim's owner session.
#[derive(Debug, Clone, Copy, Default)]
pub struct OwnerSessionObservation<'a> {
    /// Whether the recorded owner pid is alive; `None` when no pid is recorded
    /// or it could not be probed.
    pub owner_pid_alive: Option<bool>,
    /// A proven Claude `SessionStart` for the document's supervisor and pane,
    /// carrying the new conversation id and the event time in milliseconds.
    pub claude_session_start: Option<(&'a str, u64)>,
    /// The same proof for a supervised Grok harness (`#grokresumeafterclear`).
    /// Only its harness and time are compared: its id is not the
    /// `GROK_SESSION_ID` a claim records.
    pub grok_session_start: Option<(&'a str, u64)>,
    /// The harness of the document actor supervised in the claim's pane, in
    /// the controller's spelling (`claude-code`, `codex`, `grok`), with the
    /// time of the actor's last transition: `(harness, observed_at_secs)`.
    ///
    /// Only the harness is evidence. The actor row's session id is the
    /// document's `agent_doc_session`, not the harness conversation id a
    /// claim records (`CLAUDE_CODE_SESSION_ID`, `GROK_SESSION_ID`,
    /// `CODEX_THREAD_ID`), so the two never compare equal; and every
    /// `prompt_ready` or `auto_trigger_inject` moves the transition time
    /// (`#claimownerliveness`).
    pub supervised_harness: Option<(&'a str, u64)>,
    /// The claim's bound spawn is still reported running by its harness: a
    /// Grok `meta.json` in status `running`, or a Claude Code worker
    /// transcript written inside its live window. A session replacement is
    /// not worker death while this is set: a coordinator compaction or
    /// continuation keeps in-flight spawns. Unset preserves replacement for a
    /// spawn the harness does not still report running.
    pub bound_worker_running: bool,
}

/// Why a claim's owner session is known to have ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerSessionEndReason {
    /// The recorded harness process exited.
    OwnerProcessExited,
    /// The claim's pane now runs a different harness session (`/clear`,
    /// restart, or another session resumed there).
    SessionReplaced,
}

impl OwnerSessionEndReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OwnerProcessExited => "owner_process_exited",
            Self::SessionReplaced => "session_replaced",
        }
    }

    /// Operator-facing phrase.
    pub fn describe(self) -> &'static str {
        match self {
            Self::OwnerProcessExited => "the claiming coordinator process exited",
            Self::SessionReplaced => {
                "the claiming coordinator session was replaced in its pane (`/clear`, restart, or a harness switch)"
            }
        }
    }
}

/// Liveness of a claim's owner session (`#claimownerliveness`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOwnerLiveness {
    /// No owner session was recorded; judge the claim by expiry/closure only.
    Unrecorded,
    /// Nothing the caller observes contradicts the owner session being alive.
    Live,
    /// The owner session ended. The claim holds the head according to its
    /// worker lifecycle and requires evidence before presenting work in flight.
    Ended(OwnerSessionEndReason),
}

/// Judge `claim`'s owner session against `observation`. Pure.
pub fn owner_session_liveness(
    claim: &QueueClaim,
    observation: OwnerSessionObservation<'_>,
) -> ClaimOwnerLiveness {
    let Some(owner) = claim.owner_session.as_ref() else {
        return ClaimOwnerLiveness::Unrecorded;
    };
    if observation.owner_pid_alive == Some(false) {
        return ClaimOwnerLiveness::Ended(OwnerSessionEndReason::OwnerProcessExited);
    }
    // A worker can inherit the coordinator's pane while using a different
    // hook session id, so a Grok capture id is not compared to
    // `GROK_SESSION_ID`. The document actor's session is that claim id.
    // Use the latest owner heartbeat when present so an earlier observation
    // cannot invalidate a claim after adoption.
    let owner_bound_at_secs = claim
        .claimed_at_secs
        .max(claim.heartbeat_at_secs.unwrap_or_default());
    // A replaced coordinator session is not worker death while the bound
    // spawn is still running. Session-id equality is the wrong liveness
    // predicate for that spawn (haiven-dev `sdk-dev.md`, 2026-12-17: Grok
    // compaction painted live workers `⚠️` because the new actor session
    // differed and the stored worker id was never consulted).
    let session_replaced = || {
        if observation.bound_worker_running {
            ClaimOwnerLiveness::Live
        } else {
            ClaimOwnerLiveness::Ended(OwnerSessionEndReason::SessionReplaced)
        }
    };
    // `#claimownerliveness`: a later actor row for the owner's pane whose
    // harness differs from the owner's is a harness switch, and ends the
    // owner when the bound spawn is not still running. Harness spellings fold
    // first (`claude` is `claude-code`, `grok-build` is `grok`).
    //
    // `#claimownerliveness` (agent-loop `agent-doc-bugs.md`, 2026-12-19): this
    // compared the actor row's session id, which is the document's
    // `agent_doc_session`, against the claim's harness conversation id, and
    // the raw `claude-code` against `claude`. Both always differ, so every
    // actor transition after the claim's last heartbeat (each `prompt_ready`,
    // each auto-trigger, and the turns around a compaction) read as
    // `SessionReplaced`. About ten live Claude workers a day were painted
    // `⚠️` and reported DEAD 120 s into a foreground tool call, while the
    // coordinator's session id, pane, and pid never changed.
    if owner.pane.is_some()
        && let Some(owner_harness) = owner
            .harness
            .as_deref()
            .filter(|harness| !harness.trim().is_empty())
        && let Some((actor_harness, observed_at_secs)) = observation.supervised_harness
        && !actor_harness.trim().is_empty()
        && observed_at_secs > owner_bound_at_secs
        && crate::worker_quota::quota_harness_key(actor_harness)
            != crate::worker_quota::quota_harness_key(owner_harness)
    {
        return session_replaced();
    }
    if owner
        .harness
        .as_deref()
        .is_some_and(|harness| crate::worker_quota::quota_harness_key(harness) == "claude")
        && owner.pane.is_some()
        && let Some(owner_session) = owner.session_id.as_deref()
        && let Some((started_session, started_at_ms)) = observation.claude_session_start
        && started_at_ms / 1000 > owner_bound_at_secs
        && started_session != owner_session
    {
        return session_replaced();
    }
    // `#claimownerliveness`: the supervisor runs one harness child in its
    // pane. A proven start of a different harness there, after the owner
    // bound the claim, means the owner's harness was replaced (an `agent:`
    // frontmatter switch). Workers that the harness no longer reports running
    // ended with it (haiven-dev sdk-dev.md, 2026-12-11: Grok claims read live
    // for an hour after the switch to Claude).
    if owner.pane.is_some()
        && let Some(owner_harness) = owner
            .harness
            .as_deref()
            .map(crate::worker_quota::quota_harness_key)
    {
        let replaced_by_other_harness = [
            ("claude", observation.claude_session_start),
            ("grok", observation.grok_session_start),
        ]
        .into_iter()
        .any(|(harness, start)| {
            harness != owner_harness
                && start
                    .is_some_and(|(_, started_at_ms)| started_at_ms / 1000 > owner_bound_at_secs)
        });
        if replaced_by_other_harness {
            return session_replaced();
        }
    }
    ClaimOwnerLiveness::Live
}

/// The document's claim ledger.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueClaimLedger {
    #[serde(default)]
    pub claims: Vec<QueueClaim>,
    /// Exact attempts explicitly cancelled by operator row removal. Receipts
    /// are audit/generation evidence only and never count as live claims.
    #[serde(default)]
    pub cancellations: Vec<QueueClaimCancellationReceipt>,
}

/// Why [`QueueClaimLedger::prune_detailed`] dropped a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimPruneCause {
    /// Its TTL ran out.
    Expired,
    /// No live head carries its line any more (answered, reaped, or deleted),
    /// after following any operator edit of the line.
    Closed,
}

impl ClaimPruneCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Closed => "closed",
        }
    }
}

/// Outcome of [`QueueClaimLedger::claim`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOutcome {
    Created,
    /// The same owner re-claimed the item; its TTL was refreshed.
    Refreshed,
    /// A lost/expired attempt was replaced by a new generation.
    Reassigned,
    /// A different owner still holds a live attempt. No mutation occurred.
    HeldByOther,
    /// The attempt stopped on a harness usage limit
    /// (`#harnessquotaexhausted`). No mutation occurred: it is resumed or
    /// requeued explicitly, never replaced by a plain claim.
    QuotaBlocked,
    /// A kept `☑️` completion was joined back to its existing receipt
    /// (`#keptlineage`). The claim is `Reported` at that receipt's generation.
    /// It is not a new dispatch: `queue start` refuses it, and `queue release
    /// --requeue` is the explicit way to dispatch the row again.
    Kept,
}

/// A stale or invalid attempt-scoped lifecycle transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueClaimTransitionRefused {
    Missing,
    MissingGeneration {
        current: u64,
    },
    StaleGeneration {
        expected: u64,
        current: u64,
    },
    StaleWorker {
        expected: String,
        current: Option<String>,
    },
    NotRunning {
        generation: u64,
    },
    NativeSpawnUncertain {
        generation: u64,
    },
    Terminal {
        generation: u64,
        state: QueueClaimState,
    },
}

impl std::fmt::Display for QueueClaimTransitionRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "queue claim attempt is missing"),
            Self::MissingGeneration { current } => write!(
                f,
                "queue claim generation is required (current generation {current})"
            ),
            Self::StaleGeneration { expected, current } => write!(
                f,
                "stale queue claim generation {expected}; current generation is {current}"
            ),
            Self::StaleWorker { expected, current } => write!(
                f,
                "stale queue worker {expected:?}; current worker is {}",
                current.as_deref().unwrap_or("<unbound>")
            ),
            Self::NativeSpawnUncertain { generation } => write!(
                f,
                "generation {generation} has an unacknowledged native spawn; reconcile its harness receipt before releasing it"
            ),
            Self::NotRunning { generation } => write!(
                f,
                "queue claim generation {generation} has no acknowledged worker; run `queue start` after a successful dispatch"
            ),
            Self::Terminal { generation, state } => write!(
                f,
                "queue claim generation {generation} is terminal ({state:?})"
            ),
        }
    }
}

impl std::error::Error for QueueClaimTransitionRefused {}

/// Why a concrete worker could not be bound to a claim attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueClaimStartRefused {
    Missing,
    EmptyWorker,
    Expired {
        holder: String,
        expired_at_secs: u64,
    },
    OtherOwner {
        holder: String,
    },
    StaleAttempt {
        detail: String,
    },
    Terminal {
        generation: u64,
        state: QueueClaimState,
    },
    AttemptAlreadyBound {
        worker_id: String,
    },
    WorkerAlreadyBound {
        worker_id: String,
        item_text: String,
        generation: u64,
    },
}

impl QueueClaimStartRefused {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::EmptyWorker => "empty_worker",
            Self::Expired { .. } => "expired",
            Self::OtherOwner { .. } => "other_owner",
            Self::StaleAttempt { .. } => "stale_attempt",
            Self::Terminal { .. } => "terminal",
            Self::AttemptAlreadyBound { .. } => "attempt_already_bound",
            Self::WorkerAlreadyBound { .. } => "worker_already_bound",
        }
    }
}

impl std::fmt::Display for QueueClaimStartRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "queue claim attempt is missing"),
            Self::EmptyWorker => write!(f, "queue worker identity must not be empty"),
            Self::Expired {
                holder,
                expired_at_secs,
            } => write!(
                f,
                "queue claim held by {holder} expired at {expired_at_secs}"
            ),
            Self::OtherOwner { holder } => {
                write!(f, "queue claim is held by another owner ({holder})")
            }
            Self::StaleAttempt { detail } => write!(f, "{detail}"),
            Self::Terminal { generation, state } => write!(
                f,
                "queue claim generation {generation} is terminal ({state:?})"
            ),
            Self::AttemptAlreadyBound { worker_id } => write!(
                f,
                "queue claim attempt is already bound to worker {worker_id:?}"
            ),
            Self::WorkerAlreadyBound {
                worker_id,
                item_text,
                generation,
            } => write!(
                f,
                "worker {worker_id:?} is already bound to queue item {item_text:?} generation {generation}. One worker binds to one queue row, so that worker does not cover this row: spawn a separate worker for it and run `agent-doc queue start` with the new worker's id; until then this row stays claimed and owes its own worker (#pendingdispatchstop)"
            ),
        }
    }
}

impl std::error::Error for QueueClaimStartRefused {}

fn validate_generation(
    claim: &QueueClaim,
    expected_generation: Option<u64>,
) -> Result<(), QueueClaimTransitionRefused> {
    match expected_generation {
        Some(expected) if expected == claim.generation => Ok(()),
        Some(expected) => Err(QueueClaimTransitionRefused::StaleGeneration {
            expected,
            current: claim.generation,
        }),
        None if claim.generation == 0 => Ok(()),
        None => Err(QueueClaimTransitionRefused::MissingGeneration {
            current: claim.generation,
        }),
    }
}

/// Carry `claim` onto `text`, its row's current text (`#claimidsurvives`):
/// the row gained or lost its generated `[#q-…]`. The previous text joins
/// `followed_from`, so `release` and `report` by the text the worker was
/// handed still find this attempt.
fn follow_row_text(claim: &mut QueueClaim, text: &str, identity: QueueItemIdentity) {
    let previous = std::mem::replace(&mut claim.item_text, text.trim().to_string());
    claim.identity = identity;
    if previous != claim.item_text && !claim.followed_from.contains(&previous) {
        claim.followed_from.push(previous);
        let excess = claim
            .followed_from
            .len()
            .saturating_sub(FOLLOWED_FROM_LIMIT);
        claim.followed_from.drain(..excess);
    }
    claim.followed_generation = claim.generation;
}

/// Resolve duplicate legacy records that collapse onto one current work
/// identity. Generation is the attempt fence; within that fence lifecycle is
/// monotonic. A report is stronger evidence than loss because it proves the
/// worker returned a result that the coordinator still owes writeback for.
fn rekey_claim_supersedes(candidate: &QueueClaim, kept: &QueueClaim) -> bool {
    fn state_rank(state: QueueClaimState) -> u8 {
        match state {
            QueueClaimState::Claimed => 0,
            QueueClaimState::Running => 1,
            QueueClaimState::Lost => 2,
            QueueClaimState::QuotaBlocked => 3,
            QueueClaimState::Reported => 4,
        }
    }

    candidate.generation > kept.generation
        || (candidate.generation == kept.generation
            && (state_rank(candidate.state) > state_rank(kept.state)
                || (candidate.state == kept.state
                    && (candidate.native_spawn_result_required()
                        && !kept.native_spawn_result_required()
                        || (candidate.native_spawn_result_required()
                            == kept.native_spawn_result_required()
                            && candidate.expires_at_secs > kept.expires_at_secs)))))
}

/// `queue_document_state.state_kind` of the per-document claim ledger row.
pub const QUEUE_CLAIMS_STATE_KIND: &str = "queue_claims";

impl QueueClaimLedger {
    /// Decode a stored ledger payload and re-key it under the current identity
    /// rule. Shared by every reader of the `queue_claims` state row so the
    /// controller and the one-shot CLI boundaries judge claims identically.
    pub fn from_state_payload(payload_json: &str) -> anyhow::Result<Self> {
        let mut ledger: QueueClaimLedger = serde_json::from_str(payload_json)
            .map_err(|err| anyhow::anyhow!("parse queue claim ledger: {err}"))?;
        // Legacy rows predate generation/state. Keep generation zero so an
        // in-flight rolling-upgrade transition can still identify that one
        // legacy attempt; the next actual re-claim advances it to generation 1.
        // `#claimdispatchidentity`: claims stored under an older identity rule
        // are compared under the current one.
        ledger.rekey();
        // A pre-`queue start` binary used `--refresh` as implicit running
        // evidence and therefore persisted no concrete worker binding. Do not
        // keep projecting that ambiguous state as 🚧: fail closed to 🟡 until
        // the coordinator binds the worker explicitly. Conversely, a durable
        // binding is sufficient evidence to repair a stale Claimed label.
        for claim in &mut ledger.claims {
            match (claim.state, claim.worker.is_some()) {
                (QueueClaimState::Running, false) => claim.state = QueueClaimState::Claimed,
                (QueueClaimState::Claimed, true) => claim.state = QueueClaimState::Running,
                _ => {}
            }
        }
        // Within one document queue the worker binding is injective. A binary
        // before GH #390 could reuse a worker after its prior claim expired
        // without retiring that prior attempt. Repair only that provable shape:
        // the older claim's expiry must be no later than the newer binding's
        // start. Overlapping or otherwise ambiguous bindings still fail closed.
        let mut workers: HashMap<String, usize> = HashMap::new();
        for index in 0..ledger.claims.len() {
            let Some(binding) = ledger.claims[index].worker.as_ref() else {
                continue;
            };
            if ledger.claims[index].state == QueueClaimState::Lost {
                continue;
            }
            let worker_id = binding.worker_id.clone();
            let Some(previous_index) = workers.get(&worker_id).copied() else {
                workers.insert(worker_id, index);
                continue;
            };
            let previous_started = ledger.claims[previous_index]
                .worker
                .as_ref()
                .expect("worker map only stores bound claims")
                .started_at_secs;
            let current_started = binding.started_at_secs;
            let (older_index, newer_index, newer_started) = if previous_started < current_started {
                (previous_index, index, current_started)
            } else if current_started < previous_started {
                (index, previous_index, previous_started)
            } else {
                let previous = &ledger.claims[previous_index];
                let current = &ledger.claims[index];
                anyhow::bail!(
                    "queue worker {:?} is bound to both {:?} generation {} and {:?} generation {}",
                    worker_id,
                    previous.item_text,
                    previous.generation,
                    current.item_text,
                    current.generation,
                );
            };
            let older = &ledger.claims[older_index];
            if older.state == QueueClaimState::Reported || older.expires_at_secs > newer_started {
                let previous = &ledger.claims[previous_index];
                let current = &ledger.claims[index];
                anyhow::bail!(
                    "queue worker {:?} is bound to both {:?} generation {} and {:?} generation {}",
                    worker_id,
                    previous.item_text,
                    previous.generation,
                    current.item_text,
                    current.generation,
                );
            }
            ledger.claims[older_index].state = QueueClaimState::Lost;
            workers.insert(worker_id, newer_index);
        }
        Ok(ledger)
    }

    /// Live queue-head texts of `content` that an active claim holds
    /// (`#deferstrike`). The ledger first follows note edits against the live
    /// heads in memory, exactly as the CLI readers do, so a head the operator
    /// annotated keeps its claim.
    pub fn claimed_live_head_texts(&self, now_secs: u64, content: &str) -> Vec<String> {
        if self.claims.is_empty() {
            return Vec::new();
        }
        let Some(heads) = crate::queue_continuation::live_queue_head_texts(content) else {
            return Vec::new();
        };
        let mut ledger = self.clone();
        if let Some(view) = ClaimQueueView::from_content(content) {
            ledger.follow_edits_in_view(now_secs, &view);
        }
        let live = crate::queue_continuation::live_queue_head_identities(content);
        let claimed = ledger.claimed_items(now_secs, live.as_ref());
        heads
            .into_iter()
            .filter(|head| claimed.claims(head))
            .collect()
    }

    /// Re-derive every stored identity from its `item_text` with the current
    /// [`claim_identity`], merging claims that now share one identity. A newer
    /// generation wins; within one generation, the furthest durable lifecycle
    /// state wins before expiry breaks ties. In particular, a legacy `Lost`
    /// copy with a later TTL can never downgrade same-attempt `Reported`
    /// evidence. A ledger written before the identity rule changed
    /// (tag-sensitive free-text keys) would otherwise hold claims that match
    /// no live head and silently drop. Returns whether anything changed.
    pub fn rekey(&mut self) -> bool {
        let mut changed = false;
        let mut merged: Vec<QueueClaim> = Vec::with_capacity(self.claims.len());
        for mut claim in std::mem::take(&mut self.claims) {
            let identity = claim_identity(&claim.item_text);
            if identity != claim.identity {
                claim.identity = identity;
                changed = true;
            }
            match merged
                .iter_mut()
                .find(|kept| kept.identity == claim.identity)
            {
                Some(kept) => {
                    changed = true;
                    if rekey_claim_supersedes(&claim, kept) {
                        *kept = claim;
                    }
                }
                None => merged.push(claim),
            }
        }
        self.claims = merged;
        for receipt in &mut self.cancellations {
            let identity = claim_identity(&receipt.claim.item_text);
            if identity != receipt.claim.identity {
                receipt.claim.identity = identity;
                changed = true;
            }
        }
        changed
    }

    fn cancellation_generation_floor(&self, identity: &QueueItemIdentity) -> u64 {
        self.cancellations
            .iter()
            .filter(|receipt| &receipt.claim.identity == identity)
            .map(|receipt| receipt.claim.generation)
            .max()
            .unwrap_or(0)
    }

    /// Claim `item` for `owner` until `now_secs + ttl_secs`.
    pub fn claim(&mut self, item: &str, owner: &str, now_secs: u64, ttl_secs: u64) -> ClaimOutcome {
        self.claim_in_session(item, owner, now_secs, ttl_secs, None)
    }

    /// [`Self::claim`] bound to the claiming coordinator session
    /// (`#claimownerliveness`).
    pub fn claim_in_session(
        &mut self,
        item: &str,
        owner: &str,
        now_secs: u64,
        ttl_secs: u64,
        owner_session: Option<ClaimOwnerSession>,
    ) -> ClaimOutcome {
        self.claim_in_session_with_generation_floor(
            item,
            owner,
            now_secs,
            ttl_secs,
            owner_session,
            0,
        )
    }

    /// [`Self::claim_in_session`] with a durable generation floor supplied by
    /// an external attempt ledger. This keeps a struck/removed/re-added row
    /// from reusing an old generation after its live claim has been pruned.
    pub fn claim_in_session_with_generation_floor(
        &mut self,
        item: &str,
        owner: &str,
        now_secs: u64,
        ttl_secs: u64,
        owner_session: Option<ClaimOwnerSession>,
        generation_floor: u64,
    ) -> ClaimOutcome {
        let identity = claim_identity(item);
        let generation_floor = generation_floor.max(self.cancellation_generation_floor(&identity));
        let expires_at_secs = now_secs.saturating_add(ttl_secs.max(1));
        let mut fresh = QueueClaim {
            identity: identity.clone(),
            item_text: item.trim().to_string(),
            owner: owner.trim().to_string(),
            generation: 1,
            state: QueueClaimState::Claimed,
            lost_from: None,
            completion_recovered_after_loss: false,
            publication_state: None,
            native_spawn_pending: Some(false),
            worker: None,
            dispatch_policy: None,
            tracked_item_aliases: Vec::new(),
            claimed_at_secs: now_secs,
            expires_at_secs,
            owner_session,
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
        };
        // `#claimidsurvives`: a row that gained or lost its generated
        // `[#q-…]` since its claim was made is the same row. Re-claiming it
        // must reach that claim, never open a parallel generation beside a
        // live worker.
        let index = self
            .claims
            .iter()
            .position(|claim| claim.identity == identity)
            .or_else(|| self.same_row_claim_index(item));
        match index.map(|index| &mut self.claims[index]) {
            Some(existing) if existing.state == QueueClaimState::QuotaBlocked => {
                ClaimOutcome::QuotaBlocked
            }
            Some(existing)
                if existing.owner == fresh.owner && existing.blocks_dispatch(now_secs) =>
            {
                // Idempotent same-owner claim. It is the same worker attempt;
                // only explicit `--refresh` supplies running evidence.
                existing.expires_at_secs = expires_at_secs;
                if existing.identity != identity {
                    follow_row_text(existing, &fresh.item_text, identity);
                }
                if fresh.owner_session.is_some() && !existing.native_spawn_result_required() {
                    existing.owner_session = fresh.owner_session;
                }
                ClaimOutcome::Refreshed
            }
            Some(existing) if existing.blocks_dispatch(now_secs) => {
                // Never steal a live attempt. Callers turn this typed outcome
                // into a usage error naming the current generation/owner.
                ClaimOutcome::HeldByOther
            }
            Some(existing) => {
                let outcome = ClaimOutcome::Reassigned;
                fresh.generation = existing
                    .generation
                    .max(generation_floor)
                    .saturating_add(1)
                    .max(1);
                // Re-claim after lost/expired handling keeps line anchoring but
                // starts a new fenced attempt.
                fresh.anchor = existing.anchor.take();
                fresh.followed_from = std::mem::take(&mut existing.followed_from);
                *existing = fresh;
                outcome
            }
            None => {
                fresh.generation = generation_floor.saturating_add(1).max(1);
                self.claims.push(fresh);
                ClaimOutcome::Created
            }
        }
    }

    /// Tombstone one exact claim generation after authoritative operator
    /// removal. Repeating the same cancellation is idempotent; a stale
    /// generation can never cancel a replacement attempt.
    pub fn cancel_attempt(
        &mut self,
        item: &str,
        expected_generation: Option<u64>,
        cancelled_at_secs: u64,
    ) -> Result<QueueClaimCancellationReceipt, QueueClaimTransitionRefused> {
        let identity = claim_identity(item);
        if let Some(existing) = self.cancellations.iter().find(|receipt| {
            receipt.claim.identity == identity
                && expected_generation == Some(receipt.claim.generation)
        }) {
            return Ok(existing.clone());
        }
        let Some(index) = self
            .claims
            .iter()
            .position(|claim| claim.identity == identity)
        else {
            return Err(QueueClaimTransitionRefused::Missing);
        };
        validate_generation(&self.claims[index], expected_generation)?;
        let claim = self.claims.remove(index);
        let completion_key = claim.worker.as_ref().and_then(|worker| {
            completion_attestation_key(
                &claim.identity,
                &claim.owner,
                claim.generation,
                claim.claimed_at_secs,
                &worker.worker_id,
            )
            .ok()
        });
        Ok(self.record_cancellation(claim, cancelled_at_secs, completion_key))
    }

    /// Record an exact harness no-launch receipt in the same transaction as
    /// settlement so it remains available after a replacement claims the row.
    pub fn confirm_native_spawn_failed(
        &mut self,
        item: &str,
        generation: u64,
        now_secs: u64,
        evidence: &str,
    ) -> anyhow::Result<QueueClaim> {
        let evidence = evidence.trim();
        anyhow::ensure!(
            !evidence.is_empty(),
            "native spawn failure requires harness evidence"
        );
        let identity = claim_identity(item);
        let claim = self
            .claims
            .iter_mut()
            .find(|claim| claim.identity == identity && claim.generation == generation)
            .ok_or_else(|| anyhow::anyhow!("native spawn failure requires the exact generation"))?;
        if !claim.native_spawn_confirmed_failed() {
            anyhow::ensure!(
                claim.native_spawn_result_required(),
                "native spawn failure requires an unbound attempt whose launch is uncertain"
            );
            claim.native_spawn_pending = Some(false);
            claim.mark_lost();
            claim.lost_from = Some(QueueClaimState::Claimed);
            claim.frozen = Some(QueueWorkerFreeze {
                frozen_at_secs: now_secs,
                reason: format!("{NATIVE_SPAWN_NO_LAUNCH_PREFIX}{evidence}"),
                abandoned: true,
            });
        }
        let claim = claim.clone();
        self.record_response_free_terminal(
            claim.clone(),
            now_secs,
            None,
            QueueResponseFreeTerminalProof::NativeSpawnNotLaunched,
        );
        Ok(claim)
    }

    /// Record cancellation for an exact attempt reconstructed from a durable
    /// reported-release receipt after the live claim was already removed.
    pub fn record_cancellation(
        &mut self,
        claim: QueueClaim,
        cancelled_at_secs: u64,
        completion_key: Option<String>,
    ) -> QueueClaimCancellationReceipt {
        self.record_response_free_terminal(
            claim,
            cancelled_at_secs,
            completion_key,
            QueueResponseFreeTerminalProof::OperatorCancelled,
        )
    }

    fn record_response_free_terminal(
        &mut self,
        claim: QueueClaim,
        cancelled_at_secs: u64,
        completion_key: Option<String>,
        proof: QueueResponseFreeTerminalProof,
    ) -> QueueClaimCancellationReceipt {
        if let Some(existing) = self.cancellations.iter().find(|receipt| {
            receipt.claim.identity == claim.identity && receipt.claim.generation == claim.generation
        }) {
            return existing.clone();
        }
        let receipt = QueueClaimCancellationReceipt {
            claim,
            cancelled_at_secs,
            completion_key,
            response_free_proof: Some(proof),
        };
        self.cancellations.push(receipt.clone());
        receipt
    }

    /// Bind one concrete harness worker to one exact live claim generation.
    ///
    /// Formal contract for live attempts `a` and workers `w`:
    ///
    /// * `Running(a) => exists exactly one w: worker(a) = Some(w)`; only this
    ///   transition can create `Running`, and loading downgrades an unbound
    ///   legacy `Running` row to `Claimed`;
    /// * `worker(a) = worker(b) => a = b` (injective binding);
    /// * only `Claimed -> Running` is permitted, apart from an idempotent
    ///   replay carrying the same `(owner, generation, worker)` tuple and the
    ///   internal pre-refill rebind of a frozen ledger entry; the public
    ///   `queue freeze` command runs recovery and directs a fresh generation;
    /// * a stale generation can never acknowledge a replacement attempt.
    pub fn start(
        &mut self,
        item: &str,
        owner: &str,
        worker_id: &str,
        now_secs: u64,
        ttl_secs: u64,
        expected_generation: Option<u64>,
    ) -> Result<QueueClaim, QueueClaimStartRefused> {
        let worker_id = worker_id.trim();
        if worker_id.is_empty() {
            return Err(QueueClaimStartRefused::EmptyWorker);
        }
        let identity = claim_identity(item);
        let Some(mut index) = self
            .claims
            .iter()
            .position(|claim| claim.identity == identity)
            .or_else(|| self.same_row_claim_index(item))
        else {
            return Err(QueueClaimStartRefused::Missing);
        };
        let claim = &self.claims[index];
        if crate::lost_running_recovery::authorized_running_requeue(claim) {
            return Err(QueueClaimStartRefused::Terminal {
                generation: claim.generation,
                state: claim.state,
            });
        }
        let resumes_frozen = claim.retains_frozen_worker_claim();
        let can_bind_lost = resumes_frozen || claim.native_spawn_result_required();
        if (claim.unbound_reservation_expired(now_secs) || claim.state == QueueClaimState::Lost)
            && !can_bind_lost
        {
            return Err(QueueClaimStartRefused::Expired {
                holder: claim.owner.clone(),
                expired_at_secs: claim.expires_at_secs,
            });
        }
        if claim.owner != owner.trim() {
            return Err(QueueClaimStartRefused::OtherOwner {
                holder: claim.owner.clone(),
            });
        }
        validate_generation(claim, expected_generation).map_err(|reason| {
            QueueClaimStartRefused::StaleAttempt {
                detail: reason.to_string(),
            }
        })?;
        if claim.state == QueueClaimState::Reported
            || (claim.state == QueueClaimState::Lost && !can_bind_lost)
        {
            return Err(QueueClaimStartRefused::Terminal {
                generation: claim.generation,
                state: claim.state,
            });
        }
        let already_bound = if let Some(binding) = &claim.worker {
            if binding.worker_id == worker_id {
                true
            } else if resumes_frozen {
                false
            } else {
                return Err(QueueClaimStartRefused::AttemptAlreadyBound {
                    worker_id: binding.worker_id.clone(),
                });
            }
        } else {
            false
        };
        // `#claimidsurvives`: an older generation of this same row, split off
        // when the row gained or lost its generated `[#q-…]`, is this worker's
        // own earlier binding, not another item's. The new generation
        // supersedes it, so the live worker rebinds instead of being refused.
        let target_text = self.claims[index].item_text.clone();
        let target_generation = self.claims[index].generation;
        let superseded: Vec<usize> = self
            .claims
            .iter()
            .enumerate()
            .filter(|(other_index, other)| {
                *other_index != index
                    && other.generation < target_generation
                    && other
                        .worker
                        .as_ref()
                        .is_some_and(|binding| binding.worker_id == worker_id)
                    && (same_claim_row(&other.item_text, &target_text)
                        || same_claim_row(&other.item_text, item))
            })
            .map(|(other_index, _)| other_index)
            .collect();
        if let Some(other) = self
            .claims
            .iter()
            .enumerate()
            .find_map(|(other_index, other)| {
                (other_index != index
                    && !superseded.contains(&other_index)
                    && other.blocks_worker_reuse(now_secs)
                    && other
                        .worker
                        .as_ref()
                        .is_some_and(|binding| binding.worker_id == worker_id))
                .then_some(other)
            })
        {
            return Err(QueueClaimStartRefused::WorkerAlreadyBound {
                worker_id: worker_id.to_string(),
                item_text: other.item_text.clone(),
                generation: other.generation,
            });
        }
        for &other_index in superseded.iter().rev() {
            let other = self.claims.remove(other_index);
            if other_index < index {
                index -= 1;
            }
            let claim = &mut self.claims[index];
            if !claim.followed_from.contains(&other.item_text) && other.item_text != claim.item_text
            {
                claim.followed_from.push(other.item_text);
            }
        }
        // Reusing a worker after its prior attempt expires is legitimate, but
        // the prior binding must become terminal before the new one is stored.
        // Otherwise the next ledger reader sees one worker on two attempts and
        // refuses every queue operation (GH #390).
        for (other_index, other) in self.claims.iter_mut().enumerate() {
            if other_index != index
                && !other.blocks_worker_reuse(now_secs)
                && other
                    .worker
                    .as_ref()
                    .is_some_and(|binding| binding.worker_id == worker_id)
            {
                other.state = QueueClaimState::Lost;
            }
        }
        let resumes_quota_block = self.claims[index].state == QueueClaimState::QuotaBlocked;
        if already_bound && !resumes_quota_block && !resumes_frozen {
            // The same bound worker acknowledged again. A failed continue from
            // a stopped freeze must not survive that proof of life, and
            // neither does a parked stop (`#parkedworkerstop`).
            self.claims[index].lost_continue = None;
            self.claims[index].parked = None;
            return Ok(self.claims[index].clone());
        }
        let claim = &mut self.claims[index];
        if resumes_quota_block {
            claim.quota_block = None;
        }
        if !already_bound {
            claim.worker = Some(QueueWorkerBinding {
                worker_id: worker_id.to_string(),
                started_at_secs: now_secs,
            });
        }
        claim.state = QueueClaimState::Running;
        claim.native_spawn_pending = claim.native_spawn_pending.map(|_| false);
        claim.lost_from = None;
        claim.frozen = None;
        claim.parked = None;
        claim.lost_continue = None;
        claim.heartbeat_at_secs = Some(now_secs);
        claim.expires_at_secs = now_secs.saturating_add(ttl_secs.max(1));
        Ok(claim.clone())
    }

    /// Extend the TTL of `owner`'s live claim on `item` to `now_secs + ttl_secs`
    /// (`queue claim --refresh`, the coordinator's heartbeat for a long-running
    /// subagent). Unlike [`Self::claim`], it never creates or takes over a
    /// claim: an unclaimed item, an expired claim, or another owner's claim is
    /// refused, so a heartbeat that arrives after the claim lapsed cannot
    /// silently re-claim a head another worker may already have taken.
    /// `claimed_at_secs` is kept; only `expires_at_secs` moves.
    pub fn refresh(
        &mut self,
        item: &str,
        owner: &str,
        now_secs: u64,
        ttl_secs: u64,
    ) -> Result<QueueClaim, QueueClaimRefreshRefused> {
        self.refresh_in_session(item, owner, now_secs, ttl_secs, None)
    }

    /// [`Self::refresh`] that also **adopts** the claim into `owner_session`
    /// (`#claimownerliveness`): a coordinator that replaced the claiming
    /// session (`/clear`) and still hears from the subagent re-binds the claim
    /// to itself, so it reads as live again. `None` keeps the recorded session.
    pub fn refresh_in_session(
        &mut self,
        item: &str,
        owner: &str,
        now_secs: u64,
        ttl_secs: u64,
        owner_session: Option<ClaimOwnerSession>,
    ) -> Result<QueueClaim, QueueClaimRefreshRefused> {
        self.refresh_fenced_in_session(item, owner, now_secs, ttl_secs, owner_session, None, false)
    }

    /// Attempt-fenced refresh used by command boundaries. Generated claims
    /// require the exact generation; generation-zero legacy rows may omit it.
    pub fn refresh_attempt_in_session(
        &mut self,
        item: &str,
        owner: &str,
        now_secs: u64,
        ttl_secs: u64,
        owner_session: Option<ClaimOwnerSession>,
        expected_generation: Option<u64>,
    ) -> Result<QueueClaim, QueueClaimRefreshRefused> {
        self.refresh_fenced_in_session(
            item,
            owner,
            now_secs,
            ttl_secs,
            owner_session,
            Some(expected_generation),
            false,
        )
    }

    /// [`Self::refresh_attempt_in_session`] that also accepts the exact
    /// generation of a legacy lost attempt with its worker still bound
    /// (`#subagentworkpool`). Current bound attempts do not expire; this seam
    /// preserves compatibility by reviving the same owner, generation, and
    /// worker when no stop was recorded. A low-level frozen ledger entry can
    /// still be revived before
    /// recovery, but the public `queue freeze` command synchronously runs
    /// failed-continue recovery and directs a fresh claim/generation instead.
    /// This internal pre-refill operation cannot steal work:
    /// a reclaim moved the generation (refused as stale), an unbound attempt
    /// has no worker to vouch for, and an explicit `queue release --requeue`
    /// abandon stays lost.
    pub fn refresh_or_revive_attempt_in_session(
        &mut self,
        item: &str,
        owner: &str,
        now_secs: u64,
        ttl_secs: u64,
        owner_session: Option<ClaimOwnerSession>,
        expected_generation: Option<u64>,
    ) -> Result<QueueClaim, QueueClaimRefreshRefused> {
        self.refresh_fenced_in_session(
            item,
            owner,
            now_secs,
            ttl_secs,
            owner_session,
            Some(expected_generation),
            true,
        )
    }

    /// Whether `existing` may be revived by a generation-fenced heartbeat.
    fn revivable(&self, index: usize, now_secs: u64) -> bool {
        let existing = &self.claims[index];
        let Some(binding) = existing.worker.as_ref() else {
            return false;
        };
        !existing
            .frozen
            .as_ref()
            .is_some_and(QueueWorkerFreeze::is_abandon)
            && !existing.completion_recovered_after_loss
            && matches!(
                existing.state,
                QueueClaimState::Running | QueueClaimState::Lost
            )
            && !self.claims.iter().enumerate().any(|(other_index, other)| {
                other_index != index
                    && other.blocks_dispatch(now_secs)
                    && other
                        .worker
                        .as_ref()
                        .is_some_and(|other| other.worker_id == binding.worker_id)
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn refresh_fenced_in_session(
        &mut self,
        item: &str,
        owner: &str,
        now_secs: u64,
        ttl_secs: u64,
        owner_session: Option<ClaimOwnerSession>,
        generation_fence: Option<Option<u64>>,
        revive_expired_bound: bool,
    ) -> Result<QueueClaim, QueueClaimRefreshRefused> {
        let identity = claim_identity(item);
        let owner = owner.trim();
        let refused = |reason| QueueClaimRefreshRefused {
            item: item.trim().to_string(),
            owner: owner.to_string(),
            reason,
        };
        let Some(index) = self
            .claims
            .iter()
            .position(|claim| claim.identity == identity)
            .or_else(|| self.same_row_claim_index(item))
        else {
            return Err(refused(RefreshRefusal::Unclaimed));
        };
        let index = self.same_row_generation(item, index, generation_fence.flatten());
        if self.claims[index]
            .frozen
            .as_ref()
            .is_some_and(QueueWorkerFreeze::is_abandon)
        {
            let existing = &self.claims[index];
            return Err(refused(RefreshRefusal::Expired {
                holder: existing.owner.clone(),
                expired_at_secs: existing.expires_at_secs,
                worker_bound: existing.worker_binding_holds_attempt(),
            }));
        }
        let lapsed = self.claims[index].unbound_reservation_expired(now_secs)
            || self.claims[index].state == QueueClaimState::Lost;
        let revive = lapsed
            && revive_expired_bound
            && self.claims[index].owner == owner
            && matches!(
                generation_fence,
                Some(Some(generation)) if generation == self.claims[index].generation
            )
            && self.revivable(index, now_secs);
        let existing = &mut self.claims[index];
        if lapsed && !revive {
            return Err(refused(RefreshRefusal::Expired {
                holder: existing.owner.clone(),
                expired_at_secs: existing.expires_at_secs,
                worker_bound: existing.worker_binding_holds_attempt(),
            }));
        }
        if revive {
            existing.state = QueueClaimState::Running;
            existing.lost_from = None;
        }
        if existing.owner != owner {
            return Err(refused(RefreshRefusal::OtherOwner {
                holder: existing.owner.clone(),
            }));
        }
        if let Some(expected_generation) = generation_fence
            && let Err(reason) = validate_generation(existing, expected_generation)
        {
            return Err(refused(RefreshRefusal::StaleAttempt {
                detail: reason.to_string(),
            }));
        }
        if matches!(
            existing.state,
            QueueClaimState::Claimed | QueueClaimState::QuotaBlocked
        ) || existing.worker.is_none()
        {
            return Err(refused(RefreshRefusal::NotRunning));
        }
        existing.expires_at_secs = now_secs.saturating_add(ttl_secs.max(1));
        // `#subagentworkpool`: a refresh is the coordinator's heartbeat for
        // this worker; it is fresh again and occupies its pool slot. That
        // proof of life drops a failed continue, so the next expiry continues
        // this generation instead of authorizing a second one
        // (`#lostrunningcontinue`).
        existing.heartbeat_at_secs = Some(now_secs);
        existing.frozen = None;
        // `#parkedworkerstop`: the coordinator refreshes after it continued
        // a parked worker, so that worker's turn is running again.
        existing.parked = None;
        existing.lost_continue = None;
        if owner_session.is_some() {
            existing.owner_session = owner_session;
        }
        Ok(existing.clone())
    }

    /// Record that the harness reported this exact running worker stopped
    /// (`queue freeze`, `#subagentworkpool`). This low-level mutation initially
    /// keeps the claim, generation, and worker binding while freeing the slot.
    /// The public command immediately follows it with failed-continue recovery;
    /// when the refill offers this row, a fresh claim retires the stopped
    /// attempt. A legacy lost attempt with its worker bound may be frozen too.
    /// Idempotent for an already-frozen entry before recovery.
    pub fn freeze_attempt(
        &mut self,
        item: &str,
        expected_generation: Option<u64>,
        now_secs: u64,
        reason: &str,
    ) -> Result<QueueClaim, QueueClaimTransitionRefused> {
        let index = self
            .claim_index(item)
            .ok_or(QueueClaimTransitionRefused::Missing)?;
        let claim = &mut self.claims[index];
        validate_generation(claim, expected_generation)?;
        match claim.state {
            QueueClaimState::Running => {}
            // A legacy lost attempt with its worker bound still needs its stop
            // recorded before its slot frees (`#subagentworkpool`).
            QueueClaimState::Lost if claim.worker.is_some() => {}
            QueueClaimState::Claimed => {
                return Err(QueueClaimTransitionRefused::NotRunning {
                    generation: claim.generation,
                });
            }
            state => {
                return Err(QueueClaimTransitionRefused::Terminal {
                    generation: claim.generation,
                    state,
                });
            }
        }
        claim.parked = None;
        if claim.frozen.is_none() {
            claim.frozen = Some(QueueWorkerFreeze {
                frozen_at_secs: now_secs,
                reason: reason.trim().to_string(),
                abandoned: false,
            });
        }
        Ok(claim.clone())
    }

    /// Record harness proof that this exact bound worker is alive
    /// (`#waitingfreezelive`).
    ///
    /// Claude Code ends a worker's turn while that worker's own background
    /// work is still in flight and tells the parent the worker "is waiting on
    /// its own background work"; the worker resumes when that work reports.
    /// That stop is a heartbeat, exactly like the coordinator's
    /// `queue claim --refresh`: it stamps the heartbeat, keeps the claim
    /// unexpired, and drops a non-abandon freeze and failed continue an
    /// earlier stop recorded on this generation, so the pool keeps the slot
    /// and never offers the row to a duplicate dispatch.
    ///
    /// It also records the stop as parked (`#parkedworkerstop`): the worker
    /// is alive, but its turn ended, so the closeout gate refuses to end the
    /// coordinator's turn until the coordinator continues that worker and
    /// refreshes this generation. `wait.task_ids` are the worker's own
    /// in-flight background task ids at the stop.
    ///
    /// `#childagentlive`: when `wait.child_agent_ids` (the in-flight ids that are
    /// nested agents the worker started) is non-empty, the stop is not a
    /// park. Each child is a running agent turn, and Claude Code resumes the
    /// worker with that child's notification when it stops, so the row stays
    /// owned; the stop clears an earlier park instead of recording one.
    ///
    /// Fenced by generation and worker id. A Lost attempt is revived only
    /// under the same rules as a generation-fenced refresh: an explicit
    /// abandon, a recovered completion, or a worker id bound to another live
    /// attempt is refused, and so is every other state.
    pub fn record_worker_proof_of_life(
        &mut self,
        item: &str,
        expected_generation: Option<u64>,
        worker_id: &str,
        wait: WorkerBackgroundWait<'_>,
        now_secs: u64,
        ttl_secs: u64,
    ) -> Result<QueueClaim, QueueClaimTransitionRefused> {
        let index = self
            .claim_index(item)
            .ok_or(QueueClaimTransitionRefused::Missing)?;
        validate_generation(&self.claims[index], expected_generation)?;
        let bound = self.claims[index]
            .worker
            .as_ref()
            .map(|worker| worker.worker_id.clone());
        if bound.as_deref() != Some(worker_id.trim()) {
            return Err(QueueClaimTransitionRefused::StaleWorker {
                expected: worker_id.trim().to_string(),
                current: bound,
            });
        }
        if !self.revivable(index, now_secs) {
            let claim = &self.claims[index];
            return Err(match claim.state {
                QueueClaimState::Claimed => QueueClaimTransitionRefused::NotRunning {
                    generation: claim.generation,
                },
                state => QueueClaimTransitionRefused::Terminal {
                    generation: claim.generation,
                    state,
                },
            });
        }
        let claim = &mut self.claims[index];
        claim.state = QueueClaimState::Running;
        claim.lost_from = None;
        claim.expires_at_secs = claim
            .expires_at_secs
            .max(now_secs.saturating_add(ttl_secs.max(1)));
        claim.heartbeat_at_secs = Some(now_secs);
        claim.frozen = None;
        claim.lost_continue = None;
        claim.parked = wait.child_agent_ids.is_empty().then(|| QueueWorkerParked {
            parked_at_secs: now_secs,
            task_ids: wait.task_ids.to_vec(),
        });
        Ok(claim.clone())
    }

    /// Record that this attempt's worker stopped on a harness usage or credit
    /// limit (`#harnessquotaexhausted`). A `Lost` attempt qualifies: a worker
    /// that outlived its TTL and then came back exhausted is the same attempt,
    /// and leaving it `Lost` would hand its row to a new worker. Repeating the
    /// transition refreshes the evidence and keeps the first block time.
    pub fn block_on_quota(
        &mut self,
        item: &str,
        expected_generation: Option<u64>,
        mut block: crate::worker_quota::WorkerQuotaBlock,
    ) -> Result<QueueClaim, QueueClaimTransitionRefused> {
        let Some(index) = self.claim_index(item) else {
            return Err(QueueClaimTransitionRefused::Missing);
        };
        let claim = &mut self.claims[index];
        validate_generation(claim, expected_generation)?;
        if claim.state == QueueClaimState::Reported {
            return Err(QueueClaimTransitionRefused::Terminal {
                generation: claim.generation,
                state: claim.state,
            });
        }
        if let Some(prior) = &claim.quota_block {
            block.blocked_at_secs = prior.blocked_at_secs;
            block.worktree = block.worktree.or_else(|| prior.worktree.clone());
            block.branch = block.branch.or_else(|| prior.branch.clone());
        }
        claim.state = QueueClaimState::QuotaBlocked;
        claim.lost_from = None;
        claim.frozen = None;
        claim.parked = None;
        claim.quota_block = Some(block);
        Ok(claim.clone())
    }

    /// Mark the matching attempt reported. New generated claims require their
    /// generation; legacy generation-zero claims accept an omitted fence.
    pub fn report(
        &mut self,
        item: &str,
        expected_generation: Option<u64>,
    ) -> Result<QueueClaim, QueueClaimTransitionRefused> {
        self.report_with_publication_state(item, expected_generation, None)
    }

    /// Report an attempt and, when supplied, persist the worker's explicit
    /// local/published state on the same generation-fenced transition.
    pub fn report_with_publication_state(
        &mut self,
        item: &str,
        expected_generation: Option<u64>,
        publication_state: Option<QueueReportState>,
    ) -> Result<QueueClaim, QueueClaimTransitionRefused> {
        let Some(index) = self.transition_index_for(item, expected_generation) else {
            return Err(QueueClaimTransitionRefused::Missing);
        };
        let claim = &mut self.claims[index];
        validate_generation(claim, expected_generation)?;
        if claim.state == QueueClaimState::Lost
            || crate::lost_running_recovery::authorized_running_requeue(claim)
        {
            return Err(QueueClaimTransitionRefused::Terminal {
                generation: claim.generation,
                state: claim.state,
            });
        }
        if claim.state == QueueClaimState::Claimed || claim.worker.is_none() {
            return Err(QueueClaimTransitionRefused::NotRunning {
                generation: claim.generation,
            });
        }
        claim.state = QueueClaimState::Reported;
        claim.quota_block = None;
        claim.parked = None;
        if publication_state.is_some() {
            claim.publication_state = publication_state;
        }
        Ok(claim.clone())
    }

    /// Reopen one exact `Lost` attempt so its hand-back can be reported
    /// (`#inlinegatefalsereject`, `#lostrowreportreopen`).
    ///
    /// Without this, every later report of that generation is refused as
    /// terminal, and the row stays open until a new generation repeats work
    /// that already finished. The attempt must be exactly `generation` and
    /// `worker_id`, either `Lost` or an authorized running requeue, and not
    /// stopped on a quota (a reclaim moved the generation, and another
    /// worker's attempt is not this one). One of
    /// two proofs must hold:
    ///
    /// - `gate_requeued`: a goal-loop gate (`#goalpresetterminal`,
    ///   `#reviewfixonhead`, `#addressinline`) requeued this exact generation
    ///   and worker. Its freeze is the gate's abandon, or the harness
    ///   end-freeze it landed on when the worker had already ended.
    /// - The harness end-freeze recorded `response` as the worker's hand-back
    ///   ([`QueueClaim::lost_end_hand_back`]) and no abandon replaced it.
    ///
    /// A plain `queue release --requeue` with neither proof stays refused.
    /// The reopened attempt is `Running` with `completion_recovered_after_loss`
    /// set, so its report still shows the loss boundary (`⚠️☑️`). Returns
    /// `None` when nothing matched.
    #[allow(clippy::too_many_arguments)]
    pub fn reopen_lost_attempt_for_report(
        &mut self,
        item: &str,
        generation: u64,
        worker_id: &str,
        gate_requeued: bool,
        response: &str,
        now_secs: u64,
        ttl_secs: u64,
    ) -> Option<QueueClaim> {
        let index = self.transition_index_for(item, Some(generation))?;
        let claim = &mut self.claims[index];
        let worker_matches = claim
            .worker
            .as_ref()
            .is_some_and(|worker| worker.worker_id == worker_id);
        let reportable_loss = claim.state == QueueClaimState::Lost
            || crate::lost_running_recovery::authorized_running_requeue(claim);
        if claim.generation != generation
            || !reportable_loss
            || !worker_matches
            || claim.quota_block.is_some()
            || claim.lost_from == Some(QueueClaimState::QuotaBlocked)
        {
            return None;
        }
        let gate_proof = gate_requeued && claim.frozen.is_some();
        let recorded_proof = claim
            .lost_end_hand_back()
            .is_some_and(|excerpt| hand_back_matches_recorded_end(excerpt, response));
        if !gate_proof && !recorded_proof {
            return None;
        }
        claim.state = QueueClaimState::Running;
        claim.lost_from = None;
        claim.frozen = None;
        claim.lost_continue = None;
        claim.expires_at_secs = now_secs.saturating_add(ttl_secs);
        claim.completion_recovered_after_loss = true;
        Some(claim.clone())
    }

    /// Compare-and-swap one exact worker attempt into `Reported`. The worker
    /// fence closes the same-generation replacement/repair gap left by a
    /// generation-only transition.
    pub fn report_exact_worker_with_publication_state(
        &mut self,
        item: &str,
        expected_generation: u64,
        expected_worker_id: &str,
        publication_state: Option<QueueReportState>,
    ) -> Result<QueueClaim, QueueClaimTransitionRefused> {
        let Some(index) = self.transition_index_for(item, Some(expected_generation)) else {
            return Err(QueueClaimTransitionRefused::Missing);
        };
        let claim = &mut self.claims[index];
        validate_generation(claim, Some(expected_generation))?;
        let current_worker = claim.worker.as_ref().map(|worker| worker.worker_id.clone());
        if current_worker.as_deref() != Some(expected_worker_id) {
            return Err(QueueClaimTransitionRefused::StaleWorker {
                expected: expected_worker_id.to_string(),
                current: current_worker,
            });
        }
        if claim.state == QueueClaimState::Lost
            || crate::lost_running_recovery::authorized_running_requeue(claim)
        {
            return Err(QueueClaimTransitionRefused::Terminal {
                generation: claim.generation,
                state: claim.state,
            });
        }
        if claim.state == QueueClaimState::Claimed {
            return Err(QueueClaimTransitionRefused::NotRunning {
                generation: claim.generation,
            });
        }
        claim.state = QueueClaimState::Reported;
        claim.quota_block = None;
        claim.parked = None;
        if publication_state.is_some() {
            claim.publication_state = publication_state;
        }
        Ok(claim.clone())
    }

    /// Record when `identity`'s exact `generation` first became `Reported`
    /// (`#reportedcloseout`). Idempotent: a repeated report keeps the first
    /// time, and an attempt in any other state is left alone. Returns the
    /// stamped claim.
    pub fn stamp_reported_at(
        &mut self,
        identity: &QueueItemIdentity,
        generation: u64,
        now_secs: u64,
    ) -> Option<QueueClaim> {
        let claim = self.claims.iter_mut().find(|claim| {
            &claim.identity == identity
                && claim.generation == generation
                && claim.state == QueueClaimState::Reported
        })?;
        claim.reported_at_secs.get_or_insert(now_secs);
        Some(claim.clone())
    }

    /// Release the claim on `item`. Returns the released claim, if any.
    pub fn release(&mut self, item: &str) -> Option<QueueClaim> {
        self.release_attempt(item, None, false).ok().flatten()
    }

    pub fn release_fenced(
        &mut self,
        item: &str,
        expected_generation: Option<u64>,
    ) -> Result<Option<QueueClaim>, QueueClaimTransitionRefused> {
        self.release_attempt(item, expected_generation, true)
    }

    fn release_attempt(
        &mut self,
        item: &str,
        expected_generation: Option<u64>,
        enforce_generation: bool,
    ) -> Result<Option<QueueClaim>, QueueClaimTransitionRefused> {
        let Some(index) = self.claim_index(item) else {
            return Ok(None);
        };
        let index = if enforce_generation {
            self.same_row_generation(item, index, expected_generation)
        } else {
            index
        };
        if enforce_generation {
            validate_generation(&self.claims[index], expected_generation)?;
        }
        if self.claims[index].native_spawn_result_required() {
            return Err(QueueClaimTransitionRefused::NativeSpawnUncertain {
                generation: self.claims[index].generation,
            });
        }
        Ok(Some(self.claims.remove(index)))
    }

    /// [`Self::claim_index`], plus the one claim whose row carries a generated
    /// `[#q-…]` when `item` names that id (issue 394). A projection that
    /// admits the id changes the nest-vector text; report-complete still
    /// names the pre-projection vector or the bare `q-…` id.
    fn transition_index(&self, item: &str) -> Option<usize> {
        if let Some(index) = self.claim_index(item) {
            return Some(index);
        }
        let id = claim_selector_id(item)?;
        if !id.starts_with("q-") {
            return None;
        }
        let matching: Vec<usize> = self
            .claims
            .iter()
            .enumerate()
            .filter(|(_, claim)| claim_row_id(&claim.item_text).as_deref() == Some(id.as_str()))
            .map(|(index, _)| index)
            .collect();
        match matching.as_slice() {
            [only] => Some(*only),
            _ => None,
        }
    }

    /// The claim keyed by `item`'s exact identity, the one claim that
    /// followed an operator edit away from it, or the one claim it continues.
    fn claim_index(&self, item: &str) -> Option<usize> {
        let identity = claim_identity(item);
        if let Some(index) = self
            .claims
            .iter()
            .position(|claim| claim.identity == identity)
        {
            return Some(index);
        }
        // `#claimfollowedit`: released by the text the worker was given,
        // after the claim followed an operator edit of its line.
        if let Some(index) = self.followed_claim_index(item) {
            return Some(index);
        }
        // `#claimidsurvives`: the same row under another generated-id form
        // (an id backfilled or dropped after the claim was made).
        if let Some(index) = self.same_row_claim_index(item) {
            return Some(index);
        }
        // `#claimfollowsedit`: an annotation followed by a claim stored
        // before `followed_from` existed.
        //
        // `#claimfollowsedit`: a worker handed a nest vector's leaf text keeps
        // that text after its row gains a generated `[#q-…]`. The claim's
        // current text then ends with the id, so the leaf is a continuation of
        // the text the claim followed from (or of its id-free row), not of
        // its current identity. The same one claim answers the selector.
        let continuing: Vec<usize> = self
            .claims
            .iter()
            .enumerate()
            .filter(|(_, claim)| {
                is_edit_continuation(&identity, &claim.identity)
                    || is_edit_continuation(&identity, &claim_row_key(&claim.item_text).authored)
                    || claim
                        .followed_from
                        .iter()
                        .any(|text| is_edit_continuation(&identity, &claim_identity(text)))
            })
            .map(|(index, _)| index)
            .collect();
        match continuing.as_slice() {
            [only] => Some(*only),
            _ => None,
        }
    }

    /// The one claim whose row is `item`'s row under another generated-id
    /// form (`#claimidsurvives`): `item` and the claim's text differ only by a
    /// generated `[#q-…]` the row gained or lost. `None` when no claim, or
    /// more than one, is.
    fn same_row_claim_index(&self, item: &str) -> Option<usize> {
        let identity = claim_identity(item);
        let key = claim_row_key(item);
        let matching: Vec<usize> = self
            .claims
            .iter()
            .enumerate()
            .filter(|(_, claim)| {
                claim.identity != identity && key.same_row(&claim_row_key(&claim.item_text))
            })
            .map(|(index, _)| index)
            .collect();
        match matching.as_slice() {
            [only] => Some(*only),
            _ => None,
        }
    }

    /// [`Self::transition_index`] fenced on `expected_generation`
    /// (`#claimidsurvives`). When the claim `item` resolves to holds another
    /// generation, the one claim on that same row (under either generated-id
    /// form) that holds `expected_generation` is the attempt the caller means:
    /// a ledger that split one row into two generations must still let the
    /// older attempt report or release instead of refusing it as stale.
    fn transition_index_for(&self, item: &str, expected_generation: Option<u64>) -> Option<usize> {
        let index = self.transition_index(item)?;
        Some(self.same_row_generation(item, index, expected_generation))
    }

    /// `index`, or the one other claim on the same row as `item` / claim
    /// `index` that holds `expected_generation` when claim `index` does not.
    fn same_row_generation(
        &self,
        item: &str,
        index: usize,
        expected_generation: Option<u64>,
    ) -> usize {
        let Some(expected) = expected_generation else {
            return index;
        };
        if self.claims[index].generation == expected {
            return index;
        }
        let resolved = self.claims[index].item_text.as_str();
        let matching: Vec<usize> = self
            .claims
            .iter()
            .enumerate()
            .filter(|(other, claim)| {
                *other != index
                    && claim.generation == expected
                    && (same_claim_row(item, &claim.item_text)
                        || same_claim_row(resolved, &claim.item_text))
            })
            .map(|(other, _)| other)
            .collect();
        match matching.as_slice() {
            [only] => *only,
            _ => index,
        }
    }

    /// The claim `selector` names, without mutating the ledger
    /// (`#reportcompleteselector`).
    ///
    /// The exact claim identity (and its edit-following fallbacks) wins.
    /// Otherwise a selector that names a tracked id — a bare `id`, `#id`,
    /// `do [#id]`, the row's full text, or a nest vector ending in one —
    /// resolves to the one claim whose row carries that id, whichever of those
    /// selectors the claim itself was taken with. A row whose text contains
    /// `: ` keys as a free-text nest vector, so a bare `#id` never equals its
    /// claim identity; the id is the selector that both sides share. Two or
    /// more claims carrying the id refuse with the candidates instead of
    /// guessing.
    pub fn resolve_selector(
        &self,
        selector: &str,
    ) -> Result<Option<&QueueClaim>, AmbiguousClaimSelector> {
        if let Some(index) = self.claim_index(selector) {
            return Ok(Some(&self.claims[index]));
        }
        let Some(id) = claim_selector_id(selector) else {
            return Ok(None);
        };
        let matching: Vec<&QueueClaim> = self
            .claims
            .iter()
            .filter(|claim| claim_row_id(&claim.item_text).as_deref() == Some(id.as_str()))
            .collect();
        match matching.as_slice() {
            [] => Ok(None),
            [only] => Ok(Some(only)),
            many => Err(AmbiguousClaimSelector {
                selector: selector.trim().to_string(),
                id,
                candidates: many.iter().map(|claim| claim.item_text.clone()).collect(),
            }),
        }
    }

    /// The one claim that followed an operator edit away from `item`
    /// (`#claimfollowedit`): its `followed_from` holds a text with `item`'s
    /// identity. `None` when no claim, or more than one, did.
    fn followed_claim_index(&self, item: &str) -> Option<usize> {
        let identity = claim_identity(item);
        let followed: Vec<usize> = self
            .claims
            .iter()
            .enumerate()
            .filter(|(_, claim)| {
                claim
                    .followed_from
                    .iter()
                    .any(|text| claim_identity(text) == identity)
            })
            .map(|(index, _)| index)
            .collect();
        match followed.as_slice() {
            [only] => Some(*only),
            _ => None,
        }
    }

    /// The current text of the one claim that followed an operator edit away
    /// from `item` (`#claimfollowedit`), so `claim`, `--refresh` and `release`
    /// by the text a worker was handed resolve to the line it became.
    pub fn followed_item_text(&self, item: &str) -> Option<&str> {
        self.followed_claim_index(item)
            .map(|index| self.claims[index].item_text.as_str())
    }

    /// Claims that are neither expired nor closed. `live_heads` is the set of
    /// identities still present as live queue heads; `None` means the caller
    /// could not read the queue, in which case closure cannot be judged and
    /// only expiry applies.
    pub fn active(
        &self,
        now_secs: u64,
        live_heads: Option<&HashSet<QueueItemIdentity>>,
    ) -> Vec<&QueueClaim> {
        self.claims
            .iter()
            .filter(|claim| claim.blocks_dispatch(now_secs))
            .filter(|claim| live_heads.is_none_or(|live| live.contains(&claim.identity)))
            .collect()
    }

    /// Carry claims across operator edits of their lines (`#claimfollowedit`,
    /// `#claimfollowsedit`) and re-anchor every live claim on `live_heads`.
    ///
    /// A claim is bound to its LINE, not to the line's text. Each claim's
    /// [`ClaimAnchor`] is aligned with `live_heads` by the rule mid-turn
    /// steering uses to report `previous` -> `verbatim` edits
    /// ([`crate::queue_head_alignment::pair_queue_heads`]): an unchanged or
    /// moved line pairs by identity, and inside a replace hunk a row pairs
    /// with a similar or containing row. Position alone never pairs rows
    /// (`#krwr`): a different row added in a deleted row's slot is new work,
    /// so the claim stays on the deleted row and closes. A line deleted in one
    /// place and added in another does not pair either. A live (unexpired) claim
    /// whose identity is no longer a live head follows the line its anchored
    /// line(s) became, so `#gh-fix …/agent-foc/issues/272` edited into
    /// `#gh-fix …/agent-doc/issues/272` stays claimed by the same owner and is
    /// never re-offered as new dispatch work.
    ///
    /// A located claim is bound to its ROW, never to whichever row shares its
    /// text (`#claimrowmigrate`). Once its anchor locates its line(s), or
    /// exactly one candidate row carries this attempt's visible
    /// `[#owner#generation]` projection, a text-identical sibling added later
    /// never joins its slots, and an `⟦effect:N⟧` annotation of the queue
    /// moves the claim to the annotated successor of ITS row, not to the first
    /// annotated copy. `live_heads` may therefore carry the lifecycle
    /// projection: the work text is stripped here and the owner annotation is
    /// kept only as row evidence. Only an unlocated claim (no anchor yet, or
    /// no anchored line survives) holds every line with its identity; when
    /// such legacy copies are later edited apart it follows the first in queue
    /// order rather than being dropped. A descendant whose identity another
    /// live claim holds is never taken over. A claim with no anchor (stored
    /// before anchors existed) falls back to the word-boundary annotation rule
    /// ([`is_edit_continuation`]).
    ///
    /// The followed claim's `item_text` becomes the line's text (so the
    /// on-load [`Self::rekey`] keeps it) and its previous text is remembered
    /// in `followed_from`. Returns `(previous item_text, new item_text)` per
    /// followed claim.
    ///
    /// This single-list form treats `live_heads` as one unnamed queue with no
    /// struck rows; document readers use [`Self::follow_edits_in_view`], which
    /// keeps every claim inside its own queue and never carries a claim off a
    /// struck row (`#claimfollowstruck`).
    pub fn follow_edits(&mut self, now_secs: u64, live_heads: &[String]) -> Vec<(String, String)> {
        self.follow_edits_in_view(now_secs, &ClaimQueueView::single(live_heads))
            .followed
    }

    /// [`Self::follow_edits`] over every queue of a document
    /// (`#claimfollowstruck`).
    ///
    /// A claim is bound to a row of ONE queue. Each claim is aligned only
    /// against the queue that holds it: the queue where its identity is a live
    /// row, else the queue its anchor recorded ([`ClaimAnchor::queue_id`]),
    /// else (a legacy anchor without a queue id) the one queue its anchored
    /// heads or its struck row identify. A claim no queue identifies is not in
    /// view and keeps its anchor. Before this, every reader aligned the anchor
    /// with the document's *selected* queue, so once a strike drained
    /// `agent:run` the selection moved to `agent:loop` and the claim's one-row
    /// anchor paired structurally with the loop's one row; when new `agent:run`
    /// heads arrived the claim jumped again (observed 2026-10-27,
    /// `subagent:kotlinflush` gen 1 on `#gh-fix …/issues/380`).
    ///
    /// A struck row is completed work, never an edit: a claim whose identity
    /// is a struck row of any queue and no live row never follows a successor
    /// head, however the structural alignment pairs them. Its row closed; the
    /// existing strike policy then applies ([`Self::retire_struck`] ends a
    /// finished attempt, a still-running one reopens its struck row as `❔`).
    ///
    /// Durable state that already followed off a struck row is surfaced, not
    /// kept: a claim sitting on a live row whose `followed_from` names a text
    /// that is now a struck row (and no live row) is restored onto that struck
    /// predecessor, so the unrelated live row stops carrying its marker and
    /// the strike policy above judges the attempt.
    pub fn follow_edits_in_view(
        &mut self,
        now_secs: u64,
        view: &ClaimQueueView,
    ) -> ClaimFollowOutcome {
        let queue_live: Vec<Vec<QueueItemIdentity>> = view
            .queues
            .iter()
            .map(|queue| {
                queue
                    .rows
                    .iter()
                    .map(|row| {
                        claim_identity(
                            &agent_doc_document::queue_projection::strip_in_progress_marker(
                                row.trim(),
                            ),
                        )
                    })
                    .collect()
            })
            .collect();
        let queue_struck: Vec<HashSet<QueueItemIdentity>> = view
            .queues
            .iter()
            .map(|queue| {
                queue
                    .struck
                    .iter()
                    .map(|text| claim_identity(text))
                    .collect()
            })
            .collect();
        let all_live: HashSet<&QueueItemIdentity> = queue_live.iter().flatten().collect();
        let closed_by_strike = |identity: &QueueItemIdentity| {
            !all_live.contains(identity) && queue_struck.iter().any(|set| set.contains(identity))
        };

        let mut outcome = ClaimFollowOutcome::default();
        for claim in &mut self.claims {
            // Only this attempt's own follows are evidence against it: a
            // re-claim (`Reassigned`) inherits the line history but was made on
            // the row as it is, and a legacy follow is unattributable.
            if !all_live.contains(&claim.identity)
                || claim.followed_generation == 0
                || claim.followed_generation != claim.generation
            {
                continue;
            }
            let Some(position) = claim
                .followed_from
                .iter()
                .rposition(|text| closed_by_strike(&claim_identity(text)))
            else {
                continue;
            };
            let restored = claim.followed_from[position].clone();
            let current = std::mem::replace(&mut claim.item_text, restored.clone());
            claim.identity = claim_identity(&restored);
            claim.followed_from.truncate(position);
            claim.anchor = None;
            outcome.unfollowed_struck.push((current, restored));
        }

        // Which queue each claim belongs to (`None`: not in view).
        let assigned: Vec<Option<usize>> =
            self.claims
                .iter()
                .map(|claim| {
                    let anchor_queue = claim.anchor.as_ref().map(|anchor| &anchor.queue_id);
                    let live_in: Vec<usize> = (0..view.queues.len())
                        .filter(|&q| queue_live[q].contains(&claim.identity))
                        .collect();
                    if let Some(&first) = live_in.first() {
                        return Some(
                            live_in
                                .iter()
                                .copied()
                                .find(|&q| anchor_queue == Some(&view.queues[q].queue_id))
                                .unwrap_or(first),
                        );
                    }
                    if let Some(Some(queue_id)) = anchor_queue {
                        return view.queues.iter().position(|queue| {
                            queue.queue_id.as_deref() == Some(queue_id.as_str())
                        });
                    }
                    if let Some(q) =
                        (0..view.queues.len()).find(|&q| queue_struck[q].contains(&claim.identity))
                    {
                        return Some(q);
                    }
                    // `#claimidsurvives`: the one queue holding this row under
                    // its other generated-id form.
                    let key = claim_row_key(&claim.item_text);
                    let same_row_in: Vec<usize> = (0..view.queues.len())
                        .filter(|&q| {
                            let queue = &view.queues[q];
                            let keys = if queue.claim_texts.len() == queue.rows.len() {
                                &queue.claim_texts
                            } else {
                                &queue.rows
                            };
                            keys.iter().any(|text| {
                                key.same_row(&claim_row_key(
                                    &agent_doc_document::queue_projection::strip_in_progress_marker(
                                        text.trim(),
                                    ),
                                ))
                            })
                        })
                        .collect();
                    if let [only] = same_row_in.as_slice() {
                        return Some(*only);
                    }
                    if view.queues.len() == 1 {
                        return Some(0);
                    }
                    let single = |matches: &dyn Fn(usize) -> bool| -> Option<usize> {
                        let found: Vec<usize> =
                            (0..view.queues.len()).filter(|&q| matches(q)).collect();
                        match found.as_slice() {
                            [only] => Some(*only),
                            _ => None,
                        }
                    };
                    if claim.identity.is_id_backed() && !claim.tracked_item_aliases.is_empty() {
                        let aliases: HashSet<QueueItemIdentity> = claim
                            .tracked_item_aliases
                            .iter()
                            .map(|alias| claim_identity(alias))
                            .collect();
                        if let Some(q) =
                            single(&|q| queue_live[q].iter().any(|id| aliases.contains(id)))
                        {
                            return Some(q);
                        }
                    }
                    match &claim.anchor {
                        Some(anchor) => {
                            let anchored: HashSet<QueueItemIdentity> = anchor
                                .heads
                                .iter()
                                .map(|head| claim_identity(head))
                                .collect();
                            single(&|q| {
                                queue_live[q].iter().any(|id| anchored.contains(id))
                                    || queue_struck[q].iter().any(|id| anchored.contains(id))
                            })
                        }
                        None => single(&|q| {
                            queue_live[q]
                                .iter()
                                .any(|id| is_edit_continuation(&claim.identity, id))
                        }),
                    }
                })
                .collect();

        let held: HashSet<QueueItemIdentity> = self
            .claims
            .iter()
            .filter(|claim| claim.blocks_dispatch(now_secs))
            .map(|claim| claim.identity.clone())
            .collect();
        for (q, queue) in view.queues.iter().enumerate() {
            let members: Vec<bool> = assigned.iter().map(|a| *a == Some(q)).collect();
            if !members.iter().any(|member| *member) {
                continue;
            }
            outcome.followed.extend(self.follow_queue_edits(
                now_secs,
                queue,
                &members,
                &held,
                &closed_by_strike,
            ));
        }
        outcome
    }

    /// The single-queue body of [`Self::follow_edits_in_view`]: aligns the
    /// claims in `members` with `queue`'s live rows and re-anchors them on it.
    fn follow_queue_edits(
        &mut self,
        now_secs: u64,
        queue: &ClaimQueueRows,
        members: &[bool],
        held: &HashSet<QueueItemIdentity>,
        closed_by_strike: &dyn Fn(&QueueItemIdentity) -> bool,
    ) -> Vec<(String, String)> {
        use crate::queue_head_alignment::{
            QueueHeadPairing, normalize_queue_head_text, pair_queue_heads,
        };
        use agent_doc_document::queue_projection::{
            QueueOwnerProjection, owner_projection, strip_in_progress_marker,
        };
        let live_heads = &queue.rows;
        // Rows may carry the binary-owned lifecycle projection. Work text and
        // identity never include it; the exact owner annotation is kept apart
        // as row evidence (`#claimrowmigrate`).
        let display: Vec<String> = live_heads
            .iter()
            .map(|head| strip_in_progress_marker(head.trim()))
            .collect();
        // Identity follows the nest vector when the view has one. The anchor
        // still pairs on the visible row, markers stripped (`#nestlistlineage`).
        let claim_keys: Vec<String> = if queue.claim_texts.len() == live_heads.len() {
            queue.claim_texts.clone()
        } else {
            display.clone()
        };
        let row_owners: Vec<Option<QueueOwnerProjection>> = live_heads
            .iter()
            .map(|head| owner_projection(head))
            .collect();
        let norms: Vec<String> = display
            .iter()
            .map(|head| normalize_queue_head_text(head))
            .collect();
        let live: Vec<QueueItemIdentity> =
            claim_keys.iter().map(|head| claim_identity(head)).collect();
        let context: HashSet<QueueItemIdentity> = queue
            .context_claim_texts
            .iter()
            .map(|head| claim_identity(head))
            .collect();
        let families: Vec<QueueItemIdentity> = claim_keys
            .iter()
            .map(|head| effect_family_identity(head))
            .collect();

        // Per claim: the live lines it holds, and whether they are exclusive.
        // Exclusive lines were identified as THIS claim's row (by its anchor or
        // by its exact owner/generation projection), so a text-identical
        // sibling never joins them (`#claimrowmigrate`). Only a claim whose row
        // cannot be located (no anchor yet, or no anchored line survives) falls
        // back to every line with its identity.
        let mut pairings: Vec<(&Vec<String>, QueueHeadPairing)> = Vec::new();
        let mut descendants: Vec<Vec<usize>> = Vec::with_capacity(self.claims.len());
        let mut exclusive: Vec<bool> = Vec::with_capacity(self.claims.len());
        let mut owner_attested: Vec<bool> = Vec::with_capacity(self.claims.len());
        for (claim_idx, claim) in self.claims.iter().enumerate() {
            if !members[claim_idx] || !claim.blocks_dispatch(now_secs) {
                descendants.push(Vec::new());
                exclusive.push(false);
                owner_attested.push(false);
                continue;
            }
            // Never a line another live claim holds.
            let unheld = |n: &usize| live[*n] == claim.identity || !held.contains(&live[*n]);
            let mut anchored: Vec<usize> = Vec::new();
            if let Some(anchor) = &claim.anchor {
                let pairing = match pairings
                    .iter()
                    .position(|(heads, _)| **heads == anchor.heads)
                {
                    Some(index) => &pairings[index].1,
                    None => {
                        pairings.push((&anchor.heads, pair_queue_heads(&anchor.heads, &norms)));
                        &pairings[pairings.len() - 1].1
                    }
                };
                anchored.extend(
                    anchor
                        .slots
                        .iter()
                        .filter_map(|&slot| pairing.new_index_of(slot)),
                );
            }
            anchored.retain(unheld);
            let identity_lines: Vec<usize> = live
                .iter()
                .enumerate()
                .filter(|(_, id)| **id == claim.identity)
                .map(|(index, _)| index)
                .collect();
            // `#nestlistlineage`: the anchor pairs on the visible row, which
            // cannot tell identical leaves under different parents apart
            // (`#review` under PR 207 and under PR 212). While this claim's
            // exact nest vector is still live, a text-identical row with a
            // different vector is a new sibling, never this claim's edited row.
            // Following it moved a running worker's claim (and its 🚧 marker)
            // onto the operator's new row (sdk-dev 2026-11-04).
            if !identity_lines.is_empty() {
                anchored.retain(|&n| {
                    live[n] == claim.identity
                        || !identity_lines.iter().any(|&m| norms[m] == norms[n])
                });
            }
            // The visible `[#owner#generation]` annotation is the binary's own
            // projection of this exact attempt onto its row. Among the rows
            // that could be this claim's (anchored descendants, same-identity
            // lines, and effect-annotated copies of the same authored text),
            // exactly one attested row is the row; text alignment cannot tell
            // apart rows whose text is identical, the projection can.
            let family = effect_family_identity(&claim.item_text);
            let attested: Vec<usize> = row_owners
                .iter()
                .enumerate()
                .filter(|(_, owner)| {
                    owner.as_ref().is_some_and(|owner| {
                        owner.owner == claim.owner && owner.generation == claim.generation
                    })
                })
                .map(|(index, _)| index)
                .filter(unheld)
                .filter(|n| {
                    anchored.contains(n)
                        || identity_lines.contains(n)
                        || families[*n] == family
                        // `#parentscopedanswer`: the operator edited the
                        // claimed row's text (`#justdoit1p` -> `#justdoit`)
                        // and nothing else locates it. The exact attempt
                        // annotation on a row under the same parent is it.
                        || (anchored.is_empty()
                            && identity_lines.is_empty()
                            && same_claim_parent(&claim_keys[*n], &claim.item_text))
                })
                .collect();
            let (mut lines, is_exclusive) = if let [only] = attested.as_slice() {
                (vec![*only], true)
            } else if !anchored.is_empty() {
                (anchored, true)
            } else {
                (identity_lines, false)
            };
            lines.retain(unheld);
            lines.sort_unstable();
            lines.dedup();
            descendants.push(lines);
            exclusive.push(is_exclusive);
            owner_attested.push(matches!(attested.as_slice(), [_]));
        }
        drop(pairings);

        let mut proposals: Vec<(usize, usize)> = Vec::new();
        for (claim_idx, claim) in self.claims.iter().enumerate() {
            if !members[claim_idx] || !claim.blocks_dispatch(now_secs) {
                continue;
            }
            if context.contains(&claim.identity) {
                // A row that acquired children is now lineage context, not an
                // edited executable row. Its claim owns no descendant.
                continue;
            }
            let lines = &descendants[claim_idx];
            if lines.iter().any(|&n| live[n] == claim.identity) {
                // Still on (one of) its own line(s).
                continue;
            }
            if closed_by_strike(&claim.identity) && !owner_attested[claim_idx] {
                // `#claimfollowstruck`: its row was struck (completed). A strike
                // is never an edit, so no successor head inherits the claim,
                // whatever the structural alignment paired it with. An exact
                // owner/generation projection on one live descendant proves
                // that descendant is a different, still-owned sibling whose
                // binary effect annotation the claim must follow.
                continue;
            }
            if !live.contains(&claim.identity) {
                // `#claimidsurvives`: the row gained or lost its generated
                // `[#q-…]` (id backfill, follow-up id assignment, a projection or
                // merge repair) while the claim ran. That is the same row, whatever
                // the structural alignment made of it: a stale anchor, a moved
                // row, or a containment tie with an identical leaf elsewhere must
                // not orphan the claim and re-offer its row as new work.
                let key = claim_row_key(&claim.item_text);
                let same_row: Vec<usize> = claim_keys
                    .iter()
                    .enumerate()
                    .filter(|(n, _)| !held.contains(&live[*n]) && !context.contains(&live[*n]))
                    .filter(|(_, text)| key.same_row(&claim_row_key(text)))
                    .map(|(n, _)| n)
                    .collect();
                // Byte-identical copies of the row (a duplicated queue
                // section) share one identity and are still that one row;
                // the claim then holds every copy, as it does for duplicates
                // of an unchanged row.
                if let Some(&first) = same_row.first()
                    && same_row.iter().all(|&n| live[n] == live[first])
                {
                    proposals.push((claim_idx, first));
                    continue;
                }
            }
            if let Some(&first) = lines.first() {
                proposals.push((claim_idx, first));
                continue;
            }
            if live.contains(&claim.identity) {
                continue;
            }
            if !claim.identity.is_id_backed()
                && let Some(n) = moved_row_index(&claim.item_text, &claim_keys, &display, &live)
                && !held.contains(&live[n])
                && !context.contains(&live[n])
            {
                // `#claimfollowedit`: the row moved (a sibling reorder, a new
                // parent, a `- ### ` promotion or demotion) and neither its
                // anchor nor its owner projection located it. Its generated
                // `[#q-…]`, else its exact leaf text, names one row of this
                // queue: that row is this claim's row under its new nest
                // vector, never new work.
                proposals.push((claim_idx, n));
                continue;
            }
            if claim.identity.is_id_backed() {
                // Backlog reconciliation can retire an id-backed mirror while
                // leaving the exact operator-facing tracked-item prose as a
                // free-text queue head. This is not a fuzzy id/free-text edit:
                // the alias was captured from that id's tracked item when the
                // claim was created, and it must identify one unheld live row.
                let candidates: Vec<usize> = live
                    .iter()
                    .enumerate()
                    .filter(|(_, id)| !id.is_id_backed() && !held.contains(id))
                    .filter(|(_, id)| {
                        claim
                            .tracked_item_aliases
                            .iter()
                            .any(|alias| claim_identity(alias) == **id)
                    })
                    .map(|(idx, _)| idx)
                    .collect();
                if let [only] = candidates.as_slice() {
                    proposals.push((claim_idx, *only));
                }
                continue;
            }
            if claim.anchor.is_some() {
                // Anchored, and no line descends from it: the line closed.
                continue;
            }
            let candidates: Vec<usize> = live
                .iter()
                .enumerate()
                .filter(|(_, id)| !held.contains(id))
                .filter(|(_, id)| is_edit_continuation(&claim.identity, id))
                .map(|(idx, _)| idx)
                .collect();
            if let [only] = candidates.as_slice() {
                proposals.push((claim_idx, *only));
            }
        }
        let mut followed = Vec::new();
        for (claim_idx, head_idx) in &proposals {
            // Two orphaned claims landing on one line: never guess.
            if proposals
                .iter()
                .filter(|(_, h)| live[*h] == live[*head_idx])
                .count()
                != 1
            {
                continue;
            }
            let text = claim_keys[*head_idx].trim().to_string();
            let claim = &mut self.claims[*claim_idx];
            let previous = std::mem::replace(&mut claim.item_text, text.clone());
            claim.identity = live[*head_idx].clone();
            if !claim.followed_from.contains(&previous) {
                claim.followed_from.push(previous.clone());
                let excess = claim
                    .followed_from
                    .len()
                    .saturating_sub(FOLLOWED_FROM_LIMIT);
                claim.followed_from.drain(..excess);
            }
            claim.followed_generation = claim.generation;
            followed.push((previous, text));
        }

        // Re-anchor every live claim whose line is in view, so the next
        // alignment starts from this snapshot. A claim whose line is not in
        // view (a lagging disk read, or a closed line) keeps its anchor. An
        // exclusive claim keeps exactly its located lines; only an unlocated
        // claim holds every line with its identity.
        for (claim_idx, claim) in self.claims.iter_mut().enumerate() {
            if !members[claim_idx]
                || claim.unbound_reservation_expired(now_secs)
                || !live.contains(&claim.identity)
            {
                continue;
            }
            let mut slots = descendants[claim_idx].clone();
            if !exclusive[claim_idx] {
                slots.extend(
                    live.iter()
                        .enumerate()
                        .filter(|(_, id)| **id == claim.identity)
                        .map(|(index, _)| index),
                );
            }
            slots.sort_unstable();
            slots.dedup();
            claim.anchor = Some(ClaimAnchor {
                queue_id: queue.queue_id.clone(),
                heads: norms.clone(),
                slots,
            });
        }
        followed
    }

    /// Carry live claims across free-text promotion (`#freetextqueue`). Each
    /// `(source_head, id)` pair is an exact promotion receipt: free-text
    /// admission minted backlog `#id` from `source_head` and replaced the head
    /// with `do [#id]`. A live claim whose identity is exactly
    /// `claim_identity(source_head)` is re-keyed onto the `#id` head (same
    /// owner, generation, worker and expiry), so the promoted head stays claimed
    /// instead of resurfacing as unclaimed dispatch work. Moving rather than
    /// copying preserves the one-attempt/one-worker invariant; a retried exact
    /// promotion is an idempotent no-op. An `#id` head with any distinct live
    /// attempt is never taken over, even when its owner label happens to match.
    /// Returns
    /// `(source_head, id, owner)` per transferred claim.
    pub fn transfer_promoted(
        &mut self,
        now_secs: u64,
        promotions: &[(String, String)],
    ) -> Vec<(String, String, String)> {
        let mut transferred = Vec::new();
        for (source, id) in promotions {
            let id = id.trim().trim_start_matches('#').to_ascii_lowercase();
            if id.is_empty() {
                continue;
            }
            let source_identity = claim_identity(source);
            let Some(source_index) = self.claims.iter().position(|claim| {
                claim.identity == source_identity && claim.blocks_dispatch(now_secs)
            }) else {
                continue;
            };
            let source_claim = self.claims[source_index].clone();
            let target_text = format!("do [#{id}]");
            let target_identity = claim_identity(&target_text);
            if target_identity == source_identity {
                continue;
            }
            let target_index = self
                .claims
                .iter()
                .position(|claim| claim.identity == target_identity);
            match target_index {
                Some(index) if self.claims[index].blocks_dispatch(now_secs) => {
                    continue;
                }
                Some(index) => {
                    let existing = &mut self.claims[index];
                    existing.owner = source_claim.owner.clone();
                    existing.generation = source_claim.generation;
                    existing.state = source_claim.state;
                    existing.worker = source_claim.worker.clone();
                    existing.owner_session = source_claim.owner_session.clone();
                    existing.item_text = target_text;
                    existing.expires_at_secs =
                        existing.expires_at_secs.max(source_claim.expires_at_secs);
                    self.claims.remove(source_index);
                }
                None => {
                    let source = &mut self.claims[source_index];
                    if !source.followed_from.contains(&source.item_text) {
                        source.followed_from.push(source.item_text.clone());
                    }
                    source.followed_generation = source.generation;
                    source.identity = target_identity;
                    source.item_text = target_text;
                    source.anchor = None;
                }
            }
            transferred.push((source.clone(), id, source_claim.owner));
        }
        transferred
    }

    /// Carry live claims across binary-owned stable-id admission. Each pair is
    /// an exact `(before, after)` receipt from the prompt identity projector.
    /// Unlike ordinary edit following, this transition is allowed to change a
    /// legacy text key into its admitted `q-` identity in the same preflight
    /// pass, before dispatch membership is computed.
    pub fn transfer_prompt_identity_admissions(
        &mut self,
        now_secs: u64,
        admissions: &[(String, String)],
    ) -> Vec<(String, String, String)> {
        let mut transferred = Vec::new();
        for (source, target) in admissions {
            let source_identity = claim_identity(source);
            let target_identity = claim_identity(target);
            if source_identity == target_identity {
                continue;
            }
            let Some(mut source_index) = self.claims.iter().position(|claim| {
                claim.identity == source_identity && claim.blocks_dispatch(now_secs)
            }) else {
                continue;
            };
            if let Some(target_index) = self
                .claims
                .iter()
                .position(|claim| claim.identity == target_identity)
            {
                if self.claims[target_index].blocks_dispatch(now_secs) {
                    continue;
                }
                self.claims.remove(target_index);
                source_index = self
                    .claims
                    .iter()
                    .position(|claim| claim.identity == source_identity)
                    .expect("source claim remains after removing a distinct target");
            }
            let claim = &mut self.claims[source_index];
            if !claim.followed_from.contains(&claim.item_text) {
                claim.followed_from.push(claim.item_text.clone());
            }
            claim.followed_generation = claim.generation;
            claim.identity = target_identity;
            claim.item_text = target.clone();
            claim.anchor = None;
            transferred.push((source.clone(), target.clone(), claim.owner.clone()));
        }
        transferred
    }

    /// Owner of every active claim, by identity (after any
    /// [`Self::follow_edits`] the caller applied).
    pub fn owners(
        &self,
        now_secs: u64,
        live_heads: Option<&HashSet<QueueItemIdentity>>,
    ) -> std::collections::HashMap<QueueItemIdentity, String> {
        self.active(now_secs, live_heads)
            .into_iter()
            .map(|claim| (claim.identity.clone(), claim.owner.clone()))
            .collect()
    }

    /// Drop expired and closed claims. Returns how many were removed.
    pub fn prune(
        &mut self,
        now_secs: u64,
        live_heads: Option<&HashSet<QueueItemIdentity>>,
    ) -> usize {
        self.prune_detailed(now_secs, live_heads).len()
    }

    /// [`Self::prune`], returning each dropped claim and why.
    pub fn prune_detailed(
        &mut self,
        now_secs: u64,
        live_heads: Option<&HashSet<QueueItemIdentity>>,
    ) -> Vec<(QueueClaim, ClaimPruneCause)> {
        let mut pruned = Vec::new();
        let mut kept = Vec::with_capacity(self.claims.len());
        for mut claim in std::mem::take(&mut self.claims) {
            if claim.state != QueueClaimState::Lost && claim.unbound_reservation_expired(now_secs) {
                claim.project_expiry(now_secs);
                if claim.state == QueueClaimState::Lost {
                    pruned.push((claim.clone(), ClaimPruneCause::Expired));
                }
                kept.push(claim);
            } else if !claim.native_spawn_result_required()
                && live_heads.is_some_and(|live| !live.contains(&claim.identity))
            {
                pruned.push((claim, ClaimPruneCause::Closed));
            } else {
                kept.push(claim);
            }
        }
        self.claims = kept;
        pruned
    }

    /// End the attempts of rows a strike closed (`#strikeretires`),
    /// at the strike's own successor rather than at the next closeout prune.
    ///
    /// A claim is dropped when its identity is in `struck`, has no live row
    /// in `live` (a mirror copy or duplicate keeps its attempt). The strike is
    /// terminal document authority for every expiry-adjusted attempt state;
    /// no claim can reopen it. Returns the dropped claims with their
    /// expiry-adjusted state.
    pub fn retire_struck(
        &mut self,
        now_secs: u64,
        struck: &HashSet<QueueItemIdentity>,
        live: &HashSet<QueueItemIdentity>,
    ) -> Vec<QueueClaim> {
        let mut retired = Vec::new();
        let mut kept = Vec::with_capacity(self.claims.len());
        for claim in std::mem::take(&mut self.claims) {
            let mut adjusted = claim.clone();
            adjusted.project_expiry(now_secs);
            if struck.contains(&claim.identity)
                && !live.contains(&claim.identity)
                && !struck_row_reopened_by_claim(Some(&adjusted))
            {
                retired.push(adjusted);
            } else {
                kept.push(claim);
            }
        }
        self.claims = kept;
        retired
    }

    /// The claimed identities a drainability computation must skip.
    pub fn claimed_items(
        &self,
        now_secs: u64,
        live_heads: Option<&HashSet<QueueItemIdentity>>,
    ) -> ClaimedQueueItems {
        ClaimedQueueItems(
            self.active(now_secs, live_heads)
                .into_iter()
                .map(|claim| claim.identity.clone())
                .collect(),
        )
    }
}

/// The identity a claim on `item` keys on: the shared queue-head work
/// identity ([`queue_prompt_stable_identity`]). Every claim comparison — the ledger,
/// [`ClaimedQueueItems::claims`], live-head closure, dispatch membership —
/// goes through this one function.
///
/// A nest vector (`root: …: item`, `#nestlistlineage`) is one free-text key.
/// The same bare `#tag` under two parents is two claims. The word `pick`
/// under a leading `#parent:` is two claims as well
/// (`#sharedleafclaimidentity`). A leading intent tag whose remainder is
/// other work (`#subagents: #gh-fix <url>`) stays on the authored semantic
/// identity. A binary-admitted trailing `[#q-…]` becomes the identity for
/// otherwise free-text work.
pub fn claim_identity(item: &str) -> QueueItemIdentity {
    // Publication state is binary-owned attempt metadata. Normalize both the
    // canonical `effect state` form and the historical `state effect state`
    // form before keying the row, while retaining `⟦effect:N⟧` as the distinct
    // occurrence identity.
    let normalized =
        crate::document_queue::render_queue_effect_report_state_annotation(item.trim(), None);
    let trimmed = normalized.trim();
    // The colons in a generated follow-up are its title and owner label.
    // Keep its own admitted id before nest-vector inference, including
    // after an external blocker prefixes a temporary backlog link.
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(trimmed)
        .lines()
        .next()
        .unwrap_or_default();
    let bracketed_segments = std::iter::once(work).chain(
        work.match_indices(": [#")
            .map(|(start, _)| &work[start + 2..]),
    );
    if bracketed_segments
        .map(|segment| crate::handback_followups::parked_row_work(segment).unwrap_or(segment))
        .any(|segment| agent_doc_element_queue::followup_origin_reference(segment).is_some())
        && let Some(id) = agent_doc_element_queue::generated_queue_prompt_id(work)
    {
        return QueueItemIdentity::FreeText(format!("queue-id:{id}"));
    }
    if let Some(identity) = nest_vector_claim_identity(trimmed) {
        return identity;
    }
    queue_prompt_stable_identity(trimmed)
}

/// The stable row identity of a claim text across generated-id assignment
/// (`#claimidsurvives`).
///
/// A binary-generated trailing `[#q-…]` changes [`claim_identity`]: a
/// free-text row keys on `queue-id:q-…` once it has one, and a nest vector
/// carries the id in its text. Id backfill, follow-up id assignment,
/// projection and merge repairs add or drop that id on a row whose work did
/// not change, so a running claim must not lose its row when they do. This key
/// is the row's identity with the generated id (and the projection prefix and
/// tree glyphs [`claim_identity`] already strips) removed, plus that id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimRowKey {
    /// [`claim_identity`] of the text without its generated `[#q-…]`.
    pub authored: QueueItemIdentity,
    /// The generated `[#q-…]` id, lowercased, when the row carries one.
    pub generated_id: Option<String>,
}

impl ClaimRowKey {
    /// Whether two texts name one queue row: the same authored identity, and
    /// no two different generated ids. A row that gains or loses its id is the
    /// same row; two rows with different ids are distinct occurrences even
    /// when their authored text is identical.
    pub fn same_row(&self, other: &ClaimRowKey) -> bool {
        self.authored == other.authored
            && match (&self.generated_id, &other.generated_id) {
                (Some(left), Some(right)) => left == right,
                _ => true,
            }
    }
}

/// [`ClaimRowKey`] of `item`.
pub fn claim_row_key(item: &str) -> ClaimRowKey {
    let normalized =
        crate::document_queue::render_queue_effect_report_state_annotation(item.trim(), None);
    let trimmed = normalized.trim();
    let generated_id = agent_doc_element_queue::generated_queue_prompt_id(trimmed);
    let authored = match generated_id {
        Some(_) => claim_identity(
            &agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(trimmed),
        ),
        None => claim_identity(trimmed),
    };
    ClaimRowKey {
        authored,
        generated_id,
    }
}

/// Whether claim texts `left` and `right` name the same queue row
/// (`#claimidsurvives`): one claim identity, or one row that gained or lost
/// its generated `[#q-…]` ([`ClaimRowKey::same_row`]).
pub fn same_claim_row(left: &str, right: &str) -> bool {
    claim_identity(left) == claim_identity(right)
        || claim_row_key(left).same_row(&claim_row_key(right))
}

/// Free-text identity of a nest vector, when `text` is one.
///
/// `queue_head_identity` strips a leading `#id:` as an intent tag, so
/// `#parent: #rebase` would collapse to `rebase` and every nested copy would
/// share one claim. The choice word `pick` collapses the same way
/// (`#choicetermcheck: pick`, `#sharedleafclaimidentity`). A URL or prose
/// ancestor is kept whole. A routing tag in front of other work is left to
/// [`queue_head_identity`].
fn nest_vector_claim_identity(text: &str) -> Option<QueueItemIdentity> {
    let head = agent_doc_element_queue::subprompts::head_without_subprompts(text);
    // `#pipeprompt`: the ` |` operator is not part of the work identity.
    let head = agent_doc_element_queue::pipe::strip_edge_marker(head);
    // `#stageagentharness`: stage settings are launch policy, not work.
    let head = agent_doc_element_queue::stage_settings::strip_stage_settings(&head);
    let head = agent_doc_element_queue::strip_priority_markers(head.trim());
    let head = head.trim();
    // `do [#id]: note` is an annotated directive, not a nest vector.
    if head.to_ascii_lowercase().starts_with("do ") {
        return None;
    }
    let (ancestors, leaf) = head.rsplit_once(": ")?;
    let ancestors = ancestors.trim();
    let leaf = leaf.trim();
    if ancestors.is_empty() || leaf.is_empty() {
        return None;
    }
    let stripped = agent_doc_element_queue::strip_intent_tags(head);
    let leaf_is_bare_id = leaf.starts_with('#')
        && !leaf[1..]
            .chars()
            .any(|ch| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'));
    // `#parent: pick` is one claim per parent. Any other free-text remainder
    // of a leading intent tag stays stripped.
    let leaf_keeps_parent = leaf_is_bare_id || leaf.eq_ignore_ascii_case("pick");
    if stripped != head {
        let keeps_parent = if stripped.contains(": ") {
            // `#parent: child: #rebase` keeps every ancestor. `#gh-fix: see: the
            // bug` is a tagged line whose work contains a colon. A `pick` leaf
            // keeps its parents the same way (`#sharedleafclaimidentity`).
            head.matches(": ").count() >= 2 && leaf_keeps_parent
        } else {
            stripped == leaf && leaf_keeps_parent
        };
        if !keeps_parent {
            return None;
        }
    }
    Some(QueueItemIdentity::FreeText(
        agent_doc_element_queue::normalize_multiline_dedup_text(head),
    ))
}

/// Work identity of the queue row at `index` (`#nestlistlineage`).
///
/// A nested executable leaf that is not a tracked directive keys as its nest
/// vector. Every other row keys as [`claim_identity`] of its marker-stripped
/// text. `None` when `index` is not a prompt row.
///
/// A completed row beside a live prompt of that same identity is not the live
/// claim (`#nostuckidentity`). Strike unwrapping would otherwise make
/// `~~#adversarial-pr~~` and `📥 #adversarial-pr` one key, so admission sees
/// `bare` and `🟡` together, rolls the claim back, and holds dispatch. The
/// live row keeps the work identity. The struck copy takes a residue identity
/// that is not a queue head. A struck row with no live sibling keeps the work
/// identity, so retirement and missing-row repair still see it and do not
/// insert another row.
pub fn claim_identity_at(
    entries: &[crate::document_queue::QueueEntry],
    index: usize,
) -> Option<QueueItemIdentity> {
    let text = crate::document_queue::lineage_claim_text(entries, index)?;
    // `#childanswertree`: the generated `[#q-…]` lands in the same write as
    // the response tree. That write takes a nested leaf out of the executable
    // set before follow can retarget the claim, so the ledger still holds the
    // pre-admission nest vector. Key that nested leaf as that vector. A
    // top-level row has already followed onto its `[#q-…]`, and stripping it
    // paints the row reconciling.
    let own_indent = match entries.get(index) {
        Some(crate::document_queue::QueueEntry::Prompt(prompt)) => Some(prompt.indent),
        _ => None,
    };
    let nested_under_response = own_indent.is_some_and(|indent| {
        crate::document_queue::entry_is_group_parent(entries, index)
            && !crate::document_queue::entry_has_work_descendant(entries, index)
            && entries.iter().take(index).any(|earlier| {
                matches!(
                    earlier,
                    crate::document_queue::QueueEntry::Prompt(parent)
                        | crate::document_queue::QueueEntry::Completed(parent)
                        if parent.indent < indent
                )
            })
    });
    let text = if nested_under_response {
        agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(&text)
    } else {
        text
    };
    let identity = claim_identity(&text);
    if struck_beside_live_sibling(entries, index, &identity) {
        return Some(struck_beside_live_residue(&identity));
    }
    Some(identity)
}

/// `true` when `index` is a completed row and another prompt in this same
/// queue body has `identity` as its base claim key.
///
/// The sibling is keyed with [`claim_identity`] of its lineage, never
/// [`claim_identity_at`], so this cannot recurse and a residue cannot count as
/// the live work.
fn struck_beside_live_sibling(
    entries: &[crate::document_queue::QueueEntry],
    index: usize,
    identity: &QueueItemIdentity,
) -> bool {
    if !matches!(
        entries.get(index),
        Some(crate::document_queue::QueueEntry::Completed(_))
    ) {
        return false;
    }
    entries.iter().enumerate().any(|(other, entry)| {
        other != index
            && matches!(entry, crate::document_queue::QueueEntry::Prompt(_))
            && crate::document_queue::lineage_claim_text(entries, other)
                .is_some_and(|text| claim_identity(&text) == *identity)
    })
}

/// Residue key for a struck row that shares its work text with a live sibling.
///
/// Built directly, not through [`claim_identity`], so normalization cannot
/// fold it back onto the live claim.
fn struck_beside_live_residue(identity: &QueueItemIdentity) -> QueueItemIdentity {
    let key = match identity {
        QueueItemIdentity::Id(id) => format!("struck-beside-live:id:{id}"),
        QueueItemIdentity::FreeText(text) => format!("struck-beside-live:text:{text}"),
    };
    QueueItemIdentity::FreeText(key)
}

/// `#userpromptbacklog`: open backlog item text equals a live user-prompt
/// row's own work sentence. The prompt's lineage identity and `do [#id]`
/// are one work class. One claim holds every identity in the class.
///
/// The prompt key stays its nest vector. The directive stays its id. Equality
/// is the row's own sentence after attempt-projection stripping, not a guess
/// from stored claim text. A done backlog item does not link. The first open
/// item wins when two items share a sentence.
pub fn user_prompt_backlog_identity_classes(content: &str) -> Vec<HashSet<QueueItemIdentity>> {
    // `#claudestopbudget`: read by every claim-hold projection of one pass.
    type Classes = std::sync::Arc<Vec<HashSet<QueueItemIdentity>>>;
    thread_local! {
        static MEMO: std::cell::RefCell<agent_doc_element::content_memo::ContentMemo<Classes>> =
            const {
                std::cell::RefCell::new(agent_doc_element::content_memo::ContentMemo::new(
                    4 * 1024,
                    4,
                    8 * 1024 * 1024,
                ))
            };
    }
    crate::nested_claim_steer::memoized_under_steer(&MEMO, content, |content| {
        std::sync::Arc::new(user_prompt_backlog_identity_classes_uncached(content))
    })
    .as_ref()
    .clone()
}

fn user_prompt_backlog_identity_classes_uncached(content: &str) -> Vec<HashSet<QueueItemIdentity>> {
    let Ok(components) = agent_doc_element::element::parse(content) else {
        return Vec::new();
    };
    let Ok(graph) = crate::queue_set::QueueSet::parse(content, &components) else {
        return Vec::new();
    };
    let mut rows: Vec<(QueueItemIdentity, String, Option<String>)> = Vec::new();
    for block in graph.blocks() {
        let entries = crate::nested_claim_steer::expand_slice_if_installed(&block.entries);
        for index in crate::document_queue::executable_prompt_indexes(entries.as_ref()) {
            if crate::free_text_admission::entry_is_operator_reply_slot(entries.as_ref(), index) {
                continue;
            }
            let Some(identity) = claim_identity_at(entries.as_ref(), index) else {
                continue;
            };
            let crate::document_queue::QueueEntry::Prompt(prompt) = &entries[index] else {
                continue;
            };
            let sentence = crate::queue_response::normalize_for_answer_match(
                &crate::free_text_admission::admitted_prompt_text(prompt),
            );
            let parked_key = parked_resume_key(entries.as_ref(), index, &prompt.text);
            rows.push((identity, sentence, parked_key));
        }
    }
    if rows.is_empty() {
        return Vec::new();
    }
    let mut seen_sentences = HashSet::new();
    let mut classes = Vec::new();
    for component in &components {
        if !agent_doc_element::element::is_backlog_component(&component.name) {
            continue;
        }
        let (_, items, _) =
            agent_doc_element_backlog::backlog::parse_items(component.content(content));
        for item in items {
            if item.state == agent_doc_element_backlog::backlog::PendingState::Done {
                continue;
            }
            let sentence = crate::queue_response::normalize_for_answer_match(&item.text);
            if sentence.is_empty() || item.id.is_empty() || !seen_sentences.insert(sentence.clone())
            {
                continue;
            }
            let directive = claim_identity(&format!("do [#{}]", item.id));
            let mut class = HashSet::new();
            for (identity, row_sentence, _) in &rows {
                let same_sentence = !identity.is_id_backed()
                    && !row_sentence.is_empty()
                    && row_sentence == &sentence;
                if identity == &directive || same_sentence {
                    class.insert(identity.clone());
                }
            }
            if class.len() >= 2 {
                classes.push(class);
            }
        }
    }
    // Two `wait-` resumes that quote one parked row, plus that row, are one
    // claim. A `do [#id]` mirror's own text is not the parked key.
    let mut by_key: HashMap<String, Vec<String>> = HashMap::new();
    for (id, key) in crate::external_blocker_handback::open_resume_keys(content) {
        by_key.entry(key).or_default().push(id);
    }
    for (key, ids) in by_key {
        let mut class = HashSet::new();
        for id in &ids {
            class.insert(claim_identity(&format!("do [#{id}]")));
        }
        for (identity, _, row_key) in &rows {
            if row_key.as_deref() == Some(key.as_str()) {
                class.insert(identity.clone());
            }
        }
        if class.len() >= 2 {
            classes.push(class);
        }
    }
    classes
}

/// Parked-row key of a live row, or `None` for a `do [#id]` resume mirror.
fn parked_resume_key(
    entries: &[crate::document_queue::QueueEntry],
    index: usize,
    prompt_text: &str,
) -> Option<String> {
    if crate::external_blocker_handback::resume_mirror_id(prompt_text).is_some() {
        return None;
    }
    crate::document_queue::resume_nest_text(entries, index)
        .map(|text| crate::external_blocker_handback::parked_row_key(&text))
}

/// A live claim that already holds `identity`'s user-prompt / backlog class
/// (`#userpromptbacklog`). The same identity is not a holder: that refresh
/// stays on [`QueueClaimLedger::claim_in_session_with_generation_floor`].
/// A lost attempt does not hold the class.
pub fn user_prompt_backlog_dispatch_holder<'a>(
    claims: &'a [QueueClaim],
    identity: &QueueItemIdentity,
    classes: &[HashSet<QueueItemIdentity>],
    now_secs: u64,
) -> Option<&'a QueueClaim> {
    if classes.is_empty() {
        return None;
    }
    claims.iter().find(|claim| {
        &claim.identity != identity
            && claim.blocks_dispatch(now_secs)
            && classes
                .iter()
                .any(|class| class.contains(identity) && class.contains(&claim.identity))
    })
}

/// Keep the first head of each [`user_prompt_backlog_identity_classes`] class.
/// Heads in no class pass through, in order. A `do [#wait-id]` resume mirror
/// is then dropped when its parked row is still in the document.
pub fn one_user_prompt_backlog_head(content: &str, heads: &[String]) -> Vec<String> {
    let kept =
        filter_user_prompt_backlog_heads(&user_prompt_backlog_identity_classes(content), heads);
    suppress_parked_row_resume_spawns(content, &kept)
}

/// [`one_user_prompt_backlog_head`] for classes the caller already computed.
pub fn filter_user_prompt_backlog_heads(
    classes: &[HashSet<QueueItemIdentity>],
    heads: &[String],
) -> Vec<String> {
    if classes.is_empty() || heads.len() < 2 {
        return heads.to_vec();
    }
    let mut seen = vec![false; classes.len()];
    let mut out = Vec::with_capacity(heads.len());
    for head in heads {
        let identity = claim_identity(head);
        let mut membership = Vec::new();
        for (index, class) in classes.iter().enumerate() {
            if class.contains(&identity) {
                membership.push(index);
            }
        }
        if membership.is_empty() {
            out.push(head.clone());
            continue;
        }
        if membership.iter().any(|index| seen[*index]) {
            // A user-prompt class keeps its first head. A class of only
            // parked-resume ids keeps the named row when a `do [#id]` mirror
            // was listed first; the mirror itself still yields.
            let held_by_prose_class = membership
                .iter()
                .any(|index| seen[*index] && classes[*index].iter().any(|id| !id.is_id_backed()));
            if held_by_prose_class
                || crate::external_blocker_handback::resume_mirror_id(head).is_some()
            {
                continue;
            }
        }
        for index in membership {
            seen[index] = true;
        }
        out.push(head.clone());
    }
    out
}

/// Drop a `do [#id]` mirror of an open parked-row resume when that row is
/// still in the document (live or completed), or when an earlier mirror of
/// the same parked key was already kept.
///
/// The named row stays. Its claim identity may be the wait id the mirror
/// names. When the named row is gone, the first mirror of that key stays so
/// the parked work is not lost (`#externalblockerhandback`).
pub fn suppress_parked_row_resume_spawns(content: &str, heads: &[String]) -> Vec<String> {
    if heads.is_empty() {
        return Vec::new();
    }
    let resumes = crate::external_blocker_handback::open_resume_keys(content);
    if resumes.is_empty() {
        return heads.to_vec();
    }
    let represented = crate::external_blocker_handback::represented_parked_keys(content);
    let mut kept_orphan = HashSet::new();
    let mut out = Vec::with_capacity(heads.len());
    for head in heads {
        if let Some(id) = crate::external_blocker_handback::resume_mirror_id(head)
            && let Some(key) = resumes.get(&id)
            && (represented.contains(key) || !kept_orphan.insert(key.clone()))
        {
            continue;
        }
        out.push(head.clone());
    }
    out
}

/// Whether completion cell item `cell_item` is queue row `row_text`'s own work
/// (`#queueworkevidence`).
///
/// `claim_identity` keys `do [#id]` plus any further text as id `id`, the same
/// identity as the parent row `do [#id]`. A cell matches a row only when the
/// completion-heading form of its item equals that form of the row's own work
/// (attempt-projection prefix stripped). The parent-line fallback is retained
/// only for a legacy folded row; canonical context parents never reach this
/// executable-row predicate. A longer line sharing only the id does not match.
///
/// Preflight stamps `⟦effect:N⟧` and a generated `[#q-…]` onto a row after
/// `report-complete` recorded the cell from the claim's nest vector. Those
/// occurrence annotations keep equal leaves under different parents distinct,
/// but they are not part of the work the cell names (`#queueeffectidentity`).
pub fn completion_evidence_matches_row(cell_item: &str, row_text: &str) -> bool {
    let cell = agent_doc_document::subagent_completion::heading_item_text(cell_item);
    completion_row_heading_forms_match(&cell, row_text)
        || completion_row_heading_forms_match(
            &cell,
            &completion_row_without_occurrence_annotations(row_text),
        )
}

/// Completion cells' items, indexed so a row is matched against all of them
/// at once: `index.matches_row(row)` equals
/// `items.iter().any(|item| completion_evidence_matches_row(item, row))`.
///
/// `#incrementalreconcile`: a row matches a cell when the cell's heading text
/// is one of the row's four heading forms, so the row's forms are derived
/// once per row instead of once per (row, cell) pair.
#[derive(Debug, Clone, Default)]
pub struct CompletionEvidenceIndex {
    cells: std::collections::HashSet<String>,
}

impl CompletionEvidenceIndex {
    pub fn new<'a>(items: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            cells: items
                .into_iter()
                .map(agent_doc_document::subagent_completion::heading_item_text)
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// Whether any indexed cell names `row_text`
    /// ([`completion_evidence_matches_row`]).
    pub fn matches_row(&self, row_text: &str) -> bool {
        if self.cells.is_empty() {
            return false;
        }
        let (full, head) = completion_row_heading_forms(row_text);
        if self.cells.contains(&full) || self.cells.contains(&head) {
            return true;
        }
        let (full, head) =
            completion_row_heading_forms(&completion_row_without_occurrence_annotations(row_text));
        self.cells.contains(&full) || self.cells.contains(&head)
    }
}

fn completion_row_heading_forms_match(cell: &str, row_text: &str) -> bool {
    let (full, head) = completion_row_heading_forms(row_text);
    cell == full || cell == head
}

/// Row work with binary occurrence annotations removed: `⟦effect:N⟧`, the
/// report-state suffix (`⟦published⟧`, `⟦local⟧`, `⟦published+local⟧`) and a
/// generated `[#q-…]`. Authored ids and the parent nest vector stay.
///
/// `#q-ec7db1a1e445`: `report-complete --publication-state published` paints
/// `⟦published⟧` after the row's `[#q-…]` in the same write that adds the
/// completion cell. The cell names the work without it, so a matcher that kept
/// the suffix found no hand-back and the row's response said "No hand-back is
/// recorded in this document" beside the hand-back itself.
pub fn completion_row_without_occurrence_annotations(row_text: &str) -> String {
    let stripped = agent_doc_element_queue::strip_attempt_projection_prefix(row_text);
    let without_state =
        agent_doc_element_queue::strip_queue_report_state_annotation(stripped.trim());
    let without_effect = crate::document_queue::strip_queue_effect_annotation(without_state);
    let without_state =
        agent_doc_element_queue::strip_queue_report_state_annotation(without_effect.trim());
    agent_doc_element_queue::strip_queue_prompt_stable_id_annotation(without_state)
}

/// Heading forms of a row's own work, plus the parent-line compatibility form
/// for a legacy folded row. Both remove the attempt projection first.
fn completion_row_heading_forms(row_text: &str) -> (String, String) {
    let stripped = agent_doc_element_queue::strip_attempt_projection_prefix(row_text).trim();
    let head = agent_doc_element_queue::subprompts::head_without_subprompts(stripped).trim();
    (
        agent_doc_document::subagent_completion::heading_item_text(stripped),
        agent_doc_document::subagent_completion::heading_item_text(head),
    )
}

/// The claim identity of `item`'s authored work with any trailing
/// `⟦effect:N⟧` suffix removed: equal for a row, its effect-annotated
/// successor, and its text-identical siblings (`#claimrowmigrate`).
fn effect_family_identity(item: &str) -> QueueItemIdentity {
    claim_identity(&crate::document_queue::strip_queue_effect_annotation(
        item.trim(),
    ))
}

/// Binary attestation key for one exact generated claim attempt and its
/// immutable worker binding. Every producer and verifier uses this function so
/// a receipt cannot become authoritative merely by carrying a nonempty token.
pub fn completion_attestation_key(
    identity: &QueueItemIdentity,
    owner: &str,
    generation: u64,
    claimed_at_secs: u64,
    worker_id: &str,
) -> Result<String, serde_json::Error> {
    let identity = serde_json::to_string(identity)?;
    Ok(agent_doc_hash::content_hash(&format!(
        "{identity}\n{owner}\n{generation}\n{claimed_at_secs}\n{worker_id}"
    )))
}

/// The stable CLI handle for a queue claim. Only a structurally id-backed head
/// collapses to `#id`; an id mentioned later in free text remains verbatim so
/// dispatch, admission, and closeout agree on the line's identity (GH #182).
///
/// A legacy folded head keeps its parent handle for compatibility. Canonical
/// nested work passes one executable leaf here; its lineage is resolved by the
/// queue view before this display handle is formed.
pub fn claim_item_handle(item: &str) -> String {
    match claim_identity(item) {
        QueueItemIdentity::Id(id) => format!("#{id}"),
        QueueItemIdentity::FreeText(_) => {
            agent_doc_element_queue::subprompts::head_without_subprompts(item.trim())
                .trim()
                .to_string()
        }
    }
}

/// A claim selector naming a tracked id carried by more than one claim
/// (`#reportcompleteselector`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmbiguousClaimSelector {
    pub selector: String,
    pub id: String,
    /// The claimed item text of every matching claim, in ledger order.
    pub candidates: Vec<String>,
}

impl std::fmt::Display for AmbiguousClaimSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "queue item selector {:?} names id `#{}`, which {} claims carry; pass one claimed row's exact text with --item:",
            self.selector,
            self.id,
            self.candidates.len(),
        )?;
        for candidate in &self.candidates {
            write!(f, "\n  - {candidate}")?;
        }
        Ok(())
    }
}

impl std::error::Error for AmbiguousClaimSelector {}

/// The tracked id a claim selector names (`#reportcompleteselector`): the
/// row id of [`claim_row_id`], or a bare id word (`lazilyreleasedecision`).
pub fn claim_selector_id(selector: &str) -> Option<String> {
    if let Some(id) = claim_row_id(selector) {
        return Some(id);
    }
    let bare = selector.trim();
    (!bare.is_empty()
        && bare
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')))
    .then(|| bare.to_ascii_lowercase())
}

/// The tracked id a queue row's text carries (`#reportcompleteselector`):
/// its id-backed claim identity; else, after the attempt projection and
/// markers, the id of a nest vector's leaf (`parent: do [#id]`); else the id
/// of the row's own head (`[#id] prose: more prose`, which keys as a
/// free-text nest vector). `None` for free-text work naming no id.
pub fn claim_row_id(text: &str) -> Option<String> {
    if let QueueItemIdentity::Id(id) = claim_identity(text) {
        return Some(id);
    }
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(text);
    let head = agent_doc_element_queue::subprompts::head_without_subprompts(work);
    let head = agent_doc_element_queue::strip_priority_markers(head.trim());
    let head = head.trim();
    let id_of = |text: &str| match QueueItemIdentity::from_prompt(text.trim()) {
        QueueItemIdentity::Id(id) => Some(id),
        QueueItemIdentity::FreeText(_) => None,
    };
    head.rsplit_once(": ")
        .and_then(|(_, leaf)| id_of(leaf))
        .or_else(|| id_of(head))
        // A binary-admitted trailing `[#q-…]` names otherwise free-text work.
        .or_else(|| queue_prompt_stable_id(head))
}

/// `#claimfollowedit`: the one row of a queue that is the claimed row moved to
/// another place, when the claim's own nest vector is no longer live.
///
/// A nested row's claim identity is its nest vector (`parent: leaf`), so
/// re-parenting it, or promoting it to a top-level `- ### ` row, changes that
/// identity without changing the row. The row is found by, in order:
///
/// 1. its binary-generated `[#q-…]`: exactly one row of the queue carries the
///    claim's id. The id is the row's occurrence identity and travels with the
///    row, so this also covers a row whose text was edited while it moved.
/// 2. its exact leaf: exactly one row's visible text, markers stripped, is the
///    claim text itself or its last nest-vector segment, and no two different
///    generated ids disagree. The leaf must carry at least eight
///    alphanumerics, and a bare `#id` or `pick` leaf never qualifies: those
///    leaves name work on their parent (`#review` under a pull request,
///    `#sharedleafclaimidentity`), so the same leaf under another parent is
///    other work.
///
/// Anything else (no match, or two candidates) is not guessed.
fn moved_row_index(
    claim_text: &str,
    claim_keys: &[String],
    display: &[String],
    live: &[QueueItemIdentity],
) -> Option<usize> {
    let claim = claim_row_key(claim_text);
    if let Some(id) = &claim.generated_id {
        let carrying: Vec<usize> = claim_keys
            .iter()
            .enumerate()
            .filter(|(_, key)| claim_row_key(key).generated_id.as_ref() == Some(id))
            .map(|(n, _)| n)
            .collect();
        return match carrying.as_slice() {
            [only] => Some(*only),
            _ => None,
        };
    }
    let normalized = |text: &str| {
        let text =
            crate::document_queue::render_queue_effect_report_state_annotation(text.trim(), None);
        let text = agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(&text);
        agent_doc_element_queue::normalize_multiline_dedup_text(
            &agent_doc_element_queue::strip_priority_markers(text.trim()),
        )
    };
    let claim_norm = normalized(claim_text);
    let matching: Vec<usize> = display
        .iter()
        .enumerate()
        .filter(|(n, row)| {
            let leaf = normalized(row);
            if leaf.chars().filter(|ch| ch.is_alphanumeric()).count() < 8
                || leaf_keeps_parent(&leaf)
            {
                return false;
            }
            let same_leaf = claim_norm == leaf || claim_norm.ends_with(&format!(": {leaf}"));
            let row_id = claim_row_key(&claim_keys[*n]).generated_id;
            same_leaf && (row_id.is_none() || claim.generated_id.is_none())
        })
        .map(|(n, _)| n)
        .collect();
    match matching.as_slice() {
        // The row's own identity is not the claim's (the caller checked), so
        // this is the same leaf under a different nest vector.
        [only] if !live[*only].is_id_backed() => Some(*only),
        _ => None,
    }
}

/// Whether a leaf names work on its parent rather than standalone work: a
/// bare `#id` or the choice word `pick` (`#sharedleafclaimidentity`).
fn leaf_keeps_parent(leaf: &str) -> bool {
    let leaf = leaf.trim();
    leaf.eq_ignore_ascii_case("pick")
        || (leaf.starts_with('#')
            && leaf[1..]
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
}

/// Whether two nested claim keys (`parent: …: leaf`) name rows under the same
/// parent (`#parentscopedanswer`). A top-level key has no parent and never
/// matches.
fn same_claim_parent(left: &str, right: &str) -> bool {
    let parent = |key: &str| {
        key.trim()
            .rsplit_once(": ")
            .map(|(parent, _)| claim_identity(parent))
    };
    parent(left).is_some_and(|left| Some(left) == parent(right))
}

/// Whether `new` is the same free-text work as `old` with a note appended,
/// prepended, or removed at a word boundary (`#claimfollowsedit`): one
/// normalized text is a prefix or suffix of the other, and the join is not
/// inside a word, so `.../issues/126` -> `.../issues/126: note …` and
/// `… works` -> `… works.` continue the work while `.../issues/126` ->
/// `.../issues/1260` does not. Id-backed identities never need this (an edit
/// that keeps the id keeps the identity). This is the fallback for a claim
/// with no [`ClaimAnchor`] (stored before anchors existed); an anchored claim
/// follows any in-place edit of its line (`#claimfollowedit`). The shorter
/// side must carry at least eight alphanumerics so a stub cannot capture an
/// unrelated line.
pub fn is_edit_continuation(old: &QueueItemIdentity, new: &QueueItemIdentity) -> bool {
    let (QueueItemIdentity::FreeText(old), QueueItemIdentity::FreeText(new)) = (old, new) else {
        return false;
    };
    if old == new {
        return false;
    }
    let (short, long) = if old.len() <= new.len() {
        (old.as_str(), new.as_str())
    } else {
        (new.as_str(), old.as_str())
    };
    if short.chars().filter(|ch| ch.is_alphanumeric()).count() < 8 {
        return false;
    }
    let not_word = |ch: Option<char>| ch.is_none_or(|ch| !ch.is_alphanumeric());
    if let Some(rest) = long.strip_prefix(short)
        && (not_word(rest.chars().next()) || not_word(short.chars().last()))
    {
        return true;
    }
    if let Some(rest) = long.strip_suffix(short)
        && (not_word(rest.chars().last()) || not_word(short.chars().next()))
    {
        return true;
    }
    false
}

/// Tracked ids a queue line references as `[#id]` or `do #id`, lowercased, in
/// first-seen order. Preset tags (`#subagents`, `#gh-fix`) are not references,
/// so `#subagents do [#a]` references exactly `a`.
pub fn referenced_queue_ids(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let is_id_char = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_');
    let mut out: Vec<String> = Vec::new();
    let mut push = |id: &str| {
        if !id.is_empty() && id.chars().all(is_id_char) && !out.iter().any(|seen| seen == id) {
            out.push(id.to_string());
        }
    };
    let mut rest = lower.as_str();
    while let Some(start) = rest.find("[#") {
        let after = &rest[start + 2..];
        match after.find(']') {
            Some(end) => {
                push(&after[..end]);
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    let words: Vec<&str> = lower.split_whitespace().collect();
    for (index, pair) in words.windows(2).enumerate() {
        if pair[0] == "do"
            && let Some(id) = pair[1].strip_prefix('#')
        {
            let id: String = id.chars().take_while(|ch| is_id_char(*ch)).collect();
            if id.is_empty() || !pair[1][1 + id.len()..].starts_with('(') {
                push(&id);
                continue;
            }
            // `specs/macros.md`: `do #name(args)` is a macro call, not a
            // target. The ids inside its arguments are the references.
            let target = words[index + 1..].join(" ");
            if let Some(call) = agent_doc_frontmatter::macro_call::parse_call_at(&target, 0, |_| {
                Some(Default::default())
            }) {
                let args = agent_doc_frontmatter::macro_call::strip_call_heads(
                    &target[1 + id.len()..call.end],
                );
                for inner in agent_doc_element_backlog::backlog::extract_pending_hash_ids(&args) {
                    push(&inner);
                }
            }
        }
    }
    out
}

/// [`referenced_queue_ids`] outside inline code and code fences: the ids a
/// row itself references, for resolving a bare `#id` selector
/// (`#dupetags`). A row that quotes another row (``see `- do [#a] ...` ``)
/// is evidence about that row, not work on it, so `--item '#a'` must never
/// bind the quoting row in place of the tracked one.
fn selector_referenced_queue_ids(text: &str) -> Vec<String> {
    let code_ranges = agent_doc_element::element::find_code_ranges(text);
    if code_ranges.is_empty() {
        return referenced_queue_ids(text);
    }
    let unquoted: String = text
        .char_indices()
        .map(|(index, ch)| {
            if code_ranges
                .iter()
                .any(|(start, end)| index >= *start && index < *end)
            {
                ' '
            } else {
                ch
            }
        })
        .collect();
    referenced_queue_ids(&unquoted)
}

/// Why [`QueueClaimLedger::refresh`] refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshRefusal {
    /// No claim on the item at all.
    Unclaimed,
    /// The claim's TTL already lapsed. With no bound worker, or an explicit
    /// abandon, the head is back in the eligible set. A bound worker with no
    /// recorded stop is not by itself evidence that the worker stopped.
    Expired {
        holder: String,
        expired_at_secs: u64,
        worker_bound: bool,
    },
    /// A different owner holds the live claim.
    OtherOwner { holder: String },
    /// The heartbeat belongs to an older attempt or omitted the required
    /// generation fence.
    StaleAttempt { detail: String },
    /// Dispatch has not been positively acknowledged with `queue start`.
    NotRunning,
}

impl RefreshRefusal {
    /// Stable short name for ops-log lines.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Unclaimed => "unclaimed",
            Self::Expired { .. } => "expired",
            Self::OtherOwner { .. } => "other_owner",
            Self::StaleAttempt { .. } => "stale_attempt",
            Self::NotRunning => "not_running",
        }
    }
}

/// A `queue claim --refresh` that has no live claim of its owner to extend.
/// An operator/agent usage error with a specific remedy, not an Agent Doc
/// turn failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueClaimRefreshRefused {
    pub item: String,
    pub owner: String,
    pub reason: RefreshRefusal,
}

impl std::fmt::Display for QueueClaimRefreshRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.reason {
            RefreshRefusal::Unclaimed => write!(
                f,
                "cannot refresh {:?}: it is not claimed. Claim it first with `queue claim` \
                 (without --refresh).",
                self.item
            ),
            RefreshRefusal::Expired {
                holder,
                expired_at_secs,
                worker_bound: true,
            } => write!(
                f,
                "cannot refresh {:?}: the claim held by {holder} expired at {expired_at_secs} \
                 with its worker still bound, and this refresh did not name that exact owner \
                 and generation. Expiry alone is no evidence the worker stopped, so the head is \
                 NOT eligible for dispatch again (#subagentworkpool): rerun `queue claim \
                 --refresh` with the attempt's owner and --generation while the worker is alive, \
                 or record its stop with `queue freeze` / `queue release --requeue`.",
                self.item
            ),
            RefreshRefusal::Expired {
                holder,
                expired_at_secs,
                worker_bound: false,
            } => write!(
                f,
                "cannot refresh {:?}: the claim held by {holder} expired at {expired_at_secs}. \
                 The head is eligible for dispatch again; claim it anew (without --refresh) only \
                 if no other worker has taken it.",
                self.item
            ),
            RefreshRefusal::OtherOwner { holder } => write!(
                f,
                "cannot refresh {:?} for {}: the live claim is held by {holder}.",
                self.item, self.owner
            ),
            RefreshRefusal::StaleAttempt { detail } => write!(
                f,
                "cannot refresh {:?} for {}: {detail}.",
                self.item, self.owner
            ),
            RefreshRefusal::NotRunning => write!(
                f,
                "cannot refresh {:?} for {}: no concrete worker has acknowledged the attempt. Run `queue start` after a successful dispatch.",
                self.item, self.owner
            ),
        }
    }
}

impl std::error::Error for QueueClaimRefreshRefused {}

/// A `queue claim` / `queue release` `--item` that names no live queue head
/// (or names several). An operator/agent usage error with a specific remedy,
/// not an Agent Doc turn failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueClaimMiss {
    pub item: String,
    pub live_heads: Vec<String>,
    /// Several live heads reference the `#id`; empty for a plain miss.
    pub ambiguous: Vec<String>,
}

impl std::fmt::Display for QueueClaimMiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let quote = |items: &[String]| {
            items
                .iter()
                .map(|item| format!("{item:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        if self.ambiguous.is_empty() {
            write!(
                f,
                "no live queue head matches {:?}; live heads: {}. Pass `--item` as a head's `#id` \
                 or its exact queue line text.",
                self.item,
                if self.live_heads.is_empty() {
                    "(none)".to_string()
                } else {
                    quote(&self.live_heads)
                }
            )
        } else {
            write!(
                f,
                "{:?} matches several live queue heads: {}. Pass `--item` as the exact queue line \
                 text.",
                self.item,
                quote(&self.ambiguous)
            )
        }
    }
}

impl std::error::Error for QueueClaimMiss {}

/// Live nest-vector heads whose leaf is `item`, in `live_heads` order.
///
/// Empty when `item` is itself a live head (an exact claim, including a
/// top-level bare `#tag`). One match is that parent. Several matches are the
/// same leaf under different parents (`#nestlistlineage`).
pub fn nest_leaf_matches(item: &str, live_heads: &[String]) -> Vec<String> {
    let identity = claim_identity(item);
    if live_heads
        .iter()
        .any(|head| claim_identity(head) == identity)
    {
        return Vec::new();
    }
    let accepts_legacy_text = queue_prompt_stable_id(item).is_none_or(|id| !id.starts_with("q-"));
    live_heads
        .iter()
        .filter(|head| {
            head.rsplit_once(": ").is_some_and(|(ancestors, leaf)| {
                !ancestors.is_empty()
                    && !leaf.is_empty()
                    && (claim_identity(leaf) == identity
                        || (accepts_legacy_text
                            && claim_identity(&strip_queue_prompt_stable_id_annotation(leaf))
                                == identity))
            })
        })
        .cloned()
        .collect()
}

/// A generated `[#q-…]` named by `item`: the stable id of a row, or a bare
/// `q-…` word. Authored backlog ids are not generated prompt ids.
fn generated_prompt_selector(item: &str) -> Option<String> {
    let trimmed = item.trim();
    if let Some(id) = agent_doc_element_queue::queue_prompt_stable_id(trimmed)
        && id.starts_with("q-")
    {
        return Some(id);
    }
    let bare = trimmed.trim_start_matches('#').to_ascii_lowercase();
    (bare.starts_with("q-")
        && bare
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')))
    .then_some(bare)
}

/// Resolve a claim `--item` to the live queue head it names.
///
/// The item matches a head by claim identity (the exact line, marker-
/// invariant, or a bare `#id` for an id-backed head). When that misses and the
/// item is an `#id`, it matches the single live head that REFERENCES the id,
/// so `#a` claims a `#subagents do [#a]` head whose identity is its full text.
pub fn resolve_claim_target(item: &str, live_heads: &[String]) -> Result<String, QueueClaimMiss> {
    let identity = claim_identity(item);
    if let Some(head) = live_heads
        .iter()
        .find(|head| claim_identity(head) == identity)
    {
        return Ok(head.clone());
    }
    // Issue 394: `--item q-…` or a row whose only id is the generated
    // occurrence names that one live head. Two heads with the same id refuse.
    if let Some(id) = generated_prompt_selector(item) {
        let matches: Vec<String> = live_heads
            .iter()
            .filter(|head| {
                agent_doc_element_queue::queue_prompt_stable_id(head).as_deref()
                    == Some(id.as_str())
            })
            .cloned()
            .collect();
        match matches.len() {
            1 => return Ok(matches.into_iter().next().expect("length checked")),
            0 => {}
            _ => {
                return Err(QueueClaimMiss {
                    item: item.trim().to_string(),
                    live_heads: live_heads.to_vec(),
                    ambiguous: matches,
                });
            }
        }
    }
    // Stable-id admission must not invalidate an already-authored command or
    // copied `--item` value. Resolve the legacy work text only when it names a
    // single q-id-admitted head; an explicit q-id never falls back, and
    // same-text siblings remain ambiguous rather than silently reassigning.
    if queue_prompt_stable_id(item).is_none_or(|id| !id.starts_with("q-")) {
        let legacy: Vec<String> = live_heads
            .iter()
            .filter(|head| {
                claim_identity(&strip_queue_prompt_stable_id_annotation(head)) == identity
            })
            .cloned()
            .collect();
        match legacy.len() {
            1 => return Ok(legacy[0].clone()),
            0 => {}
            _ => {
                return Err(QueueClaimMiss {
                    item: item.trim().to_string(),
                    live_heads: live_heads.to_vec(),
                    ambiguous: legacy,
                });
            }
        }
    }
    // `#nestlistlineage`: `--item '#rebase'` names the nest vector. One parent
    // is that row. Several parents name the first in queue order here; `queue
    // claim` binds the first of those rows that no live claim holds.
    if let Some(head) = nest_leaf_matches(item, live_heads).into_iter().next() {
        return Ok(head);
    }
    // `#multilinequeuehead`: a multi-line head (a title line plus a pasted
    // fenced block) is named by its title line. The item resolves only when
    // exactly one live multi-line head has that first line; several heads with
    // the same title are ambiguous and must be named by their full text.
    if !item.trim().contains('\n') {
        let by_title: Vec<String> = live_heads
            .iter()
            .filter(|head| {
                let head = head.trim();
                head.contains('\n')
                    && head
                        .lines()
                        .next()
                        .is_some_and(|title| claim_identity(title) == identity)
            })
            .cloned()
            .collect();
        match by_title.len() {
            1 => return Ok(by_title[0].clone()),
            0 => {}
            _ => {
                return Err(QueueClaimMiss {
                    item: item.trim().to_string(),
                    live_heads: live_heads.to_vec(),
                    ambiguous: by_title,
                });
            }
        }
    }
    // `#claimfollowsedit`: the item names a head the operator has since
    // annotated; resolve to the single head that continues it.
    let continuing: Vec<&String> = live_heads
        .iter()
        .filter(|head| is_edit_continuation(&identity, &claim_identity(head)))
        .collect();
    match continuing.as_slice() {
        [only] => return Ok((*only).clone()),
        [] => {}
        _ => {
            return Err(QueueClaimMiss {
                item: item.trim().to_string(),
                live_heads: live_heads.to_vec(),
                ambiguous: continuing.into_iter().cloned().collect(),
            });
        }
    }
    if let QueueItemIdentity::Id(id) = &identity {
        let referencing: Vec<String> = live_heads
            .iter()
            .filter(|head| selector_referenced_queue_ids(head).iter().any(|r| r == id))
            .cloned()
            .collect();
        match referencing.len() {
            1 => return Ok(referencing[0].clone()),
            0 => {}
            _ => {
                return Err(QueueClaimMiss {
                    item: item.trim().to_string(),
                    live_heads: live_heads.to_vec(),
                    ambiguous: referencing,
                });
            }
        }
    }
    Err(QueueClaimMiss {
        item: item.trim().to_string(),
        live_heads: live_heads.to_vec(),
        ambiguous: Vec::new(),
    })
}

/// Which document view a claim target resolved in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimHeadSource {
    /// The on-disk document.
    Disk,
    /// The live editor / CRDT authority text — the view preflight computes
    /// `queue_subagent_dispatch` from — while the editor's save to disk is
    /// still pending (e.g. a deferred native save).
    EditorAuthority,
}

impl ClaimHeadSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disk => "disk",
            Self::EditorAuthority => "editor_authority",
        }
    }
}

/// [`resolve_claim_target`] across the two views of the document (GH #124
/// ask 5). Preflight computes `queue_subagent_dispatch` from the editor
/// authority's current text; `queue claim` used to resolve against disk only,
/// so a head the operator typed but the editor had not yet saved was offered
/// for dispatch and then refused as "no live queue head". When an authority
/// cut exists it is the only live view: stale disk additions must not remain
/// claimable after the authority deletes them. Disk is authoritative only when
/// no live authority cut is available.
pub fn resolve_claim_target_in_views(
    item: &str,
    disk_heads: &[String],
    authority_heads: Option<&[String]>,
) -> Result<(String, ClaimHeadSource), QueueClaimMiss> {
    if let Some(authority_heads) = authority_heads {
        return resolve_claim_target(item, authority_heads)
            .map(|target| (target, ClaimHeadSource::EditorAuthority));
    }
    resolve_claim_target(item, disk_heads).map(|target| (target, ClaimHeadSource::Disk))
}

/// A set of claimed queue items, consulted by the drainability filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaimedQueueItems(HashSet<QueueItemIdentity>);

impl ClaimedQueueItems {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn from_identities(identities: impl IntoIterator<Item = QueueItemIdentity>) -> Self {
        Self(identities.into_iter().collect())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// These claims plus `heads` (by identity): the in-session exclusion set
    /// once the queue-level subagents attribute holds heads back.
    pub fn with_heads<'a>(mut self, heads: impl IntoIterator<Item = &'a String>) -> Self {
        for head in heads {
            self.0.insert(claim_identity(head));
            if let Some(id) = queue_prompt_stable_id(head) {
                self.0
                    .insert(QueueItemIdentity::FreeText(format!("queue-id:{id}")));
            }
        }
        self
    }

    /// These claims plus every identity in `other`.
    pub fn with_claimed(mut self, other: &ClaimedQueueItems) -> Self {
        self.0.extend(other.0.iter().cloned());
        self
    }

    /// When one identity of a user-prompt / backlog class is already held,
    /// hold the whole class (`#userpromptbacklog`). An empty set does not
    /// parse `content`.
    pub fn with_user_prompt_backlog_same_work(mut self, content: &str) -> Self {
        if self.0.is_empty() {
            return self;
        }
        for class in user_prompt_backlog_identity_classes(content) {
            if class.iter().any(|identity| self.0.contains(identity)) {
                self.0.extend(class);
            }
        }
        self
    }

    /// These items plus the generated reconcile child of each one
    /// (`#reconcilerowverify`): integrating a reported attempt is its
    /// coordinator's work, so the child is held exactly while its item is and
    /// is never a new head for a second worker. An empty set does not parse
    /// `content`.
    pub fn with_reconcile_children(mut self, content: &str) -> Self {
        if self.0.is_empty()
            || !content.contains(crate::waiting_packet::RECONCILE_REPORTED_SENTENCE)
        {
            return self;
        }
        let Ok(components) = agent_doc_element::element::parse(content) else {
            return self;
        };
        let Ok(queues) = crate::queue_set::QueueSet::parse(content, &components) else {
            return self;
        };
        for block in queues.blocks() {
            let entries = crate::nested_claim_steer::expand_slice_if_installed(&block.entries);
            for index in 0..entries.len() {
                if crate::follow_up_chain::reconciled_parent_identities(entries.as_ref(), index)
                    .iter()
                    .any(|identity| self.0.contains(identity))
                {
                    self.0.extend(claim_identity_at(entries.as_ref(), index));
                }
            }
        }
        self
    }

    /// Whether the queue head `prompt_text` is claimed.
    pub fn claims(&self, prompt_text: &str) -> bool {
        !self.0.is_empty()
            && (self.0.contains(&claim_identity(prompt_text))
                || queue_prompt_stable_id(prompt_text).is_some_and(|id| {
                    self.0
                        .contains(&QueueItemIdentity::FreeText(format!("queue-id:{id}")))
                }))
    }

    /// Whether the row at `index` is claimed (`#nestlistlineage`).
    ///
    /// Identity is the row's nest vector when it has one, computed from the
    /// full `entries` list before any row is dropped. A hold on the unique
    /// visible leaf covers that row too: an operator-typed or older `#rebase`
    /// hold names it, while the row's claim identity stays `url: #rebase`.
    /// Two prompt rows with that same visible leaf stay unclaimed by the bare
    /// hold.
    pub fn claims_at(&self, entries: &[crate::document_queue::QueueEntry], index: usize) -> bool {
        if self.0.is_empty() {
            return false;
        }
        if claim_identity_at(entries, index).is_some_and(|id| self.0.contains(&id)) {
            return true;
        }
        self.holds_unique_visible_leaf(entries, index)
    }

    /// A hold may record the visible leaf when that leaf is unique.
    /// The row's claim identity stays the nest vector (`#nestlistlineage`).
    /// A completed row is not this leaf.
    fn holds_unique_visible_leaf(
        &self,
        entries: &[crate::document_queue::QueueEntry],
        index: usize,
    ) -> bool {
        let Some(crate::document_queue::QueueEntry::Prompt(prompt)) = entries.get(index) else {
            return false;
        };
        let visible =
            agent_doc_document::queue_projection::strip_in_progress_marker(prompt.text.trim());
        if visible.trim().is_empty() {
            return false;
        }
        let visible_identity = claim_identity(&visible);
        if !self.0.contains(&visible_identity) {
            return false;
        }
        let twins = entries
            .iter()
            .filter(|entry| {
                let crate::document_queue::QueueEntry::Prompt(other) = entry else {
                    return false;
                };
                let other_visible = agent_doc_document::queue_projection::strip_in_progress_marker(
                    other.text.trim(),
                );
                !other_visible.trim().is_empty()
                    && claim_identity(&other_visible) == visible_identity
            })
            .count();
        twins == 1
    }

    /// Whether this set holds a claimed identity `earlier` did not
    /// (GH #319 claim visibility): a claim landed between two reads of the ledger.
    /// A claim that released or expired in between is not a gain.
    pub fn gained_since(&self, earlier: &ClaimedQueueItems) -> bool {
        self.0.iter().any(|identity| !earlier.0.contains(identity))
    }
}

#[cfg(test)]
mod tests {
    /// `specs/macros.md`: `do #name(args)` names the ids in its arguments, not
    /// the macro.
    #[test]
    fn referenced_queue_ids_skip_a_do_macro_call_head() {
        assert_eq!(
            super::referenced_queue_ids("do #adversarial(#an-id, to=[#other])"),
            vec!["other", "an-id"]
        );
        assert_eq!(super::referenced_queue_ids("do #plain now"), vec!["plain"]);
    }

    /// `#incrementalreconcile`: the index answers exactly what matching every
    /// cell one by one does.
    #[test]
    fn completion_evidence_index_equals_matching_each_cell() {
        let cells = [
            "do [#alpha]",
            "parent: #rebase",
            "fix the build ⟦effect:1⟧",
            "follow up on an action item from queue item “x”: agent: run it",
        ];
        let rows = [
            "do [#alpha]",
            "🚧 [#subagent:x#1] do [#alpha]",
            "parent: #rebase",
            "#rebase",
            "fix the build ⟦effect:1⟧ [#q-0123456789ab]",
            "fix the build",
            "unrelated row",
            "### ~~do [#alpha]~~",
        ];
        for subset in 0..(1 << cells.len()) {
            let chosen = cells
                .iter()
                .enumerate()
                .filter(|(at, _)| subset & (1 << at) != 0)
                .map(|(_, cell)| *cell)
                .collect::<Vec<_>>();
            let index = CompletionEvidenceIndex::new(chosen.iter().copied());
            for row in rows {
                assert_eq!(
                    index.matches_row(row),
                    chosen
                        .iter()
                        .any(|cell| completion_evidence_matches_row(cell, row)),
                    "{chosen:?} {row:?}"
                );
            }
        }
    }

    use super::*;

    /// `#interimhandback`: only a first-person deferral of the worker's own
    /// result is an interim note. A final report with an external wait is a
    /// result.
    #[test]
    fn interim_hand_back_is_a_first_person_deferral_of_the_result() {
        for interim in [
            "The fixer confirmed it is re-running the three sqlc steps directly; they are queued behind other builds on the shared build slots. After they land it will finish the fix and return its full result. I\u{2019}m waiting for that.",
            "The commit is in. Waiting on `make tmux-ci` before I push.",
            "Tests are green locally; I'll report back once CI finishes.",
        ] {
            assert!(hand_back_defers_result(interim), "{interim}");
        }
        for result in [
            "**Summary** fixed it. **What changed** branch fix/x, commit abc123.",
            "**Summary** PR #12 opened; it is waiting for review from the code owners.",
            "REVIEW-CLEAN https://github.com/o/r/pull/1#pullrequestreview-9 base=a head=b",
        ] {
            assert!(!hand_back_defers_result(result), "{result}");
        }
        let mut ledger = claimid_running("#work", "subagent:work", "worker:work");
        let claim = &mut ledger.claims[0];
        assert_eq!(claim.state, QueueClaimState::Running);
        claim.frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: 1_100,
            reason: subagent_end_freeze_reason(Some("After they land I'll finish the fix.")),
            abandoned: false,
        });
        assert!(claim.ended_hand_back_owed().is_some());
        assert!(claim.interim_end_hand_back().is_some());
        claim.frozen.as_mut().unwrap().reason =
            subagent_end_freeze_reason(Some("**Summary** done."));
        assert!(claim.ended_hand_back_owed().is_some());
        assert!(claim.interim_end_hand_back().is_none());
    }

    /// `#lostrowreportreopen`: the end-freeze the SubagentStop hook writes
    /// records the hand-back's opening, and only the same hand-back matches it.
    #[test]
    fn end_freeze_records_the_hand_back_that_reopens_a_lost_attempt() {
        let hand_back = "REVIEW-CLEAN https://github.com/o/r/pull/1#pullrequestreview-9 base=a head=b cycles=2\n\n\
                         THREAD-FIX-ON-HEAD https://github.com/o/r/pull/1#discussion_r1 head=b resolved\n\n"
            .repeat(4);
        let freeze = QueueWorkerFreeze {
            frozen_at_secs: 10,
            reason: subagent_end_freeze_reason(Some(&hand_back)),
            abandoned: false,
        };
        let excerpt = freeze
            .recorded_end_handback()
            .expect("a recorded hand-back");
        assert_eq!(excerpt.chars().count(), SUBAGENT_END_HANDBACK_EXCERPT_CHARS);
        assert!(hand_back_matches_recorded_end(excerpt, &hand_back));
        assert!(hand_back_matches_recorded_end(
            excerpt,
            &format!("  {}", hand_back.replace("\n\n", "\n"))
        ));
        assert!(!hand_back_matches_recorded_end(
            excerpt,
            &hand_back.replacen("cycles=2", "cycles=3", 1)
        ));

        let abandoned = QueueWorkerFreeze {
            abandoned: true,
            ..freeze.clone()
        };
        assert!(abandoned.recorded_end_handback().is_none());
        for reason in [
            subagent_end_freeze_reason(None),
            subagent_end_freeze_reason(Some("Task abc is still running. Use /codex:status.")),
            ABANDONED_REQUEUE_REASON.to_string(),
        ] {
            let freeze = QueueWorkerFreeze {
                frozen_at_secs: 10,
                reason,
                abandoned: false,
            };
            assert!(freeze.recorded_end_handback().is_none(), "{freeze:?}");
        }

        let mut ledger = QueueClaimLedger::default();
        ledger.claim("do [#ended]", "subagent:ended", 1, 60);
        let claim = &mut ledger.claims[0];
        claim.state = QueueClaimState::Running;
        claim.worker = Some(QueueWorkerBinding {
            worker_id: "worker-1".into(),
            started_at_secs: 2,
        });
        claim.frozen = Some(freeze);
        claim.mark_lost();
        assert!(ledger.claims[0].lost_end_hand_back().is_some());
        let generation = ledger.claims[0].generation;
        for (worker, response) in [
            ("worker-2", hand_back.as_str()),
            ("worker-1", "REVIEW-CLEAN some other hand-back"),
        ] {
            assert!(
                ledger
                    .reopen_lost_attempt_for_report(
                        "do [#ended]",
                        generation,
                        worker,
                        false,
                        response,
                        5,
                        60
                    )
                    .is_none()
            );
        }
        assert!(
            ledger
                .reopen_lost_attempt_for_report(
                    "do [#ended]",
                    generation + 1,
                    "worker-1",
                    true,
                    &hand_back,
                    5,
                    60
                )
                .is_none(),
            "a reclaimed generation is not this attempt"
        );
        let reopened = ledger
            .reopen_lost_attempt_for_report(
                "do [#ended]",
                generation,
                "worker-1",
                false,
                &hand_back,
                5,
                60,
            )
            .expect("the recorded hand-back reopens its own attempt");
        assert_eq!(reopened.state, QueueClaimState::Running);
        assert!(reopened.completion_recovered_after_loss);
        assert!(reopened.frozen.is_none());
    }

    /// A completion cell recorded from the claim's nest vector still names the
    /// row after preflight stamps `⟦effect:N⟧` and `[#q-…]`. The equal leaf
    /// under the other parent does not match.
    #[test]
    fn completion_cell_matches_effect_projection_of_its_own_parent_vector() {
        let cell = "https://github.com/haiven-dev/haiven-api/pull/823: #adversarial-pr";
        let projected = "https://github.com/haiven-dev/haiven-api/pull/823: #adversarial-pr ⟦effect:2⟧ [#q-7a35baa12b2a]";
        let sibling = "https://github.com/haiven-dev/haiven-api/pull/822: #adversarial-pr ⟦effect:1⟧ [#q-ba40d50f88ee]";
        let display =
            "☑️ [#subagent:adversarial-pr-823#1] #adversarial-pr ⟦effect:2⟧ [#q-7a35baa12b2a]";
        assert!(completion_evidence_matches_row(cell, projected));
        assert!(!completion_evidence_matches_row(cell, display));
        assert!(!completion_evidence_matches_row(cell, sibling));
        let specific = "https://github.com/haiven-dev/haiven-api/pull/823: #adversarial-pr ⟦effect:2⟧ [#q-7a35baa12b2a]";
        assert!(completion_evidence_matches_row(specific, projected));
        assert!(!completion_evidence_matches_row(specific, sibling));
    }

    /// agent-doc-bugs.md 2026-11-05 (`#dupetags`): `--item '#activesummaryurl'`
    /// resolved to the operator's free-text report row that QUOTES the real
    /// row in backticks, not to the real `do [#activesummaryurl]` row, whose
    /// repeated request annotations had broken its id-backed identity. A
    /// reference quoted in inline code is evidence, not a reference.
    #[test]
    fn id_selector_names_the_tracked_row_not_a_row_quoting_it_in_code() {
        let a = "subagent-operator-request-activeurl-file-ijpl";
        let b = "subagent-operator-request-activeurl-wrap-decision";
        let mut tags = String::new();
        for _ in 0..19 {
            tags.push_str(&format!(" [#{a}] [#{b}]"));
        }
        // Parsed head text: the binary `### ` navigation heading is stripped.
        let real = format!("do [#activesummaryurl]{tags}");
        let report = format!("📥 Many duplicate tags in `- ### 🙋📥 do [#activesummaryurl]{tags}`");
        let heads = vec![real.clone(), report.clone()];
        assert_eq!(
            resolve_claim_target("#activesummaryurl", &heads).unwrap(),
            real
        );
        // With the tracked row gone, the quoting row is not a reference either.
        assert!(resolve_claim_target("#activesummaryurl", std::slice::from_ref(&report)).is_err());
        assert!(
            selector_referenced_queue_ids(&report).is_empty(),
            "{report}"
        );
        assert_eq!(
            selector_referenced_queue_ids("#subagents do [#a] see `[#b]`"),
            vec!["a".to_string()]
        );
    }

    /// A lost attempt retains the lifecycle phase that preceded loss. The
    /// durable worker binding distinguishes a claimed/dispatching attempt from
    /// one whose concrete worker had already started.
    #[test]
    fn lost_projection_preserves_previous_lifecycle_phase() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;

        let mut ledger = QueueClaimLedger::default();
        ledger.claim("do [#lost-phase]", "subagent:worker", 10, 60);
        let claim = &mut ledger.claims[0];
        claim.mark_lost();

        assert_eq!(claim.projection_marker(), QueueLifecycleMarker::LostClaimed);
        assert_eq!(claim.projection_marker().prefix(), "⚠️🟡");

        claim.state = QueueClaimState::Running;
        claim.lost_from = None;
        claim.worker = Some(QueueWorkerBinding {
            worker_id: "worker-1".into(),
            started_at_secs: 20,
        });
        claim.mark_lost();
        assert_eq!(claim.projection_marker(), QueueLifecycleMarker::LostRunning);
        assert_eq!(claim.projection_marker().prefix(), "⚠️🚧");

        claim.state = QueueClaimState::Reported;
        claim.lost_from = None;
        claim.completion_recovered_after_loss = false;
        claim.mark_lost();
        assert_eq!(
            claim.projection_marker(),
            QueueLifecycleMarker::LostReported
        );
        assert_eq!(claim.projection_marker().prefix(), "⚠️☑️");

        let diagnosis = diagnose_lifecycle(
            claim,
            Some(QueueLifecycleMarker::LostRunning),
            100,
            DISPATCH_EVIDENCE_GRACE_SECS,
        )
        .expect("the visible running-loss marker drifted from lost report state");
        assert_eq!(diagnosis.expected, QueueLifecycleMarker::LostReported);

        claim.state = QueueClaimState::Reported;
        claim.completion_recovered_after_loss = true;
        assert_eq!(
            claim.projection_marker(),
            QueueLifecycleMarker::LostReported
        );
        assert_eq!(claim.projection_marker().prefix(), "⚠️☑️");
    }

    #[test]
    fn expiry_projects_only_an_unbound_reservation() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;

        let mut ledger = QueueClaimLedger::default();
        ledger.claim("do [#expired-phase]", "subagent:worker", 10, 60);
        let claim = &mut ledger.claims[0];

        let claimed = diagnose_lifecycle(claim, None, 100, DISPATCH_EVIDENCE_GRACE_SECS)
            .expect("expired claim needs a lost projection");
        assert_eq!(claimed.expected, QueueLifecycleMarker::LostClaimed);

        claim.state = QueueClaimState::Running;
        claim.worker = Some(QueueWorkerBinding {
            worker_id: "worker-1".into(),
            started_at_secs: 20,
        });
        let running = diagnose_lifecycle(claim, None, 100, DISPATCH_EVIDENCE_GRACE_SECS)
            .expect("the missing visible running marker is projection drift");
        assert_eq!(running.expected, QueueLifecycleMarker::Running);
        claim.project_expiry(u64::MAX);
        assert_eq!(claim.state, QueueClaimState::Running);
    }

    /// The haiven-dev `sdk-dev.md` `subagent:jwtq#1` claim (2026-11-24) as
    /// the ledger held it: `Running`, a bound worker, a live coordinator, and
    /// the subagent-end hook's freeze recording a complete hand-back.
    fn jwtq_report_owed_claim() -> QueueClaim {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(
            "https://github.com/haiven-dev/haiven-api/pull/930: Why do we store the credentials? I thought we were using JWT.",
            "subagent:jwtq",
            1_795_552_900,
            7_224,
        );
        let mut claim = ledger.claims.remove(0);
        claim.state = QueueClaimState::Running;
        claim.worker = Some(QueueWorkerBinding {
            worker_id: "a1fc83b2b11ed7537".into(),
            started_at_secs: 1_795_552_924,
        });
        claim.heartbeat_at_secs = Some(1_795_552_924);
        claim.frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: 1_795_553_059,
            reason: subagent_end_freeze_reason(Some(
                "I answered #930's question from the code and the ADRs. Short version: game credentials are JWTs, and we do not store the token itself. Each JWT has a database row so it can be revoked, and #930 doesn't change what that row holds. **Summary**: answered.",
            )),
            abandoned: false,
        });
        claim
    }

    /// `#reportowedmarker`: a worker that ended with a recorded hand-back is
    /// report-owed, never lost, and not still running. Every owner verdict
    /// projects `☑️` while the claim stays `Running` and blocks dispatch; an
    /// end with no hand-back or a wrapper exit still projects `⚠️`; a `Lost`
    /// attempt with an owed hand-back projects `⚠️☑️`, never bare `⚠️` and
    /// never `⚠️🚧`.
    #[test]
    fn reportowedmarker_ended_hand_back_projects_worker_done_not_running() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;

        let claim = jwtq_report_owed_claim();
        assert!(claim.ended_hand_back_owed().is_some(), "{claim:#?}");
        assert!(claim.interim_end_hand_back().is_none());
        assert_eq!(claim.state, QueueClaimState::Running);
        for owner in [
            ClaimOwnerLiveness::Live,
            ClaimOwnerLiveness::Unrecorded,
            ClaimOwnerLiveness::Ended(OwnerSessionEndReason::OwnerProcessExited),
        ] {
            assert!(claim.worker_not_running(owner));
            assert_eq!(
                claim.visible_projection_for_owner(owner),
                QueueLifecycleMarker::Reported,
                "{owner:?}"
            );
            assert_eq!(claim.visible_projection_for_owner(owner).prefix(), "☑️");
        }
        assert_eq!(
            claim.lifecycle_projection_marker(1_795_553_100, |_| ClaimOwnerLiveness::Live),
            QueueLifecycleMarker::Reported
        );
        // Ledger phase is unchanged: `projection_marker` still follows state.
        assert_eq!(claim.projection_marker(), QueueLifecycleMarker::Running);
        // The hand-back still holds the slot: report-owed is not dispatchable.
        assert!(claim.blocks_dispatch(1_795_553_100));

        let mut interim = claim.clone();
        interim.frozen.as_mut().unwrap().reason = subagent_end_freeze_reason(Some(
            "After they land it will finish the fix and return its full result. I'm waiting for that.",
        ));
        assert!(interim.interim_end_hand_back().is_some());
        assert_eq!(interim.state, QueueClaimState::Running);
        assert_eq!(
            interim.visible_projection_for_owner(ClaimOwnerLiveness::Live),
            QueueLifecycleMarker::Reported,
            "an interim note's process has ended; continue is still owed"
        );

        let mut no_hand_back = claim.clone();
        no_hand_back.frozen.as_mut().unwrap().reason = subagent_end_freeze_reason(None);
        assert!(no_hand_back.ended_hand_back_owed().is_none());
        assert_eq!(
            no_hand_back
                .visible_projection_for_owner(ClaimOwnerLiveness::Live)
                .prefix(),
            "⚠️"
        );

        let mut wrapper = claim.clone();
        wrapper.frozen.as_mut().unwrap().reason =
            subagent_end_freeze_reason(Some("Task abc is still running. Use /codex:status."));
        assert!(wrapper.ended_hand_back_owed().is_none());
        assert_eq!(
            wrapper
                .visible_projection_for_owner(ClaimOwnerLiveness::Live)
                .prefix(),
            "⚠️"
        );

        let mut plain_stop = claim.clone();
        plain_stop.frozen.as_mut().unwrap().reason = "ended without a result".into();
        assert!(plain_stop.ended_hand_back_owed().is_none());
        assert_eq!(
            plain_stop.visible_projection_for_owner(ClaimOwnerLiveness::Live),
            QueueLifecycleMarker::Lost
        );

        let mut lost = claim.clone();
        lost.mark_lost();
        assert_eq!(lost.state, QueueClaimState::Lost);
        assert!(lost.lost_end_hand_back().is_some());
        assert!(lost.blocks_dispatch(1_795_553_100));
        assert_eq!(
            lost.visible_projection_for_owner(ClaimOwnerLiveness::Live),
            QueueLifecycleMarker::LostReported
        );
        assert_eq!(
            lost.visible_projection_for_owner(ClaimOwnerLiveness::Live)
                .prefix(),
            "⚠️☑️"
        );
        assert_ne!(
            lost.visible_projection_for_owner(ClaimOwnerLiveness::Live),
            QueueLifecycleMarker::Lost
        );
        assert_ne!(
            lost.visible_projection_for_owner(ClaimOwnerLiveness::Live),
            QueueLifecycleMarker::LostRunning
        );
    }

    /// `#reportowedmarker`: the lifecycle invariant expects the marker the
    /// projector paints. Painting the expected marker clears the drift, so
    /// `ProjectExpectedMarker` converges after one projection instead of being
    /// logged on every pass.
    #[test]
    fn reportowedmarker_invariant_expected_marker_converges_after_projection() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;

        let now = 1_795_553_100;
        let claim = jwtq_report_owed_claim();
        let live = |_: &QueueClaim| ClaimOwnerLiveness::Live;

        // The sdk-dev state: `🚧` painted on a worker that already ended, or
        // the earlier `⚠️` paint. Both drift from `☑️`.
        let drift = diagnose_lifecycle_for_owner(
            &claim,
            Some(QueueLifecycleMarker::Running),
            now,
            DISPATCH_EVIDENCE_GRACE_SECS,
            live,
        )
        .expect("a report-owed attempt painted running has drifted");
        assert_eq!(drift.invariant, QueueLifecycleInvariant::ProjectionDrift);
        assert_eq!(drift.expected, QueueLifecycleMarker::Reported);
        let lost_paint = diagnose_lifecycle_for_owner(
            &claim,
            Some(QueueLifecycleMarker::Lost),
            now,
            DISPATCH_EVIDENCE_GRACE_SECS,
            live,
        )
        .expect("a report-owed attempt painted lost has drifted");
        assert_eq!(lost_paint.expected, QueueLifecycleMarker::Reported);
        assert_eq!(
            drift.correction,
            QueueInvariantCorrection::ProjectExpectedMarker
        );
        // Applying the correction paints exactly what the projector paints.
        let painted = claim.lifecycle_projection_marker(now, live);
        assert_eq!(painted, drift.expected);
        assert!(
            diagnose_lifecycle_for_owner(
                &claim,
                Some(painted),
                now,
                DISPATCH_EVIDENCE_GRACE_SECS,
                live
            )
            .is_none()
        );

        // Every stopped-worker shape converges the same way: the invariant's
        // expected marker is the projector's marker, for each owner verdict.
        let mut no_hand_back = claim.clone();
        no_hand_back.frozen.as_mut().unwrap().reason = subagent_end_freeze_reason(None);
        let mut ended_owner = claim.clone();
        ended_owner.frozen = None;
        let mut abandoned = claim.clone();
        abandoned.frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: 1_795_553_059,
            reason: ABANDONED_REQUEUE_REASON.into(),
            abandoned: true,
        });
        let ended =
            |_: &QueueClaim| ClaimOwnerLiveness::Ended(OwnerSessionEndReason::OwnerProcessExited);
        for (attempt, owner, expected) in [
            (
                &no_hand_back,
                live as fn(&QueueClaim) -> ClaimOwnerLiveness,
                "⚠️",
            ),
            (
                &ended_owner,
                ended as fn(&QueueClaim) -> ClaimOwnerLiveness,
                "⚠️",
            ),
            (
                &ended_owner,
                live as fn(&QueueClaim) -> ClaimOwnerLiveness,
                "🚧",
            ),
        ] {
            let painted = attempt.lifecycle_projection_marker(now, owner);
            assert_eq!(painted.prefix(), expected, "{attempt:#?}");
            assert!(
                diagnose_lifecycle_for_owner(
                    attempt,
                    Some(painted),
                    now,
                    DISPATCH_EVIDENCE_GRACE_SECS,
                    owner
                )
                .is_none(),
                "{attempt:#?}"
            );
        }
        let painted = abandoned.lifecycle_projection_marker(now, live);
        assert!(!painted.prefix().contains('🚧'), "{painted:?}");
        assert!(
            diagnose_lifecycle_for_owner(
                &abandoned,
                Some(painted),
                now,
                DISPATCH_EVIDENCE_GRACE_SECS,
                live
            )
            .is_none()
        );
    }

    /// `#markdrift`: a stopped running worker paints `⚠️`, not `🚧` and not
    /// `⚠️🚧`. The ledger stays `Running`. A live owner, including one whose
    /// heartbeat is old, keeps `🚧`. Reported stays `☑️`.
    #[test]
    fn visible_marker_clears_running_only_when_the_worker_is_positively_stopped() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;

        let mut ledger = QueueClaimLedger::default();
        ledger.claim("do [#markdrift]", "subagent:worker", 10, 3_600);
        let claim = &mut ledger.claims[0];
        claim.state = QueueClaimState::Running;
        claim.worker = Some(QueueWorkerBinding {
            worker_id: "worker-1".into(),
            started_at_secs: 10,
        });
        claim.heartbeat_at_secs = Some(10);

        assert!(
            !claim.worker_not_running(ClaimOwnerLiveness::Live),
            "a live owner is still running"
        );
        assert!(
            !claim.worker_not_running(ClaimOwnerLiveness::Unrecorded),
            "an unrecorded owner is not proof the worker stopped"
        );
        assert_eq!(
            claim.visible_projection_for_owner(ClaimOwnerLiveness::Live),
            QueueLifecycleMarker::Running
        );
        assert_eq!(
            claim
                .visible_projection_for_owner(ClaimOwnerLiveness::Ended(
                    OwnerSessionEndReason::OwnerProcessExited
                ))
                .prefix(),
            "⚠️"
        );
        assert!(
            !claim
                .visible_projection_for_owner(ClaimOwnerLiveness::Ended(
                    OwnerSessionEndReason::SessionReplaced
                ))
                .prefix()
                .contains('🚧'),
            "a dead worker must not keep a running glyph"
        );
        assert!(claim.blocks_dispatch(11));

        claim.frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: 20,
            reason: "harness reported stopped".into(),
            abandoned: false,
        });
        assert!(claim.worker_not_running(ClaimOwnerLiveness::Live));
        assert_eq!(
            claim
                .visible_projection_for_owner(ClaimOwnerLiveness::Live)
                .prefix(),
            "⚠️"
        );
        assert_eq!(claim.state, QueueClaimState::Running);

        claim.frozen = None;
        claim.state = QueueClaimState::Reported;
        assert_eq!(
            claim
                .visible_projection_for_owner(ClaimOwnerLiveness::Ended(
                    OwnerSessionEndReason::OwnerProcessExited
                ))
                .prefix(),
            "☑️"
        );
    }

    /// `#nestlistlineage`: the contracts/162 `#rebase` child is not the
    /// haiven-api PR 767 `#rebase` child. Its `push` leaf owns the deeper key.
    /// A top-level `#rebase` and a nested `do [#id]` stay id-backed.
    #[test]
    fn nested_rebase_under_different_parents_is_different_work() {
        use agent_doc_element_queue::QueueItemIdentity;

        let body = "\
- https://github.com/haiven-dev/haiven-api/pull/767
  - #rebase
    - push
- https://github.com/haiven-dev/haiven-contracts/pull/162
  - #rebase
- [#epic]
  - #rebase
- do [#parent]
  - do [#child]
- #rebase
";
        let entries = crate::document_queue::parse(body).unwrap();
        let mut keys = Vec::new();
        for index in crate::document_queue::executable_prompt_indexes(&entries) {
            let text = crate::document_queue::lineage_claim_text(&entries, index).unwrap();
            if text == "#rebase"
                || text.ends_with(": #rebase")
                || text.ends_with(": push")
                || text.contains("do [#child]")
            {
                keys.push((text, claim_identity_at(&entries, index).unwrap()));
            }
        }
        let api = "https://github.com/haiven-dev/haiven-api/pull/767: #rebase: push";
        let contracts = "https://github.com/haiven-dev/haiven-contracts/pull/162: #rebase";
        let epic = "#epic: #rebase";
        assert!(
            keys.iter().any(|(text, _)| text == api),
            "only the push leaf is executable, with complete lineage: {keys:?}"
        );
        let identity = |needle: &str| {
            keys.iter()
                .find(|(text, _)| text == needle)
                .map(|(_, identity)| identity.clone())
                .unwrap_or_else(|| panic!("missing {needle}: {keys:?}"))
        };
        let api_id = identity(api);
        let contracts_id = identity(contracts);
        let epic_id = identity(epic);
        assert_ne!(api_id, contracts_id);
        assert_ne!(api_id, epic_id);
        assert_ne!(contracts_id, epic_id);
        assert!(matches!(api_id, QueueItemIdentity::FreeText(_)));
        assert!(matches!(epic_id, QueueItemIdentity::FreeText(_)));
        assert_eq!(
            identity("#rebase"),
            QueueItemIdentity::Id("rebase".to_string())
        );
        assert_eq!(
            identity("do [#child]"),
            QueueItemIdentity::Id("child".to_string())
        );
        assert!(
            !ClaimedQueueItems::from_identities([contracts_id.clone()]).claims_at(
                &entries,
                crate::document_queue::executable_prompt_indexes(&entries)
                    .into_iter()
                    .find(|index| {
                        crate::document_queue::lineage_claim_text(&entries, *index).as_deref()
                            == Some(api)
                    })
                    .unwrap(),
            )
        );
        let heads = vec![api.to_string(), contracts.to_string()];
        assert_eq!(
            resolve_claim_target("#rebase", &[contracts.to_string()]).unwrap(),
            contracts
        );
        assert_eq!(resolve_claim_target(contracts, &heads).unwrap(), contracts);
    }

    /// `#sharedleafclaimidentity`: `#choicetermcheck: pick`,
    /// `#flatcontextbullets: pick`, and `#duplicateordinalshift: pick` are
    /// three claims. `queue_head_identity` strips the leading `#parent:` and
    /// this key used to keep the parent only for a bare `#id`, so all three
    /// were `pick`. After one was consumed, `queue claim --item pick` painted
    /// `🟡` on every remaining row of that identity and admission rolled back
    /// when the visible markers were `["bare", "🟡", "🟡"]`
    /// (`claim_projection_unrepresentable`).
    #[test]
    fn shared_pick_leaf_keeps_its_parent_in_the_claim_identity() {
        use agent_doc_element_queue::QueueItemIdentity;

        let rows = [
            "#choicetermcheck: pick",
            "#flatcontextbullets: pick",
            "#duplicateordinalshift: pick",
        ];
        let identities: Vec<_> = rows.iter().map(|row| claim_identity(row)).collect();
        assert_eq!(
            identities[0],
            QueueItemIdentity::FreeText("#choicetermcheck: pick".into())
        );
        assert_eq!(
            identities[1],
            QueueItemIdentity::FreeText("#flatcontextbullets: pick".into())
        );
        assert_eq!(
            identities[2],
            QueueItemIdentity::FreeText("#duplicateordinalshift: pick".into())
        );
        assert_ne!(identities[0], identities[1]);
        assert_ne!(identities[1], identities[2]);
        assert_ne!(identities[0], claim_identity("pick"));
        assert_eq!(
            claim_identity("🟡 [#subagent:worker#1] #flatcontextbullets: Pick"),
            identities[1]
        );
        // A deeper `pick` leaf keeps every ancestor. Other free-text
        // remainders of a leading intent tag still strip.
        assert_eq!(
            claim_identity("#choicetermcheck: child: pick"),
            QueueItemIdentity::FreeText("#choicetermcheck: child: pick".into())
        );
        assert_ne!(
            claim_identity("#choicetermcheck: child: pick"),
            claim_identity("#flatcontextbullets: child: pick")
        );
        assert_eq!(
            claim_identity("#bug: The tmux panes are swapped."),
            claim_identity("the tmux panes are swapped.")
        );
        assert_eq!(
            claim_identity("#subagents: first"),
            claim_identity("#other: first")
        );
        assert_eq!(
            claim_identity("#parent: pick one"),
            claim_identity("pick one")
        );

        let body = "\
- #choicetermcheck
  - pick
- #flatcontextbullets
  - pick
- #duplicateordinalshift
  - pick
";
        let entries = crate::document_queue::parse(body).unwrap();
        let nested: Vec<_> = crate::document_queue::executable_prompt_indexes(&entries)
            .into_iter()
            .map(|index| {
                (
                    crate::document_queue::lineage_claim_text(&entries, index).unwrap(),
                    claim_identity_at(&entries, index).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            nested
                .iter()
                .map(|(text, _)| text.as_str())
                .collect::<Vec<_>>(),
            rows
        );
        assert_eq!(
            nested
                .iter()
                .map(|(_, identity)| identity)
                .collect::<Vec<_>>(),
            identities.iter().collect::<Vec<_>>()
        );

        let heads: Vec<String> = rows.iter().map(|row| (*row).to_string()).collect();
        assert_eq!(nest_leaf_matches("pick", &heads), heads);
        assert_eq!(
            resolve_claim_target("pick", &heads).unwrap(),
            "#choicetermcheck: pick"
        );
        assert_eq!(
            resolve_claim_target("#flatcontextbullets: pick", &heads).unwrap(),
            "#flatcontextbullets: pick"
        );
        let claimed = ClaimedQueueItems::from_identities([identities[1].clone()]);
        assert!(claimed.claims("#flatcontextbullets: pick"));
        assert!(!claimed.claims("#choicetermcheck: pick"));
        assert!(!claimed.claims("#duplicateordinalshift: pick"));
        assert!(!claimed.claims("pick"));
    }

    /// `#nostuckidentity`: haiven-api pull 869 kept `~~#adversarial-pr~~` and a
    /// new `📥 #adversarial-pr` under one parent. Strike unwrapping made them
    /// one claim, so admission saw `bare` and `🟡` and rolled the claim back.
    /// The live instruction keeps the nest vector. The struck copy takes a
    /// residue identity. A struck-only copy, including the same leaf under
    /// another parent, keeps the work identity so repair does not insert a row.
    #[test]
    fn struck_row_beside_a_live_sibling_does_not_share_its_claim_identity() {
        use agent_doc_element_queue::QueueItemIdentity;

        let parent = "https://github.com/haiven-dev/haiven-api/pull/869";
        let other = "https://github.com/haiven-dev/haiven-api/pull/870";
        let body = format!(
            "\
- ### {parent}
  - %% fix(chat): retry a failed fpe evaluation in shadow mode %%
  - ~~#address [#q-e41a2f57cc1f]~~
  - ~~#adversarial-pr~~
  - 📥 #adversarial-pr
- ### {other}
  - ~~#adversarial-pr~~
- ~~do [#requeue-me]~~
- 📥 do [#requeue-me]
- ~~do [#struck-only]~~
"
        );
        let entries = crate::document_queue::parse(&body).unwrap();
        fn row_text(entry: &crate::document_queue::QueueEntry) -> Option<&str> {
            match entry {
                crate::document_queue::QueueEntry::Prompt(prompt)
                | crate::document_queue::QueueEntry::Completed(prompt) => {
                    Some(prompt.text.as_str())
                }
                _ => None,
            }
        }
        let lineage_at = |needle: &str, completed: bool| {
            entries.iter().enumerate().find_map(|(index, entry)| {
                let is_completed = matches!(entry, crate::document_queue::QueueEntry::Completed(_));
                (is_completed == completed
                    && row_text(entry).is_some_and(|text| text.contains(needle)))
                .then_some(index)
            })
        };
        let struck = lineage_at("#adversarial-pr", true).expect("struck adversarial row");
        let live = lineage_at("#adversarial-pr", false).expect("live adversarial row");
        let struck_only_other = entries
            .iter()
            .enumerate()
            .find_map(|(index, entry)| {
                (matches!(entry, crate::document_queue::QueueEntry::Completed(_))
                    && row_text(entry) == Some("#adversarial-pr")
                    && crate::document_queue::lineage_claim_text(&entries, index)
                        .is_some_and(|text| text.starts_with(other)))
                .then_some(index)
            })
            .expect("struck-only adversarial row under the other parent");
        let live_lineage = crate::document_queue::lineage_claim_text(&entries, live).unwrap();
        let struck_lineage = crate::document_queue::lineage_claim_text(&entries, struck).unwrap();
        let live_identity = claim_identity_at(&entries, live).unwrap();
        let struck_identity = claim_identity_at(&entries, struck).unwrap();
        assert_eq!(live_lineage, format!("{parent}: #adversarial-pr"));
        assert_eq!(struck_lineage, live_lineage);
        assert_eq!(live_identity, claim_identity(&live_lineage));
        assert_ne!(struck_identity, live_identity);
        assert_eq!(
            struck_identity,
            QueueItemIdentity::FreeText(format!("struck-beside-live:text:{live_lineage}"))
        );
        let other_lineage =
            crate::document_queue::lineage_claim_text(&entries, struck_only_other).unwrap();
        assert_eq!(
            claim_identity_at(&entries, struck_only_other).unwrap(),
            claim_identity(&other_lineage),
            "a struck row with no live sibling keeps the work identity"
        );
        let claimed = ClaimedQueueItems::from_identities([live_identity.clone()]);
        assert!(claimed.claims_at(&entries, live));
        assert!(!claimed.claims_at(&entries, struck));
        assert!(!claimed.claims_at(&entries, struck_only_other));

        let requeue_struck = lineage_at("do [#requeue-me]", true).unwrap();
        let requeue_live = lineage_at("do [#requeue-me]", false).unwrap();
        let requeue_live_identity = claim_identity_at(&entries, requeue_live).unwrap();
        assert_eq!(
            requeue_live_identity,
            QueueItemIdentity::Id("requeue-me".to_string())
        );
        assert_eq!(
            claim_identity_at(&entries, requeue_struck).unwrap(),
            QueueItemIdentity::FreeText("struck-beside-live:id:requeue-me".to_string())
        );
        let struck_only = lineage_at("do [#struck-only]", true).unwrap();
        assert_eq!(
            claim_identity_at(&entries, struck_only).unwrap(),
            QueueItemIdentity::Id("struck-only".to_string())
        );

        let annotated = format!(
            "\
- {parent}
  - ~~#adversarial-pr~~
  - #adversarial-pr ⟦effect:2⟧
"
        );
        let annotated_entries = crate::document_queue::parse(&annotated).unwrap();
        let annotated_row = |completed: bool| {
            annotated_entries
                .iter()
                .enumerate()
                .find_map(|(index, entry)| {
                    let is_completed =
                        matches!(entry, crate::document_queue::QueueEntry::Completed(_));
                    (is_completed == completed
                        && row_text(entry).is_some_and(|text| text.contains("#adversarial-pr")))
                    .then_some(index)
                })
        };
        let annotated_struck = annotated_row(true).unwrap();
        let annotated_live = annotated_row(false).unwrap();
        let annotated_struck_lineage =
            crate::document_queue::lineage_claim_text(&annotated_entries, annotated_struck)
                .unwrap();
        assert_eq!(
            claim_identity_at(&annotated_entries, annotated_struck).unwrap(),
            claim_identity(&annotated_struck_lineage),
            "an effect-annotated live sibling is already a different claim"
        );
        assert_ne!(
            claim_identity_at(&annotated_entries, annotated_live).unwrap(),
            claim_identity(&annotated_struck_lineage)
        );
    }

    /// `#q-8383c546c6ca`: the memoized view of a document past the memo's size
    /// floor is the uncached derivation, on the first read and on a repeat.
    #[test]
    fn memoized_claim_queue_view_equals_the_uncached_derivation() {
        let mut body = String::new();
        for parent in 0..80 {
            body.push_str(&format!(
                "- ### https://github.com/example/repo/pull/{parent}\n  - ~~#review~~\n  - 📥 #review ⟦effect:{parent}⟧\n"
            ));
        }
        let content = format!("<!-- agent:queue go -->\n{body}<!-- /agent:queue -->\n");
        assert!(content.len() > 4 * 1024, "past the memo's size floor");
        let uncached = ClaimQueueView::from_content_uncached(&content);
        assert!(uncached.is_some());
        assert_eq!(ClaimQueueView::from_content(&content), uncached);
        assert_eq!(ClaimQueueView::from_content(&content), uncached);
    }

    /// `#nostuckidentity`: once the live row is claimed, later effect
    /// annotation of that same row carries the claim onto the annotated live
    /// copy. The struck predecessor is not the successor.
    #[test]
    fn effect_annotation_of_a_live_sibling_keeps_the_claim_off_the_struck_row() {
        let parent = "https://github.com/haiven-dev/haiven-api/pull/869";
        let leaf = format!("{parent}: #adversarial-pr");
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(&leaf, "subagent:nostuck", 100, 3600);
        let before = format!(
            "<!-- agent:queue go -->\n- ### {parent}\n  - ~~#adversarial-pr~~\n  - 🟡 [#subagent:nostuck#1] #adversarial-pr\n<!-- /agent:queue -->\n"
        );
        let before_view = ClaimQueueView::from_content(&before).unwrap();
        let stayed = ledger.follow_edits_in_view(100, &before_view);
        assert!(stayed.followed.is_empty(), "{stayed:?}");
        assert!(stayed.unfollowed_struck.is_empty(), "{stayed:?}");
        assert_eq!(ledger.claims[0].identity, claim_identity(&leaf));
        assert_eq!(ledger.claims[0].item_text, leaf);

        let annotated_leaf = format!("{leaf} ⟦effect:2⟧");
        let after = format!(
            "<!-- agent:queue go -->\n- ### {parent}\n  - ~~#adversarial-pr~~\n  - 🟡 [#subagent:nostuck#1] #adversarial-pr ⟦effect:2⟧\n<!-- /agent:queue -->\n"
        );
        let followed =
            ledger.follow_edits_in_view(101, &ClaimQueueView::from_content(&after).unwrap());
        assert_eq!(
            followed.followed,
            vec![(leaf.clone(), annotated_leaf.clone())]
        );
        assert!(followed.unfollowed_struck.is_empty(), "{followed:?}");
        assert_eq!(ledger.claims[0].identity, claim_identity(&annotated_leaf));
        assert_eq!(ledger.claims[0].item_text, annotated_leaf);
        assert_ne!(ledger.claims[0].identity, claim_identity("#adversarial-pr"));
    }

    /// A selected closeout records the executable leaf, while a worker claim
    /// records its full nest vector. Their binary-owned q-id is the stable
    /// bridge; otherwise the closeout gate asks the coordinator to answer work
    /// that a live worker already owns.
    #[test]
    fn claimed_nested_q_id_head_matches_its_selected_leaf() {
        let lineage =
            "https://github.com/btakita/agent-doc/pull/407: #fix-ci [#q-b77d4a62dd9f]".to_string();
        let claimed = ClaimedQueueItems::none().with_heads([&lineage]);

        assert!(claimed.claims("#fix-ci [#q-b77d4a62dd9f]"));
        assert!(!claimed.claims("#fix-ci [#q-another-attempt]"));
    }

    /// `#queueeffectidentity`: duplicate nested commands retain their effect
    /// suffix in claim lineage. Otherwise a newly-added bare `#address` claim
    /// fans out onto every earlier occurrence.
    #[test]
    fn nested_duplicate_effects_have_distinct_claim_identities() {
        let parent = "https://github.com/haiven-dev/haiven-contracts/pull/179";
        let body =
            format!("- {parent}\n  - #address ⟦effect:1⟧\n  - #address ⟦effect:3⟧\n  - #address\n");
        let entries = crate::document_queue::parse(&body).unwrap();
        let lineages = crate::document_queue::executable_prompt_indexes(&entries)
            .into_iter()
            .filter_map(|index| crate::document_queue::lineage_claim_text(&entries, index))
            .collect::<Vec<_>>();

        assert_eq!(
            lineages,
            vec![
                format!("{parent}: #address ⟦effect:1⟧"),
                format!("{parent}: #address ⟦effect:3⟧"),
                format!("{parent}: #address"),
            ]
        );
        let identities = lineages
            .iter()
            .map(|lineage| claim_identity(lineage))
            .collect::<HashSet<_>>();
        assert_eq!(
            identities.len(),
            3,
            "each nested effect is separately claimable"
        );
    }

    fn session(harness: &str, id: &str, pane: &str, pid: u32) -> ClaimOwnerSession {
        ClaimOwnerSession {
            harness: Some(harness.to_string()),
            session_id: Some(id.to_string()),
            pane: Some(pane.to_string()),
            pid: Some(pid),
        }
    }

    #[test]
    fn owner_session_liveness_requires_a_proven_lifecycle_event() {
        let mut ledger = QueueClaimLedger::default();
        let before_clear = session("claude", "pre-clear", "%180", 4242);
        ledger.claim_in_session(
            "do [#a]",
            "subagent:a",
            100,
            7200,
            Some(before_clear.clone()),
        );
        let claim = ledger.claims[0].clone();
        assert_eq!(claim.owner_session.as_ref(), Some(&before_clear));

        let observe = |owner_pid_alive, claude_session_start| {
            owner_session_liveness(
                &claim,
                OwnerSessionObservation {
                    owner_pid_alive,
                    claude_session_start,
                    grok_session_start: None,
                    supervised_harness: None,
                    bound_worker_running: false,
                },
            )
        };
        assert_eq!(observe(Some(true), None), ClaimOwnerLiveness::Live);
        assert_eq!(
            observe(Some(true), Some(("pre-clear", 150_000))),
            ClaimOwnerLiveness::Live
        );
        assert_eq!(
            observe(Some(true), Some(("post-clear", 200_000))),
            ClaimOwnerLiveness::Ended(OwnerSessionEndReason::SessionReplaced)
        );
        assert_eq!(
            observe(None, Some(("older-session", 100_999))),
            ClaimOwnerLiveness::Live
        );
        assert_eq!(
            observe(Some(false), None),
            ClaimOwnerLiveness::Ended(OwnerSessionEndReason::OwnerProcessExited)
        );

        // Another harness's start before the claim proves nothing.
        let codex_owner = QueueClaim {
            owner_session: Some(session("codex", "thread-a", "%180", 4242)),
            ..claim
        };
        assert_eq!(
            owner_session_liveness(
                &codex_owner,
                OwnerSessionObservation {
                    owner_pid_alive: Some(true),
                    claude_session_start: Some(("claude-session", 99_000)),
                    grok_session_start: None,
                    supervised_harness: None,
                    bound_worker_running: false,
                }
            ),
            ClaimOwnerLiveness::Live
        );
        let mut legacy = QueueClaimLedger::default();
        legacy.claim("do [#a]", "subagent:a", 100, 600);
        assert_eq!(
            owner_session_liveness(&legacy.claims[0], OwnerSessionObservation::default()),
            ClaimOwnerLiveness::Unrecorded
        );
        assert_eq!(ClaimOwnerSession::default().non_empty(), None);
    }

    /// `#claimownerliveness` (haiven-dev sdk-dev.md, 2026-12-11): a Grok
    /// coordinator in pane %1 bound two workers; the operator switched the
    /// document's `agent:` to Claude and the supervisor started Claude in that
    /// pane. No pid was recorded for the Grok owner and Grok ids never match a
    /// proven start, so both claims read live and stayed 🚧. A proven start of
    /// a different harness in the owner's pane after binding ends the owner.
    #[test]
    fn a_proven_start_of_another_harness_in_the_pane_ends_the_owner() {
        let mut ledger = QueueClaimLedger::default();
        let grok = ClaimOwnerSession {
            harness: Some("grok".to_string()),
            session_id: Some("01a260ca".to_string()),
            pane: Some("%1".to_string()),
            pid: None,
        };
        ledger.claim_in_session("promo variable", "subagent:promo", 100, 7200, Some(grok));
        ledger
            .start(
                "promo variable",
                "subagent:promo",
                "01a2635f",
                110,
                7200,
                Some(1),
            )
            .unwrap();
        let grok_claim = ledger.claims[0].clone();
        let observe = |claim: &QueueClaim, claude, grok| {
            owner_session_liveness(
                claim,
                OwnerSessionObservation {
                    owner_pid_alive: None,
                    claude_session_start: claude,
                    grok_session_start: grok,
                    supervised_harness: None,
                    bound_worker_running: false,
                },
            )
        };
        // The switch: Claude started in the Grok owner's pane afterwards.
        assert_eq!(
            observe(&grok_claim, Some(("376f5e6b", 3_500_000)), None),
            ClaimOwnerLiveness::Ended(OwnerSessionEndReason::SessionReplaced)
        );
        // A Claude start from before the claim was bound is history.
        assert_eq!(
            observe(&grok_claim, Some(("376f5e6b", 99_000)), None),
            ClaimOwnerLiveness::Live
        );
        // A later Grok start is not compared by id: Grok's captured id is not
        // the claim's `GROK_SESSION_ID`.
        assert_eq!(
            observe(&grok_claim, None, Some(("32a2e65f", 3_500_000))),
            ClaimOwnerLiveness::Live
        );
        // The reverse switch ends a Claude owner the same way.
        let claude_claim = QueueClaim {
            owner_session: Some(session("claude", "376f5e6b", "%1", 4242)),
            ..grok_claim.clone()
        };
        assert_eq!(
            observe(&claude_claim, None, Some(("32a2e65f", 3_500_000))),
            ClaimOwnerLiveness::Ended(OwnerSessionEndReason::SessionReplaced)
        );
        // Without a recorded pane nothing places the owner in that pane.
        let paneless = QueueClaim {
            owner_session: Some(ClaimOwnerSession {
                pane: None,
                ..grok_claim.owner_session.clone().unwrap()
            }),
            ..grok_claim
        };
        assert_eq!(
            observe(&paneless, Some(("376f5e6b", 3_500_000)), None),
            ClaimOwnerLiveness::Live
        );
    }

    /// `#claimownerliveness`: a later document actor row for the owner's pane
    /// ends the owner only when its harness differs (a harness switch). Its
    /// session id is the document's `agent_doc_session`, a different id space
    /// from the harness conversation id a claim records, so a same-harness row
    /// is never a replacement (`#claimownerliveness`).
    #[test]
    fn a_document_actor_row_ends_the_owner_only_on_a_harness_switch() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;

        let mut ledger = QueueClaimLedger::default();
        let grok = ClaimOwnerSession {
            harness: Some("grok".to_string()),
            session_id: Some("32a2e65f".to_string()),
            pane: Some("%1".to_string()),
            pid: None,
        };
        ledger.claim_in_session(
            "record global chats",
            "subagent:p137global",
            1_000,
            7_200,
            Some(grok),
        );
        let mut claim = ledger.claims.remove(0);
        claim.state = QueueClaimState::Running;
        claim.worker = Some(QueueWorkerBinding {
            worker_id: "01a27725".into(),
            started_at_secs: 1_010,
        });
        let judge = |claim: &QueueClaim, supervised| {
            owner_session_liveness(
                claim,
                OwnerSessionObservation {
                    owner_pid_alive: None,
                    claude_session_start: None,
                    grok_session_start: Some(("01a28630", 3_500_000)),
                    supervised_harness: supervised,
                    bound_worker_running: false,
                },
            )
        };
        // A later same-harness row, in either spelling, leaves the owner live.
        assert_eq!(
            judge(&claim, Some(("grok", 2_000))),
            ClaimOwnerLiveness::Live
        );
        assert_eq!(
            judge(&claim, Some(("grok-build", 2_000))),
            ClaimOwnerLiveness::Live
        );
        assert_eq!(judge(&claim, None), ClaimOwnerLiveness::Live);
        assert_eq!(
            claim
                .visible_projection_for_owner(ClaimOwnerLiveness::Live)
                .prefix(),
            "🚧"
        );
        // A harness switch in the actor row is a replacement, without a
        // session-start capture.
        let replaced = judge(&claim, Some(("claude-code", 2_000)));
        assert_eq!(
            replaced,
            ClaimOwnerLiveness::Ended(OwnerSessionEndReason::SessionReplaced)
        );
        assert_eq!(claim.state, QueueClaimState::Running);
        assert_eq!(claim.visible_projection_for_owner(replaced).prefix(), "⚠️");
        assert!(claim.blocks_dispatch(2_000));
        assert_eq!(
            claim.lifecycle_projection_marker(2_000, |_| replaced),
            QueueLifecycleMarker::Lost
        );
        // A row from before the claim is history.
        assert_eq!(
            judge(&claim, Some(("claude-code", 1_000))),
            ClaimOwnerLiveness::Live
        );
        // A later heartbeat adopts past an older actor row.
        claim.heartbeat_at_secs = Some(2_500);
        assert_eq!(
            judge(&claim, Some(("claude-code", 2_000))),
            ClaimOwnerLiveness::Live
        );
    }

    /// `#claimownerliveness` regression (agent-loop `agent-doc-bugs.md`,
    /// 2026-12-19): a Claude coordinator (`db37c29d`, pane `%66`, pid
    /// `2239629`) kept one session all day, compacted once, and kept taking
    /// turns. Each turn wrote a `prompt_ready` actor row (`claude-code`,
    /// session = the document's `agent_doc_session`) after the claim's last
    /// heartbeat, and every running claim read `SessionReplaced`. A same
    /// session, same pid, same pane owner is live however many actor rows
    /// follow; only a proven start of another conversation replaces it.
    #[test]
    fn a_compacted_claude_coordinator_with_the_same_session_is_not_replaced() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim_in_session(
            "fix the false loss",
            "subagent:lostroot",
            1_000,
            7_200,
            Some(session("claude", "db37c29d", "%66", 2_239_629)),
        );
        let mut claim = ledger.claims.remove(0);
        claim.state = QueueClaimState::Running;
        claim.worker = Some(QueueWorkerBinding {
            worker_id: "a7e2c0ffee".into(),
            started_at_secs: 1_010,
        });
        let judge = |claude_session_start, supervised| {
            owner_session_liveness(
                &claim,
                OwnerSessionObservation {
                    owner_pid_alive: Some(true),
                    claude_session_start,
                    grok_session_start: None,
                    supervised_harness: supervised,
                    bound_worker_running: false,
                },
            )
        };
        // The startup capture of this very session, then a turn's actor row
        // long after the claim (the compaction refuses a capture of its own).
        assert_eq!(
            judge(Some(("db37c29d", 500_000)), Some(("claude-code", 5_000))),
            ClaimOwnerLiveness::Live
        );
        assert_eq!(
            judge(None, Some(("claude", 5_000))),
            ClaimOwnerLiveness::Live
        );
        assert_eq!(
            claim
                .visible_projection_for_owner(judge(None, Some(("claude-code", 5_000))))
                .prefix(),
            "🚧"
        );
        // A proven `/clear` of that pane after the claim still replaces it.
        assert_eq!(
            judge(Some(("4b1dc1ea", 5_000_000)), Some(("claude-code", 5_000))),
            ClaimOwnerLiveness::Ended(OwnerSessionEndReason::SessionReplaced)
        );
    }

    /// A replacement of the pane's coordinator (here a harness switch in the
    /// actor row) while the harness still reports the bound spawn running
    /// leaves that spawn `🚧`. The same replacement paints `⚠️` when the spawn
    /// is not still running (haiven-dev `sdk-dev.md`, 2026-12-17).
    #[test]
    fn a_running_spawn_stays_marked_running_when_its_coordinator_session_is_replaced() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;

        let mut ledger = QueueClaimLedger::default();
        ledger.claim_in_session(
            "record global chats",
            "subagent:p137global",
            1_000,
            7_200,
            Some(ClaimOwnerSession {
                harness: Some("grok".to_string()),
                session_id: Some("32a2e65f".to_string()),
                pane: Some("%1".to_string()),
                pid: None,
            }),
        );
        let mut claim = ledger.claims.remove(0);
        claim.state = QueueClaimState::Running;
        claim.worker = Some(QueueWorkerBinding {
            worker_id: "01a27725".into(),
            started_at_secs: 1_010,
        });
        let judge = |running: bool| {
            owner_session_liveness(
                &claim,
                OwnerSessionObservation {
                    owner_pid_alive: None,
                    claude_session_start: None,
                    grok_session_start: None,
                    supervised_harness: Some(("claude-code", 2_000)),
                    bound_worker_running: running,
                },
            )
        };
        let live = judge(true);
        assert_eq!(live, ClaimOwnerLiveness::Live);
        assert_eq!(claim.visible_projection_for_owner(live).prefix(), "🚧");
        assert_eq!(
            claim.lifecycle_projection_marker(2_000, |_| live),
            QueueLifecycleMarker::Running
        );
        assert!(claim.blocks_dispatch(2_000));
        // Process exit still ends the owner: an in-process spawn died with it.
        assert_eq!(
            owner_session_liveness(
                &claim,
                OwnerSessionObservation {
                    owner_pid_alive: Some(false),
                    claude_session_start: None,
                    grok_session_start: None,
                    supervised_harness: Some(("claude-code", 2_000)),
                    bound_worker_running: true,
                },
            ),
            ClaimOwnerLiveness::Ended(OwnerSessionEndReason::OwnerProcessExited)
        );
        let replaced = judge(false);
        assert_eq!(
            replaced,
            ClaimOwnerLiveness::Ended(OwnerSessionEndReason::SessionReplaced)
        );
        assert_eq!(claim.visible_projection_for_owner(replaced).prefix(), "⚠️");
        assert!(
            !claim
                .visible_projection_for_owner(replaced)
                .prefix()
                .contains('🚧')
        );
    }

    /// Adoption: the post-`/clear` coordinator refreshes the claim under the
    /// same owner and its own session; the claim is live again for it. A
    /// refresh without a session keeps the recorded one.
    #[test]
    fn refresh_in_session_adopts_the_claim_into_the_caller_session() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim_in_session(
            "do [#a]",
            "subagent:a",
            100,
            600,
            Some(session("claude", "pre-clear", "%180", 1)),
        );
        ledger
            .start("#a", "subagent:a", "worker:a", 101, 600, Some(1))
            .unwrap();
        let after_clear = session("claude", "post-clear", "%180", 1);
        let adopted = ledger
            .refresh_in_session("#a", "subagent:a", 200, 600, Some(after_clear.clone()))
            .unwrap();
        assert_eq!(adopted.owner_session.as_ref(), Some(&after_clear));
        assert_eq!(adopted.expires_at_secs, 800);
        assert_eq!(
            owner_session_liveness(
                &adopted,
                OwnerSessionObservation {
                    owner_pid_alive: Some(true),
                    claude_session_start: Some(("earlier-start", 199_000)),
                    grok_session_start: None,
                    supervised_harness: None,
                    bound_worker_running: false,
                }
            ),
            ClaimOwnerLiveness::Live
        );
        let kept = ledger.refresh("#a", "subagent:a", 300, 600).unwrap();
        assert_eq!(kept.owner_session.as_ref(), Some(&after_clear));
        // A stored ledger without the field still loads.
        let legacy = QueueClaimLedger::from_state_payload(
            r#"{"claims":[{"identity":{"kind":"id","key":"a"},"item_text":"do [#a]","owner":"subagent:a","claimed_at_secs":1,"expires_at_secs":2}]}"#,
        )
        .unwrap();
        assert_eq!(legacy.claims[0].owner_session, None);
    }

    /// `#freetextqueue`: a claimed free-text head promoted into `do [#id]`
    /// keeps its claim under the new id (2026-10-10: the claimed
    /// "Run Agent Doc on frontend.md crashed …" head became
    /// `do [#runfrontendcrashed]` and resurfaced as unclaimed dispatch work).
    #[test]
    fn transfer_promoted_carries_claim_to_the_minted_id_head() {
        let head = "Run Agent Doc on frontend.md crashed with a panic in the route";
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(head, "subagent:frontendcrash", 100, 600);

        let moved =
            ledger.transfer_promoted(200, &[(head.to_string(), "RunFrontendCrashed".to_string())]);
        assert_eq!(
            moved,
            vec![(
                head.to_string(),
                "runfrontendcrashed".to_string(),
                "subagent:frontendcrash".to_string()
            )]
        );

        let live: HashSet<QueueItemIdentity> =
            [claim_identity("🚧 do [#runfrontendcrashed]")].into();
        let owners = ledger.owners(200, Some(&live));
        assert_eq!(
            owners.get(&claim_identity("do [#runfrontendcrashed]")),
            Some(&"subagent:frontendcrash".to_string())
        );
        assert!(
            ledger
                .claimed_items(200, Some(&live))
                .claims("do [#runfrontendcrashed]")
        );
        let target = ledger
            .claims
            .iter()
            .find(|claim| claim.identity == claim_identity("[#runfrontendcrashed]"))
            .unwrap();
        assert_eq!(
            target.expires_at_secs, 700,
            "expiry is inherited, not renewed"
        );

        // Idempotent on retry, and survives the on-load re-key.
        let before = ledger.clone();
        ledger.transfer_promoted(200, &[(head.to_string(), "runfrontendcrashed".to_string())]);
        assert_eq!(ledger, before);
        assert!(!ledger.rekey());
    }

    #[test]
    fn prompt_identity_admission_carries_a_legacy_claim_to_the_q_id() {
        let source = "review the release";
        let target = "review the release [#q-stable]";
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(source, "subagent:review", 100, 600);

        let moved = ledger
            .transfer_prompt_identity_admissions(200, &[(source.to_string(), target.to_string())]);
        assert_eq!(
            moved,
            vec![(
                source.to_string(),
                target.to_string(),
                "subagent:review".to_string()
            )]
        );
        assert_eq!(ledger.claims[0].identity, claim_identity(target));
        assert!(
            ledger
                .claimed_items(200, None)
                .claims("🚧 review the release [#q-stable]")
        );
    }

    #[test]
    fn transfer_promoted_requires_exact_source_identity_and_live_claim() {
        let head = "Run Agent Doc on frontend.md crashed with a panic in the route";
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(head, "subagent:frontendcrash", 100, 600);

        // A different head (even one containing the claimed text) is not lineage.
        assert!(
            ledger
                .transfer_promoted(
                    200,
                    &[(format!("{head} and also the backend"), "other".to_string())]
                )
                .is_empty()
        );
        // An expired claim is not carried.
        assert!(
            ledger
                .transfer_promoted(800, &[(head.to_string(), "late".to_string())])
                .is_empty()
        );
        assert_eq!(ledger.claims.len(), 1);
    }

    #[test]
    fn transfer_promoted_never_takes_over_a_distinct_live_id_attempt() {
        let head = "Run Agent Doc on frontend.md crashed with a panic in the route";
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(head, "subagent:a", 100, 600);
        ledger.claim("do [#x]", "subagent:b", 100, 600);
        assert!(
            ledger
                .transfer_promoted(200, &[(head.to_string(), "x".to_string())])
                .is_empty()
        );
        let live: HashSet<QueueItemIdentity> = [claim_identity("do [#x]")].into();
        assert_eq!(
            ledger
                .owners(200, Some(&live))
                .get(&claim_identity("do [#x]")),
            Some(&"subagent:b".to_string())
        );

        let mut same_owner = QueueClaimLedger::default();
        same_owner.claim(head, "subagent:a", 100, 600);
        same_owner.claim("do [#x]", "subagent:a", 100, 600);
        assert!(
            same_owner
                .transfer_promoted(200, &[(head.to_string(), "x".to_string())])
                .is_empty(),
            "an owner label is not proof that two live attempts share lineage"
        );
        assert_eq!(same_owner.claims.len(), 2);
    }

    #[test]
    fn identity_is_marker_invariant_and_id_backed() {
        assert_eq!(claim_identity("🚧 do [#a]"), claim_identity("[#a]"));
        assert_eq!(
            claim_identity("📌 #gh-fix https://x/issues/109"),
            claim_identity("#gh-fix https://x/issues/109")
        );
        assert_ne!(
            claim_identity("#gh-fix https://x/issues/109"),
            claim_identity("#gh-fix https://x/issues/110")
        );
    }

    #[test]
    fn claim_refresh_fences_live_takeover_then_reclaims_lost_generation() {
        let mut ledger = QueueClaimLedger::default();
        assert_eq!(
            ledger.claim("do [#a]", "subagent:a", 100, 10),
            ClaimOutcome::Created
        );
        assert_eq!(
            ledger.claim("🚧 do [#a]", "subagent:a", 105, 10),
            ClaimOutcome::Refreshed
        );
        assert_eq!(ledger.claims[0].expires_at_secs, 115);
        assert_eq!(
            ledger.claim("[#a]", "subagent:b", 106, 10),
            ClaimOutcome::HeldByOther
        );
        assert_eq!(ledger.claims.len(), 1);
        assert_eq!(ledger.claims[0].owner, "subagent:a");
        assert_eq!(ledger.claims[0].generation, 1);
        assert_eq!(
            ledger.claim("[#a]", "subagent:b", 116, 10),
            ClaimOutcome::Reassigned
        );
        assert_eq!(ledger.claims[0].generation, 2);
        assert_eq!(ledger.release("do [#a]").unwrap().owner, "subagent:b");
        assert!(ledger.release("do [#a]").is_none());
    }

    /// `#reportcompleteselector` (agent-doc-bugs.md, 2026-11-04): the
    /// waiting row `⟦you: 1 · …⟧ [#lazilyreleasedecision] Decide … (#x): push
    /// it …` was claimed by its full text. Its `: ` makes that text a
    /// free-text nest vector, so `report-complete --item
    /// '#lazilyreleasedecision'` found "no subagent claim". Every id selector
    /// resolves the row, whichever selector the claim used.
    #[test]
    fn id_selectors_resolve_a_row_claimed_by_its_full_text() {
        let full = concat!(
            "⟦you: 1 · agent: 0 · done: 0⟧ [#lazilyreleasedecision] Decide for lazily-rs ",
            "29fde5a8c6 (#lazilysqlitestoreopen): push it to lazily-rs main, and publish ",
            "a lazily release (source: agent:backlog [#lazilysqlitestoreopen]) ",
            "<!-- agent-doc:waiting-item -->",
        );
        assert!(
            !claim_identity(full).is_id_backed(),
            "the regression premise: the full text keys as free text"
        );
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(full, "subagent:lazilyrelease", 100, 600);
        for selector in [
            full,
            "lazilyreleasedecision",
            "#lazilyreleasedecision",
            "[#lazilyreleasedecision]",
            "do [#lazilyreleasedecision]",
            "  #LazilyReleaseDecision  ",
        ] {
            let claim = ledger
                .resolve_selector(selector)
                .unwrap()
                .unwrap_or_else(|| panic!("{selector:?} must resolve the claimed row"));
            assert_eq!(claim.item_text, full, "{selector:?}");
        }
        for unrelated in ["lazilysqlitestoreopen", "#other", "do [#other]", "push it"] {
            assert!(
                ledger.resolve_selector(unrelated).unwrap().is_none(),
                "{unrelated:?} names another row"
            );
        }
        assert_eq!(
            ledger.claims.len(),
            1,
            "resolution never mutates the ledger"
        );
    }

    /// The reverse direction and nest vectors: a row claimed by `do [#id]`
    /// resolves from its full row text and from a nest vector ending in it;
    /// a row claimed as a nest vector resolves from its bare id.
    #[test]
    fn id_selectors_resolve_bare_and_nest_vector_claims_both_ways() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("do [#alpha]", "subagent:alpha", 100, 600);
        ledger.claim("Release prep: do [#beta]", "subagent:beta", 100, 600);
        for (selector, expected) in [
            ("🚧 [#subagent:alpha#1] do [#alpha]", "do [#alpha]"),
            ("Some parent: do [#alpha]", "do [#alpha]"),
            ("alpha", "do [#alpha]"),
            ("Release prep: do [#beta]", "Release prep: do [#beta]"),
            ("beta", "Release prep: do [#beta]"),
            ("#beta", "Release prep: do [#beta]"),
            ("do [#beta]", "Release prep: do [#beta]"),
        ] {
            let claim = ledger.resolve_selector(selector).unwrap();
            assert_eq!(
                claim.map(|claim| claim.item_text.as_str()),
                Some(expected),
                "{selector:?}"
            );
        }
    }

    /// An id two claims carry (the same bare `#tag` under two parents is two
    /// claims, `#nestlistlineage`) is not a
    /// selector for either: it refuses with both candidates, while each
    /// exact nest vector still resolves its own claim.
    #[test]
    fn an_id_selector_carried_by_two_claims_refuses_with_the_candidates() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("Parent one: #rebase", "subagent:one", 100, 600);
        ledger.claim("Parent two: #rebase", "subagent:two", 100, 600);
        let refused = ledger.resolve_selector("#rebase").unwrap_err();
        assert_eq!(refused.id, "rebase");
        assert_eq!(
            refused.candidates,
            vec!["Parent one: #rebase", "Parent two: #rebase"]
        );
        let message = refused.to_string();
        assert!(message.contains("Parent one: #rebase"), "{message}");
        assert!(message.contains("Parent two: #rebase"), "{message}");
        assert_eq!(
            ledger
                .resolve_selector("Parent two: #rebase")
                .unwrap()
                .map(|claim| claim.owner.as_str()),
            Some("subagent:two")
        );
    }

    /// A binary-admitted trailing `[#q-…]` names otherwise free-text work.
    #[test]
    fn a_generated_prompt_id_selector_resolves_its_free_text_row() {
        let mut ledger = QueueClaimLedger::default();
        let row = "Add Dillon and Eddie to the approvers list [#q-c2010d98af04]";
        ledger.claim(row, "subagent:dillon", 100, 600);
        assert_eq!(
            ledger
                .resolve_selector("#q-c2010d98af04")
                .unwrap()
                .map(|claim| claim.item_text.as_str()),
            Some(row)
        );
    }

    /// `#parkedworkerstop`: a waiting-on-own-background-work stop is proof of
    /// life that also parks the worker. The coordinator's refresh after its
    /// continue, a fresh start, a freeze, or a report clears the park. A
    /// ledger written before the field existed reads as not parked.
    #[test]
    fn a_waiting_stop_parks_the_worker_until_a_refresh_start_freeze_or_report() {
        let started = || {
            let mut ledger = QueueClaimLedger::default();
            ledger.claim("do [#a]", "subagent:a", 100, 10);
            ledger
                .start("#a", "subagent:a", "worker:a", 101, 10, Some(1))
                .unwrap();
            let tasks = ["bash-1".to_string()];
            let claim = ledger
                .record_worker_proof_of_life(
                    "do [#a]",
                    Some(1),
                    "worker:a",
                    WorkerBackgroundWait {
                        task_ids: &tasks,
                        child_agent_ids: &[],
                    },
                    102,
                    50,
                )
                .unwrap();
            let parked = claim.parked_on_own_background_work().expect("parked");
            assert_eq!(parked.parked_at_secs, 102);
            assert_eq!(parked.task_ids, tasks.to_vec());
            assert_eq!(claim.heartbeat_at_secs, Some(102));
            ledger
        };

        let mut refreshed = started();
        let claim = refreshed
            .refresh_attempt_in_session("do [#a]", "subagent:a", 103, 50, None, Some(1))
            .unwrap();
        assert!(claim.parked.is_none(), "{claim:#?}");

        let mut restarted = started();
        let claim = restarted
            .start("#a", "subagent:a", "worker:a", 103, 10, Some(1))
            .unwrap();
        assert!(claim.parked.is_none(), "{claim:#?}");

        let mut frozen = started();
        let claim = frozen
            .freeze_attempt(
                "do [#a]",
                Some(1),
                103,
                "subagent ended before coordinator integration: done",
            )
            .unwrap();
        assert!(claim.parked.is_none(), "{claim:#?}");
        assert!(claim.parked_on_own_background_work().is_none());

        let mut reported = started();
        let claim = reported.report("do [#a]", Some(1)).unwrap();
        assert!(claim.parked.is_none(), "{claim:#?}");

        // Serialized without the field when not parked; an older ledger
        // without it deserializes as not parked.
        let mut legacy = serde_json::to_value(&refreshed.claims[0]).unwrap();
        assert!(legacy.get("parked").is_none(), "{legacy}");
        legacy.as_object_mut().unwrap().remove("parked");
        let claim: QueueClaim = serde_json::from_value(legacy).unwrap();
        assert!(claim.parked_on_own_background_work().is_none());
        let parked = serde_json::to_value(&started().claims[0]).unwrap();
        assert_eq!(parked["parked"]["task_ids"], serde_json::json!(["bash-1"]));

        // `#childagentlive`: a later stop while a nested agent the worker
        // started still runs is proof of life without a park, and it clears
        // the earlier one: the child's turn owns the row and the harness
        // resumes the worker when it stops.
        let mut child_running = started();
        let tasks = ["agent-1".to_string(), "bash-1".to_string()];
        let claim = child_running
            .record_worker_proof_of_life(
                "do [#a]",
                Some(1),
                "worker:a",
                WorkerBackgroundWait {
                    task_ids: &tasks,
                    child_agent_ids: &tasks[..1],
                },
                104,
                50,
            )
            .unwrap();
        assert!(
            claim.parked_on_own_background_work().is_none(),
            "{claim:#?}"
        );
        assert_eq!(claim.heartbeat_at_secs, Some(104));
        assert_eq!(claim.state, QueueClaimState::Running);
    }

    #[test]
    fn refresh_extends_only_the_same_owners_live_claim() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("do [#a]", "subagent:a", 100, 10);
        ledger
            .start("#a", "subagent:a", "worker:a", 101, 10, Some(1))
            .unwrap();

        // Same owner, live claim: the TTL moves, claimed_at does not.
        let refreshed = ledger.refresh("🚧 [#a]", "subagent:a", 105, 50).unwrap();
        assert_eq!(refreshed.expires_at_secs, 155);
        assert_eq!(refreshed.claimed_at_secs, 100);
        assert_eq!(ledger.claims[0].expires_at_secs, 155);

        // Another owner is refused and the claim is untouched.
        let other = ledger
            .refresh("do [#a]", "subagent:b", 106, 50)
            .unwrap_err();
        assert_eq!(
            other.reason,
            RefreshRefusal::OtherOwner {
                holder: "subagent:a".to_string()
            }
        );
        assert_eq!(ledger.claims[0].owner, "subagent:a");
        assert_eq!(ledger.claims[0].expires_at_secs, 155);

        // A bound worker has no runtime timeout. Its owner may refresh after
        // the reminder window elapsed without a special revival path.
        let refreshed = ledger.refresh("do [#a]", "subagent:a", 155, 50).unwrap();
        assert_eq!(refreshed.expires_at_secs, 205);
        assert!(
            ledger.claimed_items(155, None).claims("do [#a]"),
            "a bound running worker still holds the row after its TTL"
        );

        // An unclaimed item is refused and no claim is created.
        let unclaimed = ledger
            .refresh("do [#b]", "subagent:a", 106, 50)
            .unwrap_err();
        assert_eq!(unclaimed.reason, RefreshRefusal::Unclaimed);
        assert_eq!(ledger.claims.len(), 1);
    }

    #[test]
    fn hash_id_resolves_a_preset_prefixed_head() {
        let heads = vec![
            "#gh-fix https://x/issues/110".to_string(),
            "#subagents do [#preflightdeadline]".to_string(),
        ];
        assert_eq!(
            resolve_claim_target("#preflightdeadline", &heads).unwrap(),
            "#subagents do [#preflightdeadline]"
        );
        assert_eq!(
            resolve_claim_target("#subagents do [#preflightdeadline]", &heads).unwrap(),
            "#subagents do [#preflightdeadline]"
        );
        let miss = resolve_claim_target("#nosuch", &heads).unwrap_err();
        let message = miss.to_string();
        assert!(
            message.starts_with("no live queue head matches \"#nosuch\"; live heads: "),
            "{message}"
        );
        assert!(
            message.contains("#subagents do [#preflightdeadline]"),
            "{message}"
        );
        // `#subagents do [#a]` now keys on `a` itself, so `#a` resolves it
        // directly; ambiguity needs two heads that only REFERENCE the id.
        assert_eq!(
            resolve_claim_target("#a", &["#subagents do [#a]".to_string()]).unwrap(),
            "#subagents do [#a]"
        );
        let twins = vec![
            "review do [#a] later".to_string(),
            "then also do [#a] again".to_string(),
        ];
        assert!(
            !resolve_claim_target("#a", &twins)
                .unwrap_err()
                .ambiguous
                .is_empty()
        );
        assert_eq!(
            referenced_queue_ids("#subagents do [#A] and do #b-2"),
            vec!["a", "b-2"]
        );
    }

    #[test]
    fn claim_handle_uses_only_the_structural_head_identity() {
        assert_eq!(claim_item_handle("do [#work] with notes"), "#work");
        assert_eq!(claim_item_handle("[#work] verify it"), "#work");
        assert_eq!(
            claim_item_handle("verify [#work] yourself"),
            "verify [#work] yourself"
        );
    }

    /// `#claimdispatchidentity` (live 2026-10-03): the operator edited the
    /// claimed `#subagents: <url>` into `#subagents: #gh-fix <url>` while the
    /// subagent worked. The claim must follow the edit (still claimed, still a
    /// live head, never pruned as closed), and a retarget to a different URL
    /// or id must not inherit it.
    #[test]
    fn claim_follows_a_tag_edit_but_not_a_retarget() {
        let url = "https://github.com/btakita/agent-doc/issues/120";
        let claimed_line = format!("#subagents: {url}");
        let edited_line = format!("#subagents: #gh-fix {url}");
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(&claimed_line, "subagent:gh120", 100, 1000);

        let live_after_edit: HashSet<_> = [claim_identity(&edited_line)].into_iter().collect();
        let claimed = ledger.claimed_items(105, Some(&live_after_edit));
        assert!(
            claimed.claims(&edited_line),
            "the edited line keeps its claim"
        );
        assert!(claimed.claims(&format!("🚧 {edited_line}")));
        assert_eq!(
            ledger.prune(105, Some(&live_after_edit)),
            0,
            "an edited claimed line is not a closed item"
        );
        assert_eq!(
            resolve_claim_target(&claimed_line, std::slice::from_ref(&edited_line)).unwrap(),
            edited_line,
            "release/refresh by the original text still finds the edited head"
        );

        let retarget = "#subagents: #gh-fix https://github.com/btakita/agent-doc/issues/121";
        let live_after_retarget: HashSet<_> = [claim_identity(retarget)].into_iter().collect();
        assert!(
            !ledger
                .claimed_items(105, Some(&live_after_retarget))
                .claims(retarget),
            "a different issue is a different task"
        );
        assert_eq!(ledger.prune(105, Some(&live_after_retarget)), 1);

        let mut ids = QueueClaimLedger::default();
        ids.claim("do [#a]", "subagent:a", 100, 1000);
        let items = ids.claimed_items(105, None);
        assert!(items.claims("#subagents do [#a]"));
        assert!(items.claims("#subagents: #gh-fix do [#a]"));
        assert!(
            !items.claims("#subagents do [#b]"),
            "a different id is a retarget"
        );
    }

    /// A ledger stored under the old tag-sensitive key is re-keyed on load, so
    /// a claim taken before the upgrade still covers the edited head.
    #[test]
    fn rekey_migrates_tag_sensitive_free_text_claims() {
        let url = "https://x/issues/120";
        let mut ledger = QueueClaimLedger {
            claims: vec![
                QueueClaim {
                    identity: QueueItemIdentity::FreeText(format!("#subagents: {url}")),
                    item_text: format!("#subagents: {url}"),
                    owner: "subagent:a".into(),
                    generation: 0,
                    state: QueueClaimState::Claimed,
                    lost_from: None,
                    completion_recovered_after_loss: false,
                    publication_state: None,
                    native_spawn_pending: Some(false),
                    worker: None,
                    dispatch_policy: None,
                    tracked_item_aliases: Vec::new(),
                    claimed_at_secs: 1,
                    expires_at_secs: 50,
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
                },
                QueueClaim {
                    identity: QueueItemIdentity::FreeText(format!("#gh-fix {url}")),
                    item_text: format!("#gh-fix {url}"),
                    owner: "subagent:b".into(),
                    generation: 0,
                    state: QueueClaimState::Claimed,
                    lost_from: None,
                    completion_recovered_after_loss: false,
                    publication_state: None,
                    native_spawn_pending: Some(false),
                    worker: None,
                    dispatch_policy: None,
                    tracked_item_aliases: Vec::new(),
                    claimed_at_secs: 2,
                    expires_at_secs: 90,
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
                },
            ],
            cancellations: Vec::new(),
        };
        assert!(ledger.rekey());
        assert_eq!(ledger.claims.len(), 1, "one work identity, one claim");
        assert_eq!(ledger.claims[0].owner, "subagent:b");
        assert!(
            ledger
                .claimed_items(10, None)
                .claims(&format!("#subagents: #gh-fix {url}"))
        );
        assert!(!ledger.rekey(), "rekey is idempotent");
    }

    /// A rolling-upgrade ledger can contain two old tag-sensitive keys for the
    /// same current work identity. Reported completion is monotonic within one
    /// attempt: a later-TTL lost copy must not discard the worker result.
    #[test]
    fn rekey_never_downgrades_same_generation_reported_evidence_to_lost() {
        let url = "https://x/issues/120";
        let reported_text = format!("#subagents: {url}");
        let lost_text = format!("#gh-fix {url}");
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(&reported_text, "subagent:reported", 1, 10);
        ledger
            .start(
                &reported_text,
                "subagent:reported",
                "worker:reported",
                1,
                10,
                Some(1),
            )
            .unwrap();
        ledger.report(&reported_text, Some(1)).unwrap();
        ledger.claims[0].identity = QueueItemIdentity::FreeText(reported_text.clone());

        let mut lost = ledger.claims[0].clone();
        lost.identity = QueueItemIdentity::FreeText(lost_text.clone());
        lost.item_text = lost_text;
        lost.owner = "subagent:lost-copy".into();
        lost.state = QueueClaimState::Lost;
        lost.worker = None;
        lost.expires_at_secs = 10_000;
        ledger.claims.push(lost);

        assert!(ledger.rekey());
        assert_eq!(ledger.claims.len(), 1);
        assert_eq!(ledger.claims[0].state, QueueClaimState::Reported);
        assert_eq!(ledger.claims[0].owner, "subagent:reported");
        assert!(!ledger.claims[0].is_expired(u64::MAX));
        let live: HashSet<_> = [claim_identity(&reported_text)].into_iter().collect();
        assert_eq!(ledger.prune(u64::MAX, Some(&live)), 0);
        assert_eq!(ledger.claims[0].state, QueueClaimState::Reported);
    }

    /// Generation remains the outer attempt fence: completion from an older
    /// worker cannot override a newer, explicitly requeued attempt.
    #[test]
    fn rekey_prefers_newer_generation_before_reported_state() {
        let url = "https://x/issues/120";
        let reported_text = format!("#subagents: {url}");
        let lost_text = format!("#gh-fix {url}");
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(&reported_text, "subagent:old", 1, 10);
        ledger
            .start(&reported_text, "subagent:old", "worker:old", 1, 10, Some(1))
            .unwrap();
        ledger.report(&reported_text, Some(1)).unwrap();
        ledger.claims[0].identity = QueueItemIdentity::FreeText(reported_text);

        let mut newer = ledger.claims[0].clone();
        newer.identity = QueueItemIdentity::FreeText(lost_text.clone());
        newer.item_text = lost_text;
        newer.owner = "subagent:new".into();
        newer.generation = 2;
        newer.state = QueueClaimState::Lost;
        newer.worker = None;
        newer.expires_at_secs = 20;
        ledger.claims.push(newer);

        assert!(ledger.rekey());
        assert_eq!(ledger.claims.len(), 1);
        assert_eq!(ledger.claims[0].generation, 2);
        assert_eq!(ledger.claims[0].state, QueueClaimState::Lost);
        assert_eq!(ledger.claims[0].owner, "subagent:new");
    }

    /// GH #124 ask 5: a head present in the editor authority (what dispatch
    /// saw) but not yet saved to disk is still claimable.
    #[test]
    fn claim_target_resolves_against_editor_authority_when_available() {
        let disk = vec!["do [#restartideload]".to_string()];
        let authority = vec![
            "do [#restartideload]".to_string(),
            "#bug: The tmux panes are swapped.".to_string(),
        ];
        assert_eq!(
            resolve_claim_target_in_views(
                "#bug: The tmux panes are swapped.",
                &disk,
                Some(&authority)
            )
            .unwrap(),
            (
                "#bug: The tmux panes are swapped.".to_string(),
                ClaimHeadSource::EditorAuthority
            )
        );
        assert_eq!(
            resolve_claim_target_in_views("#restartideload", &disk, Some(&authority))
                .unwrap()
                .1,
            ClaimHeadSource::EditorAuthority
        );
        assert!(
            resolve_claim_target_in_views("#bug: The tmux panes are swapped.", &disk, None)
                .is_err()
        );
        let miss = resolve_claim_target_in_views("#nosuch", &disk, Some(&authority)).unwrap_err();
        assert!(
            miss.live_heads
                .contains(&"#bug: The tmux panes are swapped.".to_string()),
            "{miss}"
        );
    }

    #[test]
    fn claim_target_rejects_a_stale_disk_head_deleted_from_editor_authority() {
        let disk = vec!["#gh-issue https://example.test/issues/296".to_string()];
        let authority = vec!["do [#still-live]".to_string()];

        let miss = resolve_claim_target_in_views(
            "#gh-issue https://example.test/issues/296",
            &disk,
            Some(&authority),
        )
        .unwrap_err();

        assert_eq!(miss.live_heads, authority);
        assert!(miss.ambiguous.is_empty());
    }

    #[test]
    fn expiry_and_closure_end_a_claim() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("do [#a]", "subagent:a", 100, 10);
        ledger.claim("free text item", "subagent:b", 100, 1000);
        assert!(ledger.claimed_items(105, None).claims("do [#a]"));
        assert!(
            !ledger.claimed_items(110, None).claims("do [#a]"),
            "an expired claim must restore drainability"
        );
        let live: HashSet<_> = [claim_identity("do [#a]")].into_iter().collect();
        assert!(
            !ledger
                .claimed_items(105, Some(&live))
                .claims("free text item"),
            "a claim on an item no longer in the queue is closed"
        );
        assert_eq!(ledger.prune(110, Some(&live)), 2);
        assert_eq!(ledger.claims.len(), 1);
        assert_eq!(ledger.claims[0].state, QueueClaimState::Lost);
        assert_eq!(ledger.claims[0].item_text, "do [#a]");
    }

    /// `#strikeisterminal`: no claim state reopens a struck row. A live
    /// duplicate remains live on its own occurrence while the struck
    /// occurrence remains terminal.
    #[test]
    fn struck_row_never_reopens_from_claim_state() {
        use crate::document_queue::{QueueEntry, parse};
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("do [#a]", "subagent:a", 100, 3600);
        let claim = ledger.claims[0].clone();
        let identity = claim_identity("do [#a]");

        let lone: Vec<QueueEntry> = parse("- ~~do [#a]~~\n- other\n").unwrap();
        let lone_live = live_row_identities(&lone);
        assert!(!lone_live.contains(&identity), "a struck row is not live");
        assert!(!struck_row_reopened_in_queue(
            Some(&claim),
            &identity,
            &lone_live
        ));

        // Order and the live row's lifecycle marker are irrelevant.
        for body in [
            "- ~~do [#a]~~\n- 📥 do [#a]\n",
            "- 🟡 [#subagent:a#1] do [#a]\n- ~~do [#a]~~\n",
            "- ~~🚧 do [#a]~~\n- do [#a]\n",
        ] {
            let live = live_row_identities(&parse(body).unwrap());
            assert!(live.contains(&identity), "{body:?}");
            assert!(
                !struck_row_reopened_in_queue(Some(&claim), &identity, &live),
                "{body:?}"
            );
        }
        // No live attempt never reopens, live row or not.
        assert!(!struck_row_reopened_in_queue(None, &identity, &lone_live));
    }

    /// `#strikeretires`: a strike ends the struck row's attempt in every state;
    /// only an identity that still has a live row keeps its attempt.
    #[test]
    fn retire_struck_ends_every_attempt_without_a_live_row() {
        let mut ledger = reported_release_ledger(100);
        ledger.claim("running item", "subagent:run", 100, 3600);
        let generation = ledger.claims[1].generation;
        ledger
            .start(
                "running item",
                "subagent:run",
                "worker:run",
                100,
                3600,
                Some(generation),
            )
            .unwrap();
        ledger.claim("dispatching item", "subagent:dispatch", 100, 3600);
        ledger.claim("expired item", "subagent:expired", 100, 10);
        ledger.claim("mirrored item", "subagent:mirror", 100, 3600);
        let generation = ledger.claims[4].generation;
        ledger
            .start(
                "mirrored item",
                "subagent:mirror",
                "worker:mirror",
                100,
                3600,
                Some(generation),
            )
            .unwrap();
        ledger.report("mirrored item", Some(generation)).unwrap();
        ledger.claim("unstruck item", "subagent:other", 100, 10);

        let struck: HashSet<_> = [
            "release + publish",
            "running item",
            "dispatching item",
            "expired item",
            "mirrored item",
        ]
        .into_iter()
        .map(claim_identity)
        .collect();
        let live: HashSet<_> = [claim_identity("mirrored item")].into_iter().collect();
        let retired = ledger.retire_struck(200, &struck, &live);

        let retired_states: Vec<_> = retired
            .iter()
            .map(|claim| (claim.item_text.as_str(), claim.state))
            .collect();
        assert_eq!(
            retired_states,
            vec![
                ("release + publish", QueueClaimState::Reported),
                ("running item", QueueClaimState::Running),
                ("dispatching item", QueueClaimState::Claimed),
                ("expired item", QueueClaimState::Lost),
            ]
        );
        let kept: Vec<_> = ledger
            .claims
            .iter()
            .map(|claim| claim.item_text.as_str())
            .collect();
        assert_eq!(
            kept,
            vec!["mirrored item", "unstruck item"],
            "a mirrored identity and an unstruck row keep their claims"
        );
    }

    /// `#subagentworkpool`: a long-running bound attempt accepts heartbeats
    /// only from its exact owner and generation. Elapsed time needs no revival.
    #[test]
    fn only_the_exact_heartbeat_refreshes_a_long_running_attempt() {
        let live = || {
            let mut ledger = QueueClaimLedger::default();
            ledger.claim("work", "subagent:a", 100, 10);
            ledger
                .start("work", "subagent:a", "worker:a", 100, 10, Some(1))
                .unwrap();
            ledger
        };
        let revive = |ledger: &mut QueueClaimLedger, owner: &str, generation: Option<u64>| {
            ledger.refresh_or_revive_attempt_in_session("work", owner, 200, 50, None, generation)
        };

        let mut expired = live();
        assert_eq!(
            revive(&mut expired, "subagent:b", Some(1))
                .unwrap_err()
                .reason
                .kind(),
            "other_owner"
        );
        assert_eq!(
            revive(&mut expired, "subagent:a", Some(2))
                .unwrap_err()
                .reason
                .kind(),
            "stale_attempt"
        );
        assert_eq!(
            revive(&mut expired, "subagent:a", None)
                .unwrap_err()
                .reason
                .kind(),
            "stale_attempt"
        );
        assert!(
            expired
                .refresh_attempt_in_session("work", "subagent:a", 200, 50, None, Some(1))
                .is_ok()
        );

        let revived = revive(&mut expired, "subagent:a", Some(1)).unwrap();
        assert_eq!(revived.state, QueueClaimState::Running);
        assert_eq!(revived.lost_from, None);
        assert_eq!(revived.generation, 1);
        assert_eq!(revived.expires_at_secs, 250);
        assert_eq!(revived.heartbeat_at_secs, Some(200));

        // A legacy projected loss is revived the same way.
        let mut lost = live();
        lost.claims[0].mark_lost();
        assert_eq!(lost.claims[0].state, QueueClaimState::Lost);
        assert_eq!(
            revive(&mut lost, "subagent:a", Some(1)).unwrap().state,
            QueueClaimState::Running
        );

        // At the low-level ledger seam, before the public command runs refill
        // recovery, an expired frozen entry can still receive exact proof of
        // life. This is not coordinator guidance after `queue freeze`.
        let mut frozen = live();
        frozen
            .freeze_attempt("work", Some(1), 105, "ended without a result")
            .unwrap();
        let live_heads = [claim_identity("work")].into_iter().collect();
        assert_eq!(frozen.prune(200, Some(&live_heads)), 0);
        assert_eq!(frozen.claims[0].state, QueueClaimState::Running);
        assert!(frozen.claims[0].blocks_dispatch(200));
        assert!(frozen.claimed_items(200, Some(&live_heads)).claims("work"));
        // `#reportowedmarker`: the invariant expects what the projector
        // paints. A stopped worker with no hand-back paints plain `⚠️` (the
        // ledger stays `Running`); TTL expiry never turns it into `⚠️🚧`.
        assert_eq!(
            frozen.claims[0].lifecycle_projection_marker(200, |_| ClaimOwnerLiveness::Live),
            agent_doc_document::queue_projection::QueueLifecycleMarker::Lost
        );
        assert!(
            diagnose_lifecycle(
                &frozen.claims[0],
                Some(agent_doc_document::queue_projection::QueueLifecycleMarker::Lost),
                200,
                DISPATCH_EVIDENCE_GRACE_SECS,
            )
            .is_none(),
            "transient pre-recovery evidence keeps the stopped-worker projection"
        );
        let wrong_generation = revive(&mut frozen, "subagent:a", Some(2)).unwrap_err();
        assert_eq!(wrong_generation.reason.kind(), "stale_attempt");
        let revived_frozen = revive(&mut frozen, "subagent:a", Some(1)).unwrap();
        assert_eq!(revived_frozen.state, QueueClaimState::Running);
        assert!(revived_frozen.frozen.is_none());
        assert_eq!(revived_frozen.generation, 1);
        assert_eq!(revived_frozen.heartbeat_at_secs, Some(200));
        assert_eq!(revived_frozen.expires_at_secs, 250);

        // An explicit abandon stays lost and is dispatchable.
        let mut abandoned = live();
        abandoned.claims[0].mark_lost();
        abandoned.claims[0].frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: 105,
            reason: ABANDONED_REQUEUE_REASON.to_string(),
            abandoned: true,
        });
        let refusal = revive(&mut abandoned, "subagent:a", Some(1)).unwrap_err();
        assert!(
            refusal
                .to_string()
                .contains("The head is eligible for dispatch again"),
            "{refusal}"
        );
        assert!(
            !refusal
                .to_string()
                .contains("NOT eligible for dispatch again"),
            "{refusal}"
        );

        // A bound refusal never claims the head is dispatchable.
        let mut foreign = live();
        let refusal = revive(&mut foreign, "subagent:b", Some(1)).unwrap_err();
        assert_eq!(refusal.reason.kind(), "other_owner");
        assert!(foreign.claims[0].blocks_dispatch(200));
    }

    #[test]
    fn generation_fences_late_heartbeat_report_and_release() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("work", "subagent:a", 100, 10);
        assert_eq!(ledger.claims[0].generation, 1);
        ledger
            .start("work", "subagent:a", "worker:a", 100, 10, Some(1))
            .unwrap();
        assert_eq!(
            ledger
                .refresh_attempt_in_session("work", "subagent:a", 101, 10, None, Some(1))
                .unwrap()
                .state,
            QueueClaimState::Running
        );
        ledger.prune(111, Some(&[claim_identity("work")].into_iter().collect()));
        assert_eq!(ledger.claims[0].state, QueueClaimState::Running);
        ledger.claims[0].frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: 111,
            reason: ABANDONED_REQUEUE_REASON.to_string(),
            abandoned: true,
        });
        assert_eq!(
            ledger.claim("work", "subagent:b", 112, 10),
            ClaimOutcome::Reassigned
        );
        assert_eq!(ledger.claims[0].generation, 2);
        ledger
            .start("work", "subagent:b", "worker:b", 112, 10, Some(2))
            .unwrap();
        assert!(matches!(
            ledger.report("work", Some(1)),
            Err(QueueClaimTransitionRefused::StaleGeneration { current: 2, .. })
        ));
        assert!(matches!(
            ledger.release_fenced("work", Some(1)),
            Err(QueueClaimTransitionRefused::StaleGeneration { current: 2, .. })
        ));
        assert_eq!(ledger.claims[0].owner, "subagent:b");
        assert_eq!(
            ledger.report("work", Some(2)).unwrap().state,
            QueueClaimState::Reported
        );
        assert!(ledger.claims[0].blocks_dispatch(10_000));
    }

    #[test]
    fn cancellation_tombstone_fences_stale_completion_and_advances_readd_generation() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("work", "subagent:a", 100, 100);
        ledger
            .start("work", "subagent:a", "worker:a", 100, 100, Some(1))
            .unwrap();
        ledger.report("work", Some(1)).unwrap();

        let receipt = ledger.cancel_attempt("work", Some(1), 105).unwrap();
        assert_eq!(receipt.claim.generation, 1);
        assert_eq!(receipt.claim.state, QueueClaimState::Reported);
        assert_eq!(receipt.cancelled_at_secs, 105);
        assert!(receipt.completion_key.is_some());
        assert_eq!(
            receipt.response_free_proof,
            Some(QueueResponseFreeTerminalProof::OperatorCancelled)
        );
        assert!(ledger.claims.is_empty());
        assert_eq!(ledger.cancellations, vec![receipt.clone()]);
        assert_eq!(
            ledger.cancel_attempt("work", Some(1), 106).unwrap(),
            receipt,
            "replayed removal is idempotent"
        );

        assert_eq!(
            ledger.claim("work", "subagent:b", 110, 100),
            ClaimOutcome::Created
        );
        assert_eq!(ledger.claims[0].generation, 2);
        assert!(matches!(
            ledger.cancel_attempt("work", Some(1), 111),
            Ok(old) if old.claim.generation == 1
        ));
        assert_eq!(ledger.claims[0].generation, 2);
        assert!(matches!(
            ledger.report("work", Some(1)),
            Err(QueueClaimTransitionRefused::StaleGeneration { current: 2, .. })
        ));
    }

    #[test]
    fn worker_acknowledgement_is_injective_generation_fenced_and_fail_closed() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("work a", "subagent:a", 100, 10);
        ledger.claim("work b", "subagent:b", 100, 10);

        assert_eq!(ledger.claims[0].state, QueueClaimState::Claimed);
        assert!(ledger.claims[0].worker.is_none());
        assert!(matches!(
            ledger.refresh_attempt_in_session("work a", "subagent:a", 101, 10, None, Some(1)),
            Err(QueueClaimRefreshRefused {
                reason: RefreshRefusal::NotRunning,
                ..
            })
        ));
        assert!(matches!(
            ledger.report("work a", Some(1)),
            Err(QueueClaimTransitionRefused::NotRunning { generation: 1 })
        ));

        let running = ledger
            .start("work a", "subagent:a", "worker:one", 101, 10, Some(1))
            .unwrap();
        assert_eq!(running.state, QueueClaimState::Running);
        assert_eq!(
            running
                .worker
                .as_ref()
                .map(|binding| binding.worker_id.as_str()),
            Some("worker:one")
        );
        assert_eq!(
            ledger
                .start("work a", "subagent:a", "worker:one", 102, 10, Some(1))
                .unwrap(),
            running,
            "the exact acknowledgement replay is idempotent"
        );
        assert!(matches!(
            ledger.start("work a", "subagent:a", "worker:two", 102, 10, Some(1)),
            Err(QueueClaimStartRefused::AttemptAlreadyBound { .. })
        ));
        assert!(matches!(
            ledger.start("work b", "subagent:b", "worker:one", 102, 10, Some(1)),
            Err(QueueClaimStartRefused::WorkerAlreadyBound { .. })
        ));

        ledger.prune(
            111,
            Some(
                &[claim_identity("work a"), claim_identity("work b")]
                    .into_iter()
                    .collect(),
            ),
        );
        ledger.claims[0].frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: 111,
            reason: ABANDONED_REQUEUE_REASON.to_string(),
            abandoned: true,
        });
        assert_eq!(
            ledger.claim("work a", "subagent:new", 112, 10),
            ClaimOutcome::Reassigned
        );
        assert!(matches!(
            ledger.start("work a", "subagent:a", "worker:late", 112, 10, Some(1)),
            Err(QueueClaimStartRefused::OtherOwner { .. })
                | Err(QueueClaimStartRefused::StaleAttempt { .. })
        ));
        let replacement = ledger
            .claims
            .iter()
            .find(|claim| claim.item_text == "work a")
            .unwrap();
        assert_eq!(replacement.generation, 2);
        assert_eq!(replacement.state, QueueClaimState::Claimed);
        assert!(replacement.worker.is_none());
    }

    #[test]
    fn a_pre_refill_frozen_ledger_entry_can_rebind_internally() {
        let mut ledger = QueueClaimLedger::default();
        assert_eq!(
            ledger.claim("work", "subagent:a", 100, 10),
            ClaimOutcome::Created
        );
        ledger
            .start("work", "subagent:a", "wrapper:one", 101, 10, Some(1))
            .unwrap();

        assert!(matches!(
            ledger.start("work", "subagent:a", "wrapper:two", 102, 10, Some(1)),
            Err(QueueClaimStartRefused::AttemptAlreadyBound { .. })
        ));
        ledger
            .freeze_attempt(
                "work",
                Some(1),
                103,
                "wrapper exited while its child task was still running",
            )
            .unwrap();

        let rebound = ledger
            .start("work", "subagent:a", "wrapper:two", 120, 10, Some(1))
            .unwrap();
        assert_eq!(rebound.generation, 1);
        assert_eq!(rebound.state, QueueClaimState::Running);
        assert_eq!(
            rebound
                .worker
                .as_ref()
                .map(|binding| binding.worker_id.as_str()),
            Some("wrapper:two")
        );
        assert!(rebound.frozen.is_none());
        assert_eq!(rebound.heartbeat_at_secs, Some(120));
        assert_eq!(rebound.expires_at_secs, 130);
    }

    #[test]
    fn elapsed_time_cannot_steal_a_running_workers_identity() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("parent work", "subagent:parent", 100, 10);
        ledger
            .start(
                "parent work",
                "subagent:parent",
                "worker:same",
                100,
                10,
                Some(1),
            )
            .unwrap();
        ledger.claim("nested answer", "subagent:child", 111, 10);

        let refusal = ledger
            .start(
                "nested answer",
                "subagent:child",
                "worker:same",
                111,
                10,
                Some(1),
            )
            .unwrap_err();

        assert!(matches!(
            refusal,
            QueueClaimStartRefused::WorkerAlreadyBound { .. }
        ));
        assert_eq!(ledger.claims[0].state, QueueClaimState::Running);
        assert_eq!(ledger.claims[1].state, QueueClaimState::Claimed);
        let stored = serde_json::to_string(&ledger).unwrap();
        QueueClaimLedger::from_state_payload(&stored).unwrap();
    }

    #[test]
    fn stored_running_without_worker_downgrades_and_duplicate_worker_fails_closed() {
        let legacy_running = r#"{"claims":[{"identity":{"kind":"free_text","key":"work"},"item_text":"work","owner":"subagent:a","generation":1,"state":"running","claimed_at_secs":1,"expires_at_secs":50}]}"#;
        let ledger = QueueClaimLedger::from_state_payload(legacy_running).unwrap();
        assert_eq!(ledger.claims[0].state, QueueClaimState::Claimed);

        let duplicate = r#"{"claims":[{"identity":{"kind":"free_text","key":"a"},"item_text":"a","owner":"subagent:a","generation":1,"state":"running","worker":{"worker_id":"worker:same","started_at_secs":2},"claimed_at_secs":1,"expires_at_secs":50},{"identity":{"kind":"free_text","key":"b"},"item_text":"b","owner":"subagent:b","generation":1,"state":"running","worker":{"worker_id":"worker:same","started_at_secs":2},"claimed_at_secs":1,"expires_at_secs":50}]}"#;
        assert!(QueueClaimLedger::from_state_payload(duplicate).is_err());

        let gh390 = r#"{"claims":[{"identity":{"kind":"free_text","key":"parent"},"item_text":"parent","owner":"subagent:parent","generation":1,"state":"running","worker":{"worker_id":"worker:same","started_at_secs":1},"claimed_at_secs":1,"expires_at_secs":10},{"identity":{"kind":"free_text","key":"child"},"item_text":"child","owner":"subagent:child","generation":1,"state":"running","worker":{"worker_id":"worker:same","started_at_secs":20},"claimed_at_secs":20,"expires_at_secs":30}]}"#;
        let repaired = QueueClaimLedger::from_state_payload(gh390).unwrap();
        assert_eq!(repaired.claims[0].state, QueueClaimState::Lost);
        assert_eq!(repaired.claims[1].state, QueueClaimState::Running);
        let stored = serde_json::to_string(&repaired).unwrap();
        QueueClaimLedger::from_state_payload(&stored).unwrap();
    }

    #[test]
    fn legacy_claim_json_defaults_to_generation_zero_claimed() {
        let payload = r#"{"claims":[{"identity":{"kind":"free_text","key":"work"},"item_text":"work","owner":"subagent:a","claimed_at_secs":1,"expires_at_secs":50}]}"#;
        let ledger = QueueClaimLedger::from_state_payload(payload).unwrap();
        assert_eq!(ledger.claims.len(), 1);
        assert_eq!(ledger.claims[0].generation, 0);
        assert_eq!(ledger.claims[0].state, QueueClaimState::Claimed);
        assert!(ledger.claims[0].blocks_dispatch(2));
    }

    /// `#claimfollowsedit` (#steerworks): the 2026-10-04 agent-doc-bugs.md
    /// shapes. A claimed `#gh-fix <url>` annotated with `: note …`, then given
    /// a trailing period, keeps ONE claim with its owner; the coordinator never
    /// re-claims by the new text.
    #[test]
    fn a_claim_follows_operator_annotations_of_its_head() {
        let url = "https://github.com/btakita/agent-doc/issues/126";
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(&format!("#gh-fix {url}"), "subagent:ghfix126", 100, 3600);

        let annotated = format!("#gh-fix {url}: note this is in a Coder environment");
        let followed = ledger.follow_edits(200, std::slice::from_ref(&annotated));
        assert_eq!(followed.len(), 1);
        assert_eq!(ledger.claims.len(), 1);
        assert_eq!(ledger.claims[0].identity, claim_identity(&annotated));
        assert_eq!(ledger.claims[0].owner, "subagent:ghfix126");
        // The on-load re-key keeps the followed identity.
        assert!(!ledger.rekey());

        let period = format!("{annotated}.");
        ledger.follow_edits(300, std::slice::from_ref(&period));
        assert_eq!(ledger.claims[0].identity, claim_identity(&period));
        let live: HashSet<_> = [claim_identity(&period)].into_iter().collect();
        assert!(ledger.claimed_items(300, Some(&live)).claims(&period));
        assert_eq!(
            ledger
                .owners(300, Some(&live))
                .get(&claim_identity(&period)),
            Some(&"subagent:ghfix126".to_string())
        );
        // Released by the text the worker was originally given.
        assert!(ledger.release(&format!("#gh-fix {url}")).is_some());
        assert!(ledger.claims.is_empty());
    }

    #[test]
    fn a_claim_does_not_follow_a_retarget_or_an_ambiguous_edit() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("#gh-fix https://x.test/issues/126", "subagent:a", 100, 3600);
        // A different issue number is a different task.
        assert!(
            ledger
                .follow_edits(200, &["#gh-fix https://x.test/issues/1260".to_string()])
                .is_empty()
        );
        // Two heads both continue the claim: never guess.
        assert!(
            ledger
                .follow_edits(
                    200,
                    &[
                        "#gh-fix https://x.test/issues/126: note a".to_string(),
                        "#gh-fix https://x.test/issues/126: note b".to_string(),
                    ],
                )
                .is_empty()
        );
        // The claimed head is still live: an extra annotated line is new work.
        assert!(
            ledger
                .follow_edits(
                    200,
                    &[
                        "#gh-fix https://x.test/issues/126".to_string(),
                        "#gh-fix https://x.test/issues/126: also".to_string(),
                    ],
                )
                .is_empty()
        );
        // An expired claim never follows.
        assert!(
            ledger
                .follow_edits(
                    10_000,
                    &["#gh-fix https://x.test/issues/126: note".to_string()]
                )
                .is_empty()
        );
    }

    #[test]
    fn a_claimed_leaf_that_acquires_children_becomes_context_not_the_first_child() {
        let now = 100;
        let parent = "Parent request";
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(parent, "subagent:parent", now, 3600);
        let initial = format!("<!-- agent:queue -->\n- {parent}\n<!-- /agent:queue -->\n");
        let initial_view = ClaimQueueView::from_content(&initial).unwrap();
        assert!(
            ledger
                .follow_edits_in_view(now, &initial_view)
                .followed
                .is_empty()
        );

        let nested = format!(
            "<!-- agent:queue -->\n- {parent}\n  - first leaf\n  - second leaf\n<!-- /agent:queue -->\n"
        );
        let nested_view = ClaimQueueView::from_content(&nested).unwrap();
        assert_eq!(
            nested_view.queues[0].context_claim_texts,
            vec![parent.to_string()]
        );
        assert!(
            ledger
                .follow_edits_in_view(now + 1, &nested_view)
                .followed
                .is_empty()
        );
        assert_eq!(ledger.claims[0].item_text, parent);
        assert_eq!(ledger.claims[0].identity, claim_identity(parent));
        assert!(ledger.claims[0].followed_from.is_empty());
    }

    fn strings(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|line| line.to_string()).collect()
    }

    /// `#claimfollowedit` (agent-doc-bugs.md, 2026-10-15): the queue held two
    /// copies of `#gh-fix …/agent-foc/issues/272` (a duplication bug) when the
    /// coordinator claimed it. The operator removed the duplicate block, then
    /// corrected the line to `…/agent-doc/issues/272`. Keyed by text, the claim
    /// matched no live head, steering offered the edited line as new subagent
    /// work, and closeout logged `queue_claim_prune pruned=1`. The `#270` line
    /// "kept" its claim only because that claim had been made on the other
    /// copy, whose text already read `agent-doc`. A claim binds to its line:
    /// the in-place edit carries it.
    #[test]
    fn a_claim_follows_an_in_place_edit_of_its_line_through_a_duplicate_cleanup() {
        let foc = "#gh-fix https://github.com/btakita/agent-foc/issues/272";
        let fixed = "#gh-fix https://github.com/btakita/agent-doc/issues/272";
        let doubled = strings(&[
            "#gh-fix https://github.com/btakita/agent-doc/issues/271",
            foc,
            "release + publish",
            "#gh-fix https://github.com/btakita/agent-doc/issues/271",
            foc,
            "release + publish",
        ]);
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(foc, "subagent:gh272", 100, 3600);
        assert!(ledger.follow_edits(100, &doubled).is_empty());
        let anchor = ledger.claims[0]
            .anchor
            .clone()
            .expect("anchored on its lines");
        assert_eq!(anchor.slots, vec![1, 4], "both identical lines are held");

        // The operator deletes the duplicate block: the claim still holds.
        let single = strings(&[
            "#gh-fix https://github.com/btakita/agent-doc/issues/271",
            foc,
            "release + publish",
        ]);
        assert!(ledger.follow_edits(110, &single).is_empty());
        assert_eq!(ledger.claims[0].anchor.as_ref().unwrap().slots, vec![1]);

        // ...then corrects the URL in place.
        let corrected = strings(&[
            "#gh-fix https://github.com/btakita/agent-doc/issues/271",
            fixed,
            "release + publish",
        ]);
        let followed = ledger.follow_edits(120, &corrected);
        assert_eq!(followed, vec![(foc.to_string(), fixed.to_string())]);
        assert_eq!(ledger.claims[0].identity, claim_identity(fixed));
        assert_eq!(ledger.claims[0].owner, "subagent:gh272");
        assert_eq!(ledger.claims[0].followed_from, vec![foc.to_string()]);
        let live: HashSet<_> = corrected.iter().map(|head| claim_identity(head)).collect();
        assert!(ledger.claimed_items(120, Some(&live)).claims(fixed));
        assert_eq!(ledger.prune(120, Some(&live)), 0, "never pruned as closed");

        // The worker still names it by the text it was handed.
        assert_eq!(ledger.followed_item_text(foc), Some(fixed));
        assert!(
            ledger.release(foc).is_some(),
            "released by the original text"
        );
        assert!(ledger.claims.is_empty());
    }

    /// Two identical claimed lines are one claim. Editing one copy leaves the
    /// claim on the other; once that copy goes too, the claim follows the
    /// edited copy instead of closing.
    #[test]
    fn a_duplicate_claimed_line_keeps_the_claim_until_every_copy_is_gone() {
        let foc = "#gh-fix https://x.test/agent-foc/issues/272";
        let fixed = "#gh-fix https://x.test/agent-doc/issues/272";
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(foc, "subagent:gh272", 100, 3600);
        ledger.follow_edits(100, &strings(&[foc, "inline", foc]));

        let one_edited = strings(&[fixed, "inline", foc]);
        assert!(ledger.follow_edits(110, &one_edited).is_empty());
        assert_eq!(ledger.claims[0].identity, claim_identity(foc));
        assert_eq!(
            ledger.claims[0].anchor.as_ref().unwrap().slots,
            vec![0, 2],
            "the edited copy stays one of the claim's lines"
        );

        let other_deleted = strings(&[fixed, "inline"]);
        assert_eq!(
            ledger.follow_edits(120, &other_deleted),
            vec![(foc.to_string(), fixed.to_string())]
        );
        assert_eq!(ledger.claims[0].identity, claim_identity(fixed));
    }

    /// A reported claim on `release + publish`, rendered as the binary
    /// projects it: `☑️ [#<owner>#<generation>] <text>`.
    fn reported_release_row(ledger: &QueueClaimLedger, text: &str) -> String {
        use agent_doc_document::queue_projection::{
            QueueLifecycleMarker, QueueOwnerProjection, apply_lifecycle_marker,
            apply_owner_projection,
        };
        let claim = &ledger.claims[0];
        apply_owner_projection(
            &apply_lifecycle_marker(text, QueueLifecycleMarker::Reported),
            Some(&QueueOwnerProjection {
                owner: claim.owner.clone(),
                generation: claim.generation,
            }),
        )
    }

    fn reported_release_ledger(now: u64) -> QueueClaimLedger {
        let mut ledger = QueueClaimLedger::default();
        let owner = "subagent:release_publish_patch";
        ledger.claim("release + publish", owner, now, 3600);
        let generation = ledger.claims[0].generation;
        ledger
            .start(
                "release + publish",
                owner,
                "worker:release",
                now,
                3600,
                Some(generation),
            )
            .unwrap();
        ledger
            .report("release + publish", Some(generation))
            .unwrap();
        assert_eq!(ledger.claims[0].state, QueueClaimState::Reported);
        ledger
    }

    /// `#claimrowmigrate` (agent-doc-bugs.md, 2026-10-26): a 52h-old reported
    /// `release + publish` claim sat on its row when the operator restored a
    /// text-identical `release + publish` row ABOVE it. Every ledger read then
    /// widened the claim's anchor onto the restored copy (one identity, two
    /// slots), and when preflight annotated the pair `⟦effect:1⟧`/`⟦effect:2⟧`
    /// the legacy migration followed "the first descendant": the claim jumped
    /// onto the restored row and its own row became `📥`. A located claim is
    /// bound to its row; a text-identical sibling never joins its slots.
    #[test]
    fn a_located_claim_never_widens_onto_a_restored_identical_sibling() {
        let now = 100;
        let mut ledger = reported_release_ledger(now);
        let claimed = reported_release_row(&ledger, "release + publish");
        ledger.follow_edits(
            now,
            &strings(&["#gh-fix https://x.test/issues/1", &claimed]),
        );
        assert_eq!(ledger.claims[0].anchor.as_ref().unwrap().slots, vec![1]);

        // 52 hours later the operator restores an identical, unclaimed row above.
        let later = now + 52 * 3600;
        let restored = strings(&[
            "release + publish",
            "#gh-fix https://x.test/issues/1",
            &claimed,
        ]);
        assert!(ledger.follow_edits(later, &restored).is_empty());
        assert_eq!(
            ledger.claims[0].anchor.as_ref().unwrap().slots,
            vec![2],
            "the restored copy is not this claim's row"
        );

        // Preflight annotates the duplicate pair in queue order.
        let annotated = strings(&[
            "release + publish ⟦effect:1⟧",
            "#gh-fix https://x.test/issues/1",
            &reported_release_row(&ledger, "release + publish ⟦effect:2⟧"),
        ]);
        let followed = ledger.follow_edits(later + 1, &annotated);
        assert_eq!(
            followed,
            vec![(
                "release + publish".to_string(),
                "release + publish ⟦effect:2⟧".to_string()
            )]
        );
        let claim = &ledger.claims[0];
        assert_eq!(
            claim.identity,
            claim_identity("release + publish ⟦effect:2⟧")
        );
        assert_eq!(claim.owner, "subagent:release_publish_patch");
        assert_eq!(claim.state, QueueClaimState::Reported);
        assert_eq!(claim.anchor.as_ref().unwrap().slots, vec![2]);
        let live: HashSet<_> = annotated
            .iter()
            .map(|head| {
                claim_identity(
                    &agent_doc_document::queue_projection::strip_in_progress_marker(head),
                )
            })
            .collect();
        let claimed_items = ledger.claimed_items(later + 1, Some(&live));
        assert!(claimed_items.claims("release + publish ⟦effect:2⟧"));
        assert!(
            !claimed_items.claims("release + publish ⟦effect:1⟧"),
            "the restored sibling never inherits the reported claim"
        );
    }

    /// `#claimrowmigrate`: the same incident when the restore and the effect
    /// annotation land in ONE queue cut, with the restored row directly above
    /// the claimed one. Text alignment alone cannot tell the two copies apart
    /// (both annotated rows contain the claimed text), so the claim follows the
    /// row carrying its own `[#owner#generation]` projection.
    #[test]
    fn an_effect_annotation_follows_the_row_carrying_the_claims_own_projection() {
        let now = 100;
        let mut ledger = reported_release_ledger(now);
        let claimed = reported_release_row(&ledger, "release + publish");
        ledger.follow_edits(now, &strings(&["inline", &claimed]));
        assert_eq!(ledger.claims[0].anchor.as_ref().unwrap().slots, vec![1]);

        let annotated = strings(&[
            "inline",
            "release + publish ⟦effect:1⟧",
            &reported_release_row(&ledger, "release + publish ⟦effect:2⟧"),
        ]);
        let followed = ledger.follow_edits(now + 1, &annotated);
        assert_eq!(
            followed,
            vec![(
                "release + publish".to_string(),
                "release + publish ⟦effect:2⟧".to_string()
            )]
        );
        assert_eq!(
            ledger.claims[0].identity,
            claim_identity("release + publish ⟦effect:2⟧")
        );
        assert_eq!(ledger.claims[0].anchor.as_ref().unwrap().slots, vec![2]);

        // A further read of the same cut is stable.
        assert!(ledger.follow_edits(now + 2, &annotated).is_empty());
        assert_eq!(
            ledger.claims[0].identity,
            claim_identity("release + publish ⟦effect:2⟧")
        );
    }

    /// `#claimrowmigrate`: a legacy claim that legitimately anchored every
    /// identical copy migrates onto the copy carrying its projection, and an
    /// owner annotation for a DIFFERENT generation is not evidence.
    #[test]
    fn a_legacy_multi_slot_claim_migrates_onto_its_projected_row_only() {
        let now = 100;
        let mut ledger = reported_release_ledger(now);
        ledger.follow_edits(now, &strings(&["release + publish", "release + publish"]));
        assert_eq!(ledger.claims[0].anchor.as_ref().unwrap().slots, vec![0, 1]);

        let generation = ledger.claims[0].generation;
        let stale = agent_doc_document::queue_projection::apply_owner_projection(
            "release + publish ⟦effect:1⟧",
            Some(
                &agent_doc_document::queue_projection::QueueOwnerProjection {
                    owner: ledger.claims[0].owner.clone(),
                    generation: generation + 7,
                },
            ),
        );
        let annotated = vec![
            stale,
            reported_release_row(&ledger, "release + publish ⟦effect:2⟧"),
        ];
        ledger.follow_edits(now + 1, &annotated);
        assert_eq!(
            ledger.claims[0].identity,
            claim_identity("release + publish ⟦effect:2⟧")
        );
        assert_eq!(ledger.claims[0].anchor.as_ref().unwrap().slots, vec![1]);
    }

    /// A deleted claimed line closes its claim, while an in-place edit of the
    /// same row keeps the attempt. A similar line added in another place never
    /// inherits it, and neither does a different row added in the deleted
    /// row's slot (`#krwr`).
    #[test]
    fn a_claim_follows_its_row_edit_but_not_a_replacement_or_distant_add() {
        let line = "#gh-fix https://x.test/issues/7";
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(line, "subagent:gh7", 100, 3600);
        ledger.follow_edits(100, &strings(&["inline", line, "release"]));

        let deleted = strings(&["inline", "release"]);
        assert!(ledger.follow_edits(110, &deleted).is_empty());
        let live: HashSet<_> = deleted.iter().map(|head| claim_identity(head)).collect();
        let pruned = ledger.clone().prune_detailed(110, Some(&live));
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].1, ClaimPruneCause::Closed);

        let elsewhere = strings(&["#gh-fix https://x.test/issues/8", "inline", "release"]);
        assert!(ledger.follow_edits(110, &elsewhere).is_empty());

        // `#krwr`: the same slot does not make a different row an edit.
        for replacement in ["do [#b]", "replace this with a wholly different request"] {
            let mut ids = QueueClaimLedger::default();
            ids.claim("do [#a]", "subagent:a", 100, 3600);
            ids.follow_edits(100, &strings(&["inline", "do [#a]"]));
            let live = strings(&["inline", replacement]);
            assert!(
                ids.follow_edits(110, &live).is_empty(),
                "{replacement} is new work, not an edit of do [#a]"
            );
            assert_eq!(ids.claims[0].item_text, "do [#a]");
            assert_eq!(ids.claims[0].identity, claim_identity("do [#a]"));
            let live: HashSet<_> = live.iter().map(|head| claim_identity(head)).collect();
            let pruned = ids.clone().prune_detailed(110, Some(&live));
            assert_eq!(pruned.len(), 1, "{replacement}");
            assert_eq!(pruned[0].1, ClaimPruneCause::Closed);
            assert!(
                !ids.claimed_items(110, Some(&live)).claims(replacement),
                "{replacement} stays unclaimed and dispatchable"
            );
        }

        // The same tracked id with rewritten prose is the same row.
        let mut ids = QueueClaimLedger::default();
        ids.claim("do [#a]", "subagent:a", 100, 3600);
        ids.follow_edits(100, &strings(&["inline", "do [#a]"]));
        let rewritten = "do [#a]: actually ship it as a migration instead";
        let live = strings(&["inline", rewritten]);
        // One identity: nothing to re-key, and the claim still holds the row.
        assert!(ids.follow_edits(110, &live).is_empty());
        assert_eq!(ids.claims[0].owner, "subagent:a");
        assert_eq!(ids.claims[0].identity, claim_identity(rewritten));
        let live: HashSet<_> = live.iter().map(|head| claim_identity(head)).collect();
        assert!(ids.claimed_items(110, Some(&live)).claims(rewritten));
        assert_eq!(ids.clone().prune(110, Some(&live)), 0);

        // A text edit of an id-less row is the same row.
        let mut text = QueueClaimLedger::default();
        text.claim("fix the login redirect bug", "subagent:login", 100, 3600);
        text.follow_edits(100, &strings(&["inline", "fix the login redirect bug"]));
        let edited = "fix the login redirect loop bug on Safari";
        assert_eq!(
            text.follow_edits(110, &strings(&["inline", edited])),
            vec![("fix the login redirect bug".to_string(), edited.to_string())]
        );
        assert_eq!(text.claims[0].owner, "subagent:login");
        assert_eq!(text.claims[0].item_text, edited);
    }

    /// `#claimtrackedalias` (sdk-demo.md, 2026-10-21): a running worker held
    /// `do [#rebaseexistingproject]`, then backlog reconciliation retired the
    /// id-backed mirror while leaving the tracked item's exact question as a
    /// free-text queue head. The claim-time tracked-item receipt supplies the
    /// explicit identity bridge without weakening generic id/free-text edits.
    #[test]
    fn an_id_claim_follows_its_unique_exact_tracked_item_alias() {
        let id_head = "do [#rebaseexistingproject]";
        let question = "Why can't we just rebase the existing Project source code into the aggregate PR branch with the fixes?";
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(id_head, "subagent:project_rebase_review", 100, 3600);
        ledger.claims[0].tracked_item_aliases = vec![question.to_string()];
        ledger.follow_edits(100, &strings(&["before", id_head, "after"]));

        let live = strings(&["before", question, "after"]);
        assert_eq!(
            ledger.follow_edits(110, &live),
            vec![(id_head.to_string(), question.to_string())]
        );
        assert_eq!(ledger.claims[0].identity, claim_identity(question));
        assert_eq!(ledger.claims[0].item_text, question);
        assert_eq!(ledger.claims[0].followed_from, vec![id_head.to_string()]);

        let live_identities: HashSet<_> = live.iter().map(|head| claim_identity(head)).collect();
        assert_eq!(ledger.prune(110, Some(&live_identities)), 0);
        assert!(
            ledger
                .claimed_items(110, Some(&live_identities))
                .claims(question)
        );
    }

    #[test]
    fn an_id_claim_does_not_guess_between_duplicate_tracked_item_aliases() {
        let question = "Why can't we rebase the project?";
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("do [#rebase]", "subagent:rebase", 100, 3600);
        ledger.claims[0].tracked_item_aliases = vec![question.to_string()];
        ledger.follow_edits(100, &strings(&["do [#rebase]"]));

        assert!(
            ledger
                .follow_edits(110, &strings(&[question, question]))
                .is_empty(),
            "duplicate exact aliases are ambiguous and must not inherit ownership"
        );
        assert_eq!(ledger.claims[0].identity, claim_identity("do [#rebase]"));
    }

    /// An edited line another live claim already holds is never taken over,
    /// and an expired claim never follows.
    #[test]
    fn a_claim_never_follows_onto_another_claims_line_or_after_expiry() {
        let a = "#gh-fix https://x.test/issues/10";
        let b = "#gh-fix https://x.test/issues/11";
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(a, "subagent:a", 100, 3600);
        ledger.claim(b, "subagent:b", 100, 3600);
        ledger.follow_edits(100, &strings(&[a, b]));
        // `a` edited into `b`'s text: that line is `b`'s claim, not `a`'s.
        assert!(
            ledger
                .clone()
                .follow_edits(110, &strings(&[b, b]))
                .is_empty()
        );
        // The operator deletes `a` and the similar `b` stays: `a` closes.
        assert!(ledger.follow_edits(110, &strings(&[b])).is_empty());
        assert_eq!(ledger.claims[0].identity, claim_identity(a));

        let mut expired = QueueClaimLedger::default();
        expired.claim(a, "subagent:a", 100, 10);
        expired.follow_edits(100, &strings(&[a]));
        assert!(
            expired
                .follow_edits(500, &strings(&["#gh-fix https://x.test/issues/12"]))
                .is_empty()
        );
    }

    #[test]
    fn edit_continuation_needs_a_word_boundary_and_substance() {
        let id = |text: &str| claim_identity(text);
        assert!(is_edit_continuation(
            &id("Ensure the real-time reactive steering works."),
            &id("Ensure the real-time reactive steering works. When do you get the signal?")
        ));
        assert!(is_edit_continuation(
            &id("note this is in a Coder environment"),
            &id("note this is in a Coder environment.")
        ));
        assert!(!is_edit_continuation(&id("fix it"), &id("fix it now")));
        assert!(!is_edit_continuation(&id("do [#a]"), &id("do [#a] now")));
        assert!(!is_edit_continuation(
            &id("https://x.test/issues/12"),
            &id("https://x.test/issues/126")
        ));
    }

    #[test]
    fn claim_target_resolves_the_annotated_head_from_the_original_text() {
        let heads = vec!["#gh-fix https://x.test/issues/126: note coder".to_string()];
        assert_eq!(
            resolve_claim_target("#gh-fix https://x.test/issues/126", &heads).unwrap(),
            heads[0]
        );
    }

    #[test]
    fn claim_target_resolves_legacy_text_after_stable_id_admission() {
        let top = "ship the release [#q-release]".to_string();
        assert_eq!(
            resolve_claim_target("ship the release", std::slice::from_ref(&top)).unwrap(),
            top
        );

        let nested = "release group: verify the changelog [#q-changelog]".to_string();
        assert_eq!(
            resolve_claim_target("verify the changelog", std::slice::from_ref(&nested)).unwrap(),
            nested
        );

        let twins = vec![
            "ship the release [#q-release-a]".to_string(),
            "ship the release [#q-release-b]".to_string(),
        ];
        assert_eq!(
            resolve_claim_target("ship the release", &twins)
                .unwrap_err()
                .ambiguous,
            twins
        );
        assert!(resolve_claim_target("ship the release [#q-stale]", &twins).is_err());
    }

    /// `#queueeffectidentity`: a bare family name cannot silently select the
    /// first of several effects, while either exact annotation is claimable.
    #[test]
    fn duplicate_effect_annotations_are_exact_claim_targets() {
        let heads = vec![
            "release + publish ⟦effect:1⟧".to_string(),
            "release + publish ⟦effect:2⟧".to_string(),
        ];
        let miss = resolve_claim_target("release + publish", &heads).unwrap_err();
        assert_eq!(miss.ambiguous, heads);
        assert_eq!(
            resolve_claim_target("release + publish ⟦effect:2⟧", &heads).unwrap(),
            heads[1]
        );
        assert_ne!(claim_identity(&heads[0]), claim_identity(&heads[1]));
    }

    /// `#multilinequeuehead`: `queue claim` / `queue brief --item` name a
    /// multi-line head by its title line, unambiguously.
    #[test]
    fn multilinequeuehead_title_line_resolves_the_multiline_head() {
        use crate::document_queue::multiline_pasted_fixture::{BETA_HEAD, QUEUE_BODY};
        let doc = format!("<!-- agent:queue -->\n{QUEUE_BODY}<!-- /agent:queue -->\n");
        let heads = crate::queue_heads::active_queue_heads(&doc);
        assert_eq!(
            resolve_claim_target("beta.md issue", &heads).unwrap(),
            BETA_HEAD
        );
        assert!(
            resolve_claim_target("alpha.md issue", &heads)
                .unwrap()
                .contains("alpha.md issue\n```")
        );
        // The full head text still resolves to itself.
        assert_eq!(resolve_claim_target(BETA_HEAD, &heads).unwrap(), BETA_HEAD);

        let twin = vec![
            "bug\n```\nlog a\n```".to_string(),
            "bug\n```\nlog b\n```".to_string(),
        ];
        let miss = resolve_claim_target("bug", &twin).unwrap_err();
        assert_eq!(miss.ambiguous, twin);
    }

    #[test]
    fn bare_paragraph_after_list_item_resolves_as_its_own_claim_target() {
        let doc = concat!(
            "<!-- agent:queue -->\n",
            "- Does the queue split free text after a list item?\n",
            "The terminal windows closed because a scope was left behind.\n",
            "> diagnostic detail\n",
            "<!-- /agent:queue -->\n",
        );
        let heads = crate::queue_heads::active_queue_heads(doc);
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert_eq!(
            resolve_claim_target(
                "The terminal windows closed because a scope was left behind.",
                &heads,
            )
            .unwrap(),
            "The terminal windows closed because a scope was left behind.\n> diagnostic detail"
        );
    }

    #[test]
    fn lifecycle_detector_self_heals_only_projection_drift() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;
        let mut ledger = QueueClaimLedger::default();
        assert_eq!(
            ledger.claim("fix queue", "subagent:q", 100, 600),
            ClaimOutcome::Created
        );
        let claim = &ledger.claims[0];

        let drift = diagnose_lifecycle(claim, None, 101, 5).unwrap();
        assert_eq!(drift.invariant, QueueLifecycleInvariant::ProjectionDrift);
        assert_eq!(drift.expected, QueueLifecycleMarker::Claimed);
        assert_eq!(drift.worker_liveness, WorkerLivenessEvidence::Unknown);
        assert_eq!(
            drift.correction,
            QueueInvariantCorrection::ProjectExpectedMarker
        );

        let missing =
            diagnose_lifecycle(claim, Some(QueueLifecycleMarker::Claimed), 106, 5).unwrap();
        assert_eq!(
            missing.invariant,
            QueueLifecycleInvariant::DispatchEvidenceMissing
        );
        assert_eq!(missing.worker_liveness, WorkerLivenessEvidence::Unknown);
        assert_eq!(missing.correction, QueueInvariantCorrection::None);
        assert!(!dispatch_evidence_missing(claim, 104, 5));
        assert!(dispatch_evidence_missing(claim, 105, 5));
        assert!(
            dispatch_evidence_missing(claim, 106, 5),
            "projection drift must not hide the independent coordinator obligation"
        );
    }

    #[test]
    fn generation_fenced_heartbeat_is_positive_worker_evidence() {
        use agent_doc_document::queue_projection::QueueLifecycleMarker;
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("fix queue", "subagent:q", 100, 600);
        ledger
            .start("fix queue", "subagent:q", "worker:q", 101, 600, Some(1))
            .unwrap();
        ledger.refresh("fix queue", "subagent:q", 102, 600).unwrap();
        let claim = &ledger.claims[0];
        assert_eq!(claim.state, QueueClaimState::Running);
        assert!(diagnose_lifecycle(claim, Some(QueueLifecycleMarker::Running), 500, 5).is_none());
    }

    /// GH #319 claim visibility: a later ledger read gained a claim only when it
    /// holds an identity the earlier read did not. A claim released or expired
    /// between the reads is not a gain, so it never blocks a dispatch.
    #[test]
    fn claimed_items_gained_since_reports_only_new_identities() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("#upgrade", "coordinator:x", 100, 600);
        let earlier = ledger.claimed_items(100, None);
        assert!(!ledger.claimed_items(100, None).gained_since(&earlier));

        ledger.claim("fix queue", "subagent:q", 101, 600);
        let later = ledger.claimed_items(101, None);
        assert!(later.gained_since(&earlier), "a new claim is a gain");
        assert!(
            !earlier.gained_since(&later),
            "a missing claim is not a gain"
        );

        ledger.release("#upgrade");
        assert!(
            !ledger.claimed_items(102, None).gained_since(&later),
            "a released claim is not a gain"
        );
        assert!(
            !ClaimedQueueItems::none().gained_since(&ClaimedQueueItems::none()),
            "two empty reads gained nothing"
        );
    }

    /// A session document with an `agent:run` queue and an `agent:loop`
    /// queue, the shape of agent-doc-bugs.md on 2026-10-27.
    fn run_loop_doc(run: &[&str], loop_rows: &[&str]) -> String {
        let rows =
            |items: &[&str]| -> String { items.iter().map(|item| format!("- {item}\n")).collect() };
        format!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n\
## Run <!-- agent:run subagents go -->\n{}<!-- /agent:run -->\n\n\
## Loop <!-- agent:loop interval=\"1h\" -->\n{}<!-- /agent:loop -->\n",
            rows(run),
            rows(loop_rows),
        )
    }

    fn view_of(content: &str) -> ClaimQueueView {
        let view = ClaimQueueView::from_content(content).expect("queue graph parses");
        assert_eq!(view.queues.len(), 2, "{view:?}");
        view
    }

    const KOTLINFLUSH: &str = "do [#kotlinflushprep]";
    const LOOP_WATCH: &str = "Watch https://github.com/btakita/agent-doc/issues for new issues. \
Add new issues into the backlog + queue except issue #40 + #45.";
    const GH380: &str = "#gh-fix https://github.com/btakita/agent-doc/issues/380";
    const GH381: &str = "#gh-fix https://github.com/btakita/agent-doc/issues/381";

    fn running_kotlinflush(now: u64) -> QueueClaimLedger {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(KOTLINFLUSH, "subagent:kotlinflush", now, 3600);
        let generation = ledger.claims[0].generation;
        ledger
            .start(
                KOTLINFLUSH,
                "subagent:kotlinflush",
                "a200708c59007b127",
                now,
                3600,
                Some(generation),
            )
            .unwrap();
        ledger
    }

    /// `#claimfollowstruck` (agent-doc-bugs.md, 2026-10-27): the claim for
    /// `subagent:kotlinflush` gen 1, dispatched for `do [#kotlinflushprep]`,
    /// moved onto the `agent:loop` watch row once `#kotlinflushprep` was
    /// struck (the strike drained `agent:run`, so the document's selected
    /// queue became `agent:loop`, and a one-row anchor paired structurally
    /// with its one row), then onto the `#gh-fix …/issues/380` row when new
    /// `agent:run` heads arrived. #380 showed `🚧` with no worker and was never
    /// dispatched. A strike ends the row's claim; no successor head, in the
    /// same queue or a sibling queue, inherits it.
    #[test]
    fn a_struck_row_claim_never_follows_onto_the_next_head_in_any_queue() {
        let now = 1_000;
        let mut ledger = running_kotlinflush(now);
        let claimed = run_loop_doc(&[KOTLINFLUSH], &[LOOP_WATCH]);
        let outcome = ledger.follow_edits_in_view(now, &view_of(&claimed));
        assert_eq!(outcome, ClaimFollowOutcome::default());
        let run_id = view_of(&claimed).queues[0].queue_id.clone();
        assert!(run_id.is_some());
        assert_eq!(
            ledger.claims[0].anchor.as_ref().unwrap().queue_id,
            run_id,
            "the anchor names the queue that holds the claimed row"
        );

        // The coordinator strikes the finished row: `agent:run` is drained.
        let struck_text = format!("~~{KOTLINFLUSH}~~");
        let struck = run_loop_doc(&[&struck_text], &[LOOP_WATCH]);
        let outcome = ledger.follow_edits_in_view(now + 1, &view_of(&struck));
        assert_eq!(outcome, ClaimFollowOutcome::default());
        assert_eq!(ledger.claims[0].identity, claim_identity(KOTLINFLUSH));

        // The loop pass adds new issues to `agent:run`.
        let next = run_loop_doc(&[&struck_text, GH380, GH381], &[LOOP_WATCH]);
        let outcome = ledger.follow_edits_in_view(now + 2, &view_of(&next));
        assert_eq!(outcome, ClaimFollowOutcome::default());
        let claim = &ledger.claims[0];
        assert_eq!(claim.identity, claim_identity(KOTLINFLUSH));
        assert_eq!(claim.item_text, KOTLINFLUSH);
        assert!(claim.followed_from.is_empty(), "{:?}", claim.followed_from);
        let live: HashSet<_> = view_of(&next)
            .rows()
            .iter()
            .map(|row| claim_identity(row))
            .collect();
        let claimed_items = ledger.claimed_items(now + 2, Some(&live));
        for head in [GH380, GH381, LOOP_WATCH] {
            assert!(!claimed_items.claims(head), "{head} must stay dispatchable");
        }
        assert!(!struck_row_reopened_by_claim(Some(claim)));
    }

    fn address_queue(parent: &str, leaf: &str) -> String {
        format!("<!-- agent:queue -->\n- {parent}\n  - {leaf}\n<!-- /agent:queue -->\n")
    }

    /// Issue 394: a running `#address` claim stays on the row when the
    /// projection admits `⟦effect:N⟧` and `[#q-…]` and drops `[#owner#gen]`.
    /// Report by the pre-projection nest and by the bare q-id both find it.
    /// A second sibling q-id does not inherit the claim when its row is deleted.
    #[test]
    fn running_address_claim_follows_projection_decoration() {
        let now = 2_000;
        let parent = "https://example.test/merge/1";
        let nest = format!("{parent}: #address");
        let qid = "q-3e3d37140e5a";
        let decorated_leaf = format!("📥 #address ⟦effect:2⟧ [#{qid}]");
        let decorated = format!("{parent}: #address ⟦effect:2⟧ [#{qid}]");

        let mut ledger = QueueClaimLedger::default();
        ledger.claim(&nest, "subagent:w5", now, 3600);
        let generation = ledger.claims[0].generation;
        ledger
            .start(
                &nest,
                "subagent:w5",
                "worker:w5",
                now,
                3600,
                Some(generation),
            )
            .unwrap();
        let before = address_queue(parent, "🚧 [#subagent:w5#2] #address");
        let before_view = ClaimQueueView::from_content(&before).unwrap();
        assert!(
            before_view.claim_keys().iter().any(|key| key == &nest),
            "claim keys: {:?}",
            before_view.claim_keys()
        );
        assert!(
            ledger
                .follow_edits_in_view(now, &before_view)
                .followed
                .is_empty()
        );
        assert!(ledger.claims[0].anchor.is_some());

        let after = address_queue(parent, &decorated_leaf);
        let after_view = ClaimQueueView::from_content(&after).unwrap();
        ledger.follow_edits_in_view(now + 1, &after_view);
        assert_eq!(
            ledger.claims[0].item_text,
            decorated,
            "keys: {:?}",
            after_view.claim_keys()
        );
        assert_eq!(ledger.claims[0].identity, claim_identity(&decorated));
        ledger.report(&nest, Some(generation)).unwrap();
        assert_eq!(ledger.claims[0].state, QueueClaimState::Reported);

        let mut by_id = QueueClaimLedger::default();
        by_id.claim(&nest, "subagent:w5", now, 3600);
        let generation = by_id.claims[0].generation;
        by_id
            .start(
                &nest,
                "subagent:w5",
                "worker:w5",
                now,
                3600,
                Some(generation),
            )
            .unwrap();
        by_id.follow_edits_in_view(now, &before_view);
        by_id.follow_edits_in_view(now + 1, &after_view);
        by_id.report(qid, Some(generation)).unwrap();
        assert_eq!(by_id.claims[0].item_text, decorated);

        let heads = after_view.claim_keys();
        assert_eq!(resolve_claim_target(qid, &heads).unwrap(), decorated);
        assert_eq!(
            resolve_claim_target(&format!("[#{qid}]"), &heads).unwrap(),
            decorated
        );

        let q_a = "q-3f7fdc3da31f";
        let q_b = "q-096acdc5caca";
        let first = format!("{parent}: #address [#{q_a}]");
        let siblings = format!(
            "<!-- agent:queue -->\n- {parent}\n  - #address [#{q_a}]\n  - #address [#{q_b}]\n<!-- /agent:queue -->\n"
        );
        let mut distinct = QueueClaimLedger::default();
        distinct.claim(&first, "subagent:w5", now, 3600);
        distinct
            .start(
                &first,
                "subagent:w5",
                "worker:w5",
                now,
                3600,
                Some(distinct.claims[0].generation),
            )
            .unwrap();
        let sibling_view = ClaimQueueView::from_content(&siblings).unwrap();
        distinct.follow_edits_in_view(now, &sibling_view);
        let survivor = format!(
            "<!-- agent:queue -->\n- {parent}\n  - #address [#{q_b}]\n<!-- /agent:queue -->\n"
        );
        distinct.follow_edits_in_view(now + 1, &ClaimQueueView::from_content(&survivor).unwrap());
        assert_eq!(
            distinct.claims[0].item_text, first,
            "deleting one q-id must not move the claim onto its sibling"
        );
    }

    /// `#claimclosureallqueues`: closure is judged against the claim's own
    /// queue. A running claim on the live `agent:loop` watch row stays
    /// active, claimed and unpruned while `agent:run` is the selected queue
    /// with its own live heads; reading only the selected queue judged it
    /// closed and re-offered the loop row. A struck loop row still closes.
    #[test]
    fn a_live_loop_row_claim_is_not_closed_by_the_selected_run_queue() {
        let now = 1_500;
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(LOOP_WATCH, "subagent:loopwatch", now, 3600);
        let selected_loop = run_loop_doc(&[], &[LOOP_WATCH]);
        ledger.follow_edits_in_view(now, &view_of(&selected_loop));

        let arrived = run_loop_doc(&[GH380, GH381], &[LOOP_WATCH]);
        assert_eq!(
            crate::queue_continuation::live_queue_head_texts(&arrived).unwrap(),
            vec![GH380.to_string(), GH381.to_string()],
            "precondition: agent:run is the selected queue"
        );
        let outcome = ledger.follow_edits_in_view(now + 1, &view_of(&arrived));
        assert_eq!(outcome, ClaimFollowOutcome::default());
        let live = crate::queue_continuation::live_queue_head_identities(&arrived).unwrap();
        assert_eq!(ledger.active(now + 1, Some(&live)).len(), 1);
        let claimed = ledger.claimed_items(now + 1, Some(&live));
        assert!(claimed.claims(LOOP_WATCH), "the claimed loop row is held");
        assert!(!claimed.claims(GH380) && !claimed.claims(GH381));
        assert_eq!(ledger.prune(now + 1, Some(&live)), 0);
        assert_eq!(ledger.claims.len(), 1);

        let struck_watch = format!("~~{LOOP_WATCH}~~");
        let struck = run_loop_doc(&[GH380, GH381], &[&struck_watch]);
        ledger.follow_edits_in_view(now + 2, &view_of(&struck));
        let live = crate::queue_continuation::live_queue_head_identities(&struck).unwrap();
        assert!(ledger.active(now + 2, Some(&live)).is_empty());
        let pruned = ledger.prune_detailed(now + 2, Some(&live));
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].1, ClaimPruneCause::Closed);
        assert!(ledger.claims.is_empty());
    }

    /// `#claimfollowstruck`: the same-queue form. The claimed row is struck
    /// and a new head is added in the same successor, so the one-row anchor
    /// and the one live row form an equal-cardinality replace hunk, which the
    /// structural fallback pairs as an in-place edit. A strike is completion,
    /// not an edit: the new head stays unclaimed.
    #[test]
    fn strike_then_next_head_in_the_same_queue_does_not_inherit_the_claim() {
        let now = 2_000;
        let mut ledger = running_kotlinflush(now);
        ledger.follow_edits_in_view(now, &view_of(&run_loop_doc(&[KOTLINFLUSH], &[])));
        let struck_text = format!("~~{KOTLINFLUSH}~~");
        let successor = run_loop_doc(&[&struck_text, GH380], &[]);
        let outcome = ledger.follow_edits_in_view(now + 1, &view_of(&successor));
        assert!(outcome.followed.is_empty(), "{outcome:?}");
        assert_eq!(ledger.claims[0].identity, claim_identity(KOTLINFLUSH));

        // A finished attempt is then retired by the strike policy.
        let generation = ledger.claims[0].generation;
        ledger.report(KOTLINFLUSH, Some(generation)).unwrap();
        let struck: HashSet<_> = [claim_identity(KOTLINFLUSH)].into_iter().collect();
        let live: HashSet<_> = [claim_identity(GH380)].into_iter().collect();
        assert_eq!(ledger.retire_struck(now + 2, &struck, &live).len(), 1);
        assert!(ledger.claims.is_empty());
    }

    /// `#claimfollowstruck` keeps `#claimfollowedit`: an in-place edit of a
    /// claimed row still carries the claim, and stays inside its queue while a
    /// sibling queue's row sits at the same structural offset.
    #[test]
    fn an_in_place_edit_still_follows_within_its_own_queue() {
        let now = 3_000;
        let original = "#gh-fix https://github.com/btakita/agent-foc/issues/272";
        let edited = "#gh-fix https://github.com/btakita/agent-doc/issues/272";
        let mut ledger = QueueClaimLedger::default();
        ledger.claim(original, "subagent:gh272", now, 3600);
        ledger.follow_edits_in_view(now, &view_of(&run_loop_doc(&[original], &[LOOP_WATCH])));
        let outcome =
            ledger.follow_edits_in_view(now + 1, &view_of(&run_loop_doc(&[edited], &[LOOP_WATCH])));
        assert_eq!(
            outcome.followed,
            vec![(original.to_string(), edited.to_string())]
        );
        assert_eq!(ledger.claims[0].identity, claim_identity(edited));

        // The row moves out of view of its queue (a drained `agent:run` while
        // the loop is selected): the claim keeps its anchor, never the loop row.
        let drained = run_loop_doc(&[], &[LOOP_WATCH]);
        let outcome = ledger.follow_edits_in_view(now + 2, &view_of(&drained));
        assert_eq!(outcome, ClaimFollowOutcome::default());
        assert_eq!(ledger.claims[0].identity, claim_identity(edited));
    }

    /// `#claimfollowstruck` repair: a ledger that already followed off a
    /// struck row (the 2026-10-27 durable state: on `#gh-fix …/380`,
    /// `followed_from` = [`do [#kotlinflushprep]`, the loop watch row], a
    /// legacy anchor without a queue id) is restored onto its struck row, so
    /// #380 is dispatchable again and the strike policy judges the attempt.
    #[test]
    fn a_claim_that_already_followed_off_a_struck_row_is_restored_onto_it() {
        let now = 4_000;
        let mut ledger = running_kotlinflush(now);
        {
            let claim = &mut ledger.claims[0];
            claim.identity = claim_identity(GH380);
            claim.item_text = GH380.to_string();
            claim.followed_from = vec![KOTLINFLUSH.to_string(), LOOP_WATCH.to_string()];
            claim.followed_generation = claim.generation;
            claim.anchor = Some(ClaimAnchor {
                queue_id: None,
                heads: strings(&[GH380, GH381]),
                slots: vec![0],
            });
        }
        let struck_text = format!("~~{KOTLINFLUSH}~~");
        let content = run_loop_doc(&[&struck_text, GH380, GH381], &[LOOP_WATCH]);
        let outcome = ledger.follow_edits_in_view(now + 1, &view_of(&content));
        assert_eq!(
            outcome.unfollowed_struck,
            vec![(GH380.to_string(), KOTLINFLUSH.to_string())]
        );
        assert!(outcome.followed.is_empty(), "{outcome:?}");
        let claim = &ledger.claims[0];
        assert_eq!(claim.identity, claim_identity(KOTLINFLUSH));
        assert_eq!(claim.item_text, KOTLINFLUSH);
        assert!(claim.followed_from.is_empty());
        assert!(!struck_row_reopened_by_claim(Some(claim)));
        let live: HashSet<_> = view_of(&content)
            .rows()
            .iter()
            .map(|row| claim_identity(row))
            .collect();
        assert!(!ledger.claimed_items(now + 1, Some(&live)).claims(GH380));

        // Stable: the next read neither re-follows nor re-reports.
        let outcome = ledger.follow_edits_in_view(now + 2, &view_of(&content));
        assert_eq!(outcome, ClaimFollowOutcome::default());
        assert_eq!(ledger.claims[0].identity, claim_identity(KOTLINFLUSH));
    }

    /// `#claimfollowstruck` repair is fenced to the attempt that followed.
    /// After the mis-follow the coordinator re-claimed `#gh-fix …/380` for a
    /// new worker (`Reassigned`, gen 2): that attempt inherits the line
    /// history but was made on #380 as it is, so it is never yanked back onto
    /// the struck row. A legacy follow (no recorded generation) is likewise
    /// unattributable and left alone.
    #[test]
    fn a_reclaimed_or_legacy_attempt_is_not_restored_onto_a_struck_predecessor() {
        let now = 5_000;
        let mut ledger = running_kotlinflush(now);
        {
            let claim = &mut ledger.claims[0];
            claim.identity = claim_identity(GH380);
            claim.item_text = GH380.to_string();
            claim.followed_from = vec![KOTLINFLUSH.to_string(), LOOP_WATCH.to_string()];
            claim.followed_generation = claim.generation;
        }
        // Explicitly abandon gen 1, then claim gen 2 on #380. That new attempt
        // must not be restored onto the strike. Elapsed time alone no longer
        // abandons a bound worker.
        let later = now + 3601;
        ledger.claims[0].frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: later,
            reason: ABANDONED_REQUEUE_REASON.to_string(),
            abandoned: true,
        });
        assert_eq!(
            ledger.claim(GH380, "subagent:gh380", later, 3600),
            ClaimOutcome::Reassigned
        );
        assert_eq!(ledger.claims[0].generation, 2);
        let now = later;
        let struck_text = format!("~~{KOTLINFLUSH}~~");
        let content = run_loop_doc(&[&struck_text, GH380, GH381], &[LOOP_WATCH]);
        let mut legacy = ledger.clone();
        let outcome = ledger.follow_edits_in_view(now + 2, &view_of(&content));
        assert_eq!(outcome, ClaimFollowOutcome::default());
        assert_eq!(ledger.claims[0].identity, claim_identity(GH380));
        assert_eq!(ledger.claims[0].owner, "subagent:gh380");

        legacy.claims[0].followed_generation = 0;
        legacy.claims[0].generation = 1;
        let outcome = legacy.follow_edits_in_view(now + 2, &view_of(&content));
        assert_eq!(outcome, ClaimFollowOutcome::default());
        assert_eq!(legacy.claims[0].identity, claim_identity(GH380));
    }

    #[test]
    fn report_completion_is_fenced_by_generation_and_worker() {
        let mut ledger = QueueClaimLedger::default();
        ledger.claim("work", "subagent:a", 100, 600);
        ledger
            .start("work", "subagent:a", "worker:new", 101, 600, Some(1))
            .unwrap();

        assert_eq!(
            ledger.report_exact_worker_with_publication_state("work", 1, "worker:stale", None,),
            Err(QueueClaimTransitionRefused::StaleWorker {
                expected: "worker:stale".to_string(),
                current: Some("worker:new".to_string()),
            })
        );
        assert_eq!(ledger.claims[0].state, QueueClaimState::Running);
        assert_eq!(
            ledger.report_exact_worker_with_publication_state("work", 2, "worker:new", None),
            Err(QueueClaimTransitionRefused::StaleGeneration {
                expected: 2,
                current: 1,
            })
        );
        assert_eq!(ledger.claims[0].state, QueueClaimState::Running);
        assert!(
            ledger
                .report_exact_worker_with_publication_state("work", 1, "worker:new", None)
                .is_ok()
        );
        assert_eq!(ledger.claims[0].state, QueueClaimState::Reported);
    }

    /// `#userpromptbacklog`: the nested sentence "Add cost model update" and
    /// `do [#costmodelupdate]` are one class because the open backlog item
    /// is that sentence. A done item, a different sentence, and an operator
    /// reply do not join it.
    #[test]
    fn user_prompt_and_matching_backlog_do_share_one_claim_class() {
        let doc = r#"
## haiven-infra PRs

<!-- agent:run id="haiven-infra-prs" subagents keep priority -->
- https://github.com/haiven-dev/haiven-infra/pull/296
  - %% feat(observability): add zero-downtime Grafana cutover %%
  - 🚧 [#subagent:pr296-cost-model#1] Add cost model update
  - ☑️ [#subagent:pr296-costmodelupdate#1] do [#costmodelupdate]
  - Fix the other alert
  - **Choices:**
    - Add cost model update
<!-- /agent:run -->

<!-- agent:run id="side" -->
- Ship the gated note
- do [#gated]
- Add a standalone note
- do [#standalone]
- Retire the old cost note
- do [#retired]
- do [#other]
<!-- /agent:run -->

## Backlog

<!-- agent:backlog priority queue=haiven-infra-prs -->
- [ ] [#costmodelupdate] Add cost model update
- [ ] [#costmodelupdatecopy] Add cost model update
- [ ] [#other] Document the other alert
- [/] [#gated] Ship the gated note
- [ ] [#standalone] Add a standalone note
- [x] [#retired] Retire the old cost note
<!-- /agent:backlog -->
"#;
        let classes = user_prompt_backlog_identity_classes(doc);
        let cost = classes
            .iter()
            .find(|class| class.contains(&claim_identity("do [#costmodelupdate]")))
            .expect("cost class");
        let components = agent_doc_element::element::parse(doc).unwrap();
        let graph = crate::queue_set::QueueSet::parse(doc, &components).unwrap();
        let mut prose = None;
        let mut reply = None;
        let mut other_alert = None;
        let mut heads = Vec::new();
        for block in graph.blocks() {
            let entries = crate::nested_claim_steer::expand_slice_if_installed(&block.entries);
            for index in crate::document_queue::executable_prompt_indexes(entries.as_ref()) {
                let Some(identity) = claim_identity_at(entries.as_ref(), index) else {
                    continue;
                };
                let crate::document_queue::QueueEntry::Prompt(prompt) = &entries[index] else {
                    continue;
                };
                if let Some(lineage) =
                    crate::document_queue::lineage_claim_text(entries.as_ref(), index)
                {
                    heads.push(lineage);
                }
                let sentence = crate::queue_response::normalize_for_answer_match(
                    &crate::free_text_admission::admitted_prompt_text(prompt),
                );
                if sentence == "fix the other alert" {
                    other_alert = Some(identity.clone());
                }
                if sentence != "add cost model update" || identity.is_id_backed() {
                    continue;
                }
                if crate::free_text_admission::entry_is_operator_reply_slot(entries.as_ref(), index)
                {
                    reply = Some(identity);
                } else if prose.is_none() {
                    prose = Some(identity);
                }
            }
        }
        let prose = prose.expect("nested cost prompt");
        match &prose {
            QueueItemIdentity::FreeText(text) => {
                assert!(
                    text.contains("haiven-infra/pull/296"),
                    "the prompt claim key stays the nest vector: {text}"
                );
                assert!(text.contains("add cost model update"), "{text}");
            }
            other => panic!("nested prompt must stay free-text, got {other:?}"),
        }
        assert!(cost.contains(&prose));
        assert!(cost.contains(&QueueItemIdentity::Id("costmodelupdate".to_string())));
        assert_eq!(cost.len(), 2, "only the prompt and its directive: {cost:?}");
        let reply = reply.expect("choices child is a reply slot");
        assert!(
            !cost.contains(&reply),
            "an operator reply is not the prompt"
        );
        assert!(
            classes
                .iter()
                .all(|class| !class.contains(&reply)
                    && !class.contains(&claim_identity("do [#other]"))),
            "a reply and a different backlog sentence stay out: {classes:?}"
        );
        let other_alert = other_alert.expect("other alert");
        assert!(
            classes.iter().all(|class| !class.contains(&other_alert)),
            "{classes:?}"
        );
        assert!(classes.iter().all(|class| {
            !class.contains(&claim_identity("do [#retired]"))
                && !class.contains(&claim_identity("do [#costmodelupdatecopy]"))
        }));
        assert!(classes.iter().any(|class| {
            class.contains(&claim_identity("do [#gated]"))
                && class.iter().any(|identity| !identity.is_id_backed())
        }));
        assert!(classes.iter().any(|class| {
            class.contains(&claim_identity("do [#standalone]")) && class.len() >= 2
        }));

        let kept = filter_user_prompt_backlog_heads(&classes, &heads);
        assert!(kept.iter().any(|head| claim_identity(head) == prose));
        assert!(
            kept.iter()
                .all(|head| claim_identity(head) != claim_identity("do [#costmodelupdate]"))
        );
        assert!(kept.iter().any(|head| head.contains("Fix the other alert")));
        assert!(kept.iter().any(|head| head.contains("do [#other]")));
        assert!(kept.iter().any(|head| head.contains("do [#retired]")));
        let gated: Vec<_> = kept
            .iter()
            .filter(|head| head.contains("Ship the gated note") || head.contains("do [#gated]"))
            .collect();
        assert_eq!(gated.len(), 1, "{gated:?}");
        assert!(gated[0].contains("Ship the gated note"));

        let mut ledger = QueueClaimLedger::default();
        ledger.claim(
            "do [#costmodelupdate]",
            "subagent:pr296-costmodelupdate",
            10,
            600,
        );
        ledger.claims[0].mark_lost();
        assert!(
            user_prompt_backlog_dispatch_holder(&ledger.claims, &prose, &classes, 20).is_none(),
            "a lost attempt does not hold the sibling"
        );
        ledger.claims[0].state = QueueClaimState::Claimed;
        ledger.claims[0].expires_at_secs = 610;
        let holder =
            user_prompt_backlog_dispatch_holder(&ledger.claims, &prose, &classes, 20).unwrap();
        assert_eq!(holder.owner, "subagent:pr296-costmodelupdate");
        assert!(
            user_prompt_backlog_dispatch_holder(
                &ledger.claims,
                &claim_identity("do [#costmodelupdate]"),
                &classes,
                20,
            )
            .is_none(),
            "the same identity still refreshes"
        );
        let expanded = ClaimedQueueItems::from_identities([prose.clone()])
            .with_user_prompt_backlog_same_work(doc);
        assert!(expanded.claims("do [#costmodelupdate]"));
        assert!(!expanded.claims("do [#other]"));
        assert!(
            ClaimedQueueItems::none()
                .with_user_prompt_backlog_same_work(doc)
                .is_empty()
        );
    }

    fn claimid_doc(rows: &[&str]) -> String {
        let mut out = String::from("<!-- agent:queue go -->\n");
        for row in rows {
            out.push_str(row);
            out.push('\n');
        }
        out.push_str("<!-- /agent:queue -->\n");
        out
    }

    fn claimid_running(item: &str, owner: &str, worker: &str) -> QueueClaimLedger {
        let mut ledger = QueueClaimLedger::default();
        assert_eq!(ledger.claim(item, owner, 100, 3600), ClaimOutcome::Created);
        ledger
            .start(item, owner, worker, 101, 3600, Some(1))
            .unwrap();
        ledger
    }

    const CLAIMID_ROW: &str = "The `🗑️` indicator is good. The 🗑️ should also be added to the top-most item that can be deleted.";

    /// `#claimidsurvives`: a row that LOSES its generated id while its worker
    /// runs keeps its claim. The row also moved and took a tree glyph, so the
    /// structural alignment cannot pair it; the pool view must still see it
    /// claimed, and claim / start / report keep working on the one attempt.
    #[test]
    fn claimidsurvives_id_removed_mid_run_keeps_the_running_claim() {
        let with_id = format!("{CLAIMID_ROW} [#q-ab1838a13369]");
        let mut ledger = claimid_running(&with_id, "subagent:trashtop", "worker:trashtop");
        let before = claimid_doc(&[
            &format!("- 🚧 [#subagent:trashtop#1] {with_id}"),
            "- unrelated follow-up row number one",
            "- unrelated follow-up row number two",
        ]);
        ledger.follow_edits_in_view(102, &ClaimQueueView::from_content(&before).unwrap());
        assert!(ledger.claims[0].anchor.is_some());

        let after = claimid_doc(&[
            "- unrelated follow-up row number one",
            "- a brand new row the operator added",
            "- unrelated follow-up row number two",
            &format!("- 🚧 [#subagent:trashtop#1] 🔒 {CLAIMID_ROW}"),
        ]);
        let claimed = ledger.claimed_live_head_texts(103, &after);
        assert_eq!(claimed.len(), 1, "a pool refill must not offer the row");
        assert_eq!(claim_identity(&claimed[0]), claim_identity(CLAIMID_ROW));
        ledger.follow_edits_in_view(103, &ClaimQueueView::from_content(&after).unwrap());
        assert_eq!(ledger.claims.len(), 1);
        assert_eq!(ledger.claims[0].identity, claim_identity(CLAIMID_ROW));
        assert_eq!(ledger.claims[0].generation, 1);

        // A re-claim of the id-less row reaches generation 1.
        assert_eq!(
            ledger.claim(CLAIMID_ROW, "subagent:trashtop", 104, 3600),
            ClaimOutcome::Refreshed
        );
        assert_eq!(
            ledger.claim(CLAIMID_ROW, "subagent:other", 104, 3600),
            ClaimOutcome::HeldByOther
        );
        assert_eq!(ledger.claims.len(), 1);
        let started = ledger
            .start(
                CLAIMID_ROW,
                "subagent:trashtop",
                "worker:trashtop",
                105,
                3600,
                Some(1),
            )
            .unwrap();
        assert_eq!(started.generation, 1);
        let reported = ledger.report(&with_id, Some(1)).unwrap();
        assert_eq!(reported.state, QueueClaimState::Reported);
    }

    /// `#claimidsurvives`: an unanchored claim (claimed, then the row changed
    /// before any reader anchored it) follows its row when the row is backfilled
    /// an id, instead of closing as an anchorless orphan.
    #[test]
    fn claimidsurvives_id_added_before_the_first_anchor_keeps_the_claim() {
        let mut ledger = claimid_running(CLAIMID_ROW, "subagent:x", "worker:x");
        assert!(ledger.claims[0].anchor.is_none());
        let with_id = format!("{CLAIMID_ROW} [#q-0123456789ab]");
        let after = claimid_doc(&["- other work", &format!("- {with_id}")]);
        assert_eq!(
            ledger.claimed_live_head_texts(102, &after),
            vec![with_id.clone()]
        );
        let followed =
            ledger.follow_edits_in_view(102, &ClaimQueueView::from_content(&after).unwrap());
        assert_eq!(
            followed.followed,
            vec![(CLAIMID_ROW.to_string(), with_id.clone())]
        );
        assert_eq!(ledger.claims[0].identity, claim_identity(&with_id));
        assert_eq!(
            ledger.claim(&with_id, "subagent:x", 103, 3600),
            ClaimOutcome::Refreshed
        );
        assert_eq!(ledger.claims.len(), 1);
    }

    /// `#claimidsurvives`: a nested `#adversarial-pr` leaf that GAINS its id
    /// while its worker runs stays claimed, even beside an identical leaf
    /// under another parent that makes the structural alignment ambiguous.
    #[test]
    fn claimidsurvives_id_added_mid_run_to_a_nested_leaf_keeps_the_claim() {
        let parent = "https://github.com/btakita/agent-doc/issues/433";
        let other = "https://github.com/btakita/agent-doc/issues/432";
        let leaf = format!("{parent}: #adversarial-pr");
        let mut ledger = claimid_running(&leaf, "subagent:advpr", "worker:advpr");
        let before = claimid_doc(&[
            &format!("- ### {other}"),
            "  - #adversarial-pr",
            &format!("- ### {parent}"),
            "  - 🚧 [#subagent:advpr#1] #adversarial-pr",
        ]);
        ledger.follow_edits_in_view(102, &ClaimQueueView::from_content(&before).unwrap());
        let after = claimid_doc(&[
            &format!("- ### {other}"),
            "  - #adversarial-pr [#q-111111111111]",
            &format!("- ### {parent}"),
            "  - 🚧 [#subagent:advpr#1] #adversarial-pr [#q-3eb912c80663]",
        ]);
        let with_id = format!("{leaf} [#q-3eb912c80663]");
        assert_eq!(
            ledger.claimed_live_head_texts(103, &after),
            vec![with_id.clone()],
            "only this parent's leaf is claimed; the pool may offer the other"
        );
        ledger.follow_edits_in_view(103, &ClaimQueueView::from_content(&after).unwrap());
        assert_eq!(ledger.claims[0].identity, claim_identity(&with_id));
        assert_eq!(ledger.claims[0].generation, 1);
        assert_eq!(
            ledger.claim(&with_id, "subagent:advpr", 104, 3600),
            ClaimOutcome::Refreshed
        );
        ledger
            .start(
                &with_id,
                "subagent:advpr",
                "worker:advpr",
                105,
                3600,
                Some(1),
            )
            .unwrap();
        assert_eq!(ledger.claims.len(), 1);
        assert_eq!(
            ledger.report(&leaf, Some(1)).unwrap().state,
            QueueClaimState::Reported
        );
    }

    // `#claimfollowedit` (sdk-dev.md, 2026-12-19): the operator moved a claimed
    // CLA/DCO question from under one `- ### ` follow-up row to under another
    // while its worker ran. The nest vector (`parent: leaf`) is the claim
    // identity, so the move changed the identity; the claim lost its row, was
    // pruned as closed, and the worker's result could only land in
    // agent:exchange. A move, a re-parent and a heading promotion or demotion
    // are the same row: the claim follows its stable id, else its exact leaf
    // text, wherever the row goes.
    const MOVED_A: &str = "follow-up: operator: get a company-owner answer on publishing the content. [operator-verify] [#q-2f9662fba4a7]";
    const MOVED_B: &str = "follow-up: operator: decide whether external contributions need a CLA or DCO. [operator-verify] [#q-b20049377e29]";
    const MOVED_LEAF: &str =
        "What do you recommend? Should we bring this up with product? Research case precedence.";

    fn moved_live(content: &str) -> HashSet<QueueItemIdentity> {
        ClaimQueueView::from_content(content)
            .unwrap()
            .claim_keys()
            .iter()
            .map(|key| claim_identity(key))
            .collect()
    }

    /// Follow `content` and prune against it, as a closeout reader does.
    fn moved_follow_and_prune(ledger: &mut QueueClaimLedger, now: u64, content: &str) {
        ledger.follow_edits_in_view(now, &ClaimQueueView::from_content(content).unwrap());
        let pruned = ledger.prune_detailed(now, Some(&moved_live(content)));
        assert!(
            pruned.is_empty(),
            "a moved row's claim is never closed: {pruned:?}"
        );
    }

    fn moved_assert_on(ledger: &QueueClaimLedger, now: u64, content: &str, expected: &str) {
        assert_eq!(ledger.claims.len(), 1, "{:?}", ledger.claims);
        assert_eq!(ledger.claims[0].identity, claim_identity(expected));
        assert_eq!(ledger.claims[0].generation, 1);
        assert_eq!(ledger.claims[0].state, QueueClaimState::Running);
        let claimed = ledger.claimed_live_head_texts(now, content);
        assert_eq!(claimed.len(), 1, "the moved row stays claimed: {claimed:?}");
        assert_eq!(claim_identity(&claimed[0]), claim_identity(expected));
    }

    #[test]
    fn movedclaimrow_sibling_reorder_keeps_the_running_claim() {
        let mut ledger = claimid_running(MOVED_LEAF, "subagent:mv", "worker:mv");
        let before = claimid_doc(&[
            &format!("- 🚧 [#subagent:mv#1] {MOVED_LEAF}"),
            "- unrelated follow-up row number one",
            "- unrelated follow-up row number two",
        ]);
        moved_follow_and_prune(&mut ledger, 102, &before);
        let after = claimid_doc(&[
            "- unrelated follow-up row number two",
            "- unrelated follow-up row number one",
            &format!("- 🚧 [#subagent:mv#1] {MOVED_LEAF}"),
        ]);
        moved_follow_and_prune(&mut ledger, 103, &after);
        moved_assert_on(&ledger, 103, &after, MOVED_LEAF);
        assert_eq!(
            ledger.report(MOVED_LEAF, Some(1)).unwrap().state,
            QueueClaimState::Reported
        );
    }

    #[test]
    fn movedclaimrow_reparented_leaf_follows_to_its_new_parent() {
        let claimed = format!("{MOVED_A}: {MOVED_LEAF}");
        let mut ledger = claimid_running(&claimed, "subagent:mv", "worker:mv");
        let before = claimid_doc(&[
            &format!("- ### {MOVED_A}"),
            "  - Is this moot?",
            &format!("  - 🚧 [#subagent:mv#1] {MOVED_LEAF}"),
            &format!("- ### {MOVED_B}"),
            "  - ~~What is a CLA and DCO?~~",
        ]);
        moved_follow_and_prune(&mut ledger, 102, &before);
        let after = claimid_doc(&[
            &format!("- ### {MOVED_A}"),
            "  - Is this moot?",
            &format!("- ### {MOVED_B}"),
            &format!("  - 🚧 [#subagent:mv#1] {MOVED_LEAF}"),
            "  - ~~What is a CLA and DCO?~~",
        ]);
        let moved = format!("{MOVED_B}: {MOVED_LEAF}");
        moved_follow_and_prune(&mut ledger, 103, &after);
        moved_assert_on(&ledger, 103, &after, &moved);
        // The worker reports with the text it was given.
        assert_eq!(
            ledger.report(&claimed, Some(1)).unwrap().state,
            QueueClaimState::Reported
        );
    }

    /// The row moved before any reader anchored the claim, and the paste
    /// dropped its lifecycle projection: neither the anchor nor the owner
    /// annotation can locate it. Its exact leaf text, unique and unheld in the
    /// queue, still does.
    #[test]
    fn movedclaimrow_unanchored_bare_paste_under_another_parent_follows() {
        let claimed = format!("{MOVED_A}: {MOVED_LEAF}");
        let mut ledger = claimid_running(&claimed, "subagent:mv", "worker:mv");
        assert!(ledger.claims[0].anchor.is_none());
        let after = claimid_doc(&[
            &format!("- ### {MOVED_A}"),
            "  - Is this moot?",
            &format!("- ### {MOVED_B}"),
            "  - **Next:** you — decide whether external contributions need a CLA or DCO. ▫️ <!-- agent-doc:reply -->",
            &format!("    - {MOVED_LEAF}"),
        ]);
        let moved_rows = ClaimQueueView::from_content(&after).unwrap().claim_keys();
        let moved = moved_rows
            .iter()
            .find(|key| key.ends_with(MOVED_LEAF))
            .unwrap_or_else(|| panic!("moved row missing: {moved_rows:?}"))
            .clone();
        moved_follow_and_prune(&mut ledger, 103, &after);
        moved_assert_on(&ledger, 103, &after, &moved);
    }

    #[test]
    fn movedclaimrow_leaf_promoted_to_a_heading_row_follows() {
        let claimed = format!("{MOVED_A}: {MOVED_LEAF}");
        let mut ledger = claimid_running(&claimed, "subagent:mv", "worker:mv");
        let before = claimid_doc(&[
            &format!("- ### {MOVED_A}"),
            &format!("  - 🚧 [#subagent:mv#1] {MOVED_LEAF}"),
            "  - Is this moot?",
        ]);
        moved_follow_and_prune(&mut ledger, 102, &before);
        let after = claimid_doc(&[
            &format!("- ### {MOVED_A}"),
            "  - Is this moot?",
            &format!("- ### 🚧 [#subagent:mv#1] {MOVED_LEAF}"),
        ]);
        moved_follow_and_prune(&mut ledger, 103, &after);
        moved_assert_on(&ledger, 103, &after, MOVED_LEAF);
        assert_eq!(
            ledger.report(&claimed, Some(1)).unwrap().state,
            QueueClaimState::Reported
        );
    }

    #[test]
    fn movedclaimrow_heading_row_demoted_under_a_parent_follows() {
        let mut ledger = claimid_running(MOVED_LEAF, "subagent:mv", "worker:mv");
        let before = claimid_doc(&[
            &format!("- ### 🚧 [#subagent:mv#1] {MOVED_LEAF}"),
            &format!("- ### {MOVED_B}"),
            "  - ~~What is a CLA and DCO?~~",
        ]);
        moved_follow_and_prune(&mut ledger, 102, &before);
        let after = claimid_doc(&[
            &format!("- ### {MOVED_B}"),
            "  - ~~What is a CLA and DCO?~~",
            &format!("  - 🚧 [#subagent:mv#1] {MOVED_LEAF}"),
        ]);
        moved_follow_and_prune(&mut ledger, 103, &after);
        moved_assert_on(&ledger, 103, &after, &format!("{MOVED_B}: {MOVED_LEAF}"));
    }

    /// A row with a generated `[#q-…]` carries that id wherever it moves; the
    /// id names the row under any parent.
    #[test]
    fn movedclaimrow_generated_id_row_follows_under_another_parent() {
        let leaf = format!("{MOVED_LEAF} [#q-c1a0dc0bbbbb]");
        let claimed = format!("{MOVED_A}: {leaf}");
        let mut ledger = claimid_running(&claimed, "subagent:mv", "worker:mv");
        let after = claimid_doc(&[
            &format!("- ### {MOVED_A}"),
            "  - Is this moot?",
            &format!("- ### {MOVED_B}"),
            &format!("  - {leaf}"),
        ]);
        moved_follow_and_prune(&mut ledger, 103, &after);
        moved_assert_on(&ledger, 103, &after, &format!("{MOVED_B}: {leaf}"));
        assert_eq!(
            ledger.report("q-c1a0dc0bbbbb", Some(1)).unwrap().state,
            QueueClaimState::Reported
        );
    }

    /// Moved AND edited: the existing re-identification rules decide. An
    /// anchored claim follows a re-parented row whose leaf was also edited in
    /// place when its own `[#owner#generation]` projection travels with it.
    /// A bare, edited leaf under another parent is new work, never a guess.
    #[test]
    fn movedclaimrow_moved_and_edited_follows_only_with_its_owner_projection() {
        let claimed = format!("{MOVED_A}: {MOVED_LEAF}");
        let edited_leaf = format!("{MOVED_LEAF} Also cover CLA bots.");
        let mut ledger = claimid_running(&claimed, "subagent:mv", "worker:mv");
        let before = claimid_doc(&[
            &format!("- ### {MOVED_A}"),
            &format!("  - 🚧 [#subagent:mv#1] {MOVED_LEAF}"),
            &format!("- ### {MOVED_B}"),
        ]);
        moved_follow_and_prune(&mut ledger, 102, &before);
        let after = claimid_doc(&[
            &format!("- ### {MOVED_A}"),
            &format!("- ### {MOVED_B}"),
            &format!("  - 🚧 [#subagent:mv#1] {edited_leaf}"),
        ]);
        moved_follow_and_prune(&mut ledger, 103, &after);
        moved_assert_on(&ledger, 103, &after, &format!("{MOVED_B}: {edited_leaf}"));

        let mut bare = claimid_running(&claimed, "subagent:mv", "worker:mv");
        let after_bare = claimid_doc(&[
            &format!("- ### {MOVED_A}"),
            "  - Is this moot?",
            &format!("- ### {MOVED_B}"),
            "  - Something unrelated the operator typed under the other parent.",
        ]);
        bare.follow_edits_in_view(103, &ClaimQueueView::from_content(&after_bare).unwrap());
        assert_eq!(bare.claims[0].identity, claim_identity(&claimed));
    }

    /// `#claimidsurvives`: the row key splits authored text from the occurrence
    /// id. Gaining or losing the id is one row; two different ids are two.
    #[test]
    fn claimidsurvives_row_key_matches_across_id_assignment_only() {
        let bare = "review the release notes for the patch";
        assert!(same_claim_row(bare, &format!("{bare} [#q-aaaaaaaaaaaa]")));
        assert!(same_claim_row(&format!("{bare} [#q-aaaaaaaaaaaa]"), bare));
        assert!(!same_claim_row(
            &format!("{bare} [#q-aaaaaaaaaaaa]"),
            &format!("{bare} [#q-bbbbbbbbbbbb]")
        ));
        assert!(same_claim_row("#address", "#address [#q-aaaaaaaaaaaa]"));
        assert!(!same_claim_row(
            "#address [#q-aaaaaaaaaaaa]",
            "#address [#q-bbbbbbbbbbbb]"
        ));
        assert!(!same_claim_row(
            bare,
            "review the release notes for the minor"
        ));
        assert!(same_claim_row(
            &format!("🗑️ {bare} [#q-aaaaaaaaaaaa]"),
            &format!("🔒 {bare}")
        ));
    }

    /// `#claimidsurvives`: a ledger that already split one row into two
    /// generations (the 🗑️/🔒 row, 2026-11-22) heals. `queue start` rebinds the
    /// live worker to the new generation instead of refusing it as bound to
    /// generation 1, and `queue release` of the old text with generation 1
    /// releases that attempt instead of refusing it as stale.
    #[test]
    fn claimidsurvives_split_generations_rebind_and_release_by_old_generation() {
        let with_id = format!("{CLAIMID_ROW} [#q-ab1838a13369]");
        let split = || {
            let mut ledger = claimid_running(&with_id, "subagent:trashtop", "worker:trashtop");
            // A pre-fix ledger: generation 2 opened on the id-less text.
            let mut fresh = ledger.claims[0].clone();
            fresh.identity = claim_identity(CLAIMID_ROW);
            fresh.item_text = CLAIMID_ROW.to_string();
            fresh.generation = 2;
            fresh.state = QueueClaimState::Claimed;
            fresh.worker = None;
            fresh.anchor = None;
            ledger.claims.push(fresh);
            ledger
        };

        let mut ledger = split();
        let started = ledger
            .start(
                CLAIMID_ROW,
                "subagent:trashtop",
                "worker:trashtop",
                110,
                3600,
                Some(2),
            )
            .unwrap();
        assert_eq!(started.generation, 2);
        assert_eq!(ledger.claims.len(), 1, "generation 1 is superseded");
        assert!(ledger.claims[0].followed_from.contains(&with_id));
        // A worker bound to a different row is still refused.
        let mut other = split();
        other.claim("some other queue row entirely", "subagent:o", 110, 3600);
        other
            .start(
                "some other queue row entirely",
                "subagent:o",
                "worker:o",
                110,
                3600,
                Some(1),
            )
            .unwrap();
        assert!(matches!(
            other.start(
                CLAIMID_ROW,
                "subagent:trashtop",
                "worker:o",
                111,
                3600,
                Some(2),
            ),
            Err(QueueClaimStartRefused::WorkerAlreadyBound { .. })
        ));

        let mut ledger = split();
        let released = ledger
            .release_fenced(CLAIMID_ROW, Some(1))
            .unwrap()
            .unwrap();
        assert_eq!(released.generation, 1);
        assert_eq!(ledger.claims.len(), 1);
        assert_eq!(ledger.claims[0].generation, 2);

        let mut ledger = split();
        let reported = ledger.report(CLAIMID_ROW, Some(1)).unwrap();
        assert_eq!(reported.generation, 1);
        assert_eq!(reported.state, QueueClaimState::Reported);
    }

    /// `#claimidsurvives`: a duplicated queue section (sdk-dev.md 2026-11-23:
    /// every `### …/pull/377` tree copied three times) keeps a running claim on
    /// its row. Every byte-identical copy is the same row, so the attempt stays
    /// `Running`, bound and claimed, projects `🚧` for a live owner (never
    /// `⚠️`), and its worker's report still lands. The same holds when the
    /// duplicated row also gains its generated id.
    #[test]
    fn claimidsurvives_a_duplicated_row_keeps_its_running_claim() {
        let parent = "https://github.com/haiven-dev/haiven-sdk/pull/377";
        let leaf = format!("{parent}: #rebase");
        for (suffix, anchored) in [
            ("", true),
            (" [#q-5a5a5a5a5a5a]", true),
            (" [#q-5a5a5a5a5a5a]", false),
        ] {
            let mut ledger = claimid_running(&leaf, "subagent:rebase377", "worker:rebase377");
            let before = claimid_doc(&[
                &format!("- ### {parent}"),
                "  - 🚧 [#subagent:rebase377#1] #rebase",
                "- ### https://github.com/haiven-dev/haiven-sdk/pull/380",
                "  - #rebase",
            ]);
            if anchored {
                ledger.follow_edits_in_view(102, &ClaimQueueView::from_content(&before).unwrap());
            }
            // An unanchored claim has no row evidence but its text: the copies
            // carry no owner projection yet.
            let copy = if anchored {
                format!("  - 🚧 [#subagent:rebase377#1] #rebase{suffix}")
            } else {
                format!("  - #rebase{suffix}")
            };
            let after = claimid_doc(&[
                &format!("- ### {parent}"),
                &copy,
                "- ### https://github.com/haiven-dev/haiven-sdk/pull/380",
                "  - #rebase",
                &format!("- ### {parent}"),
                &copy,
                &copy,
                &format!("- ### {parent}"),
                &copy,
            ]);
            let current = format!("{leaf}{suffix}");
            let claimed = ledger.claimed_live_head_texts(103, &after);
            assert_eq!(
                claimed.len(),
                4,
                "{suffix:?}: every copy is held: {claimed:?}"
            );
            assert!(
                claimed
                    .iter()
                    .all(|head| claim_identity(head) == claim_identity(&current)),
                "{suffix:?}: {claimed:?}"
            );
            ledger.follow_edits_in_view(103, &ClaimQueueView::from_content(&after).unwrap());
            assert_eq!(ledger.claims.len(), 1, "{suffix:?}");
            let claim = &ledger.claims[0];
            assert_eq!(claim.identity, claim_identity(&current), "{suffix:?}");
            assert_eq!(claim.state, QueueClaimState::Running, "{suffix:?}");
            assert_eq!(
                claim.worker.as_ref().map(|w| w.worker_id.as_str()),
                Some("worker:rebase377")
            );
            assert_eq!(
                claim.visible_projection_for_owner(ClaimOwnerLiveness::Live),
                agent_doc_document::queue_projection::QueueLifecycleMarker::Running,
                "{suffix:?}: a duplicated row is never painted lost"
            );
            let live = crate::queue_continuation::live_queue_head_identities(&after);
            assert_eq!(ledger.active(104, live.as_ref()).len(), 1, "{suffix:?}");
            assert_eq!(
                ledger.claim(&current, "subagent:rebase377", 104, 3600),
                ClaimOutcome::Refreshed,
                "{suffix:?}"
            );
            let reported = ledger.report(&leaf, Some(1)).unwrap();
            assert_eq!(reported.state, QueueClaimState::Reported, "{suffix:?}");
        }
    }
}
