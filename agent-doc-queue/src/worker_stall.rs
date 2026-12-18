//! Running-worker liveness watch (`#subagentstallwatch`).
//!
//! A `🚧` claim says a worker was bound; it does not say the worker is still
//! doing anything. Before this watch, a worker that went silent (a hung tool
//! call, a turn that ended with no hand-back, a coordinator restart that killed
//! every background worker) kept its row `🚧` until the operator asked about it
//! (haiven-dev `sdk-dev.md`, 2026-12-03: the haiven-sdk #424 regeneration left
//! commit `61c35884f` only on a local branch and never handed back; a killed
//! frontend #908 worker left three unpushed commits; a generation-2 fixer
//! "stalled" until someone looked).
//!
//! This module classifies one running attempt from evidence agent-doc already
//! has, without a model call:
//!
//! * the worker's transcript (Claude Code `subagents/agent-<id>.jsonl`, Codex
//!   `rollout-*-<id>.jsonl`, Grok `sessions/<workspace>/<worker-id>/updates.jsonl`):
//!   its modification time, its last tool call, a tool call still waiting for
//!   its result, and whether its turn already ended;
//! * live process evidence: a build-slot holder or a harness child process
//!   running in the worker's worktree, so a long `cargo nextest` that writes no
//!   transcript line for many minutes never reads as stalled;
//! * the claim's own heartbeat (`queue claim --refresh`) and start time;
//! * whether the coordinator session that spawned the worker ended
//!   ([`crate::queue_claim::ClaimOwnerLiveness::Ended`]): process exit ends an
//!   in-process worker. A session replacement does not, while the harness
//!   still reports that spawn id running;
//! * the worker worktree's commits that no remote has, so a release never
//!   loses them.
//!
//! The classification is [`WorkerProgress::Progressing`],
//! [`WorkerProgress::Stalled`], or [`WorkerProgress::Dead`]. A stalled or dead
//! attempt carries exactly one next step for the coordinator: continue the same
//! worker, or (when it can no longer be reached) release it and dispatch a
//! fresh generation that continues from the preserved worktree and branch.
//! It is agent work, never an operator question.
//!
//! Elapsed time is still not stop evidence (`#subagentworkpool`): this watch
//! never freezes, releases, or frees a slot. It tells the coordinator, at
//! preflight, the work-pool refill, the idle-pane wake (`#poolidleheartbeat`),
//! and the Stop hook (`#transientcloseout`), which worker to look at and what
//! to do. Those same stalled or dead workers are the `subagent-liveness`
//! obligation (`#agentbehaviorcontract`), delivered with this next step. The
//! watch still does not perform the step.
//!
//! Pure policy. The probe lives in `agent_doc_queue_io::worker_stall`.

use serde::{Deserialize, Serialize};

use crate::queue_claim::{QueueClaim, QueueClaimState, claim_item_handle};

/// Default silence after which a worker with no tool call in flight is
/// stalled. A working agent writes its transcript every few seconds.
pub const DEFAULT_STALL_IDLE_SECS: u64 = 15 * 60;

/// Default silence after which a worker whose tool call is still in flight
/// is stalled. Longer than a full workspace test run waiting for a build slot.
/// A live build-slot holder or harness child in the worker's worktree keeps it
/// progressing past this too.
pub const DEFAULT_STALL_TOOL_SECS: u64 = 45 * 60;

/// How long after the spawning coordinator session ended a silent worker is
/// dead rather than still flushing its last transcript line.
pub const OWNER_ENDED_GRACE_SECS: u64 = 120;

/// Environment override of [`DEFAULT_STALL_IDLE_SECS`].
pub const STALL_IDLE_SECS_ENV: &str = "AGENT_DOC_SUBAGENT_STALL_IDLE_SECS";
/// Environment override of [`DEFAULT_STALL_TOOL_SECS`].
pub const STALL_TOOL_SECS_ENV: &str = "AGENT_DOC_SUBAGENT_STALL_TOOL_SECS";

/// The silence thresholds. The global config's `[subagent_stall]` section and
/// the environment override the defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StallThresholds {
    pub idle_secs: u64,
    pub tool_secs: u64,
}

impl Default for StallThresholds {
    fn default() -> Self {
        Self {
            idle_secs: DEFAULT_STALL_IDLE_SECS,
            tool_secs: DEFAULT_STALL_TOOL_SECS,
        }
    }
}

