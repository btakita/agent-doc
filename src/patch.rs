//! # Module: patch
//!
//! ## Spec
//! - Replaces content in a named `<!-- agent:name -->` component within a markdown document by default.
//! - An optional opener `id=` selector targets the matching occurrence when a component name repeats;
//!   omitting it preserves the legacy first-occurrence behavior.
//! - `--mode append|prepend` is an explicit override for callers that intentionally want cumulative mutation.
//! - Component config still contributes `timestamp`, `max_entries`, `pre_patch`, and `post_patch`, but the
//!   component's configured `patch=` mode no longer changes `agent-doc patch` default behavior.
//! - `append` mode concatenates new content after existing; `prepend` inserts new content before existing.
//! - Optional `timestamp: true` in component config prefixes each entry with an ISO-8601 UTC timestamp.
//! - Optional `max_entries` in component config trims to the last N non-empty lines after append/prepend.
//! - `pre_patch` shell hook: content piped to stdin, transformed stdout replaces the replacement string before writing. Receives `COMPONENT` and `FILE` env vars.
//! - `post_patch` shell hook: fire-and-forget after write, receives same env vars. Non-zero exit is logged as a warning only.
//! - After patching, the document is written through document authority and the typed ledger baseline is checkpointed.
//! - The write is compared with the text it was derived from. When another writer changed the document
//!   in between, the same entry is placed in the new document. The patch stops with an error and writes
//!   nothing when that would discard component text it had not read: any change of the component in
//!   `replace` mode, or an unread line dropped by `max_entries` (`#q-05743df60840`).
//! - `run` reads replacement content from the `content` argument or stdin when `None`.
//! - The component name is matched by its canonical projection
//!   ([`element::canonical_component_name`]), so every public spelling of one
//!   component selects it: `run`, `queue`, and `loop` all select an
//!   `<!-- agent:run ... -->` / `agent:queue` / `agent:loop` block, and
//!   `open-items` selects `agent:active` (`#patchruncomponent`). Combined with
//!   `--id`, this is how one queue in a multi-queue document is replaced whole;
//!   a single row or note inside a queue is edited with `agent-doc queue edit`.
//! - A non-empty replacement is newline-terminated before the component close marker, including
//!   after append/prepend composition and hook transformation.
//! - If the requested component has exactly one `<-- agent:name ... -->` opener (missing only the
//!   comment `!`), no valid opener, and a matching closer, `patch` repairs that unambiguous typo
//!   before replacing the component. Other structural corruption still fails closed.
//!
//! ## Agentic Contracts
//! - `run(file, component_name, mode, content)` preserves the first-occurrence behavior.
//! - `run_with_id(file, component_name, component_id, mode, content)` selects an occurrence by opener `id=` when provided.
//! - Both entry points return `Err` if the file is missing, the selected component is not found, or any hook fails.
//! - The typed baseline is always updated after a successful patch; no filesystem document sidecar is emitted.
//! - `pre_patch` hook failure (non-zero exit) aborts the patch and returns `Err`; no partial write occurs.
//! - Stdin, the `pre_patch` hook and the timestamp are evaluated once per command, however often the write is retried.
//! - `post_patch` hook failure never aborts the patch; stderr warning only.
//! - `trim_entries(content, max)` trims to the last `max` non-empty lines; returns content unchanged when under the limit.
//!
//! ## Evals
//! - replace_component: existing component + new content → old content replaced, surroundings preserved
//! - preserve_surrounding: content before and after component → unchanged after patch
//! - component_not_found: component name absent from doc → Err containing "not found"
//! - run_alias_selects_queue_by_id: `patch FILE run --id main` on `<!-- agent:run id="main" -->` → that queue replaced, sibling queue untouched
//! - file_not_found: missing file path → Err containing "file not found"
//! - snapshot_updated_after_patch: after replace → snapshot file contains new content, not old
//! - append_mode_requires_explicit_override: append-mode component + bare patch → old content replaced
//! - explicit_append_mode: `--mode append` + second patch → both entries present in document
//! - explicit_prepend_mode: `--mode prepend` + new entry → new entry appears before existing
//! - replacement_without_trailing_newline: a one-line CLI argument remains structurally valid
//! - trim_entries_limits: 5-line content trimmed to 3 → oldest 2 lines removed
//! - pre_patch_hook_transforms: `pre_patch = "tr a-z A-Z"` → content uppercased before write
//! - post_patch_hook_runs: `post_patch = "touch <file>"` → marker file created after write

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::process::Command;

