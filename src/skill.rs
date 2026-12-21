//! # Module: skill
//!
//! ## Spec
//! - Bundles SKILL.md into the binary at compile time via `include_str!`.
//! - `install()` writes the bundled SKILL.md to `.claude/skills/agent-doc/SKILL.md`
//!   under the git superproject root (or toplevel if not a submodule).
//! - `install_at(root)` accepts an explicit root override; used by tests.
//! - `install_and_check_updated()` installs and returns `true` if the file was
//!   absent or stale, `false` if already up to date.
//! - `check()` / `check_at(root)` verify the installed skill matches the bundled
//!   version; exit code 1 if out of date.
//! - Install is idempotent: calling it multiple times with identical content is a no-op.
//! - When CWD is inside a git submodule, resolves to the superproject root so that
//!   the skill file lands in the workspace root that Claude Code actually reads.
//! - Claude/Codex/OpenCode installed instructions are rendered from one shared source
//!   surface; only harness-specific invocation wording and frontmatter
//!   description may differ.
//!
//! ## Agentic Contracts
//! - `install()` and `check()` never require arguments; resolution is automatic.
//! - `install_at(Some(path))` is deterministic and safe for isolated tests.
//! - `install_and_check_updated()` is the preferred call site for startup skill sync;
//!   callers can branch on the bool to print "skill updated" notices.
//! - `check_at` exits the process (code 1) rather than returning `Err` when outdated,
//!   making it safe to call from CI scripts.
//!
//! ## Evals
//! - install_creates_file: fresh temp dir → `.claude/skills/agent-doc/SKILL.md` created with bundled content
//! - install_idempotent: install twice → file content unchanged, no error
//! - install_overwrites_outdated: stale "old content" present → replaced with bundled content
//! - check_not_installed: no SKILL.md present → path does not exist (check would return false)
//! - bundled_skill_is_not_empty: shared skill template length > 0 at compile time
//! - bundled_skill_contains_agent_doc: bundled content references "agent-doc"
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[path = "skill_grok.rs"]
pub mod grok;

/// The shared SKILL.md source bundled at build time.
const SKILL_TEMPLATE: &str = include_str!("../SKILL.md");

const CLAUDE_DESCRIPTION: &str = "Interactive markdown session. TRIGGER: user invokes /agent-doc <file>, or a bare `/agent-doc` (the file this tmux pane claims). Requires a markdown session document, installed CLI, and write+commit every cycle.";

const CODEX_DESCRIPTION: &str = "Interactive markdown session for Codex. TRIGGER: user writes agent-doc <file> (or a bare `agent-doc`, for the file this tmux pane claims) as a normal Codex message. Requires a markdown session document, installed CLI, and write+commit every cycle. Do not use slash commands; Codex rejects project-defined /agent-doc.";

const OPENCODE_DESCRIPTION: &str = "Interactive markdown session for OpenCode. TRIGGER: user invokes /agent-doc <file> command, or a bare `/agent-doc` (the file this tmux pane claims). Requires a markdown session document, installed CLI, and write+commit every cycle.";

const GENERIC_DESCRIPTION: &str = "Interactive markdown session. TRIGGER: user invokes the harness-native agent-doc entrypoint. Requires a markdown session document, installed CLI, and write+commit every cycle.";

const CLAUDE_INVOCATION_SECTION: &str = r#"## Invocation

```
/agent-doc <FILE>
/agent-doc
/agent-doc claim <FILE>
/agent-doc compact <FILE>
/agent-doc compact exchange <FILE>
```

Arguments: `FILE` — path to the session document (e.g., `plan.md`). With no FILE, `/agent-doc` runs on the document this tmux pane claims; the hook resolves it and the admitted context names it (`no FILE argument: this turn's FILE is ...`). Use that path as FILE. A refusal (not in tmux, no claim, several claims) is reported, never guessed.

**Note:** Slash commands (`/agent-doc`) are Claude Code-specific. Other harnesses receive the document path directly.
"#;

const CODEX_INVOCATION_SECTION: &str = r#"## Invocation

Codex does not support project-defined slash commands. Do **not** type `/agent-doc`; the Codex CLI will reject it before these instructions run.

In Codex, invoke agent-doc by writing one of these as a normal message:

```
agent-doc <FILE>
agent-doc
agent-doc claim <FILE>
agent-doc compact <FILE>
agent-doc compact exchange <FILE>
```

Arguments: `FILE` — path to the session document (e.g., `plan.md`). With no FILE, `agent-doc` runs on the document this tmux pane claims; the hook resolves it and the admitted context names it (`no FILE argument: this turn's FILE is ...`). Use that path as FILE. A refusal (not in tmux, no claim, several claims) is reported, never guessed.

Claude Code slash-command equivalents are `/agent-doc <FILE>`, `/agent-doc claim <FILE>`, `/agent-doc compact <FILE>`, and `/agent-doc compact exchange <FILE>`.
"#;

const OPENCODE_INVOCATION_SECTION: &str = r#"## Invocation

```
/agent-doc <FILE>
/agent-doc
/agent-doc claim <FILE>
/agent-doc compact <FILE>
/agent-doc compact exchange <FILE>
```

Arguments: `FILE` — path to the session document (e.g., `plan.md`). With no FILE, run `agent-doc document` first and use the path it prints as FILE for the whole cycle. If it exits nonzero (not in tmux, no claim, several claims), report its reason and stop; never guess a document.

**Note:** Slash commands (`/agent-doc`) are installed as an OpenCode command via `agent-doc skill install --harness opencode`. Other harnesses receive the document path directly.
"#;

const GENERIC_INVOCATION_SECTION: &str = r#"## Invocation

Use the harness-native `agent-doc` entrypoint for the environment you are in:

- Claude Code: `/agent-doc <FILE>`, `/agent-doc claim <FILE>`, `/agent-doc compact <FILE>`, `/agent-doc compact exchange <FILE>`
- Codex: `agent-doc <FILE>`, `agent-doc claim <FILE>`, `agent-doc compact <FILE>`, `agent-doc compact exchange <FILE>`
- OpenCode: `/agent-doc <FILE>`, `/agent-doc claim <FILE>`, `/agent-doc compact <FILE>`, `/agent-doc compact exchange <FILE>`

Arguments: `FILE` — path to the session document (e.g., `plan.md`). With no FILE (`/agent-doc`, or `agent-doc` in Codex), the cycle runs on the document this tmux pane claims. Claude Code and Codex hooks resolve it and name it in the admitted context; connected admission (`agent_doc_admit` without `file`) returns it as `file`; other harnesses run `agent-doc document` and use the printed path. A refusal is reported, never guessed.

**Note:** Codex does not support project-defined slash commands. If this root file disagrees with the installed harness-specific instructions, treat the installed harness file as authoritative for the current turn.
"#;

const AUTO_UPDATE_LINE: &str = "**Auto-update skill:** Compare `agent-doc --version` to `agent-doc-version`; if the binary is newer, follow the active-harness update procedure in [runbooks/harness-invocation.md](runbooks/harness-invocation.md), then continue as that runbook directs.";

const CLAUDE_AUTO_UPDATE_LINE: &str = "**Auto-update skill:** Compare `agent-doc --version` to `agent-doc-version`; if newer, follow the Claude update procedure in [runbooks/harness-invocation.md](runbooks/harness-invocation.md), including any emitted reload boundary.";

const CODEX_AUTO_UPDATE_LINE: &str = "**Auto-update skill:** Compare `agent-doc --version` to `agent-doc-version`; if newer, follow the Codex update procedure in [runbooks/harness-invocation.md](runbooks/harness-invocation.md), re-read the installed skill after a real update, and continue the same turn.";

const OPENCODE_AUTO_UPDATE_LINE: &str = "**Auto-update skill:** Compare `agent-doc --version` to `agent-doc-version`; if newer, follow the OpenCode update procedure in [runbooks/harness-invocation.md](runbooks/harness-invocation.md), then continue as directed.";

/// Claude-Code-only auto-loop instruction appended to the rendered SKILL.md.
///
/// Codex has a `Stop` hook in user-level `$CODEX_HOME/hooks.json` that blocks final-answer
/// completion and instructs the active turn to continue the next queue head
/// in-pane when the queue is still active. Claude Code has no equivalent Stop
/// hook, so without this instruction the operator has to retype `agent-doc
/// <FILE>` after every cycle to drain the queue.
///
/// The instruction tells the Claude Code agent to invoke `/loop agent-doc
/// <FILE>` via the `Skill` tool after a successful closeout when the queue is
/// still active. `/loop` drives the next cycle on its self-paced cadence,
/// terminating naturally when the queue drains, when the user types a non-
/// queue prompt, when `agent_doc_queue_max_iterations` is hit, or when the
/// environment hard-cap (`AGENT_DOC_QUEUE_MAX_ITERATIONS_HARD_CAP`, default
/// 50) is exceeded.
///
/// Plan: tasks/agent-doc/plan-claude-code-queue-auto-loop.md
const CLAUDE_QUEUE_AUTO_LOOP_SECTION: &str = r#"
## Claude queue continuation

When queue continuation or supervisor handoff fields are present, read [runbooks/queue-auto-loop.md](runbooks/queue-auto-loop.md) completely and follow its Claude Code branch. It owns the submitted `/loop agent-doc <FILE>` protocol, drainability fields, subagent claim fencing, iteration caps, and exhaustive stop conditions.
"#;

/// Bundled runbooks installed alongside the skill.
const BUNDLED_RUNBOOKS: &[(&str, &str)] = &[
    (
        "session-cycle.md",
        include_str!("../runbooks/session-cycle.md"),
    ),
    (
        "queue-auto-loop.md",
        include_str!("../runbooks/queue-auto-loop.md"),
    ),
    (
        "compact-exchange.md",
        include_str!("../runbooks/compact-exchange.md"),
    ),
    (
        "transfer-extract.md",
        include_str!("../runbooks/transfer-extract.md"),
    ),
    ("pending-ops.md", include_str!("../runbooks/pending-ops.md")),
    ("decisions.md", include_str!("../runbooks/decisions.md")),
    (
        "model-tier-gate.md",
        include_str!("../runbooks/model-tier-gate.md"),
    ),
    (
        "command-synonyms.md",
        include_str!("../runbooks/command-synonyms.md"),
    ),
    (
        "compound-task-steering.md",
        include_str!("../runbooks/compound-task-steering.md"),
    ),
    (
        "planning-dispatch.md",
        include_str!("../runbooks/planning-dispatch.md"),
    ),
    (
        "streaming-checkpoints.md",
        include_str!("../runbooks/streaming-checkpoints.md"),
    ),
    (
        "document-format.md",
        include_str!("../runbooks/document-format.md"),
    ),
    ("commit.md", include_str!("../runbooks/commit.md")),
    (
        "jb-cache-conflict.md",
        include_str!("../runbooks/jb-cache-conflict.md"),
    ),
    (
        "code-enforced-directives.md",
        include_str!("../runbooks/code-enforced-directives.md"),
    ),
    (
        "harness-invocation.md",
        include_str!("../runbooks/harness-invocation.md"),
    ),
    (
        "coder-workspace.md",
        include_str!("../runbooks/coder-workspace.md"),
    ),
    (
        "multi-tmux-sessions.md",
        include_str!("../runbooks/multi-tmux-sessions.md"),
    ),
    (
        "dynamic-context.md",
        include_str!("../runbooks/dynamic-context.md"),
    ),
    (
        "preset-runbooks.md",
        include_str!("../runbooks/preset-runbooks.md"),
    ),
    (
        "split-spec-files.md",
        include_str!("../runbooks/split-spec-files.md"),
    ),
    (
        "manual-job-packets.md",
        include_str!("../runbooks/manual-job-packets.md"),
    ),
    (
        "baseline-drift.md",
        include_str!("../runbooks/baseline-drift.md"),
    ),
    ("respond.md", include_str!("../runbooks/respond.md")),
    (
        "persist-closeout.md",
        include_str!("../runbooks/persist-closeout.md"),
    ),
    ("recap.md", include_str!("../runbooks/recap.md")),
    (
        "describe-image.md",
        include_str!("../runbooks/describe-image.md"),
    ),
];

/// Runbook mirror directories that predate the managed harness skill directories
/// (`#skillinstallstalemirror`). `skill install` migrates these away instead of
/// leaving a copy nothing refreshes; `audit-docs` blocks while one survives.
const RETIRED_RUNBOOK_MIRRORS: &[&str] = &[".codex/runbooks"];

/// Bundled OKF concept files installed alongside the skill.
const BUNDLED_OKF: &[(&str, &str)] = &[
    ("index.md", include_str!("../okf/index.md")),
    ("session-cycle.md", include_str!("../okf/session-cycle.md")),
    (
        "instruction-surface.md",
        include_str!("../okf/instruction-surface.md"),
    ),
    (
        "dynamic-context.md",
        include_str!("../okf/dynamic-context.md"),
    ),
];

/// Current binary version (from Cargo.toml).
const VERSION: &str = env!("CARGO_PKG_VERSION");
const CODEX_USER_PROMPT_COMMAND: &str = "agent-doc hook codex-user-prompt-submit";
const CODEX_STOP_COMMAND: &str = "agent-doc hook codex-stop";
const CODEX_MCP_SERVER_NAME: &str = "agent-doc";
const CODEX_MCP_COMMAND: &str = "agent-doc";
const CODEX_MCP_APPROVAL_MODE: &str = "approve";

fn content_for_env(env: agent_kit::detect::Environment) -> String {
    use agent_kit::detect::Environment;
    let (description, invocation_section) = match env {
        Environment::Codex => (CODEX_DESCRIPTION, CODEX_INVOCATION_SECTION),
        Environment::OpenCode => (OPENCODE_DESCRIPTION, OPENCODE_INVOCATION_SECTION),
        Environment::Generic => (GENERIC_DESCRIPTION, GENERIC_INVOCATION_SECTION),
        _ => (CLAUDE_DESCRIPTION, CLAUDE_INVOCATION_SECTION),
    };
    render_skill(env, description, invocation_section)
}

fn render_skill(
    env: agent_kit::detect::Environment,
    description: &str,
    invocation_section: &str,
) -> String {
    let rendered = replace_frontmatter_field(SKILL_TEMPLATE, "description", description)
        .expect("SKILL.md must contain a description field in frontmatter");
    let rendered = replace_frontmatter_field(&rendered, "agent-doc-version", VERSION)
        .expect("SKILL.md must contain an agent-doc-version field in frontmatter");
    let rendered = replace_markdown_section(&rendered, "## Invocation", invocation_section)
        .expect("SKILL.md must contain an ## Invocation section");
    let mut rendered = replace_auto_update_line(&rendered, auto_update_line_for_env(env))
        .expect("SKILL.md must contain the auto-update instructions");
    if is_claude_environment(env) {
        if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
        rendered.push_str(CLAUDE_QUEUE_AUTO_LOOP_SECTION.trim_start_matches('\n'));
        if !rendered.ends_with('\n') {
            rendered.push('\n');
        }
    }
    rendered
}

fn is_claude_environment(env: agent_kit::detect::Environment) -> bool {
    use agent_kit::detect::Environment;
    !matches!(
        env,
        Environment::Codex | Environment::OpenCode | Environment::Generic
    )
}

fn replace_frontmatter_field(content: &str, field: &str, value: &str) -> Option<String> {
    let mut replaced = false;
    let mut in_frontmatter = false;
    let mut rendered = String::new();

    for line in content.lines() {
        if line == "---" {
            in_frontmatter = !in_frontmatter;
            rendered.push_str(line);
            rendered.push('\n');
            continue;
        }

        if in_frontmatter && line.starts_with(&format!("{field}: ")) {
            rendered.push_str(&format!("{field}: \"{value}\"\n"));
            replaced = true;
            continue;
        }

        rendered.push_str(line);
        rendered.push('\n');
    }

    if !content.ends_with('\n') {
        rendered.pop();
    }

    replaced.then_some(rendered)
}

fn replace_markdown_section(content: &str, heading: &str, replacement: &str) -> Option<String> {
    let start = content.find(heading)?;
    let after_heading = &content[start + heading.len()..];
    let next_heading = after_heading.find("\n## ");
    let end = next_heading
        .map(|idx| start + heading.len() + idx + 1)
        .unwrap_or(content.len());

    let mut rendered = String::new();
    rendered.push_str(&content[..start]);
    rendered.push_str(replacement.trim_end());
    rendered.push('\n');
    rendered.push_str(&content[end..]);
    Some(rendered)
}

fn replace_auto_update_line(content: &str, replacement: &str) -> Option<String> {
    content
        .contains(AUTO_UPDATE_LINE)
        .then(|| content.replacen(AUTO_UPDATE_LINE, replacement, 1))
}

fn auto_update_line_for_env(env: agent_kit::detect::Environment) -> &'static str {
    use agent_kit::detect::Environment;
    match env {
        Environment::Codex => CODEX_AUTO_UPDATE_LINE,
        Environment::OpenCode => OPENCODE_AUTO_UPDATE_LINE,
        Environment::Generic => AUTO_UPDATE_LINE,
        _ => CLAUDE_AUTO_UPDATE_LINE,
    }
}

fn looks_like_managed_root_agents(content: &str) -> bool {
    content.contains("user-invocable: true")
        && content.contains("agent-doc-version:")
        && content.contains("# agent-doc")
        && ((content.contains("## Harness Compatibility") && content.contains("## Workflow"))
            || (content.contains("## Required cycle")
                && content.contains("## Runbook table")
                && content.contains("runbooks/session-cycle.md")))
}

fn skill_rel_path_for_env(env: agent_kit::detect::Environment) -> std::path::PathBuf {
    use agent_kit::detect::Environment;
    match env {
        // Codex loads `.codex/AGENTS.md` as always-on repository instructions. The
        // agent-doc workflow is trigger-scoped, so install it as a real Codex skill
        // instead of leaking it into every normal Codex task.
        Environment::Codex => std::path::PathBuf::from(".codex/skills/agent-doc/SKILL.md"),
        // A generic root `AGENTS.md` is also always-on for several harnesses. Keep
        // the generic rendering available for tests/content parity, but never
        // install it into the root instruction file.
        Environment::Generic => std::path::PathBuf::from(".agent/skills/agent-doc/SKILL.md"),
        _ => env.skill_rel_path("agent-doc"),
    }
}

fn skill_path_for_env(
    env: agent_kit::detect::Environment,
    root: Option<&Path>,
) -> std::path::PathBuf {
    let rel = skill_rel_path_for_env(env);
    match root {
        Some(root) => root.join(rel),
        None => rel,
    }
}

fn is_skill_current_for_env(
    env: agent_kit::detect::Environment,
    root: Option<&Path>,
) -> Result<bool> {
    let path = skill_path_for_env(env, root);
    if !path.exists() {
        return Ok(false);
    }
    let existing = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    Ok(existing == content_for_env(env))
}

fn install_skill_for_env(env: agent_kit::detect::Environment, root: Option<&Path>) -> Result<bool> {
    let path = skill_path_for_env(env, root);
    let content = content_for_env(env);

    if path.exists() {
        let existing = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if existing == content {
            eprintln!("[{}] skill already up to date (v{}).", env, VERSION);
            return Ok(false);
        }
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    std::fs::write(&path, content)
        .with_context(|| format!("failed to write {}", path.display()))?;
    eprintln!(
        "[{}] installed skill v{} -> {}",
        env,
        VERSION,
        path.display()
    );
    Ok(true)
}

fn check_skill_for_env(env: agent_kit::detect::Environment, root: Option<&Path>) -> Result<bool> {
    let path = skill_path_for_env(env, root);
    if !path.exists() {
        eprintln!("Not installed. Run `agent-doc skill install` to install.");
        return Ok(false);
    }
    if is_skill_current_for_env(env, root)? {
        eprintln!("Up to date (v{}).", VERSION);
        Ok(true)
    } else {
        eprintln!(
            "Outdated. Run `agent-doc skill install` to update to v{}.",
            VERSION
        );
        Ok(false)
    }
}

fn normalized_managed_instruction_surface_for_audit(content: &str) -> String {
    strip_tsift_code_navigation_block(content)
        .trim_end()
        .to_string()
}

fn extract_tsift_code_navigation_block(content: &str) -> Option<String> {
    const START: &str = "<!-- tsift:code-navigation";
    const END: &str = "<!-- /tsift:code-navigation -->";
    let start = content.find(START)?;
    let relative_end = content[start..].find(END)?;
    let mut end = start + relative_end + END.len();
    if content[end..].starts_with('\n') {
        end += 1;
    }
    Some(content[start..end].trim_matches('\n').to_string())
}

fn strip_tsift_code_navigation_block(content: &str) -> String {
    const START: &str = "<!-- tsift:code-navigation";
    const END: &str = "<!-- /tsift:code-navigation -->";
    let Some(start) = content.find(START) else {
        return content.to_string();
    };
    let Some(relative_end) = content[start..].find(END) else {
        return content.to_string();
    };
    let mut end = start + relative_end + END.len();
    if content[end..].starts_with('\n') {
        end += 1;
    }
    let mut rendered = String::new();
    rendered.push_str(content[..start].trim_end());
    rendered.push('\n');
    rendered.push_str(content[end..].trim_start_matches('\n'));
    rendered
}

fn retire_managed_agents_file(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }

    let existing =
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if !looks_like_managed_root_agents(&existing) {
        return Ok(());
    }

    if let Some(tsift_block) = extract_tsift_code_navigation_block(&existing) {
        std::fs::write(path, format!("{}\n", tsift_block.trim_end()))
            .with_context(|| format!("write {}", path.display()))?;
        eprintln!(
            "[agent-doc] retired managed instruction surface, preserved tsift block -> {}",
            path.display()
        );
        return Ok(());
    }

    std::fs::remove_file(path).with_context(|| format!("remove {}", path.display()))?;
    eprintln!(
        "[agent-doc] retired managed instruction surface -> {}",
        path.display()
    );
    Ok(())
}

fn retire_managed_always_on_agents(root: Option<&Path>) -> Result<()> {
    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    let base = resolved.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    retire_managed_agents_file(&base.join("AGENTS.md"))?;
    retire_managed_agents_file(&base.join(".codex/AGENTS.md"))?;
    Ok(())
}

pub(crate) fn audit_managed_instruction_surfaces(root: Option<&Path>) -> Result<()> {
    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    let base = resolved.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    grok::audit(&base)?;

    for path in [base.join("AGENTS.md"), base.join(".codex/AGENTS.md")] {
        if !path.exists() {
            continue;
        }
        let existing =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        if looks_like_managed_root_agents(&existing) {
            anyhow::bail!(
                "retired managed agent-doc instruction surface is still present: {}. Run `agent-doc skill install --all` or reinstall the active harness to migrate it out of always-on AGENTS.md.",
                path.display()
            );
        }
    }

    for env in [
        agent_kit::detect::Environment::OpenCode,
        agent_kit::detect::Environment::Codex,
        agent_kit::detect::Environment::ClaudeCode,
    ] {
        let path = skill_path_for_env(env, Some(&base));
        if !path.exists() {
            continue;
        }
        let existing =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        if !looks_like_managed_root_agents(&existing) {
            continue;
        }
        let expected = content_for_env(env);
        let normalized_existing = normalized_managed_instruction_surface_for_audit(&existing);
        let normalized_expected = normalized_managed_instruction_surface_for_audit(&expected);
        if normalized_existing != normalized_expected {
            anyhow::bail!(
                "managed agent-doc instruction surface is stale: {}. Run `agent-doc skill install --all` or reinstall the active harness before release.",
                path.display()
            );
        }
    }
    Ok(())
}

pub(crate) fn audit_managed_okf_bundles(root: Option<&Path>) -> Result<()> {
    audit_bundled_okf_shape()?;

    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    let base = resolved.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    for env in [
        agent_kit::detect::Environment::Generic,
        agent_kit::detect::Environment::OpenCode,
        agent_kit::detect::Environment::Codex,
        agent_kit::detect::Environment::Cursor,
        agent_kit::detect::Environment::ClaudeCode,
    ] {
        let instruction_path = skill_path_for_env(env, Some(&base));
        let okf_dir = base.join(okf_rel_path(&env));
        if instruction_path.exists() {
            let content = std::fs::read_to_string(&instruction_path)
                .with_context(|| format!("read {}", instruction_path.display()))?;
            audit_okf_links_for_surface(&env, &instruction_path, &content)?;
            if content.contains("okf/") && !okf_dir.is_dir() {
                anyhow::bail!(
                    "managed agent-doc OKF bundle is missing for {env}: {} references okf/ but {} does not exist. Run `agent-doc skill install --all`.",
                    instruction_path.display(),
                    okf_dir.display()
                );
            }
        }
        if okf_dir.is_dir() {
            audit_okf_dir(&env, &okf_dir)?;
        }
    }
    Ok(())
}

fn audit_bundled_okf_shape() -> Result<()> {
    let canonical_names: HashSet<&str> = BUNDLED_OKF.iter().map(|(name, _)| *name).collect();
    let mut concept_ids = HashSet::new();
    for (name, content) in BUNDLED_OKF {
        for link in markdown_okf_links(content, true) {
            if !canonical_names.contains(link.as_str()) {
                anyhow::bail!(
                    "bundled OKF file {name} references okf/{link}, but {link} is not bundled"
                );
            }
        }
        if content.contains("type: concept") {
            let Some(concept_id) = frontmatter_value(content, "concept_id") else {
                anyhow::bail!("bundled OKF concept {name} is missing concept_id frontmatter");
            };
            if !concept_ids.insert(concept_id.to_string()) {
                anyhow::bail!("duplicate bundled OKF concept_id `{concept_id}`");
            }
        }
    }
    Ok(())
}

fn audit_okf_links_for_surface(
    env: &agent_kit::detect::Environment,
    path: &Path,
    content: &str,
) -> Result<()> {
    let canonical_names: HashSet<&str> = BUNDLED_OKF.iter().map(|(name, _)| *name).collect();
    for link in markdown_okf_links(content, false) {
        if !canonical_names.contains(link.as_str()) {
            anyhow::bail!(
                "managed agent-doc instruction surface for {env} references unbundled OKF file okf/{link}: {}",
                path.display()
            );
        }
    }
    Ok(())
}

fn audit_okf_dir(env: &agent_kit::detect::Environment, okf_dir: &Path) -> Result<()> {
    let canonical_names: HashSet<&str> = BUNDLED_OKF.iter().map(|(name, _)| *name).collect();
    for (name, expected) in BUNDLED_OKF {
        let path = okf_dir.join(name);
        if !path.exists() {
            anyhow::bail!(
                "managed agent-doc OKF bundle for {env} is missing {}. Run `agent-doc skill install --all`.",
                path.display()
            );
        }
        let existing =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        if existing != *expected {
            anyhow::bail!(
                "managed agent-doc OKF bundle for {env} is stale: {}. Run `agent-doc skill install --all`.",
                path.display()
            );
        }
    }

    let entries = std::fs::read_dir(okf_dir)
        .with_context(|| format!("read OKF dir {}", okf_dir.display()))?;
    for entry in entries {
        let entry =
            entry.with_context(|| format!("read OKF dir entry under {}", okf_dir.display()))?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspect OKF entry {}", entry.path().display()))?;
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !canonical_names.contains(file_name) {
            anyhow::bail!(
                "managed agent-doc OKF bundle for {env} contains stale concept markdown: {}. Run `agent-doc skill install --all`.",
                path.display()
            );
        }
    }
    Ok(())
}

fn markdown_okf_links(content: &str, include_local_okf_links: bool) -> Vec<String> {
    let mut links = Vec::new();
    let mut rest = content;
    while let Some(open) = rest.find("](") {
        rest = &rest[open + 2..];
        let Some(close) = rest.find(')') else {
            break;
        };
        let target = &rest[..close];
        if let Some(name) = okf_link_name(target, include_local_okf_links) {
            links.push(name.to_string());
        }
        rest = &rest[close + 1..];
    }
    links
}

fn okf_link_name(target: &str, include_local_okf_links: bool) -> Option<&str> {
    let target = target.split('#').next().unwrap_or(target);
    let target = target.strip_prefix("./").unwrap_or(target);
    if let Some(name) = target.strip_prefix("okf/") {
        return name.ends_with(".md").then_some(name);
    }
    if include_local_okf_links && !target.contains('/') && target.ends_with(".md") {
        return Some(target);
    }
    None
}

fn frontmatter_value<'a>(content: &'a str, key: &str) -> Option<&'a str> {
    let mut lines = content.lines();
    if lines.next()? != "---" {
        return None;
    }
    for line in lines {
        if line == "---" {
            break;
        }
        let Some((candidate, value)) = line.split_once(':') else {
            continue;
        };
        if candidate.trim() == key {
            return Some(value.trim().trim_matches('"'));
        }
    }
    None
}

/// True when no agent harness can be detected from the calling shell, so a
/// bare install falls back to the generic `.agent/skills/` target that no
/// harness reads automatically. `agent-doc init` uses it to tell a new user to
/// name their harness explicitly.
pub(crate) fn install_env_is_generic() -> bool {
    matches!(
        detect_install_env(),
        agent_kit::detect::Environment::Generic
    )
}

fn detect_install_env() -> agent_kit::detect::Environment {
    use agent_kit::detect::Environment;

    let detected = Environment::detect();
    if !matches!(detected, Environment::Generic) {
        return detected;
    }

    if std::env::var_os("CODEX_THREAD_ID").is_some() || std::env::var_os("CODEX_CI").is_some() {
        return Environment::Codex;
    }

    detected
}