impl StallThresholds {
    /// The effective thresholds: the environment
    /// ([`STALL_IDLE_SECS_ENV`], [`STALL_TOOL_SECS_ENV`]) over the global
    /// config's `[subagent_stall]` `idle_secs` / `tool_secs` over the
    /// defaults. Every IO caller resolves through here, so the controller's
    /// ledger pre-check and the content check agree.
    pub fn resolve(
        config_idle_secs: Option<u64>,
        config_tool_secs: Option<u64>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let env_secs = |name: &str| env(name).and_then(|raw| raw.trim().parse::<u64>().ok());
        Self::default()
            .with_overrides(config_idle_secs, config_tool_secs)
            .with_overrides(env_secs(STALL_IDLE_SECS_ENV), env_secs(STALL_TOOL_SECS_ENV))
    }

    /// The thresholds with each configured value applied; zero means unset.
    pub fn with_overrides(self, idle_secs: Option<u64>, tool_secs: Option<u64>) -> Self {
        Self {
            idle_secs: idle_secs.filter(|secs| *secs > 0).unwrap_or(self.idle_secs),
            tool_secs: tool_secs.filter(|secs| *secs > 0).unwrap_or(self.tool_secs),
        }
    }
}

/// What the worker's transcript shows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerTranscript {
    pub path: String,
    /// Last modification time of the transcript.
    pub modified_secs: u64,
    /// The last tool the worker called.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,
    /// A tool call still waiting for its result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_tool: Option<String>,
    /// The worker's last record is a final assistant message: its turn ended.
    #[serde(default)]
    pub turn_ended: bool,
}

/// The worker's worktree, with the commits no remote has.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerWorktree {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Short SHAs of commits on the worktree's HEAD that no remote-tracking
    /// ref contains, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unpushed: Vec<String>,
}

/// Everything the probe observed about one running worker. Every field is
/// optional: a harness that exposes no transcript still has the claim's
/// heartbeat and its owner's liveness.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkerActivity {
    pub transcript: Option<WorkerTranscript>,
    /// A live process doing the worker's work, e.g. `build-slot holder pid 42
    /// in /w/agent-doc`. Live work is progress however long it is silent.
    pub busy: Option<String>,
    /// The coordinator session that spawned the worker ended (the reason).
    pub owner_ended: Option<String>,
    pub worktree: Option<WorkerWorktree>,
}

/// The liveness classes of a running attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerProgress {
    Progressing,
    Stalled,
    Dead,
    /// No worker evidence beyond the claim's own heartbeat: elapsed time
    /// alone proves nothing (`#subagentworkpool`), so the heartbeat reminder
    /// (`RefreshDue`) keeps owning this attempt.
    Unknown,
}

impl WorkerProgress {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Progressing => "progressing",
            Self::Stalled => "stalled",
            Self::Dead => "dead",
            Self::Unknown => "unknown",
        }
    }
}

/// Why an attempt is not progressing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum StallCause {
    /// No transcript write and no heartbeat for the idle threshold.
    Silent,
    /// A tool call has waited for its result past the tool threshold with no
    /// live process doing it.
    ToolSilent { tool: String },
    /// The worker's turn ended with no hand-back recorded and nothing resumed it.
    TurnEnded,
    /// The coordinator session that spawned the worker ended, so the worker
    /// cannot be running or continued.
    OwnerEnded { reason: String },
}

/// One classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerLiveness {
    pub progress: WorkerProgress,
    /// `None` while progressing.
    pub cause: Option<StallCause>,
    /// Seconds since the newest activity evidence.
    pub silent_secs: u64,
    pub last_activity_secs: u64,
}

/// Whether the liveness watch applies to `claim`: a `Running` attempt with a
/// bound worker that no other path already owns. A frozen, parked
/// (`#parkedworkerstop`), quota-blocked (`#harnessquotaexhausted`), or
/// report-owed (`#finishedheadrefill`) attempt has its own next step.
pub fn watch_applies(claim: &QueueClaim) -> bool {
    claim.state == QueueClaimState::Running
        && claim.worker.is_some()
        && claim.frozen.is_none()
        && claim.parked.is_none()
        && claim.quota_block.is_none()
        && claim.ended_hand_back_owed().is_none()
}

