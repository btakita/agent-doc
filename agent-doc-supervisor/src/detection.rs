//! Pure supervisor terminal/detection policy.
//!
//! Callers provide already-collected output and primitive supervisor facts.
//! This module does not capture panes, read shared buffers, lock actor state,
//! mutate latch state, or dispatch work.

use agent_doc_harness::{HarnessConfig, PaneComposerProjection, project_pane_composer};
use lazily::ReadinessCore;

use crate::idle_reconcile::recoverable_ready_busy_blocker_reason;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleQueuePromptVisibility {
    Visible,
    Hidden,
    NeedsLivePaneDispatchReady,
    /// The supervisor's own screen shows an occupied composer. That screen has
    /// no cursor and is rebuilt from the child's output alone, so it can keep a
    /// row the pane no longer shows (a focused agents-panel row, a frame drawn
    /// before a re-exec). Only a live read of the owned pane at its cursor that
    /// projects an empty, focused composer makes it visible; without that read
    /// it stays hidden (`#agentpanelghostdraft`).
    NeedsLivePaneEmptyComposer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoTriggerPromptSource {
    CurrentChildPty,
    StableOwnedPane,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoTriggerPromptDecision {
    Dispatch(AutoTriggerPromptSource),
    CancelHelpScreen,
    Wait { live_pane_ready_ticks: u32 },
}

/// Decide whether a replacement child is ready for its one-shot document trigger.
///
/// The child-owned PTY prompt remains the primary proof. A managed tmux pane is a
/// fallback only after this child generation has emitted output, the actor has
/// independently reconciled to ready, and the pane has remained dispatch-ready
/// for a bounded number of consecutive polls. This coalesces duplicate readiness
/// signals without allowing stale pane history to trigger a newly spawned child.
pub fn auto_trigger_prompt_decision(
    current_child_prompt_visible: bool,
    current_child_output_observed: bool,
    actor_ready: bool,
    live_pane_dispatch_ready: Option<bool>,
    live_pane_ready_ticks: u32,
    required_live_pane_ready_ticks: u32,
    help_screen_visible: bool,
) -> AutoTriggerPromptDecision {
    if help_screen_visible {
        return AutoTriggerPromptDecision::CancelHelpScreen;
    }
    if current_child_prompt_visible {
        return AutoTriggerPromptDecision::Dispatch(AutoTriggerPromptSource::CurrentChildPty);
    }

    // Compose independent generation/readiness proofs through lazily's service
    // readiness primitive. All conditions are explicit so an empty probe set can
    // never accidentally authorize dispatch.
    let mut fallback_readiness = ReadinessCore::new();
    fallback_readiness.set("current_child_output", current_child_output_observed);
    fallback_readiness.set("actor_ready", actor_ready);
    fallback_readiness.set(
        "owned_pane_dispatch_ready",
        live_pane_dispatch_ready == Some(true),
    );
    let fallback_ready = fallback_readiness.ready();
    if !fallback_ready {
        return AutoTriggerPromptDecision::Wait {
            live_pane_ready_ticks: 0,
        };
    }

    let next_ticks = live_pane_ready_ticks.saturating_add(1);
    if next_ticks >= required_live_pane_ready_ticks.max(1) {
        AutoTriggerPromptDecision::Dispatch(AutoTriggerPromptSource::StableOwnedPane)
    } else {
        AutoTriggerPromptDecision::Wait {
            live_pane_ready_ticks: next_ticks,
        }
    }
}

/// Name the first fallback-readiness gate that never opened, for the
/// `no_prompt` startup-miss diagnostic (`#startupmissgates`).
///
/// [`auto_trigger_prompt_decision`]'s pane fallback requires all three of
/// `current_child_output`, `actor_ready`, and `owned_pane_dispatch_ready`.
/// When the deadline expires, the operator needs to know *which* one stayed
/// shut: they point at a dead PTY relay, a stuck actor projection, and a prompt
/// the pane detector cannot recognize respectively. Reported in gate order so
/// the earliest unmet precondition is the one named.
pub fn auto_trigger_blocking_gate(
    current_child_output_observed: bool,
    actor_ready: bool,
    live_pane_dispatch_ready: Option<bool>,
) -> &'static str {
    if !current_child_output_observed {
        return "current_child_output";
    }
    if !actor_ready {
        return "actor_ready";
    }
    match live_pane_dispatch_ready {
        None => "owned_pane_unavailable",
        Some(false) => "owned_pane_dispatch_ready",
        // All gates open: the deadline expired while coalescing consecutive
        // stable-pane ticks, not because a precondition was unmet.
        Some(true) => "none_coalescing",
    }
}

pub fn prompt_visible_requires_ready_transition(
    first_prompt_for_child: bool,
    actor_known_non_ready: bool,
) -> bool {
    first_prompt_for_child || actor_known_non_ready
}

pub fn idle_queue_prompt_visibility(
    output: &str,
    harness: &HarnessConfig,
    actor_ready: bool,
) -> IdleQueuePromptVisibility {
    if harness.dispatch_blocker_reason(output).is_some() {
        return IdleQueuePromptVisibility::Hidden;
    }
    // `#idlequeuedraftinject`: only a PROVABLY EMPTY composer is dispatchable.
    //
    // The busy cue above only covers an *active* turn. A completed-turn marker
    // (`✻ Brewed for 7m 59s`) raises no cue, so `actor_ready` used to win and
    // return `Visible` without anyone looking at the composer — and the watch
    // injected `agent-doc <FILE>` on top of the operator's own unsent text. The
    // payload then sat unsubmitted and logged `dispatch_start_unproven` on a
    // loop. `dispatch_payload_pending_in_current_input` did not catch it either:
    // that asks whether *this payload* is already pending, not whether the
    // composer is occupied at all.
    //
    // Deliberately rejects `OperatorDraft` only, NOT "anything that is not
    // `ReadyEmpty`". `Absent` is a legitimate stale/partial renderer tail that
    // carries no composer at all, and
    // `idle_queue_prompt_visibility_trusts_ready_actor_over_stale_renderer_tail`
    // pins that a ready actor still wins there — tightening this to require
    // `ReadyEmpty` stalls real drains.
    //
    // Only explicit operator steering may add and submit a prompt, so this is
    // checked before the `actor_ready` short-circuit rather than after it.
    let projection = project_pane_composer(output, harness);
    if matches!(projection, PaneComposerProjection::OperatorDraft { .. }) {
        return IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer;
    }
    // `#qflood`: the stacked-draft shape is `Absent`, not `OperatorDraft`.
    // Once several `/agent-doc <FILE>` lines pile up, the bottom-most carries no
    // `❯` glyph, so `is_prompt_line` is false and no draft is projected. The
    // watch then appended another copy and pressed Enter — which in a
    // multi-line composer inserts a newline instead of submitting, so the draft
    // grew every cycle (`dispatch_start_unproven` on a loop).
    //
    // Discriminated by composer CHROME, because a bare `Absent` must stay
    // dispatchable: a stale/partial renderer tail carries no composer at all
    // and a ready actor legitimately wins there. When the frame IS rendered
    // (rule / status / permission footer) but the body is not an empty prompt,
    // the composer is occupied and must never be injected into.
    if composer_chrome_rendered(output, harness)
        && !matches!(projection, PaneComposerProjection::ReadyEmpty { .. })
    {
        return IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer;
    }
    if actor_ready {
        return IdleQueuePromptVisibility::Visible;
    }
    if !harness.output_prompt_visible(output) {
        return IdleQueuePromptVisibility::Hidden;
    }
    IdleQueuePromptVisibility::NeedsLivePaneDispatchReady
}

/// True when the bottom of the capture shows the harness's rendered composer
/// frame (box rule, status line, permission footer).
///
/// Distinguishes "the composer is on screen and occupied" from "this capture
/// has no composer at all" — a stale or partial renderer tail, where a ready
/// actor is still trusted.
fn composer_chrome_rendered(output: &str, harness: &HarnessConfig) -> bool {
    output
        .lines()
        .rev()
        .take(8)
        .filter(|line| !line.trim().is_empty())
        .any(|line| harness.is_ignorable_output_line(line))
}

pub fn idle_queue_prompt_visible_after_live_pane_dispatch_ready(
    live_pane_dispatch_ready: Option<bool>,
) -> bool {
    live_pane_dispatch_ready.unwrap_or(true)
}

/// [`IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer`]: the screen said
/// the composer is occupied, so only a live pane read that proves it empty and
/// focused clears it. No live read keeps it hidden.
pub fn idle_queue_prompt_visible_after_live_pane_empty_composer(
    live_pane_dispatch_ready: Option<bool>,
) -> bool {
    live_pane_dispatch_ready.unwrap_or(false)
}

/// One idle-queue prompt observation: the screen classification plus the live
/// pane read it needed, if any (`#routemistookclaude`).
///
/// The drain only needs [`Self::visible`]. The skip diagnostic needs to know
/// WHY a pane was not visible, because "the screen showed a busy cue", "the
/// screen showed an occupied composer and the live pane agreed", and "the live
/// pane could not be read" are different faults with different fixes. The
/// 2026-12-06 sdk-dev.md gap could not be explained because the watch kept only
/// the boolean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleQueuePromptObservation {
    pub visibility: IdleQueuePromptVisibility,
    /// The owned-pane read a `NeedsLivePane*` classification asked for:
    /// `None` when no read was needed, `Some(None)` when the pane could not be
    /// captured, `Some(Some(ready))` otherwise.
    pub live_pane_dispatch_ready: Option<Option<bool>>,
}

