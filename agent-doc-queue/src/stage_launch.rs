//! Cross-vendor launch of an `agent=` stage (`#stageagentharness`).
//!
//! A ` |>` stage (or a queue / preset / frontmatter default) may name the
//! harness that runs its worker. A coordinator on that same harness spawns the
//! worker with its native tool. A coordinator on another harness cannot: a
//! Claude Code `Agent` is always a Claude worker and a Codex `spawn_agent`
//! always a Codex worker. For that case `agent-doc queue launch` starts the
//! named harness's worker (`codex exec`, `claude -p`) as the worker,
//! binds it to the claim generation, and feeds its report to
//! `queue report-complete`.
//!
//! This module is the pure half: when a launch is required, the prompt the
//! headless worker receives, the effort flags each harness takes, the child
//! environment it must not inherit, and the worker identity it is bound under.

use crate::worker_quota::quota_harness_key;

/// True when a coordinator running on `coordinator` must use
/// `agent-doc queue launch` for a worker on `agent` instead of its native
/// spawn tool. An unknown coordinator (`default`, empty) cannot spawn a named
/// harness natively, so it launches too.
pub fn launch_required(coordinator: &str, agent: &str) -> bool {
    let agent = quota_harness_key(agent);
    if agent.is_empty() {
        return false;
    }
    quota_harness_key(coordinator) != agent
}

/// The coordinator's harness, from `agent_doc_model_tier::detect_harness`
/// (`claude-code`, `codex`, `grok`, `opencode`, `default`), keyed like a
/// worker harness (`claude`, `codex`, ...).
pub fn coordinator_harness_key(detected: &str) -> String {
    quota_harness_key(detected)
}

/// Headless program a launch runs for `agent`, for messages.
pub fn headless_program_label(agent: &str) -> &'static str {
    match quota_harness_key(agent).as_str() {
        "codex" => "codex exec",
        "grok" => "grok --prompt-file",
        "opencode" => "opencode run",
        _ => "claude -p",
    }
}

/// How the headless harness handles tool permissions, for the brief.
fn permission_note(agent: &str) -> &'static str {
    match quota_harness_key(agent).as_str() {
        "codex" => {
            "Codex runs non-interactively with agent-doc's headless Codex arguments (`exec --json -s workspace-write` plus the document's workspace `--add-dir` roots, unless the agent-doc config names other `[agents.codex]` args): no approval prompt can reach a person"
        }
        "grok" => {
            "Grok Build runs non-interactively with its configured tool permissions; there is no person to answer an approval prompt"
        }
        "opencode" => {
            "OpenCode runs non-interactively with its configured tool permissions and external-directory policy; there is no person to answer an approval prompt"
        }
        _ => {
            "Claude runs non-interactively with agent-doc's headless Claude arguments (`-p --output-format json --permission-mode acceptEdits` plus the document's workspace `--add-dir` roots, unless the agent-doc config names other `[agents.claude]` args): a tool your settings do not allow is denied, not prompted"
        }
    }
}

/// The section appended to the operator-authorization preamble for a headless
/// cross-vendor worker. It replaces the native hand-back channel: the worker's
/// final message is its report.
pub fn headless_brief_addendum(agent: &str) -> String {
    let program = headless_program_label(agent);
    let permissions = permission_note(agent);
    format!(
        "\nHeadless cross-vendor launch (`#stageagentharness`): `agent-doc queue launch` started you as a headless `{program}` worker for a coordinator on another harness. \
There is no parent-message channel, no hand-back tool, and no person in this session: your FINAL message is your complete report, in the report shape above, and agent-doc feeds it verbatim to `agent-doc queue report-complete` for this exact claim generation when you exit. \
Do not run `agent-doc queue start`, `queue report-complete`, `queue release`, or `queue freeze` for this item yourself; the launcher owns the binding and the closeout. \
End the final message with the result-class block the launcher passes to `queue report-complete`, one `key: value` per line: `{RESULT_CLASS_KEY}: prose-only` when the result carries no repository change, or `{RESULT_CLASS_KEY}: repository` followed by `source-repo: <absolute path>`, `source-sha: <commit>`, `sink-repo: <absolute path>`, `sink-ref: <ref holding the commit, e.g. refs/remotes/origin/main>` and, when known, `worktree:`, `branch:`, `base-sha:`, `pushed-ref:`, `publication-state: local|published|published+local`. A report without a valid block stays report-owed for the coordinator. \
Permissions: {permissions}. Never retry a denied action with a flag that bypasses approvals or the sandbox. Return the blocked action, its inputs and scope under `Coordinator action fallback`, or the operator-request packet, in your final message; the coordinator performs it or presents it. \
Wait for every external condition in the foreground: the run ends with your final message, and an interim note ends the worker.\n"
    )
}