use agent_doc_element::element;

use crate::PatchMode;
use agent_doc_frontmatter::project_config::ComponentConfig;
use agent_doc_project_config_io as project_config_io;
use agent_doc_run_context_io::{AgentDocContextExt, CycleContext};

fn load_configs_with_context(
    file: &Path,
    rc: Option<&CycleContext>,
) -> Result<HashMap<String, ComponentConfig>> {
    if let Some(rc) = rc {
        return Ok(rc
            .project_config()
            .components
            .iter()
            .map(|(name, cfg)| (name.clone(), cfg.clone()))
            .collect());
    }
    let start = file.parent().unwrap_or(file);
    let mut current = start;
    loop {
        let candidate = current.join(".agent-doc").join("config.toml");
        if candidate.exists() {
            let cfg = project_config_io::load_project_from(&candidate);
            return Ok(cfg.components.into_iter().collect());
        }
        match current.parent() {
            Some(p) if p != current => current = p,
            _ => break,
        }
    }
    // Fall back to CWD-based resolution
    let proj_cfg = project_config_io::load_project();
    Ok(proj_cfg.components.into_iter().collect())
}

/// Patch a named component.
///
/// If `content` is None, reads replacement content from stdin.
/// Applies timestamp/max-entry hooks plus an explicit mode override.
pub fn run(
    file: &Path,
    component_name: &str,
    mode: PatchMode,
    content: Option<&str>,
) -> Result<()> {
    run_with_id(file, component_name, None, mode, content)
}

/// Patch a named component, optionally selecting an occurrence by its opener `id=` attribute.
pub fn run_with_id(
    file: &Path,
    component_name: &str,
    component_id: Option<&str>,
    mode: PatchMode,
    content: Option<&str>,
) -> Result<()> {
    if !file.exists() {
        bail!("file not found: {}", file.display());
    }
    let rc = agent_doc_run_context_io::cycle_context(file.to_path_buf());
    let configs = load_configs_with_context(file, Some(&rc)).unwrap_or_default();

    // Content, hook output and timestamp are read once, on the first attempt.
    // A later attempt (`#q-05743df60840`) only places the same entry again.
    let mut first: Option<FirstAttempt> = None;
    let mut repaired_opener = false;
    let baseline =
        crate::compared_rewrite::rewrite(file, "patch", "patch_command_document", |current| {
            let (doc, components, repaired) = parse_components(file, current, component_name)?;
            repaired_opener = repaired;
            let comp = select_component(file, &components, component_name, component_id)?;
            let existing = comp.content(&doc);
            if first.is_none() {
                first = Some(FirstAttempt::read(
                    file,
                    component_name,
                    component_config(&configs, component_name, &comp.name).cloned(),
                    existing,
                    content,
                )?);
            }
            let first = first.as_ref().expect("read above");
            let body = first.component_body(file, component_name, &mode, existing)?;
            Ok(Some(comp.replace_content(&doc, &body)))
        })?
        .context("patch derived no document")?;

    if repaired_opener {
        eprintln!(
            "Repaired malformed opener for component '{}' in {}",
            component_name,
            file.display()
        );
    }

    agent_doc_snapshot_io::checkpoint_document_baseline(
        file,
        &baseline,
        agent_doc_ops_log_io::log_op,
    )
    .with_context(|| format!("failed to checkpoint baseline for {}", file.display()))?;

    // Run post_patch hook (fire-and-forget)
    if let Some(script) = first
        .as_ref()
        .and_then(|first| first.config.as_ref())
        .and_then(|config| config.post_patch.as_ref())
    {
        run_post_hook(script, component_name, file);
    }

    let mode_name = match mode {
        PatchMode::Replace => "replace",
        PatchMode::Append => "append",
        PatchMode::Prepend => "prepend",
    };
    if let Some(id) = component_id {
        eprintln!(
            "Patched component '{}' with id '{}' in {} (mode: {})",
            component_name,
            id,
            file.display(),
            mode_name
        );
    } else {
        eprintln!(
            "Patched component '{}' in {} (mode: {})",
            component_name,
            file.display(),
            mode_name
        );
    }
    Ok(())
}

