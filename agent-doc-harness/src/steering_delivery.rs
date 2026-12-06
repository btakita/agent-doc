//! Per-harness last-mile steering delivery (`#steeringharnessparity`).
//!
//! The steering derivation, the settle gate, and the delivery policy live in
//! the binary and are shared. Only the last mile differs per harness: how a
//! BUSY agent receives steering mid-turn, how an IDLE pane is woken, and which
//! non-interactive CLI (if any) can classify an inconclusive half-typed item.
//! This table is the single answer; installers, the supervisor, the instruction
//! surfaces, and the parity test all read it.

/// How a running (busy) agent receives steering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyDelivery {
    /// A harness `PostToolUse` hook (`agent-doc hook steering-post-tool-use`)
    /// injects settled steering after every tool call and periodically
    /// re-surfaces a persistent `agent:status sync="..."` instruction.
    PostToolUseHook,
    /// No mid-turn hook: the agent polls `agent-doc steering <FILE>` between
    /// long steps, and every agent-doc command it runs (preflight, finalize,
    /// write --commit, session-check) carries unsurfaced steering in its
    /// terminal report.
    PollAndCommandBoundary,
}

/// How an idle owning pane is woken for unsurfaced steering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleDelivery {
    /// The route-owned supervisor submits the harness trigger into the owning
    /// tmux pane through the idle-queue dispatch, gated on that harness's
    /// prompt-ready detection (fail closed when readiness is unproven).
    SupervisorTrigger,
    /// No supervised pane exists to type into (an IDE-embedded agent).
    /// Steering waits for the agent's next agent-doc command.
    Unavailable { gap: &'static str },
}

/// The non-interactive CLI an optional completion classifier may use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifierCli {
    pub program: &'static str,
    /// Arguments before the prompt. The prompt is passed as the final
    /// argument (or on stdin when `prompt_on_stdin`).
    pub args: &'static [&'static str],
    /// Flag that selects a model, when the harness allows choosing one.
    pub model_flag: Option<&'static str>,
    /// The smallest/fastest model the harness documents, if verified.
    pub default_model: Option<&'static str>,
    pub prompt_on_stdin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteeringDeliveryAdapter {
    pub harness: &'static str,
    pub busy: BusyDelivery,
    pub idle: IdleDelivery,
    /// `None`: no verified non-interactive CLI; the deterministic gate only.
    pub classifier: Option<ClassifierCli>,
}

/// Every harness agent-doc supports, by canonical binary name.
pub const SUPPORTED_HARNESSES: [&str; 5] = ["claude", "codex", "opencode", "grok", "cursor"];

/// `#routesyncsteer`: every route-owned TUI accepts an explicit Run Agent Doc
/// as a follow-up for the turn already running. Passive hook/poll delivery is
/// still the fallback for edits that the operator did not explicitly send.
pub fn explicit_running_turn_send_is_composer_diff(harness: &str) -> bool {
    matches!(
        steering_delivery_adapter(harness).idle,
        IdleDelivery::SupervisorTrigger
    )
}

/// `#blockedwaitentercancels`: plain Enter cancels the blocked Grok wait.
pub fn grok_blocked_wait_enter_reason() -> &'static str {
    "#blockedwaitentercancels: Enter cancels the blocked Grok turn and workers still bound to other rows. Steering stays pending for this turn."
}

/// Whether the busy harness composer can safely accept one explicit steering
/// follow-up. Route calls this only after positive busy-turn evidence; `Busy`
/// therefore means the composer is empty, while an absent/unreadable composer
/// remains fail-closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunningTurnFollowUpComposer {
    Empty,
    /// Unsent operator text in the composer. Before injection this protects the
    /// draft; after route has proved the composer empty and injected its own
    /// text, this proves Enter did not submit the follow-up.
    Draft {
        preview: String,
    },
    Blocked {
        reason: String,
    },
    Unreadable,
}

pub fn running_turn_follow_up_composer(harness: &str, output: &str) -> RunningTurnFollowUpComposer {
    running_turn_follow_up_composer_at_cursor(harness, output, None)
}

