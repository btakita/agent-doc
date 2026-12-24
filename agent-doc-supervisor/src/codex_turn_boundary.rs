//! Codex turn-boundary delivery for the stay-active reminder and the
//! `agent-doc <FILE>` reopen (`#gh589`).
//!
//! A prompt Codex has already received is not typed or submitted again while
//! the composer still shows it. That echo is not proof the prompt is awaiting
//! submission. A wrapped copy of the same prompt, and only that prompt, is
//! submitted once when the ledger has not received it. An empty composer is a
//! new delivery: a later queue head still submits `agent-doc <FILE>`.

/// Which supervisor prompt is being delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexPromptKind {
    StayActiveReminder,
    AgentDocInvocation,
}

/// What the current composer holds, after one read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexComposerObservation {
    /// The pane could not be read. Do not type.
    Unreadable,
    /// Empty, or not holding this prompt.
    NotHoldingPrompt,
    /// The whole draft is this prompt. Press Enter; do not retype it.
    AwaitingThisPrompt,
    /// A different draft is in the composer. Do not append this prompt.
    HoldingOtherDraft,
    /// This prompt is drafted into a composer that is already busy.
    BusyWithThisPrompt,
}

/// Hook-ledger evidence for the prompt about to be delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexPromptReceipt<'a> {
    NotReceived,
    Received(CodexWorkOutcome<'a>),
}

/// What Codex did with a prompt it already received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexWorkOutcome<'a> {
    /// Stay-active, or a receipt recorded before admission finished.
    NotDocumentWork,
    /// Preflight admitted the invocation. `no_changes` is a completed admission.
    Admitted { no_changes: bool },
    /// Preflight refused. `reason` is the stored hook text, possibly empty.
    Refused { reason: &'a str },
}

/// What the supervisor may do with one prompt at a Codex turn boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexTurnBoundaryDelivery {
    HoldNotAtBoundary,
    HoldComposerUnreadable,
    HoldOtherDraft,
    HoldBusyComposer,
    DeliverOnce,
    SubmitAwaitingOnce,
    /// Do not type and do not press Enter. `notice` is the operator line.
    AlreadyReceived {
        notice: String,
    },
}

/// Stay-active reminder or bare `agent-doc <FILE>` / `/agent-doc <FILE>`.
pub fn codex_prompt_kind(prompt: &str) -> Option<CodexPromptKind> {
    let compact = compact_ws(prompt);
    if compact.is_empty() {
        return None;
    }
    if bare_invocation_file(&compact).is_some() {
        return Some(CodexPromptKind::AgentDocInvocation);
    }
    if compact.contains("Agent behavior contract:") {
        return Some(CodexPromptKind::StayActiveReminder);
    }
    None
}

/// Exact delivery identity: whitespace-compact text, or the same bare document.
///
/// A relative `agent-doc tasks/file.md` and the absolute path the hook stores
/// are one delivery. A prompt with a body after the path is a different text.
pub fn prompts_are_same_codex_delivery(sent: &str, received: &str) -> bool {
    let sent = compact_ws(sent);
    let received = compact_ws(received);
    if sent.is_empty() || received.is_empty() {
        return false;
    }
    if sent == received {
        return true;
    }
    match (bare_invocation_file(&sent), bare_invocation_file(&received)) {
        (Some(sent_file), Some(received_file)) => {
            paths_name_same_document(sent_file, received_file)
        }
        _ => false,
    }
}

pub fn codex_already_received_notice(
    kind: CodexPromptKind,
    outcome: CodexWorkOutcome<'_>,
) -> String {
    let subject = match kind {
        CodexPromptKind::StayActiveReminder => "the stay-active reminder",
        CodexPromptKind::AgentDocInvocation => "the agent-doc invocation",
    };
    let detail = match outcome {
        CodexWorkOutcome::NotDocumentWork => String::new(),
        CodexWorkOutcome::Admitted { no_changes: true } => {
            " preflight reported no_changes: true.".to_string()
        }
        CodexWorkOutcome::Admitted { no_changes: false } => String::new(),
        CodexWorkOutcome::Refused { reason } if reason.trim().is_empty() => {
            " Admission refused.".to_string()
        }
        CodexWorkOutcome::Refused { reason } => format!(" {reason}."),
    };
    format!(
        "Codex already received {subject}; not sending it again.{detail} This is not text still awaiting submission."
    )
}