/// The newest activity the claim ledger alone proves: the last heartbeat,
/// else when the worker was bound.
pub fn claim_activity_secs(claim: &QueueClaim) -> Option<u64> {
    let started = claim.worker.as_ref().map(|worker| worker.started_at_secs);
    match (claim.heartbeat_at_secs, started) {
        (Some(heartbeat), Some(started)) => Some(heartbeat.max(started)),
        (heartbeat, started) => heartbeat.or(started),
    }
}

/// Whether any watched attempt could be stalled, from the claim ledger alone.
/// The project controller's idle tick asks this before it reads a document or
/// probes a transcript; a transcript can only make a worker look fresher.
pub fn stall_may_be_due<'a>(
    claims: impl IntoIterator<Item = &'a QueueClaim>,
    now_secs: u64,
    thresholds: StallThresholds,
) -> bool {
    let earliest = thresholds.idle_secs.min(thresholds.tool_secs);
    claims.into_iter().any(|claim| {
        watch_applies(claim)
            && claim_activity_secs(claim)
                .is_some_and(|last| now_secs.saturating_sub(last) >= earliest)
    })
}

/// Classify one attempt. `None` when the watch does not apply
/// ([`watch_applies`]).
///
/// Rules, in order:
///
/// 1. last activity = max(heartbeat, worker start, transcript mtime);
/// 2. the spawning coordinator session ended and the worker has been silent
///    for [`OWNER_ENDED_GRACE_SECS`] with no live process: **dead**
///    ([`StallCause::OwnerEnded`]);
/// 3. a live process is doing the worker's work: **progressing**;
/// 4. no transcript was found: **unknown** (time alone is not evidence; the
///    heartbeat reminder owns it);
/// 5. silent for less than the threshold (the tool threshold when a tool call
///    is in flight, else the idle threshold): **progressing**;
/// 6. the transcript shows the turn ended: **dead** ([`StallCause::TurnEnded`]);
/// 7. otherwise **stalled**.
pub fn classify_worker(
    claim: &QueueClaim,
    activity: &WorkerActivity,
    now_secs: u64,
    thresholds: StallThresholds,
) -> Option<WorkerLiveness> {
    if !watch_applies(claim) {
        return None;
    }
    let last_activity_secs = claim_activity_secs(claim)
        .into_iter()
        .chain(activity.transcript.as_ref().map(|t| t.modified_secs))
        .max()
        .unwrap_or(claim.claimed_at_secs);
    let silent_secs = now_secs.saturating_sub(last_activity_secs);
    let liveness = |progress, cause| WorkerLiveness {
        progress,
        cause,
        silent_secs,
        last_activity_secs,
    };
    if let Some(reason) = &activity.owner_ended
        && activity.busy.is_none()
        && silent_secs >= OWNER_ENDED_GRACE_SECS
    {
        return Some(liveness(
            WorkerProgress::Dead,
            Some(StallCause::OwnerEnded {
                reason: reason.clone(),
            }),
        ));
    }
    if activity.busy.is_some() {
        return Some(liveness(WorkerProgress::Progressing, None));
    }
    let Some(transcript) = &activity.transcript else {
        return Some(liveness(WorkerProgress::Unknown, None));
    };
    let pending_tool = transcript.pending_tool.clone();
    let threshold = if pending_tool.is_some() {
        thresholds.tool_secs
    } else {
        thresholds.idle_secs
    };
    if silent_secs < threshold {
        return Some(liveness(WorkerProgress::Progressing, None));
    }
    if transcript.turn_ended && pending_tool.is_none() {
        return Some(liveness(WorkerProgress::Dead, Some(StallCause::TurnEnded)));
    }
    Some(liveness(
        WorkerProgress::Stalled,
        Some(match pending_tool {
            Some(tool) => StallCause::ToolSilent { tool },
            None => StallCause::Silent,
        }),
    ))
}

/// A running attempt that is stalled or dead, with its one next step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StalledWorker {
    /// The full queue item text.
    pub item: String,
    pub owner: String,
    pub generation: u64,
    pub worker_id: String,
    pub progress: WorkerProgress,
    pub cause: StallCause,
    pub silent_secs: u64,
    pub last_activity_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorkerWorktree>,
    /// `queue claim --refresh` for this generation, once the worker resumed.
    pub refresh_command: String,
    /// `queue release --requeue` for this generation.
    pub release_command: String,
    /// `queue lineage --verbose` for this generation.
    pub lineage_command: String,
}

/// The two next steps a stalled or dead worker can be owed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StallNextStep {
    /// Continue the same worker (it is still reachable).
    ContinueWorker,
    /// Release this generation and dispatch a fresh one that continues from
    /// the preserved worktree and branch.
    ReleaseAndRedispatch,
}