/// The hub forwards the native child's result verbatim, including the same
/// binary-readable delivery proof used by the standalone launchers.
pub fn native_hub_prompt(preamble: &str, context: Option<&str>) -> String {
    let mut prompt = preamble.trim_end().to_owned();
    if let Some(context) = context.map(str::trim).filter(|context| !context.is_empty()) {
        prompt.push_str("\n\nCoordinator context for this item (not operator words):\n\n");
        prompt.push_str(context);
    }
    prompt.push_str(&format!(
        "\n\nThe Codex hub will collect your exact native final handback. End it with the result-class block, one key per line: `{RESULT_CLASS_KEY}: prose-only` if there are no repository changes. Otherwise use `{RESULT_CLASS_KEY}: repository` followed by `source-repo:`, `source-sha:`, `sink-repo:`, and `sink-ref:` with the exact paths, commit and ref. Include `worktree:`, `branch:`, `base-sha:`, `pushed-ref:`, and `publication-state:` when known. The launcher owns all claim lifecycle commands.\n"
    ));
    prompt
}

/// The key that opens a headless worker's result-class block.
pub const RESULT_CLASS_KEY: &str = "agent-doc-result";

/// The provenance keys of a `repository` result class, with the
/// `queue report-complete` flag each maps to and whether it is required.
const REPOSITORY_KEYS: [(&str, &str, bool); 9] = [
    ("source-repo", "--source-repo", true),
    ("source-sha", "--source-sha", true),
    ("sink-repo", "--sink-repo", true),
    ("sink-ref", "--sink-ref", true),
    ("worktree", "--worktree", false),
    ("branch", "--branch", false),
    ("base-sha", "--base-sha", false),
    ("pushed-ref", "--pushed-ref", false),
    ("publication-state", "--publication-state", false),
];

fn strip_line_markup(line: &str) -> &str {
    let line = line.trim();
    let line = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line);
    line.trim()
}

fn clean_value(value: &str) -> String {
    value
        .trim()
        .trim_matches('`')
        .trim_matches('"')
        .trim()
        .to_string()
}

/// The `queue report-complete` result-class flags a headless worker's final
/// message declares in its last `agent-doc-result:` block: `--prose-only`, or
/// the repository provenance flags. `Err` says why the block is missing or
/// incomplete; the launcher then leaves the report owed to the coordinator.
pub fn result_class_args(report: &str) -> Result<Vec<String>, String> {
    let lines = report.lines().collect::<Vec<_>>();
    let start = lines
        .iter()
        .rposition(|line| {
            strip_line_markup(line)
                .strip_prefix(RESULT_CLASS_KEY)
                .is_some_and(|rest| rest.trim_start().starts_with(':'))
        })
        .ok_or_else(|| format!("the report has no `{RESULT_CLASS_KEY}:` result-class block"))?;
    let class = clean_value(
        strip_line_markup(lines[start])[RESULT_CLASS_KEY.len()..]
            .trim_start()
            .trim_start_matches(':'),
    );
    match class.as_str() {
        "prose-only" => return Ok(vec!["--prose-only".to_string()]),
        "repository" => {}
        other => {
            return Err(format!(
                "`{RESULT_CLASS_KEY}: {other}` is not a result class; expected `prose-only` or `repository`"
            ));
        }
    }
    let mut values: Vec<Option<String>> = vec![None; REPOSITORY_KEYS.len()];
    for line in &lines[start + 1..] {
        let line = strip_line_markup(line);
        if line.is_empty() || line.starts_with("```") {
            break;
        }
        let Some((key, value)) = line.split_once(':') else {
            break;
        };
        let key = key.trim().trim_matches('`').to_ascii_lowercase();
        if let Some(index) = REPOSITORY_KEYS.iter().position(|(name, _, _)| *name == key) {
            let value = clean_value(value);
            if !value.is_empty() {
                values[index] = Some(value);
            }
        }
    }
    let missing = REPOSITORY_KEYS
        .iter()
        .zip(&values)
        .filter(|((_, _, required), value)| *required && value.is_none())
        .map(|((name, _, _), _)| format!("`{name}`"))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(format!(
            "the `{RESULT_CLASS_KEY}: repository` block is missing {}",
            missing.join(", ")
        ));
    }
    Ok(REPOSITORY_KEYS
        .iter()
        .zip(values)
        .filter_map(|((_, flag, _), value)| value.map(|value| [flag.to_string(), value]))
        .flatten()
        .collect())
}