/// Decide one Codex delivery.
///
/// A receipt suppresses typing and Enter only while the composer still holds
/// that prompt. An empty composer is a later delivery of the same command,
/// not a retry of the echo (`#gh589`).
pub fn codex_turn_boundary_delivery(
    at_turn_boundary: bool,
    kind: CodexPromptKind,
    receipt: CodexPromptReceipt<'_>,
    composer: CodexComposerObservation,
) -> CodexTurnBoundaryDelivery {
    if !at_turn_boundary {
        return CodexTurnBoundaryDelivery::HoldNotAtBoundary;
    }
    let received = match receipt {
        CodexPromptReceipt::Received(outcome) => Some(outcome),
        CodexPromptReceipt::NotReceived => None,
    };
    match composer {
        CodexComposerObservation::Unreadable => CodexTurnBoundaryDelivery::HoldComposerUnreadable,
        CodexComposerObservation::HoldingOtherDraft => CodexTurnBoundaryDelivery::HoldOtherDraft,
        CodexComposerObservation::BusyWithThisPrompt => match received {
            Some(outcome) => CodexTurnBoundaryDelivery::AlreadyReceived {
                notice: codex_already_received_notice(kind, outcome),
            },
            None => CodexTurnBoundaryDelivery::HoldBusyComposer,
        },
        CodexComposerObservation::AwaitingThisPrompt => match received {
            Some(outcome) => CodexTurnBoundaryDelivery::AlreadyReceived {
                notice: codex_already_received_notice(kind, outcome),
            },
            None => CodexTurnBoundaryDelivery::SubmitAwaitingOnce,
        },
        CodexComposerObservation::NotHoldingPrompt => CodexTurnBoundaryDelivery::DeliverOnce,
    }
}

/// What the idle drain should do with a matching Codex receipt (`#gh589`).
///
/// `head_sent_at` is the unix second this queue head's trigger was submitted,
/// if this head has been submitted. A receipt newer than that belongs to this
/// head. An older receipt is a previous turn: do not press Enter on its echo,
/// and do not treat it as delivery of this head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexIdleReceiptGate {
    /// The receipt does not stop the normal composer action.
    Continue,
    /// The composer shows a prompt an earlier turn already received.
    HoldOldEcho,
    /// This head's submit is in the ledger. Do not type or press Enter again.
    ReceivedThisHead,
}

pub fn codex_idle_receipt_gate(
    receipt_updated_at: Option<u64>,
    head_sent_at: Option<u64>,
    composer_holding_prompt: bool,
) -> CodexIdleReceiptGate {
    if let (Some(updated_at), Some(sent_at)) = (receipt_updated_at, head_sent_at)
        && updated_at >= sent_at
    {
        return CodexIdleReceiptGate::ReceivedThisHead;
    }
    if composer_holding_prompt && receipt_updated_at.is_some() && head_sent_at.is_none() {
        return CodexIdleReceiptGate::HoldOldEcho;
    }
    CodexIdleReceiptGate::Continue
}

fn compact_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn bare_invocation_file(compact: &str) -> Option<&str> {
    let mut tokens = compact.split(' ');
    let head = tokens.next()?;
    if head != "agent-doc" && head != "/agent-doc" {
        return None;
    }
    let file = tokens.next()?;
    if file.starts_with('<') && file.ends_with('>') {
        return None;
    }
    if tokens.next().is_some() {
        return None;
    }
    Some(file)
}