/// Cursor-aware counterpart to [`running_turn_follow_up_composer`], for the gate
/// that decides whether route may paste into the composer.
pub fn running_turn_follow_up_composer_at_cursor(
    harness: &str,
    output: &str,
    cursor_y: Option<usize>,
) -> RunningTurnFollowUpComposer {
    let adapter = steering_delivery_adapter(harness);
    if adapter.harness == "grok" {
        return match crate::grok::follow_up_composer(output) {
            crate::grok::FollowUpComposer::Empty => RunningTurnFollowUpComposer::Empty,
            crate::grok::FollowUpComposer::Draft { preview } => {
                RunningTurnFollowUpComposer::Draft {
                    preview: crate::bounded_redacted_draft_preview(&preview)
                        .unwrap_or_else(|| "<unavailable>".to_string()),
                }
            }
            crate::grok::FollowUpComposer::Unreadable => RunningTurnFollowUpComposer::Unreadable,
            // `#blockedwaitentercancels`: route and the pool already refuse
            // to paste a Blocked composer, so this Enter is never sent.
            crate::grok::FollowUpComposer::EnterCancels => RunningTurnFollowUpComposer::Blocked {
                reason: grok_blocked_wait_enter_reason().to_string(),
            },
        };
    }

    let config = crate::HarnessConfig::from_agent_name(adapter.harness);
    if let Some(reason) = config.protected_prompt_input_reason_at_cursor(output, cursor_y) {
        if matches!(
            reason.as_str(),
            "queued draft in composer" | "drafted prompt input"
        ) {
            return RunningTurnFollowUpComposer::Draft {
                preview: crate::protected_prompt_draft_preview_at_cursor(&config, output, cursor_y)
                    .unwrap_or_else(|| "<unavailable>".to_string()),
            };
        }
        return RunningTurnFollowUpComposer::Blocked { reason };
    }
    let projection = crate::project_pane_composer_at_cursor(output, &config, cursor_y);
    // `#agentpanelghostdraft`: a running turn keeps its `Busy` projection even
    // while another surface has focus, but a follow-up typed now goes to that
    // surface, not to the composer.
    if !matches!(
        projection,
        crate::PaneComposerProjection::OperatorDraft { .. }
    ) && crate::claude_composer_unfocused_at_cursor(&config, output, cursor_y)
    {
        return RunningTurnFollowUpComposer::Blocked {
            reason: crate::CLAUDE_COMPOSER_UNFOCUSED_REASON.to_string(),
        };
    }
    match projection {
        crate::PaneComposerProjection::ReadyEmpty { .. } | crate::PaneComposerProjection::Busy => {
            RunningTurnFollowUpComposer::Empty
        }
        crate::PaneComposerProjection::OperatorDraft { preview } => {
            RunningTurnFollowUpComposer::Draft {
                preview: crate::bounded_redacted_draft_preview(&preview)
                    .unwrap_or_else(|| "<unavailable>".to_string()),
            }
        }
        crate::PaneComposerProjection::AgentAddressed { target } => {
            RunningTurnFollowUpComposer::Blocked {
                reason: format!("the composer is addressed to subagent {target:?}"),
            }
        }
        crate::PaneComposerProjection::Absent => RunningTurnFollowUpComposer::Unreadable,
    }
}

