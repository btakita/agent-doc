//! Force steering that a waiting harness is already holding (`#waitforcesteer`).
//!
//! A blocked wait keeps the harness prompt queue from running. Grok's empty
//! prompt Enter sends the top queued message now; the same key is the force
//! for every other supervised TUI. This decision never pastes. A pool refill
//! still does not paste while Enter would cancel a blocked wait
//! (`#blockedwaitentercancels`).

use crate::steering_delivery::{
    RunningTurnFollowUpComposer, explicit_running_turn_send_is_composer_diff,
    grok_blocked_wait_enter_reason, running_turn_follow_up_composer,
};

const RECENT_LINES: usize = 32;
const STATUS_LINE_MAX_CHARS: usize = 120;

/// One Enter that sends the top queued steering item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedSteeringForce {
    /// Stable name of the waiting status.
    pub waiting: &'static str,
    /// Stable name of the visible queue evidence.
    pub queued: &'static str,
    /// The queue line itself, so a shorter queue is a new force.
    pub queue_line: String,
    pub key: &'static str,
}

/// `Some` when `capture` shows a waiting state that is holding queued steering
/// and the composer can take one Enter without submitting an operator draft.
pub fn queued_steering_force(harness: &str, capture: &str) -> Option<QueuedSteeringForce> {
    if !explicit_running_turn_send_is_composer_diff(harness) {
        return None;
    }
    let recent = recent_status_lines(capture);
    if recent.iter().any(|line| line_is_protected_modal(line))
        || agent_doc_turn_executor_tmux::prompt::parse_prompt(capture).active
    {
        return None;
    }
    let waiting = recent.iter().find_map(|line| waiting_kind(line))?;
    let (queued, queue_line) = recent.iter().find_map(|line| queued_kind(line))?;
    if !composer_can_take_force_enter(harness, capture) {
        return None;
    }
    Some(QueuedSteeringForce {
        waiting,
        queued,
        queue_line,
        key: "Enter",
    })
}

fn recent_status_lines(capture: &str) -> Vec<String> {
    capture
        .lines()
        .rev()
        .take(RECENT_LINES)
        .map(crate::strip_ansi)
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty() && line.chars().count() <= STATUS_LINE_MAX_CHARS)
        .map(|line| line.to_ascii_lowercase())
        .collect()
}

fn line_is_protected_modal(line: &str) -> bool {
    const MODALS: &[&str] = &[
        "do you trust",
        "yes, proceed",
        "no, quit",
        "waiting for approval",
        "waiting for plan approval",
        "waiting for authorization",
        "waiting for login",
        "waiting for auth",
    ];
    MODALS.iter().any(|modal| line.contains(modal))
}

fn waiting_kind(line: &str) -> Option<&'static str> {
    if line.contains("waiting for the agent doc queue action")
        || (line.contains("agent doc queue") && line.contains("waiting"))
    {
        return Some("agent_doc_queue_action");
    }
    if line.contains("waiting for the ") && line.contains(" action") {
        return Some("tool_action");
    }
    if line.contains("send a message to interrupt") {
        return Some("blocked_wait");
    }
    if line.contains("waiting for subagent") {
        return Some("waiting_for_subagents");
    }
    if line.contains("waiting on task") {
        return Some("waiting_on_tasks");
    }
    if line.contains("waiting for background") {
        return Some("waiting_for_background");
    }
    if line.contains("waiting for the agent to accept") {
        return Some("waiting_for_prompt_ack");
    }
    None
}

fn queued_kind(line: &str) -> Option<(&'static str, String)> {
    let kind = if line.contains("enter to send now") {
        "enter_to_send_now"
    } else if line.contains("press up to edit queued messages") {
        "queued_messages"
    } else if contains_phrase(line, "queued prompt") {
        "queued_prompt"
    } else if contains_phrase(line, "queued message") {
        "queued_message"
    } else if contains_phrase(line, "prompts queued") {
        "prompts_queued"
    } else if has_queued_count(line) {
        "queued_count"
    } else {
        return None;
    };
    Some((kind, line.to_string()))
}

fn contains_phrase(line: &str, phrase: &str) -> bool {
    line.match_indices(phrase).any(|(index, _)| {
        let before_ok = index == 0 || !line.as_bytes()[index - 1].is_ascii_alphanumeric();
        let after = index + phrase.len();
        let after_ok = after >= line.len() || !line.as_bytes()[after].is_ascii_alphanumeric();
        before_ok && after_ok
    })
}

fn has_queued_count(line: &str) -> bool {
    let mut words = line.split_whitespace();
    while let Some(word) = words.next() {
        if word.chars().all(|ch| ch.is_ascii_digit())
            && words
                .clone()
                .next()
                .is_some_and(|next| next == "queued" || next.starts_with("queued"))
        {
            return true;
        }
    }
    false
}

