//! # Module: migrate
//!
//! ## Spec
//! - Migrates session documents from deprecated component names and attributes to canonical forms.
//! - Renames `<!-- agent:pending ... -->` to `<!-- agent:backlog ... -->` (open+close tags).
//! - Renames `<!-- agent:pending-done -->` and `<!-- agent:backlog-done -->` to
//!   `<!-- agent:done -->` (open+close tags).
//! - Strips deprecated `patch=`/`mode=` attributes from backlog component tags.
//! - Accepts one or more file paths, or `--all` to scan for session documents under the project root.
//! - `--dry-run` previews changes without writing.
//! - Writes only over the text it read: a file that changed in between stops the run with an error.
//! - Skips files that are already up-to-date (no deprecated markers found).
//! - Updates snapshot after each successful migration.
//!
//! ## Agentic Contracts
//! - `run(files, all, dry_run) -> Result<()>` — public entry point.
//! - Pure text transformation: no agent interaction, no git commits.
//! - Idempotent: running twice on the same file produces identical output.
//!
//! ## Evals
//! - pending_to_backlog: `<!-- agent:pending -->` → `<!-- agent:backlog -->`
//! - pending_close_to_backlog: `<!-- /agent:pending -->` → `<!-- /agent:backlog -->`
//! - pending_done_to_done: `<!-- agent:pending-done -->` → `<!-- agent:done -->`
//! - backlog_done_to_done: `<!-- agent:backlog-done -->` → `<!-- agent:done -->`
//! - strip_patch_attr: `<!-- agent:pending patch=replace -->` → `<!-- agent:backlog -->`
//! - strip_mode_attr: `<!-- agent:backlog mode=append -->` → `<!-- agent:backlog -->`
//! - preserves_other_attrs: `<!-- agent:pending foo=bar patch=replace -->` → `<!-- agent:backlog foo=bar -->`
//! - already_canonical: file with `<!-- agent:backlog -->` → no changes, skip
//! - code_block_immune: markers inside fenced code blocks are not transformed
//! - dry_run_no_write: `--dry-run` reports changes but does not modify files

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use agent_doc_element::element;

pub fn run(files: &[PathBuf], all: bool, dry_run: bool) -> Result<()> {
    let targets = if all {
        discover_session_docs()?
    } else if files.is_empty() {
        anyhow::bail!("no files specified — pass file paths or use --all");
    } else {
        files.to_vec()
    };

    if targets.is_empty() {
        eprintln!("[migrate] no session documents found");
        return Ok(());
    }

    let mut migrated = 0usize;
    let mut skipped = 0usize;

    for file in &targets {
        if !file.exists() {
            eprintln!("[migrate] skipping {} — file not found", file.display());
            skipped += 1;
            continue;
        }

        let content = agent_doc_document_realtime_io::try_resolve_current_document_content(
            file,
            "migrate_command_document",
        )
        .with_context(|| format!("failed to resolve {}", file.display()))?;

        let result = migrate_content(&content);

        if result == content {
            skipped += 1;
            continue;
        }

        if dry_run {
            eprintln!("[migrate] would migrate: {}", file.display());
            migrated += 1;
            continue;
        }

        write_migration(file, &content, &result)?;
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &result,
            agent_doc_ops_log_io::log_op,
        )?;
        eprintln!("[migrate] migrated: {}", file.display());
        migrated += 1;
    }

    eprintln!(
        "[migrate] {} migrated, {} skipped (already canonical)",
        migrated, skipped
    );
    Ok(())
}

/// Write a migration only over the text it was derived from. A document that
/// changed in between is an error and keeps the change (`#q-7c5335b746df`).
fn write_migration(file: &Path, content: &str, result: &str) -> Result<()> {
    agent_doc_document_realtime_io::atomic_write_if_current_through_authority(
        file,
        result,
        content,
        "migrate_command_document",
    )
}

fn migrate_content(content: &str) -> String {
    let code_ranges = compute_code_ranges(content);
    let mut result = String::with_capacity(content.len());
    let mut pos = 0;

    while pos < content.len() {
        if let Some(comment_start) = content[pos..].find("<!--") {
            let abs_start = pos + comment_start;

            // Copy everything before this comment
            result.push_str(&content[pos..abs_start]);

            if let Some(comment_end_rel) = content[abs_start..].find("-->") {
                let abs_end = abs_start + comment_end_rel + 3;
                let comment = &content[abs_start..abs_end];

                if in_code_range(abs_start, &code_ranges) {
                    result.push_str(comment);
                } else {
                    result.push_str(&migrate_comment(comment));
                }

                pos = abs_end;
            } else {
                result.push_str(&content[abs_start..]);
                pos = content.len();
            }
        } else {
            result.push_str(&content[pos..]);
            pos = content.len();
        }
    }

    // Also strip any remaining patch/mode attrs from already-canonical backlog tags,
    // then split legacy gated backlog items into the canonical review component.
    let result = element::strip_backlog_patch_attr(&result);
    migrate_legacy_gated_backlog_items(&result).unwrap_or(result)
}

