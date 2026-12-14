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
    /// Seconds since this fingerprint was last pasted. `None` when it has not
    /// been pasted. A legacy receipt with no clock is `Some(u64::MAX)`.
    pub secs_since_last_nudge: Option<u64>,
    /// That head's claim, brief, or start is still running, or it finished
    /// inside the dispatch grace. A nudge waits.
    pub claim_brief_or_start_in_progress: bool,
}

/// An offered head is still unclaimed, or a claim still has no worker, and
/// the last nudge was at least [`OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS`]
/// ago. A step that is still in progress is not a nudge.
pub fn offered_head_renudge_due(observation: &PoolRunningTurnFollowUpObservation) -> bool {
    observation.delivered
        && (observation.next_heads > 0 || observation.unstarted > 0)
        && !observation.claim_brief_or_start_in_progress
        && observation.secs_since_last_nudge.is_some_and(|secs| {
            secs >= agent_doc_queue::subagent_pool::OFFERED_HEAD_NO_CLAIM_PROGRESS_NUDGE_SECS
        })
}

pub fn pool_running_turn_follow_up_decision(
    observation: PoolRunningTurnFollowUpObservation,
) -> PoolRunningTurnFollowUpDecision {
    use PoolRunningTurnFollowUpDecision::Skip;
    use PoolRunningTurnFollowUpSkip::*;
    if observation.next_heads == 0 && observation.unstarted == 0 {
        return Skip(NothingToDispatch);
    }
    // Inside the 90-second window the first paste stands. A later nudge still
    // has to clear the same holds as the first paste: a hook, an idle pane,
    // and a blocked-wait Enter are not a re-prompt.
    let renudge = offered_head_renudge_due(&observation);
    if observation.delivered && !renudge {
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
    fn a_full_pool_is_not_a_follow_up() {
        assert_eq!(
            pool_running_turn_follow_up_decision(live_grok(0)),
            PoolRunningTurnFollowUpDecision::Skip(PoolRunningTurnFollowUpSkip::NothingToDispatch)
        );
    }
}