fn composer_can_take_force_enter(harness: &str, capture: &str) -> bool {
    match running_turn_follow_up_composer(harness, capture) {
        RunningTurnFollowUpComposer::Empty => true,
        RunningTurnFollowUpComposer::Blocked { reason }
            if reason == grok_blocked_wait_enter_reason() =>
        {
            true
        }
        RunningTurnFollowUpComposer::Draft { .. }
        | RunningTurnFollowUpComposer::Blocked { .. }
        | RunningTurnFollowUpComposer::Unreadable => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROK_BOX: &str = "\
╭────────────────────────╮
│ ❯                      │
╰──── Grok 4.6 (high) ───╯
Ctrl+c:cancel │ Ctrl+x:shortcuts
";

    fn grok_wait(status: &str, footer: &str) -> String {
        format!("{status}\n{GROK_BOX}{footer}\n")
    }

    #[test]
    fn agent_doc_queue_action_wait_forces_a_visible_grok_queue() {
        let capture = grok_wait(
            "Waiting for the Agent Doc Queue action",
            "queued, Enter to send now",
        );
        let force = queued_steering_force("grok", &capture).expect("force");
        assert_eq!(force.waiting, "agent_doc_queue_action");
        assert_eq!(force.queued, "enter_to_send_now");
        assert_eq!(force.key, "Enter");
    }

    #[test]
    fn the_same_wait_forces_every_supervised_harness_that_shows_a_queue() {
        let claude = "\
• Waiting for background terminal (18m 36s • esc to interrupt)
❯ Press up to edit queued messages
";
        let codex = "\
• Waiting for background terminal (18m 36s • esc to interrupt)
›
2 queued
";
        let opencode = "\
Waiting for background terminal
esc to interrupt
1 queued prompt
";
        for (harness, capture) in [("claude", claude), ("codex", codex), ("opencode", opencode)] {
            let force = queued_steering_force(harness, capture)
                .unwrap_or_else(|| panic!("{harness} should force queued steering"));
            assert_eq!(force.key, "Enter", "{harness}");
            assert_eq!(force.waiting, "waiting_for_background", "{harness}");
        }
        assert!(queued_steering_force("cursor", claude).is_none());
    }

    #[test]
    fn a_blocked_wait_with_a_queue_is_forced_and_a_generating_turn_is_not() {
        let blocked = grok_wait(
            "◎  1 subagent still running · send a message to interrupt",
            "Queued · Enter to send now",
        );
        assert_eq!(
            queued_steering_force("grok", &blocked)
                .expect("blocked wait")
                .waiting,
            "blocked_wait"
        );
        let generating = grok_wait(
            "Waiting for response… 1.0s [stop]",
            "Queued · Enter to send now",
        );
        assert!(queued_steering_force("grok", &generating).is_none());
    }

    #[test]
    fn a_wait_with_nothing_queued_or_a_draft_or_a_modal_sends_nothing() {
        assert!(
            queued_steering_force(
                "grok",
                &grok_wait("Waiting for the Agent Doc Queue action", "Shift+Tab:mode"),
            )
            .is_none()
        );
        let draft = grok_wait(
            "Waiting for the Agent Doc Queue action",
            "queued, Enter to send now",
        )
        .replace("│ ❯ ", "│ ❯ unfinished note ");
        assert!(queued_steering_force("grok", &draft).is_none());
        let trust = format!(
            "Do you trust the contents of this directory?\nYes, proceed\nNo, quit\n{}",
            grok_wait(
                "Waiting for the Agent Doc Queue action",
                "queued, Enter to send now",
            )
        );
        assert!(queued_steering_force("grok", &trust).is_none());
        let approval = "\
Would you like to run this command?
❯ 1. Yes
  2. No
Enter to confirm · esc to cancel
Waiting for the Agent Doc Queue action
queued, Enter to send now
";
        assert!(queued_steering_force("codex", approval).is_none());
    }

    #[test]
    fn a_tool_action_wait_and_a_subagent_wait_are_waiting_states() {
        let tool = grok_wait("Waiting for the Bash action", "1 queued");
        assert_eq!(
            queued_steering_force("grok-build", &tool)
                .expect("tool")
                .waiting,
            "tool_action"
        );
        let subagents = grok_wait("Waiting for subagents", "2 queued prompts");
        assert_eq!(
            queued_steering_force("grok", &subagents)
                .expect("subagents")
                .waiting,
            "waiting_for_subagents"
        );
    }

    #[test]
    fn a_long_transcript_sentence_is_not_a_status_line() {
        let prose = format!(
            "This grok session was stuck on the Waiting for the Agent Doc Queue action, which blocked the steering items in the Grok queue.\n{GROK_BOX}queued, Enter to send now\n"
        );
        assert!(queued_steering_force("grok", &prose).is_none());
    }
}