fn migrate_legacy_gated_backlog_items(content: &str) -> Result<String> {
    let components = element::parse(content).context("failed to parse components")?;
    let Some(backlog) = components
        .iter()
        .find(|c| element::is_backlog_component(&c.name))
    else {
        return Ok(content.to_string());
    };
    let backlog_body = backlog.content(content);
    let (new_backlog, gated_items) = agent_doc_element_backlog::backlog::op_take_items_by_state(
        backlog_body,
        agent_doc_element_backlog::backlog::PendingState::Gated,
    );
    if gated_items.is_empty() {
        return Ok(content.to_string());
    }

    let mut result = backlog.replace_content(content, &new_backlog);
    let review = element::parse(&result)?
        .into_iter()
        .find(|c| element::is_review_component(&c.name));
    if review.is_none() {
        let backlog = element::parse(&result)?
            .into_iter()
            .find(|c| element::is_backlog_component(&c.name))
            .context("backlog missing after gated-item migration")?;
        let insert = "\n## Review\n\n<!-- agent:review -->\n<!-- /agent:review -->\n";
        let mut with_review = String::with_capacity(result.len() + insert.len());
        with_review.push_str(&result[..backlog.close_end]);
        with_review.push_str(insert);
        with_review.push_str(&result[backlog.close_end..]);
        result = with_review;
    }
    let review = element::parse(&result)?
        .into_iter()
        .find(|c| element::is_review_component(&c.name))
        .context("review missing after gated-item migration")?;
    let review_body = review.content(&result);
    let new_review = agent_doc_element_backlog::backlog::op_append_items(review_body, &gated_items);
    Ok(review.replace_content(&result, &new_review))
}

fn migrate_comment(comment: &str) -> String {
    // Close tag: <!-- /agent:pending -->
    if comment.trim() == "<!-- /agent:pending -->" {
        return "<!-- /agent:backlog -->".to_string();
    }
    if comment.trim() == "<!-- /agent:pending-done -->" {
        return "<!-- /agent:done -->".to_string();
    }
    if comment.trim() == "<!-- /agent:backlog-done -->" {
        return "<!-- /agent:done -->".to_string();
    }

    // Open tag: <!-- agent:pending ... -->
    if let Some(rest) = comment.strip_prefix("<!-- agent:pending")
        && let Some(inner) = rest.strip_suffix("-->")
    {
        if rest.starts_with("-done") {
            return "<!-- agent:done -->".to_string();
        }
        let trimmed = inner.trim();
        if trimmed.is_empty() {
            return "<!-- agent:backlog -->".to_string();
        }
        // Filter out patch= and mode= attributes
        let tokens: Vec<&str> = trimmed
            .split_whitespace()
            .filter(|t| {
                t.split_once('=')
                    .map(|(k, _)| k != "patch" && k != "mode")
                    .unwrap_or(true)
            })
            .collect();
        if tokens.is_empty() {
            return "<!-- agent:backlog -->".to_string();
        }
        return format!("<!-- agent:backlog {} -->", tokens.join(" "));
    }

    if let Some(rest) = comment.strip_prefix("<!-- agent:backlog-done")
        && rest.strip_suffix("-->").is_some()
    {
        return "<!-- agent:done -->".to_string();
    }

    comment.to_string()
}

fn discover_session_docs() -> Result<Vec<PathBuf>> {
    let cwd = std::env::current_dir()?;
    let root = agent_doc_fs::find_project_root(&cwd).unwrap_or_else(|| cwd.clone());

    // Project discovery is keyed by the state root itself. Requiring the removed
    // markdown snapshot sidecar directory made newly initialized projects look
    // empty to migration even though their documents and typed ledger existed.
    if !root.join(".agent-doc").is_dir() {
        return Ok(Vec::new());
    }

    // Walk common session document locations
    let mut docs = Vec::new();
    walk_for_session_docs(&root, &mut docs, 0)?;
    Ok(docs)
}