/// What the first attempt of one patch read, fixed for any later attempt.
struct FirstAttempt {
    config: Option<ComponentConfig>,
    /// The component body when the command first read the document.
    existing: String,
    /// The replacement or added entry, after the `pre_patch` hook and timestamp.
    entry: String,
}

impl FirstAttempt {
    fn read(
        file: &Path,
        component_name: &str,
        config: Option<ComponentConfig>,
        existing: &str,
        content: Option<&str>,
    ) -> Result<Self> {
        let mut entry = match content {
            Some(text) => text.to_string(),
            None => {
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .context("failed to read from stdin")?;
                buf
            }
        };
        // Run pre_patch hook (transforms content)
        if let Some(script) = config.as_ref().and_then(|c| c.pre_patch.as_ref()) {
            entry = run_pre_hook(script, component_name, file, &entry)?;
        }
        if config.as_ref().is_some_and(|c| c.timestamp) {
            entry = format!("[{}] {}", iso_now(), entry);
        }
        Ok(Self {
            config,
            existing: existing.to_string(),
            entry,
        })
    }

    /// The component body this patch makes of `existing`, the body the current
    /// attempt read. Refuses to discard text the first attempt did not read:
    /// the caller chose the content without seeing it.
    fn component_body(
        &self,
        file: &Path,
        component_name: &str,
        mode: &PatchMode,
        existing: &str,
    ) -> Result<String> {
        let max_entries = self.config.as_ref().map_or(0, |c| c.max_entries);
        let body = match mode {
            PatchMode::Replace => self.entry.clone(),
            PatchMode::Append => trim_entries(&format!("{existing}{}", self.entry), max_entries),
            PatchMode::Prepend => trim_entries(&format!("{}{existing}", self.entry), max_entries),
        };
        let body = terminate_component_content(body);
        anyhow::ensure!(
            existing == self.existing
                || existing == body
                || (!matches!(mode, PatchMode::Replace)
                    && !self.discards_unread_line(existing, &body)),
            "another writer changed component '{component_name}' in {} while this command ran, and patching it now would discard text it had not read. Nothing was written; check the document, then run the command again if it is still right (#q-05743df60840)",
            file.display()
        );
        Ok(body)
    }

    /// Whether `body` lacks a line of `existing` that the first attempt did not
    /// read. Only `max_entries` trimming drops lines when adding an entry.
    fn discards_unread_line(&self, existing: &str, body: &str) -> bool {
        existing
            .lines()
            .filter(|line| !line.is_empty())
            .any(|line| {
                !body.lines().any(|kept| kept == line)
                    && !self.existing.lines().any(|read| read == line)
            })
    }
}

/// Parse `current`, repairing one malformed opener of the requested component.
/// Returns the text that was parsed and whether it was repaired.
fn parse_components(
    file: &Path,
    current: &str,
    component_name: &str,
) -> Result<(String, Vec<element::Component>, bool)> {
    let original_error = match element::parse(current) {
        Ok(components) => return Ok((current.to_string(), components, false)),
        Err(error) => error,
    };
    let Some(repaired) = repair_missing_bang_open_marker(current, component_name) else {
        return Err(original_error)
            .with_context(|| format!("failed to parse components in {}", file.display()));
    };
    let components = element::parse(&repaired).with_context(|| {
        format!(
            "failed to parse components in {} after repairing malformed '{}' opener",
            file.display(),
            component_name
        )
    })?;
    Ok((repaired, components, true))
}

/// `#patchruncomponent`: the parser projects the public `agent:run`,
/// `agent:queue`, and `agent:loop` spellings (and legacy `open-items`) onto
/// one internal name, so match the requested name the same way. Otherwise
/// `patch FILE run --id main` misses the `<!-- agent:run id="main" -->` the
/// document plainly carries.
fn select_component<'a>(
    file: &Path,
    components: &'a [element::Component],
    component_name: &str,
    component_id: Option<&str>,
) -> Result<&'a element::Component> {
    let wanted = element::canonical_component_name(component_name);
    components
        .iter()
        .find(|c| {
            element::canonical_component_name(&c.name) == wanted
                && component_id.is_none_or(|id| c.attrs.get("id").map(String::as_str) == Some(id))
        })
        .ok_or_else(|| {
            if let Some(id) = component_id {
                anyhow::anyhow!(
                    "component '{}' with id '{}' not found in {}",
                    component_name,
                    id,
                    file.display()
                )
            } else {
                anyhow::anyhow!(
                    "component '{}' not found in {}",
                    component_name,
                    file.display()
                )
            }
        })
}