impl StalledWorker {
    /// Build the entry for `claim`, or `None` while it is progressing.
    pub fn of(
        claim: &QueueClaim,
        activity: &WorkerActivity,
        liveness: &WorkerLiveness,
        document: &str,
    ) -> Option<Self> {
        let cause = liveness.cause.clone()?;
        if !matches!(
            liveness.progress,
            WorkerProgress::Stalled | WorkerProgress::Dead
        ) {
            return None;
        }
        let item = claim_item_handle(&claim.item_text);
        let generation = claim.generation.to_string();
        let argv = |words: &[&str]| {
            crate::reported_closeout::shell_command(
                &words
                    .iter()
                    .map(|word| word.to_string())
                    .collect::<Vec<_>>(),
            )
        };
        Some(Self {
            item: claim.item_text.clone(),
            owner: claim.owner.clone(),
            generation: claim.generation,
            worker_id: claim
                .worker
                .as_ref()
                .map(|worker| worker.worker_id.clone())
                .unwrap_or_default(),
            progress: liveness.progress,
            cause,
            silent_secs: liveness.silent_secs,
            last_activity_secs: liveness.last_activity_secs,
            last_tool: activity
                .transcript
                .as_ref()
                .and_then(|transcript| transcript.last_tool.clone()),
            transcript: activity
                .transcript
                .as_ref()
                .map(|transcript| transcript.path.clone()),
            worktree: activity.worktree.clone(),
            refresh_command: argv(&[
                "agent-doc",
                "queue",
                "claim",
                document,
                "--item",
                &item,
                "--owner",
                &claim.owner,
                "--refresh",
                "--generation",
                &generation,
            ]),
            release_command: argv(&[
                "agent-doc",
                "queue",
                "release",
                document,
                "--item",
                &item,
                "--generation",
                &generation,
                "--requeue",
            ]),
            lineage_command: argv(&[
                "agent-doc",
                "queue",
                "lineage",
                document,
                "--item",
                &item,
                "--generation",
                &generation,
                "--verbose",
            ]),
        })
    }

    /// The one next step: continue a reachable worker, or release and
    /// re-dispatch one whose coordinator session is gone.
    pub fn next_step(&self) -> StallNextStep {
        match self.cause {
            StallCause::OwnerEnded { .. } => StallNextStep::ReleaseAndRedispatch,
            _ => StallNextStep::ContinueWorker,
        }
    }

    /// The commits a release must not lose.
    pub fn unpushed_commits(&self) -> &[String] {
        self.worktree
            .as_ref()
            .map(|worktree| worktree.unpushed.as_slice())
            .unwrap_or_default()
    }

    /// What the evidence shows, e.g. `silent for 1800s; last tool Bash`.
    pub fn describe_evidence(&self) -> String {
        let mut parts = vec![match &self.cause {
            StallCause::Silent => {
                format!("no transcript write or heartbeat for {}s", self.silent_secs)
            }
            StallCause::ToolSilent { tool } => format!(
                "its `{tool}` call has waited {}s for a result with no live process doing it",
                self.silent_secs
            ),
            StallCause::TurnEnded => format!(
                "its turn ended {}s ago with no hand-back recorded and nothing resumed it",
                self.silent_secs
            ),
            StallCause::OwnerEnded { reason } => format!(
                "the coordinator session that spawned it ended ({reason}) and it has been silent for {}s",
                self.silent_secs
            ),
        }];
        if let Some(tool) = &self.last_tool
            && !matches!(self.cause, StallCause::ToolSilent { .. })
        {
            parts.push(format!("last tool `{tool}`"));
        }
        parts.join("; ")
    }

    /// `the worktree /w holds N commits no remote has (a, b)`, or empty.
    pub fn describe_unpushed(&self) -> String {
        let Some(worktree) = &self.worktree else {
            return String::new();
        };
        let branch = worktree
            .branch
            .as_deref()
            .map(|branch| format!(" on `{branch}`"))
            .unwrap_or_default();
        if worktree.unpushed.is_empty() {
            return format!(" Its worktree is `{}`{branch}.", worktree.path);
        }
        format!(
            " Its worktree `{}`{branch} holds {} commit(s) no remote has ({}): preserve them; never remove that worktree, reset or delete that branch.",
            worktree.path,
            worktree.unpushed.len(),
            worktree
                .unpushed
                .iter()
                .map(|sha| format!("`{sha}`"))
                .collect::<Vec<_>>()
                .join(", "),
        )
    }