impl IdleQueuePromptObservation {
    pub fn visible(self) -> bool {
        let live = self.live_pane_dispatch_ready.flatten();
        match self.visibility {
            IdleQueuePromptVisibility::Visible => true,
            IdleQueuePromptVisibility::Hidden => false,
            IdleQueuePromptVisibility::NeedsLivePaneDispatchReady => {
                idle_queue_prompt_visible_after_live_pane_dispatch_ready(live)
            }
            IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer => {
                idle_queue_prompt_visible_after_live_pane_empty_composer(live)
            }
        }
    }

    /// Stable label for the skip diagnostic. It never carries pane text, so an
    /// unchanged state yields the same label tick after tick.
    pub fn label(self) -> &'static str {
        let live = self.live_pane_dispatch_ready.flatten();
        match (self.visibility, live) {
            (IdleQueuePromptVisibility::Visible, _) => "visible",
            (IdleQueuePromptVisibility::Hidden, _) => "screen_hidden",
            (IdleQueuePromptVisibility::NeedsLivePaneDispatchReady, Some(true)) => {
                "live_pane_dispatch_ready"
            }
            (IdleQueuePromptVisibility::NeedsLivePaneDispatchReady, Some(false)) => {
                "live_pane_not_dispatch_ready"
            }
            (IdleQueuePromptVisibility::NeedsLivePaneDispatchReady, None) => {
                "live_pane_unavailable_assumed_ready"
            }
            (IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer, Some(true)) => {
                "live_pane_empty_composer"
            }
            (IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer, Some(false)) => {
                "screen_composer_occupied_live_pane_refused"
            }
            (IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer, None) => {
                "screen_composer_occupied_live_pane_unavailable"
            }
        }
    }
}

