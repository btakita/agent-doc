//! `#subagentworkpool`: heads added while the owner turn is still running.
//!
//! A hookless harness (Grok Build) cannot inject PostToolUse stdout into the
//! turn that is already running. The pool checkpoint still computes the refill,
//! and the hook watermark advances, so the idle wake never sees the new heads.
//! They sat unclaimed until the next command the coordinator happened to run
//! (infra.md, 2026-11-10: two prompts added beside one running worker, dispatched
//! only at the following `report-complete`).
//!
//! This decision is the paste: when free slots have heads or unstarted claims,
//! and the pane capture proves the owner turn is live, hand that refill to the
//! turn already running. An idle pane is not typed into — a submit there would
//! start a second turn. A harness whose hook already injects is left alone.
//! The paste itself refuses a Grok composer whose status says Enter would
//! cancel a blocked wait (`#blockedwaitentercancels`): that Enter drops the
//! turn the worker is bound to, which is what an editor switch back onto the
//! restored pane was doing.

/// Why a running turn is not handed a pool refill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolRunningTurnFollowUpSkip {
    /// No unstarted claim and no free-slot head.
    NothingToDispatch,
    /// This exact head set was already pasted into the live turn, and it is
    /// not yet time for another offered-head nudge (`#offeredheadnudge`).
    AlreadyDelivered,
    /// The harness is compacting. The nudge waits, and the clock starts over
    /// when compaction finishes.
    CompactionInProgress,
    /// An operator pause holds every unattended injection.
    QueuePaused,
    /// `PostToolUse` injects the refill; a second paste would dispatch twice.
    HookInjects,
    /// The pane is not in a turn. Submitting would start a new one.
    TurnNotLive,
    /// Grok's blocked-wait status: Enter cancels that turn and workers still
    /// bound to other rows (`#blockedwaitentercancels`).
    EnterWouldCancel,
}

impl PoolRunningTurnFollowUpSkip {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NothingToDispatch => "nothing_to_dispatch",
            Self::AlreadyDelivered => "already_delivered",
            Self::CompactionInProgress => "compaction_in_progress",
            Self::QueuePaused => "queue_paused",
            Self::HookInjects => "hook_injects",
            Self::TurnNotLive => "turn_not_live",
            Self::EnterWouldCancel => "enter_would_cancel",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolRunningTurnFollowUpDecision {
    Skip(PoolRunningTurnFollowUpSkip),
    FollowUp,
}

/// Everything the paste decides from. `turn_live` is a pane-capture fact, not
/// the actor record: a registry `ready` flag has been wrong while the turn
/// was still running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolRunningTurnFollowUpObservation {
    pub next_heads: usize,
    pub unstarted: usize,
    pub delivered: bool,
    pub queue_paused: bool,
    pub hook_injects: bool,
    pub turn_live: bool,
    /// Pane capture shows `send a message to interrupt`. False before capture.
    pub enter_would_cancel: bool,
    /// Seconds since this fingerprint was last pasted, or, when the fingerprint
    /// changed but the dispatch heads did not, since the oldest of those heads
    /// was pasted. `None` when it has not been pasted. A legacy receipt with
    /// no clock is `Some(u64::MAX)`.
    pub secs_since_last_nudge: Option<u64>,
    /// That head's claim, brief, or start is still running, or it finished
    /// inside the dispatch grace. A nudge waits.
    pub claim_brief_or_start_in_progress: bool,
    /// The harness is compacting. A nudge waits, and the 90-second clock
    /// starts over when compaction finishes (`#offeredheadnudge`).
    pub compaction_in_progress: bool,
    /// The dispatch-head set is not the one in the last paste. A new head and
    /// a head that left (its claim started, or the row was removed) are both
    /// true. A document edit that leaves the same unclaimed heads in place is
    /// false, so that edit does not reset their 90-second clock and does not
    /// paste again inside it.
    pub unseen_head: bool,
}

/// The running turn has already been shown this exact dispatch-head set.
///
/// A matching fingerprint counts. So does a changed fingerprint whose heads
/// are the same set: a document edit must not look like a first offer. A
/// head that was added or removed is a different refill.
fn dispatch_heads_were_shown(observation: &PoolRunningTurnFollowUpObservation) -> bool {
    observation.delivered
        || (!observation.unseen_head && observation.secs_since_last_nudge.is_some())
}