    /// The single step the coordinator runs now. Agent work, never an
    /// operator question.
    pub fn render_step(&self) -> String {
        let label = match self.progress {
            WorkerProgress::Dead => "DEAD",
            _ => "STALLED",
        };
        let head = format!(
            "{label} worker (#subagentstallwatch): queue item {:?} (worker {}, generation {}) is {}: {}.{}",
            self.item,
            self.worker_id,
            self.generation,
            self.progress.as_str(),
            self.describe_evidence(),
            self.describe_unpushed(),
        );
        let step = match self.next_step() {
            StallNextStep::ContinueWorker => format!(
                " Continue that same worker now: Claude Code `SendMessage` to `{}` (another harness: its native continue of that worker), telling it to report where it is, finish the task, push what its authorization covers, and hand back its complete result; then run `{}`. Only if the harness says that worker no longer exists, run `{}`, dispatch the fresh generation the pool offers, and point the new worker at this attempt's worktree and branch (`{}`) so it continues the work instead of redoing it.",
                self.worker_id, self.refresh_command, self.release_command, self.lineage_command,
            ),
            StallNextStep::ReleaseAndRedispatch => format!(
                " It cannot be continued. Run `{}`, dispatch the fresh generation the pool offers, and tell the new worker to continue from this attempt's worktree and branch (`{}`) instead of redoing the work.",
                self.release_command, self.lineage_command,
            ),
        };
        format!("{head}{step} This is agent work: do it now, without asking the operator.")
    }