fn component_config<'a>(
    configs: &'a HashMap<String, ComponentConfig>,
    requested: &str,
    parsed: &str,
) -> Option<&'a ComponentConfig> {
    configs
        .get(requested)
        .or_else(|| configs.get(element::canonical_component_name(requested)))
        .or_else(|| configs.get(parsed))
}

fn terminate_component_content(mut content: String) -> String {
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content
}

fn repair_missing_bang_open_marker(doc: &str, component_name: &str) -> Option<String> {
    let malformed = format!("<-- agent:{component_name}");
    let valid = format!("<!-- agent:{component_name}");
    let closing = format!("<!-- /agent:{component_name} -->");

    if doc.matches(&malformed).count() != 1
        || doc.contains(&valid)
        || doc.matches(&closing).count() != 1
    {
        return None;
    }

    Some(doc.replacen(&malformed, &valid, 1))
}

/// Run a pre_patch hook. Passes content on stdin, returns transformed content from stdout.
fn run_pre_hook(script: &str, component_name: &str, file: &Path, content: &str) -> Result<String> {
    let mut child = Command::new("sh")
        .args(["-c", script])
        .env("COMPONENT", component_name)
        .env("FILE", file.to_string_lossy().as_ref())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .with_context(|| format!("failed to run pre_patch hook: {}", script))?;

    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin.write_all(content.as_bytes())?;
    }

    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "pre_patch hook failed (exit {}): {}",
            output.status.code().unwrap_or(-1),
            script
        );
    }
    String::from_utf8(output.stdout).context("pre_patch hook produced invalid UTF-8")
}

/// Run a post_patch hook (fire-and-forget).
fn run_post_hook(script: &str, component_name: &str, file: &Path) {
    let result = Command::new("sh")
        .args(["-c", script])
        .env("COMPONENT", component_name)
        .env("FILE", file.to_string_lossy().as_ref())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status();
    if let Err(e) = result {
        eprintln!("Warning: post_patch hook failed: {}", e);
    }
}

/// Trim to the last `max` non-empty lines; `0` keeps everything.
fn trim_entries(content: &str, max: usize) -> String {
    if max == 0 {
        return content.to_string();
    }
    let lines: Vec<&str> = content.lines().filter(|l| !l.is_empty()).collect();
    if lines.len() <= max {
        return content.to_string();
    }
    let trimmed: Vec<&str> = lines[lines.len() - max..].to_vec();
    let mut result = trimmed.join("\n");
    if content.ends_with('\n') {
        result.push('\n');
    }
    result
}

