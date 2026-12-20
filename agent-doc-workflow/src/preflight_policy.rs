//! Pure preflight warning, note-formatting, and linked-content policy.

use indexmap::IndexMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedFreeTextExecution {
    Goal,
    Queue,
}

impl ResolvedFreeTextExecution {
    pub fn label(self) -> &'static str {
        match self {
            Self::Goal => "goal",
            Self::Queue => "queue",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightPolicyWarning {
    pub code: String,
    pub message: String,
}

pub fn post_exchange_comment_prompt_preset_warning(
    file_display: &str,
    content: &str,
    prompt_presets: &IndexMap<String, String>,
) -> Option<PreflightPolicyWarning> {
    let mut referenced = Vec::new();
    for comment in agent_doc_diff::post_exchange_ordinary_html_comments(content) {
        if !prompt_presets.is_empty() {
            agent_doc_prompt_contract::push_unique_strings(
                &mut referenced,
                agent_doc_prompt_contract::requested_prompt_presets(
                    std::slice::from_ref(&comment),
                    &[],
                    prompt_presets,
                ),
            );
        }
        agent_doc_prompt_contract::push_unique_strings(
            &mut referenced,
            agent_doc_diff::post_exchange_comment_directive_signals(&comment),
        );
    }
    if referenced.is_empty() {
        return None;
    }

    Some(PreflightPolicyWarning {
        code: "post_exchange_comment_prompt_preset".to_string(),
        message: format!(
            "Post-exchange HTML comment in {file_display} references macro/directive text ({}) that is preserved as a non-executable user note. Move it into `agent:exchange` or `agent:queue` if it should run.",
            referenced.join(", ")
        ),
    })
}

pub fn preset_item_id_collision_warning(content: &str) -> Option<PreflightPolicyWarning> {
    let collisions = agent_doc_element_backlog::backlog::detect_identity_collisions(content);
    if collisions.is_empty() {
        return None;
    }
    Some(PreflightPolicyWarning {
        code: "preset_item_id_collision".to_string(),
        message: format!(
            "Ambiguous identities — the same #id resolves under multiple active sources: {}. Each #id must have one active meaning per document, so `do #id`, queue generation, and \"top backlog item\" are unambiguous. {} (#preset-item-id-collision)",
            collisions.join("; "),
            collision_remedy(&collisions)
        ),
    })
}

/// `#gatecollapse` (GH #68 §2): an id live in both `agent:backlog` and
/// `agent:review` is a half-applied gate, not a naming clash, so "rename" is the
/// wrong remedy for it. `--backlog-gate <id>` collapses the split onto the
/// review entry.
fn collision_remedy(collisions: &[String]) -> String {
    let split_gate_ids: Vec<&str> = collisions
        .iter()
        .filter(|c| {
            c.contains("agent:backlog") && c.contains("agent:review") && !c.contains("macros")
        })
        .filter_map(|c| c.split_whitespace().next())
        .collect();
    let rename = "Rename the colliding macro or tracked item before dispatch.";
    if split_gate_ids.is_empty() {
        return rename.to_string();
    }
    let flags = split_gate_ids
        .iter()
        .map(|id| format!("--backlog-gate {}", id.trim_start_matches('#')))
        .collect::<Vec<_>>()
        .join(" ");
    if split_gate_ids.len() == collisions.len() {
        format!(
            "An agent:backlog + agent:review pair is a half-applied gate, not a naming clash: `agent-doc write --commit <FILE> --backlog-only {flags}` collapses it onto the review entry (add `--done <id>` if the work is finished)."
        )
    } else {
        format!(
            "{rename} For the agent:backlog + agent:review pair(s), `--backlog-only {flags}` collapses the half-applied gate onto the review entry instead."
        )
    }
}

/// `#runpresetunresolved`: a prompt component's `preset=` names a preset
/// nothing defines. Every subagent dispatched from it fails closed
/// (`AUTHORIZATION NOT RESOLVED`) and refuses commit/push, so name the repair
/// at the time the marker is written instead of at dispatch.
pub fn unresolved_component_preset_warning(
    file_display: &str,
    content: &str,
    prompt_presets: &IndexMap<String, String>,
) -> Option<PreflightPolicyWarning> {
    let unresolved =
        agent_doc_queue::prompt_component_attrs::unresolved_component_presets(content, |name| {
            agent_doc_frontmatter::frontmatter::resolve_prompt_preset_key(prompt_presets, name)
                .is_some()
        });
    if unresolved.is_empty() {
        return None;
    }
    let parts = unresolved
        .iter()
        .map(|entry| {
            let marker = match &entry.id {
                Some(id) => format!("`agent:{} id=\"{id}\"`", entry.component),
                None => format!("`agent:{}`", entry.component),
            };
            let names = entry
                .names
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{marker} macro {names}")
        })
        .collect::<Vec<_>>()
        .join("; ");
    Some(PreflightPolicyWarning {
        code: "unresolved_component_preset".to_string(),
        message: format!(
            "{file_display}: {parts}: no frontmatter `macros` entry defines it, so every subagent brief dispatched from that marker fails closed (AUTHORIZATION NOT RESOLVED) and grants no commit, push, install, release, or publish. {} (#runpresetunresolved)",
            agent_doc_queue::prompt_component_attrs::UNRESOLVED_PRESET_FIX
        ),
    })
}

pub fn component_attr_preflight_warning(
    file_display: &str,
    content: &str,
) -> Option<PreflightPolicyWarning> {
    let warning = agent_doc_queue::component_attrs::component_attr_warning(content)?;
    Some(PreflightPolicyWarning {
        code: "misplaced_component_attr".to_string(),
        message: format!(
            "{}: {}",
            file_display,
            agent_doc_queue::component_attr_fix::with_file(&warning.message_body(), file_display)
        ),
    })
}

pub fn resolve_free_text_execution(
    requested: agent_doc_frontmatter::frontmatter::FreeTextExecutionMode,
    goal_available: bool,
    file_display: &str,
    harness_binary: &str,
    ids: &[String],
) -> (ResolvedFreeTextExecution, Option<PreflightPolicyWarning>) {
    match requested {
        agent_doc_frontmatter::frontmatter::FreeTextExecutionMode::Queue => {
            (ResolvedFreeTextExecution::Queue, None)
        }
        // `#freetextdoid`: `Auto` now resolves to queue work (`do [#id]`), not
        // `/goal`, even where the harness offers a native goal command.
        //
        // Admitted free-text has an id the moment it becomes a backlog item, and
        // `do [#id]` is the canonical way to run one. Emitting
        // `/goal Implement backlog item(s): #a, #b` instead cost three things:
        //   - it is not a `do` directive, so `entry_do_id` cannot resolve it and
        //     the item can never be an `after=` target (the auto-DAG gap),
        //   - slash-command prompts are exactly the shape `render` re-emits
        //     without their `- ` list marker (`document_queue.rs`), which is the
        //     `- /goal ...` corruption seen in the wild,
        //   - it collapses a batch onto one line, so the items cannot be ordered
        //     or prioritized individually.
        // A second encoding of "run this backlog item" is the same two-sources-of-
        // truth shape that caused the queue-activation and persistence bugs.
        //
        // Explicit `agent_doc_free_text_execution: goal` still opts in.
        agent_doc_frontmatter::frontmatter::FreeTextExecutionMode::Goal if goal_available => {
            (ResolvedFreeTextExecution::Goal, None)
        }
        agent_doc_frontmatter::frontmatter::FreeTextExecutionMode::Auto => {
            (ResolvedFreeTextExecution::Queue, None)
        }
        agent_doc_frontmatter::frontmatter::FreeTextExecutionMode::Goal => (
            ResolvedFreeTextExecution::Queue,
            Some(PreflightPolicyWarning {
                code: "free_text_goal_unavailable".to_string(),
                message: format!(
                    "{file_display}: configured agent_doc_free_text_execution=goal, but harness `{harness_binary}` has no available /goal command; queued backlog item(s) {} instead.",
                    ids.iter()
                        .map(|id| format!("#{id}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }),
        ),
    }
}

pub fn should_skip_foreign_owned_sweep(
    current_owner_pane: Option<&str>,
    sibling_owner_pane: Option<&str>,
) -> bool {
    let (Some(current_owner_pane), Some(sibling_owner_pane)) =
        (current_owner_pane, sibling_owner_pane)
    else {
        return false;
    };

    current_owner_pane != sibling_owner_pane
}

pub fn format_ipc_dogfood_note(diagnostic: &str) -> String {
    let diagnostic = diagnostic.replace("```", "'''");
    // The note opens with a `### Re:` response heading and folds the body into
    // a fenced block so prompt-bearing diff classifiers see one binary-authored
    // recovery artifact block instead of a fresh user prompt.
    format!(
        "### Re: IPC proof diagnostic (interrupted-cycle recovery) — agent-doc\n\n\
```text\n\
**IPC proof issue dogfood log**\n\
Appended automatically during interrupted-cycle recovery to record the editor IPC issue.\n\
This is binary-authored diagnostic content, not a user prompt, so it does not require a separate response cycle.\n\
Issue class: `ipc_proof_insufficient`\n\
Affected component: editor IPC / writeback\n\n\
{}\n\
```",
        diagnostic
    )
}

/// Whether a terminal diagnostic is an Agent Doc defect that earns the dogfood
/// `ACTIONABLE_AGENT_DOC_FIX_PROMPT` notice.
///
/// `#steerinterruptexit`: pending operator steering is not one. The operator
/// editing a realtime document while a turn runs is the document working as
/// designed; filing it as "Agent Doc did not complete this turn" sent agents
/// hunting for a defect that was the operator's own next prompt.
pub fn is_dogfood_terminal_issue(diagnostic: &str) -> bool {
    !agent_doc_turn::response_text::is_session_check_steering_pending(diagnostic)
        && !diagnostic.contains(crate::session_check::SESSION_CHECK_IN_PROGRESS_PREFIX)
        && !is_evidence_backed_operator_clear_refusal(diagnostic)
        && !is_committed_cycle_checkpoint_refusal(diagnostic)
}

/// The two non-final checkpoint commands' "needs an open cycle" refusals
/// (`response-checkpoint`, `salient-checkpoint` / `choice-checkpoint`).
const CHECKPOINT_OPEN_CYCLE_REFUSALS: [&str; 2] = [
    "response checkpoint requires an open cycle",
    "salient response requires an open cycle",
];

/// `#checkpointcommittedwedge`: a checkpoint refused because its cycle is
/// closed (`committed` or `abandoned`). The cycle is not wedged; the guard
/// refused to publish a non-final node into a turn that already ended.
fn is_checkpoint_closed_cycle_refusal(diagnostic: &str) -> bool {
    CHECKPOINT_OPEN_CYCLE_REFUSALS
        .iter()
        .any(|refusal| diagnostic.contains(refusal))
}

/// `#checkpointcommittedwedge`: a checkpoint refused on a `committed` cycle is
/// the guard doing its job after a successful commit (the checkpoint commands
/// auto-reopen from HEAD, so this remains only for a replayed response or a
/// document without HEAD). Nothing failed to complete, so it earns no
/// actionable fix prompt. An `abandoned` cycle still does: something ended a
/// turn whose agent was still publishing into it.
fn is_committed_cycle_checkpoint_refusal(diagnostic: &str) -> bool {
    is_checkpoint_closed_cycle_refusal(diagnostic)
        && diagnostic.contains("current phase is Committed")
}

/// `#clearqueuedliveturn`: an operator clear the guard refused on harness
/// evidence — a turn proven live (`harness_turn_live=true`) or protected
/// prompt input — is the guard doing its job, with an exact operator unblocker
/// in the message. It is not a turn at all, so "Agent Doc did not complete this
/// turn" is false, and filing it as an actionable fix prompt queued the refusal
/// itself as work. An unclassified alive-busy refusal still qualifies: its busy
/// verdict may be a misread pane.
fn is_evidence_backed_operator_clear_refusal(diagnostic: &str) -> bool {
    diagnostic.contains("session_clear refused for ")
        && (diagnostic.contains("harness_turn_live=true")
            || diagnostic.contains("contains protected prompt input"))
}

pub fn dogfood_terminal_issue_class(diagnostic: &str) -> &'static str {
    let normalized = diagnostic.to_ascii_lowercase();
    if is_checkpoint_closed_cycle_refusal(diagnostic) {
        // A closed cycle the checkpoint was refused on is the opposite of an
        // open cycle that cannot close (`#checkpointcommittedwedge`).
        "checkpoint_refused_closed_cycle"
    } else if normalized.contains("open_cycle") || normalized.contains("open cycle") {
        "open_cycle_wedge"
    } else if normalized.contains("resource temporarily unavailable") {
        "dependency_unavailable"
    } else if normalized.contains("timed out") || normalized.contains("timeout") {
        "terminal_timeout"
    } else if normalized.contains("interrupted") {
        "interrupted_closeout"
    } else if normalized.contains("projection") {
        "projection_failure"
    } else {
        "terminal_failure"
    }
}

/// Render the actionable notification emitted when an opted-in dogfood
/// document's Agent Doc command does not reach a successful terminal boundary.
///
/// Known failure classes intentionally coalesce changing cycle ids, generations,
/// and timestamps. Generic failures include a normalized diagnostic fingerprint
/// so unrelated causes do not collapse onto one `terminal_failure` issue key.
pub fn format_dogfood_terminal_issue_prompt(document_id: &str, diagnostic: &str) -> String {
    format_dogfood_terminal_issue_prompt_with_action(document_id, diagnostic, None)
}

/// Render the dogfood notification with an optional operator-authored action.
///
/// The override replaces only the default "diagnose and fix" sentence. Stable
/// issue metadata and retained-write safety guidance remain binary-owned so a
/// custom action cannot accidentally turn a failure notification into unsafe
/// retry/recycle guidance. Empty overrides use the default action.
pub fn format_dogfood_terminal_issue_prompt_with_action(
    document_id: &str,
    diagnostic: &str,
    action: Option<&str>,
) -> String {
    let issue_class = dogfood_terminal_issue_class(diagnostic);
    let discriminator = if issue_class == "terminal_failure" {
        let normalized = diagnostic
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        format!(
            "{issue_class}:{}",
            agent_doc_hash::content_hash(&normalized)
        )
    } else {
        issue_class.to_string()
    };
    let issue_key =
        agent_doc_hash::content_hash(&format!("dogfood-terminal:{document_id}:{discriminator}"));
    let action = action
        .map(str::trim)
        .filter(|action| !action.is_empty())
        .unwrap_or(
            "Diagnose and fix the underlying Agent Doc defect before treating a retry as the remedy.",
        );
    format!(
        "[dogfood] ACTIONABLE_AGENT_DOC_FIX_PROMPT issue_class={issue_class} issue_key={issue_key}\n\
         Agent Doc did not complete this turn successfully. {action}\n\
         Preserve any retained capture and obey no-resubmit/no-recycle guidance in the original diagnostic."
    )
}

pub fn is_url(link: &str) -> bool {
    link.starts_with("http://") || link.starts_with("https://")
}

pub fn url_cache_path(cache_dir: &Path, url: &str) -> PathBuf {
    let hash = agent_doc_hash::content_hash(url);
    cache_dir.join(format!("{hash}.txt"))
}

pub fn html_to_markdown(html: &str) -> String {
    use htmd::HtmlToMarkdown;
    let converter = HtmlToMarkdown::builder()
        .skip_tags(vec!["script", "style", "nav", "footer", "noscript", "svg"])
        .build();
    converter.convert(html).unwrap_or_else(|_| html.to_string())
}

pub fn is_html_content(content_type: &str) -> bool {
    content_type.contains("text/html") || content_type.contains("application/xhtml")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn warns_on_prompt_preset_text_inside_post_exchange_html_comment() {
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "prompt_presets:\n",
            "  '#spec-test-build-install-commit-push': update spec + tests\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!--\n",
            "Scratch note while testing.\n",
            "dispatch #spec-test-build-install-commit-push\n",
            "-->\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n",
        );
        let (fm, _) = agent_doc_frontmatter::frontmatter::parse(content).unwrap();
        let warning =
            post_exchange_comment_prompt_preset_warning("session.md", content, &fm.prompt_presets)
                .expect("known prompt preset in ordinary post-exchange comment should warn");

        assert_eq!(warning.code, "post_exchange_comment_prompt_preset");
        assert!(
            warning
                .message
                .contains("#spec-test-build-install-commit-push")
        );
        assert!(warning.message.contains("non-executable user note"));
    }

    #[test]
    fn comment_prompt_preset_warning_ignores_agent_components() {
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "prompt_presets:\n",
            "  '#spec-test-build-install-commit-push': update spec + tests\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "dispatch #spec-test-build-install-commit-push\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:done -->\n",
            "<!-- archived #spec-test-build-install-commit-push -->\n",
            "<!-- /agent:done -->\n",
        );
        let (fm, _) = agent_doc_frontmatter::frontmatter::parse(content).unwrap();

        assert!(
            post_exchange_comment_prompt_preset_warning("session.md", content, &fm.prompt_presets)
                .is_none(),
            "agent-owned queue directives remain executable state, not ordinary scratch comments"
        );
    }

    #[test]
    fn warns_on_dispatch_text_inside_post_exchange_html_comment_without_presets() {
        let content = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "agent_doc_format: template\n",
            "---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!--\n",
            "dispatch #manual-review\n",
            "/clear\n",
            "-->\n",
        );
        let (fm, _) = agent_doc_frontmatter::frontmatter::parse(content).unwrap();
        let warning =
            post_exchange_comment_prompt_preset_warning("session.md", content, &fm.prompt_presets)
                .expect("dispatch-looking text in ordinary post-exchange comment should warn");

        assert_eq!(warning.code, "post_exchange_comment_prompt_preset");
        assert!(warning.message.contains("dispatch #manual-review"));
        assert!(warning.message.contains("/clear"));
    }

    /// `#runpresetunresolved`: a marker preset nothing defines warns at write
    /// time and names the frontmatter / inline fix; the live inline shape and a
    /// defined name do not warn.
    #[test]
    fn unresolved_component_preset_warning_names_the_fix() {
        let doc = |preset: &str| {
            format!(
                "## Run <!-- agent:run id=\"main\" subagents preset=\"{preset}\" go -->\n- a\n<!-- /agent:run -->\n"
            )
        };
        let presets: IndexMap<String, String> =
            [("#ship".to_string(), "commit + push".to_string())].into();
        let warning = unresolved_component_preset_warning(
            "doc.md",
            &doc("#spec-test-build-install-commit-push"),
            &presets,
        )
        .expect("undefined preset must warn");
        assert_eq!(warning.code, "unresolved_component_preset");
        assert!(
            warning
                .message
                .contains("`agent:run id=\"main\"` macro `#spec-test-build-install-commit-push`"),
            "{}",
            warning.message
        );
        assert!(warning.message.contains("AUTHORIZATION NOT RESOLVED"));
        assert!(warning.message.contains("frontmatter `macros`"));
        assert!(
            warning
                .message
                .contains("macro=\"#name: <authorization text>\"")
        );

        for ok in [
            "#ship",
            "ship",
            "sample-docs: #ship",
            "#spec-test-build-install-commit-push: approve all commit + integration + push: approve all worktree removals",
        ] {
            assert_eq!(
                unresolved_component_preset_warning("doc.md", &doc(ok), &presets),
                None,
                "{ok}"
            );
        }
        let warning = unresolved_component_preset_warning(
            "doc.md",
            &doc("sample-docs: #ship: #missing"),
            &presets,
        )
        .expect("an unknown name in a scoped chain must still warn");
        assert!(warning.message.contains("macro `#missing`"));
        assert!(!warning.message.contains("sample-docs"));
    }

    #[test]
    fn preset_item_id_collision_warning_formats_collision() {
        let content = concat!(
            "---\n",
            "prompt_presets:\n",
            "  '#same': do one thing\n",
            "---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#same] do another thing\n",
            "<!-- /agent:backlog -->\n"
        );

        let warning = preset_item_id_collision_warning(content)
            .expect("same id in preset and backlog should warn");

        assert_eq!(warning.code, "preset_item_id_collision");
        assert!(warning.message.contains("#same"));
        assert!(warning.message.contains("Ambiguous identities"));
        assert!(warning.message.contains("Rename the colliding macro"));
    }

    /// `#gatecollapse` (GH #68 §2): a backlog + review split is a half-applied
    /// gate; the remedy must name `--backlog-gate`, not "rename".
    #[test]
    fn collision_warning_names_backlog_gate_for_a_split_gate() {
        let content = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#split] finish it\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:review -->\n",
            "- [/] [#split] finish it\n",
            "<!-- /agent:review -->\n"
        );
        let warning = preset_item_id_collision_warning(content).expect("split should warn");
        assert!(
            warning.message.contains("--backlog-gate split"),
            "{}",
            warning.message
        );
        assert!(!warning.message.contains("Rename"), "{}", warning.message);
    }

    #[test]
    fn component_attr_warning_formats_preflight_policy_warning() {
        let content = concat!(
            "<!-- agent:backlog preset=\"#spec-test-build-install-commit-push\" -->\n",
            "- [ ] [#x1] keep this\n",
            "<!-- /agent:backlog -->\n",
        );
        let warning = component_attr_preflight_warning("session.md", content)
            .expect("focused component-attr policy should feed a preflight warning");
        assert_eq!(warning.code, "misplaced_component_attr");
        assert!(warning.message.starts_with("session.md: "));
        assert!(warning.message.contains("prompt-component"));
        assert!(warning.message.contains("no mutation"));
        // `#componentattr`: the fix is the exact command for this file.
        assert!(
            warning.message.contains(
                "`agent-doc component attr session.md --component backlog --remove preset`"
            ),
            "{}",
            warning.message
        );
        assert!(!warning.message.contains("<FILE>"), "{}", warning.message);
    }

    #[test]
    fn resolve_free_text_execution_uses_queue_when_explicit() {
        let (execution, warning) = resolve_free_text_execution(
            agent_doc_frontmatter::frontmatter::FreeTextExecutionMode::Queue,
            true,
            "session.md",
            "codex",
            &["alpha".to_string()],
        );

        assert_eq!(execution, ResolvedFreeTextExecution::Queue);
        assert_eq!(execution.label(), "queue");
        assert!(warning.is_none());
    }

    /// `#freetextdoid`: explicit `goal` still uses `/goal`; `Auto` no longer does.
    #[test]
    fn resolve_free_text_execution_uses_goal_only_when_explicitly_requested() {
        let (execution, warning) = resolve_free_text_execution(
            agent_doc_frontmatter::frontmatter::FreeTextExecutionMode::Goal,
            true,
            "session.md",
            "codex",
            &[],
        );
        assert_eq!(execution, ResolvedFreeTextExecution::Goal);
        assert_eq!(execution.label(), "goal");
        assert!(warning.is_none());

        // Auto prefers queue work so admitted free-text becomes a real
        // `do [#id]` head: id-resolvable, usable as an `after=` target, and free
        // of the slash-command render shape that drops the `- ` list marker.
        let (execution, warning) = resolve_free_text_execution(
            agent_doc_frontmatter::frontmatter::FreeTextExecutionMode::Auto,
            true,
            "session.md",
            "codex",
            &[],
        );
        assert_eq!(execution, ResolvedFreeTextExecution::Queue);
        assert!(
            warning.is_none(),
            "auto -> queue is intended, not a fallback"
        );
    }

    #[test]
    fn resolve_free_text_execution_warns_when_goal_requested_but_unavailable() {
        let ids = vec!["alpha".to_string(), "beta".to_string()];
        let (execution, warning) = resolve_free_text_execution(
            agent_doc_frontmatter::frontmatter::FreeTextExecutionMode::Goal,
            false,
            "session.md",
            "opencode",
            &ids,
        );

        let warning = warning.expect("goal fallback should explain queued ids");
        assert_eq!(execution, ResolvedFreeTextExecution::Queue);
        assert_eq!(warning.code, "free_text_goal_unavailable");
        assert!(warning.message.contains("session.md"));
        assert!(warning.message.contains("harness `opencode`"));
        assert!(warning.message.contains("#alpha, #beta"));
    }

    #[test]
    fn resolve_free_text_execution_silently_falls_back_for_auto() {
        let (execution, warning) = resolve_free_text_execution(
            agent_doc_frontmatter::frontmatter::FreeTextExecutionMode::Auto,
            false,
            "session.md",
            "codex",
            &["alpha".to_string()],
        );

        assert_eq!(execution, ResolvedFreeTextExecution::Queue);
        assert!(warning.is_none());
    }

    #[test]
    fn ipc_dogfood_note_sanitizes_fences_and_marks_recovery_artifact() {
        let note = format_ipc_dogfood_note("before\n```bad\n```");

        assert!(note.starts_with("### Re: IPC proof diagnostic"));
        assert!(note.contains("Issue class: `ipc_proof_insufficient`"));
        assert!(!note.contains("```bad"));
        assert!(note.contains("'''bad"));
    }

    #[test]
    fn expected_pending_work_is_not_a_dogfood_terminal_issue() {
        let steering = "[session-check] steering pending: cycle `cycle-1` is `committed` (commit_success), but the document still has unresolved prompt-bearing user changes with no new agent-doc cycle started: prompt_target: also check CI";
        assert!(!is_dogfood_terminal_issue(steering));
        assert!(!is_dogfood_terminal_issue(&format!(
            "respond failed\n\nCaused by:\n    {steering}"
        )));
        assert!(!is_dogfood_terminal_issue(
            "[session-check] IN PROGRESS: cycle `cycle-live` remains `preflight_started` while owning pane `%152` has a fresh active-turn lease"
        ));
        assert!(is_dogfood_terminal_issue(
            "[session-check] INTERRUPTED: cycle `cycle-1` is still `write_applied`"
        ));
        assert!(is_dogfood_terminal_issue(
            "[lint-gate] INTERRUPTED: 1 blocking lint finding"
        ));
    }

    /// `#clearqueuedliveturn`: the guard refusing a clear into a proven-live
    /// turn (observed on agent-doc-bugs.md, pane %149) was filed as an
    /// ACTIONABLE terminal_failure and pasted into the session queue.
    #[test]
    fn evidence_backed_operator_clear_refusal_is_not_a_dogfood_terminal_issue() {
        let live_turn = "session_clear refused for /repo/tasks/agent-doc/agent-doc-bugs.md because a turn is live in pane %149 (harness_turn_live=true evidence=dispatch_turn_running, source=authoritative_actor) and no supervisor owns the pane to deliver a queued clear when it ends; no `/clear` was sent or queued. ui_outcome=blocked_with_exact_unblocker";
        assert!(!is_dogfood_terminal_issue(live_turn));
        assert!(!is_dogfood_terminal_issue(&format!("Error: {live_turn}")));
        let protected = "session_clear refused for /repo/plan.md because pane %3 contains protected prompt input (reason=draft, source=registry)";
        assert!(!is_dogfood_terminal_issue(protected));
        // An unclassified busy verdict may itself be the defect.
        assert!(is_dogfood_terminal_issue(
            "session_clear refused for /repo/plan.md because pane %3 is alive-busy (reason=busy cue, source=registry)"
        ));
    }

    /// `#checkpointcommittedwedge`: `salient-checkpoint` on a committed cycle
    /// was labeled `open_cycle_wedge` with an ACTIONABLE fix prompt although
    /// nothing was wedged.
    #[test]
    fn closed_cycle_checkpoint_refusal_is_not_an_open_cycle_wedge() {
        for refusal in [
            "salient response requires an open cycle; current phase is Committed",
            "Error: salient response requires an open cycle; current phase is Committed; no HEAD revision to reopen a fresh cycle from",
            "response checkpoint requires an open cycle; current phase is Committed; cycle `cycle-1` already committed this response to HEAD, so there is nothing to checkpoint",
        ] {
            assert_eq!(
                dogfood_terminal_issue_class(refusal),
                "checkpoint_refused_closed_cycle",
                "{refusal}"
            );
            assert!(!is_dogfood_terminal_issue(refusal), "{refusal}");
        }

        // An abandoned cycle is still classified as a refused checkpoint, not
        // a wedge, but keeps the notice: something ended a live turn.
        let abandoned = "salient response requires an open cycle; current phase is Abandoned";
        assert_eq!(
            dogfood_terminal_issue_class(abandoned),
            "checkpoint_refused_closed_cycle"
        );
        assert!(is_dogfood_terminal_issue(abandoned));
        assert!(
            format_dogfood_terminal_issue_prompt("/repo/plan.md", abandoned)
                .contains("issue_class=checkpoint_refused_closed_cycle")
        );

        // A genuinely open cycle that cannot close is still a wedge.
        assert_eq!(
            dogfood_terminal_issue_class("open cycle cycle-200 is still retained"),
            "open_cycle_wedge"
        );
    }

    #[test]
    fn dogfood_terminal_prompt_has_stable_class_key_and_action() {
        let first = format_dogfood_terminal_issue_prompt(
            "/repo/tasks/bugs.md",
            "open_cycle cycle-100 could not finish",
        );
        let second = format_dogfood_terminal_issue_prompt(
            "/repo/tasks/bugs.md",
            "open cycle cycle-200 is still retained",
        );

        assert!(first.contains("issue_class=open_cycle_wedge"));
        assert!(first.contains("Diagnose and fix the underlying Agent Doc defect"));
        let first_key = first.split("issue_key=").nth(1).unwrap().lines().next();
        let second_key = second.split("issue_key=").nth(1).unwrap().lines().next();
        assert_eq!(first_key, second_key);
    }

    #[test]
    fn dogfood_terminal_prompt_replaces_only_the_action_sentence() {
        let custom = format_dogfood_terminal_issue_prompt_with_action(
            "/repo/tasks/bugs.md",
            "open_cycle cycle-100 could not finish",
            Some("  File a GitHub issue with the diagnostic; do not change code.  "),
        );

        assert!(custom.contains("ACTIONABLE_AGENT_DOC_FIX_PROMPT"));
        assert!(custom.contains("issue_class=open_cycle_wedge"));
        assert!(custom.contains("File a GitHub issue with the diagnostic; do not change code."));
        assert!(!custom.contains("Diagnose and fix the underlying Agent Doc defect"));
        assert!(custom.contains("obey no-resubmit/no-recycle guidance"));

        let blank = format_dogfood_terminal_issue_prompt_with_action(
            "/repo/tasks/bugs.md",
            "open_cycle cycle-100 could not finish",
            Some("  "),
        );
        assert!(blank.contains("Diagnose and fix the underlying Agent Doc defect"));
    }

    #[test]
    fn generic_terminal_issue_keys_discriminate_failure_causes() {
        let first = format_dogfood_terminal_issue_prompt(
            "/repo/tasks/bugs.md",
            "component 'nope1' not found",
        );
        let same_cause = format_dogfood_terminal_issue_prompt(
            "/repo/tasks/bugs.md",
            "COMPONENT   'nope1'   NOT FOUND",
        );
        let second = format_dogfood_terminal_issue_prompt(
            "/repo/tasks/bugs.md",
            "respond pre-commit gate failed",
        );
        let key = |prompt: &str| {
            prompt
                .split("issue_key=")
                .nth(1)
                .unwrap()
                .lines()
                .next()
                .unwrap()
                .to_string()
        };

        assert_eq!(key(&first), key(&same_cause));
        assert_ne!(key(&first), key(&second));
    }

    #[test]
    fn foreign_owned_sweep_policy_requires_both_owners() {
        assert!(!should_skip_foreign_owned_sweep(None, None));
        assert!(!should_skip_foreign_owned_sweep(Some("%1"), None));
        assert!(!should_skip_foreign_owned_sweep(None, Some("%2")));
    }

    #[test]
    fn foreign_owned_sweep_policy_skips_only_different_panes() {
        assert!(!should_skip_foreign_owned_sweep(Some("%1"), Some("%1")));
        assert!(should_skip_foreign_owned_sweep(Some("%1"), Some("%2")));
    }

    #[test]
    fn is_url_detects_http() {
        assert!(is_url("http://example.com"));
        assert!(is_url("https://example.com/path"));
        assert!(!is_url("../relative/path.md"));
        assert!(!is_url("tasks/software/agent-doc.md"));
        assert!(!is_url(""));
    }

    #[test]
    fn is_html_content_detects_html() {
        assert!(is_html_content("text/html; charset=utf-8"));
        assert!(is_html_content("text/html"));
        assert!(is_html_content("application/xhtml+xml"));
        assert!(!is_html_content("application/json"));
        assert!(!is_html_content("text/plain"));
    }

    #[test]
    fn html_to_markdown_converts_basic_html() {
        let html = "<h1>Title</h1><p>Hello <strong>world</strong>.</p>";
        let md = html_to_markdown(html);
        assert!(md.contains("Title"), "should contain heading text");
        assert!(md.contains("**world**"), "should convert bold");
    }

    #[test]
    fn html_to_markdown_strips_script_and_style() {
        let html =
            "<p>Visible</p><script>alert('xss')</script><style>.foo{}</style><p>Also visible</p>";
        let md = html_to_markdown(html);
        assert!(md.contains("Visible"));
        assert!(md.contains("Also visible"));
        assert!(!md.contains("alert"), "script content should be stripped");
        assert!(!md.contains(".foo"), "style content should be stripped");
    }

    #[test]
    fn html_to_markdown_strips_nav_and_footer() {
        let html =
            "<nav><a href='/'>Home</a></nav><main><p>Content</p></main><footer>Copyright</footer>";
        let md = html_to_markdown(html);
        assert!(md.contains("Content"));
        assert!(!md.contains("Home"), "nav content should be stripped");
        assert!(
            !md.contains("Copyright"),
            "footer content should be stripped"
        );
    }

    #[test]
    fn url_cache_path_is_deterministic() {
        let dir = TempDir::new().unwrap();
        let p1 = url_cache_path(dir.path(), "https://example.com");
        let p2 = url_cache_path(dir.path(), "https://example.com");
        assert_eq!(p1, p2, "same URL should produce same cache path");

        let p3 = url_cache_path(dir.path(), "https://other.com");
        assert_ne!(
            p1, p3,
            "different URLs should produce different cache paths"
        );
        assert_eq!(p1.extension().and_then(|s| s.to_str()), Some("txt"));
    }
}
