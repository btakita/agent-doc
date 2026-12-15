//! Release queued steering that a harness is holding through a blocked wait.
//!
//! Grok's default follow-up behavior queues a prompt and then holds it while
//! the turn is blocked on a subagent or background task. The status line is
//! `Waiting for N subagents` (or `N queued, Enter to send now`). Plain Enter
//! on the empty composer sends the top queued prompt now. The same hold shows
//! up on other TUIs as a wait line plus an `Enter to send` queue hint.
//!
//! Enter is not pressed for a draft, an unreadable composer, or an
//! operator-owned modal. A wait with nothing queued is not a release: Enter
//! there would only cancel the workers the turn is blocked on.

use agent_doc_turn_executor_tmux::prompt::strip_ansi;

const RECENT_LINES: usize = 12;
const FOOTER_LINES: usize = 8;
const MAX_STATUS_CHARS: usize = 160;

pub const GROK_HELD_QUEUE_ENTER_REASON: &str =
    "grok wait is holding queued prompts; Enter sends the top one now";
pub const CLAUDE_HELD_QUEUE_ENTER_REASON: &str =
    "claude wait is holding queued steering; Enter sends it now";
pub const CODEX_HELD_QUEUE_ENTER_REASON: &str =
    "codex wait is holding queued steering; Enter sends it now";
pub const OPENCODE_HELD_QUEUE_ENTER_REASON: &str =
    "opencode wait is holding queued steering; Enter sends it now";

/// One Enter on the empty composer releases the top held prompt.
/// `None` when this capture is not that stall.
pub fn held_queue_enter_release(harness: &str, capture: &str) -> Option<&'static str> {
    let canonical = canonical_harness(harness)?;
    let lines = non_empty_lines(capture);
    let recent = tail(&lines, RECENT_LINES);
    let footer = tail(&lines, FOOTER_LINES);
    if recent.iter().any(|line| operator_owned_modal(line)) {
        return None;
    }
    if !recent.iter().any(|line| blocked_wait_line(line)) {
        return None;
    }
    if !footer.iter().any(|line| enter_sends_queued_line(line)) {
        return None;
    }
    if !composer_accepts_queue_release(canonical, capture) {
        return None;
    }
    Some(match canonical {
        "grok" => GROK_HELD_QUEUE_ENTER_REASON,
        "claude" => CLAUDE_HELD_QUEUE_ENTER_REASON,
        "codex" => CODEX_HELD_QUEUE_ENTER_REASON,
        "opencode" => OPENCODE_HELD_QUEUE_ENTER_REASON,
        _ => return None,
    })
}

/// Grok status that means the turn is blocked on subagents or background
/// tasks, whether or not a prompt is queued. Used as a busy cue so a fresh
/// trigger is not typed into the wait.
pub fn grok_capture_shows_subagent_wait(capture: &str) -> bool {
    let lines = non_empty_lines(capture);
    tail(&lines, RECENT_LINES)
        .iter()
        .any(|line| grok_wait_line(line))
}

fn canonical_harness(harness: &str) -> Option<&'static str> {
    match harness.trim().to_ascii_lowercase().as_str() {
        "grok" | "grok-build" => Some("grok"),
        "claude" | "claude-code" => Some("claude"),
        "codex" => Some("codex"),
        "opencode" | "open-code" | "open_code" => Some("opencode"),
        _ => None,
    }
}

fn non_empty_lines(capture: &str) -> Vec<String> {
    capture
        .lines()
        .map(strip_ansi)
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

fn tail(lines: &[String], count: usize) -> &[String] {
    let start = lines.len().saturating_sub(count);
    &lines[start..]
}

fn grok_wait_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.chars().count() > MAX_STATUS_CHARS {
        return false;
    }
    if lower.contains("send a message to interrupt") {
        return true;
    }
    if lower.contains("waiting for") && lower.contains("subagent") {
        return true;
    }
    if lower.contains("subagent") && lower.contains("still running") {
        return true;
    }
    lower.contains("waiting for") && lower.contains("task") && lower.contains("finish")
}