#[cfg(test)]
fn remove_markdown_section(content: &str, heading: &str) -> String {
    let Some(start) = content.find(heading) else {
        return content.to_string();
    };
    let after_heading = &content[start + heading.len()..];
    let next_heading = after_heading.find("\n## ");
    let end = next_heading
        .map(|idx| start + heading.len() + idx + 1)
        .unwrap_or(content.len());

    let mut rendered = String::new();
    rendered.push_str(&content[..start]);
    rendered.push_str(&content[end..]);
    rendered
}

/// Resolve the project root for skill installation.
///
/// When CWD is inside a git submodule (e.g., `src/agent-doc/`), the skill
/// should be installed to the superproject root, not the submodule. This
/// ensures the SKILL.md that Claude Code reads (from the project root's
/// `.claude/skills/`) matches the binary version.
fn resolve_root() -> Option<std::path::PathBuf> {
    // Try superproject first (handles submodule CWD)
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--show-superproject-working-tree"])
        .output()
        .ok()?;
    let root = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !root.is_empty() {
        return Some(std::path::PathBuf::from(root));
    }

    // Fall back to git toplevel
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    let root = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !root.is_empty() {
        return Some(std::path::PathBuf::from(root));
    }

    None
}

/// Install bundled runbooks alongside the skill for the detected environment.
fn install_runbooks(root: Option<&Path>) -> Result<()> {
    let env = detect_install_env();
    install_runbooks_for(env, root)
}

/// Resolve the runbooks directory for a specific environment.
fn runbooks_rel_path(env: &agent_kit::detect::Environment) -> std::path::PathBuf {
    use agent_kit::detect::Environment;
    match env {
        Environment::ClaudeCode => std::path::PathBuf::from(".claude/skills/agent-doc/runbooks"),
        Environment::OpenCode => std::path::PathBuf::from(".opencode/skills/agent-doc/runbooks"),
        Environment::Codex => std::path::PathBuf::from(".codex/skills/agent-doc/runbooks"),
        Environment::Cursor => std::path::PathBuf::from(".cursor/rules/runbooks"),
        Environment::Generic => std::path::PathBuf::from("runbooks"),
    }
}

/// Install bundled runbooks for a specific environment.
///
/// Reconciles the target directory against the canonical embedded set:
/// - Writes missing or out-of-date `.md` files from `BUNDLED_RUNBOOKS`.
/// - Reaps any `.md` files in the target directory that are not in the
///   canonical set, so the on-disk set converges to the embedded set across
///   upgrades (renames, deletions, splits).
///
/// Non-`.md` files are left alone — only the install-managed runbook surface
/// is reconciled.
fn install_runbooks_for(env: agent_kit::detect::Environment, root: Option<&Path>) -> Result<()> {
    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    let base = resolved.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let runbooks_dir = base.join(runbooks_rel_path(&env));
    std::fs::create_dir_all(&runbooks_dir)?;

    let canonical_names: std::collections::HashSet<&str> =
        BUNDLED_RUNBOOKS.iter().map(|(name, _)| *name).collect();

    for (name, content) in BUNDLED_RUNBOOKS {
        let path = runbooks_dir.join(name);
        let needs_write = !path.exists()
            || std::fs::read_to_string(&path)
                .map(|existing| existing != *content)
                .unwrap_or(true);
        if needs_write {
            std::fs::write(&path, content)?;
        }
    }

    let entries = std::fs::read_dir(&runbooks_dir)
        .with_context(|| format!("read runbooks dir {}", runbooks_dir.display()))?;
    for entry in entries {
        let entry = entry
            .with_context(|| format!("read runbooks dir entry under {}", runbooks_dir.display()))?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspect runbook entry {}", entry.path().display()))?;
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if canonical_names.contains(file_name) {
            continue;
        }
        std::fs::remove_file(&path)
            .with_context(|| format!("reap stale runbook {}", path.display()))?;
        eprintln!("[{}] reaped stale runbook → {}", env, path.display());
    }

    Ok(())
}

/// Install bundled runbooks for all environments.
fn install_runbooks_all(root: Option<&Path>) -> Result<()> {
    for (env, _) in agent_kit::detect::Environment::all_skill_rel_paths("agent-doc") {
        install_runbooks_for(env, root)?;
    }
    Ok(())
}

fn resolve_install_base(root: Option<&Path>) -> std::path::PathBuf {
    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    resolved.unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
}

fn bundled_runbook_names() -> std::collections::HashSet<&'static str> {
    BUNDLED_RUNBOOKS.iter().map(|(name, _)| *name).collect()
}

/// Project-owned runbook directories that opted into carrying bundled copies
/// (`#skillinstallstalemirror`). Only directories that already exist are
/// returned: the installer refreshes a mirror, it never creates one.
fn configured_runbook_mirrors(base: &Path) -> Vec<std::path::PathBuf> {
    let config_path = base.join(".agent-doc").join("config.toml");
    let Ok(content) = std::fs::read_to_string(&config_path) else {
        return Vec::new();
    };
    let config = match agent_doc_frontmatter::project_config::parse_project_toml(&content) {
        Ok(config) => config,
        Err(err) => {
            eprintln!(
                "warning: failed to parse {} while resolving runbook mirrors: {err}",
                config_path.display()
            );
            return Vec::new();
        }
    };
    let Some(mirrors) = config.agent_doc_skill_runbook_mirrors.as_ref() else {
        return Vec::new();
    };
    mirrors
        .iter()
        .map(|rel| rel.trim())
        .filter(|rel| !rel.is_empty())
        .map(|rel| base.join(rel))
        .filter(|dir| dir.is_dir())
        .collect()
}

/// Refresh bundled runbooks inside opted-in project-owned mirror directories.
///
/// Writes every bundled runbook whose content differs, and never touches a file
/// agent-doc does not bundle — these directories also hold project-owned
/// runbooks, so reaping unknown Markdown here would delete project content.
fn install_runbook_mirrors(root: Option<&Path>) -> Result<()> {
    let base = resolve_install_base(root);
    for dir in configured_runbook_mirrors(&base) {
        for (name, content) in BUNDLED_RUNBOOKS {
            let path = dir.join(name);
            let needs_write = !path.exists()
                || std::fs::read_to_string(&path)
                    .map(|existing| existing != *content)
                    .unwrap_or(true);
            if needs_write {
                std::fs::write(&path, content)
                    .with_context(|| format!("write runbook mirror {}", path.display()))?;
                eprintln!("[mirror] refreshed runbook → {}", path.display());
            }
        }
    }
    Ok(())
}

/// Remove retired runbook mirror directories that `skill install` no longer
/// manages, so a stale copy cannot masquerade as current instructions.
///
/// Only bundled runbook filenames are removed; anything else in the directory
/// is left in place (and keeps the directory alive) rather than silently
/// deleting content agent-doc never wrote.
fn retire_managed_runbook_mirrors(root: Option<&Path>) -> Result<()> {
    let base = resolve_install_base(root);
    let canonical_names = bundled_runbook_names();
    for rel in RETIRED_RUNBOOK_MIRRORS {
        let dir = base.join(rel);
        if !dir.is_dir() {
            continue;
        }
        for name in &canonical_names {
            let path = dir.join(name);
            if !path.is_file() {
                continue;
            }
            std::fs::remove_file(&path)
                .with_context(|| format!("retire runbook mirror {}", path.display()))?;
            eprintln!("[retired] removed runbook mirror → {}", path.display());
        }
        let still_populated = std::fs::read_dir(&dir)
            .with_context(|| format!("read retired runbook mirror {}", dir.display()))?
            .next()
            .is_some();
        if !still_populated {
            std::fs::remove_dir(&dir)
                .with_context(|| format!("remove retired runbook mirror {}", dir.display()))?;
            eprintln!("[retired] removed runbook mirror dir → {}", dir.display());
        }
    }
    Ok(())
}

/// Audit installed runbook bundles against the running binary.
///
/// Managed harness directories must match the bundle exactly (missing, stale,
/// and unbundled Markdown all block). Opted-in project mirrors are checked for
/// missing and stale bundled files only, because they also hold project-owned
/// runbooks. A surviving retired mirror blocks outright.
pub(crate) fn audit_managed_runbook_bundles(root: Option<&Path>) -> Result<()> {
    let base = resolve_install_base(root);
    let canonical_names = bundled_runbook_names();

    for rel in RETIRED_RUNBOOK_MIRRORS {
        let dir = base.join(rel);
        if !dir.is_dir() {
            continue;
        }
        if canonical_names.iter().any(|name| dir.join(name).is_file()) {
            anyhow::bail!(
                "retired agent-doc runbook mirror is still present: {}. Run `agent-doc skill install --all` to migrate it out.",
                dir.display()
            );
        }
    }

    for (env, _) in agent_kit::detect::Environment::all_skill_rel_paths("agent-doc") {
        let runbooks_dir = base.join(runbooks_rel_path(&env));
        if !runbooks_dir.is_dir() {
            continue;
        }
        audit_runbook_dir(&format!("{env}"), &runbooks_dir, true)?;
    }

    for dir in configured_runbook_mirrors(&base) {
        let label = format!("project mirror {}", dir.display());
        audit_runbook_dir(&label, &dir, false)?;
    }

    Ok(())
}

/// Compare one runbook directory to the bundle.
///
/// `exclusive` marks a directory agent-doc fully owns, where unbundled Markdown
/// is itself a finding. Project mirrors are shared, so they only fail on missing
/// or stale bundled files.
fn audit_runbook_dir(label: &str, runbooks_dir: &Path, exclusive: bool) -> Result<()> {
    for (name, expected) in BUNDLED_RUNBOOKS {
        let path = runbooks_dir.join(name);
        if !path.exists() {
            anyhow::bail!(
                "agent-doc runbook bundle for {label} is missing {}. Run `agent-doc skill install --all`.",
                path.display()
            );
        }
        let existing =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        if existing != *expected {
            anyhow::bail!(
                "agent-doc runbook bundle for {label} is stale: {}. Run `agent-doc skill install --all`.",
                path.display()
            );
        }
    }

    if !exclusive {
        return Ok(());
    }

    let canonical_names = bundled_runbook_names();
    let entries = std::fs::read_dir(runbooks_dir)
        .with_context(|| format!("read runbooks dir {}", runbooks_dir.display()))?;
    for entry in entries {
        let entry = entry
            .with_context(|| format!("read runbooks dir entry under {}", runbooks_dir.display()))?;
        if !entry
            .file_type()
            .with_context(|| format!("inspect runbook entry {}", entry.path().display()))?
            .is_file()
        {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !canonical_names.contains(file_name) {
            anyhow::bail!(
                "agent-doc runbook bundle for {label} contains stale runbook markdown: {}. Run `agent-doc skill install --all`.",
                path.display()
            );
        }
    }
    Ok(())
}

/// Install bundled OKF concept files alongside the skill for the detected environment.
fn install_okf(root: Option<&Path>) -> Result<()> {
    let env = detect_install_env();
    install_okf_for(env, root)
}

/// Resolve the OKF directory for a specific environment.
fn okf_rel_path(env: &agent_kit::detect::Environment) -> std::path::PathBuf {
    use agent_kit::detect::Environment;
    match env {
        Environment::ClaudeCode => std::path::PathBuf::from(".claude/skills/agent-doc/okf"),
        Environment::OpenCode => std::path::PathBuf::from(".opencode/skills/agent-doc/okf"),
        Environment::Codex => std::path::PathBuf::from(".codex/skills/agent-doc/okf"),
        Environment::Cursor => std::path::PathBuf::from(".cursor/rules/okf"),
        Environment::Generic => std::path::PathBuf::from("okf"),
    }
}

/// Install bundled OKF files for a specific environment.
///
/// The installer reconciles only Markdown files in the managed OKF directory.
/// Non-Markdown files are left alone for local notes or tool artifacts.
fn install_okf_for(env: agent_kit::detect::Environment, root: Option<&Path>) -> Result<()> {
    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    let base = resolved.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let okf_dir = base.join(okf_rel_path(&env));
    std::fs::create_dir_all(&okf_dir)?;

    let canonical_names: std::collections::HashSet<&str> =
        BUNDLED_OKF.iter().map(|(name, _)| *name).collect();

    for (name, content) in BUNDLED_OKF {
        let path = okf_dir.join(name);
        let needs_write = !path.exists()
            || std::fs::read_to_string(&path)
                .map(|existing| existing != *content)
                .unwrap_or(true);
        if needs_write {
            std::fs::write(&path, content)?;
        }
    }

    let entries = std::fs::read_dir(&okf_dir)
        .with_context(|| format!("read OKF dir {}", okf_dir.display()))?;
    for entry in entries {
        let entry =
            entry.with_context(|| format!("read OKF dir entry under {}", okf_dir.display()))?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspect OKF entry {}", entry.path().display()))?;
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if canonical_names.contains(file_name) {
            continue;
        }
        std::fs::remove_file(&path)
            .with_context(|| format!("reap stale OKF {}", path.display()))?;
        eprintln!("[{}] reaped stale OKF → {}", env, path.display());
    }

    Ok(())
}

/// Install bundled OKF files for all environments.
fn install_okf_all(root: Option<&Path>) -> Result<()> {
    for (env, _) in agent_kit::detect::Environment::all_skill_rel_paths("agent-doc") {
        install_okf_for(env, root)?;
    }
    Ok(())
}

fn install_env_artifacts(env: agent_kit::detect::Environment, root: Option<&Path>) -> Result<()> {
    if matches!(env, agent_kit::detect::Environment::ClaudeCode) {
        install_claude_hook_artifacts(root)?;
    }
    if matches!(env, agent_kit::detect::Environment::Codex) {
        install_codex_hook_artifacts(root)?;
    }
    if matches!(env, agent_kit::detect::Environment::OpenCode) {
        install_opencode_command_file(root)?;
    }
    Ok(())
}

fn install_env_artifacts_all(root: Option<&Path>) -> Result<()> {
    for (env, _) in agent_kit::detect::Environment::all_skill_rel_paths("agent-doc") {
        install_env_artifacts(env, root)?;
    }
    Ok(())
}

fn install_claude_hook_artifacts(root: Option<&Path>) -> Result<()> {
    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    let base = resolved.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let claude_dir = base.join(".claude");
    std::fs::create_dir_all(&claude_dir)?;
    merge_claude_turn_status_hooks(&claude_dir.join("settings.json"))
}

fn install_codex_hook_artifacts(root: Option<&Path>) -> Result<()> {
    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    let base = resolved.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let codex_dir = base.join(".codex");
    std::fs::create_dir_all(&codex_dir)?;
    // `#codex-user-hook-owner`: Codex loads both user and project hook layers.
    // Keeping the consequential admission/closeout commands in both places
    // runs preflight twice whenever project-hook discovery works, while relying
    // on the project layer alone misses nested submodules and worktrees. The
    // user hook is therefore the sole owner; remove only our managed commands
    // from an existing project file and preserve every unrelated hook.
    retire_codex_project_hook_commands(&codex_dir.join("hooks.json"))?;
    merge_codex_config(&codex_dir.join("config.toml"))?;
    Ok(())
}

fn install_codex_user_hook_artifacts() -> Result<()> {
    let Some(codex_dir) = codex_user_config_dir() else {
        return Ok(());
    };
    if !user_layer_dir_writable(&codex_dir) {
        return Ok(());
    }
    install_codex_user_hook_artifacts_at(&codex_dir)
}

fn install_codex_user_hook_artifacts_at(codex_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(codex_dir)?;
    merge_codex_hooks_json(&codex_dir.join("hooks.json"))
}

fn codex_user_config_dir() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".codex"))
        })
}

/// Whether this process may write a harness's user-layer config dir.
///
/// Production processes have no test runtime scope, so this is always true.
/// A test process is scoped to its temp tree: an install path that resolves the
/// real `$HOME` (an `agent-doc init` or bare `skill install` driven by a test)
/// skips the user layer instead of rewriting the operator's own config.
fn user_layer_dir_writable(dir: &Path) -> bool {
    agent_doc_fs::path_in_test_runtime_scope(dir)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Install the user-layer artifacts a bare-root install owns for `env`
/// (`#codex-user-hook-owner`, `#tmuxguardclaudeuser`).
fn install_user_hook_artifacts_for(env: agent_kit::detect::Environment) -> Result<()> {
    use agent_kit::detect::Environment;
    match env {
        Environment::ClaudeCode => install_claude_user_hook_artifacts(),
        Environment::Codex => install_codex_user_hook_artifacts(),
        Environment::OpenCode => install_opencode_user_hook_artifacts(),
        Environment::Cursor => install_cursor_user_hook_artifacts(),
        _ => Ok(()),
    }
}

fn install_user_hook_artifacts_all() -> Result<()> {
    use agent_kit::detect::Environment;
    for env in [
        Environment::ClaudeCode,
        Environment::Codex,
        Environment::OpenCode,
        Environment::Cursor,
    ] {
        install_user_hook_artifacts_for(env)?;
    }
    Ok(())
}

/// Claude Code's user config dir: `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
fn claude_user_config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".claude")))
}

fn install_claude_user_hook_artifacts() -> Result<()> {
    let Some(dir) = claude_user_config_dir() else {
        return Ok(());
    };
    if !user_layer_dir_writable(&dir) {
        return Ok(());
    }
    install_claude_user_hook_artifacts_at(&dir)
}

/// `#tmuxguardclaudeuser`: the user layer gets ONLY the `PreToolUse` guard.
///
/// The live-tmux-server guard (`#tmuxkittyterminal`) protects the operator's
/// tmux server from any Claude pane or subagent, governed by a session
/// document or not, so it belongs in the layer every Claude project loads.
/// The consequential admission/closeout hooks (preflight, Stop, steering) stay
/// project-scoped in `.claude/settings.json`. Claude Code runs a handler that
/// two settings files define once, so the project copy of the guard does not
/// double it. Grok Build and Cursor also load `~/.claude/settings.json`, so the
/// same entry guards their panes.
pub(crate) fn install_claude_user_hook_artifacts_at(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("settings.json");
    merge_hook_settings(&path, "settings.json", |hooks_map| {
        ensure_codex_hook_command(
            hooks_map,
            "PreToolUse",
            COINED_ID_PRETOOLUSE_COMMAND,
            None,
            None,
        );
    })?;
    report_user_layer_project_hooks(&path);
    Ok(())
}

/// Project-scoped agent-doc Claude commands found in a user-layer settings file.
///
/// An older `agent-doc turn-status install --user` wrote the full project hook
/// set into `~/.claude/settings.json`. They are left in place, never stripped
/// silently: Claude Code runs a handler defined in two settings files once, and
/// each stays silent without an agent-doc cycle. The install names them so the
/// operator can remove them by hand.
pub(crate) fn user_layer_project_hooks(path: &Path) -> Vec<&'static str> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<serde_json::Value>(&content) else {
        return Vec::new();
    };
    let commands: Vec<String> = root
        .get("hooks")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flat_map(|hooks| hooks.values())
        .filter_map(serde_json::Value::as_array)
        .flatten()
        .filter_map(|entry| entry.get("hooks").and_then(serde_json::Value::as_array))
        .flatten()
        .filter_map(|hook| hook.get("command").and_then(serde_json::Value::as_str))
        .map(str::to_string)
        .collect();
    [
        PREFLIGHT_USER_PROMPT_COMMAND,
        CLAUDE_STOP_COMMAND,
        SUBAGENT_STOP_COMMAND,
        STEERING_POSTTOOLUSE_COMMAND,
    ]
    .into_iter()
    .filter(|command| commands.iter().any(|found| found == command))
    .collect()
}

fn report_user_layer_project_hooks(path: &Path) {
    let found = user_layer_project_hooks(path);
    if found.is_empty() {
        return;
    }
    eprintln!(
        "[agent-doc] note: {} also carries project-scoped agent-doc hooks ({}), likely from an older `agent-doc turn-status install --user`. They are left in place: Claude Code runs a handler defined in two settings files once, and each stays silent without an agent-doc cycle. Remove them by hand to keep them project-only.",
        path.display(),
        found.join(", ")
    );
}

/// Read a JSON hook settings file (missing or blank = `{}`), let `merge` edit
/// its `hooks` object, and write it back only on a real change.
fn merge_hook_settings(
    path: &Path,
    label: &str,
    merge: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> Result<()> {
    let mut root = if path.exists() {
        let content =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        if content.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str::<serde_json::Value>(&content)
                .with_context(|| format!("parse {}", path.display()))?
        }
    } else {
        serde_json::json!({})
    };
    let hooks = root
        .as_object_mut()
        .with_context(|| format!("{label} root must be an object"))?
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    let hooks_map = hooks
        .as_object_mut()
        .with_context(|| format!("{label} `hooks` must be an object"))?;
    merge(hooks_map);
    let rendered = ensure_trailing_newline(&serde_json::to_string_pretty(&root)?);
    write_if_changed(path, &rendered)
}

/// OpenCode's user config dir: `$XDG_CONFIG_HOME/opencode`, else
/// `~/.config/opencode`.
fn opencode_user_config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(|dir| PathBuf::from(dir).join("opencode"))
        .or_else(|| home_dir().map(|home| home.join(".config/opencode")))
}

fn install_opencode_user_hook_artifacts() -> Result<()> {
    let Some(dir) = opencode_user_config_dir() else {
        return Ok(());
    };
    if !user_layer_dir_writable(&dir) {
        return Ok(());
    }
    install_opencode_user_hook_artifacts_at(&dir)
}

/// Plugin directory OpenCode documents (`plugins/`). OpenCode 1.19.4 loads
/// `{plugin,plugins}/*.{ts,js}`, so the older singular `plugin/` still loads,
/// but only `plugins/` is documented.
const OPENCODE_PLUGIN_DIR: &str = "plugins";
const OPENCODE_LEGACY_PLUGIN_DIR: &str = "plugin";
const OPENCODE_TOOL_GUARD_PLUGIN_FILE: &str = "agent-doc-tool-guard.js";

/// `#tmuxguardclaudeuser`: OpenCode has no command-hook config. Its plugin
/// `tool.execute.before` hook (`input.tool`, `output.args`) can block a call by
/// throwing. This adapter forwards the `bash` tool's call to the same
/// `agent-doc hook coined-id-pre-tool-use` handler in the `PreToolUse` payload
/// shape and throws when it exits 2. Every other outcome (agent-doc missing, a
/// timeout, any other exit) lets the call run.
pub(crate) const OPENCODE_TOOL_GUARD_PLUGIN: &str = r#"// agent-doc tool guard (#tmuxkittyterminal, #tmuxguardclaudeuser).
// Auto-installed by `agent-doc skill install --harness opencode`. Before OpenCode
// runs its `bash` tool, hand the call to `agent-doc hook coined-id-pre-tool-use`
// in the PreToolUse payload shape. Exit status 2 means refused, so throw to block.
// Anything else (agent-doc missing, a timeout, another exit) lets the call run.
import { spawnSync } from "node:child_process"
import { resolve } from "node:path"

export const AgentDocToolGuard = async ({ directory }) => ({
  "tool.execute.before": async (input, output) => {
    if (input?.tool !== "bash") return
    const args = output?.args ?? {}
    const base = typeof directory === "string" && directory ? directory : process.cwd()
    const payload = {
      hook_event_name: "PreToolUse",
      tool_name: "bash",
      tool_input: args,
      cwd: typeof args.workdir === "string" && args.workdir ? resolve(base, args.workdir) : base,
    }
    let result
    try {
      result = spawnSync("agent-doc", ["hook", "coined-id-pre-tool-use"], {
        input: JSON.stringify(payload),
        encoding: "utf8",
        timeout: 10000,
      })
    } catch {
      return
    }
    if (result && result.status === 2) {
      throw new Error(String(result.stderr || "").trim() || "[agent-doc] blocked")
    }
  },
})
"#;

pub(crate) fn install_opencode_user_hook_artifacts_at(dir: &Path) -> Result<()> {
    let plugins = dir.join(OPENCODE_PLUGIN_DIR);
    std::fs::create_dir_all(&plugins).with_context(|| format!("create {}", plugins.display()))?;
    write_if_changed(
        &plugins.join(OPENCODE_TOOL_GUARD_PLUGIN_FILE),
        OPENCODE_TOOL_GUARD_PLUGIN,
    )
}

/// Cursor's user config dir, `~/.cursor`.
fn cursor_user_config_dir() -> Option<PathBuf> {
    home_dir().map(|home| home.join(".cursor"))
}

fn install_cursor_user_hook_artifacts() -> Result<()> {
    let Some(dir) = cursor_user_config_dir() else {
        return Ok(());
    };
    if !user_layer_dir_writable(&dir) {
        return Ok(());
    }
    install_cursor_user_hook_artifacts_at(&dir)
}

/// `#tmuxguardclaudeuser`: a native Cursor `beforeShellExecution` entry in
/// `~/.cursor/hooks.json`. Cursor also imports `~/.claude/settings.json` while
/// its third-party import setting is on (the default); this entry keeps the
/// guard when that setting is off. Cursor's own format is flat
/// (`{"command": ...}` under the event, `"version": 1` at the root), unlike
/// Claude's matcher groups. The handler recognizes Cursor's payload and answers
/// with Cursor's JSON permission reply, exiting 2 on a refusal.
pub(crate) fn install_cursor_user_hook_artifacts_at(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("hooks.json");
    let mut root = if path.exists() {
        let content =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        if content.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str::<serde_json::Value>(&content)
                .with_context(|| format!("parse {}", path.display()))?
        }
    } else {
        serde_json::json!({})
    };
    let object = root
        .as_object_mut()
        .context("Cursor hooks.json root must be an object")?;
    object
        .entry("version")
        .or_insert_with(|| serde_json::json!(1));
    let hooks = object
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .context("Cursor hooks.json `hooks` must be an object")?;
    let entries = hooks
        .entry("beforeShellExecution")
        .or_insert_with(|| serde_json::json!([]));
    if !entries.is_array() {
        *entries = serde_json::json!([]);
    }
    let entries = entries.as_array_mut().expect("array ensured above");
    let present = entries.iter().any(|entry| {
        entry.get("command").and_then(serde_json::Value::as_str)
            == Some(COINED_ID_PRETOOLUSE_COMMAND)
    });
    if !present {
        entries.push(serde_json::json!({ "command": COINED_ID_PRETOOLUSE_COMMAND }));
    }
    let rendered = ensure_trailing_newline(&serde_json::to_string_pretty(&root)?);
    write_if_changed(&path, &rendered)
}

fn retire_codex_project_hook_commands(path: &Path) -> Result<()> {
    if !path.is_file() {
        return Ok(());
    }

    let content =
        std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut root = serde_json::from_str::<serde_json::Value>(&content)
        .with_context(|| format!("parse {}", path.display()))?;
    let hooks = root
        .as_object_mut()
        .context("Codex hooks.json root must be an object")?
        .get_mut("hooks")
        .and_then(serde_json::Value::as_object_mut);
    let Some(hooks_map) = hooks else {
        return Ok(());
    };

    retire_codex_hook_command(hooks_map, "UserPromptSubmit", CODEX_USER_PROMPT_COMMAND);
    retire_codex_hook_command(hooks_map, "Stop", CODEX_STOP_COMMAND);
    retire_codex_hook_command(hooks_map, "PostToolUse", STEERING_POSTTOOLUSE_COMMAND);

    let rendered = ensure_trailing_newline(&serde_json::to_string_pretty(&root)?);
    write_if_changed(path, &rendered)
}

fn retire_codex_hook_command(
    hooks_map: &mut serde_json::Map<String, serde_json::Value>,
    event: &str,
    command: &str,
) {
    let remove_event = if let Some(entries) = hooks_map
        .get_mut(event)
        .and_then(serde_json::Value::as_array_mut)
    {
        for entry in entries.iter_mut() {
            if let Some(hooks) = entry
                .get_mut("hooks")
                .and_then(serde_json::Value::as_array_mut)
            {
                hooks.retain(|hook| {
                    hook.get("type").and_then(serde_json::Value::as_str) != Some("command")
                        || hook.get("command").and_then(serde_json::Value::as_str) != Some(command)
                });
            }
        }
        entries.retain(|entry| {
            entry
                .get("hooks")
                .and_then(serde_json::Value::as_array)
                .is_none_or(|hooks| !hooks.is_empty())
        });
        entries.is_empty()
    } else {
        false
    };

    if remove_event {
        hooks_map.remove(event);
    }
}

const OPENCODE_COMMAND_CONTENT: &str = "\
---
description: \"Interactive document session with agent-doc\"
---

agent-doc $ARGUMENTS
";