/// The complete prompt of a headless cross-vendor worker: the verbatim
/// preamble, any coordinator context (never operator words), then the
/// headless addendum.
pub fn headless_prompt(preamble: &str, agent: &str, coordinator_context: Option<&str>) -> String {
    let mut prompt = preamble.to_string();
    if !prompt.ends_with('\n') {
        prompt.push('\n');
    }
    if let Some(context) = coordinator_context
        .map(str::trim)
        .filter(|context| !context.is_empty())
    {
        prompt.push_str("\n---\n\nCoordinator context for this item (not operator words):\n\n");
        prompt.push_str(context);
        prompt.push('\n');
    }
    prompt.push_str(&headless_brief_addendum(agent));
    prompt
}

/// `#agentownagent`: the detached tmux session an interactive launch runs
/// in: `adw-<item slug>-g<N>`, never a name an operator session uses.
pub fn launch_session_name(item: &str, generation: u64) -> String {
    let slug = crate::launch_journal::attempt_slug(item);
    let slug: String = slug.chars().take(40).collect();
    format!("adw-{}-g{generation}", slug.trim_end_matches('-'))
}

/// Whether this harness accepts a separate flag for each workspace root.
pub fn supports_add_dirs(agent: &str) -> bool {
    matches!(
        quota_harness_key(agent).as_str(),
        "claude" | "codex" | "grok"
    )
}

/// `#agentownagent`: the interactive TUI arguments of a launched worker (no
/// headless flags): the harness's normal workspace sandbox, the resolved
/// model and effort, and each writable root.
pub fn interactive_args(
    agent: &str,
    model: Option<&str>,
    effort: Option<&str>,
    add_dirs: &[String],
) -> Vec<String> {
    let mut args = Vec::new();
    match quota_harness_key(agent).as_str() {
        "codex" => {
            args.extend(["--sandbox".to_string(), "workspace-write".to_string()]);
        }
        "claude" => {
            args.extend(["--permission-mode".to_string(), "acceptEdits".to_string()]);
        }
        _ => {}
    }
    if let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) {
        args.extend(["--model".to_string(), model.to_string()]);
    }
    args.extend(effort_args(agent, effort));
    if supports_add_dirs(agent) {
        for dir in add_dirs {
            args.extend(["--add-dir".to_string(), dir.clone()]);
        }
    }
    args
}

/// `#agentownagent`: the section appended to the preamble for a worker
/// launched as an interactive TUI in its own tmux session. Its hand-back is
/// the report file; the launcher reports it when the composer goes idle.
pub fn interactive_brief_addendum(agent: &str, session: &str, report_path: &str) -> String {
    let program = quota_harness_key(agent);
    format!(
        "\nCross-vendor launch in its own agent (`#agentownagent`): `agent-doc queue launch` started you as an interactive `{program}` worker in the detached tmux session `{session}` for a coordinator on another harness. The operator may attach to watch or answer an approval prompt. \
There is no parent-message channel or hand-back tool: your hand-back is the report FILE `{report_path}`. When the work is complete (or blocked), write your complete report there in the report shape above, then stop and leave the composer idle. agent-doc sees the file and the idle composer, feeds the file verbatim to `agent-doc queue report-complete` for this exact claim generation, and closes this session. Write the file once, at the end: a file present while you are idle is your final report. \
Do not run `agent-doc queue start`, `queue report-complete`, `queue release`, or `queue freeze` for this item yourself; the launcher owns the binding and the closeout. \
End the report with the result-class block the launcher passes to `queue report-complete`, one `key: value` per line: `{RESULT_CLASS_KEY}: prose-only` when the result carries no repository change, or `{RESULT_CLASS_KEY}: repository` followed by `source-repo: <absolute path>`, `source-sha: <commit>`, `sink-repo: <absolute path>`, `sink-ref: <ref holding the commit, e.g. refs/remotes/origin/main>` and, when known, `worktree:`, `branch:`, `base-sha:`, `pushed-ref:`, `publication-state: local|published|published+local`. A report without a valid block stays report-owed for the coordinator. \
Never retry a denied action with a flag that bypasses approvals or the sandbox; put the blocked action, its inputs and scope under `Coordinator action fallback`, or the operator-request packet, in the report. \
Wait for every external condition in the foreground: an idle composer with no report file is read as a stopped worker.\n"
    )
}