/// The delivery adapter for `harness` (any spelling `normalize_harness_name`
/// or `HarnessConfig::from_agent_name` accepts). Unknown names fall back to
/// the Claude Code adapter, matching `HarnessConfig::from_agent_name`.
pub fn steering_delivery_adapter(harness: &str) -> SteeringDeliveryAdapter {
    let name = harness.trim().to_ascii_lowercase();
    match name.as_str() {
        "codex" => SteeringDeliveryAdapter {
            harness: "codex",
            busy: BusyDelivery::PostToolUseHook,
            idle: IdleDelivery::SupervisorTrigger,
            // `codex exec` is Codex's non-interactive mode; `--ephemeral`
            // keeps the probe out of session history, `-s read-only` gives it
            // no write access. No small model name is verified for this
            // install, so the configured Codex default model is used unless
            // `.agent-doc/config.toml` names one.
            classifier: Some(ClassifierCli {
                program: "codex",
                args: &[
                    "exec",
                    "--ephemeral",
                    "--skip-git-repo-check",
                    "-s",
                    "read-only",
                ],
                model_flag: Some("-m"),
                default_model: None,
                prompt_on_stdin: false,
            }),
        },
        "opencode" | "open-code" | "open_code" => SteeringDeliveryAdapter {
            harness: "opencode",
            busy: BusyDelivery::PollAndCommandBoundary,
            idle: IdleDelivery::SupervisorTrigger,
            // `opencode run [message..]`; `--pure` skips external plugins.
            // Its `-m` takes `provider/model`; no default is assumed.
            classifier: Some(ClassifierCli {
                program: "opencode",
                args: &["run", "--pure"],
                model_flag: Some("-m"),
                default_model: None,
                prompt_on_stdin: false,
            }),
        },
        "grok" | "grok-build" => SteeringDeliveryAdapter {
            harness: "grok",
            // Grok Build lifecycle hooks are notifications: stdout cannot
            // inject context into the running turn. Explicit Run Agent Doc
            // uses the shared composer follow-up (`#routesyncsteer`); passive
            // delivery stays a poll.
            busy: BusyDelivery::PollAndCommandBoundary,
            idle: IdleDelivery::SupervisorTrigger,
            // `grok -p <PROMPT>` is its single-turn headless mode.
            classifier: Some(ClassifierCli {
                program: "grok",
                args: &["-p"],
                model_flag: Some("-m"),
                default_model: None,
                prompt_on_stdin: false,
            }),
        },
        "cursor" | "cursor-agent" => SteeringDeliveryAdapter {
            harness: "cursor",
            busy: BusyDelivery::PollAndCommandBoundary,
            idle: IdleDelivery::Unavailable {
                gap: "Cursor runs inside the IDE, not in a route-owned tmux pane, so the \
                      supervisor has no composer to submit a wake into",
            },
            // No Cursor CLI is part of agent-doc's harness integration.
            classifier: None,
        },
        _ => SteeringDeliveryAdapter {
            harness: "claude",
            busy: BusyDelivery::PostToolUseHook,
            idle: IdleDelivery::SupervisorTrigger,
            // `claude -p` prints and exits; `--tools ""` disables every tool,
            // `--no-session-persistence` keeps the probe out of `--continue`.
            classifier: Some(ClassifierCli {
                program: "claude",
                args: &["-p", "--tools", "", "--no-session-persistence"],
                model_flag: Some("--model"),
                default_model: Some("haiku"),
                prompt_on_stdin: false,
            }),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parity: every supported harness has a busy AND an idle adapter, and a
    /// missing idle capability is a named gap rather than a silent skip.
    #[test]
    fn every_supported_harness_has_a_steering_delivery_adapter() {
        for harness in SUPPORTED_HARNESSES {
            let adapter = steering_delivery_adapter(harness);
            assert_eq!(adapter.harness, harness, "{harness} resolves to itself");
            if let IdleDelivery::Unavailable { gap } = adapter.idle {
                assert!(!gap.trim().is_empty(), "{harness} names its idle gap");
            }
        }
    }

    #[test]
    fn every_supervised_tui_types_an_explicit_send_into_the_running_composer() {
        for harness in ["claude", "codex", "opencode", "grok", "grok-build"] {
            assert!(
                explicit_running_turn_send_is_composer_diff(harness),
                "{harness}"
            );
        }
        assert!(!explicit_running_turn_send_is_composer_diff("cursor"));
    }

    #[test]
    fn busy_follow_up_composer_is_harness_neutral_and_draft_safe() {
        assert_eq!(
            running_turn_follow_up_composer(
                "claude",
                "✶ Generating… (3s · esc to interrupt)\n❯\n  Opus 4.8 ctx:40% ~/work/btakita/agent-loop main brian@host\n  ⏵⏵ bypass permissions on · 1 shell",
            ),
            RunningTurnFollowUpComposer::Empty
        );
        assert_eq!(
            running_turn_follow_up_composer(
                "codex",
                "• Waiting for background terminal (18m 36s • esc to interrupt)\n\n›\n29% context left",
            ),
            RunningTurnFollowUpComposer::Empty
        );
        assert_eq!(
            running_turn_follow_up_composer(
                "opencode",
                "Working (21s - esc to interrupt)\nctrl+p commands\n50% context",
            ),
            RunningTurnFollowUpComposer::Empty
        );
        let codex_draft = "• Working (1m 34s • esc to interrupt)\n\n›\ntab to queue message\ngpt-5.4 high · ~/work/btakita/agent-loop · Context 54% used";
        assert!(matches!(
            running_turn_follow_up_composer("codex", codex_draft),
            RunningTurnFollowUpComposer::Draft { .. }
        ));
        assert_eq!(
            running_turn_follow_up_composer("codex", "no recognizable composer"),
            RunningTurnFollowUpComposer::Unreadable
        );
    }

    /// `#blockedwaitentercancels`: Grok's blocked-wait status says Enter
    /// cancels that turn. An empty composer beside that line is not a safe
    /// follow-up, even when the footer still shows a busy cue.
    #[test]
    fn grok_blocked_wait_enter_is_not_an_empty_follow_up() {
        let blocked = concat!(
            "1 command still running · send a message to interrupt\n",
            "╭────────────────────────╮\n",
            "│ ❯                      │\n",
            "╰──── Grok 4.6 (high) ───╯\n",
            "Shift+Tab:mode  │  Ctrl+c:cancel │ Ctrl+x:shortcuts\n",
        );
        match running_turn_follow_up_composer("grok", blocked) {
            RunningTurnFollowUpComposer::Blocked { reason } => {
                assert!(reason.contains("#blockedwaitentercancels"), "{reason}");
            }
            other => panic!("blocked-wait Enter must not submit, got {other:?}"),
        }

        let stop_hint = concat!(
            "agent idle ~ waiting on your edit [stop]\n",
            "send a message to interrupt\n",
            "╭────────────────────────╮\n",
            "│ ❯                      │\n",
            "╰──── Grok 4.6 (high) ───╯\n",
            "Shift+Tab:mode  │  Ctrl+x:shortcuts\n",
        );
        match running_turn_follow_up_composer("grok", stop_hint) {
            RunningTurnFollowUpComposer::Blocked { reason } => {
                assert!(reason.contains("#blockedwaitentercancels"), "{reason}");
            }
            other => panic!("[stop] plus the interrupt hint must not submit, got {other:?}"),
        }
    }

    /// The same busy footer without the interrupt hint still accepts a follow-up.
    #[test]
    fn grok_busy_footer_without_the_interrupt_hint_stays_an_empty_follow_up() {
        let busy = concat!(
            "╭────────────────────────╮\n",
            "│ ❯                      │\n",
            "╰──── Grok 4.6 (high) ───╯\n",
            "Shift+Tab:mode  │  Ctrl+c:cancel │ Ctrl+x:shortcuts\n",
        );
        assert_eq!(
            running_turn_follow_up_composer("grok", busy),
            RunningTurnFollowUpComposer::Empty
        );
    }

    #[test]
    fn every_supervised_tui_distinguishes_an_unsubmitted_multiline_draft() {
        let cases = [
            (
                "claude",
                "✶ Generating… (3s · esc to interrupt)\n────────────────────────\n❯ first page of steering continuing through the second page\n────────────────────────\n  Opus 4.8 ctx:40% ~/work/repo main user@host\n  ⏵⏵ bypass permissions on",
            ),
            (
                "codex",
                "• Working (1m 34s • esc to interrupt)\n\n› first page of steering\n  second page\ntab to queue message\ngpt-5.4 high · Context 54% used",
            ),
            (
                "opencode",
                "Working (21s - esc to interrupt)\n┃ first page of steering\n┃ second page\n┃\n┃ Build · GLM-5.1\n╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀\ntab agents  ctrl+p commands\n~/work/repo  esc interrupt  26.6K (13%)  ctrl+p commands  OpenCode 1.15.13",
            ),
            (
                "grok-build",
                "Waiting for response… 1.0s [stop]\n╭────────────────────────╮\n│ ❯ first page of steering │\n│ second page              │\n╰──── Grok 4.7 (high) ────╯\nTab/→:accept suggestion  │  Shift+Tab:mode  │  Ctrl+x:shortcuts",
            ),
        ];
        for (harness, capture) in cases {
            assert!(
                matches!(
                    running_turn_follow_up_composer(harness, capture),
                    RunningTurnFollowUpComposer::Draft { .. }
                ),
                "{harness}"
            );
        }
    }

    /// `#routesyncsteer`: a refusal that asks for operator proof must retain a
    /// safe proof, including for Grok's dedicated boxed-composer projection.
    #[test]
    fn running_turn_draft_proof_is_redacted_and_bounded() {
        let secret = format!("sk-proj-{}", "a".repeat(32));
        let draft = format!("keep OPENAI_API_KEY={secret} {}", "continued ".repeat(40));
        let capture = format!(
            "Waiting for response… 1.0s [stop]\n╭────────────────────────╮\n│ ❯ {draft} │\n╰──── Grok 4.7 (high) ────╯\nCtrl+c:cancel │ Ctrl+x:shortcuts"
        );
        let RunningTurnFollowUpComposer::Draft { preview } =
            running_turn_follow_up_composer("grok", &capture)
        else {
            panic!("Grok draft was not retained");
        };
        assert!(preview.contains("OPENAI_API_KEY=[REDACTED]"), "{preview}");
        assert!(!preview.contains("sk-proj-"), "{preview}");
        assert!(preview.ends_with("..."), "{preview}");
        assert!(preview.chars().count() <= 163, "{preview}");
    }

    #[test]
    fn hook_harnesses_match_the_installed_post_tool_use_hooks() {
        assert_eq!(
            steering_delivery_adapter("claude").busy,
            BusyDelivery::PostToolUseHook
        );
        assert_eq!(
            steering_delivery_adapter("codex").busy,
            BusyDelivery::PostToolUseHook
        );
        for harness in ["opencode", "grok", "cursor"] {
            assert_eq!(
                steering_delivery_adapter(harness).busy,
                BusyDelivery::PollAndCommandBoundary,
                "{harness}"
            );
        }
    }

    #[test]
    fn supervised_tui_harnesses_wake_through_the_supervisor() {
        for harness in ["claude", "codex", "opencode", "grok", "grok-build"] {
            assert_eq!(
                steering_delivery_adapter(harness).idle,
                IdleDelivery::SupervisorTrigger,
                "{harness}"
            );
            assert!(crate::HarnessConfig::from_agent_name(harness).is_tui_harness());
        }
    }
}