fn install_opencode_command_file(root: Option<&Path>) -> Result<()> {
    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    let base = resolved.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let commands_dir = base.join(".opencode/commands");
    std::fs::create_dir_all(&commands_dir)?;
    let path = commands_dir.join("agent-doc.md");
    let needs_write = !path.exists()
        || std::fs::read_to_string(&path)
            .map(|existing| existing != OPENCODE_COMMAND_CONTENT)
            .unwrap_or(true);
    if needs_write {
        std::fs::write(&path, OPENCODE_COMMAND_CONTENT)
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

fn merge_codex_hooks_json(path: &Path) -> Result<()> {
    let mut root = if path.exists() {
        let content =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        serde_json::from_str::<serde_json::Value>(&content)
            .with_context(|| format!("parse {}", path.display()))?
    } else {
        serde_json::json!({})
    };

    let hooks = root
        .as_object_mut()
        .context("Codex hooks.json root must be an object")?
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    let hooks_map = hooks
        .as_object_mut()
        .context("Codex hooks.json `hooks` must be an object")?;

    ensure_codex_hook_command(
        hooks_map,
        "UserPromptSubmit",
        CODEX_USER_PROMPT_COMMAND,
        Some("Preparing agent-doc cycle"),
        Some(PREFLIGHT_HOOK_TIMEOUT_SECS),
    );
    ensure_codex_hook_command(
        hooks_map,
        "Stop",
        CODEX_STOP_COMMAND,
        Some("Checking agent-doc completion boundary"),
        Some(CODEX_STOP_HOOK_TIMEOUT_SECS),
    );
    // `#midturn-steering`: Codex `PostToolUse` accepts the same
    // `hookSpecificOutput.additionalContext` envelope as Claude Code. The
    // shared hook also carries throttled persistent status-sync checkpoints.
    ensure_codex_hook_command(
        hooks_map,
        "PostToolUse",
        STEERING_POSTTOOLUSE_COMMAND,
        None,
        Some(STEERING_HOOK_TIMEOUT_SECS),
    );
    // `#tmuxguardclaudeinstall`: the same `PreToolUse` guard the Claude install
    // wires. It hosts the live-tmux-server guard (`#tmuxkittyterminal`), which
    // needs no session document, so the user-level layer is the right owner:
    // it covers every Codex project, governed or not. No matcher, matching
    // Claude: the handler filters by tool name and allows what it does not
    // recognize.
    ensure_codex_hook_command(
        hooks_map,
        "PreToolUse",
        COINED_ID_PRETOOLUSE_COMMAND,
        None,
        None,
    );

    let rendered = ensure_trailing_newline(&serde_json::to_string_pretty(&root)?);
    write_if_changed(path, &rendered)
}

/// `#coinedid` mid-turn guard. `PreToolUse` fires before the tool runs, so a
/// coined `#id` is refused BEFORE it reaches source or a commit message — the
/// post-commit `session-check` warning can only report damage already done.
const COINED_ID_PRETOOLUSE_COMMAND: &str = "agent-doc hook coined-id-pre-tool-use";

/// `#preflightinbinary`. `UserPromptSubmit` fires when the `agent-doc <FILE>`
/// trigger arrives, so the binary runs its own preflight and its stdout becomes
/// the injected cycle contract — the agent gets the contract *with* the prompt
/// instead of having to remember to shell back for it. The handler recognizes
/// only a bare `agent-doc <FILE>` first line and no-ops on everything else, so
/// it cannot perturb an ordinary prompt.
const PREFLIGHT_USER_PROMPT_COMMAND: &str = "agent-doc hook preflight-user-prompt-submit";
/// `#midturn-steering`. `PostToolUse` fires after every tool call, so the
/// binary can hand the running turn operator edits to `agent:queue` and the
/// exchange as soon as they settle, instead of at the next cycle boundary. The
/// same owner-only surface periodically re-prompts a persistent status-sync
/// contract during long turns. The handler is silent with no active cycle or
/// nothing due, short-circuits steering on an unchanged document stat, and
/// never fails the tool call.
pub(crate) const STEERING_POSTTOOLUSE_COMMAND: &str = "agent-doc hook steering-post-tool-use";
/// Harness deadline for the steering hook. The hot path is a stat plus two
/// `state.db` reads; the bound only covers a cold cycle-state lookup.
pub(crate) const STEERING_HOOK_TIMEOUT_SECS: u64 = 10;
/// Consequential Claude Stop boundary: a clean closeout with a durable next
/// queue head is not allowed to become a final answer.
const CLAUDE_STOP_COMMAND: &str = "agent-doc hook claude-stop";
/// Claude Code does not fire `Stop` for a subagent. This distinct command is
/// the project `SubagentStop` hook (`#workerquotaautodetect`). Grok remaps the
/// Stop hook as well; the handler is quiet when both fire.
const SUBAGENT_STOP_COMMAND: &str = "agent-doc hook subagent-stop";
/// `#autohandoff`. Claude Code and Grok Build both load this project hook file.
/// `PreCompact` fires for manual `/compact` and for automatic low-context
/// compaction. The handler records running claims and never blocks compaction.
const PRECOMPACT_COMMAND: &str = "agent-doc hook pre-compact";
const PRECOMPACT_HOOK_TIMEOUT_SECS: u64 = 15;

/// `timeout` written onto installed Claude/Codex `UserPromptSubmit` preflight hooks.
///
/// Claude Code defaults an untimed hook to 30s and **discards its output** on
/// expiry. Preflight measured 23-34s on an 87KB session document (2026-08-09),
/// so the default sat right on the cliff: a slow admission produced no contract
/// and no reason, which is indistinguishable from an unwired hook
/// (`#hookcontractlost`). This is deliberately well above the observed worst case
/// and above [`crate::preflight_hook::HOOK_ADMISSION_BUDGET_SECS`], so the binary
/// always gets to name its own overrun before the harness kills it silently.
pub(crate) const PREFLIGHT_HOOK_TIMEOUT_SECS: u64 = 120;

/// Outer harness timeout for the Codex Stop backstop. The Stop implementation
/// returns its own fail-closed JSON response first; this larger deadline exists
/// only so the harness never discards that response.
pub(crate) const CODEX_STOP_HOOK_TIMEOUT_SECS: u64 = 60;
pub(crate) const CLAUDE_STOP_HOOK_TIMEOUT_SECS: u64 = 15;

/// The harness timeout is the outer bound and the binary's own budget the inner
/// one. If they ever crossed, the harness would kill the hook before it could
/// name its overrun and the silence both exist to prevent would return — so this
/// is a compile-time invariant rather than a test.
const _: () = assert!(
    PREFLIGHT_HOOK_TIMEOUT_SECS > crate::preflight_hook::HOOK_ADMISSION_BUDGET_SECS,
    "the installed hook timeout must exceed the binary's admission budget"
);
const _: () = assert!(
    CODEX_STOP_HOOK_TIMEOUT_SECS > agent_doc_codex_stop_io::STOP_HOOK_BUDGET_SECS,
    "the installed Codex Stop timeout must exceed the binary's Stop budget"
);
// `#claudestopbudget`: Claude Code cancels a Stop hook at this timeout and
// discards its output, so the binary must answer first with margin for
// process start and exit.
const _: () = assert!(
    CLAUDE_STOP_HOOK_TIMEOUT_SECS >= agent_doc_codex_stop_io::CLAUDE_STOP_HOOK_BUDGET_SECS + 3,
    "the installed Claude Stop timeout must exceed the binary's Claude Stop budget with margin"
);

/// Claude Code's deadline for a `UserPromptSubmit` hook entry that carries no
/// explicit `timeout`. On expiry Claude **discards the hook's output**, so an
/// untimed preflight entry silently reproduces `#hookcontractlost`.
pub(crate) const CLAUDE_DEFAULT_HOOK_TIMEOUT_SECS: u64 = 30;

/// The preflight `timeout` a Claude `settings.json` actually wires, in seconds.
///
/// `None` means the file does not wire our preflight hook at all (it may be
/// installed in another settings layer). `Some(30)` is returned for an entry
/// present without a `timeout`, because that is the deadline Claude enforces —
/// the distinction that matters downstream is the effective deadline, not
/// whether the key was written.
pub(crate) fn installed_preflight_hook_timeout_secs(settings: &str) -> Option<u64> {
    let root = serde_json::from_str::<serde_json::Value>(settings).ok()?;
    root.get("hooks")?
        .get("UserPromptSubmit")?
        .as_array()?
        .iter()
        .filter_map(|entry| entry.get("hooks")?.as_array())
        .flatten()
        .find(|hook| {
            hook.get("command").and_then(|v| v.as_str()) == Some(PREFLIGHT_USER_PROMPT_COMMAND)
        })
        .map(|hook| {
            hook.get("timeout")
                .and_then(|v| v.as_u64())
                .unwrap_or(CLAUDE_DEFAULT_HOOK_TIMEOUT_SECS)
        })
}

/// The preflight hook `timeout` that fits an admission `budget` (GH #127).
///
/// The binary clamps its budget to the installed timeout minus its report
/// headroom, so an operator who raises `AGENT_DOC_PREFLIGHT_HOOK_BUDGET_SECS`
/// past the installed timeout gets nothing unless the timeout rises too. This
/// keeps the default gap between [`PREFLIGHT_HOOK_TIMEOUT_SECS`] and
/// [`crate::preflight_hook::HOOK_ADMISSION_BUDGET_SECS`] above any larger
/// budget, and never goes below the default timeout.
pub(crate) fn preflight_hook_timeout_for_budget(budget: std::time::Duration) -> u64 {
    const GAP: u64 =
        PREFLIGHT_HOOK_TIMEOUT_SECS - crate::preflight_hook::HOOK_ADMISSION_BUDGET_SECS;
    PREFLIGHT_HOOK_TIMEOUT_SECS.max(budget.as_secs().saturating_add(GAP))
}

/// One hook of the required agent-doc Claude-format project hook set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RequiredClaudeHook {
    pub(crate) event: &'static str,
    pub(crate) command: &'static str,
    pub(crate) status_message: Option<&'static str>,
    pub(crate) timeout_secs: Option<u64>,
}

/// `#nestedhookdrift`: THE required agent-doc hook set for a project
/// `.claude/settings.json`, in install order. Every writer of project Claude
/// hooks goes through [`ensure_claude_hooks_in_settings`] with this list, so an
/// explicit `skill install`, a preflight admission, `agent-doc start`, and the
/// install/upgrade reconcile can never disagree about what "installed" means.
///
/// Claude Code and Grok Build (which loads Claude-format hooks from
/// `<git root>/.claude/settings.json`) both run this file, so it is the single
/// project surface; agent-doc never writes a `.grok/hooks/*.json` copy, which
/// Grok would run a second time.
///
/// `preflight_timeout_secs` is raised to at least [`PREFLIGHT_HOOK_TIMEOUT_SECS`].
pub(crate) fn required_claude_project_hooks(
    preflight_timeout_secs: u64,
) -> [RequiredClaudeHook; 9] {
    let hook = |event, command, status_message, timeout_secs| RequiredClaudeHook {
        event,
        command,
        status_message,
        timeout_secs,
    };
    [
        // Turn-in-progress pane monitor (`#claude-busy-status-during-active-turn`).
        hook("UserPromptSubmit", TURN_STATUS_ACTIVE_COMMAND, None, None),
        hook("Stop", TURN_STATUS_IDLE_COMMAND, None, None),
        // Consequential Stop boundary: a clean closeout with a durable next
        // queue head is not allowed to become a final answer.
        hook(
            "Stop",
            CLAUDE_STOP_COMMAND,
            Some("Checking agent-doc queue continuation"),
            Some(CLAUDE_STOP_HOOK_TIMEOUT_SECS),
        ),
        // `#workerquotaautodetect`: Claude Code does not deliver `Stop` to a
        // subagent. Grok may also remap the Stop command above onto this
        // event; the handler records a usage limit once and stays quiet after.
        hook(
            "SubagentStop",
            SUBAGENT_STOP_COMMAND,
            Some("Recording a subagent usage limit"),
            Some(CLAUDE_STOP_HOOK_TIMEOUT_SECS),
        ),
        hook("SessionStart", TURN_STATUS_IDLE_COMMAND, None, None),
        // `#autohandoff`: record running claims before compaction drops them
        // from the coordinator's context. Both manual and automatic triggers.
        hook(
            "PreCompact",
            PRECOMPACT_COMMAND,
            Some("Recording cross-harness handoff"),
            Some(PRECOMPACT_HOOK_TIMEOUT_SECS),
        ),
        // No matcher: the handler filters by tool name itself and allows
        // everything it does not recognize, so the guard cannot wedge a turn on
        // an unknown tool.
        hook("PreToolUse", COINED_ID_PRETOOLUSE_COMMAND, None, None),
        // `#midturn-steering`: no matcher, so steering reaches the turn after
        // any tool call (a long Bash build is exactly when the operator steers).
        hook(
            "PostToolUse",
            STEERING_POSTTOOLUSE_COMMAND,
            None,
            Some(STEERING_HOOK_TIMEOUT_SECS),
        ),
        // `#preflightinbinary`: run preflight in-binary on the trigger prompt so
        // the cycle contract arrives with the prompt rather than a round trip
        // later.
        hook(
            "UserPromptSubmit",
            PREFLIGHT_USER_PROMPT_COMMAND,
            None,
            Some(preflight_timeout_secs.max(PREFLIGHT_HOOK_TIMEOUT_SECS)),
        ),
    ]
}

/// One change [`ensure_claude_hooks_in_settings`] made (or, read-only, would make).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaudeHookChange {
    /// The hook was absent from the event and was appended as a new entry.
    Added {
        event: &'static str,
        command: &'static str,
        timeout_secs: Option<u64>,
    },
    /// Our own entry was present; its timeout (or status message) was raised to
    /// the current value. Raise-only: a larger operator timeout is kept.
    Updated {
        event: &'static str,
        command: &'static str,
        timeout_from: Option<u64>,
        timeout_to: Option<u64>,
    },
}

impl std::fmt::Display for ClaudeHookChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Added {
                event,
                command,
                timeout_secs,
            } => {
                write!(f, "added {event} `{command}`")?;
                if let Some(timeout) = timeout_secs {
                    write!(f, " (timeout {timeout}s)")?;
                }
                Ok(())
            }
            Self::Updated {
                event,
                command,
                timeout_from,
                timeout_to,
            } => {
                write!(f, "updated {event} `{command}`")?;
                if timeout_from != timeout_to {
                    let from = timeout_from.map_or_else(
                        || format!("unset={CLAUDE_DEFAULT_HOOK_TIMEOUT_SECS}s default"),
                        |secs| format!("{secs}s"),
                    );
                    let to = timeout_to.map_or_else(|| "unset".to_string(), |s| format!("{s}s"));
                    write!(f, " (timeout {from} -> {to})")?;
                }
                Ok(())
            }
        }
    }
}

/// An order-preserving JSON tree for operator-owned settings files.
///
/// The runtime `serde_json` build has no `preserve_order`, so a
/// `serde_json::Value` round trip re-sorts every object's keys: an additive
/// hook reconcile would then "rewrite" operator hooks and top-level settings it
/// never meant to touch. Parsing into this tree keeps every key where the
/// operator put it, so the only bytes that change are the hooks agent-doc adds
/// or repairs.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum OrderedJson {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<OrderedJson>),
    Object(indexmap::IndexMap<String, OrderedJson>),
}

impl OrderedJson {
    fn get(&self, key: &str) -> Option<&OrderedJson> {
        match self {
            Self::Object(map) => map.get(key),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(value) => value.as_u64(),
            _ => None,
        }
    }

    fn is_command_hook(&self, command: &str) -> bool {
        self.get("type").and_then(Self::as_str) == Some("command")
            && self.get("command").and_then(Self::as_str) == Some(command)
    }
}

/// Additively apply `required` to an ordered `hooks` object, returning every
/// change.
///
/// Never removes, reorders, or rewrites an operator hook: a missing hook is
/// appended as its own entry at the end of its event (a missing event at the
/// end of `hooks`), and an existing entry is touched only when it is
/// agent-doc's own command (exact match) and its status message differs or its
/// timeout is below the required one (raise-only, GH #127).
fn apply_required_claude_hooks(
    hooks_map: &mut indexmap::IndexMap<String, OrderedJson>,
    required: &[RequiredClaudeHook],
) -> Vec<ClaudeHookChange> {
    let mut changes = Vec::new();
    for spec in required {
        let entries = hooks_map
            .entry(spec.event.to_string())
            .or_insert_with(|| OrderedJson::Array(Vec::new()));
        let OrderedJson::Array(entries) = entries else {
            // Validated by the caller before any change is applied.
            continue;
        };
        let existing = entries
            .iter_mut()
            .filter_map(|entry| match entry {
                OrderedJson::Object(entry) => match entry.get_mut("hooks") {
                    Some(OrderedJson::Array(hooks)) => Some(hooks),
                    _ => None,
                },
                _ => None,
            })
            .flatten()
            .find(|hook| hook.is_command_hook(spec.command));
        if let Some(OrderedJson::Object(hook)) = existing {
            let timeout_from = hook.get("timeout").and_then(OrderedJson::as_u64);
            let mut changed = false;
            if let Some(status) = spec.status_message
                && hook.get("statusMessage").and_then(OrderedJson::as_str) != Some(status)
            {
                hook.insert(
                    "statusMessage".to_string(),
                    OrderedJson::String(status.to_string()),
                );
                changed = true;
            }
            let mut timeout_to = timeout_from;
            if let Some(timeout) = spec.timeout_secs
                && timeout_from.is_none_or(|installed| installed < timeout)
            {
                hook.insert("timeout".to_string(), OrderedJson::Number(timeout.into()));
                timeout_to = Some(timeout);
                changed = true;
            }
            if changed {
                changes.push(ClaudeHookChange::Updated {
                    event: spec.event,
                    command: spec.command,
                    timeout_from,
                    timeout_to,
                });
            }
            continue;
        }
        // Keys in the order the sorted `serde_json` renderer always wrote them,
        // so a new entry looks like every entry agent-doc installed before.
        let mut hook = indexmap::IndexMap::new();
        hook.insert(
            "command".to_string(),
            OrderedJson::String(spec.command.to_string()),
        );
        if let Some(status) = spec.status_message {
            hook.insert(
                "statusMessage".to_string(),
                OrderedJson::String(status.to_string()),
            );
        }
        if let Some(timeout) = spec.timeout_secs {
            hook.insert("timeout".to_string(), OrderedJson::Number(timeout.into()));
        }
        hook.insert(
            "type".to_string(),
            OrderedJson::String("command".to_string()),
        );
        let mut entry = indexmap::IndexMap::new();
        entry.insert(
            "hooks".to_string(),
            OrderedJson::Array(vec![OrderedJson::Object(hook)]),
        );
        entries.push(OrderedJson::Object(entry));
        changes.push(ClaudeHookChange::Added {
            event: spec.event,
            command: spec.command,
            timeout_secs: spec.timeout_secs,
        });
    }
    changes
}

/// Ensure the required agent-doc hook set in one Claude-format `settings.json`.
///
/// Additive and idempotent: missing hooks are appended, our own entries get a
/// raise-only timeout repair, and every operator hook and setting keeps its
/// bytes and key order (the file is re-rendered only when something changed).
/// A missing or blank file is treated as `{}`. A malformed file, or an event
/// value that is not an array, is an error rather than something to overwrite.
/// With `write = false` nothing is written and the result is what WOULD change,
/// which is the read-only drift check.
pub(crate) fn ensure_claude_hooks_in_settings(
    path: &Path,
    preflight_timeout_secs: u64,
    write: bool,
) -> Result<Vec<ClaudeHookChange>> {
    let existing = match std::fs::read_to_string(path) {
        Ok(content) => Some(content),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    let mut root = match existing.as_deref() {
        Some(content) if !content.trim().is_empty() => serde_json::from_str::<OrderedJson>(content)
            .with_context(|| format!("parse {}", path.display()))?,
        _ => OrderedJson::Object(indexmap::IndexMap::new()),
    };
    let required = required_claude_project_hooks(preflight_timeout_secs);
    let OrderedJson::Object(root_map) = &mut root else {
        anyhow::bail!("{} root must be an object", path.display());
    };
    let OrderedJson::Object(hooks_map) = root_map
        .entry("hooks".to_string())
        .or_insert_with(|| OrderedJson::Object(indexmap::IndexMap::new()))
    else {
        anyhow::bail!("{} `hooks` must be an object", path.display());
    };
    for spec in &required {
        if let Some(value) = hooks_map.get(spec.event)
            && !matches!(value, OrderedJson::Array(_))
        {
            anyhow::bail!(
                "{} `hooks.{}` is not an array; refusing to rewrite operator hook settings",
                path.display(),
                spec.event
            );
        }
    }
    let changes = apply_required_claude_hooks(hooks_map, &required);
    if changes.is_empty() || !write {
        return Ok(changes);
    }
    ensure_parent_dir(path)?;
    let rendered = ensure_trailing_newline(&serde_json::to_string_pretty(&root)?);
    std::fs::write(path, rendered).with_context(|| format!("write {}", path.display()))?;
    Ok(changes)
}

/// Whether a settings file already wires any agent-doc hook command.
fn settings_reference_agent_doc_hooks(content: &str) -> bool {
    let Ok(root) = serde_json::from_str::<serde_json::Value>(content) else {
        return false;
    };
    root.get("hooks")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flat_map(|hooks| hooks.values())
        .filter_map(serde_json::Value::as_array)
        .flatten()
        .filter_map(|entry| entry.get("hooks").and_then(serde_json::Value::as_array))
        .flatten()
        .filter_map(|hook| hook.get("command").and_then(serde_json::Value::as_str))
        .any(|command| command.trim_start().starts_with("agent-doc "))
}

/// The outcome of reconciling one project directory's Claude hook settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaudeHookStatus {
    /// Every required hook is present with a current timeout.
    Current,
    /// Missing or stale hooks: applied when writing, otherwise what would change.
    Drift(Vec<ClaudeHookChange>),
    /// Not an agent-doc project (no `.agent-doc/` and no agent-doc hooks in an
    /// existing settings file), so nothing is created or touched.
    NotAgentDocProject,
    /// An agent-doc project (`.agent-doc/` state) whose settings wire no
    /// agent-doc hook yet, and the [`HookInstallPolicy`] does not allow the
    /// first install: no session document lives there. Nothing is created;
    /// `agent-doc skill hooks --fix --root DIR` installs anyway.
    NoSessionDocument,
    /// The directory resolves to the user layer (`~/.claude`), which gets only
    /// the `PreToolUse` guard (`#tmuxguardclaudeuser`), never the project set.
    UserLayer,
    /// A test process may not write outside its runtime scope
    /// (`#testisolationleaks`).
    OutOfTestScope,
}

/// One project directory's reconcile report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClaudeHookReport {
    pub(crate) project_dir: PathBuf,
    pub(crate) settings: PathBuf,
    pub(crate) created: bool,
    pub(crate) status: ClaudeHookStatus,
}

impl ClaudeHookReport {
    /// The exact command that repairs this project's drift.
    pub(crate) fn fix_command(&self) -> String {
        format!(
            "agent-doc skill hooks --fix --root {}",
            self.project_dir.display()
        )
    }

    /// Log each applied change to stderr (the hook log on the preflight path).
    pub(crate) fn log_applied(&self, origin: &str) {
        let ClaudeHookStatus::Drift(changes) = &self.status else {
            return;
        };
        if self.created {
            eprintln!(
                "[agent-doc] {origin}: created {} with the agent-doc hook set",
                self.settings.display()
            );
        }
        for change in changes {
            eprintln!(
                "[agent-doc] {origin}: {} in {}; takes effect when Claude Code / Grok next load settings",
                change,
                self.settings.display()
            );
        }
    }
}

/// Whether `project_dir`'s `.claude` is the Claude user layer: `$HOME` itself
/// (`~/.agent-doc` exists here, so `$HOME` IS an `.agent-doc` root) or the
/// configured `$CLAUDE_CONFIG_DIR`. The user layer carries only the
/// `PreToolUse` guard (`#tmuxguardclaudeuser`).
fn is_claude_user_layer_dir(
    project_dir: &Path,
    home: Option<&Path>,
    claude_user_config: Option<&Path>,
) -> bool {
    home.is_some_and(|home| same_dir(project_dir, home))
        || claude_user_config.is_some_and(|dir| same_dir(&project_dir.join(".claude"), dir))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (a.canonicalize(), b.canonicalize()),
            (Ok(a), Ok(b)) if a == b
        )
}

/// When a reconcile may make the FIRST agent-doc install into a project's
/// settings: create a missing `.claude/settings.json`, or add hooks to one that
/// wires no agent-doc hook yet. Repairing a file that already wires an
/// agent-doc hook is always allowed.
///
/// `.agent-doc/` alone is not enough: agent-doc leaves that state directory in
/// every repo a controller, a supervisor, or a test fixture ever touched, and a
/// `make install` fan-out that treated it as opt-in created untracked settings
/// files in ~18 submodules that hold no session at all.
#[derive(Debug, Clone, Copy)]
pub(crate) enum HookInstallPolicy<'a> {
    /// An explicit operator request (`skill hooks --fix --root DIR`): any
    /// agent-doc project.
    Explicit,
    /// A document-driven path (preflight admission, `agent-doc start`): only
    /// when this session document lives inside the directory.
    SessionDocument(&'a Path),
    /// The known-project fan-out (`--known-projects`, `make install`,
    /// `agent-doc upgrade`): only when a bounded scan finds a session document.
    ScanForSessionDocument,
}

/// Whether `document` is an opted-in agent-doc session document (agent-doc
/// frontmatter, a `[documents] include` match, or the project's
/// `auto_session_for_all_md` escape hatch).
fn is_session_document_file(document: &Path) -> bool {
    std::fs::read_to_string(document).is_ok_and(|content| {
        agent_doc_frontmatter_io::session::is_agent_doc_document_for_file(&content, document)
    })
}

/// Upper bound on directory entries the session-document scan visits per root.
const SESSION_DOCUMENT_SCAN_BUDGET: usize = 20_000;

/// What [`session_documents_under`] found.
pub(crate) struct SessionDocumentScan {
    /// Sorted, so a search over them is deterministic.
    pub documents: Vec<std::path::PathBuf>,
    /// The scan ran out of budget, so `documents` may be incomplete.
    pub exhausted: bool,
}

/// Every session document under `root` (`#decisionsearchnofile`).
pub(crate) fn session_documents_under(root: &Path) -> SessionDocumentScan {
    let mut documents = Vec::new();
    let exhausted = visit_session_documents(
        root,
        &mut |path| {
            documents.push(path);
            std::ops::ControlFlow::Continue(())
        },
        &mut |_| {},
    );
    documents.sort();
    SessionDocumentScan {
        documents,
        exhausted,
    }
}

/// How deep [`session_documents_with_nested_projects`] follows nested projects.
const NESTED_PROJECT_DEPTH: usize = 3;

/// [`session_documents_under`] plus the session documents of every nested
/// agent-doc project under `root` (a git submodule or nested repository that
/// holds `.agent-doc/`), each read with its own project config
/// (`#mergereport`: `decision cites` from a superproject sees the rows a
/// submodule's session documents hold).
pub(crate) fn session_documents_with_nested_projects(root: &Path) -> SessionDocumentScan {
    let mut documents = Vec::new();
    let mut exhausted = false;
    let mut pending = vec![(root.to_path_buf(), 0usize)];
    while let Some((project, depth)) = pending.pop() {
        let mut nested = Vec::new();
        exhausted |= visit_session_documents(
            &project,
            &mut |path| {
                documents.push(path);
                std::ops::ControlFlow::Continue(())
            },
            &mut |dir| nested.push(dir),
        );
        if depth < NESTED_PROJECT_DEPTH {
            pending.extend(
                nested
                    .into_iter()
                    .filter(|dir| dir.join(".agent-doc").is_dir())
                    .map(|dir| (dir, depth + 1)),
            );
        }
    }
    documents.sort();
    documents.dedup();
    SessionDocumentScan {
        documents,
        exhausted,
    }
}

/// Whether `root` holds at least one session document.
pub(crate) fn root_holds_session_document(root: &Path) -> bool {
    let mut found = false;
    visit_session_documents(
        root,
        &mut |_| {
            found = true;
            std::ops::ControlFlow::Break(())
        },
        &mut |_| {},
    );
    found
}

/// Visit `root`'s session documents by a bounded scan that skips hidden and
/// underscore directories, build output, and nested git repositories (each is
/// its own project; `nested` sees each one skipped). Returns whether the
/// budget ran out.
fn visit_session_documents(
    root: &Path,
    visit: &mut dyn FnMut(std::path::PathBuf) -> std::ops::ControlFlow<()>,
    nested: &mut dyn FnMut(std::path::PathBuf),
) -> bool {
    const SKIP: [&str; 6] = ["node_modules", "target", "dist", "build", "vendor", "tmp"];
    let config = agent_doc_project_config_io::load_project_for_root(root);
    let mut budget = SESSION_DOCUMENT_SCAN_BUDGET;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if budget == 0 {
                return true;
            }
            budget -= 1;
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if name.starts_with('.') || name.starts_with('_') || SKIP.contains(&name) {
                    continue;
                }
                if path.join(".git").exists() {
                    nested(path);
                    continue;
                }
                stack.push(path);
            } else if kind.is_file() && name.ends_with(".md") && !name.ends_with(".done.md") {
                let Ok(content) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                if agent_doc_frontmatter::project_config::is_agent_doc_document(
                    &rel, &content, &config,
                ) && visit(path).is_break()
                {
                    return false;
                }
            }
        }
    }
    false
}