/// `#agentownagent`: the complete first prompt of an interactive worker.
pub fn interactive_prompt(
    preamble: &str,
    agent: &str,
    coordinator_context: Option<&str>,
    session: &str,
    report_path: &str,
) -> String {
    let mut prompt = preamble.to_string();
    if !prompt.ends_with('\n') {
        prompt.push('\n');
    }
    if let Some(context) = coordinator_context
        .map(str::trim)
        .filter(|context| !context.is_empty())
    {
        prompt.push_str("\n---\n\nCoordinator context for this item (not operator words):\n\n");
        prompt.push_str(context);
        prompt.push('\n');
    }
    prompt.push_str(&interactive_brief_addendum(agent, session, report_path));
    prompt
}

/// Harness arguments that carry a resolved reasoning effort.
pub fn effort_args(agent: &str, effort: Option<&str>) -> Vec<String> {
    let Some(effort) = effort.map(str::trim).filter(|effort| !effort.is_empty()) else {
        return Vec::new();
    };
    match quota_harness_key(agent).as_str() {
        "codex" => vec![
            "-c".to_string(),
            format!("model_reasoning_effort=\"{effort}\""),
        ],
        "claude" => vec!["--effort".to_string(), effort.to_string()],
        _ => Vec::new(),
    }
}

/// Environment a headless worker must not inherit from its coordinator.
///
/// Every harness identity key (`agent_doc_model_tier::detect_harness`), so the
/// child's own agent-doc commands see the child's harness, not the
/// coordinator's; and `TMUX_PANE`, so the child never borrows the
/// coordinator pane's execution authority.
pub const CHILD_ENV_REMOVALS: &[&str] = &[
    "GROK_SESSION_ID",
    "CLAUDE_CODE_SESSION",
    "CLAUDE_CODE",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SSE_PORT",
    "CODEX_SESSION",
    "CODEX_THREAD_ID",
    "CODEX_CLI",
    "CODEX",
    "OPENCODE_CLIENT",
    "OPENCODE",
    "TMUX_PANE",
];

/// The worker identity `queue start` binds: the launcher process supervises
/// the headless child for its whole life, so its pid names the worker.
pub fn launch_worker_id(agent: &str, launcher_pid: u32) -> String {
    format!("queue-launch:{}:{launcher_pid}", quota_harness_key(agent))
}

/// Preserve the hub's exact native id as well as the launcher that monitors it.
pub fn hub_worker_id(launcher_pid: u32, native_worker: &str) -> String {
    format!("queue-launch:codex:{launcher_pid}:{native_worker}")
}

pub fn hub_native_worker(worker_id: &str) -> Option<&str> {
    let (pid, native) = worker_id
        .strip_prefix("queue-launch:codex:")?
        .split_once(':')?;
    pid.parse::<u32>().ok()?;
    (!native.is_empty()).then_some(native)
}

/// True for a worker id [`launch_worker_id`] made.
pub fn is_launch_worker_id(worker_id: &str) -> bool {
    worker_id.starts_with("queue-launch:")
}