/// An offered head is still unclaimed, or a claim still has no worker, and
/// the last nudge was at least [`OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS`]
/// ago. A step that is still in progress is not a nudge. Compaction is not
/// a nudge either. A document edit that does not add a dispatch head does
/// not start this window over.
pub fn offered_head_renudge_due(observation: &PoolRunningTurnFollowUpObservation) -> bool {
    dispatch_heads_were_shown(observation)
        && (observation.next_heads > 0 || observation.unstarted > 0)
        && !observation.claim_brief_or_start_in_progress
        && !observation.compaction_in_progress
        && observation.secs_since_last_nudge.is_some_and(|secs| {
            secs >= agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS
        })
}

/// Whether `current` is a different dispatch-head set than the last paste.
///
/// Length covers a head that left. A missing key covers a head that was
/// added or replaced. The same heads with a moved fingerprint are unchanged.
pub fn dispatch_head_set_changed(
    current: &[String],
    stored: &std::collections::BTreeMap<String, u64>,
) -> bool {
    current.len() != stored.len() || current.iter().any(|id| !stored.contains_key(id))
}

/// A fingerprint change whose dispatch heads were already pasted.
///
/// Quiet means do not surface and do not write a new clock. A different head
/// set is not quiet. Claim, brief, or start in progress is quiet for those
/// same heads. Compaction's own pause is the caller's.
pub fn unchanged_dispatch_heads_are_quiet(
    unseen_head: bool,
    oldest_surfaced_at_ms: u64,
    observed_at_ms: u64,
    compaction_finished_at_secs: Option<u64>,
    step_in_progress: bool,
    window_ms: u64,
) -> bool {
    if unseen_head {
        return false;
    }
    if step_in_progress {
        return true;
    }
    offered_head_resurface_is_quiet(
        true,
        observed_at_ms,
        oldest_surfaced_at_ms,
        false,
        compaction_finished_at_secs,
        window_ms,
    )
}

/// Seconds since the later of the last nudge and the end of compaction.
///
/// `u64::MAX` is a legacy receipt with no clock. A compaction that finished
/// after the receipt starts the 90-second clock at that finish.
pub fn nudge_age_after_compaction(
    secs_since_last_nudge: u64,
    now_secs: u64,
    compaction_finished_at_secs: Option<u64>,
) -> u64 {
    let Some(finished) = compaction_finished_at_secs else {
        return secs_since_last_nudge;
    };
    if secs_since_last_nudge == u64::MAX {
        return now_secs.saturating_sub(finished);
    }
    let pasted_at = now_secs.saturating_sub(secs_since_last_nudge);
    now_secs.saturating_sub(pasted_at.max(finished))
}

/// Whether a PostToolUse refill stays quiet. Compaction is quiet. After it
/// finishes, an unchanged dispatch fingerprint waits out a fresh 90 seconds
/// measured from the finish, not from the pre-compaction surface.
pub fn offered_head_resurface_is_quiet(
    dispatch_now: bool,
    observed_at_ms: u64,
    surfaced_at_ms: u64,
    compaction_in_progress: bool,
    compaction_finished_at_secs: Option<u64>,
    window_ms: u64,
) -> bool {
    if compaction_in_progress {
        return true;
    }
    let surfaced = match compaction_finished_at_secs {
        Some(finished) => surfaced_at_ms.max(finished.saturating_mul(1_000)),
        None => surfaced_at_ms,
    };
    !dispatch_now || observed_at_ms.saturating_sub(surfaced) < window_ms
}