fn first_install_allowed(project_dir: &Path, policy: HookInstallPolicy<'_>) -> bool {
    match policy {
        HookInstallPolicy::Explicit => true,
        HookInstallPolicy::SessionDocument(document) => {
            let document = document
                .canonicalize()
                .unwrap_or_else(|_| document.to_path_buf());
            let dir = project_dir
                .canonicalize()
                .unwrap_or_else(|_| project_dir.to_path_buf());
            document.starts_with(&dir) && is_session_document_file(&document)
        }
        HookInstallPolicy::ScanForSessionDocument => root_holds_session_document(project_dir),
    }
}

/// Ensure the required agent-doc hook set for one project directory
/// (`<project_dir>/.claude/settings.json`), the `#nestedhookdrift` reconcile.
///
/// A file that already wires an agent-doc hook is repaired. The first install
/// (a missing file, or one wiring no agent-doc hook) needs an agent-doc project
/// (`.agent-doc/` in `project_dir`) AND `policy`'s consent, so a bare state
/// directory never grows a settings file. The user layer and, in a test
/// process, any path outside the runtime scope are never written.
/// `write = false` is the read-only drift check.
pub(crate) fn ensure_claude_project_hooks(
    project_dir: &Path,
    preflight_timeout_secs: u64,
    write: bool,
    policy: HookInstallPolicy<'_>,
) -> Result<ClaudeHookReport> {
    let settings = project_dir.join(".claude").join("settings.json");
    let report = |created, status| ClaudeHookReport {
        project_dir: project_dir.to_path_buf(),
        settings: settings.clone(),
        created,
        status,
    };
    if is_claude_user_layer_dir(
        project_dir,
        home_dir().as_deref(),
        claude_user_config_dir().as_deref(),
    ) {
        return Ok(report(false, ClaudeHookStatus::UserLayer));
    }
    let existing = match std::fs::read_to_string(&settings) {
        Ok(content) => Some(content),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err).with_context(|| format!("read {}", settings.display())),
    };
    let wires_agent_doc = existing
        .as_deref()
        .is_some_and(settings_reference_agent_doc_hooks);
    if !wires_agent_doc {
        if !project_dir.join(".agent-doc").is_dir() {
            return Ok(report(false, ClaudeHookStatus::NotAgentDocProject));
        }
        if !first_install_allowed(project_dir, policy) {
            return Ok(report(false, ClaudeHookStatus::NoSessionDocument));
        }
    }
    if write && !agent_doc_fs::path_in_test_runtime_scope(&settings) {
        return Ok(report(false, ClaudeHookStatus::OutOfTestScope));
    }
    let changes = ensure_claude_hooks_in_settings(&settings, preflight_timeout_secs, write)?;
    if changes.is_empty() {
        return Ok(report(false, ClaudeHookStatus::Current));
    }
    Ok(report(existing.is_none(), ClaudeHookStatus::Drift(changes)))
}

/// Why `dir` is not a project root a settings file may be written to, if it is
/// not: a path inside agent-doc or harness state (`.agent-doc/`, `.claude/`,
/// `.git/`). The controller registry is the process table, so a stray
/// controller launched for `<root>/.agent-doc` or a skill folder names exactly
/// such a "root".
pub(crate) fn state_dir_skip_reason(dir: &Path) -> Option<String> {
    dir.components().find_map(|component| {
        let name = component.as_os_str().to_str()?;
        matches!(name, ".agent-doc" | ".claude" | ".git")
            .then(|| format!("inside a `{name}` state directory"))
    })
}

/// Why a known-project root (controller registry or superproject fan-out) is
/// skipped, if it is: [`state_dir_skip_reason`], a temp / test-fixture
/// directory (under one of `temp_roots`, or a `.tmp*` tempfile component — a
/// leaked fixture controller), or not a git working-tree root.
pub(crate) fn known_root_skip_reason(dir: &Path, temp_roots: &[PathBuf]) -> Option<String> {
    if let Some(reason) = state_dir_skip_reason(dir) {
        return Some(reason);
    }
    let canonical = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let in_temp_root = temp_roots.iter().any(|temp| {
        let temp_canonical = temp.canonicalize().unwrap_or_else(|_| temp.clone());
        dir.starts_with(temp) || canonical.starts_with(&temp_canonical)
    });
    let tempfile_component = canonical.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| name.starts_with(".tmp"))
    });
    if in_temp_root || tempfile_component {
        return Some("a temp / test-fixture directory".to_string());
    }
    if !canonical.join(".git").exists() {
        return Some("not a git working-tree root".to_string());
    }
    None
}

/// The temp roots a known-project root must not live under.
fn system_temp_roots() -> Vec<PathBuf> {
    let mut roots = vec![
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/var/tmp"),
    ];
    roots.dedup();
    roots
}

/// The git working-tree root that holds `path`: the nearest ancestor with a
/// `.git` entry (a directory for a plain clone, a gitfile for a submodule or a
/// linked worktree). This is the directory Claude Code and Grok load
/// `.claude/settings.json` from for a session rooted in that repository, and the
/// boundary `#cross-repo-owner-guard` draws. A filesystem walk instead of
/// `git rev-parse --show-toplevel` keeps the preflight hot path free of a
/// subprocess, and is immune to an inherited `GIT_DIR`.
pub(crate) fn git_worktree_root_of(path: &Path) -> Option<PathBuf> {
    let anchored = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let anchored = anchored.canonicalize().unwrap_or(anchored);
    let start = if anchored.is_dir() {
        anchored.as_path()
    } else {
        anchored.parent()?
    };
    start
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/// The project directories whose Claude hook settings serve `document`: its own
/// git working-tree root (a submodule gets its own file) and its `.agent-doc`
/// project root when that differs (a submodule with no local `.agent-doc/`
/// collapses into the superproject's).
pub(crate) fn document_hook_project_dirs(document: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut push = |dir: PathBuf| {
        if let Some(reason) = state_dir_skip_reason(&dir) {
            eprintln!(
                "[agent-doc] hooks: skipping {} for {}: {reason}",
                dir.display(),
                document.display()
            );
            return;
        }
        if !dirs.iter().any(|known| same_dir(known, &dir)) {
            dirs.push(dir);
        }
    };
    if let Some(root) = git_worktree_root_of(document) {
        push(root);
    }
    if let Some(root) = agent_doc_fs::find_project_root(document) {
        push(root);
    }
    dirs
}

/// Best-effort reconcile of the hook settings serving `document`, for paths
/// that already touch a document's project (`agent-doc start`). A failure is
/// reported, never propagated: a settings file must not block a session.
pub(crate) fn reconcile_document_project_hooks(document: &Path, origin: &str) {
    for dir in document_hook_project_dirs(document) {
        match ensure_claude_project_hooks(
            &dir,
            PREFLIGHT_HOOK_TIMEOUT_SECS,
            true,
            HookInstallPolicy::SessionDocument(document),
        ) {
            Ok(report) => report.log_applied(origin),
            Err(err) => eprintln!(
                "[agent-doc] {origin}: could not reconcile agent-doc hooks in {}: {err:#}",
                dir.join(".claude/settings.json").display()
            ),
        }
    }
}

/// Every project root this process knows about: roots served by a live
/// project controller (the controller registry is the process table) plus the
/// `.agent-doc` roots of the current superproject and its submodules. Unknown
/// checkouts (no live controller, outside this superproject) are not guessed at;
/// `--root` names them explicitly. A candidate that is not a git working-tree
/// root, or lives inside a state directory or a temp / test-fixture directory,
/// is skipped and logged ([`known_root_skip_reason`]).
pub(crate) fn known_hook_project_dirs() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        let base = agent_doc_fs::find_project_root(&cwd).unwrap_or(cwd);
        for project in crate::fleet_board_cmd::project_roots(&base, false) {
            candidates.push(project.root);
        }
    }
    candidates.extend(agent_doc_controller_io::process::controller_project_roots(
        std::process::id(),
    ));
    filter_known_hook_project_dirs(candidates, &system_temp_roots())
}

/// Drop and log every known-root candidate [`known_root_skip_reason`] rejects,
/// and de-duplicate the rest.
pub(crate) fn filter_known_hook_project_dirs(
    candidates: impl IntoIterator<Item = PathBuf>,
    temp_roots: &[PathBuf],
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in candidates {
        if dirs.iter().any(|known| same_dir(known, &dir)) {
            continue;
        }
        if let Some(reason) = known_root_skip_reason(&dir, temp_roots) {
            eprintln!(
                "[agent-doc] skill hooks: skipping known root {}: {reason}",
                dir.display()
            );
            continue;
        }
        dirs.push(dir);
    }
    dirs
}

/// `agent-doc skill hooks`: report (read-only) or, with `fix`, ensure the
/// required agent-doc hook set in each project's `.claude/settings.json`.
///
/// Read-only drift exits non-zero so it is visible to scripts; every drifted
/// project names its exact fix command. A per-project error is reported and the
/// remaining projects still run; any error makes the command fail.
pub fn run_hooks_command(roots: &[PathBuf], known_projects: bool, fix: bool) -> Result<()> {
    // An explicit `--root` is the operator's consent to a first install; every
    // discovered directory needs a session document first.
    let mut dirs: Vec<(PathBuf, bool)> = Vec::new();
    let mut push = |dir: PathBuf, explicit: bool| {
        if !dirs.iter().any(|(known, _)| same_dir(known, &dir)) {
            dirs.push((dir, explicit));
        }
    };
    for root in roots {
        push(root.canonicalize().unwrap_or_else(|_| root.clone()), true);
    }
    if known_projects {
        for dir in known_hook_project_dirs() {
            push(dir, false);
        }
    }
    if roots.is_empty() && !known_projects {
        let cwd = std::env::current_dir().context("read current directory")?;
        for dir in document_hook_project_dirs(&cwd) {
            push(dir, false);
        }
    }
    let mut drifted = 0usize;
    let mut errors = 0usize;
    for (dir, explicit) in &dirs {
        let policy = if *explicit {
            HookInstallPolicy::Explicit
        } else {
            HookInstallPolicy::ScanForSessionDocument
        };
        match ensure_claude_project_hooks(dir, PREFLIGHT_HOOK_TIMEOUT_SECS, fix, policy) {
            Ok(report) => match &report.status {
                ClaudeHookStatus::Current => {
                    println!("ok     {}", report.settings.display());
                }
                ClaudeHookStatus::Drift(changes) if fix => {
                    println!(
                        "fixed  {}{}",
                        report.settings.display(),
                        if report.created { " (created)" } else { "" }
                    );
                    for change in changes {
                        println!("         {change}");
                    }
                }
                ClaudeHookStatus::Drift(changes) => {
                    drifted += 1;
                    println!(
                        "drift  {}{}",
                        report.settings.display(),
                        if report.created {
                            " (missing file)"
                        } else {
                            ""
                        }
                    );
                    for change in changes {
                        let pending = change.to_string();
                        let pending = pending
                            .strip_prefix("added ")
                            .map(|rest| format!("missing {rest}"))
                            .or_else(|| {
                                pending
                                    .strip_prefix("updated ")
                                    .map(|rest| format!("stale {rest}"))
                            })
                            .unwrap_or(pending);
                        println!("         {pending}");
                    }
                    println!("         fix: {}", report.fix_command());
                }
                ClaudeHookStatus::NotAgentDocProject => println!(
                    "skip   {}: not an agent-doc project (no .agent-doc/, no agent-doc hooks); \
                     install with `agent-doc skill install --root {}`",
                    dir.display(),
                    dir.display()
                ),
                ClaudeHookStatus::NoSessionDocument => println!(
                    "skip   {}: agent-doc state but no session document; not installed \
                     (install anyway with `agent-doc skill hooks --fix --root {}`)",
                    dir.display(),
                    dir.display()
                ),
                ClaudeHookStatus::UserLayer => println!(
                    "skip   {}: the Claude user layer carries only the PreToolUse guard",
                    report.settings.display()
                ),
                ClaudeHookStatus::OutOfTestScope => println!(
                    "skip   {}: outside this test process's runtime scope",
                    report.settings.display()
                ),
            },
            Err(err) => {
                errors += 1;
                eprintln!("error  {}: {err:#}", dir.display());
            }
        }
    }
    if errors > 0 {
        anyhow::bail!("{errors} project hook settings file(s) could not be reconciled");
    }
    if drifted > 0 {
        eprintln!(
            "[agent-doc] {drifted} project(s) are missing agent-doc hooks; run the fix command above, \
             or `agent-doc skill hooks --fix --known-projects` for every known project"
        );
        std::process::exit(1);
    }
    Ok(())
}

const TURN_STATUS_ACTIVE_COMMAND: &str = "agent-doc turn-status active";
const TURN_STATUS_IDLE_COMMAND: &str = "agent-doc turn-status idle";

/// Install the Claude Code hooks that drive the turn-in-progress pane monitor
/// (`#claude-busy-status-during-active-turn`) into a `settings.json`. Idempotent
/// and additive (existing hooks, including the SessionStart autoclaim hook, are
/// preserved).
///
/// `UserPromptSubmit` → `turn-status active` (turn start); `Stop` runs both the
/// consequential queue-continuation guard and `turn-status idle`; `SessionStart`
/// → `turn-status idle`. The status clear keeps the registered document name,
/// while the queue guard is exact-session scoped and consults durable closeout
/// state.
/// OpenCode plugin that drives the monitor: `chat.message` (a new user message =
/// turn start) → `turn-status active`; the `session.idle` bus event (turn end) →
/// `turn-status idle`. Best-effort — `agent-doc turn-status` no-ops outside tmux.
const OPENCODE_TURN_STATUS_PLUGIN: &str = r#"// agent-doc turn-in-progress pane monitor (#claude-busy-status-during-active-turn).
// Auto-installed by `agent-doc turn-status install`. Sets the agent's own tmux
// pane border title on turn start (chat.message) and keeps the document name on
// turn end (session.idle). Best-effort: agent-doc turn-status no-ops outside tmux.
export const AgentDocTurnStatus = async ({ $ }) => ({
  "chat.message": async () => {
    try { await $`agent-doc turn-status active` } catch {}
  },
  event: async ({ event }) => {
    if (event.type === "session.idle") {
      try { await $`agent-doc turn-status idle` } catch {}
    }
  },
})
"#;

/// Install the turn-in-progress pane monitor for all three harnesses
/// (#claude-busy-status-during-active-turn). Idempotent + additive per harness.
/// `base`, when set, roots every harness path under it (project-relative; used by
/// tests and `--dir`). Otherwise `user` selects each harness's user config dir,
/// else the project-local (cwd) paths.
pub fn install_turn_status_hooks(base: Option<&Path>, user: bool, tmux: bool) -> Result<()> {
    // `#tmuxguardclaudeuser`: `--user` writes the user layer, which every Claude
    // project loads, so it gets the turn-status hooks only. The consequential
    // project hooks (preflight, Stop, steering, the tool guard's project copy)
    // are `skill install`'s, and the user-layer guard is too.
    let user_layer = base.is_none() && user && home_dir().is_some();
    // Claude — settings.json: UserPromptSubmit/Stop/SessionStart.
    let claude = turn_status_path(base, user, ".claude/settings.json", ".claude/settings.json");
    ensure_parent_dir(&claude)?;
    merge_claude_turn_status_for_layer(&claude, user_layer)?;
    println!("[turn-status] claude   -> {}", claude.display());

    // Codex — hooks.json: UserPromptSubmit/Stop (Codex has no SessionStart event).
    let codex = turn_status_path(base, user, ".codex/hooks.json", ".codex/hooks.json");
    ensure_parent_dir(&codex)?;
    merge_codex_turn_status_hooks(&codex)?;
    println!("[turn-status] codex    -> {}", codex.display());

    // OpenCode — plugin file: chat.message + session.idle (no JSON hook events).
    let opencode = turn_status_path(
        base,
        user,
        ".opencode/plugins/agent-doc-turn-status.js",
        ".config/opencode/plugins/agent-doc-turn-status.js",
    );
    ensure_parent_dir(&opencode)?;
    write_if_changed(&opencode, OPENCODE_TURN_STATUS_PLUGIN)?;
    retire_legacy_opencode_plugin(&opencode)?;
    println!("[turn-status] opencode -> {}", opencode.display());

    println!("  start (UserPromptSubmit / chat.message)   -> {TURN_STATUS_ACTIVE_COMMAND}");
    println!("  end   (Stop / SessionStart / session.idle) -> {TURN_STATUS_IDLE_COMMAND}");

    // Visibility: the pane-border title is only shown when tmux `pane-border-status`
    // is enabled. `--tmux` applies it to the running server immediately (safe,
    // non-destructive); persisting it stays a recommendation because tmux config
    // paths are user-specific (symlinks / dotfiles repos) and risky to auto-edit.
    if tmux {
        let applied = std::process::Command::new("tmux")
            .args(["set", "-g", "pane-border-status", "top"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if applied {
            println!("  tmux: applied `pane-border-status top` to the running server");
        } else {
            println!(
                "  tmux: could not apply `pane-border-status` (no running server / not in tmux)"
            );
        }
        println!("  tmux: to persist, add to your tmux config: set -g pane-border-status top");
    } else {
        println!(
            "  visibility: enable the pane border to see it — `agent-doc turn-status install --tmux` (applies now), or add `set -g pane-border-status top` to your tmux config"
        );
    }
    Ok(())
}

/// Claude turn-status merge for one settings layer. The user layer
/// (`turn-status install --user`) gets only the turn-status hooks; a project
/// file gets the full project set `skill install` writes.
fn merge_claude_turn_status_for_layer(path: &Path, user_layer: bool) -> Result<()> {
    if user_layer {
        merge_claude_turn_status_only_hooks(path)?;
        report_user_layer_project_hooks(path);
        Ok(())
    } else {
        merge_claude_turn_status_hooks(path)
    }
}

/// Only the turn-in-progress monitor hooks: `UserPromptSubmit` → active,
/// `Stop` and `SessionStart` → idle.
fn merge_claude_turn_status_only_hooks(path: &Path) -> Result<()> {
    merge_hook_settings(path, "settings.json", |hooks_map| {
        ensure_codex_hook_command(
            hooks_map,
            "UserPromptSubmit",
            TURN_STATUS_ACTIVE_COMMAND,
            None,
            None,
        );
        ensure_codex_hook_command(hooks_map, "Stop", TURN_STATUS_IDLE_COMMAND, None, None);
        ensure_codex_hook_command(
            hooks_map,
            "SessionStart",
            TURN_STATUS_IDLE_COMMAND,
            None,
            None,
        );
    })
}

/// Remove agent-doc's own copy of a plugin from OpenCode's legacy singular
/// `plugin/` dir once the documented `plugins/` copy is written, so OpenCode
/// (which loads both dirs) does not run it twice. A file whose content differs
/// from what agent-doc writes is the operator's and stays.
fn retire_legacy_opencode_plugin(current: &Path) -> Result<()> {
    let (Some(file_name), Some(plugins_dir)) = (current.file_name(), current.parent()) else {
        return Ok(());
    };
    if plugins_dir.file_name().and_then(|name| name.to_str()) != Some(OPENCODE_PLUGIN_DIR) {
        return Ok(());
    }
    let Some(config_dir) = plugins_dir.parent() else {
        return Ok(());
    };
    let legacy = config_dir.join(OPENCODE_LEGACY_PLUGIN_DIR).join(file_name);
    let Ok(legacy_content) = std::fs::read_to_string(&legacy) else {
        return Ok(());
    };
    let Ok(current_content) = std::fs::read_to_string(current) else {
        return Ok(());
    };
    if legacy_content == current_content {
        std::fs::remove_file(&legacy).with_context(|| format!("retire {}", legacy.display()))?;
        eprintln!(
            "[turn-status] retired {} (now {})",
            legacy.display(),
            current.display()
        );
    }
    Ok(())
}

fn turn_status_path(
    base: Option<&Path>,
    user: bool,
    project_rel: &str,
    user_rel: &str,
) -> std::path::PathBuf {
    if let Some(b) = base {
        return b.join(project_rel);
    }
    if user && let Ok(home) = std::env::var("HOME") {
        return std::path::PathBuf::from(home).join(user_rel);
    }
    std::path::PathBuf::from(project_rel)
}

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    Ok(())
}

/// Merge the turn-status hooks into a Codex `hooks.json`. Same shape as the
/// Claude settings.json; Codex has no `SessionStart` event so only the start/end
/// pair is wired (a missed Stop self-heals when the next `UserPromptSubmit`
/// re-asserts the active title).
fn merge_codex_turn_status_hooks(path: &Path) -> Result<()> {
    let mut root = if path.exists() {
        let content =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        if content.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str::<serde_json::Value>(&content)
                .with_context(|| format!("parse {}", path.display()))?
        }
    } else {
        serde_json::json!({})
    };
    let hooks = root
        .as_object_mut()
        .context("hooks.json root must be an object")?
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    let hooks_map = hooks
        .as_object_mut()
        .context("hooks.json `hooks` must be an object")?;
    ensure_codex_hook_command(
        hooks_map,
        "UserPromptSubmit",
        TURN_STATUS_ACTIVE_COMMAND,
        None,
        None,
    );
    ensure_codex_hook_command(hooks_map, "Stop", TURN_STATUS_IDLE_COMMAND, None, None);
    let rendered = ensure_trailing_newline(&serde_json::to_string_pretty(&root)?);
    write_if_changed(path, &rendered)
}

/// Merge the full agent-doc project hook set into a Claude `settings.json`
/// (explicit `skill install` / `turn-status install`: the file is created when
/// missing). The set itself is owned by [`required_claude_project_hooks`].
pub(crate) fn merge_claude_turn_status_hooks(path: &Path) -> Result<()> {
    let changes = ensure_claude_hooks_in_settings(path, PREFLIGHT_HOOK_TIMEOUT_SECS, true)?;
    for change in &changes {
        eprintln!("[agent-doc] hooks: {change} in {}", path.display());
    }
    Ok(())
}

fn ensure_codex_hook_command(
    hooks_map: &mut serde_json::Map<String, serde_json::Value>,
    event: &str,
    command: &str,
    status_message: Option<&str>,
    timeout_secs: Option<u64>,
) {
    let entries = hooks_map
        .entry(event.to_string())
        .or_insert_with(|| serde_json::json!([]));
    let Some(entry_array) = entries.as_array_mut() else {
        *entries = serde_json::json!([]);
        return ensure_codex_hook_command(hooks_map, event, command, status_message, timeout_secs);
    };

    let already_present = entry_array.iter_mut().any(|entry| {
        entry
            .get_mut("hooks")
            .and_then(|hooks| hooks.as_array_mut())
            .map(|hooks| {
                hooks.iter_mut().any(|hook| {
                    let matches = hook.get("type").and_then(|v| v.as_str()) == Some("command")
                        && hook.get("command").and_then(|v| v.as_str()) == Some(command);
                    if matches && let Some(hook) = hook.as_object_mut() {
                        if let Some(status) = status_message {
                            hook.insert("statusMessage".to_string(), serde_json::json!(status));
                        }
                        // Repair an already-installed entry too, not just a fresh
                        // write: the checkouts that need the timeout most are the
                        // ones whose hook is already wired without it.
                        // Raise-only (GH #127): an installed timeout already
                        // above ours was chosen to fit a larger admission
                        // budget, and lowering it would silently re-cap that
                        // budget at the next session.
                        if let Some(timeout) = timeout_secs {
                            let installed = hook.get("timeout").and_then(|v| v.as_u64());
                            if installed.is_none_or(|installed| installed < timeout) {
                                hook.insert("timeout".to_string(), serde_json::json!(timeout));
                            }
                        }
                    }
                    matches
                })
            })
            .unwrap_or(false)
    });
    if already_present {
        return;
    }

    let mut hook = serde_json::Map::new();
    hook.insert("type".to_string(), serde_json::json!("command"));
    hook.insert("command".to_string(), serde_json::json!(command));
    if let Some(status) = status_message {
        hook.insert("statusMessage".to_string(), serde_json::json!(status));
    }
    if let Some(timeout) = timeout_secs {
        hook.insert("timeout".to_string(), serde_json::json!(timeout));
    }
    entry_array.push(serde_json::json!({ "hooks": [hook] }));
}