/// `#agentownagent`: how a coordinator runs a launch so the main agent sees
/// it: the launch in the background and its `queue watch` under a monitor.
/// `launch` already has its generation (or the `<generation>` placeholder
/// the caller explains).
pub fn launch_and_watch_guidance(launch: &str, watch: Option<&str>) -> String {
    match watch {
        Some(watch) => format!(
            "run `{launch}` in the background (Claude Code: Bash `run_in_background`) and attach `{watch}` to `Monitor` (or another background task) so each worker step reaches you and you are notified when it exits; a coordinator without a background facility adds `--detach` to the launch and runs the watch when it needs the progress"
        ),
        None => format!(
            "run `{launch}` in the background (Claude Code: Bash `run_in_background`; elsewhere add `--detach`)"
        ),
    }
}

/// The launcher pid a [`launch_worker_id`] names.
pub fn launch_worker_pid(worker_id: &str) -> Option<u32> {
    worker_id
        .strip_prefix("queue-launch:")?
        .split(':')
        .nth(1)?
        .parse()
        .ok()
}

/// The harness a [`launch_worker_id`] names.
pub fn launch_worker_harness(worker_id: &str) -> Option<String> {
    let (harness, _) = worker_id.strip_prefix("queue-launch:")?.split_once(':')?;
    (!harness.is_empty()).then(|| harness.to_string())
}