fn paths_name_same_document(left: &str, right: &str) -> bool {
    fn ends_with_path(full: &str, suffix: &str) -> bool {
        full == suffix
            || full
                .strip_suffix(suffix)
                .is_some_and(|prefix| prefix.ends_with('/'))
    }
    ends_with_path(left, right) || ends_with_path(right, left)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAY_ACTIVE: &str = "Agent behavior contract: resume now. stay-active: the open turn has had no progress for 162s at a turn boundary.";
    const INVOCATION: &str = "agent-doc tasks/session.md";

    fn wrapped(prompt: &str) -> String {
        let mid = prompt.len() / 2;
        let split = prompt[..mid].rfind(' ').unwrap_or(mid);
        let (head, tail) = prompt.split_at(split);
        format!("{head}\n{}", tail.trim_start())
    }

    #[test]
    fn each_prompt_is_delivered_once_when_codex_has_not_received_it() {
        for (kind, prompt) in [
            (CodexPromptKind::StayActiveReminder, STAY_ACTIVE),
            (CodexPromptKind::AgentDocInvocation, INVOCATION),
        ] {
            assert_eq!(codex_prompt_kind(prompt), Some(kind));
            assert_eq!(
                codex_turn_boundary_delivery(
                    true,
                    kind,
                    CodexPromptReceipt::NotReceived,
                    CodexComposerObservation::NotHoldingPrompt,
                ),
                CodexTurnBoundaryDelivery::DeliverOnce,
                "{prompt}"
            );
        }
    }

    #[test]
    fn a_wrapped_unreceived_draft_is_submitted_once_without_retyping() {
        assert!(prompts_are_same_codex_delivery(
            STAY_ACTIVE,
            &wrapped(STAY_ACTIVE)
        ));
        assert_eq!(
            codex_turn_boundary_delivery(
                true,
                CodexPromptKind::StayActiveReminder,
                CodexPromptReceipt::NotReceived,
                CodexComposerObservation::AwaitingThisPrompt,
            ),
            CodexTurnBoundaryDelivery::SubmitAwaitingOnce
        );
        assert_eq!(
            codex_turn_boundary_delivery(
                true,
                CodexPromptKind::AgentDocInvocation,
                CodexPromptReceipt::NotReceived,
                CodexComposerObservation::AwaitingThisPrompt,
            ),
            CodexTurnBoundaryDelivery::SubmitAwaitingOnce
        );
    }

    #[test]
    fn a_received_prompt_is_not_resent_when_the_composer_still_shows_it() {
        let notice = match codex_turn_boundary_delivery(
            true,
            CodexPromptKind::StayActiveReminder,
            CodexPromptReceipt::Received(CodexWorkOutcome::NotDocumentWork),
            CodexComposerObservation::AwaitingThisPrompt,
        ) {
            CodexTurnBoundaryDelivery::AlreadyReceived { notice } => notice,
            other => panic!("expected already received, got {other:?}"),
        };
        assert!(notice.contains("stay-active reminder"));
        assert!(notice.contains("not text still awaiting submission"));
        assert!(!notice.contains("left the prompt unsubmitted"));
    }

    #[test]
    fn a_refused_invocation_names_the_reason_and_is_not_awaiting_submission() {
        let notice = match codex_turn_boundary_delivery(
            true,
            CodexPromptKind::AgentDocInvocation,
            CodexPromptReceipt::Received(CodexWorkOutcome::Refused {
                reason: "abandoned cycle with snapshot drift",
            }),
            CodexComposerObservation::AwaitingThisPrompt,
        ) {
            CodexTurnBoundaryDelivery::AlreadyReceived { notice } => notice,
            other => panic!("expected already received, got {other:?}"),
        };
        assert!(notice.contains("agent-doc invocation"));
        assert!(notice.contains("abandoned cycle with snapshot drift"));
        assert!(notice.contains("not text still awaiting submission"));
        assert!(!notice.contains("unsubmitted"));
    }

    #[test]
    fn no_changes_is_a_completed_admission_when_the_composer_still_shows_it() {
        let notice = match codex_turn_boundary_delivery(
            true,
            CodexPromptKind::AgentDocInvocation,
            CodexPromptReceipt::Received(CodexWorkOutcome::Admitted { no_changes: true }),
            CodexComposerObservation::AwaitingThisPrompt,
        ) {
            CodexTurnBoundaryDelivery::AlreadyReceived { notice } => notice,
            other => panic!("expected already received, got {other:?}"),
        };
        assert!(notice.contains("no_changes: true"));
        assert!(notice.contains("not text still awaiting submission"));
    }

    #[test]
    fn an_older_receipt_does_not_block_a_new_delivery_into_an_empty_composer() {
        for (kind, outcome) in [
            (
                CodexPromptKind::AgentDocInvocation,
                CodexWorkOutcome::Admitted { no_changes: true },
            ),
            (
                CodexPromptKind::StayActiveReminder,
                CodexWorkOutcome::NotDocumentWork,
            ),
        ] {
            assert_eq!(
                codex_turn_boundary_delivery(
                    true,
                    kind,
                    CodexPromptReceipt::Received(outcome),
                    CodexComposerObservation::NotHoldingPrompt,
                ),
                CodexTurnBoundaryDelivery::DeliverOnce,
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_receipt_does_not_count_as_delivery_of_a_later_queue_head() {
        assert_eq!(
            codex_idle_receipt_gate(Some(10), None, false),
            CodexIdleReceiptGate::Continue
        );
        assert_eq!(
            codex_idle_receipt_gate(Some(10), None, true),
            CodexIdleReceiptGate::HoldOldEcho
        );
        assert_eq!(
            codex_idle_receipt_gate(Some(10), Some(20), false),
            CodexIdleReceiptGate::Continue
        );
        assert_eq!(
            codex_idle_receipt_gate(Some(20), Some(20), false),
            CodexIdleReceiptGate::ReceivedThisHead
        );
        assert_eq!(
            codex_idle_receipt_gate(Some(21), Some(20), true),
            CodexIdleReceiptGate::ReceivedThisHead
        );
        assert_eq!(
            codex_idle_receipt_gate(None, Some(20), true),
            CodexIdleReceiptGate::Continue
        );
    }

    #[test]
    fn relative_and_absolute_agent_doc_paths_are_the_same_delivery() {
        assert!(prompts_are_same_codex_delivery(
            "agent-doc tasks/session.md",
            "agent-doc /home/example/repo/tasks/session.md",
        ));
        assert!(prompts_are_same_codex_delivery(
            "/agent-doc tasks/session.md",
            "agent-doc tasks/session.md",
        ));
        assert!(!prompts_are_same_codex_delivery(
            "agent-doc tasks/session.md",
            "agent-doc tasks/other.md",
        ));
        assert!(!prompts_are_same_codex_delivery(
            "agent-doc tasks/session.md",
            "agent-doc tasks/session.md please continue",
        ));
        assert!(!prompts_are_same_codex_delivery(
            "continue",
            "please continue"
        ));
    }

    #[test]
    fn off_boundary_other_draft_and_unreadable_composer_do_not_type() {
        assert_eq!(
            codex_turn_boundary_delivery(
                false,
                CodexPromptKind::StayActiveReminder,
                CodexPromptReceipt::NotReceived,
                CodexComposerObservation::NotHoldingPrompt,
            ),
            CodexTurnBoundaryDelivery::HoldNotAtBoundary
        );
        assert_eq!(
            codex_turn_boundary_delivery(
                true,
                CodexPromptKind::AgentDocInvocation,
                CodexPromptReceipt::NotReceived,
                CodexComposerObservation::HoldingOtherDraft,
            ),
            CodexTurnBoundaryDelivery::HoldOtherDraft
        );
        assert_eq!(
            codex_turn_boundary_delivery(
                true,
                CodexPromptKind::StayActiveReminder,
                CodexPromptReceipt::NotReceived,
                CodexComposerObservation::Unreadable,
            ),
            CodexTurnBoundaryDelivery::HoldComposerUnreadable
        );
        assert_eq!(
            codex_turn_boundary_delivery(
                true,
                CodexPromptKind::StayActiveReminder,
                CodexPromptReceipt::NotReceived,
                CodexComposerObservation::BusyWithThisPrompt,
            ),
            CodexTurnBoundaryDelivery::HoldBusyComposer
        );
    }

    #[test]
    fn ordinary_commands_are_not_codex_turn_boundary_prompts() {
        assert_eq!(codex_prompt_kind("continue"), None);
        assert_eq!(codex_prompt_kind("/clear"), None);
        assert_eq!(codex_prompt_kind("agent-doc tasks/session.md extra"), None);
    }
}