/// Why a screen classified [`IdleQueuePromptVisibility::Hidden`]: the harness
/// dispatch blocker it reported, or `no_prompt` when a non-ready actor's screen
/// showed no prompt at all. `None` for any other classification.
pub fn idle_queue_prompt_hidden_reason(
    output: &str,
    harness: &HarnessConfig,
    visibility: IdleQueuePromptVisibility,
) -> Option<String> {
    if visibility != IdleQueuePromptVisibility::Hidden {
        return None;
    }
    Some(
        harness
            .dispatch_blocker_reason(output)
            .unwrap_or_else(|| "no_prompt".to_string()),
    )
}

pub fn ready_busy_blocker_reason(output: &str, harness: &HarnessConfig) -> Option<String> {
    harness
        .dispatch_blocker_reason(output)
        .filter(|reason| recoverable_ready_busy_blocker_reason(reason))
}

pub fn help_screen_visible(output: &str, harness: &HarnessConfig) -> bool {
    harness.is_help_screen_output(output)
}

pub fn pane_dispatch_ready(content: &str, harness: &HarnessConfig) -> bool {
    agent_doc_harness::ready_prompt_candidate(content, harness).is_some()
}

pub fn pane_dispatch_ready_at_cursor(
    content: &str,
    harness: &HarnessConfig,
    cursor_y: Option<usize>,
) -> bool {
    agent_doc_harness::ready_prompt_candidate_at_cursor(content, harness, cursor_y).is_some()
}

pub fn pane_has_busy_cue(content: &str, harness: &HarnessConfig) -> bool {
    harness.has_busy_cue(content)
}

/// Stable Codex renderer text for transient model-capacity backpressure.
///
/// This is deliberately exact enough not to turn arbitrary operator prose
/// about "capacity" into a synthetic prompt, while tolerating surrounding
/// renderer chrome and ANSI sequences in a live pane capture.
pub const CODEX_MODEL_CAPACITY_MESSAGE: &str =
    "Selected model is at capacity. Please try a different model.";

/// One supervisor generation may make only this many automatic recovery
/// submissions. A provider outage must never become an unbounded prompt loop.
pub const CODEX_MODEL_CAPACITY_RECOVERY_MAX_ATTEMPTS: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexModelCapacityRecoveryDecision {
    NotApplicable,
    WaitForRenderedFrame,
    WaitForFreshError,
    Retry,
    Exhausted,
}

/// Whether the pane contains Codex's renderer-owned capacity error line.
///
/// Match a complete `■ ...` line instead of a substring: the operator prompt,
/// session document, or assistant output may legitimately quote the message while
/// discussing this recovery path.
pub fn codex_model_capacity_error_visible(content: &str) -> bool {
    let plain = agent_doc_turn_executor_tmux::prompt::strip_ansi(content);
    let expected = format!("■ {CODEX_MODEL_CAPACITY_MESSAGE}");
    let lines = plain.lines().collect::<Vec<_>>();
    lines.iter().enumerate().any(|(index, line)| {
        let first = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !first.starts_with('■') {
            return false;
        }
        lines[index..lines.len().min(index + 3)]
            .iter()
            .flat_map(|line| line.split_whitespace())
            .collect::<Vec<_>>()
            .join(" ")
            .starts_with(&expected)
    })
}

/// Decide whether the supervisor should submit a short `continue` prompt after
/// Codex rendered a terminal model-capacity error.
///
/// The exact renderer-owned error is itself the terminal-turn proof: Codex may
/// leave the actor looking busy and never render an idle composer, but its input
/// path still accepts the same queued `continue` steering an operator uses.
/// `error_armed` makes one visible error presentation authorize one submission;
/// the caller rearms only after a rendered frame proves that line disappeared.
/// `attempts` is process-local state owned by the caller, and the hard cap makes
/// repeated provider failures settle as `Exhausted` rather than prompt-looping.
pub fn codex_model_capacity_recovery_decision(
    harness_binary: &str,
    pane_content: Option<&str>,
    frame_rendered: Option<bool>,
    error_armed: bool,
    attempts: u8,
) -> CodexModelCapacityRecoveryDecision {
    if harness_binary != "codex" || !pane_content.is_some_and(codex_model_capacity_error_visible) {
        return CodexModelCapacityRecoveryDecision::NotApplicable;
    }
    if attempts >= CODEX_MODEL_CAPACITY_RECOVERY_MAX_ATTEMPTS {
        return CodexModelCapacityRecoveryDecision::Exhausted;
    }
    if frame_rendered != Some(true) {
        return CodexModelCapacityRecoveryDecision::WaitForRenderedFrame;
    }
    if !error_armed {
        return CodexModelCapacityRecoveryDecision::WaitForFreshError;
    }
    CodexModelCapacityRecoveryDecision::Retry
}