fn walk_for_session_docs(dir: &Path, docs: &mut Vec<PathBuf>, depth: usize) -> Result<()> {
    if depth > 5 {
        return Ok(());
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };

    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        // Skip hidden dirs and common non-doc dirs
        if name_str.starts_with('.') || name_str == "node_modules" || name_str == "target" {
            continue;
        }

        if path.is_dir() {
            walk_for_session_docs(&path, docs, depth + 1)?;
        } else if name_str.ends_with(".md") {
            // Quick check: does this file contain agent:pending?
            if let Ok(content) = std::fs::read_to_string(&path)
                && (content.contains("<!-- agent:pending")
                    || content.contains("<!-- /agent:pending"))
            {
                docs.push(path);
            }
        }
    }

    Ok(())
}

struct CodeRange {
    start: usize,
    end: usize,
}

fn compute_code_ranges(content: &str) -> Vec<CodeRange> {
    let mut ranges = Vec::new();
    let mut in_fence = false;
    let mut fence_start = 0;

    for (i, line) in content.lines().enumerate() {
        let line_start = content[..]
            .lines()
            .take(i)
            .map(|l| l.len() + 1)
            .sum::<usize>();
        let trimmed = line.trim_start();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            if in_fence {
                ranges.push(CodeRange {
                    start: fence_start,
                    end: line_start + line.len(),
                });
                in_fence = false;
            } else {
                fence_start = line_start;
                in_fence = true;
            }
        }
    }

    // Inline code spans
    let mut pos = 0;
    while pos < content.len() {
        if let Some(tick_start) = content[pos..].find('`') {
            let abs_start = pos + tick_start;
            // Count consecutive backticks
            let tick_count = content[abs_start..]
                .chars()
                .take_while(|&c| c == '`')
                .count();
            let after_open = abs_start + tick_count;
            // Find matching close
            let close_pattern: String = std::iter::repeat_n('`', tick_count).collect();
            if let Some(close_rel) = content[after_open..].find(&close_pattern) {
                let abs_end = after_open + close_rel + tick_count;
                ranges.push(CodeRange {
                    start: abs_start,
                    end: abs_end,
                });
                pos = abs_end;
            } else {
                pos = after_open;
            }
        } else {
            break;
        }
    }

    ranges
}