/// Simple UTC timestamp.
fn iso_now() -> String {
    let output = Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output();
    match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Err(_) => "unknown".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Create a project root without the retired content-bearing snapshot dir.
    fn setup_project() -> TempDir {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        dir
    }

    fn write_doc(dir: &Path, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    fn write_config(dir: &Path, content: &str) {
        // Config lives at .agent-doc/config.toml with [components] section
        let config_path = dir.join(".agent-doc").join("config.toml");
        std::fs::write(config_path, content).unwrap();
    }

    #[test]
    fn replace_component() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "# Dashboard\n\n<!-- agent:status -->\nold content\n<!-- /agent:status -->\n\nFooter\n",
        );

        run(&doc, "status", PatchMode::Replace, Some("new content\n")).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("new content"));
        assert!(!result.contains("old content"));
        assert!(result.contains("<!-- agent:status -->"));
        assert!(result.contains("<!-- /agent:status -->"));
        assert!(result.contains("Footer"));
    }

    #[test]
    fn id_selector_patches_matching_component_occurrence() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:queue id=main -->\n- main\n<!-- /agent:queue -->\n\n<!-- agent:queue id=issues -->\n- issue\n<!-- /agent:queue -->\n",
        );

        run_with_id(
            &doc,
            "queue",
            Some("issues"),
            PatchMode::Replace,
            Some("- restored watcher\n"),
        )
        .unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("<!-- agent:queue id=main -->\n- main\n"));
        assert!(result.contains("<!-- agent:queue id=issues -->\n- restored watcher\n"));
        assert!(!result.contains("- issue\n"));
    }

    #[test]
    fn omitted_id_selector_preserves_first_occurrence_behavior() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:queue id=main -->\n- main\n<!-- /agent:queue -->\n\n<!-- agent:queue id=issues -->\n- issue\n<!-- /agent:queue -->\n",
        );

        run(&doc, "queue", PatchMode::Replace, Some("- replacement\n")).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("<!-- agent:queue id=main -->\n- replacement\n"));
        assert!(result.contains("<!-- agent:queue id=issues -->\n- issue\n"));
    }

    #[test]
    fn missing_id_selector_reports_the_requested_id() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:queue id=main -->\n- main\n<!-- /agent:queue -->\n",
        );

        let error = run_with_id(
            &doc,
            "queue",
            Some("issues"),
            PatchMode::Replace,
            Some("- replacement\n"),
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("component 'queue' with id 'issues' not found")
        );
    }

    #[test]
    fn replacement_without_trailing_newline_preserves_component_structure() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:queue -->\n- do truncated\n<!-- /agent:queue -->\n",
        );

        run(
            &doc,
            "queue",
            PatchMode::Replace,
            Some("- do complete prompt"),
        )
        .unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("- do complete prompt\n<!-- /agent:queue -->"));
        assert_eq!(
            agent_doc_element::element::structural_corruption_reason(&result),
            None
        );
    }

    #[test]
    fn patch_repairs_single_missing_bang_open_marker_for_target_component() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<-- agent:queue go -->\n- duplicated partial prompt\n<!-- /agent:queue -->\n",
        );

        run(&doc, "queue", PatchMode::Replace, Some("")).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result, "<!-- agent:queue go -->\n<!-- /agent:queue -->\n");
        assert_eq!(element::structural_corruption_reason(&result), None);
    }

    #[test]
    fn patch_does_not_guess_when_missing_bang_repair_is_ambiguous() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<-- agent:queue -->\nfirst\n<-- agent:queue -->\nsecond\n<!-- /agent:queue -->\n",
        );

        let error = run(&doc, "queue", PatchMode::Replace, Some("")).unwrap_err();
        assert!(error.to_string().contains("failed to parse components"));
    }

    #[test]
    fn preserve_surrounding() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "BEFORE\n<!-- agent:x -->\nreplace me\n<!-- /agent:x -->\nAFTER\n",
        );

        run(&doc, "x", PatchMode::Replace, Some("replaced\n")).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.starts_with("BEFORE\n"));
        assert!(result.ends_with("AFTER\n"));
        assert!(result.contains("replaced"));
    }

    /// `#patchruncomponent` (agent-doc-bugs.md, 2026-11-25): `agent-doc patch
    /// FILE run --id main` refused `<!-- agent:run id="main" ... -->` with
    /// "component 'run' with id 'main' not found", because the parser projects
    /// `agent:run` onto the internal `queue` name. Every public spelling now
    /// selects the same block, and the sibling queue stays byte-identical.
    #[test]
    fn run_alias_selects_queue_by_id() {
        let dir = setup_project();
        let original = concat!(
            "## Queue: Main <!-- agent:run id=\"main\" subagents -->\n",
            "- old main row\n",
            "<!-- /agent:run -->\n\n",
            "<!-- agent:loop id=\"issues\" interval=1h -->\n",
            "- issues row\n",
            "<!-- /agent:loop -->\n",
        );
        let doc = write_doc(dir.path(), "test.md", original);

        run_with_id(
            &doc,
            "run",
            Some("main"),
            PatchMode::Replace,
            Some("- new main row\n"),
        )
        .unwrap();
        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(
            result,
            original.replace("- old main row", "- new main row"),
            "only the selected agent:run body changes"
        );

        for alias in ["queue", "loop"] {
            run_with_id(
                &doc,
                alias,
                Some("issues"),
                PatchMode::Replace,
                Some(&format!("- issues via {alias}\n")),
            )
            .unwrap();
            let result = std::fs::read_to_string(&doc).unwrap();
            assert!(
                result.contains(&format!("- issues via {alias}\n")),
                "{result}"
            );
            assert!(result.contains("- new main row\n"), "{result}");
            assert!(result.contains("<!-- agent:loop id=\"issues\" interval=1h -->"));
        }

        let error = run_with_id(&doc, "run", Some("missing"), PatchMode::Replace, Some("x"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("component 'run' with id 'missing' not found"),
            "{error}"
        );
    }

    #[test]
    fn component_not_found_error() {
        let dir = setup_project();
        let doc = write_doc(dir.path(), "test.md", "# No components\n");

        let err = run(&doc, "missing", PatchMode::Replace, Some("x")).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn file_not_found_error() {
        let err = run(
            Path::new("/nonexistent/file.md"),
            "s",
            PatchMode::Replace,
            Some("x"),
        )
        .unwrap_err();
        assert!(err.to_string().contains("file not found"));
    }

    #[test]
    fn patch_checkpoints_typed_baseline_without_filesystem_projection() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:s -->\nold\n<!-- /agent:s -->\n",
        );

        run(&doc, "s", PatchMode::Replace, Some("new\n")).unwrap();

        let baseline = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .expect("typed baseline");
        assert!(baseline.contains("new"));
        assert!(!baseline.contains("old"));
        assert!(
            !dir.path().join(".agent-doc/snapshots").exists(),
            "patch must not emit a content-bearing sidecar"
        );
    }

    #[test]
    fn append_mode_requires_explicit_override() {
        let dir = setup_project();
        write_config(dir.path(), "[components.log]\npatch = \"append\"\n");

        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:log -->\nentry1\n<!-- /agent:log -->\n",
        );

        run(&doc, "log", PatchMode::Replace, Some("entry2\n")).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("entry2"));
        assert!(!result.contains("entry1"));
    }

    #[test]
    fn explicit_append_mode() {
        let dir = setup_project();
        write_config(dir.path(), "[components.log]\npatch = \"append\"\n");

        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:log -->\nentry1\n<!-- /agent:log -->\n",
        );

        run(&doc, "log", PatchMode::Append, Some("entry2\n")).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("entry1"));
        assert!(result.contains("entry2"));
    }

    #[test]
    fn explicit_prepend_mode() {
        let dir = setup_project();
        write_config(dir.path(), "[components.log]\npatch = \"prepend\"\n");

        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:log -->\nold\n<!-- /agent:log -->\n",
        );

        run(&doc, "log", PatchMode::Prepend, Some("new\n")).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        let new_pos = result.find("new").unwrap();
        let old_pos = result.find("old").unwrap();
        assert!(new_pos < old_pos);
    }

    #[test]
    fn trim_entries_limits() {
        let content = "line1\nline2\nline3\nline4\nline5\n";
        let trimmed = trim_entries(content, 3);
        assert!(!trimmed.contains("line1"));
        assert!(!trimmed.contains("line2"));
        assert!(trimmed.contains("line3"));
        assert!(trimmed.contains("line4"));
        assert!(trimmed.contains("line5"));
    }

    #[test]
    fn trim_entries_noop_when_under_limit() {
        let content = "line1\nline2\n";
        assert_eq!(trim_entries(content, 5), content);
    }

    #[test]
    fn no_config_defaults_to_replace() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:x -->\nold\n<!-- /agent:x -->\n",
        );

        run(&doc, "x", PatchMode::Replace, Some("new\n")).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("new"));
        assert!(!result.contains("old"));
    }

    #[test]
    fn pre_patch_hook_transforms_content() {
        let dir = setup_project();
        write_config(dir.path(), "[components.x]\npre_patch = \"tr a-z A-Z\"\n");

        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:x -->\nold\n<!-- /agent:x -->\n",
        );

        run(&doc, "x", PatchMode::Replace, Some("hello world\n")).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("HELLO WORLD"));
    }

    #[test]
    fn post_patch_hook_runs() {
        let dir = setup_project();
        let marker = dir.path().join("hook-ran");
        write_config(
            dir.path(),
            &format!(
                "[components.x]\npost_patch = \"touch {}\"\n",
                marker.to_string_lossy()
            ),
        );

        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:x -->\nold\n<!-- /agent:x -->\n",
        );

        run(&doc, "x", PatchMode::Replace, Some("new\n")).unwrap();

        assert!(
            marker.exists(),
            "post_patch hook should have created marker file"
        );
    }
}