pub fn pool_running_turn_follow_up_decision(
    observation: PoolRunningTurnFollowUpObservation,
) -> PoolRunningTurnFollowUpDecision {
    use PoolRunningTurnFollowUpDecision::Skip;
    use PoolRunningTurnFollowUpSkip::*;
    if observation.next_heads == 0 && observation.unstarted == 0 {
        return Skip(NothingToDispatch);
    }
    // Compaction is the agent doing required work. Do not paste into it.
    if observation.compaction_in_progress {
        return Skip(CompactionInProgress);
    }
    // Inside the 90-second window the first paste stands. A document edit that
    // does not add a dispatch head stands with it: the edit must not reset
    // the clock and must not paste again in place of claim-and-dispatch.
    // A later nudge still has to clear the same holds as the first paste: a
    // hook, an idle pane, and a blocked-wait Enter are not a re-prompt.
    let renudge = offered_head_renudge_due(&observation);
    if dispatch_heads_were_shown(&observation) && !renudge {
        return Skip(AlreadyDelivered);
    }
    if observation.queue_paused {
        return Skip(QueuePaused);
    }
    if observation.hook_injects {
        return Skip(HookInjects);
    }
    if !observation.turn_live {
        return Skip(TurnNotLive);
    }
    if observation.enter_would_cancel {
        return Skip(EnterWouldCancel);
    }
    PoolRunningTurnFollowUpDecision::FollowUp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live_grok(next_heads: usize) -> PoolRunningTurnFollowUpObservation {
        PoolRunningTurnFollowUpObservation {
            next_heads,
            unstarted: 0,
            delivered: false,
            queue_paused: false,
            hook_injects: false,
            turn_live: true,
            enter_would_cancel: false,
            secs_since_last_nudge: None,
            claim_brief_or_start_in_progress: false,
            compaction_in_progress: false,
            unseen_head: false,
        }
    }

    /// infra.md: one worker running, two prompts added, free slots, Grok turn
    /// still live. The refill is a follow-up, not a new turn and not silence.
    #[test]
    fn heads_added_during_a_live_hookless_turn_are_a_follow_up() {
        assert_eq!(
            pool_running_turn_follow_up_decision(live_grok(2)),
            PoolRunningTurnFollowUpDecision::FollowUp
        );
    }

    #[test]
    fn an_unstarted_claim_is_also_a_follow_up() {
        let mut observation = live_grok(0);
        observation.unstarted = 1;
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::FollowUp
        );
    }

    #[test]
    fn the_same_heads_are_not_pasted_twice_inside_the_claim_window() {
        let mut observation = live_grok(2);
        observation.delivered = true;
        observation.secs_since_last_nudge =
            Some(agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS - 1);
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::AlreadyDelivered)
        );
    }

    /// `#offeredheadnudge`: 90 seconds with no claim progress re-prompts. The
    /// 5-second idle-watch tick does not, and neither does a step that is
    /// still running. Another 90 quiet seconds nudges again.
    #[test]
    fn an_unclaimed_offer_is_nudged_again_after_ninety_seconds_of_no_progress() {
        let nudge = agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS;
        let mut observation = live_grok(2);
        observation.delivered = true;
        observation.secs_since_last_nudge = Some(5);
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::AlreadyDelivered),
            "the idle-watch interval is not the nudge"
        );
        observation.secs_since_last_nudge = Some(nudge);
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::FollowUp
        );
        observation.claim_brief_or_start_in_progress = true;
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::AlreadyDelivered),
            "claim, brief, or start still running is not interrupted"
        );
        observation.claim_brief_or_start_in_progress = false;
        observation.secs_since_last_nudge = Some(nudge);
        observation.compaction_in_progress = true;
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(
                PoolRunningTurnFollowUpSkip::CompactionInProgress
            ),
            "compaction is required work, not a stall"
        );
        observation.compaction_in_progress = false;
        observation.secs_since_last_nudge = Some(nudge_age_after_compaction(
            nudge + 180,
            1_000,
            Some(1_000 - (nudge - 1)),
        ));
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::AlreadyDelivered),
            "the clock starts at zero when compaction finishes"
        );
        observation.secs_since_last_nudge = Some(nudge);
        observation.hook_injects = true;
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::HookInjects),
            "a hook harness keeps its own 90-second resurface"
        );
    }

    #[test]
    fn an_unstarted_claim_is_nudged_again_when_start_is_not_in_progress() {
        let mut observation = live_grok(0);
        observation.unstarted = 1;
        observation.delivered = true;
        observation.secs_since_last_nudge =
            Some(agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS);
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::FollowUp
        );
        observation.claim_brief_or_start_in_progress = true;
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::AlreadyDelivered)
        );
    }

    #[test]
    fn a_hook_harness_keeps_the_post_tool_use_injection() {
        let mut observation = live_grok(2);
        observation.hook_injects = true;
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::HookInjects)
        );
    }

    #[test]
    fn an_idle_pane_is_not_given_a_second_turn() {
        let mut observation = live_grok(2);
        observation.turn_live = false;
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::TurnNotLive)
        );
    }

    /// `#blockedwaitentercancels`: a live Grok turn that is blocked waiting
    /// is not given Enter. An idle pane stays `TurnNotLive` ahead of this.
    #[test]
    fn a_blocked_wait_does_not_submit_enter() {
        let mut observation = live_grok(2);
        observation.enter_would_cancel = true;
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::EnterWouldCancel)
        );
        observation.turn_live = false;
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::TurnNotLive)
        );
    }

    #[test]
    fn compaction_holds_the_first_paste_and_the_clock_restarts_at_the_finish() {
        let mut observation = live_grok(2);
        observation.compaction_in_progress = true;
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(
                PoolRunningTurnFollowUpSkip::CompactionInProgress
            )
        );
        let now = 10_000;
        let finished = 9_950;
        // The receipt is older than the finish, so the clock starts there.
        let age = nudge_age_after_compaction(now - 8_000, now, Some(finished));
        assert_eq!(age, now - finished);
        // A nudge already recorded after the finish keeps that later age.
        assert_eq!(nudge_age_after_compaction(20, now, Some(finished)), 20);
        assert!(age < agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS);
        observation.compaction_in_progress = false;
        observation.delivered = true;
        observation.secs_since_last_nudge = Some(age);
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::AlreadyDelivered)
        );
        let window = agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS;
        let at_window = finished + window;
        observation.secs_since_last_nudge = Some(nudge_age_after_compaction(
            at_window - 8_000,
            at_window,
            Some(finished),
        ));
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::FollowUp
        );
    }

    #[test]
    fn a_post_tool_use_refill_stays_quiet_through_compaction() {
        let window =
            agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS * 1_000;
        assert!(offered_head_resurface_is_quiet(
            true, 10_000, 0, true, None, window
        ));
        let finished_ms = 50_000u64;
        assert!(
            offered_head_resurface_is_quiet(
                true,
                finished_ms + window - 1,
                0,
                false,
                Some(finished_ms / 1_000),
                window
            ),
            "compaction time does not count, and the clock starts at the finish"
        );
        assert!(!offered_head_resurface_is_quiet(
            true,
            finished_ms + window,
            0,
            false,
            Some(finished_ms / 1_000),
            window
        ));
        assert!(offered_head_resurface_is_quiet(
            false,
            finished_ms + window,
            0,
            false,
            Some(finished_ms / 1_000),
            window
        ));
    }

    /// A document edit may change the aggregate fingerprint while the same
    /// head is still unclaimed and has no worker. That edit does not paste
    /// again inside 90 seconds and does not start the clock over. A head the
    /// last paste did not contain is still immediate. Compaction and an
    /// in-progress claim, brief, or start still hold the nudge.
    #[test]
    fn a_document_edit_does_not_reset_an_unclaimed_heads_retry_clock() {
        let nudge = agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS;
        let mut observation = live_grok(1);
        observation.delivered = false;
        observation.unseen_head = false;
        observation.secs_since_last_nudge = Some(nudge - 1);
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::AlreadyDelivered),
            "the same unclaimed head stays on the clock it already had"
        );
        observation.secs_since_last_nudge = Some(nudge);
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::FollowUp,
            "90 seconds without claim and worker start retries that head"
        );
        observation.unseen_head = true;
        observation.secs_since_last_nudge = Some(1);
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::FollowUp,
            "a head the last paste did not contain is still dispatched now"
        );
        observation.unseen_head = false;
        observation.secs_since_last_nudge = Some(nudge);
        observation.claim_brief_or_start_in_progress = true;
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::AlreadyDelivered)
        );
        observation.claim_brief_or_start_in_progress = false;
        observation.compaction_in_progress = true;
        assert_eq!(
            pool_running_turn_follow_up_decision(observation),
            PoolRunningTurnFollowUpDecision::Skip(
                PoolRunningTurnFollowUpSkip::CompactionInProgress
            )
        );
        assert!(unchanged_dispatch_heads_are_quiet(
            false,
            0,
            nudge * 1_000 - 1,
            None,
            false,
            nudge * 1_000,
        ));
        assert!(!unchanged_dispatch_heads_are_quiet(
            false,
            0,
            nudge * 1_000,
            None,
            false,
            nudge * 1_000,
        ));
        assert!(!unchanged_dispatch_heads_are_quiet(
            true,
            0,
            nudge * 1_000,
            None,
            false,
            nudge * 1_000,
        ));
        assert!(unchanged_dispatch_heads_are_quiet(
            false,
            0,
            nudge * 1_000,
            None,
            true,
            nudge * 1_000,
        ));
        let mut stored = std::collections::BTreeMap::new();
        stored.insert("n:do [#a]".to_string(), 1);
        stored.insert("u:1:do [#b]".to_string(), 1);
        assert!(
            !dispatch_head_set_changed(
                &["n:do [#a]".to_string(), "u:1:do [#b]".to_string()],
                &stored
            ),
            "the same heads are not a new refill"
        );
        assert!(
            dispatch_head_set_changed(&["n:do [#a]".to_string()], &stored),
            "a head that left is a different refill"
        );
        assert!(
            dispatch_head_set_changed(
                &[
                    "n:do [#a]".to_string(),
                    "u:1:do [#b]".to_string(),
                    "n:do [#c]".to_string()
                ],
                &stored
            ),
            "a head the last paste did not contain is a different refill"
        );
    }

    #[test]
    fn a_full_pool_is_not_a_follow_up() {
        assert_eq!(
            pool_running_turn_follow_up_decision(live_grok(0)),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::NothingToDispatch)
        );
    }
}