fn in_code_range(offset: usize, ranges: &[CodeRange]) -> bool {
    ranges.iter().any(|r| offset >= r.start && offset < r.end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_made_after_the_read_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        let read = "<!-- agent:pending -->\n- [ ] [#a] One\n<!-- /agent:pending -->\n";
        let changed = format!("{read}concurrent line\n");
        std::fs::write(&file, &changed).unwrap();

        let error = write_migration(&file, read, &migrate_content(read)).unwrap_err();

        assert!(
            error
                .downcast_ref::<agent_doc_effect_cas::LostWriteRace>()
                .is_some(),
            "{error:#}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), changed);

        write_migration(&file, &changed, &migrate_content(&changed)).unwrap();
        let migrated = std::fs::read_to_string(&file).unwrap();
        assert_eq!(migrated, migrate_content(&changed));
    }

    #[test]
    fn pending_to_backlog() {
        let input = "<!-- agent:pending -->\nContent\n<!-- /agent:pending -->\n";
        let result = migrate_content(input);
        assert!(result.contains("<!-- agent:backlog -->"));
        assert!(result.contains("<!-- /agent:backlog -->"));
        assert!(!result.contains("agent:pending"));
    }

    #[test]
    fn strip_patch_attr() {
        let input = "<!-- agent:pending patch=replace -->\nContent\n<!-- /agent:pending -->\n";
        let result = migrate_content(input);
        assert_eq!(
            result,
            "<!-- agent:backlog -->\nContent\n<!-- /agent:backlog -->\n"
        );
    }

    #[test]
    fn pending_done_to_done() {
        let input = "<!-- agent:pending-done -->\nDone\n<!-- /agent:pending-done -->\n";
        let result = migrate_content(input);
        assert_eq!(result, "<!-- agent:done -->\nDone\n<!-- /agent:done -->\n");
    }

    #[test]
    fn backlog_done_to_done() {
        let input = "<!-- agent:backlog-done -->\nDone\n<!-- /agent:backlog-done -->\n";
        let result = migrate_content(input);
        assert_eq!(result, "<!-- agent:done -->\nDone\n<!-- /agent:done -->\n");
    }

    #[test]
    fn backlog_done_with_attrs_to_done() {
        let input = "<!-- agent:backlog-done patch=append extra=true -->\nDone\n<!-- /agent:backlog-done -->\n";
        let result = migrate_content(input);
        assert_eq!(result, "<!-- agent:done -->\nDone\n<!-- /agent:done -->\n");
    }

    #[test]
    fn strip_mode_attr() {
        let input = "<!-- agent:backlog mode=append -->\nContent\n<!-- /agent:backlog -->\n";
        let result = migrate_content(input);
        assert_eq!(
            result,
            "<!-- agent:backlog -->\nContent\n<!-- /agent:backlog -->\n"
        );
    }

    #[test]
    fn preserves_other_attrs() {
        let input =
            "<!-- agent:pending foo=bar patch=replace -->\nContent\n<!-- /agent:pending -->\n";
        let result = migrate_content(input);
        assert!(result.contains("<!-- agent:backlog foo=bar -->"));
        assert!(!result.contains("patch=replace"));
    }

    #[test]
    fn already_canonical_no_change() {
        let input = "<!-- agent:backlog -->\nContent\n<!-- /agent:backlog -->\n";
        let result = migrate_content(input);
        assert_eq!(result, input);
    }

    #[test]
    fn gated_backlog_items_move_to_review() {
        let input = concat!(
            "## Backlog\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#open1] Open item\n",
            "- [/] [#gate1] Awaiting review\n",
            "<!-- /agent:backlog -->\n\n",
            "## Done\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n",
        );
        let result = migrate_content(input);
        let backlog = result
            .split("<!-- agent:backlog -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:backlog -->").next())
            .unwrap();
        let review = result
            .split("<!-- agent:review -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:review -->").next())
            .unwrap();
        assert!(backlog.contains("[#open1] Open item"));
        assert!(!backlog.contains("[#gate1] Awaiting review"));
        assert!(review.contains("- [/] [#gate1] Awaiting review"));
        assert!(
            result.find("<!-- /agent:backlog -->").unwrap()
                < result.find("<!-- agent:review -->").unwrap()
        );
    }

    #[test]
    fn gated_backlog_migration_moves_split_item_spill_through_done_reap() {
        let split_spill = concat!(
            "6local-splice-batch 3 splices 34346->34137 chars, then 00:40:03 exact inverse ",
            "back to 25509a1e (undo/redo or plugin-internal flip; no VFS reload/projection logged)."
        );
        let input = format!(
            concat!(
                "## Backlog\n\n",
                "<!-- agent:backlog -->\n",
                "- [/] [#apimdrevert] Only editor-side anomaly: idea.1.log 00:40:02\n",
                "  - [ ] Preserve this nested continuation.\n",
                "{}\n",
                "\n",
                "### Operator notes\n",
                "Keep this structural postlude.\n",
                "<!-- /agent:backlog -->\n\n",
                "## Done\n\n",
                "<!-- agent:done -->\n",
                "<!-- /agent:done -->\n",
            ),
            split_spill
        );

        let migrated = migrate_content(&input);
        let backlog = migrated
            .split("<!-- agent:backlog -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:backlog -->").next())
            .unwrap();
        let review = migrated
            .split("<!-- agent:review -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:review -->").next())
            .unwrap();

        assert!(!backlog.contains("[#apimdrevert]"));
        assert!(!backlog.contains(split_spill));
        assert!(backlog.contains("### Operator notes\nKeep this structural postlude."));
        assert!(review.contains("- [/] [#apimdrevert]"));
        assert!(review.contains("  - [ ] Preserve this nested continuation."));
        assert!(review.contains(split_spill));

        let completed = agent_doc_element_backlog::backlog::op_done(review, "apimdrevert")
            .expect("migrated item remains addressable");
        let (reaped, removed) =
            agent_doc_element_backlog::backlog::reap_with_items(&completed).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id, "apimdrevert");
        assert!(
            removed[0]
                .continuation
                .contains("  - [ ] Preserve this nested continuation.")
        );
        assert!(removed[0].continuation.contains(split_spill));
        assert!(!reaped.contains(split_spill));
    }

    #[test]
    fn code_block_immune() {
        let input = "```\n<!-- agent:pending -->\n```\n<!-- agent:pending -->\nContent\n<!-- /agent:pending -->\n";
        let result = migrate_content(input);
        // The one inside the code block should be preserved
        assert!(result.contains("```\n<!-- agent:pending -->\n```"));
        // The one outside should be migrated
        assert!(result.contains("<!-- agent:backlog -->\nContent\n<!-- /agent:backlog -->"));
    }

    #[test]
    fn idempotent() {
        let input = "<!-- agent:pending patch=replace -->\nContent\n<!-- /agent:pending -->\n";
        let first = migrate_content(input);
        let second = migrate_content(&first);
        assert_eq!(first, second);
    }
}