fn blocked_wait_line(line: &str) -> bool {
    if grok_wait_line(line) {
        return true;
    }
    let lower = line.to_ascii_lowercase();
    if lower.chars().count() > MAX_STATUS_CHARS {
        return false;
    }
    if lower.contains("waiting for background terminal") {
        return true;
    }
    super::is_claude_background_task_row(line)
}

/// The footer hint that says Enter submits a queued prompt instead of leaving
/// it held. Restart, review, and warning confirms are different Enters.
fn enter_sends_queued_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.contains("review and send")
        || lower.contains("send it anyway")
        || lower.contains("press enter to restart")
        || lower.contains("press enter again to restart")
    {
        return false;
    }
    lower.contains("enter to send") && lower.contains("queue")
}

fn operator_owned_modal(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("do you trust the contents of this directory")
        || lower.contains("press enter to review and send")
        || lower.contains("waiting for authorization")
        || lower.contains("waiting for approval")
        || lower.contains("waiting for plan approval")
        || lower.contains("sign in to grok")
        || lower.contains("update available")
}

fn composer_accepts_queue_release(harness: &str, capture: &str) -> bool {
    if harness == "grok" {
        // `EnterCancels` is the empty box under `send a message to interrupt`.
        // A draft stays protected. An idle ready footer is not this stall:
        // the queue hint is not idle chrome, so a real hold is `Absent` or
        // `Busy`, and `EnterCancels` covers the interrupt hint.
        return matches!(
            crate::grok::follow_up_composer(capture),
            crate::grok::FollowUpComposer::Empty | crate::grok::FollowUpComposer::EnterCancels
        ) && !matches!(
            crate::grok::project(capture),
            crate::PaneComposerProjection::ReadyEmpty { .. }
        );
    }
    matches!(
        crate::steering_delivery::running_turn_follow_up_composer(harness, capture),
        crate::steering_delivery::RunningTurnFollowUpComposer::Empty
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grok_hold(status: &str, draft: &str) -> String {
        format!(
            "{status}\n╭────────────────────────╮\n│ ❯ {draft} │\n╰──── Grok 4.7 (high) ───╯\n2 queued, Enter to send now\n"
        )
    }

    #[test]
    fn grok_waiting_for_subagents_with_a_queued_prompt_releases_on_enter() {
        let capture = grok_hold("Waiting for 2 subagents", "");
        assert_eq!(
            held_queue_enter_release("grok", &capture),
            Some(GROK_HELD_QUEUE_ENTER_REASON)
        );
        assert_eq!(
            held_queue_enter_release("grok-build", &capture),
            Some(GROK_HELD_QUEUE_ENTER_REASON)
        );
        assert!(grok_capture_shows_subagent_wait(&capture));
    }

    #[test]
    fn grok_interrupt_hint_with_a_queued_prompt_releases_on_enter() {
        let capture = grok_hold(
            "◎  1 subagent still running · send a message to interrupt",
            "",
        );
        assert_eq!(
            held_queue_enter_release("grok", &capture),
            Some(GROK_HELD_QUEUE_ENTER_REASON)
        );
    }

    #[test]
    fn grok_wait_without_a_queued_prompt_does_not_press_enter() {
        let capture = "Waiting for 2 subagents\n╭────────────────────────╮\n│ ❯  │\n╰──── Grok 4.7 (high) ───╯\nCtrl+c:cancel │ Ctrl+x:shortcuts\n";
        assert_eq!(held_queue_enter_release("grok", capture), None);
        assert!(grok_capture_shows_subagent_wait(capture));
    }

    /// `#blockedwaitentercancels`: the interrupt hint alone cancels workers.
    /// Enter is only the queue release when the footer says so.
    #[test]
    fn grok_interrupt_hint_without_a_queued_prompt_does_not_press_enter() {
        let capture = "\
◎  1 subagent still running · send a message to interrupt
╭────────────────────────╮
│ ❯                      │
╰──── Grok 4.7 (high) ───╯
Shift+Tab:mode  │  Ctrl+c:cancel │ Ctrl+x:shortcuts
";
        assert_eq!(held_queue_enter_release("grok", capture), None);
        assert_eq!(
            crate::HarnessConfig::grok()
                .dispatch_blocker_reason(capture)
                .as_deref(),
            Some("active Grok Build turn")
        );
    }

    #[test]
    fn grok_draft_under_the_interrupt_hint_is_not_submitted() {
        let capture = grok_hold(
            "◎  1 subagent still running · send a message to interrupt",
            "unfinished note",
        );
        assert_eq!(held_queue_enter_release("grok", &capture), None);
    }

    #[test]
    fn grok_queued_hint_on_an_idle_footer_does_not_press_enter() {
        let capture = "╭────────────────────────╮\n│ ❯  │\n╰──── Grok 4.7 (high) ───╯\nShift+Tab:mode  │  Ctrl+x:shortcuts\n";
        assert_eq!(held_queue_enter_release("grok", capture), None);
        assert!(!grok_capture_shows_subagent_wait(capture));
    }

    #[test]
    fn grok_draft_under_the_wait_is_not_submitted() {
        let capture = grok_hold("Waiting for subagents", "unfinished note");
        assert_eq!(held_queue_enter_release("grok", &capture), None);
    }

    #[test]
    fn grok_queue_hint_without_a_wait_is_not_a_release() {
        let capture = grok_hold("Ctrl+c:cancel │ Ctrl+x:shortcuts", "");
        assert_eq!(held_queue_enter_release("grok", &capture), None);
    }

    #[test]
    fn grok_review_modal_is_not_a_queue_release() {
        let capture = format!(
            "{}\n[Press Enter to review and send]\n",
            grok_hold("Waiting for 2 subagents", "")
        );
        assert_eq!(held_queue_enter_release("grok", &capture), None);
    }

    #[test]
    fn claude_background_wait_with_enter_to_send_releases() {
        let capture = "\
✶ Generating… (3s · esc to interrupt)
◯ general-purpose  Checking DecisionFeed.jsx  6m 10s
────────────────────────────────────────
❯
────────────────────────────────────────
Press up to edit queued messages, Enter to send them now
  Opus 4.8 ctx:40% ~/work/repo main user@host
";
        assert_eq!(
            held_queue_enter_release("claude", capture),
            Some(CLAUDE_HELD_QUEUE_ENTER_REASON)
        );
    }

    #[test]
    fn claude_generating_without_a_wait_does_not_release_the_queue() {
        let capture = "\
✶ Generating… (3s · esc to interrupt)
────────────────────────────────────────
❯
────────────────────────────────────────
Press up to edit queued messages, Enter to send them now
  Opus 4.8 ctx:40% ~/work/repo main user@host
";
        assert_eq!(held_queue_enter_release("claude", capture), None);
    }

    #[test]
    fn codex_background_wait_releases_only_when_enter_sends_the_queue() {
        let waiting = "\
• Waiting for background terminal (18m 36s • esc to interrupt)

›
29% context left
";
        assert_eq!(held_queue_enter_release("codex", waiting), None);
        let queued = "\
• Waiting for background terminal (18m 36s • esc to interrupt)

›
1 queued, Enter to send now
29% context left
";
        assert_eq!(
            held_queue_enter_release("codex", queued),
            Some(CODEX_HELD_QUEUE_ENTER_REASON)
        );
    }

    #[test]
    fn codex_draft_under_the_wait_is_not_submitted() {
        let capture = "\
• Waiting for background terminal (18m 36s • esc to interrupt)

› finish this later
tab to queue message
1 queued, Enter to send now
";
        assert_eq!(held_queue_enter_release("codex", capture), None);
    }

    #[test]
    fn opencode_task_wait_with_the_queue_hint_releases() {
        let capture = "\
Waiting for 1 task to finish
Working (21s - esc to interrupt)
1 queued, Enter to send now
ctrl+p commands
50% context
";
        assert_eq!(
            held_queue_enter_release("opencode", capture),
            Some(OPENCODE_HELD_QUEUE_ENTER_REASON)
        );
    }

    #[test]
    fn cursor_has_no_pane_to_release() {
        let capture = grok_hold("Waiting for 2 subagents", "");
        assert_eq!(held_queue_enter_release("cursor", &capture), None);
    }
}