/// (`#unrenderedframestorm`) Whether a pane capture is a rendered harness frame
/// at all, and may therefore be read as evidence about the composer.
///
/// The live failure, operator-reported 2026-08-09 on
/// `src/haiven-dev/tasks/haiven-dev.md`: pane-layout churn moved pane `%20`
/// between windows, and `capture-pane` sampled it mid-render. The entire capture
/// was 22 bytes — `ESC[38;5;246m❯ ESC[39m` — a bare prompt glyph with no
/// composer box, no footer, and no scrollback.
///
/// From those 22 bytes the idle-queue drain concluded THREE wrong things at
/// once: the composer is empty (`payload_already_pending=false`), the prompt is
/// dispatch-ready (`dispatch_ready=true`), and by omission that no turn was
/// running. It injected, and 31s later sampled the same unrenderable frame and
/// injected again — eleven times, stacking eleven identical triggers into a
/// composer whose pane was in fact 19 minutes into an active turn.
///
/// A successful capture is not the same as an informative one. `capture-pane`
/// returning `Ok` only proves tmux answered, and `#idlerevisionreactive` applies
/// to a pane exactly as it does to a controller probe: "I looked and the
/// composer is empty" and "the frame I got cannot contain a composer" must stay
/// distinct.
///
/// The discriminator is the observed one and needs no chrome matching: a
/// rendered harness surface always has something besides the prompt line — a
/// composer border, a footer, a status line, or prior output. A frame whose only
/// non-empty line IS the prompt candidate answers nothing. Deliberately not
/// keyed on harness footer text, which varies per harness and per permission
/// mode and is what `#panedraftunblocker` already had to repair twice.
///
/// Deferring costs one poll interval; injecting over an active turn costs the
/// operator a wedged session, so an ambiguous frame defers.
pub fn pane_frame_answers_composer_state(content: &str) -> bool {
    content
        .lines()
        .filter(|line| {
            !agent_doc_turn_executor_tmux::prompt::strip_ansi(line)
                .trim()
                .is_empty()
        })
        .nth(1)
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::idle_reconcile::QUEUED_DRAFT_BLOCKER_REASON;

    #[test]
    fn codex_model_capacity_recovery_requires_renderer_error_and_rendered_frame() {
        let message = "error\n\x1b[31m■ Selected model is at capacity. Please try a different model.\x1b[0m\n❯ ";
        assert_eq!(
            codex_model_capacity_recovery_decision("codex", Some(message), Some(true), true, 0,),
            CodexModelCapacityRecoveryDecision::Retry
        );
        assert_eq!(
            codex_model_capacity_recovery_decision("claude", Some(message), Some(true), true, 0,),
            CodexModelCapacityRecoveryDecision::NotApplicable
        );
        assert_eq!(
            codex_model_capacity_recovery_decision(
                "codex",
                Some("Selected model has limited capacity"),
                Some(true),
                true,
                0,
            ),
            CodexModelCapacityRecoveryDecision::NotApplicable
        );
        assert_eq!(
            codex_model_capacity_recovery_decision(
                "codex",
                Some(
                    "The operator quoted: `■ Selected model is at capacity. Please try a different model.`"
                ),
                Some(true),
                true,
                0,
            ),
            CodexModelCapacityRecoveryDecision::NotApplicable
        );
        assert_eq!(
            codex_model_capacity_recovery_decision("codex", Some(message), Some(false), true, 0,),
            CodexModelCapacityRecoveryDecision::WaitForRenderedFrame
        );
        assert_eq!(
            codex_model_capacity_recovery_decision("codex", Some(message), Some(true), false, 0,),
            CodexModelCapacityRecoveryDecision::WaitForFreshError
        );
    }

    #[test]
    fn codex_model_capacity_recovery_does_not_require_idle_composer() {
        let message =
            "■ Selected model is at capacity. Please try a\n  different model.\nWorking (2m 13s)";
        assert_eq!(
            codex_model_capacity_recovery_decision("codex", Some(message), Some(true), true, 0,),
            CodexModelCapacityRecoveryDecision::Retry
        );
    }

    #[test]
    fn codex_model_capacity_recovery_is_hard_bounded() {
        let message = format!("■ {CODEX_MODEL_CAPACITY_MESSAGE}\n❯ ");
        assert_eq!(
            codex_model_capacity_recovery_decision(
                "codex",
                Some(&message),
                Some(true),
                true,
                CODEX_MODEL_CAPACITY_RECOVERY_MAX_ATTEMPTS - 1,
            ),
            CodexModelCapacityRecoveryDecision::Retry
        );
        assert_eq!(
            codex_model_capacity_recovery_decision(
                "codex",
                Some(&message),
                Some(true),
                true,
                CODEX_MODEL_CAPACITY_RECOVERY_MAX_ATTEMPTS,
            ),
            CodexModelCapacityRecoveryDecision::Exhausted
        );
    }

    #[test]
    fn prompt_visible_ready_transition_requires_first_prompt_or_non_ready_actor() {
        assert!(prompt_visible_requires_ready_transition(true, false));
        assert!(prompt_visible_requires_ready_transition(true, true));
        assert!(prompt_visible_requires_ready_transition(false, true));
        assert!(!prompt_visible_requires_ready_transition(false, false));
    }

    /// `#startupmissgates`: each unmet precondition must be named distinctly,
    /// and the reported gate must agree with the decision actually taken.
    /// `#idlequeuedraftinject`: the idle-queue watch must never inject over a
    /// composer that already holds operator text.
    ///
    /// Captured live from `tasks/haiven-dev.md` pane `%20`: a completed-turn
    /// marker (`✻ Brewed for 7m 59s`, which is past tense and so raises no busy
    /// cue) above a composer holding the operator's own `keep going`. Because
    /// `idle_queue_prompt_visibility` short-circuits on `actor_ready`, it never
    /// consulted the composer projection and reported the pane dispatchable —
    /// so the watch injected `agent-doc <FILE>` on top of that text, which then
    /// sat unsubmitted and logged `dispatch_start_unproven` every cycle.
    ///
    /// Only explicit operator steering may add and submit a prompt.
    #[test]
    fn idle_queue_does_not_inject_over_an_operator_draft() {
        let harness = HarnessConfig::claude();
        let pane = concat!(
            "● Loop armed. Interrupt any time to stop or redirect.\n",
            "✻ Brewed for 7m 59s\n",
            "───────────────────────────────────────\n",
            "❯ keep going\n",
            "───────────────────────────────────────\n",
            "  Opus 5 ctx:26% ~/…/src/haiven-dev docs/fpe brian@cachyos-x8664\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · PR #20 · ← 1 agent\n",
        );

        // The precondition that made this reachable: no busy cue on a completed turn.
        assert!(
            harness.dispatch_blocker_reason(pane).is_none(),
            "completed-turn marker must not raise a busy cue (that is why actor_ready wins)"
        );

        assert_eq!(
            idle_queue_prompt_visibility(pane, &harness, true),
            IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer,
            "a composer holding operator text must never be dispatchable"
        );
        assert_eq!(
            idle_queue_prompt_visibility(pane, &harness, false),
            IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer,
            "and the non-ready path must agree"
        );
        assert!(
            !pane_dispatch_ready_at_cursor(pane, &harness, None),
            "the live pane showing the same draft keeps it hidden"
        );
        assert!(!idle_queue_prompt_visible_after_live_pane_empty_composer(
            None
        ));
    }

    /// `#qflood`: the observed flood shape — several `/agent-doc <FILE>` lines
    /// stacked in the composer. The bottom-most carries no `❯` glyph, so
    /// `is_prompt_line` is false and the projection is `Absent`, not
    /// `OperatorDraft`. Rejecting only `OperatorDraft` would still inject here,
    /// append another copy, and press Enter — which in a multi-line composer
    /// inserts a newline instead of submitting, growing the draft every cycle.
    ///
    /// Captured live from `tasks/sdk.md` pane `%926`.
    #[test]
    fn idle_queue_does_not_inject_into_a_stacked_multiline_draft() {
        let harness = HarnessConfig::claude();
        let pane = concat!(
            "❯ /agent-doc /home/brian/work/btakita/agent-loop/src/haiven-dev/tasks/sdk.md\n",
            "  /agent-doc /home/brian/work/btakita/agent-loop/src/haiven-dev/tasks/sdk.md\n",
            "  /agent-doc /home/brian/work/btakita/agent-loop/src/haiven-dev/tasks/sdk.md\n",
            "───────────────────────────────────────\n",
            "  Opus 5 ctx:22% ~/…/src/haiven-dev docs/fpe brian@cachyos-x8664\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · PR #1\n",
        );

        assert_ne!(
            project_pane_composer(pane, &harness),
            PaneComposerProjection::ReadyEmpty {
                evidence: agent_doc_harness::PaneComposerReadinessEvidence::Prompt {
                    rendered: "❯".to_string()
                }
            },
            "a stacked draft must not project as an empty composer"
        );
        assert_eq!(
            idle_queue_prompt_visibility(pane, &harness, true),
            IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer,
            "a stacked multi-line draft must never be dispatchable"
        );
        assert!(!pane_dispatch_ready_at_cursor(pane, &harness, None));
    }

    /// `#perfpanebleed`: why a supervisor's fd2 must never be the pane TTY.
    ///
    /// Captured from `tasks/frontend.md` (haiven-dev, 2026-10-11): a
    /// hand-started supervisor's steering poll painted `[perf]
    /// find_code_ranges: 2ms` over the empty Claude composer. Claude never
    /// repaints an unchanged empty composer, so the painted row persists in the
    /// tmux grid and projects as operator text. The draft guard is right to
    /// refuse it (the watch cannot tell painted bytes from typed ones), so the
    /// idle queue never dispatched again: the end-of-turn wedge. The fix is at
    /// the source (every TUI supervisor redirects fd2); this pins the
    /// consequence so the guard is never "fixed" by loosening it instead.
    #[test]
    fn stderr_painted_over_an_empty_composer_reads_as_a_draft_and_blocks_the_queue() {
        let harness = HarnessConfig::claude();
        let pane = concat!(
            "───────────────────────────────────────\n",
            "❯ [perf] find_code_ranges: 2ms\n",
            "──────────────[perf] find_code_ranges: 3ms──────────\n",
            "  Opus 5.5 ctx:31% ~/…/src/haiven-dev docs/fpe-service-top[perf] find_code_ranges: 3mschyos-x8664\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← 4 agents       [perf] find_code_ranges: 2ms\n",
        );

        assert_eq!(
            idle_queue_prompt_visibility(pane, &harness, true),
            IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer,
            "a composer row carrying painted stderr is indistinguishable from operator text"
        );
        assert!(
            !pane_dispatch_ready_at_cursor(pane, &harness, None),
            "the tmux grid holds the same painted row, so the live read agrees"
        );
    }

    /// `#agentpanelghostdraft` part 3: the supervisor's screen is rebuilt from
    /// the child's output only and has no cursor, so it can keep a row the pane
    /// no longer shows. A screen that reads as an occupied composer is
    /// re-probed at the live pane's cursor: an empty, focused composer there
    /// lets the queued head drain, and no live read keeps it hidden.
    #[test]
    fn idle_queue_reprobes_the_live_pane_when_the_screen_shows_a_draft() {
        let harness = HarnessConfig::claude();
        let rule = "───────────────────────────────────────";
        let footer = "  Opus 5 ctx:26% ~/…/src/sample-app main alex@workstation";
        let stale_screen = format!("✻ Brewed for 7m 59s\n{rule}\n❯ stale row\n{rule}\n{footer}\n");
        let live_pane = format!("✻ Brewed for 7m 59s\n{rule}\n❯\u{a0}\n{rule}\n{footer}\n");

        assert_eq!(
            idle_queue_prompt_visibility(&stale_screen, &harness, true),
            IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer
        );
        assert!(idle_queue_prompt_visible_after_live_pane_empty_composer(
            Some(pane_dispatch_ready_at_cursor(&live_pane, &harness, Some(2)))
        ));
        assert!(!idle_queue_prompt_visible_after_live_pane_empty_composer(
            Some(pane_dispatch_ready_at_cursor(
                &stale_screen,
                &harness,
                Some(2)
            ))
        ));
        assert!(!idle_queue_prompt_visible_after_live_pane_empty_composer(
            None
        ));
    }

    /// The guard must not block a genuinely empty composer, or the queue stalls.
    #[test]
    fn idle_queue_still_dispatches_into_an_empty_composer() {
        let harness = HarnessConfig::claude();
        let pane = concat!(
            "✻ Brewed for 7m 59s\n",
            "───────────────────────────────────────\n",
            "❯ \n",
            "───────────────────────────────────────\n",
            "  Opus 5 ctx:26% ~/…/src/haiven-dev docs/fpe brian@cachyos-x8664\n",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · PR #20 · ← 1 agent\n",
        );

        assert_eq!(
            idle_queue_prompt_visibility(pane, &harness, true),
            IdleQueuePromptVisibility::Visible,
            "an empty composer on a ready actor must stay dispatchable"
        );
    }

    #[test]
    fn auto_trigger_blocking_gate_names_the_unmet_precondition() {
        assert_eq!(
            auto_trigger_blocking_gate(false, true, Some(true)),
            "current_child_output"
        );
        assert_eq!(
            auto_trigger_blocking_gate(true, false, Some(true)),
            "actor_ready"
        );
        assert_eq!(
            auto_trigger_blocking_gate(true, true, None),
            "owned_pane_unavailable"
        );
        assert_eq!(
            auto_trigger_blocking_gate(true, true, Some(false)),
            "owned_pane_dispatch_ready"
        );
        assert_eq!(
            auto_trigger_blocking_gate(true, true, Some(true)),
            "none_coalescing"
        );
    }

    /// A named gate is only useful if it explains the decision. Whenever the
    /// gate says a precondition is unmet, the decision must be `Wait` with the
    /// tick counter reset; whenever it says `none_coalescing`, the fallback is
    /// genuinely progressing toward dispatch.
    #[test]
    fn auto_trigger_blocking_gate_agrees_with_the_prompt_decision() {
        for (output, ready, pane) in [
            (false, true, Some(true)),
            (true, false, Some(true)),
            (true, true, None),
            (true, true, Some(false)),
        ] {
            let gate = auto_trigger_blocking_gate(output, ready, pane);
            assert_ne!(gate, "none_coalescing", "expected a blocked gate");
            assert_eq!(
                auto_trigger_prompt_decision(false, output, ready, pane, 0, 2, false),
                AutoTriggerPromptDecision::Wait {
                    live_pane_ready_ticks: 0
                },
                "gate {gate} must correspond to a reset Wait"
            );
        }

        assert_eq!(
            auto_trigger_blocking_gate(true, true, Some(true)),
            "none_coalescing"
        );
        assert_eq!(
            auto_trigger_prompt_decision(false, true, true, Some(true), 1, 2, false),
            AutoTriggerPromptDecision::Dispatch(AutoTriggerPromptSource::StableOwnedPane)
        );
    }

    #[test]
    fn auto_trigger_prompt_dispatches_immediately_from_current_child_pty() {
        assert_eq!(
            auto_trigger_prompt_decision(true, true, false, None, 0, 2, false),
            AutoTriggerPromptDecision::Dispatch(AutoTriggerPromptSource::CurrentChildPty)
        );
    }

    #[test]
    fn auto_trigger_prompt_coalesces_stable_owned_pane_readiness() {
        assert_eq!(
            auto_trigger_prompt_decision(false, true, true, Some(true), 0, 2, false),
            AutoTriggerPromptDecision::Wait {
                live_pane_ready_ticks: 1
            }
        );
        assert_eq!(
            auto_trigger_prompt_decision(false, true, true, Some(true), 1, 2, false),
            AutoTriggerPromptDecision::Dispatch(AutoTriggerPromptSource::StableOwnedPane)
        );
    }

    #[test]
    fn auto_trigger_prompt_rejects_stale_or_unstable_pane_evidence() {
        for decision in [
            auto_trigger_prompt_decision(false, false, true, Some(true), 1, 2, false),
            auto_trigger_prompt_decision(false, true, false, Some(true), 1, 2, false),
            auto_trigger_prompt_decision(false, true, true, Some(false), 1, 2, false),
            auto_trigger_prompt_decision(false, true, true, None, 1, 2, false),
        ] {
            assert_eq!(
                decision,
                AutoTriggerPromptDecision::Wait {
                    live_pane_ready_ticks: 0
                }
            );
        }
    }

    #[test]
    fn auto_trigger_prompt_help_screen_fails_closed_over_other_ready_signals() {
        assert_eq!(
            auto_trigger_prompt_decision(true, true, true, Some(true), 2, 2, true),
            AutoTriggerPromptDecision::CancelHelpScreen
        );
    }

    #[test]
    fn idle_queue_prompt_visibility_trusts_ready_actor_over_stale_renderer_tail() {
        let harness = agent_doc_harness::HarnessConfig::claude();

        assert_eq!(
            idle_queue_prompt_visibility(
                "turn committed, renderer tail has no composer\n",
                &harness,
                true,
            ),
            IdleQueuePromptVisibility::Visible
        );
    }

    #[test]
    fn idle_queue_prompt_visibility_keeps_blocker_over_ready_actor() {
        let harness = agent_doc_harness::HarnessConfig::claude();
        let output = concat!(
            "✶ Generating… (3s · esc to interrupt)\n",
            "❯\n",
            "  Opus 4.8 ctx:40% ~/work/btakita/agent-loop main brian@host\n",
            "  ⏵⏵ bypass permissions on · 1 shell\n",
        );

        assert_eq!(
            idle_queue_prompt_visibility(output, &harness, true),
            IdleQueuePromptVisibility::Hidden
        );
    }

    #[test]
    fn idle_queue_prompt_visibility_requests_live_probe_for_non_ready_prompt_signal() {
        let harness = agent_doc_harness::HarnessConfig::codex();

        assert_eq!(
            idle_queue_prompt_visibility("resumed child ready\n❯\n", &harness, false),
            IdleQueuePromptVisibility::NeedsLivePaneDispatchReady
        );
    }

    /// `#watcherbusyrestart`: the deferred in-place restart waits for a turn
    /// boundary (`prompt_visible && !turn_active`). While the actor is not
    /// `Ready`, `prompt_visible` comes from the child's own output plus a live
    /// pane probe. A Grok pane idle at its boxed prompt with a background
    /// watcher panel used to read `Hidden` there (no bare `❯` line), so the
    /// restart waited forever; a real turn under the same panel must still wait.
    #[test]
    fn grok_idle_prompt_with_watcher_panel_lets_the_deferred_restart_fire() {
        use crate::lifecycle::{SupervisorRestartAction, supervisor_restart_action};
        const IDLE_WITH_WATCHER_PANEL: &str =
            include_str!("../../agent-doc-harness/src/fixtures/grok_idle_with_watcher_panel.txt");
        let harness = agent_doc_harness::HarnessConfig::grok();
        let restart_action = |output: &str| {
            let prompt_visible = match idle_queue_prompt_visibility(output, &harness, false) {
                IdleQueuePromptVisibility::Visible => true,
                IdleQueuePromptVisibility::Hidden => false,
                IdleQueuePromptVisibility::NeedsLivePaneDispatchReady => {
                    idle_queue_prompt_visible_after_live_pane_dispatch_ready(Some(
                        pane_dispatch_ready_at_cursor(output, &harness, None),
                    ))
                }
                IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer => {
                    idle_queue_prompt_visible_after_live_pane_empty_composer(Some(
                        pane_dispatch_ready_at_cursor(output, &harness, None),
                    ))
                }
            };
            let turn_active = false;
            supervisor_restart_action(true, true, prompt_visible && !turn_active, true, false)
        };

        assert_eq!(
            idle_queue_prompt_visibility(IDLE_WITH_WATCHER_PANEL, &harness, false),
            IdleQueuePromptVisibility::NeedsLivePaneDispatchReady
        );
        assert!(pane_dispatch_ready_at_cursor(
            IDLE_WITH_WATCHER_PANEL,
            &harness,
            None
        ));
        assert_eq!(
            restart_action(IDLE_WITH_WATCHER_PANEL),
            SupervisorRestartAction::ReexecInPlace
        );

        let running_turn = IDLE_WITH_WATCHER_PANEL.replace("Ctrl+x", "Ctrl+c:cancel  │  Ctrl+x");
        assert_eq!(
            idle_queue_prompt_visibility(&running_turn, &harness, false),
            IdleQueuePromptVisibility::Hidden
        );
        assert_eq!(
            restart_action(&running_turn),
            SupervisorRestartAction::AwaitDrain
        );
    }

    #[test]
    fn idle_queue_prompt_visible_after_live_probe_preserves_fallback_semantics() {
        assert!(idle_queue_prompt_visible_after_live_pane_dispatch_ready(
            Some(true)
        ));
        assert!(!idle_queue_prompt_visible_after_live_pane_dispatch_ready(
            Some(false)
        ));
        assert!(idle_queue_prompt_visible_after_live_pane_dispatch_ready(
            None
        ));
    }

    #[test]
    fn ready_busy_blocker_reason_filters_to_recoverable_queue_draft() {
        let harness = agent_doc_harness::HarnessConfig::codex();
        let queued_draft = "\
›
tab to queue message
gpt-5.4 high · ~/work/btakita/agent-loop · Context 54% used
";

        assert_eq!(
            ready_busy_blocker_reason(queued_draft, &harness).as_deref(),
            Some(QUEUED_DRAFT_BLOCKER_REASON)
        );

        let active_turn = "\
• Working (1m 34s • esc to interrupt)

› Write tests
gpt-5.5 high · ~/work/btakita/agent-loop · Context 41% used
";
        assert_eq!(ready_busy_blocker_reason(active_turn, &harness), None);
    }

    #[test]
    fn help_screen_visible_detects_opencode_help() {
        let harness = agent_doc_harness::HarnessConfig::opencode();
        let help_output = "\
opencode [project]           start opencode tui
opencode run [message..]     run opencode with a message
opencode debug               debugging and troubleshooting tools
";
        assert!(help_screen_visible(help_output, &harness));
    }

    #[test]
    fn help_screen_visible_rejects_normal_opencode_output() {
        let harness = agent_doc_harness::HarnessConfig::opencode();
        assert!(!help_screen_visible("some normal output\n>\n", &harness));
    }

    #[test]
    fn pane_dispatch_ready_uses_harness_ready_prompt_candidate() {
        let harness = agent_doc_harness::HarnessConfig::codex();
        let ready_output = "\
Previous turn output
gpt-5.5 high · ~/work/btakita/agent-loop · Context 45% used
";
        let busy_output = "\
Working (12s - esc to interrupt)
gpt-5.5 high · ~/work/btakita/agent-loop · Context 45% used
";

        assert!(pane_dispatch_ready(ready_output, &harness));
        assert!(!pane_dispatch_ready(busy_output, &harness));
    }

    /// `#unrenderedframestorm`: the EXACT 22 bytes tmux returned for pane `%20`
    /// on 2026-08-09, preserved verbatim from
    /// `route-submit/1786246751175-idle_queue_payload_observation-claude-_20-46843cd9ff07.txt`.
    ///
    /// This frame is why the storm happened, so it is pinned as bytes rather than
    /// paraphrased: a rendered-frame check written against a paraphrase would not
    /// have caught it.
    const UNRENDERED_CLAUDE_FRAME: &str = "\u{1b}[38;5;246m❯\u{a0}\u{1b}[39m\n";

    #[test]
    fn an_unrendered_prompt_glyph_frame_answers_nothing_about_the_composer() {
        assert_eq!(
            UNRENDERED_CLAUDE_FRAME.len(),
            22,
            "the live capture was 22 bytes"
        );
        assert!(!pane_frame_answers_composer_state(UNRENDERED_CLAUDE_FRAME));

        // And the two values the drain used to trust are both derivable from it,
        // which is exactly why the frame check has to gate them.
        let harness = agent_doc_harness::HarnessConfig::claude();
        assert!(
            pane_dispatch_ready_at_cursor(UNRENDERED_CLAUDE_FRAME, &harness, Some(0)),
            "the bare glyph still reads as dispatch-ready -- the frame check is \
             the only thing that can reject it"
        );
        assert!(
            !pane_has_busy_cue(UNRENDERED_CLAUDE_FRAME, &harness),
            "and the active turn is invisible in it"
        );
    }

    #[test]
    fn a_rendered_frame_still_answers_the_composer_question() {
        // A real claude pane always renders something besides the prompt line.
        let rendered = "\u{1b}[38;5;246m❯\u{a0}\u{1b}[39m\n  ⏵⏵ bypass permissions on · 2 shells\n";
        assert!(pane_frame_answers_composer_state(rendered));
        // Prior output above the prompt counts too.
        assert!(pane_frame_answers_composer_state("completed response\n❯\n"));
        // An ANSI-only second line is not content.
        assert!(!pane_frame_answers_composer_state(
            "\u{1b}[38;5;246m❯\u{1b}[39m\n\u{1b}[39m\n"
        ));
        assert!(!pane_frame_answers_composer_state(""));
    }

    #[test]
    fn pane_dispatch_ready_at_cursor_ignores_custom_status_suffix() {
        let harness = agent_doc_harness::HarnessConfig::claude();
        let content = "completed response\n❯\narbitrary status output\nanother status line\n";

        assert!(pane_dispatch_ready_at_cursor(content, &harness, Some(1)));
        assert!(!pane_dispatch_ready(content, &harness));
    }

    #[test]
    fn pane_has_busy_cue_uses_harness_dispatch_blocker() {
        let harness = agent_doc_harness::HarnessConfig::codex();

        assert!(pane_has_busy_cue(
            "Working (12s - esc to interrupt)\n",
            &harness
        ));
        assert!(!pane_has_busy_cue(
            "gpt-5.5 high · ~/work/btakita/agent-loop · Context 45% used\n",
            &harness
        ));
    }

    /// `#codexfooterrowcomposer`: an idle queue drain reads the child's output,
    /// which has no cursor. Rows from a real Codex capture: an empty composer
    /// stays dispatchable and a typed one does not, whichever row is at the
    /// bottom.
    #[test]
    fn idle_queue_reads_a_codex_composer_above_its_footer_rows() {
        let harness = HarnessConfig::codex();
        for footer in [
            "  GPT-5.6-Sol high · ~/work/sample-app · Context 0% used\n  ? for shortcuts      ⚠ 3 warnings · f2 to view\n",
            "  GPT-5.6-Sol high · ~/work/sample-app · ← for agents\n",
        ] {
            let idle = format!("› Ask Codex to do anything\n\n{footer}");
            assert_eq!(
                idle_queue_prompt_visibility(&idle, &harness, true),
                IdleQueuePromptVisibility::Visible,
                "{footer}"
            );
            let typed = format!("› fix the tests\n\n{footer}");
            assert_eq!(
                idle_queue_prompt_visibility(&typed, &harness, true),
                IdleQueuePromptVisibility::NeedsLivePaneEmptyComposer,
                "{footer}"
            );
        }
    }

    /// `#routemistookclaude`: the observation keeps WHY a pane was not visible,
    /// with a label that is stable across ticks, while `visible()` agrees with
    /// the per-classification rules the drain has always applied.
    #[test]
    fn idle_queue_prompt_observation_names_why_the_pane_is_not_visible() {
        use IdleQueuePromptVisibility::*;
        let cases = [
            (Visible, None, true, "visible"),
            (Hidden, None, false, "screen_hidden"),
            (
                NeedsLivePaneDispatchReady,
                Some(Some(true)),
                true,
                "live_pane_dispatch_ready",
            ),
            (
                NeedsLivePaneDispatchReady,
                Some(Some(false)),
                false,
                "live_pane_not_dispatch_ready",
            ),
            (
                NeedsLivePaneDispatchReady,
                Some(None),
                true,
                "live_pane_unavailable_assumed_ready",
            ),
            (
                NeedsLivePaneEmptyComposer,
                Some(Some(true)),
                true,
                "live_pane_empty_composer",
            ),
            (
                NeedsLivePaneEmptyComposer,
                Some(Some(false)),
                false,
                "screen_composer_occupied_live_pane_refused",
            ),
            (
                NeedsLivePaneEmptyComposer,
                Some(None),
                false,
                "screen_composer_occupied_live_pane_unavailable",
            ),
        ];
        for (visibility, live_pane_dispatch_ready, visible, label) in cases {
            let observation = IdleQueuePromptObservation {
                visibility,
                live_pane_dispatch_ready,
            };
            assert_eq!(observation.visible(), visible, "{observation:?}");
            assert_eq!(observation.label(), label, "{observation:?}");
        }

        let harness = HarnessConfig::claude();
        let busy = "✻ Brewing… (3s · esc to interrupt)\n";
        assert_eq!(
            idle_queue_prompt_hidden_reason(busy, &harness, Hidden),
            harness
                .dispatch_blocker_reason(busy)
                .or(Some("no_prompt".to_string()))
        );
        assert_eq!(
            idle_queue_prompt_hidden_reason("", &harness, Hidden).as_deref(),
            Some("no_prompt")
        );
        assert_eq!(
            idle_queue_prompt_hidden_reason(busy, &harness, NeedsLivePaneEmptyComposer),
            None
        );
    }
}