fn merge_codex_config(path: &Path) -> Result<()> {
    let mut root = if path.exists() {
        let content =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        toml::from_str::<toml::Value>(&content)
            .with_context(|| format!("parse {}", path.display()))?
    } else {
        toml::Value::Table(toml::map::Map::new())
    };

    if !root.is_table() {
        anyhow::bail!("Codex config at {} must be a TOML table", path.display());
    }

    let root_table = root.as_table_mut().expect("checked table");
    let features = root_table
        .entry("features".to_string())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    let features_table = features
        .as_table_mut()
        .context("Codex config `features` must be a table")?;
    features_table.remove("codex_hooks");
    features_table.insert("hooks".to_string(), toml::Value::Boolean(true));

    let mcp_servers = root_table
        .entry("mcp_servers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    let mcp_servers_table = mcp_servers
        .as_table_mut()
        .context("Codex config `mcp_servers` must be a table")?;
    let mut server = toml::map::Map::new();
    server.insert(
        "command".to_string(),
        toml::Value::String(CODEX_MCP_COMMAND.to_string()),
    );
    server.insert(
        "default_tools_approval_mode".to_string(),
        toml::Value::String(CODEX_MCP_APPROVAL_MODE.to_string()),
    );
    // `#skillinstallconfigpath`: no `--project-root`. This file is project-local
    // and usually tracked, so baking in the installing machine's absolute path
    // made it churn per operator — and a temp-dir test install once committed
    // `/tmp/agent-doc-v035139-final` here. `mcp serve` resolves the project root
    // from its own working directory instead. Reinstalling migrates an existing
    // entry because the whole server table is replaced.
    server.insert(
        "args".to_string(),
        toml::Value::Array(vec![
            toml::Value::String("mcp".to_string()),
            toml::Value::String("serve".to_string()),
        ]),
    );
    mcp_servers_table.insert(
        CODEX_MCP_SERVER_NAME.to_string(),
        toml::Value::Table(server),
    );

    write_if_changed(
        path,
        &ensure_trailing_newline(&toml::to_string_pretty(&root)?),
    )
}

/// Installed config artifacts are usually tracked, so a byte-identical rewrite
/// is churn in someone's `git status`. Write only on a real change, and always
/// end with a newline — a serializer that omits it leaves every install showing
/// a `\ No newline at end of file` diff (`#skillinstallconfigpath`).
fn write_if_changed(path: &Path, content: &str) -> Result<()> {
    if let Ok(existing) = std::fs::read_to_string(path)
        && existing == content
    {
        return Ok(());
    }
    std::fs::write(path, content).with_context(|| format!("write {}", path.display()))
}

fn ensure_trailing_newline(content: &str) -> String {
    if content.ends_with('\n') {
        content.to_string()
    } else {
        format!("{content}\n")
    }
}

/// Install the bundled SKILL.md to the project.
/// When `root` is None, resolves to git superproject root (or CWD fallback).
#[allow(dead_code)]
pub fn install_at(root: Option<&Path>) -> Result<bool> {
    let install_user_hooks = root.is_none();
    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    let env = detect_install_env();
    let updated = install_skill_for_env(env, resolved.as_deref())?;
    install_runbooks(resolved.as_deref())?;
    install_runbook_mirrors(resolved.as_deref())?;
    retire_managed_runbook_mirrors(resolved.as_deref())?;
    install_okf(resolved.as_deref())?;
    install_env_artifacts(env, resolved.as_deref())?;
    if install_user_hooks {
        install_user_hook_artifacts_for(env)?;
    }
    retire_managed_always_on_agents(resolved.as_deref())?;
    Ok(updated)
}

/// Public entry point (resolves to superproject root, called from main).
#[allow(dead_code)]
pub fn install() -> Result<()> {
    install_at(None).map(|_| ())
}

/// Install and return whether the file was actually updated (not just already up to date).
pub fn install_and_check_updated() -> Result<bool> {
    install_at(None)
}

/// Install the skill for a specific harness environment under an explicit root.
///
/// An explicit root is how a submodule-local install gets refreshed: bare root
/// resolution prefers the superproject, so `src/agent-doc/.claude/...` is
/// otherwise unreachable from inside the submodule (`#skillinstallstalemirror`).
pub fn install_for_at(env: agent_kit::detect::Environment, root: Option<&Path>) -> Result<bool> {
    let install_user_hooks = root.is_none();
    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    let updated = install_skill_for_env(env, resolved.as_deref())?;
    install_runbooks_for(env, resolved.as_deref())?;
    install_runbook_mirrors(resolved.as_deref())?;
    retire_managed_runbook_mirrors(resolved.as_deref())?;
    install_okf_for(env, resolved.as_deref())?;
    install_env_artifacts(env, resolved.as_deref())?;
    if install_user_hooks {
        install_user_hook_artifacts_for(env)?;
    }
    retire_managed_always_on_agents(resolved.as_deref())?;
    Ok(updated)
}

/// Install the skill for all supported harnesses under an explicit root.
/// A `None` root resolves to the superproject (or git toplevel) install root.
pub fn install_all_at(root: Option<&Path>) -> Result<bool> {
    let install_user_hooks = root.is_none();
    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    let mut updated = grok::install(resolved.as_deref())?;
    for (env, _) in agent_kit::detect::Environment::all_skill_rel_paths("agent-doc") {
        updated |= install_skill_for_env(env, resolved.as_deref())?;
    }
    install_runbooks_all(resolved.as_deref())?;
    install_runbook_mirrors(resolved.as_deref())?;
    retire_managed_runbook_mirrors(resolved.as_deref())?;
    install_okf_all(resolved.as_deref())?;
    install_env_artifacts_all(resolved.as_deref())?;
    if install_user_hooks {
        install_user_hook_artifacts_all()?;
    }
    retire_managed_always_on_agents(resolved.as_deref())?;
    Ok(updated)
}

/// Check if the installed skill matches the bundled version.
/// When `root` is None, resolves to git superproject root (or CWD fallback).
pub fn check_at(root: Option<&Path>) -> Result<()> {
    let resolved = root.map(|p| p.to_path_buf()).or_else(resolve_root);
    if std::env::var_os("GROK_SESSION_ID").is_some() {
        return grok::check(resolved.as_deref());
    }
    let up_to_date = check_skill_for_env(detect_install_env(), resolved.as_deref())?;
    if !up_to_date {
        std::process::exit(1);
    }
    Ok(())
}

/// Public entry point (resolves to superproject root, called from main).
pub fn check() -> Result<()> {
    check_at(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_kit::detect::Environment;

    /// `#mergereport`: a nested agent-doc project (a submodule with its own
    /// `.agent-doc/`) is its own project, so the plain scan skips it, but the
    /// nested-project scan reads its session documents too. A nested git repo
    /// with no `.agent-doc/` stays skipped.
    #[test]
    fn nested_project_scan_reads_submodule_session_documents() {
        let root = tempfile::tempdir().unwrap();
        let session = "---\nagent_doc_session: s\n---\nbody\n";
        let write = |rel: &str, text: &str| {
            let path = root.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("tasks/top.md", session);
        write("src/sub/.git", "gitdir: ../../.git/modules/sub\n");
        std::fs::create_dir_all(root.path().join("src/sub/.agent-doc")).unwrap();
        write("src/sub/tasks/sub.md", session);
        write("src/plain/.git", "gitdir: ../../.git/modules/plain\n");
        write("src/plain/tasks/plain.md", session);
        let names = |scan: SessionDocumentScan| -> Vec<String> {
            scan.documents
                .iter()
                .map(|path| {
                    path.strip_prefix(root.path())
                        .unwrap()
                        .display()
                        .to_string()
                })
                .collect()
        };
        assert_eq!(
            names(session_documents_under(root.path())),
            vec!["tasks/top.md"]
        );
        assert_eq!(
            names(session_documents_with_nested_projects(root.path())),
            vec!["src/sub/tasks/sub.md", "tasks/top.md"]
        );
    }

    fn preflight_hook_entry(settings: &serde_json::Value) -> &serde_json::Value {
        settings["hooks"]["UserPromptSubmit"]
            .as_array()
            .expect("UserPromptSubmit entries")
            .iter()
            .flat_map(|entry| entry["hooks"].as_array().expect("hooks array"))
            .find(|hook| hook["command"] == serde_json::json!(PREFLIGHT_USER_PROMPT_COMMAND))
            .expect("preflight hook entry")
    }

    fn claude_stop_hook_entry(settings: &serde_json::Value) -> &serde_json::Value {
        settings["hooks"]["Stop"]
            .as_array()
            .expect("Stop entries")
            .iter()
            .flat_map(|entry| entry["hooks"].as_array().expect("hooks array"))
            .find(|hook| hook["command"] == serde_json::json!(CLAUDE_STOP_COMMAND))
            .expect("Claude Stop hook entry")
    }

    /// `#hookcontractlost`: an untimed Claude hook defaults to 30s and discards
    /// its output on expiry, which is exactly the silent no-contract state the
    /// admission-failure marker exists to remove. Preflight measured 23-34s on a
    /// large document, so the entry must carry its own timeout.
    /// `#nestedhookdrift`: the reconcile keeps every operator key where the
    /// operator put it (the runtime `serde_json` sorts keys), rejects a
    /// malformed event instead of overwriting it, and is a no-write no-op once
    /// the set is complete.
    #[test]
    fn claude_hook_reconcile_preserves_operator_key_order_and_refuses_malformed_events() {
        let tmp = tempfile::TempDir::new().unwrap();
        let settings = tmp.path().join("settings.json");
        let original = "{\n  \"permissions\": {\n    \"deny\": [],\n    \"allow\": [\"Bash(ls)\"]\n  },\n  \"hooks\": {\n    \"Stop\": [\n      {\n        \"hooks\": [\n          {\n            \"type\": \"command\",\n            \"command\": \"echo bye\"\n          }\n        ]\n      }\n    ]\n  },\n  \"model\": \"opus\"\n}\n";
        std::fs::write(&settings, original).unwrap();

        let changes =
            ensure_claude_hooks_in_settings(&settings, PREFLIGHT_HOOK_TIMEOUT_SECS, true).unwrap();
        assert_eq!(changes.len(), 9, "{changes:?}");
        let after = std::fs::read_to_string(&settings).unwrap();
        let position = |needle: &str| {
            after
                .find(needle)
                .unwrap_or_else(|| panic!("{needle} in {after}"))
        };
        assert!(position("\"permissions\"") < position("\"hooks\""));
        assert!(position("\"hooks\"") < position("\"model\""));
        assert!(position("\"deny\"") < position("\"allow\""));
        assert!(
            after.contains("\"type\": \"command\",\n            \"command\": \"echo bye\""),
            "the operator hook keeps its own key order: {after}"
        );
        assert!(
            position("echo bye") < position(CLAUDE_STOP_COMMAND),
            "a new Stop hook is appended after the operator's"
        );
        assert!(
            after.contains(SUBAGENT_STOP_COMMAND),
            "the SubagentStop hook is part of the Claude project set: {after}"
        );

        let rendered = after.clone();
        assert!(
            ensure_claude_hooks_in_settings(&settings, PREFLIGHT_HOOK_TIMEOUT_SECS, true)
                .unwrap()
                .is_empty()
        );
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), rendered);

        let malformed = "{\"hooks\":{\"PostToolUse\":{\"oops\":true}}}";
        std::fs::write(&settings, malformed).unwrap();
        let err = ensure_claude_hooks_in_settings(&settings, PREFLIGHT_HOOK_TIMEOUT_SECS, true)
            .unwrap_err();
        assert!(format!("{err:#}").contains("hooks.PostToolUse"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), malformed);
    }

    /// The user layer never receives the project set, whatever path reaches it.
    #[test]
    fn claude_project_hook_reconcile_recognizes_the_user_layer() {
        let home = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        assert!(is_claude_user_layer_dir(
            home.path(),
            Some(home.path()),
            None
        ));
        // `$CLAUDE_CONFIG_DIR` spelled through a `..` still resolves to it.
        let spelled = home.path().join("work/../.claude");
        std::fs::create_dir_all(home.path().join("work")).unwrap();
        assert!(is_claude_user_layer_dir(home.path(), None, Some(&spelled)));
        let project = home.path().join("work/project");
        std::fs::create_dir_all(&project).unwrap();
        assert!(!is_claude_user_layer_dir(
            &project,
            Some(home.path()),
            Some(&home.path().join(".claude"))
        ));
    }

    #[test]
    fn installed_preflight_hook_carries_an_explicit_timeout() {
        let tmp = tempfile::TempDir::new().unwrap();
        let settings = tmp.path().join("settings.json");

        merge_claude_turn_status_hooks(&settings).unwrap();

        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(
            preflight_hook_entry(&parsed)["timeout"],
            serde_json::json!(PREFLIGHT_HOOK_TIMEOUT_SECS)
        );
        assert_eq!(
            claude_stop_hook_entry(&parsed)["timeout"],
            serde_json::json!(CLAUDE_STOP_HOOK_TIMEOUT_SECS)
        );
    }

    /// The checkouts that need the timeout most are the ones already wired
    /// without it, so the merge must repair an existing entry rather than only
    /// writing a fresh one.
    #[test]
    fn preflight_hook_timeout_is_repaired_on_an_already_installed_entry() {
        let tmp = tempfile::TempDir::new().unwrap();
        let settings = tmp.path().join("settings.json");
        std::fs::write(
            &settings,
            serde_json::to_string_pretty(&serde_json::json!({
                "hooks": {
                    "UserPromptSubmit": [
                        { "hooks": [ { "type": "command", "command": PREFLIGHT_USER_PROMPT_COMMAND } ] }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        merge_claude_turn_status_hooks(&settings).unwrap();

        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(
            preflight_hook_entry(&parsed)["timeout"],
            serde_json::json!(PREFLIGHT_HOOK_TIMEOUT_SECS)
        );
        assert_eq!(
            parsed["hooks"]["UserPromptSubmit"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|entry| entry["hooks"].as_array().unwrap())
                .filter(|hook| hook["command"] == serde_json::json!(PREFLIGHT_USER_PROMPT_COMMAND))
                .count(),
            1,
            "repairing the timeout must not duplicate the entry"
        );
    }

    struct EnvVarGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: test-only process-local env mutation, restored in Drop.
            unsafe { std::env::set_var(key, value) };
            Self { key, previous }
        }

        fn unset(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: test-only process-local env mutation, restored in Drop.
            unsafe { std::env::remove_var(key) };
            Self { key, previous }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => {
                    // SAFETY: test-only process-local env mutation, restored to prior value.
                    unsafe { std::env::set_var(self.key, value) };
                }
                None => {
                    // SAFETY: test-only process-local env mutation, restored to prior absence.
                    unsafe { std::env::remove_var(self.key) };
                }
            }
        }
    }

    #[test]
    fn bundled_skill_is_not_empty() {
        assert!(!SKILL_TEMPLATE.is_empty());
    }

    #[test]
    fn bundled_skill_contains_agent_doc() {
        assert!(SKILL_TEMPLATE.contains("agent-doc"));
    }

    #[test]
    fn bundled_skill_hot_path_stays_compact() {
        assert!(
            line_count(SKILL_TEMPLATE) <= 50,
            "SKILL.md routing table grew to {} lines",
            line_count(SKILL_TEMPLATE)
        );
        assert!(
            SKILL_TEMPLATE.len() <= 4_000,
            "SKILL.md routing table grew to {} bytes",
            SKILL_TEMPLATE.len()
        );
        assert!(SKILL_TEMPLATE.contains("This file is a routing table"));
        assert!(SKILL_TEMPLATE.contains("runbooks/session-cycle.md"));
    }

    #[test]
    fn rendered_claude_skill_includes_queue_auto_loop_section() {
        let rendered = super::content_for_env(Environment::ClaudeCode);
        assert!(
            rendered.contains("## Claude queue continuation")
                && rendered.contains("runbooks/queue-auto-loop.md"),
            "Claude-rendered SKILL.md must route queue continuation to the bundled runbook"
        );
        let auto_loop = bundled_runbook("queue-auto-loop.md");
        assert!(
            auto_loop.contains("SUBMIT")
                && auto_loop.contains("`/loop agent-doc <FILE>`")
                && auto_loop.contains("`ScheduleWakeup`"),
            "auto-loop section must re-enter through a submitted `/loop agent-doc <FILE>` prompt"
        );
        assert!(
            auto_loop.contains("Do not invoke\n  the `loop` Skill directly"),
            "`#loopskillnoadmit`: a loop Skill call admits no cycle, so it must not be the re-entry"
        );
        assert!(
            auto_loop.contains("AGENT_DOC_QUEUE_MAX_ITERATIONS_HARD_CAP"),
            "auto-loop section must name the env hard-cap"
        );
        assert!(
            auto_loop.contains("queue_active") && auto_loop.contains("queue_prompts"),
            "auto-loop section must reference preflight queue fields"
        );
        assert!(
            auto_loop.contains("`persisted`"),
            "auto-loop section must make persisted-active queues continuation-eligible (#active-queue-persisted-no-continue)"
        );
        // #degraded-ipc-no-stall: a proven committed transition continues the
        // queue, while a missing Lazily visibility proof leaves the captured
        // intent retained in the sole state ledger.
        assert!(
            auto_loop.contains("#degraded-ipc-no-stall"),
            "auto-loop section must carry the degraded-IPC no-stall rule"
        );
        assert!(
            auto_loop.contains("missing Lazily visibility proof")
                && auto_loop.contains("state.db")
                && auto_loop.contains("registered endpoint recovers"),
            "auto-loop section must distinguish a proven ledger closeout from retained Lazily delivery"
        );
        assert!(
            auto_loop.contains("queue_continuation_guidance"),
            "auto-loop section must point at the binary-authoritative queue_continuation_guidance field"
        );
        // #bgclearpolicy: the drain contract names the shipped reset owner and
        // its opt-out, and never implies a clear fixes exchange-size accretion.
        assert!(
            auto_loop.contains("queue_auto_clear_yield")
                && auto_loop.contains("only compaction reduces"),
            "auto-loop section must describe queue auto-clear as shipped"
        );
    }

    #[test]
    fn rendered_codex_skill_omits_queue_auto_loop_section() {
        let rendered = super::content_for_env(Environment::Codex);
        assert!(
            !rendered.contains("## Claude queue continuation"),
            "Codex-rendered SKILL.md must NOT include the Claude-only auto-loop section (Codex uses its own Stop hook)"
        );
    }

    #[test]
    fn rendered_opencode_skill_omits_queue_auto_loop_section() {
        let rendered = super::content_for_env(Environment::OpenCode);
        assert!(
            !rendered.contains("## Claude queue continuation"),
            "OpenCode-rendered SKILL.md must NOT include the Claude-only auto-loop section"
        );
    }

    #[test]
    fn rendered_generic_skill_omits_queue_auto_loop_section() {
        let rendered = super::content_for_env(Environment::Generic);
        assert!(
            !rendered.contains("## Claude queue continuation"),
            "Generic-rendered SKILL.md must NOT include the Claude-only auto-loop section"
        );
    }

    #[test]
    fn rendered_harness_content_stays_compact() {
        for env in [
            Environment::ClaudeCode,
            Environment::OpenCode,
            Environment::Codex,
            Environment::Generic,
        ] {
            let content = super::content_for_env(env);
            assert!(
                line_count(&content) <= 60,
                "{env:?} rendered instruction surface grew to {} lines",
                line_count(&content)
            );
            assert!(
                content.len() <= 5_500,
                "{env:?} rendered instruction surface grew to {} bytes",
                content.len()
            );
        }
    }

    #[test]
    fn bundled_skill_template_contains_auto_update_line() {
        assert!(SKILL_TEMPLATE.contains(AUTO_UPDATE_LINE));
    }

    #[test]
    fn detect_install_env_treats_codex_thread_id_as_codex() {
        let _env_lock = crate::test_support::env_lock();
        let _claude = EnvVarGuard::unset("CLAUDE_CODE");
        let _claude_ep = EnvVarGuard::unset("CLAUDE_CODE_ENTRYPOINT");
        let _opencode = EnvVarGuard::unset("OPENCODE");
        let _cursor = EnvVarGuard::unset("CURSOR_SESSION_ID");
        let _cursor2 = EnvVarGuard::unset("CURSOR");
        let _code = EnvVarGuard::unset("CODEX");
        let _code_cli = EnvVarGuard::unset("CODEX_CLI");
        let _thread = EnvVarGuard::set("CODEX_THREAD_ID", "thread-123");
        let _ci = EnvVarGuard::unset("CODEX_CI");

        assert_eq!(super::detect_install_env(), Environment::Codex);
    }

    /// Resolve expected skill path using the explicit test environment.
    fn expected_path(dir: &std::path::Path) -> std::path::PathBuf {
        super::skill_path_for_env(Environment::ClaudeCode, Some(dir))
    }

    fn install_test(root: Option<&std::path::Path>) -> anyhow::Result<()> {
        super::install_skill_for_env(Environment::ClaudeCode, root).map(|_| ())
    }

    fn line_count(content: &str) -> usize {
        content.lines().count()
    }

    fn bundled_runbook(name: &str) -> &'static str {
        BUNDLED_RUNBOOKS
            .iter()
            .find(|(candidate, _)| *candidate == name)
            .map(|(_, body)| *body)
            .unwrap_or_else(|| panic!("{name} missing from BUNDLED_RUNBOOKS"))
    }

    fn bundled_instruction_text() -> String {
        let mut text = SKILL_TEMPLATE.to_string();
        for (_, body) in BUNDLED_RUNBOOKS {
            text.push('\n');
            text.push_str(body);
        }
        text
    }

    fn assert_codex_mcp_config(config: &toml::Value, _root: &std::path::Path) {
        let server = &config["mcp_servers"][CODEX_MCP_SERVER_NAME];
        assert_eq!(server["command"].as_str(), Some(CODEX_MCP_COMMAND));
        assert_eq!(
            server["default_tools_approval_mode"].as_str(),
            Some(CODEX_MCP_APPROVAL_MODE)
        );
        let args: Vec<&str> = server["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        // `#skillinstallconfigpath`: no machine-local absolute path in a
        // project-local, usually-tracked config file.
        assert_eq!(args, vec!["mcp", "serve",]);
    }

    #[test]
    fn install_creates_file() {
        let dir = tempfile::tempdir().unwrap();

        install_test(Some(dir.path())).unwrap();

        let path = expected_path(dir.path());
        assert!(path.exists(), "skill not found at {}", path.display());
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, content_for_env(Environment::ClaudeCode));
        assert!(content.contains(&format!("agent-doc-version: \"{VERSION}\"")));
    }

    #[test]
    fn install_idempotent() {
        let dir = tempfile::tempdir().unwrap();

        install_test(Some(dir.path())).unwrap();
        install_test(Some(dir.path())).unwrap();

        let path = expected_path(dir.path());
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, content_for_env(Environment::ClaudeCode));
    }

    #[test]
    fn check_not_installed() {
        let dir = tempfile::tempdir().unwrap();

        let path = expected_path(dir.path());
        assert!(!path.exists());
    }

    #[test]
    fn install_creates_runbooks_claude() {
        let dir = tempfile::tempdir().unwrap();

        install_test(Some(dir.path())).unwrap();
        super::install_runbooks_for(Environment::ClaudeCode, Some(dir.path())).unwrap();

        let runbook_path = dir
            .path()
            .join(".claude/skills/agent-doc/runbooks/compact-exchange.md");
        assert!(
            runbook_path.exists(),
            "runbook not found at {}",
            runbook_path.display()
        );
        let content = std::fs::read_to_string(&runbook_path).unwrap();
        assert!(content.contains("Compact Exchange"));
        assert!(content.contains("agent-doc compact <FILE> --component exchange --commit"));
        assert!(content.contains("VCS refresh signal"));
    }

    #[test]
    fn install_creates_runbooks_codex() {
        let dir = tempfile::tempdir().unwrap();

        super::install_runbooks_for(Environment::Codex, Some(dir.path())).unwrap();

        let runbook_path = dir
            .path()
            .join(".codex/skills/agent-doc/runbooks/compact-exchange.md");
        assert!(
            runbook_path.exists(),
            "codex runbook not found at {}",
            runbook_path.display()
        );
        let content = std::fs::read_to_string(&runbook_path).unwrap();
        assert!(content.contains("agent-doc compact <FILE> --component exchange --commit"));
        assert!(content.contains("VCS refresh signal"));
    }

    #[test]
    fn install_runbooks_reaps_stale_files() {
        let dir = tempfile::tempdir().unwrap();
        let runbooks_dir = dir.path().join(".claude/skills/agent-doc/runbooks");
        std::fs::create_dir_all(&runbooks_dir).unwrap();

        let sentinel = runbooks_dir.join("sentinel-stale.md");
        std::fs::write(&sentinel, "# stale runbook removed in a later release\n").unwrap();
        let plugin_install = runbooks_dir.join("plugin-install.md");
        std::fs::write(&plugin_install, "# stale runbook\n").unwrap();
        let kept_non_md = runbooks_dir.join("README.txt");
        std::fs::write(&kept_non_md, "non-md file should survive\n").unwrap();

        super::install_runbooks_for(Environment::ClaudeCode, Some(dir.path())).unwrap();

        assert!(
            !sentinel.exists(),
            "sentinel stale runbook should be reaped: {}",
            sentinel.display()
        );
        assert!(
            !plugin_install.exists(),
            "stale plugin-install.md should be reaped"
        );
        assert!(
            kept_non_md.exists(),
            "non-md files in runbooks dir must not be reaped"
        );

        let installed: std::collections::HashSet<String> = std::fs::read_dir(&runbooks_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().extension().and_then(|s| s.to_str()) == Some("md"))
            .filter_map(|entry| entry.file_name().to_str().map(|s| s.to_string()))
            .collect();
        let canonical: std::collections::HashSet<String> = super::BUNDLED_RUNBOOKS
            .iter()
            .map(|(name, _)| name.to_string())
            .collect();
        assert_eq!(
            installed, canonical,
            "post-install runbook set must match canonical embedded set"
        );
    }

    #[test]
    fn install_runbooks_is_no_op_on_clean_tree() {
        let dir = tempfile::tempdir().unwrap();
        super::install_runbooks_for(Environment::ClaudeCode, Some(dir.path())).unwrap();

        let runbooks_dir = dir.path().join(".claude/skills/agent-doc/runbooks");
        let first: Vec<(String, std::time::SystemTime)> = std::fs::read_dir(&runbooks_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let mtime = entry.metadata().ok()?.modified().ok()?;
                let name = entry.file_name().to_str()?.to_string();
                Some((name, mtime))
            })
            .collect();

        std::thread::sleep(std::time::Duration::from_millis(20));
        super::install_runbooks_for(Environment::ClaudeCode, Some(dir.path())).unwrap();

        for (name, mtime_before) in &first {
            let path = runbooks_dir.join(name);
            let mtime_after = std::fs::metadata(&path).unwrap().modified().unwrap();
            assert_eq!(
                *mtime_before, mtime_after,
                "second install must not rewrite unchanged runbook {}",
                name
            );
        }
    }

    #[test]
    fn install_runbooks_reaps_for_codex_and_opencode() {
        let dir = tempfile::tempdir().unwrap();
        for (env, rel) in [
            (Environment::Codex, ".codex/skills/agent-doc/runbooks"),
            (Environment::OpenCode, ".opencode/skills/agent-doc/runbooks"),
        ] {
            let runbooks_dir = dir.path().join(rel);
            std::fs::create_dir_all(&runbooks_dir).unwrap();
            let sentinel = runbooks_dir.join("legacy-runbook.md");
            std::fs::write(&sentinel, "# legacy\n").unwrap();

            super::install_runbooks_for(env, Some(dir.path())).unwrap();

            assert!(
                !sentinel.exists(),
                "stale runbook under {} should be reaped",
                rel
            );
            assert!(runbooks_dir.join("commit.md").exists());
        }
    }

    #[test]
    fn install_okf_creates_concepts_for_each_harness() {
        let dir = tempfile::tempdir().unwrap();
        for (env, rel) in [
            (Environment::ClaudeCode, ".claude/skills/agent-doc/okf"),
            (Environment::Codex, ".codex/skills/agent-doc/okf"),
            (Environment::OpenCode, ".opencode/skills/agent-doc/okf"),
            (Environment::Cursor, ".cursor/rules/okf"),
            (Environment::Generic, "okf"),
        ] {
            super::install_okf_for(env, Some(dir.path())).unwrap();

            let index = dir.path().join(rel).join("index.md");
            assert!(index.exists(), "missing OKF index at {}", index.display());
            let content = std::fs::read_to_string(&index).unwrap();
            assert!(content.contains("Agent Doc OKF Index"));
            assert!(content.contains("session-cycle.md"));
        }
    }

    #[test]
    fn install_okf_reaps_stale_markdown_but_keeps_local_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let okf_dir = dir.path().join(".claude/skills/agent-doc/okf");
        std::fs::create_dir_all(&okf_dir).unwrap();
        let stale = okf_dir.join("legacy-concept.md");
        std::fs::write(&stale, "---\ntype: concept\n---\n# Legacy\n").unwrap();
        let kept = okf_dir.join("notes.txt");
        std::fs::write(&kept, "local note\n").unwrap();

        super::install_okf_for(Environment::ClaudeCode, Some(dir.path())).unwrap();

        assert!(!stale.exists(), "stale OKF markdown should be reaped");
        assert!(kept.exists(), "non-md OKF artifacts should be preserved");
        assert!(okf_dir.join("instruction-surface.md").exists());
    }

    #[test]
    fn audit_managed_okf_bundles_accepts_current_install() {
        let dir = tempfile::tempdir().unwrap();
        super::install_skill_for_env(Environment::Codex, Some(dir.path())).unwrap();
        super::install_okf_for(Environment::Codex, Some(dir.path())).unwrap();

        super::audit_managed_okf_bundles(Some(dir.path())).unwrap();
    }

    #[test]
    fn audit_managed_okf_bundles_rejects_missing_concept() {
        let dir = tempfile::tempdir().unwrap();
        super::install_okf_for(Environment::Codex, Some(dir.path())).unwrap();
        std::fs::remove_file(
            dir.path()
                .join(".codex/skills/agent-doc/okf/session-cycle.md"),
        )
        .unwrap();

        let err = super::audit_managed_okf_bundles(Some(dir.path())).unwrap_err();
        assert!(err.to_string().contains("missing"));
        assert!(err.to_string().contains("session-cycle.md"));
    }

    #[test]
    fn audit_managed_okf_bundles_rejects_stale_concept() {
        let dir = tempfile::tempdir().unwrap();
        super::install_okf_for(Environment::Codex, Some(dir.path())).unwrap();
        std::fs::write(
            dir.path()
                .join(".codex/skills/agent-doc/okf/dynamic-context.md"),
            "# stale\n",
        )
        .unwrap();

        let err = super::audit_managed_okf_bundles(Some(dir.path())).unwrap_err();
        assert!(err.to_string().contains("stale"));
        assert!(err.to_string().contains("dynamic-context.md"));
    }

    #[test]
    fn audit_managed_okf_bundles_rejects_extra_managed_markdown() {
        let dir = tempfile::tempdir().unwrap();
        super::install_okf_for(Environment::Codex, Some(dir.path())).unwrap();
        std::fs::write(
            dir.path().join(".codex/skills/agent-doc/okf/legacy.md"),
            "# stale\n",
        )
        .unwrap();

        let err = super::audit_managed_okf_bundles(Some(dir.path())).unwrap_err();
        assert!(err.to_string().contains("stale concept markdown"));
        assert!(err.to_string().contains("legacy.md"));
    }

    #[test]
    fn audit_managed_okf_bundles_rejects_unbundled_surface_link() {
        let dir = tempfile::tempdir().unwrap();
        super::install_okf_for(Environment::Codex, Some(dir.path())).unwrap();
        std::fs::create_dir_all(dir.path().join(".codex/skills/agent-doc")).unwrap();
        std::fs::write(
            dir.path().join(".codex/skills/agent-doc/SKILL.md"),
            "# agent-doc\n\nSee [missing](okf/missing.md).\n",
        )
        .unwrap();

        let err = super::audit_managed_okf_bundles(Some(dir.path())).unwrap_err();
        assert!(err.to_string().contains("unbundled OKF file"));
        assert!(err.to_string().contains("missing.md"));
    }

    fn write_runbook_mirror_config(root: &std::path::Path, mirrors: &str) {
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        std::fs::write(
            root.join(".agent-doc/config.toml"),
            format!("skill_runbook_mirrors = [{mirrors}]\n"),
        )
        .unwrap();
    }

    #[test]
    fn audit_managed_runbook_bundles_accepts_current_install() {
        let dir = tempfile::tempdir().unwrap();
        super::install_runbooks_for(Environment::Codex, Some(dir.path())).unwrap();

        super::audit_managed_runbook_bundles(Some(dir.path())).unwrap();
    }

    #[test]
    fn audit_managed_runbook_bundles_rejects_stale_runbook() {
        let dir = tempfile::tempdir().unwrap();
        super::install_runbooks_for(Environment::Codex, Some(dir.path())).unwrap();
        std::fs::write(
            dir.path()
                .join(".codex/skills/agent-doc/runbooks/commit.md"),
            "# stale\n",
        )
        .unwrap();

        let err = super::audit_managed_runbook_bundles(Some(dir.path())).unwrap_err();
        assert!(err.to_string().contains("stale"));
        assert!(err.to_string().contains("commit.md"));
    }

    #[test]
    fn audit_managed_runbook_bundles_rejects_missing_runbook() {
        let dir = tempfile::tempdir().unwrap();
        super::install_runbooks_for(Environment::Codex, Some(dir.path())).unwrap();
        std::fs::remove_file(
            dir.path()
                .join(".codex/skills/agent-doc/runbooks/respond.md"),
        )
        .unwrap();

        let err = super::audit_managed_runbook_bundles(Some(dir.path())).unwrap_err();
        assert!(err.to_string().contains("missing"));
        assert!(err.to_string().contains("respond.md"));
    }

    #[test]
    fn audit_managed_runbook_bundles_rejects_unbundled_markdown() {
        let dir = tempfile::tempdir().unwrap();
        super::install_runbooks_for(Environment::Codex, Some(dir.path())).unwrap();
        std::fs::write(
            dir.path()
                .join(".codex/skills/agent-doc/runbooks/legacy.md"),
            "# stale\n",
        )
        .unwrap();

        let err = super::audit_managed_runbook_bundles(Some(dir.path())).unwrap_err();
        assert!(err.to_string().contains("stale runbook markdown"));
        assert!(err.to_string().contains("legacy.md"));
    }

    #[test]
    fn audit_managed_runbook_bundles_rejects_surviving_retired_mirror() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".codex/runbooks")).unwrap();
        std::fs::write(dir.path().join(".codex/runbooks/commit.md"), "# stale\n").unwrap();

        let err = super::audit_managed_runbook_bundles(Some(dir.path())).unwrap_err();
        assert!(err.to_string().contains("retired"));
        assert!(err.to_string().contains(".codex/runbooks"));
    }

    #[test]
    fn install_retires_the_legacy_codex_runbook_mirror() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".codex/runbooks")).unwrap();
        std::fs::write(dir.path().join(".codex/runbooks/commit.md"), "# stale\n").unwrap();

        super::retire_managed_runbook_mirrors(Some(dir.path())).unwrap();

        assert!(!dir.path().join(".codex/runbooks").exists());
    }

    #[test]
    fn retiring_the_legacy_mirror_keeps_files_agent_doc_never_bundled() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".codex/runbooks")).unwrap();
        std::fs::write(dir.path().join(".codex/runbooks/commit.md"), "# stale\n").unwrap();
        std::fs::write(
            dir.path().join(".codex/runbooks/local-notes.md"),
            "# mine\n",
        )
        .unwrap();

        super::retire_managed_runbook_mirrors(Some(dir.path())).unwrap();

        assert!(!dir.path().join(".codex/runbooks/commit.md").exists());
        assert!(dir.path().join(".codex/runbooks/local-notes.md").exists());
    }

    #[test]
    fn project_runbook_mirrors_refresh_only_when_configured() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("runbooks")).unwrap();
        std::fs::write(dir.path().join("runbooks/commit.md"), "# stale\n").unwrap();

        super::install_runbook_mirrors(Some(dir.path())).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("runbooks/commit.md")).unwrap(),
            "# stale\n",
            "an unconfigured directory must never be written"
        );

        write_runbook_mirror_config(dir.path(), "\"runbooks\"");
        super::install_runbook_mirrors(Some(dir.path())).unwrap();

        let expected = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "commit.md")
            .map(|(_, content)| *content)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("runbooks/commit.md")).unwrap(),
            expected
        );
    }

    #[test]
    fn project_runbook_mirrors_never_reap_project_owned_runbooks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("runbooks")).unwrap();
        std::fs::write(
            dir.path().join("runbooks/browser-automation.md"),
            "# mine\n",
        )
        .unwrap();
        write_runbook_mirror_config(dir.path(), "\"runbooks\"");

        super::install_runbook_mirrors(Some(dir.path())).unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.path().join("runbooks/browser-automation.md")).unwrap(),
            "# mine\n"
        );
        super::audit_managed_runbook_bundles(Some(dir.path())).unwrap();
    }

    #[test]
    fn audit_blocks_a_stale_configured_project_runbook_mirror() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("runbooks")).unwrap();
        write_runbook_mirror_config(dir.path(), "\"runbooks\"");
        super::install_runbook_mirrors(Some(dir.path())).unwrap();
        std::fs::write(dir.path().join("runbooks/commit.md"), "# stale\n").unwrap();

        let err = super::audit_managed_runbook_bundles(Some(dir.path())).unwrap_err();
        assert!(err.to_string().contains("project mirror"));
        assert!(err.to_string().contains("commit.md"));
    }

    #[test]
    fn install_runbook_mirrors_does_not_create_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        write_runbook_mirror_config(dir.path(), "\"runbooks\"");

        super::install_runbook_mirrors(Some(dir.path())).unwrap();

        assert!(!dir.path().join("runbooks").exists());
    }

    #[test]
    fn installed_harness_runbooks_include_commit_invariant() {
        let dir = tempfile::tempdir().unwrap();

        super::install_runbooks_for(Environment::ClaudeCode, Some(dir.path())).unwrap();
        super::install_runbooks_for(Environment::OpenCode, Some(dir.path())).unwrap();
        super::install_runbooks_for(Environment::Codex, Some(dir.path())).unwrap();

        let claude = std::fs::read_to_string(
            dir.path()
                .join(".claude/skills/agent-doc/runbooks/commit.md"),
        )
        .unwrap();
        let codex = std::fs::read_to_string(
            dir.path()
                .join(".codex/skills/agent-doc/runbooks/commit.md"),
        )
        .unwrap();
        let opencode = std::fs::read_to_string(
            dir.path()
                .join(".opencode/skills/agent-doc/runbooks/commit.md"),
        )
        .unwrap();

        for content in [&claude, &codex, &opencode] {
            assert!(content.contains(
                "Every appended `agent-doc` session response is one complete, validated write+commit"
            ));
            assert!(content.contains("agent-doc respond <FILE>"));
            assert!(content.contains("agent-doc write --commit <FILE>"));
            assert!(content.contains("agent-doc session-check <FILE>"));
            assert!(content.contains("bare `agent-doc write`"));
        }
    }

    #[test]
    fn installed_harness_pending_ops_runbooks_cover_plan_backed_items() {
        let dir = tempfile::tempdir().unwrap();

        super::install_runbooks_for(Environment::ClaudeCode, Some(dir.path())).unwrap();
        super::install_runbooks_for(Environment::OpenCode, Some(dir.path())).unwrap();
        super::install_runbooks_for(Environment::Codex, Some(dir.path())).unwrap();

        let claude = std::fs::read_to_string(
            dir.path()
                .join(".claude/skills/agent-doc/runbooks/pending-ops.md"),
        )
        .unwrap();
        let codex = std::fs::read_to_string(
            dir.path()
                .join(".codex/skills/agent-doc/runbooks/pending-ops.md"),
        )
        .unwrap();
        let opencode = std::fs::read_to_string(
            dir.path()
                .join(".opencode/skills/agent-doc/runbooks/pending-ops.md"),
        )
        .unwrap();

        for content in [&claude, &codex, &opencode] {
            assert!(content.contains("create the plan file"));
            assert!(content.contains("include that exact plan"));
            assert!(content.contains("file path in the item text"));
            assert!(content.contains("plan-spec2-rollout.md"));
            assert!(content.contains("one flush-left backlog item per"));
            assert!(content.contains("queue entries and closeouts should target"));
        }
    }

    #[test]
    fn installed_harness_runbooks_require_proactive_todo_synchronization() {
        let dir = tempfile::tempdir().unwrap();

        for env in [
            Environment::ClaudeCode,
            Environment::OpenCode,
            Environment::Codex,
        ] {
            super::install_runbooks_for(env, Some(dir.path())).unwrap();
            let runbooks = dir.path().join(super::runbooks_rel_path(&env));
            let session = std::fs::read_to_string(runbooks.join("session-cycle.md")).unwrap();
            let respond = std::fs::read_to_string(runbooks.join("respond.md")).unwrap();
            let pending = std::fs::read_to_string(runbooks.join("pending-ops.md")).unwrap();

            for content in [&session, &respond, &pending] {
                let normalized = content.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(content.contains("#todosyncaudit"), "{env}: {content}");
                assert!(content.contains("todo_sync_required"), "{env}: {content}");
                assert!(normalized.contains("finished or moot"), "{env}: {content}");
                assert!(content.contains("--todo-done"), "{env}: {content}");
            }
        }
    }

    #[test]
    fn installed_harness_runbooks_require_realtime_completion_handoffs() {
        let dir = tempfile::tempdir().unwrap();

        for env in [
            Environment::ClaudeCode,
            Environment::OpenCode,
            Environment::Codex,
        ] {
            super::install_runbooks_for(env, Some(dir.path())).unwrap();
            let runbooks = dir.path().join(super::runbooks_rel_path(&env));
            let session = std::fs::read_to_string(runbooks.join("session-cycle.md")).unwrap();
            let pending = std::fs::read_to_string(runbooks.join("pending-ops.md")).unwrap();

            for content in [&session, &pending] {
                let normalized = content.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(
                    content.contains("#realtimetrackedcompletion"),
                    "{env}: {content}"
                );
                assert!(
                    content.contains("agent-doc backlog <FILE> done <id>"),
                    "{env}: {content}"
                );
                assert!(content.contains("salient checkpoint"), "{env}: {content}");
                assert!(content.contains("current worker"), "{env}: {content}");
                assert!(normalized.contains("remaining action"), "{env}: {content}");
                assert!(
                    content.contains("closes the response cycle"),
                    "{env}: {content}"
                );
            }
            assert!(
                session
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .contains("independently trustworthy"),
                "{env}: {session}"
            );
            let normalized_session = session.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                normalized_session.contains("exhausts tokens or is replaced"),
                "{env}: {session}"
            );
            assert!(
                normalized_session.contains("must not repeat"),
                "{env}: {session}"
            );
        }
    }

    #[test]
    fn installed_harness_runbooks_share_manual_repair_rule() {
        let dir = tempfile::tempdir().unwrap();

        super::install_runbooks_for(Environment::ClaudeCode, Some(dir.path())).unwrap();
        super::install_runbooks_for(Environment::OpenCode, Some(dir.path())).unwrap();
        super::install_runbooks_for(Environment::Codex, Some(dir.path())).unwrap();

        let claude = std::fs::read_to_string(
            dir.path()
                .join(".claude/skills/agent-doc/runbooks/harness-invocation.md"),
        )
        .unwrap();
        let codex = std::fs::read_to_string(
            dir.path()
                .join(".codex/skills/agent-doc/runbooks/harness-invocation.md"),
        )
        .unwrap();
        let opencode = std::fs::read_to_string(
            dir.path()
                .join(".opencode/skills/agent-doc/runbooks/harness-invocation.md"),
        )
        .unwrap();

        for content in [&claude, &codex, &opencode] {
            assert!(content.contains("## Harness-Native Entrypoints"));
            assert!(content.contains("executable workflow entry"));
            assert!(content.contains(
                "Do **not** end a normal harness-native `agent-doc` turn with \"not committed\""
            ));
            assert!(content.contains("## Manual Repair Default"));
            assert!(content.contains("For **Claude Code**, **Codex**, and **OpenCode**"));
            assert!(content.contains("agent-doc write --commit <FILE>"));
            assert!(content.contains("bare `agent-doc write`"));
        }
        assert!(codex.contains("agent-doc session-check <FILE>"));
        assert!(codex.contains("Do **not** report success or stop"));
        assert!(opencode.contains("## OpenCode"));
        assert!(opencode.contains("Write-back"));
    }

    #[test]
    fn install_for_codex_writes_codex_specific_content() {
        let dir = tempfile::tempdir().unwrap();

        super::install_skill_for_env(Environment::Codex, Some(dir.path())).unwrap();

        let path = dir.path().join(".codex/skills/agent-doc/SKILL.md");
        let content = std::fs::read_to_string(&path).unwrap();

        assert!(content.contains("Do **not** type `/agent-doc`"));
        assert!(content.contains("agent-doc <FILE>"));
        assert!(content.contains("Codex CLI will reject it"));
        assert!(content.contains("follow the Codex update procedure"));
        assert!(content.contains("re-read the installed skill"));
        assert!(content.contains("runbooks/session-cycle.md"));
        assert!(content.contains(&format!("agent-doc-version: \"{VERSION}\"")));
        assert!(!content.contains("TRIGGER: user invokes /agent-doc <file>."));
        assert!(
            !dir.path().join(".codex/AGENTS.md").exists(),
            "Codex install must not write always-on .codex/AGENTS.md"
        );
    }

    #[test]
    fn install_for_opencode_writes_opencode_specific_content() {
        let dir = tempfile::tempdir().unwrap();

        super::install_skill_for_env(Environment::OpenCode, Some(dir.path())).unwrap();

        let path = dir.path().join(".opencode/skills/agent-doc/SKILL.md");
        let content = std::fs::read_to_string(&path).unwrap();

        assert!(content.contains("Interactive markdown session for OpenCode"));
        assert!(content.contains("/agent-doc <FILE>"));
        assert!(content.contains("follow the OpenCode update procedure"));
        assert!(content.contains("runbooks/session-cycle.md"));
        assert!(content.contains(&format!("agent-doc-version: \"{VERSION}\"")));
        assert!(!content.contains("TRIGGER: user invokes /agent-doc <file>."));
    }

    #[test]
    fn install_for_codex_retires_managed_always_on_agents_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut stale_root = super::content_for_env(Environment::Generic).replace(
            &format!("agent-doc-version: \"{VERSION}\""),
            "agent-doc-version: \"0.33.12\"",
        );
        stale_root.push_str(
            "\n<!-- tsift:code-navigation v=0.1.42 -->\n## Code Navigation\n\nRun `tsift status`.\n<!-- /tsift:code-navigation -->\n",
        );
        std::fs::write(dir.path().join("AGENTS.md"), stale_root).unwrap();
        std::fs::create_dir_all(dir.path().join(".codex")).unwrap();
        std::fs::write(
            dir.path().join(".codex/AGENTS.md"),
            super::content_for_env(Environment::Codex),
        )
        .unwrap();

        super::install_skill_for_env(Environment::Codex, Some(dir.path())).unwrap();
        super::install_runbooks_for(Environment::Codex, Some(dir.path())).unwrap();
        super::install_env_artifacts(Environment::Codex, Some(dir.path())).unwrap();
        super::retire_managed_always_on_agents(Some(dir.path())).unwrap();

        let root = std::fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
        assert!(root.contains("<!-- tsift:code-navigation v=0.1.42 -->"));
        assert!(!root.contains("# agent-doc"));
        assert!(!dir.path().join(".codex/AGENTS.md").exists());
        let codex_skill =
            std::fs::read_to_string(dir.path().join(".codex/skills/agent-doc/SKILL.md")).unwrap();
        assert!(codex_skill.contains("follow the Codex update procedure"));
    }

    #[test]
    fn install_for_codex_preserves_custom_root_agents() {
        let dir = tempfile::tempdir().unwrap();
        let custom = "# Custom Project Instructions\n\nKeep this file untouched.\n";
        std::fs::write(dir.path().join("AGENTS.md"), custom).unwrap();

        super::install_skill_for_env(Environment::Codex, Some(dir.path())).unwrap();
        super::install_runbooks_for(Environment::Codex, Some(dir.path())).unwrap();
        super::install_env_artifacts(Environment::Codex, Some(dir.path())).unwrap();
        super::retire_managed_always_on_agents(Some(dir.path())).unwrap();

        let root = std::fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
        assert_eq!(root, custom);
    }

    #[test]
    fn audit_managed_instruction_surfaces_rejects_retired_root_agents_surface() {
        let dir = tempfile::tempdir().unwrap();
        let stale_root = super::content_for_env(Environment::Generic).replace(
            &format!("agent-doc-version: \"{VERSION}\""),
            "agent-doc-version: \"0.33.12\"",
        );
        std::fs::write(dir.path().join("AGENTS.md"), stale_root).unwrap();

        let err = super::audit_managed_instruction_surfaces(Some(dir.path())).unwrap_err();

        let message = err.to_string();
        assert!(message.contains("retired managed agent-doc instruction surface"));
        assert!(message.contains("AGENTS.md"));
        assert!(message.contains("agent-doc skill install --all"));
    }

    #[test]
    fn retire_managed_root_agents_preserves_tsift_navigation_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut root = super::content_for_env(Environment::Generic);
        root.push_str(
            "\n<!-- tsift:code-navigation v=0.1.42 -->\n## Code Navigation\n\nRun `tsift status`.\n<!-- /tsift:code-navigation -->\n",
        );
        std::fs::write(dir.path().join("AGENTS.md"), root).unwrap();

        super::retire_managed_always_on_agents(Some(dir.path())).unwrap();

        let root = std::fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
        assert!(root.contains("<!-- tsift:code-navigation v=0.1.42 -->"));
        assert!(root.contains("Run `tsift status`."));
        assert!(!root.contains("# agent-doc"));
        super::audit_managed_instruction_surfaces(Some(dir.path())).unwrap();
    }

    #[test]
    fn audit_managed_instruction_surfaces_rejects_retired_root_agents_even_with_tsift() {
        let dir = tempfile::tempdir().unwrap();
        let mut root = super::content_for_env(Environment::Generic).replace(
            &format!("agent-doc-version: \"{VERSION}\""),
            "agent-doc-version: \"0.33.12\"",
        );
        root.push_str(
            "\n<!-- tsift:code-navigation v=0.1.42 -->\n## Code Navigation\n\nRun `tsift status`.\n<!-- /tsift:code-navigation -->\n",
        );
        std::fs::write(dir.path().join("AGENTS.md"), root).unwrap();

        let err = super::audit_managed_instruction_surfaces(Some(dir.path())).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("retired managed agent-doc instruction surface"));
        assert!(message.contains("AGENTS.md"));
    }

    #[test]
    fn audit_managed_instruction_surfaces_rejects_retired_codex_agents() {
        let dir = tempfile::tempdir().unwrap();
        let codex_dir = dir.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        let stale_codex = super::content_for_env(Environment::Codex).replace(
            &format!("agent-doc-version: \"{VERSION}\""),
            "agent-doc-version: \"0.33.12\"",
        );
        std::fs::write(codex_dir.join("AGENTS.md"), stale_codex).unwrap();

        let err = super::audit_managed_instruction_surfaces(Some(dir.path())).unwrap_err();

        let message = err.to_string();
        assert!(message.contains("retired managed agent-doc instruction surface"));
        assert!(message.contains(".codex"));
    }

    #[test]
    fn audit_managed_instruction_surfaces_preserves_custom_root_agents() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("AGENTS.md"),
            "# Custom Project Instructions\n\nKeep this file untouched.\n",
        )
        .unwrap();

        super::audit_managed_instruction_surfaces(Some(dir.path())).unwrap();
    }

    #[test]
    fn install_for_codex_writes_user_hooks_and_project_feature_flag() {
        let dir = tempfile::tempdir().unwrap();
        let user_codex = dir.path().join("codex-home");

        super::install_skill_for_env(Environment::Codex, Some(dir.path())).unwrap();
        super::install_runbooks_for(Environment::Codex, Some(dir.path())).unwrap();
        super::install_env_artifacts(Environment::Codex, Some(dir.path())).unwrap();
        super::install_codex_user_hook_artifacts_at(&user_codex).unwrap();

        let hooks_path = user_codex.join("hooks.json");
        let config_path = dir.path().join(".codex/config.toml");
        assert!(hooks_path.exists(), "missing {}", hooks_path.display());
        assert!(config_path.exists(), "missing {}", config_path.display());
        assert!(
            !dir.path().join(".codex/hooks.json").exists(),
            "a fresh project install must not duplicate the user-owned Codex lifecycle hooks"
        );

        let hooks: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        let post_hooks = hooks["hooks"]["PostToolUse"][0]["hooks"]
            .as_array()
            .unwrap();
        assert!(post_hooks.iter().any(|hook| {
            hook["command"].as_str() == Some(STEERING_POSTTOOLUSE_COMMAND)
                && hook["timeout"].as_u64() == Some(STEERING_HOOK_TIMEOUT_SECS)
        }));
        let stop_hooks = hooks["hooks"]["Stop"][0]["hooks"].as_array().unwrap();
        assert!(stop_hooks.iter().any(|hook| {
            hook["command"].as_str() == Some(CODEX_STOP_COMMAND)
                && hook["type"].as_str() == Some("command")
                && hook["timeout"].as_u64() == Some(CODEX_STOP_HOOK_TIMEOUT_SECS)
        }));
        let submit_hooks = hooks["hooks"]["UserPromptSubmit"][0]["hooks"]
            .as_array()
            .unwrap();
        assert!(submit_hooks.iter().any(|hook| {
            hook["command"].as_str() == Some(CODEX_USER_PROMPT_COMMAND)
                && hook["statusMessage"].as_str() == Some("Preparing agent-doc cycle")
                && hook["timeout"].as_u64() == Some(PREFLIGHT_HOOK_TIMEOUT_SECS)
        }));

        let config: toml::Value =
            toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(config["features"]["hooks"].as_bool(), Some(true));
        assert!(config["features"].get("codex_hooks").is_none());
        assert_codex_mcp_config(&config, dir.path());
        assert!(
            dir.path().join(".codex/skills/agent-doc/SKILL.md").exists(),
            "Codex workflow should be installed as a skill, not .codex/AGENTS.md"
        );
        assert!(!dir.path().join(".codex/AGENTS.md").exists());
    }

    #[test]
    fn codex_install_repairs_existing_lifecycle_hook_timeouts() {
        let dir = tempfile::tempdir().unwrap();
        let user_codex = dir.path().join("codex-home");
        std::fs::create_dir_all(&user_codex).unwrap();
        std::fs::write(
            user_codex.join("hooks.json"),
            serde_json::json!({
                "hooks": {
                    "UserPromptSubmit": [{
                        "hooks": [{ "type": "command", "command": CODEX_USER_PROMPT_COMMAND }]
                    }],
                    "Stop": [{
                        "hooks": [{ "type": "command", "command": CODEX_STOP_COMMAND }]
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();

        super::install_codex_user_hook_artifacts_at(&user_codex).unwrap();

        let hooks: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(user_codex.join("hooks.json")).unwrap())
                .unwrap();
        let find = |event: &str, command: &str| {
            hooks["hooks"][event]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|entry| entry["hooks"].as_array().unwrap())
                .find(|hook| hook["command"].as_str() == Some(command))
                .unwrap()
        };
        assert_eq!(
            find("UserPromptSubmit", CODEX_USER_PROMPT_COMMAND)["timeout"].as_u64(),
            Some(PREFLIGHT_HOOK_TIMEOUT_SECS),
        );
        assert_eq!(
            find("Stop", CODEX_STOP_COMMAND)["timeout"].as_u64(),
            Some(CODEX_STOP_HOOK_TIMEOUT_SECS),
        );
    }

    #[test]
    fn codex_install_migrates_a_legacy_absolute_project_root_away() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join(".codex/config.toml");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(
            &config_path,
            "[mcp_servers.agent-doc]\ncommand = \"agent-doc\"\nargs = [\"mcp\", \"serve\", \"--project-root\", \"/tmp/agent-doc-v035139-final\"]\n",
        )
        .unwrap();

        super::install_codex_hook_artifacts(Some(dir.path())).unwrap();

        let written = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            !written.contains("--project-root"),
            "a stale install-machine path must be migrated away, got:\n{written}"
        );
        assert_codex_mcp_config(&toml::from_str(&written).unwrap(), dir.path());
    }

    #[test]
    fn codex_install_artifacts_end_with_a_newline_and_do_not_churn() {
        let dir = tempfile::tempdir().unwrap();
        let user_codex = dir.path().join("codex-home");
        super::install_codex_hook_artifacts(Some(dir.path())).unwrap();
        super::install_codex_user_hook_artifacts_at(&user_codex).unwrap();

        let hooks_path = user_codex.join("hooks.json");
        let config_path = dir.path().join(".codex/config.toml");
        for path in [&hooks_path, &config_path] {
            let content = std::fs::read_to_string(path).unwrap();
            assert!(
                content.ends_with('\n'),
                "{} must end with a newline",
                path.display()
            );
        }

        // A byte-identical rewrite shows up as churn in a tracked file, and the
        // mtime bump alone triggers audit-docs staleness advisories.
        let hooks_mtime = std::fs::metadata(&hooks_path).unwrap().modified().unwrap();
        let config_mtime = std::fs::metadata(&config_path).unwrap().modified().unwrap();
        let hooks_before = std::fs::read_to_string(&hooks_path).unwrap();
        let config_before = std::fs::read_to_string(&config_path).unwrap();

        super::install_codex_hook_artifacts(Some(dir.path())).unwrap();
        super::install_codex_user_hook_artifacts_at(&user_codex).unwrap();

        assert_eq!(std::fs::read_to_string(&hooks_path).unwrap(), hooks_before);
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            config_before
        );
        assert_eq!(
            std::fs::metadata(&hooks_path).unwrap().modified().unwrap(),
            hooks_mtime,
            "an unchanged hooks.json must not be rewritten"
        );
        assert_eq!(
            std::fs::metadata(&config_path).unwrap().modified().unwrap(),
            config_mtime,
            "an unchanged config.toml must not be rewritten"
        );
    }

    #[test]
    fn precompact_hook_is_wired_once() {
        let hooks = super::required_claude_project_hooks(super::PREFLIGHT_HOOK_TIMEOUT_SECS);
        let matches: Vec<_> = hooks
            .iter()
            .filter(|hook| hook.event == "PreCompact")
            .collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].command, "agent-doc hook pre-compact");
        assert_eq!(matches[0].timeout_secs, Some(15));
    }

    #[test]
    fn install_for_claude_writes_binary_admission_hook_and_preserves_existing_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(
            &settings_path,
            r#"{"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":"custom-hook"}]}]}}"#,
        )
        .unwrap();

        super::install_env_artifacts(Environment::ClaudeCode, Some(dir.path())).unwrap();
        super::install_env_artifacts(Environment::ClaudeCode, Some(dir.path())).unwrap();

        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(settings_path).unwrap()).unwrap();
        let commands: Vec<_> = settings["hooks"]["UserPromptSubmit"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|entry| entry["hooks"].as_array().cloned().unwrap_or_default())
            .filter_map(|hook| hook["command"].as_str().map(String::from))
            .collect();
        assert!(commands.contains(&"custom-hook".to_string()));
        assert_eq!(
            commands
                .iter()
                .filter(|command| command.as_str() == PREFLIGHT_USER_PROMPT_COMMAND)
                .count(),
            1,
        );
        // `#midturn-steering`: exactly one PostToolUse steering hook, timed.
        let post: Vec<_> = settings["hooks"]["PostToolUse"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|entry| entry["hooks"].as_array().cloned().unwrap_or_default())
            .filter(|hook| hook["command"].as_str() == Some(STEERING_POSTTOOLUSE_COMMAND))
            .collect();
        assert_eq!(post.len(), 1, "{settings:#}");
        assert_eq!(post[0]["type"], "command");
        assert_eq!(
            post[0]["timeout"].as_u64(),
            Some(STEERING_HOOK_TIMEOUT_SECS)
        );
    }

    /// Every `command` hook wired under `event`, across all matcher entries.
    fn hook_commands(settings: &serde_json::Value, event: &str) -> Vec<String> {
        settings["hooks"][event]
            .as_array()
            .map(|entries| {
                entries
                    .iter()
                    .flat_map(|entry| entry["hooks"].as_array().cloned().unwrap_or_default())
                    .filter_map(|hook| hook["command"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `#tmuxguardclaudeinstall`: a Claude project install wires the
    /// `PreToolUse` command that hosts the live-tmux-server guard
    /// (`#tmuxkittyterminal`). It merges into the operator's existing
    /// settings: their own `PreToolUse` entry (with its matcher) and unrelated
    /// top-level keys survive, and a re-run adds no duplicate.
    #[test]
    fn install_for_claude_wires_the_pretooluse_guard_and_preserves_operator_settings() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        let operator = serde_json::json!({
            "permissions": { "allow": ["Bash(make check)"] },
            "model": "opus",
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Write|Edit",
                    "hooks": [{ "type": "command", "command": "operator-pre-write-hook" }]
                }]
            }
        });
        std::fs::write(&settings_path, operator.to_string()).unwrap();

        super::install_env_artifacts(Environment::ClaudeCode, Some(dir.path())).unwrap();
        let first = std::fs::read_to_string(&settings_path).unwrap();
        super::install_env_artifacts(Environment::ClaudeCode, Some(dir.path())).unwrap();
        assert_eq!(
            std::fs::read_to_string(&settings_path).unwrap(),
            first,
            "a re-run must not rewrite settings.json"
        );

        let settings: serde_json::Value = serde_json::from_str(&first).unwrap();
        let pre = hook_commands(&settings, "PreToolUse");
        assert_eq!(
            pre.iter()
                .filter(|command| command.as_str() == COINED_ID_PRETOOLUSE_COMMAND)
                .count(),
            1,
            "{settings:#}"
        );
        assert!(pre.contains(&"operator-pre-write-hook".to_string()));
        let operator_entry = settings["hooks"]["PreToolUse"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["matcher"] == "Write|Edit")
            .expect("the operator's matcher entry survives");
        assert_eq!(operator_entry["hooks"].as_array().unwrap().len(), 1);
        // The guard rides in its own unmatched entry, so it sees `Bash`.
        let guard_entry = settings["hooks"]["PreToolUse"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| {
                entry["hooks"][0]["command"].as_str() == Some(COINED_ID_PRETOOLUSE_COMMAND)
            })
            .unwrap();
        assert!(guard_entry.get("matcher").is_none(), "{settings:#}");
        assert_eq!(settings["permissions"], operator["permissions"]);
        assert_eq!(settings["model"], "opus");
    }

    /// `#tmuxguardclaudeinstall`: the user-level Codex hooks file carries the
    /// same `PreToolUse` guard, once, beside an operator's own entry.
    #[test]
    fn codex_user_hooks_wire_the_pretooluse_guard_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let user_codex = dir.path().join("codex-home");
        std::fs::create_dir_all(&user_codex).unwrap();
        std::fs::write(
            user_codex.join("hooks.json"),
            serde_json::json!({
                "hooks": {
                    "PreToolUse": [{
                        "matcher": "Bash",
                        "hooks": [{ "type": "command", "command": "operator-bash-audit" }]
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();

        super::install_codex_user_hook_artifacts_at(&user_codex).unwrap();
        super::install_codex_user_hook_artifacts_at(&user_codex).unwrap();

        let hooks: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(user_codex.join("hooks.json")).unwrap())
                .unwrap();
        let pre = hook_commands(&hooks, "PreToolUse");
        assert_eq!(
            pre.iter()
                .filter(|command| command.as_str() == COINED_ID_PRETOOLUSE_COMMAND)
                .count(),
            1,
            "{hooks:#}"
        );
        assert!(pre.contains(&"operator-bash-audit".to_string()));
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn all_hook_commands(settings: &serde_json::Value) -> Vec<String> {
        settings["hooks"]
            .as_object()
            .map(|events| {
                events
                    .keys()
                    .flat_map(|event| hook_commands(settings, event))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `#tmuxguardclaudeuser`: the user layer gets the `PreToolUse` guard and
    /// nothing else, once, beside the operator's own entries and settings.
    #[test]
    fn claude_user_hooks_wire_only_the_guard_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let user_claude = dir.path().join("claude-home");
        std::fs::create_dir_all(&user_claude).unwrap();
        std::fs::write(
            user_claude.join("settings.json"),
            serde_json::json!({
                "theme": "dark",
                "permissions": { "allow": ["Bash(ls:*)"] },
                "hooks": {
                    "PreToolUse": [{
                        "matcher": "Bash",
                        "hooks": [{ "type": "command", "command": "operator-safety-gate" }]
                    }],
                    "Stop": [{ "hooks": [{ "type": "command", "command": "operator-stop" }] }]
                }
            })
            .to_string(),
        )
        .unwrap();

        super::install_claude_user_hook_artifacts_at(&user_claude).unwrap();
        let first = std::fs::read_to_string(user_claude.join("settings.json")).unwrap();
        super::install_claude_user_hook_artifacts_at(&user_claude).unwrap();
        let second = std::fs::read_to_string(user_claude.join("settings.json")).unwrap();
        assert_eq!(first, second, "a re-run must not change the file");

        let settings = read_json(&user_claude.join("settings.json"));
        assert_eq!(settings["theme"], "dark");
        assert_eq!(settings["permissions"]["allow"][0], "Bash(ls:*)");
        let pre = hook_commands(&settings, "PreToolUse");
        assert_eq!(
            pre.iter()
                .filter(|command| command.as_str() == COINED_ID_PRETOOLUSE_COMMAND)
                .count(),
            1,
            "{settings:#}"
        );
        assert!(pre.contains(&"operator-safety-gate".to_string()));
        let operator_entry = settings["hooks"]["PreToolUse"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["hooks"][0]["command"] == "operator-safety-gate")
            .unwrap();
        assert_eq!(operator_entry["matcher"], "Bash");
        let mut agent_doc_commands: Vec<String> = all_hook_commands(&settings)
            .into_iter()
            .filter(|command| command.starts_with("agent-doc"))
            .collect();
        agent_doc_commands.sort();
        assert_eq!(
            agent_doc_commands,
            vec![COINED_ID_PRETOOLUSE_COMMAND.to_string()],
            "the user layer carries the guard only: {settings:#}"
        );
        assert_eq!(
            hook_commands(&settings, "Stop"),
            vec!["operator-stop".to_string()]
        );
    }

    /// A user file that already holds project hooks from an older
    /// `turn-status install --user` keeps them; the install names them.
    #[test]
    fn claude_user_install_leaves_older_project_hooks_and_names_them() {
        let dir = tempfile::tempdir().unwrap();
        let user_claude = dir.path().join("claude-home");
        std::fs::create_dir_all(&user_claude).unwrap();
        std::fs::write(
            user_claude.join("settings.json"),
            serde_json::json!({
                "hooks": {
                    "UserPromptSubmit": [{ "hooks": [
                        { "type": "command", "command": TURN_STATUS_ACTIVE_COMMAND },
                        { "type": "command", "command": PREFLIGHT_USER_PROMPT_COMMAND }
                    ] }],
                    "Stop": [{ "hooks": [
                        { "type": "command", "command": CLAUDE_STOP_COMMAND }
                    ] }]
                }
            })
            .to_string(),
        )
        .unwrap();

        super::install_claude_user_hook_artifacts_at(&user_claude).unwrap();

        let path = user_claude.join("settings.json");
        let commands = all_hook_commands(&read_json(&path));
        for kept in [
            PREFLIGHT_USER_PROMPT_COMMAND,
            CLAUDE_STOP_COMMAND,
            TURN_STATUS_ACTIVE_COMMAND,
            COINED_ID_PRETOOLUSE_COMMAND,
        ] {
            assert!(commands.contains(&kept.to_string()), "{kept}: {commands:?}");
        }
        assert_eq!(
            super::user_layer_project_hooks(&path),
            vec![PREFLIGHT_USER_PROMPT_COMMAND, CLAUDE_STOP_COMMAND]
        );
    }

    /// `#tmuxguardclaudeuser` add-on D: `turn-status install --user` writes the
    /// turn-status hooks only. The project layer keeps the full set.
    #[test]
    fn turn_status_user_layer_writes_only_turn_status_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user/settings.json");
        let project = dir.path().join("project/settings.json");
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();

        super::merge_claude_turn_status_for_layer(&user, true).unwrap();
        super::merge_claude_turn_status_for_layer(&user, true).unwrap();
        super::merge_claude_turn_status_for_layer(&project, false).unwrap();

        let user_settings = read_json(&user);
        let mut user_commands = all_hook_commands(&user_settings);
        user_commands.sort();
        assert_eq!(
            user_commands,
            vec![
                TURN_STATUS_ACTIVE_COMMAND.to_string(),
                TURN_STATUS_IDLE_COMMAND.to_string(),
                TURN_STATUS_IDLE_COMMAND.to_string(),
            ],
            "{user_settings:#}"
        );
        assert_eq!(
            hook_commands(&user_settings, "SessionStart"),
            vec![TURN_STATUS_IDLE_COMMAND.to_string()]
        );

        let project_commands = all_hook_commands(&read_json(&project));
        for command in [
            PREFLIGHT_USER_PROMPT_COMMAND,
            CLAUDE_STOP_COMMAND,
            STEERING_POSTTOOLUSE_COMMAND,
            COINED_ID_PRETOOLUSE_COMMAND,
        ] {
            assert!(
                project_commands.contains(&command.to_string()),
                "{command}: {project_commands:?}"
            );
        }
    }

    /// The OpenCode adapter is a `tool.execute.before` plugin in the documented
    /// `plugins/` dir that forwards only the `bash` tool and throws on exit 2.
    #[test]
    fn opencode_user_guard_plugin_installs_in_plugins_dir_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let user_opencode = dir.path().join("opencode");
        super::install_opencode_user_hook_artifacts_at(&user_opencode).unwrap();
        super::install_opencode_user_hook_artifacts_at(&user_opencode).unwrap();

        let plugin = user_opencode.join("plugins/agent-doc-tool-guard.js");
        let content = std::fs::read_to_string(&plugin).unwrap();
        assert_eq!(content, super::OPENCODE_TOOL_GUARD_PLUGIN);
        for needle in [
            "\"tool.execute.before\"",
            "input?.tool !== \"bash\"",
            "tool_name: \"bash\"",
            "tool_input: args",
            "[\"hook\", \"coined-id-pre-tool-use\"]",
            "result.status === 2",
            "throw new Error",
        ] {
            assert!(content.contains(needle), "{needle} missing:\n{content}");
        }
        assert!(!user_opencode.join("plugin").exists());
    }

    /// The Cursor entry is Cursor's flat `beforeShellExecution` shape, added
    /// once beside the operator's entries, with `version` kept or defaulted.
    #[test]
    fn cursor_user_hooks_wire_before_shell_execution_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh");
        super::install_cursor_user_hook_artifacts_at(&fresh).unwrap();
        let hooks = read_json(&fresh.join("hooks.json"));
        assert_eq!(hooks["version"], 1);
        assert_eq!(
            hooks["hooks"]["beforeShellExecution"],
            serde_json::json!([{ "command": COINED_ID_PRETOOLUSE_COMMAND }])
        );

        let existing = dir.path().join("existing");
        std::fs::create_dir_all(&existing).unwrap();
        std::fs::write(
            existing.join("hooks.json"),
            serde_json::json!({
                "version": 2,
                "hooks": {
                    "beforeShellExecution": [{ "command": "./hooks/approve.sh", "matcher": "curl" }],
                    "afterFileEdit": [{ "command": "./hooks/format.sh" }]
                }
            })
            .to_string(),
        )
        .unwrap();
        super::install_cursor_user_hook_artifacts_at(&existing).unwrap();
        let first = std::fs::read_to_string(existing.join("hooks.json")).unwrap();
        super::install_cursor_user_hook_artifacts_at(&existing).unwrap();
        assert_eq!(
            first,
            std::fs::read_to_string(existing.join("hooks.json")).unwrap()
        );
        let hooks = read_json(&existing.join("hooks.json"));
        assert_eq!(hooks["version"], 2);
        assert_eq!(
            hooks["hooks"]["afterFileEdit"][0]["command"],
            "./hooks/format.sh"
        );
        let shell = hooks["hooks"]["beforeShellExecution"].as_array().unwrap();
        assert_eq!(shell.len(), 2, "{hooks:#}");
        assert_eq!(shell[0]["matcher"], "curl");
        assert_eq!(shell[1]["command"], COINED_ID_PRETOOLUSE_COMMAND);
    }

    /// A test process never rewrites the real user config: outside the test
    /// runtime scope the user layer is skipped.
    #[test]
    fn user_layer_writes_stay_inside_the_test_runtime_scope() {
        let dir = tempfile::tempdir().unwrap();
        assert!(super::user_layer_dir_writable(&dir.path().join(".claude")));
        assert!(!super::user_layer_dir_writable(Path::new(
            "/agent-doc-test-no-such-home/.claude"
        )));
    }

    #[test]
    fn install_turn_status_hooks_all_harnesses_idempotent_and_preserves_existing() {
        let dir = tempfile::tempdir().unwrap();
        // A pre-existing unrelated Claude hook (autoclaim SessionStart) must survive.
        let claude_settings = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(claude_settings.parent().unwrap()).unwrap();
        std::fs::write(
            &claude_settings,
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"agent-doc autoclaim"}]}]}}"#,
        )
        .unwrap();

        super::install_turn_status_hooks(Some(dir.path()), false, false).unwrap();
        super::install_turn_status_hooks(Some(dir.path()), false, false).unwrap(); // idempotent re-run

        let cmds = |v: &serde_json::Value, event: &str| -> Vec<String> {
            v["hooks"][event]
                .as_array()
                .map(|entries| {
                    entries
                        .iter()
                        .flat_map(|e| e["hooks"].as_array().cloned().unwrap_or_default())
                        .filter_map(|h| h["command"].as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        };

        // Claude: start + (Stop, SessionStart) end hooks; autoclaim preserved; idempotent.
        let claude: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&claude_settings).unwrap()).unwrap();
        assert!(
            cmds(&claude, "UserPromptSubmit").contains(&TURN_STATUS_ACTIVE_COMMAND.to_string())
        );
        let claude_stop = cmds(&claude, "Stop");
        assert!(claude_stop.contains(&TURN_STATUS_IDLE_COMMAND.to_string()));
        assert!(claude_stop.contains(&CLAUDE_STOP_COMMAND.to_string()));
        assert_eq!(
            claude_stop
                .iter()
                .filter(|command| command.as_str() == CLAUDE_STOP_COMMAND)
                .count(),
            1,
            "the consequential Claude Stop guard must stay idempotent"
        );
        let ss = cmds(&claude, "SessionStart");
        assert!(
            ss.contains(&"agent-doc autoclaim".to_string()),
            "autoclaim preserved: {ss:?}"
        );
        assert!(ss.contains(&TURN_STATUS_IDLE_COMMAND.to_string()));
        assert_eq!(
            ss.iter()
                .filter(|c| c.as_str() == TURN_STATUS_IDLE_COMMAND)
                .count(),
            1,
            "idempotent: {ss:?}"
        );

        // Codex: start + Stop end (no SessionStart event for Codex).
        let codex: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codex/hooks.json")).unwrap(),
        )
        .unwrap();
        assert!(cmds(&codex, "UserPromptSubmit").contains(&TURN_STATUS_ACTIVE_COMMAND.to_string()));
        assert!(cmds(&codex, "Stop").contains(&TURN_STATUS_IDLE_COMMAND.to_string()));

        // OpenCode: plugin file wired to both turn-status commands via chat.message + session.idle.
        let oc = std::fs::read_to_string(
            dir.path()
                .join(".opencode/plugins/agent-doc-turn-status.js"),
        )
        .unwrap();
        assert!(oc.contains("turn-status active"), "{oc}");
        assert!(oc.contains("session.idle"), "{oc}");
        assert!(oc.contains("turn-status idle"), "{oc}");
    }

    /// The turn-status plugin moves to OpenCode's documented `plugins/` dir;
    /// agent-doc's exact old copy in `plugin/` is retired so it cannot run
    /// twice, and an operator-edited copy stays.
    #[test]
    fn turn_status_retires_only_agent_docs_own_legacy_opencode_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join(".opencode/plugin/agent-doc-turn-status.js");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, super::OPENCODE_TURN_STATUS_PLUGIN).unwrap();
        super::install_turn_status_hooks(Some(dir.path()), false, false).unwrap();
        assert!(!legacy.exists(), "agent-doc's own legacy copy is retired");
        assert!(
            dir.path()
                .join(".opencode/plugins/agent-doc-turn-status.js")
                .exists()
        );

        std::fs::write(&legacy, "// operator edit\n").unwrap();
        super::install_turn_status_hooks(Some(dir.path()), false, false).unwrap();
        assert_eq!(
            std::fs::read_to_string(&legacy).unwrap(),
            "// operator edit\n"
        );
    }

    #[test]
    fn install_for_codex_retires_project_commands_and_preserves_other_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".codex")).unwrap();
        std::fs::write(
            dir.path().join(".codex/hooks.json"),
            serde_json::json!({
                "hooks": {
                "Stop": [
                    {
                        "hooks": [
                            { "type": "command", "command": "echo existing-stop" }
                        ]
                    }
                ],
                "UserPromptSubmit": [
                    {
                        "hooks": [
                            {
                                "type": "command",
                                "command": CODEX_USER_PROMPT_COMMAND,
                                "statusMessage": "Tracking active agent-doc session"
                            }
                        ]
                    }
                ]
            }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".codex/config.toml"),
            "[sandbox]\ndefault = \"workspace-write\"\n",
        )
        .unwrap();

        super::install_env_artifacts(Environment::Codex, Some(dir.path())).unwrap();

        let hooks: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".codex/hooks.json")).unwrap(),
        )
        .unwrap();
        let stop_hooks = hooks["hooks"]["Stop"].as_array().unwrap();
        assert!(stop_hooks.iter().any(|entry| {
            entry["hooks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|hook| hook["command"].as_str() == Some("echo existing-stop"))
        }));
        assert!(
            hooks["hooks"].get("UserPromptSubmit").is_none(),
            "the project-layer managed admission hook must be retired to prevent duplicate preflight"
        );

        let config: toml::Value = toml::from_str(
            &std::fs::read_to_string(dir.path().join(".codex/config.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            config["sandbox"]["default"].as_str(),
            Some("workspace-write")
        );
        assert_eq!(config["features"]["hooks"].as_bool(), Some(true));
        assert!(config["features"].get("codex_hooks").is_none());
        assert_codex_mcp_config(&config, dir.path());
    }

    #[test]
    fn install_runbooks_all_creates_for_each_env() {
        let dir = tempfile::tempdir().unwrap();

        super::install_runbooks_all(Some(dir.path())).unwrap();

        const ACTIONABLE_OPERATOR_VERIFY_RULE: &str =
            "An `[operator-verify]` tag alone never justifies `agent:review`";
        for (env, _) in agent_kit::detect::Environment::all_skill_rel_paths("agent-doc") {
            let path = dir
                .path()
                .join(super::runbooks_rel_path(&env))
                .join("pending-ops.md");
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read installed {}: {error}", path.display()));
            assert!(
                content.contains(ACTIONABLE_OPERATOR_VERIFY_RULE),
                "{} installed pending-ops runbook is missing the actionable operator-verify lifecycle rule",
                env
            );
            // GH #529: the respond runbook tells the agent to strike a done
            // `[operator-verify]` row itself, never that only the operator may.
            let respond = dir
                .path()
                .join(super::runbooks_rel_path(&env))
                .join("respond.md");
            let respond = std::fs::read_to_string(&respond)
                .unwrap_or_else(|error| panic!("read installed {}: {error}", respond.display()));
            assert!(
                respond.contains("the row yourself with `agent-doc queue consume")
                    && respond.contains("(`#operatorverifystrike`)"),
                "{} installed respond runbook is missing the operator-verify agent-strike rule",
                env
            );
        }

        assert!(
            dir.path()
                .join(".claude/skills/agent-doc/runbooks/compact-exchange.md")
                .exists()
        );
        assert!(
            dir.path()
                .join(".codex/skills/agent-doc/runbooks/compact-exchange.md")
                .exists()
        );
        assert!(
            dir.path()
                .join(".opencode/skills/agent-doc/runbooks/compact-exchange.md")
                .exists()
        );
        assert!(
            dir.path()
                .join(".cursor/rules/runbooks/compact-exchange.md")
                .exists()
        );
    }

    #[test]
    fn install_okf_all_creates_for_each_env() {
        let dir = tempfile::tempdir().unwrap();

        super::install_okf_all(Some(dir.path())).unwrap();

        assert!(
            dir.path()
                .join(".claude/skills/agent-doc/okf/index.md")
                .exists()
        );
        assert!(
            dir.path()
                .join(".codex/skills/agent-doc/okf/index.md")
                .exists()
        );
        assert!(
            dir.path()
                .join(".opencode/skills/agent-doc/okf/index.md")
                .exists()
        );
        assert!(dir.path().join(".cursor/rules/okf/index.md").exists());
    }

    #[test]
    fn bundled_skill_is_a_complete_runbook_table() {
        assert!(SKILL_TEMPLATE.contains("## Required cycle"));
        assert!(SKILL_TEMPLATE.contains("## Runbook table"));
        assert!(SKILL_TEMPLATE.contains("session-cycle.md"));
        assert!(SKILL_TEMPLATE.contains("queue-auto-loop.md"));
        assert!(SKILL_TEMPLATE.contains("harness-invocation.md"));
        assert!(SKILL_TEMPLATE.contains("runbooks/commit.md"));
        assert!(SKILL_TEMPLATE.contains("runbooks/command-synonyms.md"));
        assert!(SKILL_TEMPLATE.contains("runbooks/compound-task-steering.md"));
        assert!(SKILL_TEMPLATE.contains("runbooks/planning-dispatch.md"));
        assert!(SKILL_TEMPLATE.contains("okf/index.md"));
    }

    #[test]
    fn bundled_skill_contains_backlog_capture_rules() {
        assert!(bundled_instruction_text().contains("Backlog capture rule"));
        assert!(bundled_instruction_text().contains("[recommended]"));
        assert!(bundled_instruction_text().contains("--backlog-queue-placement append"));
        assert!(bundled_instruction_text().contains("must not preempt the existing head"));
        assert!(bundled_instruction_text().contains("--backlog-add-after <id>"));
        assert!(bundled_instruction_text().contains("--backlog-add-before <id>"));
        assert!(bundled_instruction_text().contains("does not override them"));
        assert!(bundled_instruction_text().contains("multi-phase implementation work"));
        assert!(bundled_instruction_text().contains("one backlog ID per actionable phase"));
        assert!(bundled_instruction_text().contains("`do #id` closeout rule"));
        assert!(bundled_instruction_text().contains("--done <id>"));
        assert!(bundled_instruction_text().contains("pending_done_guard"));
        assert!(
            bundled_instruction_text()
                .contains("An `[operator-verify]` tag alone never justifies `agent:review`")
        );
        assert!(bundled_instruction_text().contains("`--backlog-ungate <id>`"));
        assert!(bundled_instruction_text().contains("not `--review-edit`"));
    }

    #[test]
    fn bundled_skill_treats_imperative_document_edits_as_executable_work() {
        assert!(bundled_instruction_text().contains("Imperative edits are executable directives"));
        assert!(bundled_instruction_text().contains("authorize the named work"));
        assert!(
            bundled_instruction_text()
                .contains("Do not ask the operator\n  to say `go` / `push` again")
        );
        assert!(bundled_instruction_text().contains("or invoke the macro again"));
        assert!(bundled_instruction_text().contains("harness-native tool-permission prompt"));
        assert!(
            bundled_instruction_text()
                .contains("MCP auth / OAuth is a sub-step, not a closeout boundary")
        );
        assert!(
            bundled_instruction_text().contains(
                "\"starting/continuing\" status prose while requested work remains undone"
            )
        );
    }

    #[test]
    fn bundled_skill_routes_natural_language_focused_extract_requests() {
        assert!(
            bundled_instruction_text()
                .contains("The operator may ask naturally inside the source document")
        );
        assert!(SKILL_TEMPLATE.contains("[transfer-extract.md](runbooks/transfer-extract.md)"));
        assert!(
            bundled_instruction_text()
                .contains("An imperative extraction request authorizes the agent")
        );
        assert!(bundled_instruction_text().contains("--apply --coordinate-live-editors"));
        assert!(
            bundled_instruction_text().contains("If an endpoint lacks `coordinated_extract_v1`")
        );
        assert!(bundled_instruction_text().contains("Exploratory/question wording authorizes"));
        assert!(bundled_instruction_text().contains("supply IDs or a manifest"));
        assert!(bundled_instruction_text().contains("There is no `split` alias"));
    }

    #[test]
    fn bundled_surfaces_define_one_canonical_cross_tree_authorization_choice() {
        let respond = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "respond.md")
            .map(|(_, body)| *body)
            .expect("respond.md missing from BUNDLED_RUNBOOKS");
        for surface in [SKILL_TEMPLATE, respond] {
            for required in [
                "#canonical-cross-tree-choice",
                "top-level structured choice",
                "Yes, I authorize <",
                "No, I do not authorize <",
                "freeform",
                "**Reference**: [#",
            ] {
                assert!(surface.contains(required), "missing {required:?}");
            }
        }

        let example = respond
            .split_once("```markdown\n")
            .and_then(|(_, rest)| rest.split_once("\n  ```"))
            .map(|(example, _)| example)
            .expect("respond runbook must include the canonical choice example");
        assert_eq!(example.matches("**Choices:**").count(), 1);
        assert_eq!(example.matches("**Yes, I authorize").count(), 1);
        assert_eq!(example.matches("**No, I do not authorize").count(), 1);
        assert!(!example.contains("Other"));

        for env in [
            Environment::ClaudeCode,
            Environment::Codex,
            Environment::OpenCode,
            Environment::Generic,
        ] {
            assert!(
                content_for_env(env).contains("#canonical-cross-tree-choice"),
                "{env:?} skill omits the canonical authorization-choice rule"
            );
        }
    }

    /// qsubattr4: the queue-level `subagents` attribute makes the in-session
    /// agent a coordinator. The hot path names the contract and links it; the
    /// respond and planning-dispatch runbooks own the full procedure.
    #[test]
    fn bundled_surfaces_carry_queue_subagents_coordinator_contract() {
        assert!(bundled_instruction_text().contains("Under `<!-- agent:run subagents -->`"));
        assert!(bundled_instruction_text().contains("queue claim --refresh --generation <N>"));
        assert!(bundled_instruction_text().contains("--refresh --generation <N>"));
        assert!(bundled_instruction_text().contains(
            "queue report-complete <FILE> --item <...> --generation <N> --prose-only --response '<worker response>'"
        ));
        assert!(
            bundled_instruction_text()
                .contains("queue release <FILE> --item <...> --generation <N>")
        );
        assert!(bundled_instruction_text().contains("`🟡` means reserved/dispatching"));
        assert!(bundled_instruction_text().contains("`make install` per integrated batch"));
        assert!(
            bundled_instruction_text().contains("agent-doc orchestrate <FILE> --mode parallel")
        );
        assert!(bundled_instruction_text().contains("(`#queuesubagents`)"));
        // `#waypostauthorization`: the coordinator pastes the binary-resolved
        // operator authorization into each subagent prompt.
        assert!(
            bundled_instruction_text()
                .contains("`authorization.subagent_prompt_preamble` VERBATIM")
        );
        assert!(bundled_instruction_text().contains("agent-doc queue brief <FILE> --item <...>"));
        let runbook = |name: &str| {
            BUNDLED_RUNBOOKS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, body)| *body)
                .unwrap_or_else(|| panic!("{name} missing from BUNDLED_RUNBOOKS"))
        };
        let respond = runbook("respond.md");
        for needle in [
            "Queue subagents coordinator (`#queuesubagents`)",
            "`queue_subagent_dispatch` is the list to dispatch THIS cycle",
            "--owner subagent:<label> --refresh",
            "--refresh --generation <N>",
            "queue report-complete <FILE> --item <...> --generation <N> --prose-only --response '<worker response>'",
            "OUTSIDE the IDE-watched project",
            "never run two subagents in\n     one checkout",
            "#worktreetmuxrouterskew",
            "`<parent>/<label>/agent-doc`",
            "shared `~/worktrees/tmux-router`",
            "ONE\n     `make install` per integrated batch",
            "agent-doc queue release <FILE> --item <...>",
            "agent-doc queue release <FILE> --item <...> --generation <N>",
            "`agent-doc orchestrate <FILE> --mode parallel --task \"<item>\" ...`",
            "end the turn quietly",
            "`authorization.subagent_prompt_preamble` VERBATIM",
            "`unresolved_preset`",
            "`conflicting_preset_attrs`",
            "agent-doc queue brief <FILE> --item <...>",
        ] {
            assert!(respond.contains(needle), "respond.md missing {needle:?}");
        }
        assert!(
            !respond.contains("~/worktrees/<repo>-<label>"),
            "respond.md still shows the flat worktree layout"
        );
        let planning = runbook("planning-dispatch.md");
        assert!(planning.contains("Under `<!-- agent:run subagents -->`"));
        assert!(planning.contains("`agent-doc orchestrate <FILE> --mode parallel`"));
        assert!(planning.contains("(`#queuesubagents`)"));
        assert!(planning.contains("`authorization.subagent_prompt_preamble` pasted verbatim"));
        assert!(planning.contains("#worktreetmuxrouterskew"));
        assert!(planning.contains("~/worktrees/tmux-router"));
    }

    #[test]
    fn bundled_skill_preserves_operator_visible_document_authority() {
        assert!(
            bundled_instruction_text().contains("Operator-visible document text is authoritative")
        );
        assert!(bundled_instruction_text().contains("content_ours"));
        assert!(
            bundled_instruction_text().contains("backup/audit state, not\n  hot-path authority")
        );
        assert!(bundled_instruction_text().contains("fail closed or retry through the editor"));
    }

    #[test]
    fn bundled_skill_treats_harness_native_entrypoints_as_binary_owned_cycles() {
        assert!(bundled_instruction_text().contains(
            "Harness-native `agent-doc` entrypoints start the binary-owned response cycle"
        ));
        assert!(bundled_instruction_text().contains("executable workflow start"));
        assert!(bundled_instruction_text().contains("generic\n  document-editing request"));
        assert!(
            SKILL_TEMPLATE
                .contains("Never manually patch the final response into the session document")
        );
        assert!(bundled_instruction_text().contains("agent-doc respond <FILE>"));
        assert!(bundled_instruction_text().contains("binary resolves and commits the turn"));
        assert!(bundled_instruction_text().contains("$CODEX_HOME/hooks.json"));
        assert!(
            bundled_instruction_text()
                .contains("Manual repository commits exclude the active session document")
        );
        assert!(bundled_instruction_text().contains("code-enforced-directives.md"));
    }

    #[test]
    fn bundled_skill_contains_manual_repair_write_commit_rule() {
        assert!(
            bundled_instruction_text()
                .contains("Manual repair / missed patchback rule (all harnesses)")
        );
        assert!(
            bundled_instruction_text()
                .contains("do **not** patch the\nassistant response directly into the file")
        );
        assert!(bundled_instruction_text().contains("Use `agent-doc write --commit <FILE>`"));
        assert!(bundled_instruction_text().contains("bare `agent-doc write`"));
    }

    #[test]
    fn bundled_skill_delegates_captured_finalize_recovery_to_the_binary() {
        assert!(bundled_instruction_text().contains("Captured finalize is\nbinary-owned"));
        assert!(bundled_instruction_text().contains("keyed supervisor worker"));
        assert!(bundled_instruction_text().contains("do not recapture, re-answer"));
        assert!(
            bundled_instruction_text().contains("bounded retry and exact-once commit semantics")
        );
        assert!(bundled_instruction_text().contains("whose exact bytes reach disk clears it"));
        assert!(!bundled_instruction_text().contains("then retry the same closeout once"));
    }

    /// `#respondbaselineflag`: no response-persistence command accepts a baseline
    /// path, and preflight emits no `baseline_file` field. An instruction surface
    /// that tells an agent to pass one produces a clap parse error on the single
    /// step SKILL.md calls MANDATORY, so the bundled surfaces must never mention it.
    #[test]
    fn bundled_instruction_surfaces_never_document_a_baseline_flag() {
        // Prescriptive use is what breaks an agent: `--baseline-file <...>` in a
        // command template produces a clap parse error. Naming the flag to forbid
        // it is the fix, so only the usage form and the retired preflight field
        // are banned.
        let banned_usage = "--baseline-file <";
        assert!(
            !bundled_instruction_text().contains(banned_usage),
            "SKILL.md must not put --baseline-file in a command template; no agent-doc command accepts it"
        );
        assert!(
            !bundled_instruction_text().contains("baseline_file"),
            "SKILL.md must not reference a preflight baseline_file field; preflight emits none"
        );
        assert!(
            bundled_instruction_text().contains("no `--baseline-file` flag"),
            "SKILL.md must state the prohibition explicitly so an agent does not reinvent the flag"
        );
        for (name, body) in BUNDLED_RUNBOOKS {
            assert!(
                !body.contains(banned_usage),
                "bundled runbook {name} must not put --baseline-file in a command template"
            );
            assert!(
                !body.contains("baseline_file"),
                "bundled runbook {name} must not reference a preflight baseline_file field"
            );
        }
    }

    #[test]
    fn development_claude_skill_matches_the_bundle() {
        let development_skill = include_str!("../.claude/skills/agent-doc/SKILL.md");
        let expected = format!("agent-doc-version: \"{VERSION}\"");
        assert!(SKILL_TEMPLATE.contains(&expected));
        // `#skillinstallstalemirror`: compare the whole rendering, not just the
        // version marker. A marker-only assertion passed for a copy whose body
        // was several versions stale, which is exactly how 0.35.224 shipped.
        assert_eq!(
            development_skill,
            content_for_env(Environment::ClaudeCode),
            "development Claude skill is stale — run `agent-doc skill install --root . --all`"
        );
    }

    /// GH #125 / #140 (`#chatprompt`): the routing table must load the cycle
    /// owner, and that runbook must retain the hook-independent chat contract.
    #[test]
    fn bundled_surfaces_record_chat_originated_prompts() {
        let cycle = bundled_runbook("session-cycle.md");
        assert!(SKILL_TEMPLATE.contains("runbooks/session-cycle.md"));
        assert!(cycle.contains("`#chatprompt`, GH #125"));
        assert!(cycle.contains("`#chatprompt`, GH #140"));
        assert!(cycle.contains("OpenCode has no `UserPromptSubmit` hook"));
        assert!(cycle.contains("> **Chat prompt (#chatprompt:<id>):** <verbatim prompt>"));
        assert!(cycle.contains("A non-empty `chat_prompts` is never `no_changes`"));
        assert!(cycle.contains("`session-check` warns `chat prompt not recorded`"));
        for env in [
            Environment::ClaudeCode,
            Environment::Codex,
            Environment::OpenCode,
            Environment::Generic,
        ] {
            assert!(
                content_for_env(env).contains("runbooks/session-cycle.md"),
                "{env:?} skill omits the mandatory cycle route"
            );
        }
    }

    #[test]
    fn bundled_skill_contains_binary_owned_respond_commit_invariant() {
        assert!(bundled_instruction_text().contains("agent-doc respond <FILE>"));
        assert!(
            bundled_instruction_text()
                .contains("unless the user explicitly asked to leave the response uncommitted")
        );
        assert!(bundled_instruction_text().contains("requires the cycle to reach `committed`"));
        assert!(bundled_instruction_text().contains("agent-doc session-check <FILE>"));
        assert!(bundled_instruction_text().contains("document-mutation boundary for the cycle"));
        assert!(
            bundled_instruction_text()
                .contains("`write --commit`, start no more long-running work for that turn")
        );
        assert!(bundled_instruction_text().contains("`finalize` is its compatibility alias"));
    }

    #[test]
    fn bundled_skill_compact_entry_uses_commit_closeout() {
        assert!(bundled_instruction_text().contains("agent-doc compact <FILE> --commit"));
        assert!(bundled_instruction_text().contains("compact exchange <FILE>"));
    }

    #[test]
    fn bundled_skill_contains_model_short_name_attribution_rule() {
        // `#timestampresponseheader`: the heading now carries model AND timestamp.
        assert!(
            bundled_instruction_text().contains("### Re: topic — opus-5 · 2026-09-11T23:45-04:00")
        );
        assert!(bundled_instruction_text().contains("YYYY-MM-DDTHH:MM"));
        assert!(bundled_instruction_text().contains("never the harness label (`codex`, `claude`)"));
        // The one-em-dash invariant is what keeps all four heading parsers agreeing;
        // three split on the first em dash and `strip_re_heading_attribution` on the
        // last, so a second one leaves the model name behind as permanent commit drift.
        assert!(bundled_instruction_text().contains("exactly ONE spaced em dash"));
        assert!(
            !bundled_instruction_text().contains("### Re: topic — gpt-5"),
            "the untimestamped example must not survive alongside the timestamped rule"
        );
    }

    #[test]
    fn bundled_skill_requires_oldest_first_exchange_tail_reconciliation() {
        assert!(bundled_instruction_text().contains("do not stop at the newest question"));
        assert!(bundled_instruction_text().contains("each unresolved prompt in that tail"));
    }

    #[test]
    fn codex_content_uses_plain_text_invocation() {
        let content = super::content_for_env(Environment::Codex);

        assert!(content.contains("Do **not** type `/agent-doc`"));
        assert!(content.contains("agent-doc <FILE>"));
        assert!(content.contains("Codex CLI will reject it"));
        assert!(content.contains("follow the Codex update procedure"));
        assert!(content.contains("re-read the installed skill"));
        assert!(content.contains("runbooks/session-cycle.md"));
        assert!(content.contains("runbooks/harness-invocation.md"));
        assert!(!content.contains("TRIGGER: user invokes /agent-doc <file>."));
    }

    #[test]
    fn opencode_content_uses_slash_command_invocation() {
        let content = super::content_for_env(Environment::OpenCode);

        assert!(content.contains("Interactive markdown session for OpenCode"));
        assert!(content.contains("/agent-doc <FILE>"));
        assert!(content.contains("follow the OpenCode update procedure"));
        assert!(content.contains("runbooks/session-cycle.md"));
        assert!(!content.contains("TRIGGER: user invokes /agent-doc <file>."));
        assert!(!content.contains("Codex CLI will reject it"));
    }

    /// The no-argument entrypoint is documented for every harness in the
    /// spelling that harness uses, and each one names how FILE is found:
    /// the hook for Claude Code / Codex, the resolver for OpenCode. Grok's
    /// connected-admission text is pinned in `skill_grok`.
    #[test]
    fn every_harness_documents_the_no_argument_entrypoint() {
        let claude = super::content_for_env(Environment::ClaudeCode);
        assert!(claude.contains("argument-hint: \"[file]\""), "{claude}");
        assert!(claude.contains("\n/agent-doc\n"), "{claude}");
        assert!(claude.contains("the hook resolves it"), "{claude}");

        let codex = super::content_for_env(Environment::Codex);
        assert!(codex.contains("\nagent-doc\n"), "{codex}");
        assert!(codex.contains("the hook resolves it"), "{codex}");

        let opencode = super::content_for_env(Environment::OpenCode);
        assert!(opencode.contains("\n/agent-doc\n"), "{opencode}");
        assert!(
            opencode.contains("run `agent-doc document` first"),
            "{opencode}"
        );

        for content in [&claude, &codex, &opencode] {
            assert!(content.contains("never guess"), "{content}");
        }
        // A bare `/agent-doc` in OpenCode expands `$ARGUMENTS` to nothing, so
        // the prompt the skill sees is a plain `agent-doc`.
        let bare_prompt = super::OPENCODE_COMMAND_CONTENT.replace("$ARGUMENTS", "");
        assert_eq!(bare_prompt.lines().last().map(str::trim), Some("agent-doc"));
    }

    #[test]
    fn install_for_opencode_creates_command_file() {
        let dir = tempfile::tempdir().unwrap();

        super::install_opencode_command_file(Some(dir.path())).unwrap();

        let path = dir.path().join(".opencode/commands/agent-doc.md");
        assert!(path.exists(), "command file should exist at {path:?}");

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("agent-doc $ARGUMENTS"));
        assert!(content.contains("description:"));
    }

    #[test]
    fn install_for_opencode_command_file_idempotent() {
        let dir = tempfile::tempdir().unwrap();

        super::install_opencode_command_file(Some(dir.path())).unwrap();
        let first =
            std::fs::read_to_string(dir.path().join(".opencode/commands/agent-doc.md")).unwrap();

        super::install_opencode_command_file(Some(dir.path())).unwrap();
        let second =
            std::fs::read_to_string(dir.path().join(".opencode/commands/agent-doc.md")).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn install_env_artifacts_creates_opencode_command() {
        let dir = tempfile::tempdir().unwrap();

        super::install_env_artifacts(Environment::OpenCode, Some(dir.path())).unwrap();

        assert!(dir.path().join(".opencode/commands/agent-doc.md").exists());
    }

    #[test]
    fn claude_content_keeps_slash_invocation() {
        let content = super::content_for_env(Environment::ClaudeCode);

        assert!(content.contains("/agent-doc <FILE>"));
        assert!(content.contains("TRIGGER: user invokes /agent-doc <file>"));
        assert!(content.contains("follow the Claude update procedure"));
        assert!(content.contains("## Claude queue continuation"));
        assert!(content.contains("runbooks/queue-auto-loop.md"));
        assert!(content.contains("runbooks/session-cycle.md"));
    }

    #[test]
    fn generic_content_handles_stale_duplicate_instructions() {
        let content = super::content_for_env(Environment::Generic);

        assert!(content.contains("Claude Code: `/agent-doc <FILE>`"));
        assert!(content.contains("Codex: `agent-doc <FILE>`"));
        assert!(content.contains("OpenCode: `/agent-doc <FILE>`"));
        assert!(content.contains("active-harness update procedure"));
        assert!(content.contains("runbooks/session-cycle.md"));
    }

    #[test]
    fn generated_harness_content_shares_hot_path_outside_invocation() {
        let claude = super::content_for_env(Environment::ClaudeCode);
        let codex = super::content_for_env(Environment::Codex);
        let opencode = super::content_for_env(Environment::OpenCode);

        let claude_shared = super::remove_markdown_section(&claude, "## Invocation");
        let codex_shared = super::remove_markdown_section(&codex, "## Invocation");
        let opencode_shared = super::remove_markdown_section(&opencode, "## Invocation");
        let claude_shared =
            super::remove_markdown_section(&claude_shared, "## Claude queue continuation");
        let claude_shared = claude_shared.replace(CLAUDE_AUTO_UPDATE_LINE, "<AUTO_UPDATE>");
        let codex_shared = codex_shared.replace(CODEX_AUTO_UPDATE_LINE, "<AUTO_UPDATE>");
        let opencode_shared = opencode_shared.replace(OPENCODE_AUTO_UPDATE_LINE, "<AUTO_UPDATE>");

        assert_eq!(
            claude_shared.replace(CLAUDE_DESCRIPTION, "<DESC>"),
            codex_shared.replace(CODEX_DESCRIPTION, "<DESC>")
        );
        assert_eq!(
            claude_shared.replace(CLAUDE_DESCRIPTION, "<DESC>"),
            opencode_shared.replace(OPENCODE_DESCRIPTION, "<DESC>")
        );
    }

    #[test]
    fn bundled_runbooks_include_harness_invocation() {
        assert!(
            BUNDLED_RUNBOOKS
                .iter()
                .any(|(name, _)| *name == "harness-invocation.md"),
            "harness-invocation.md should be in BUNDLED_RUNBOOKS"
        );
    }

    #[test]
    fn bundled_runbooks_include_dynamic_context() {
        assert!(
            BUNDLED_RUNBOOKS
                .iter()
                .any(|(name, _)| *name == "dynamic-context.md"),
            "dynamic-context.md should be in BUNDLED_RUNBOOKS"
        );
        assert!(
            SKILL_TEMPLATE.contains("dynamic-context.md"),
            "SKILL.md should list dynamic-context in the runbook catalog"
        );
    }

    #[test]
    fn bundled_okf_includes_agent_doc_concepts() {
        assert!(
            BUNDLED_OKF.iter().any(|(name, _)| *name == "index.md"),
            "index.md should be in BUNDLED_OKF"
        );
        assert!(
            BUNDLED_OKF
                .iter()
                .any(|(name, _)| *name == "session-cycle.md"),
            "session-cycle.md should be in BUNDLED_OKF"
        );
        assert!(
            BUNDLED_OKF
                .iter()
                .any(|(name, _)| *name == "instruction-surface.md"),
            "instruction-surface.md should be in BUNDLED_OKF"
        );
        assert!(
            BUNDLED_OKF
                .iter()
                .any(|(name, content)| *name == "dynamic-context.md"
                    && content.contains("Dynamic Context")),
            "dynamic-context.md should be in BUNDLED_OKF"
        );
    }

    #[test]
    fn bundled_runbooks_include_commit_runbook() {
        assert!(
            BUNDLED_RUNBOOKS
                .iter()
                .any(|(name, _)| *name == "commit.md"),
            "commit.md should be in BUNDLED_RUNBOOKS"
        );
    }

    #[test]
    fn bundled_runbooks_include_jb_cache_conflict_runbook() {
        assert!(
            BUNDLED_RUNBOOKS.iter().any(|(name, content)| {
                *name == "jb-cache-conflict.md" && content.contains("## Quiescent CRDT Delivery")
            }),
            "jb-cache-conflict.md and its CRDT convergence contract should be bundled"
        );
        assert!(
            SKILL_TEMPLATE.contains("jb-cache-conflict"),
            "SKILL.md should list jb-cache-conflict in the runbook catalog"
        );
    }

    #[test]
    fn bundled_runbooks_include_command_synonyms_runbook() {
        assert!(
            BUNDLED_RUNBOOKS
                .iter()
                .any(|(name, _)| *name == "command-synonyms.md"),
            "command-synonyms.md should be in BUNDLED_RUNBOOKS"
        );
        assert!(
            BUNDLED_RUNBOOKS
                .iter()
                .any(|(name, _)| *name == "compound-task-steering.md"),
            "compound-task-steering.md should be in BUNDLED_RUNBOOKS"
        );
        assert!(
            BUNDLED_RUNBOOKS
                .iter()
                .any(|(name, _)| *name == "planning-dispatch.md"),
            "planning-dispatch.md should be in BUNDLED_RUNBOOKS"
        );
    }

    #[test]
    fn bundled_runbooks_include_split_spec_files_runbook() {
        assert!(
            BUNDLED_RUNBOOKS
                .iter()
                .any(|(name, _)| *name == "split-spec-files.md"),
            "split-spec-files.md should be in BUNDLED_RUNBOOKS"
        );
    }

    #[test]
    fn bundled_runbooks_include_baseline_drift_runbook() {
        assert!(
            BUNDLED_RUNBOOKS
                .iter()
                .any(|(name, _)| *name == "baseline-drift.md"),
            "baseline-drift.md should be in BUNDLED_RUNBOOKS"
        );
        assert!(
            SKILL_TEMPLATE.contains("baseline-drift"),
            "SKILL.md should list baseline-drift in the runbook catalog"
        );
    }

    #[test]
    fn queue_auto_loop_freeze_guidance_requires_a_fresh_generation() {
        let (_, content) = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "queue-auto-loop.md")
            .expect("queue-auto-loop.md not found");
        let normalized = content.split_whitespace().collect::<Vec<_>>().join(" ");

        assert!(normalized.contains(
            "that command's emitted refill owns failed-continue recovery and offers the stopped row through a fresh claim/generation"
        ));
        assert!(normalized.contains(
            "Never reuse the old generation's `queue start` command for a continuation wrapper"
        ));
        assert!(!normalized.contains(concat!(
            "A continuation wrapper for a frozen",
            " attempt runs `queue start`"
        )));
        assert!(!normalized.contains(concat!(
            "except a harness freeze, which stays the same",
            " attempt until that refresh"
        )));
    }

    #[test]
    fn freeze_contract_docs_reject_old_generation_revival_guidance() {
        let normalize = |text: &str| {
            text.split_whitespace()
                .filter(|token| !matches!(*token, "///" | "//!" | "//" | "\\"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let orchestration = normalize(include_str!("../specs/07-orchestration-commands.md"));
        let summary = normalize(include_str!("../SPEC.md"));
        let claims = normalize(include_str!("../agent-doc-queue/src/queue_claim.rs"));
        let pool = normalize(include_str!("../agent-doc-queue/src/subagent_pool.rs"));
        let preflight = normalize(include_str!("../agent-doc-preflight-io/src/lib.rs"));
        let cli = normalize(include_str!("main.rs"));

        assert!(orchestration.contains(
            "the public `queue freeze` command synchronously runs failed-continue recovery and directs a fresh claim/generation"
        ));
        assert!(summary.contains(
            "a recorded harness stop is synchronously failed-continued and offered through a fresh claim/generation"
        ));
        assert!(claims.contains(
            "Same-generation `start` / refresh and late-report support are pre-refill ledger operations"
        ));
        assert!(
            pool.contains(
                "follow the fresh claim / brief / start commands when the item is offered"
            )
        );
        assert!(preflight.contains("That command's emitted refill owns failed-continue recovery"));
        assert!(
            cli.contains(
                "the public `queue freeze` command immediately directs a fresh generation"
            )
        );

        for (surface, text) in [
            ("orchestration", &orchestration),
            ("summary", &summary),
            ("claims", &claims),
            ("pool", &pool),
            ("preflight", &preflight),
            ("cli", &cli),
        ] {
            for stale in [
                concat!(
                    "including one frozen by `queue freeze` whose worker",
                    " later resumes"
                ),
                concat!(
                    "Freezing frees the slot but keeps the claim, generation,",
                    " and worker binding"
                ),
                concat!(
                    "including after a harness freeze whose worker resumes",
                    " through its transcript"
                ),
                concat!(
                    "A later report from the old worker remains accepted;",
                    " `queue start` rebinds"
                ),
                concat!(
                    "revives a transcript resume, including after",
                    " the claim TTL"
                ),
            ] {
                assert!(
                    !text.contains(stale),
                    "stale freeze guidance in {surface}: {stale}"
                );
            }
        }
    }

    #[test]
    fn harness_invocation_runbook_content() {
        let (_, content) = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "harness-invocation.md")
            .expect("harness-invocation.md not found");
        assert!(content.contains("## Directive Semantics"));
        assert!(content.contains(
            "Imperative user edits inside an `agent-doc` session document are executable directives"
        ));
        assert!(content.contains("Do **not** emit status-only progress prose while doing neither"));
        assert!(content.contains("## Manual Repair Default"));
        assert!(content.contains("For **Claude Code**, **Codex**, and **OpenCode**"));
        assert!(content.contains("Claude Code"));
        assert!(content.contains("Codex"));
        assert!(content.contains("OpenCode"));
        assert!(content.contains("Harness Detection"));
        assert!(content.contains("Response Header Attribution"));
        assert!(content.contains("Do **not** type `/agent-doc`"));
        assert!(content.contains("agent-doc <FILE>"));
        assert!(content.contains("bare `agent-doc write`"));
        // `#timestampresponseheader`: the timestamped example, plus the two
        // harness-label counter-examples this runbook shows as WRONG.
        assert!(content.contains("### Re: topic — opus-5 · 2026-09-11T23:45-04:00"));
        assert!(content.contains("YYYY-MM-DDTHH:MM"));
        assert!(content.contains("exactly one** spaced em dash"));
        assert!(content.contains("### Re: topic — codex"));
        assert!(content.contains("### Re: topic — claude"));
        assert!(content.contains("Manual repair / missed patchback"));
        assert!(content.contains("agent-doc write --commit <FILE>"));
        assert!(content.contains("agent-doc session-check <FILE>"));
        assert!(
            content.contains(
                "Do not patch the document early and then keep working for the same turn"
            )
        );
        assert!(
            content.contains("the manual repo commit must exclude the active session document")
        );
        assert!(content.contains("Resolve the intended non-session path set first"));
        assert!(content.contains("stop immediately on any stage failure"));
        assert!(content.contains("verify the staged diff still matches the intended set"));
        assert!(content.contains(".codex/hooks.json"));
        assert!(content.contains("UserPromptSubmit"));
        assert!(content.contains("agent-doc hook codex-stop"));
    }

    #[test]
    fn harness_invocation_runbook_opencode_section_requires_session_check() {
        let (_, content) = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "harness-invocation.md")
            .expect("harness-invocation.md not found");

        let opencode_start = content
            .find("## OpenCode")
            .expect("## OpenCode section not found");
        let next_section = content[opencode_start + 1..]
            .find("\n## ")
            .map(|i| opencode_start + 1 + i)
            .unwrap_or(content.len());
        let opencode_section = &content[opencode_start..next_section];

        assert!(
            opencode_section.contains("agent-doc session-check"),
            "OpenCode section must require session-check after finalize: {opencode_section}"
        );
        assert!(
            opencode_section.contains("Fail closed"),
            "OpenCode section must include fail-closed guard: {opencode_section}"
        );
        assert!(
            opencode_section.contains("response text visible in the console but absent"),
            "OpenCode section must name the CLI-only-output anti-pattern: {opencode_section}"
        );
    }

    #[test]
    fn commit_runbook_content() {
        let (_, content) = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "commit.md")
            .expect("commit.md not found");
        assert!(content.contains(
            "Every appended `agent-doc` session response is one complete, validated write+commit"
        ));
        assert!(content.contains("agent-doc respond <FILE>"));
        assert!(content.contains("agent-doc write --commit <FILE>"));
        assert!(content.contains("bare `agent-doc write`"));
        assert!(content.contains("keep the active session document out of that manual git commit"));
        assert!(content.contains("Resolve the exact intended non-session path set first"));
        assert!(content.contains("verify `git diff --cached --name-only`"));
        assert!(content.contains(
            "Do **not** continue to `git commit` after a narrowed `git add` / stage failure"
        ));
        assert!(content.contains(
            "Do **not** stage the active session document into an ordinary repo `git commit`"
        ));
    }

    #[test]
    fn compound_task_runbook_defers_session_doc_commit_until_finalize() {
        let (_, content) = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "compound-task-steering.md")
            .expect("compound-task-steering.md not found");
        assert!(content.contains(
            "run `agent-doc finalize` / `write --commit` so the session document gets its own binary-owned closeout commit"
        ));
        assert!(content.contains(
            "validate and commit only the intended non-session repo files, finalize the session document, then push"
        ));
        assert!(content.contains("stop on any stage failure"));
    }

    #[test]
    fn compact_exchange_runbook_content_uses_binary_owned_closeout() {
        let (_, content) = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "compact-exchange.md")
            .expect("compact-exchange.md not found");
        assert!(content.contains("agent-doc compact <FILE> --component exchange --commit"));
        assert!(content.contains("binary-owned continuation"));
        assert!(content.contains("VCS refresh signal"));
        assert!(content.contains("agent:backlog"));
        assert!(content.contains("agent:run"));
        assert!(content.contains("agent:icebox"));
        assert!(content.contains("frontmatter `macros`"));
    }

    #[test]
    fn pending_ops_runbook_content_contains_backlog_capture_rules() {
        let (_, content) = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "pending-ops.md")
            .expect("pending-ops.md not found");
        assert!(content.contains("beginning of the backlog"));
        assert!(content.contains("[recommended]"));
        assert!(content.contains("preserve the order you presented them in"));
        assert!(content.contains("follow-on step from an ordered batch"));
        assert!(content.contains("--backlog-reorder gkke,9pw9,step3"));
        assert!(content.contains("Existing `do #id` work that completed this cycle"));
        assert!(content.contains("--done <id>"));
    }

    #[test]
    fn pending_ops_runbook_content_contains_custom_id_docs() {
        let (_, content) = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "pending-ops.md")
            .expect("pending-ops.md not found");
        assert!(content.contains("id=<custom>"));
        assert!(content.contains("id=#spec1"));
        assert!(content.contains("ASCII alphanumeric"));
    }

    #[test]
    fn pending_ops_runbook_content_covers_plan_backed_items() {
        let (_, content) = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "pending-ops.md")
            .expect("pending-ops.md not found");
        assert!(content.contains("create the plan file"));
        assert!(content.contains("include that exact plan"));
        assert!(content.contains("file path in the item text"));
        assert!(content.contains("plan-spec2-rollout.md"));
        assert!(content.contains("one flush-left backlog item per"));
        assert!(content.contains("queue entries and closeouts should target"));
    }

    #[test]
    fn command_synonyms_runbook_content_covers_orchestrate_modes() {
        let (_, content) = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "command-synonyms.md")
            .expect("command-synonyms.md not found");
        assert!(content.contains("agent-doc orchestrate <FILE> --mode sequential"));
        assert!(content.contains("agent-doc orchestrate <FILE> --mode parallel"));
        assert!(content.contains("agent-doc orchestrate <FILE> --mode dag"));
        assert!(content.contains("Run these in order"));
        assert!(content.contains("fan out"));
        assert!(content.contains("after X do Y"));
        assert!(content.contains("default to `--mode sequential`"));
    }

    #[test]
    fn compound_task_steering_runbook_covers_explicit_normalization() {
        let (_, content) = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "compound-task-steering.md")
            .expect("compound-task-steering.md not found");
        assert!(content.contains("do #ntoc. Add to today's news. commit + push"));
        assert!(content.contains("agent-doc orchestrate <FILE> --mode sequential"));
        assert!(content.contains("Do not invent binary-owned prose grammar"));
        assert!(content.contains("commit + push"));
        assert!(content.contains("Preserve it. Do not rewrite explicit orchestration"));
    }

    #[test]
    fn planning_dispatch_runbook_content_covers_plan_contract() {
        let (_, content) = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "planning-dispatch.md")
            .expect("planning-dispatch.md not found");
        assert!(content.contains("agent-doc plan <FILE>"));
        assert!(content.contains("prompt_targets"));
        assert!(content.contains("repo_actions"));
        assert!(content.contains("required_commands"));
        assert!(content.contains("pending_mutations"));
        assert!(content.contains("handoff"));
        assert!(content.contains("blockers"));
        assert!(content.contains("handoff=orchestrate"));
        assert!(content.contains("child-role capability block"));
        assert!(content.contains("main session performs"));
    }

    #[test]
    fn install_overwrites_outdated() {
        let dir = tempfile::tempdir().unwrap();

        let path = expected_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "old content").unwrap();

        install_test(Some(dir.path())).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, content_for_env(Environment::ClaudeCode));
    }

    #[test]
    fn installed_harness_skill_content_shares_completion_boundary_text() {
        let dir = tempfile::tempdir().unwrap();

        super::install_skill_for_env(Environment::ClaudeCode, Some(dir.path())).unwrap();
        super::install_skill_for_env(Environment::OpenCode, Some(dir.path())).unwrap();
        super::install_skill_for_env(Environment::Codex, Some(dir.path())).unwrap();

        let claude =
            std::fs::read_to_string(dir.path().join(".claude/skills/agent-doc/SKILL.md")).unwrap();
        let opencode =
            std::fs::read_to_string(dir.path().join(".opencode/skills/agent-doc/SKILL.md"))
                .unwrap();
        let codex =
            std::fs::read_to_string(dir.path().join(".codex/skills/agent-doc/SKILL.md")).unwrap();
        let persist_closeout = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "persist-closeout.md")
            .unwrap()
            .1;
        let manual_job_packets = BUNDLED_RUNBOOKS
            .iter()
            .find(|(name, _)| *name == "manual-job-packets.md")
            .unwrap()
            .1;
        let session_cycle = bundled_runbook("session-cycle.md");

        for content in [&claude, &codex, &opencode] {
            assert!(content.contains("This file is a routing table"));
            assert!(content.contains("runbooks/session-cycle.md"));
            assert!(content.contains("runbooks/persist-closeout.md"));
            assert!(content.len() <= 5_500);
        }
        assert!(session_cycle.contains("agent-doc respond <FILE>"));
        assert!(session_cycle.contains("agent-doc write --commit <FILE>"));
        assert!(session_cycle.contains("agent-doc session-check <FILE>"));
        assert!(session_cycle.contains("Imperative edits are executable directives"));
        assert!(session_cycle.contains("never the harness label (`codex`, `claude`)"));
        assert!(session_cycle.contains("#managedlistcompletionintent"));
        assert!(
            session_cycle
                .contains("incomplete Managed List Item is a durable completion objective")
        );
        assert!(session_cycle.contains(
            "the exact missing condition, who or what must satisfy it, and the next action"
        ));
        assert!(persist_closeout.contains("Agent harnesses own tiered verification"));
        assert!(persist_closeout.contains("make check-fast"));
        assert!(persist_closeout.contains("exactly one\nauthoritative `make check`"));
        assert!(persist_closeout.contains("repository-bytes/toolchain fingerprint"));
        assert!(persist_closeout.contains("Do not rely on a pre-commit hook"));
        assert!(persist_closeout.contains("Capture two independent proofs"));
        assert!(persist_closeout.contains("deliberately failing run"));
        assert!(session_cycle.contains("#effectbeforecloseout"));
        assert!(session_cycle.contains("authorized current-item or returned-subagent outward"));
        assert!(persist_closeout.contains("Do not run the final `session-check`"));
        assert!(persist_closeout.contains("auto-clear `END THIS TURN`"));
        assert!(manual_job_packets.contains("target runner's native"));
        assert!(manual_job_packets.contains("generic cross-runner"));
        assert!(manual_job_packets.contains("grep is not acceptable verification"));
        assert!(claude.contains("## Claude queue continuation"));
        assert!(codex.contains("follow the Codex update procedure"));
    }
}