/// The `queue freeze` reason when the headless child ended without a report.
pub fn no_result_freeze_reason(agent: &str, detail: &str) -> String {
    let detail = detail.trim();
    let detail = if detail.chars().count() > 600 {
        let tail: String = detail
            .chars()
            .rev()
            .take(600)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("...{tail}")
    } else {
        detail.to_string()
    };
    format!(
        "headless `{}` worker ended without a result (#stageagentharness): {detail}",
        headless_program_label(agent)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_launches_get_their_own_session_args_and_report_file() {
        assert_eq!(
            launch_session_name("do [#abc] fix it", 2),
            "adw-do-abc-fix-it-g2"
        );
        assert!(launch_session_name(&"y".repeat(200), 1).len() <= 48);
        assert_eq!(
            interactive_args("codex", Some("gpt-5"), Some("high"), &["/w".to_string()]),
            vec![
                "--sandbox",
                "workspace-write",
                "--model",
                "gpt-5",
                "-c",
                "model_reasoning_effort=\"high\"",
                "--add-dir",
                "/w"
            ]
        );
        assert_eq!(
            interactive_args("claude", None, None, &[]),
            vec!["--permission-mode", "acceptEdits"]
        );
        assert_eq!(
            interactive_args("grok", Some("grok-4.7"), None, &["/w".to_string()]),
            vec!["--model", "grok-4.7", "--add-dir", "/w"]
        );
        assert_eq!(
            interactive_args(
                "opencode",
                Some("provider/model"),
                None,
                &["/w".to_string()]
            ),
            vec!["--model", "provider/model"]
        );
        let prompt = interactive_prompt("pre", "codex", Some("ctx"), "adw-x-g1", "/r.md");
        assert!(prompt.starts_with("pre\n"), "{prompt}");
        assert!(prompt.contains("not operator words):\n\nctx\n"), "{prompt}");
        assert!(prompt.contains("report FILE `/r.md`"), "{prompt}");
        assert!(prompt.contains("tmux session `adw-x-g1`"), "{prompt}");
        assert!(
            !prompt.contains("bypass approvals or the sandbox;") || prompt.contains("Never retry")
        );
    }

    #[test]
    fn launch_is_required_only_across_harnesses() {
        let harnesses = crate::stage_harness::STAGE_AGENT_HARNESSES;
        for coordinator in harnesses {
            for worker in harnesses {
                assert_eq!(launch_required(coordinator, worker), coordinator != worker);
            }
            assert!(launch_required("default", coordinator));
        }
        assert!(!launch_required("claude-code", "claude"));
        assert!(!launch_required("grok-build", "grok"));
        assert!(!launch_required("claude-code", ""));
    }

    #[test]
    fn the_headless_prompt_keeps_the_preamble_verbatim_and_replaces_the_hand_back() {
        let prompt = headless_prompt(
            "[agent-doc] operator authorization\nQueue item (verbatim):\n> x",
            "codex",
            Some("worktree: /w/x"),
        );
        assert!(prompt.starts_with("[agent-doc] operator authorization\nQueue item"));
        assert!(
            prompt.contains(
                "Coordinator context for this item (not operator words):\n\nworktree: /w/x"
            )
        );
        assert!(prompt.contains("headless `codex exec` worker"));
        assert!(prompt.contains("your FINAL message is your complete report"));
        assert!(prompt.contains("Do not run `agent-doc queue start`, `queue report-complete`"));
        assert!(prompt.contains("-s workspace-write"));
        assert!(!prompt.contains("dangerously"));
        let claude = headless_prompt("brief", "claude", None);
        assert!(claude.contains("headless `claude -p` worker"));
        assert!(claude.contains("--permission-mode acceptEdits"));
        assert!(!claude.contains("Coordinator context"));
    }

    #[test]
    fn the_result_class_block_maps_to_report_complete_flags() {
        assert_eq!(
            result_class_args("**Summary** done\n\nagent-doc-result: prose-only\n"),
            Ok(vec!["--prose-only".to_string()])
        );
        let report = "**Summary** shipped\n\n```\nagent-doc-result: repository\nsource-repo: /w/x/agent-doc\nsource-sha: `abc1234`\nsink-repo: /w/x/agent-doc\nsink-ref: refs/remotes/origin/main\npushed-ref: refs/heads/main\npublication-state: published\n```\n";
        assert_eq!(
            result_class_args(report).unwrap(),
            [
                "--source-repo",
                "/w/x/agent-doc",
                "--source-sha",
                "abc1234",
                "--sink-repo",
                "/w/x/agent-doc",
                "--sink-ref",
                "refs/remotes/origin/main",
                "--pushed-ref",
                "refs/heads/main",
                "--publication-state",
                "published",
            ]
            .map(str::to_string)
            .to_vec()
        );
        // The last block wins: a quoted example earlier does not.
        let quoted = "e.g. agent-doc-result: repository\n\nagent-doc-result: prose-only";
        assert_eq!(
            result_class_args(quoted),
            Ok(vec!["--prose-only".to_string()])
        );
        let err = result_class_args("no block").unwrap_err();
        assert!(err.contains("no `agent-doc-result:`"), "{err}");
        let err = result_class_args("agent-doc-result: repository\nsource-repo: /r\n").unwrap_err();
        assert!(
            err.contains("`source-sha`, `sink-repo`, `sink-ref`"),
            "{err}"
        );
        let err = result_class_args("agent-doc-result: done").unwrap_err();
        assert!(err.contains("is not a result class"), "{err}");
    }

    #[test]
    fn effort_maps_to_each_harness_flag() {
        assert_eq!(
            effort_args("codex", Some("high")),
            vec![
                "-c".to_string(),
                "model_reasoning_effort=\"high\"".to_string()
            ]
        );
        assert_eq!(
            effort_args("claude", Some("xhigh")),
            vec!["--effort".to_string(), "xhigh".to_string()]
        );
        assert!(effort_args("codex", None).is_empty());
        assert!(effort_args("codex", Some(" ")).is_empty());
    }

    #[test]
    fn the_child_never_inherits_a_harness_identity_or_the_coordinator_pane() {
        for key in [
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION",
            "CODEX_THREAD_ID",
            "CODEX_SESSION",
            "GROK_SESSION_ID",
            "TMUX_PANE",
        ] {
            assert!(CHILD_ENV_REMOVALS.contains(&key), "{key}");
        }
        assert!(!CHILD_ENV_REMOVALS.contains(&"TMUX"));
    }

    #[test]
    fn worker_ids_and_freeze_reasons_name_the_harness() {
        assert_eq!(
            launch_worker_id("claude-code", 42),
            "queue-launch:claude:42"
        );
        assert!(is_launch_worker_id("queue-launch:codex:7"));
        assert!(!is_launch_worker_id("agent-abc"));
        assert_eq!(launch_worker_pid("queue-launch:codex:7"), Some(7));
        assert_eq!(
            launch_worker_harness("queue-launch:codex:7").as_deref(),
            Some("codex")
        );
        assert_eq!(launch_worker_pid("agent-abc"), None);
        assert_eq!(launch_worker_harness("queue-launch::7"), None);
        let reason = no_result_freeze_reason("codex", &"x".repeat(2000));
        assert!(reason.starts_with("headless `codex exec` worker ended without a result"));
        assert!(reason.len() < 800, "{}", reason.len());
    }
}
