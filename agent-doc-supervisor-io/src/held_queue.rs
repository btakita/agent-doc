//! Press Enter once when a busy pane is holding queued steering through a wait.
//!
//! The decision is [`agent_doc_harness::held_queue::held_queue_enter_release`].
//! This module only sends the key, and only to the pane the caller names.
//! Callers keep the cooldown so a 500ms poll cannot repeat Enter inside the
//! second Grok ignores after a send-now.

use std::time::{Duration, Instant};

use agent_doc_tmux_commands::TmuxCommand;
use agent_doc_tmux_io::{TmuxCommandRunner, TmuxIoError};

/// Grok drops a second Enter for about a second after send-now. Stay past that.
pub const HELD_QUEUE_ENTER_COOLDOWN: Duration = Duration::from_millis(1_500);

pub fn held_queue_enter_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|last| now.saturating_duration_since(last) >= HELD_QUEUE_ENTER_COOLDOWN)
}

/// Send one Enter when `capture` is a held-queue wait. `Ok(None)` sends nothing.
pub fn release_held_queue_enter(
    runner: &(impl TmuxCommandRunner + ?Sized),
    pane: &str,
    harness: &str,
    capture: &str,
) -> Result<Option<&'static str>, TmuxIoError> {
    let Some(reason) = agent_doc_harness::held_queue::held_queue_enter_release(harness, capture)
    else {
        return Ok(None);
    };
    agent_doc_tmux_io::send_key(runner, pane, "Enter")?;
    Ok(Some(reason))
}

/// True when `command` is the single Enter this release is allowed to send.
pub fn is_held_queue_enter(command: &TmuxCommand, pane: &str) -> bool {
    command.args() == ["send-keys", "-t", pane, "Enter"]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordingRunner {
        commands: Mutex<Vec<Vec<String>>>,
    }

    impl TmuxCommandRunner for RecordingRunner {
        fn run(&self, command: &TmuxCommand) -> Result<String, TmuxIoError> {
            self.commands
                .lock()
                .expect("recording")
                .push(command.args().to_vec());
            Ok(String::new())
        }
    }

    fn grok_waiting_for_subagents() -> String {
        "\
Waiting for 2 subagents
╭────────────────────────╮
│ ❯                      │
╰──── Grok 4.7 (high) ───╯
2 queued, Enter to send now
"
        .to_string()
    }

    #[test]
    fn enter_is_sent_once_for_a_grok_subagent_wait_that_holds_the_queue() {
        let runner = RecordingRunner {
            commands: Mutex::new(Vec::new()),
        };
        let reason =
            release_held_queue_enter(&runner, "%7", "grok", &grok_waiting_for_subagents()).unwrap();
        assert_eq!(
            reason,
            Some(agent_doc_harness::held_queue::GROK_HELD_QUEUE_ENTER_REASON)
        );
        let commands = runner.commands.lock().expect("recording");
        assert_eq!(commands.len(), 1, "{commands:?}");
        assert!(is_held_queue_enter(
            &TmuxCommand::new(commands[0].iter().map(String::as_str)),
            "%7"
        ));
    }

    #[test]
    fn a_wait_with_nothing_queued_sends_no_key() {
        let runner = RecordingRunner {
            commands: Mutex::new(Vec::new()),
        };
        let capture = "\
Waiting for 2 subagents
╭────────────────────────╮
│ ❯                      │
╰──── Grok 4.7 (high) ───╯
Ctrl+c:cancel │ Ctrl+x:shortcuts
";
        assert_eq!(
            release_held_queue_enter(&runner, "%7", "grok", capture).unwrap(),
            None
        );
        assert!(runner.commands.lock().expect("recording").is_empty());
    }

    #[test]
    fn cooldown_spaces_repeated_releases() {
        let start = Instant::now();
        assert!(held_queue_enter_due(None, start));
        assert!(!held_queue_enter_due(Some(start), start));
        assert!(held_queue_enter_due(
            Some(start),
            start + HELD_QUEUE_ENTER_COOLDOWN
        ));
    }
}