    /// Identity of this stall for de-duplicated wakes: a refresh or new
    /// transcript activity is a new stall.
    pub fn fingerprint_part(&self) -> String {
        format!(
            "s:{}:{}:{}:{}",
            self.generation,
            self.last_activity_secs,
            self.progress.as_str(),
            self.item
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue_claim::{QueueWorkerBinding, QueueWorkerFreeze, QueueWorkerParked};

    const STARTED: u64 = 10_000;

    fn running(heartbeat: Option<u64>) -> QueueClaim {
        let mut claim: QueueClaim = serde_json::from_value(serde_json::json!({
            "identity": {"kind": "free_text", "key": "do [#stall]"},
            "item_text": "do [#stall]",
            "owner": "subagent:stall",
            "generation": 2,
            "state": "running",
            "claimed_at_secs": STARTED - 5,
            "expires_at_secs": STARTED + 7_200,
        }))
        .unwrap();
        claim.worker = Some(QueueWorkerBinding {
            worker_id: "a61a34ed5b0f560fe".to_string(),
            started_at_secs: STARTED,
        });
        claim.heartbeat_at_secs = heartbeat;
        claim
    }

    /// A fixture worker that wrote its transcript, then went silent.
    fn silent_transcript(modified: u64) -> WorkerTranscript {
        WorkerTranscript {
            path: "/h/.claude/projects/p/s/subagents/agent-a61a34ed5b0f560fe.jsonl".to_string(),
            modified_secs: modified,
            last_tool: Some("Bash".to_string()),
            pending_tool: None,
            turn_ended: false,
        }
    }

    fn activity(transcript: Option<WorkerTranscript>) -> WorkerActivity {
        WorkerActivity {
            transcript,
            ..WorkerActivity::default()
        }
    }

    fn th() -> StallThresholds {
        StallThresholds {
            idle_secs: 900,
            tool_secs: 2_700,
        }
    }

    /// `#subagentstallwatch`: a worker whose transcript keeps moving is
    /// progressing; the same worker gone silent past the idle threshold is
    /// stalled, and its next step continues that exact worker.
    #[test]
    fn a_worker_that_goes_silent_is_stalled_and_owed_a_continue() {
        let claim = running(None);
        let live = activity(Some(silent_transcript(STARTED + 600)));
        let at = STARTED + 1_000;
        let liveness = classify_worker(&claim, &live, at, th()).unwrap();
        assert_eq!(liveness.progress, WorkerProgress::Progressing);

        let at = STARTED + 600 + 900;
        let liveness = classify_worker(&claim, &live, at, th()).unwrap();
        assert_eq!(liveness.progress, WorkerProgress::Stalled);
        assert_eq!(liveness.cause, Some(StallCause::Silent));
        assert_eq!(liveness.silent_secs, 900);

        let stalled = StalledWorker::of(&claim, &live, &liveness, "tasks/doc.md").unwrap();
        assert_eq!(stalled.next_step(), StallNextStep::ContinueWorker);
        let step = stalled.render_step();
        assert!(
            step.contains("STALLED worker (#subagentstallwatch)"),
            "{step}"
        );
        assert!(
            step.contains("`SendMessage` to `a61a34ed5b0f560fe`"),
            "{step}"
        );
        assert!(
            step.contains(
                "agent-doc queue claim tasks/doc.md --item '#stall' --owner subagent:stall --refresh --generation 2"
            ),
            "{step}"
        );
        assert!(step.contains("without asking the operator"), "{step}");
        assert!(!step.contains('?'), "never an operator question: {step}");
    }

    /// The coordinator's refresh after its continue is fresh activity.
    #[test]
    fn a_refresh_after_the_continue_makes_the_worker_progressing_again() {
        let live = activity(Some(silent_transcript(STARTED + 10)));
        let at = STARTED + 5_000;
        assert_eq!(
            classify_worker(&running(None), &live, at, th())
                .unwrap()
                .progress,
            WorkerProgress::Stalled
        );
        assert_eq!(
            classify_worker(&running(Some(at - 30)), &live, at, th())
                .unwrap()
                .progress,
            WorkerProgress::Progressing
        );
    }

    /// A long build: a tool call in flight is held to the longer threshold,
    /// and live process evidence keeps it progressing however long it is
    /// silent.
    #[test]
    fn a_long_build_in_flight_is_not_stalled() {
        let claim = running(None);
        let mut transcript = silent_transcript(STARTED);
        transcript.pending_tool = Some("Bash".to_string());
        let mut building = activity(Some(transcript));
        let at = STARTED + 1_800;
        assert_eq!(
            classify_worker(&claim, &building, at, th())
                .unwrap()
                .progress,
            WorkerProgress::Progressing,
            "a pending tool call waits for the tool threshold"
        );
        let at = STARTED + 2_700;
        let liveness = classify_worker(&claim, &building, at, th()).unwrap();
        assert_eq!(liveness.progress, WorkerProgress::Stalled);
        assert_eq!(
            liveness.cause,
            Some(StallCause::ToolSilent {
                tool: "Bash".to_string()
            })
        );
        building.busy = Some("build-slot holder pid 42 in /w/agent-doc".to_string());
        let at = STARTED + 50_000;
        assert_eq!(
            classify_worker(&claim, &building, at, th())
                .unwrap()
                .progress,
            WorkerProgress::Progressing,
            "a live build is progress"
        );
    }

    /// A turn that ended with no hand-back and nothing resuming it is dead,
    /// but its worker is still reachable: continue it.
    #[test]
    fn an_ended_turn_with_no_hand_back_is_dead_and_continued() {
        let claim = running(None);
        let mut transcript = silent_transcript(STARTED + 100);
        transcript.turn_ended = true;
        let ended = activity(Some(transcript));
        let liveness = classify_worker(&claim, &ended, STARTED + 1_000, th()).unwrap();
        assert_eq!(liveness.progress, WorkerProgress::Dead);
        assert_eq!(liveness.cause, Some(StallCause::TurnEnded));
        let stalled = StalledWorker::of(&claim, &ended, &liveness, "d.md").unwrap();
        assert_eq!(stalled.next_step(), StallNextStep::ContinueWorker);
        assert!(stalled.render_step().starts_with("DEAD worker"));
    }

    /// The killed-worker case (frontend #908): the coordinator process
    /// restarted, so the worker is dead and cannot be continued. The step
    /// releases and re-dispatches, and names the unpushed commits to keep.
    #[test]
    fn a_worker_whose_coordinator_ended_is_dead_and_released_with_its_commits_kept() {
        let claim = running(None);
        let killed = WorkerActivity {
            transcript: Some(silent_transcript(STARTED + 100)),
            busy: None,
            owner_ended: Some("owner process exited".to_string()),
            worktree: Some(WorkerWorktree {
                path: "/w/haiven-frontend/studio-sdk-onboarding".to_string(),
                branch: Some("feat/studio-sdk-onboarding".to_string()),
                head: Some("bc6afbec".to_string()),
                unpushed: vec![
                    "bc6afbec".to_string(),
                    "5c534621".to_string(),
                    "efb9bd24".to_string(),
                ],
            }),
        };
        // Inside the grace a final transcript flush may still land.
        let grace = classify_worker(&claim, &killed, STARTED + 150, th()).unwrap();
        assert_eq!(grace.progress, WorkerProgress::Progressing);

        let liveness = classify_worker(&claim, &killed, STARTED + 400, th()).unwrap();
        assert_eq!(liveness.progress, WorkerProgress::Dead);
        let stalled = StalledWorker::of(&claim, &killed, &liveness, "d.md").unwrap();
        assert_eq!(stalled.next_step(), StallNextStep::ReleaseAndRedispatch);
        assert_eq!(stalled.unpushed_commits().len(), 3);
        let step = stalled.render_step();
        assert!(
            step.contains("agent-doc queue release d.md --item '#stall' --generation 2 --requeue"),
            "{step}"
        );
        assert!(
            step.contains("`bc6afbec`, `5c534621`, `efb9bd24`"),
            "{step}"
        );
        assert!(step.contains("preserve them"), "{step}");
        assert!(!step.contains("SendMessage"), "{step}");
    }

    /// No transcript (a harness that exposes none, such as Grok Build or
    /// OpenCode): elapsed time alone is not evidence, so the attempt is
    /// unknown and the heartbeat reminder keeps owning it. Only the owner's
    /// ended session still makes it dead.
    #[test]
    fn without_a_transcript_only_the_owner_session_can_prove_anything() {
        let claim = running(None);
        let none = WorkerActivity::default();
        let liveness = classify_worker(&claim, &none, STARTED + 100_000, th()).unwrap();
        assert_eq!(liveness.progress, WorkerProgress::Unknown);
        assert!(StalledWorker::of(&claim, &none, &liveness, "d.md").is_none());
        let gone = WorkerActivity {
            owner_ended: Some("owner process exited".to_string()),
            ..WorkerActivity::default()
        };
        let liveness = classify_worker(&claim, &gone, STARTED + 1_000, th()).unwrap();
        assert_eq!(liveness.progress, WorkerProgress::Dead);
    }

    /// Frozen, parked, quota-blocked, report-owed, and unbound attempts have
    /// their own next steps; the watch never doubles them.
    #[test]
    fn attempts_another_path_owns_are_not_watched() {
        let silent = activity(Some(silent_transcript(STARTED)));
        let at = STARTED + 100_000;
        let mut frozen = running(None);
        frozen.frozen = Some(QueueWorkerFreeze {
            frozen_at_secs: STARTED + 1,
            reason: "wrapper exited".to_string(),
            abandoned: false,
        });
        let mut parked = running(None);
        parked.parked = Some(QueueWorkerParked {
            parked_at_secs: STARTED + 1,
            task_ids: Vec::new(),
        });
        let mut unbound = running(None);
        unbound.worker = None;
        let mut reported = running(None);
        reported.state = QueueClaimState::Reported;
        for claim in [frozen, parked, unbound, reported] {
            assert!(
                classify_worker(&claim, &silent, at, th()).is_none(),
                "{claim:#?}"
            );
        }
    }

    #[test]
    fn stall_may_be_due_reads_only_the_ledger() {
        let claims = [running(Some(STARTED + 100))];
        assert!(!stall_may_be_due(&claims, STARTED + 999, th()));
        assert!(stall_may_be_due(&claims, STARTED + 1_000, th()));
    }

    #[test]
    fn thresholds_resolve_env_over_config_over_default() {
        let none = |_: &str| None;
        assert_eq!(
            StallThresholds::resolve(None, None, none),
            StallThresholds::default()
        );
        assert_eq!(
            StallThresholds::resolve(Some(300), None, none),
            StallThresholds {
                idle_secs: 300,
                tool_secs: DEFAULT_STALL_TOOL_SECS
            }
        );
        let env = |name: &str| (name == STALL_IDLE_SECS_ENV).then(|| " 60 ".to_string());
        assert_eq!(
            StallThresholds::resolve(Some(300), Some(900), env),
            StallThresholds {
                idle_secs: 60,
                tool_secs: 900
            }
        );
    }

    #[test]
    fn thresholds_take_positive_overrides_only() {
        let base = StallThresholds::default();
        assert_eq!(base.with_overrides(Some(0), None), base);
        assert_eq!(
            base.with_overrides(Some(60), Some(120)),
            StallThresholds {
                idle_secs: 60,
                tool_secs: 120
            }
        );
    }
}
