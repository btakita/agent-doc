//! # Module: notify
//!
//! ## Spec
//! - Appends a blockquote notification to a template document's exchange component.
//! - Notification format is a `> **[NOTIFY from <source>]** (<timestamp>)` blockquote.
//! - Appends before the boundary marker if one exists, otherwise at the end of the
//!   exchange component content.
//! - The blockquote, the backlog component and the backlog items land in one
//!   document write, `compared_rewrite::rewrite` (`#q-05743df60840`). It writes
//!   only over the text it read. When it loses to another writer, such as the
//!   recipient's editor or a second notifier, everything is derived again.
//!   An item that can no longer be added then ends the command with nothing
//!   written.
//! - Notifiers of one document run one at a time, from the read to the commit
//!   (`agent_doc_fs::lock_document_notify`). A commit drops a blockquote that is
//!   not in the baseline, so it could delete a message another notifier had
//!   written and not checkpointed.
//! - After the write lands, checkpoints the typed baseline and optionally
//!   commits.
//! - `--backlog-add` / `--backlog-add-gated` adds items to the document's
//!   `agent:backlog` component. Auto-creates the component if absent (after
//!   exchange close tag). Legacy aliases: `--pending-add` /
//!   `--pending-add-gated`.
//! - `--no-create-backlog` opts out of auto-creation.
//! - Recipient-side policy (GH #40, `#ghrecvpolicy`): before auto-creating
//!   the backlog, the target workspace's `[receive] auto_create_components`
//!   is consulted for the sending principal. A sender who is not the target
//!   workspace's owner gets an error when the policy excludes `backlog`;
//!   unset policy stays permissive. `--no-create-backlog` still applies first.
//! - When only backlog ops are requested (no message), the exchange blockquote
//!   is skipped (backlog-only mode).
//! - Backlog errors become no-ops when `--no-create-backlog` is set and the
//!   component is absent.
//!
//! ## Agentic Contracts
//! - `run(file, message, source, affects, commit, pending_add, pending_add_gated, no_create)`
//!   — returns `Err` if the file is missing, message is required but absent, or the exchange
//!   component is not found (when a message is provided).
//! - Backlog-only mode (no message + backlog items): skips exchange, checkpoints the baseline, commits.
//! - The typed baseline is always updated after a successful write. Text that
//!   arrived while the command ran stays out of it, unless its writer
//!   checkpointed it.
//! - When `commit` is true, calls `git::commit` after writing.
//!
//! ## Evals
//! - basic_notify: exchange component + message → blockquote appended with timestamp
//! - notify_with_source: `--source` provided → `[NOTIFY from <source>]` header
//! - notify_without_source: no source → `[NOTIFY]` header
//! - notify_with_affects: `--affects` provided → `Re-evaluate:` line present
//! - notify_without_affects: no affects → no `Re-evaluate:` line
//! - notify_before_boundary: boundary marker present → notification inserted before it
//! - multiline_message: message with newlines → each line prefixed with `> `
//! - backlog_add_auto_creates_component: no backlog component → auto-created, item added
//! - backlog_add_to_existing_component: existing backlog component → item added at the beginning
//! - backlog_add_gated_creates_gated_item: `--backlog-add-gated` → item with `[/]` state
//! - no_create_backlog_skips_when_absent: `--no-create-backlog` + absent → no-op
//! - backlog_add_with_message_writes_both: backlog + message → both written
//! - backlog_only_updates_baseline: backlog-only → typed baseline checkpointed
//! - auto_create_inserts_before_final_exchange: missing backlog uses the canonical slot
//! - message_required_without_backlog: no message, no backlog → `Err`
//! - recipient_policy_*: distinct sender/recipient principals against a
//!   recipient `[receive]` policy (strict, backlog-only, unset, owner sender)
//! - concurrent writers: `single_document_race_tests::notify_history` and
//!   `tests/notify_race_cli.rs`

use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;

use agent_doc_element::element::{self, is_backlog_component};
use agent_doc_element_backlog::backlog;
use agent_doc_frontmatter::workspace_access::Principal;

/// Format an ISO-8601 timestamp using the system `date` command.
fn iso_timestamp() -> String {
    let output = Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok();
    match output {
        Some(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        None => "unknown".to_string(),
    }
}

/// Format the notification blockquote.
fn format_notification(message: &str, source: Option<&str>, affects: Option<&str>) -> String {
    let timestamp = iso_timestamp();
    let header = match source {
        Some(s) => format!("> **[NOTIFY from {}]** ({})", s, timestamp),
        None => format!("> **[NOTIFY]** ({})", timestamp),
    };

    let mut lines = vec![String::new(), header];

    // Message lines, each prefixed with >
    for line in message.lines() {
        if line.is_empty() {
            lines.push(">".to_string());
        } else {
            lines.push(format!("> {}", line));
        }
    }

    if let Some(affects_text) = affects {
        lines.push(">".to_string());
        lines.push(format!("> **Re-evaluate:** {}", affects_text));
    }

    lines.push(String::new());
    lines.join("\n")
}

/// What one `notify` command adds to a document.
struct Additions<'a> {
    sender: Principal,
    /// Backlog items in the order they are inserted, and whether each is gated.
    items: Vec<(&'a str, bool)>,
    /// The rendered blockquote. Rendered once, so its timestamp does not move
    /// when the change is derived again.
    notification: Option<String>,
    no_create_backlog: bool,
}

/// One derivation of [`Additions`] over a document.
struct Derived {
    document: String,
    created_backlog: bool,
    /// The id of each item, or why it was not added.
    items: Vec<std::result::Result<String, String>>,
}

impl Additions<'_> {
    fn derive(&self, file: &Path, current: &str) -> Result<Derived> {
        let mut derived = Derived {
            document: current.to_string(),
            created_backlog: false,
            items: Vec::new(),
        };
        if !self.items.is_empty() {
            self.add_items(file, &mut derived)?;
        }
        if let Some(notification) = &self.notification {
            derived.document = append_notification(file, &derived.document, notification)?;
        }
        Ok(derived)
    }

    fn add_items(&self, file: &Path, derived: &mut Derived) -> Result<()> {
        let components = element::parse(&derived.document)
            .with_context(|| format!("failed to parse components in {}", file.display()))?;
        if !components.iter().any(|c| is_backlog_component(&c.name)) {
            if self.no_create_backlog {
                let reason = "document has no backlog component and --no-create-backlog was set";
                derived.items = vec![Err(reason.to_string()); self.items.len()];
                return Ok(());
            }
            // The recipient workspace's `[receive]` policy decides (GH #40).
            agent_doc_project_config_io::workspace_access::enforce_component_auto_create(
                self.sender,
                file,
                "backlog",
            )?;
            // Insert the backlog at its canonical slot without moving any
            // established component.
            let position = element::canonical_managed_component_insertion_offset(
                &derived.document,
                &components,
                "backlog",
            );
            derived.document.insert_str(
                position,
                "\n<!-- agent:backlog priority queue -->\n<!-- /agent:backlog -->\n",
            );
            derived.created_backlog = true;
        }

        let doc_id = agent_doc_hash::document_id_for_path(file);
        for (item, gated) in &self.items {
            let added = add_backlog_item(&derived.document, item, &doc_id, *gated);
            derived.items.push(match added {
                Ok((document, id)) => {
                    derived.document = document;
                    Ok(id)
                }
                Err(error) => Err(error.to_string()),
            });
        }
        Ok(())
    }

    /// Report the derivation that landed.
    fn report(&self, file: &Path, derived: &Derived) {
        if derived.created_backlog {
            eprintln!(
                "[notify] auto-created agent:backlog component in {}",
                file.display()
            );
        }
        for ((_, gated), outcome) in self.items.iter().zip(&derived.items) {
            match (outcome, gated) {
                (Ok(id), false) => eprintln!("[notify] added backlog item #{id}"),
                (Ok(id), true) => eprintln!("[notify] added gated backlog item #{id}"),
                (Err(error), false) => eprintln!("[notify] backlog-add no-op: {error}"),
                (Err(error), true) => eprintln!("[notify] backlog-add-gated no-op: {error}"),
            }
        }
    }
}

/// Add one item at the front of the backlog. Returns the document and the id.
fn add_backlog_item(
    document: &str,
    item: &str,
    doc_id: &str,
    gated: bool,
) -> Result<(String, String)> {
    let component = element::parse(document)
        .context("failed to parse components")?
        .into_iter()
        .find(|c| is_backlog_component(&c.name))
        .context("document has no backlog/pending component")?;
    let (body, id) = backlog::op_add(component.content(document), item, doc_id, gated)?;
    Ok((component.replace_content(document, &body), id))
}

/// Add the blockquote to the exchange: before the boundary marker if there is
/// one, else at the end.
fn append_notification(file: &Path, document: &str, notification: &str) -> Result<String> {
    let components = element::parse(document)
        .with_context(|| format!("failed to parse components in {}", file.display()))?;
    let exchange = components
        .iter()
        .find(|c| c.name == "exchange")
        .ok_or_else(|| anyhow::anyhow!("component 'exchange' not found in {}", file.display()))?;
    let content = exchange.content(document);

    let Some(boundary) = find_boundary_position(content) else {
        return Ok(exchange.replace_content(document, &format!("{content}{notification}")));
    };
    let line_start = content[..boundary].rfind('\n').map_or(0, |i| i + 1);
    let mut result = document.to_string();
    result.insert_str(exchange.open_end + line_start, notification);
    Ok(result)
}

/// Add a notification to a document's exchange component and items to its backlog
/// (created if needed), checkpoint the baseline, and optionally commit. Without
/// a message only the backlog changes.
#[allow(clippy::too_many_arguments)]
pub fn run(
    file: &Path,
    message: Option<&str>,
    source: Option<&str>,
    affects: Option<&str>,
    commit: bool,
    pending_add: &[String],
    pending_add_gated: &[String],
    no_create_pending: bool,
) -> Result<()> {
    run_as(
        agent_doc_project_config_io::workspace_access::current_principal(),
        file,
        message,
        source,
        affects,
        commit,
        pending_add,
        pending_add_gated,
        no_create_pending,
    )
}

/// [`run`] on behalf of an explicit sending principal.
#[allow(clippy::too_many_arguments)]
pub fn run_as(
    sender: Principal,
    file: &Path,
    message: Option<&str>,
    source: Option<&str>,
    affects: Option<&str>,
    commit: bool,
    pending_add: &[String],
    pending_add_gated: &[String],
    no_create_pending: bool,
) -> Result<()> {
    if !file.exists() {
        bail!("file not found: {}", file.display());
    }
    if message.is_none() && pending_add.is_empty() && pending_add_gated.is_empty() {
        bail!("message is required when --backlog-add is not used");
    }

    let plain = pending_add.iter().rev().map(|item| (item.as_str(), false));
    let gated = pending_add_gated
        .iter()
        .rev()
        .map(|item| (item.as_str(), true));
    let additions = Additions {
        sender,
        items: plain.chain(gated).collect(),
        notification: message.map(|message| format_notification(message, source, affects)),
        no_create_backlog: no_create_pending,
    };

    // Held until the commit is done.
    let _notifying = agent_doc_fs::lock_document_notify(file)?;
    let baseline_before = agent_doc_snapshot_io::load_document_baseline(file)?;

    // The items this command was going to add when it first read the document.
    let mut first_added: Option<Vec<bool>> = None;
    let mut landed = None;
    let baseline = crate::compared_rewrite::rewrite(
        file,
        "notify",
        "notify_command_document",
        |current| {
            let derived = additions.derive(file, current)?;
            let first_added = first_added
                .get_or_insert_with(|| derived.items.iter().map(|item| item.is_ok()).collect());
            for (outcome, added) in derived.items.iter().zip(first_added.iter()) {
                if let (Err(error), true) = (outcome, added) {
                    bail!(
                        "another writer changed {} while this command ran, and a backlog item can no longer be added: {error}. Nothing was written; check the document, then run the command again if it is still right (#q-05743df60840)",
                        file.display()
                    );
                }
            }
            let nothing_to_write = additions.notification.is_none()
                && additions.no_create_backlog
                && derived.document == current
                && derived.items.iter().all(|item| item.is_err());
            let document = (!nothing_to_write).then(|| derived.document.clone());
            landed = Some(derived);
            Ok(document)
        },
    )?;
    if let Some(derived) = &landed {
        additions.report(file, derived);
    }
    let Some(baseline) = baseline else {
        return Ok(());
    };
    let baseline = match agent_doc_snapshot_io::load_document_baseline(file)? {
        // A response cycle or another command checkpointed while this one ran.
        // Keep its text in the baseline: the commit below would otherwise take
        // it back out of HEAD.
        Some(newer) if Some(&newer) != baseline_before.as_ref() => additions
            .derive(file, &newer)
            .map_or(baseline, |derived| derived.document),
        _ => baseline,
    };
    checkpoint_baseline(file, &baseline)?;

    if additions.notification.is_some() {
        eprintln!(
            "Notified exchange in {} (source: {})",
            file.display(),
            source.unwrap_or("none")
        );
    }

    if commit {
        agent_doc_commit_io::commit(file)?;
    }

    Ok(())
}

/// Checkpoint normal baseline state in the typed ledger.
///
/// The checkpoint emits its write-only crash sidecar only as a downstream
/// effect after the typed fact commits; the sidecar is never the baseline.
fn checkpoint_baseline(file: &Path, doc: &str) -> Result<()> {
    agent_doc_snapshot_io::checkpoint_document_baseline(file, doc, agent_doc_ops_log_io::log_op)
        .with_context(|| format!("failed to checkpoint baseline for {}", file.display()))
}

/// Find the byte offset of a boundary marker within a content region.
/// Returns the relative offset from the start of the region.
fn find_boundary_position(content: &str) -> Option<usize> {
    // Boundary markers look like: <!-- agent:boundary:UUID -->
    let prefix = "<!-- agent:boundary:";
    content.find(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn setup_project() -> TempDir {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        dir
    }

    fn write_doc(dir: &std::path::Path, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn basic_notify() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\nSome content\n<!-- /agent:exchange -->\n",
        );

        run(
            &doc,
            Some("Hello world"),
            None,
            None,
            false,
            &[],
            &[],
            false,
        )
        .unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("> **[NOTIFY]**"));
        assert!(result.contains("> Hello world"));
        assert!(result.contains("<!-- agent:exchange"));
        assert!(result.contains("<!-- /agent:exchange -->"));
    }

    #[test]
    fn notify_with_source() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n",
        );

        run(
            &doc,
            Some("Update available"),
            Some("build-monitor"),
            None,
            false,
            &[],
            &[],
            false,
        )
        .unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("> **[NOTIFY from build-monitor]**"));
    }

    #[test]
    fn notify_without_source() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n",
        );

        run(
            &doc,
            Some("Something happened"),
            None,
            None,
            false,
            &[],
            &[],
            false,
        )
        .unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("> **[NOTIFY]**"));
        assert!(!result.contains("from"));
    }

    #[test]
    fn notify_with_affects() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n",
        );

        run(
            &doc,
            Some("API changed"),
            None,
            Some("integration tests"),
            false,
            &[],
            &[],
            false,
        )
        .unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("> **Re-evaluate:** integration tests"));
    }

    #[test]
    fn notify_without_affects() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n",
        );

        run(&doc, Some("Just FYI"), None, None, false, &[], &[], false).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(!result.contains("Re-evaluate"));
    }

    #[test]
    fn notify_before_boundary() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\nExisting content\n<!-- agent:boundary:abc123 -->\n<!-- /agent:exchange -->\n",
        );

        run(
            &doc,
            Some("Before boundary"),
            None,
            None,
            false,
            &[],
            &[],
            false,
        )
        .unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        let notify_pos = result.find("> Before boundary").unwrap();
        let boundary_pos = result.find("<!-- agent:boundary:abc123 -->").unwrap();
        assert!(
            notify_pos < boundary_pos,
            "notification should be before boundary"
        );
    }

    #[test]
    fn multiline_message() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n",
        );

        run(
            &doc,
            Some("Line one\nLine two\nLine three"),
            None,
            None,
            false,
            &[],
            &[],
            false,
        )
        .unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("> Line one"));
        assert!(result.contains("> Line two"));
        assert!(result.contains("> Line three"));
    }

    #[test]
    fn notify_checkpoints_typed_baseline_without_filesystem_projection() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n",
        );

        run(
            &doc,
            Some("Snapshot test"),
            None,
            None,
            false,
            &[],
            &[],
            false,
        )
        .unwrap();

        let baseline = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .expect("typed baseline");
        assert!(baseline.contains("> Snapshot test"));
        assert!(
            !dir.path().join(".agent-doc/snapshots").exists(),
            "notify must not emit a content-bearing sidecar"
        );
    }

    // --- Pending-add tests ---

    #[test]
    fn pending_add_auto_creates_component() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\nContent\n<!-- /agent:exchange -->\n",
        );

        let items = vec!["implement feature X".to_string()];
        run(&doc, None, None, None, false, &items, &[], false).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("<!-- agent:backlog priority queue -->"));
        assert!(result.contains("<!-- /agent:backlog -->"));
        assert!(result.contains("implement feature X"));
        assert!(result.contains("[ ]"));
        assert!(result.contains("[#"));
        // Backlog-only: no exchange blockquote
        assert!(!result.contains("> **[NOTIFY"));
    }

    #[test]
    fn pending_add_to_existing_component() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\nContent\n<!-- /agent:exchange -->\n<!-- agent:pending -->\n- [ ] [#abcd] existing item\n<!-- /agent:pending -->\n",
        );

        let items = vec!["new item".to_string()];
        run(&doc, None, None, None, false, &items, &[], false).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        let pending = result
            .split("<!-- agent:pending -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:pending -->").next())
            .unwrap();
        let lines: Vec<&str> = pending.lines().collect();
        assert!(
            lines[0].contains("new item"),
            "expected new item first, got: {}",
            pending
        );
        assert!(
            lines[1].contains("existing item"),
            "expected existing item second, got: {}",
            pending
        );
        assert!(result.matches("[#").count() >= 2);
    }

    #[test]
    fn pending_add_multiple_items_keep_sequence_order_at_front() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\nContent\n<!-- /agent:exchange -->\n<!-- agent:pending -->\n- [ ] [#abcd] existing item\n<!-- /agent:pending -->\n",
        );

        let items = vec!["first new".to_string(), "second new".to_string()];
        run(&doc, None, None, None, false, &items, &[], false).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        let pending = result
            .split("<!-- agent:pending -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:pending -->").next())
            .unwrap();
        let lines: Vec<&str> = pending.lines().collect();
        assert!(
            lines[0].contains("first new"),
            "expected first new item first, got: {}",
            pending
        );
        assert!(
            lines[1].contains("second new"),
            "expected second new item second, got: {}",
            pending
        );
        assert!(
            lines[2].contains("existing item"),
            "expected existing item after new items, got: {}",
            pending
        );
    }

    #[test]
    fn pending_add_gated_creates_gated_item() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\nContent\n<!-- /agent:exchange -->\n",
        );

        let gated = vec!["gated feature".to_string()];
        run(&doc, None, None, None, false, &[], &gated, false).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("[/]"));
        assert!(result.contains("gated feature"));
    }

    #[test]
    fn no_create_pending_skips_when_absent() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\nContent\n<!-- /agent:exchange -->\n",
        );

        let items = vec!["ignored item".to_string()];
        // With --no-create-backlog and backlog-only, should return Ok (no-op)
        run(&doc, None, None, None, false, &items, &[], true).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        // Nothing changed — no backlog component created, no blockquote
        assert!(!result.contains("agent:pending"));
        assert!(!result.contains("ignored item"));
    }

    #[test]
    fn pending_add_with_message_writes_both() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\nContent\n<!-- /agent:exchange -->\n",
        );

        let items = vec!["new backlog item".to_string()];
        run(
            &doc,
            Some("Notification msg"),
            None,
            None,
            false,
            &items,
            &[],
            false,
        )
        .unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        // Both backlog item and exchange blockquote should be present
        assert!(result.contains("new backlog item"));
        assert!(result.contains("> **[NOTIFY]**"));
        assert!(result.contains("> Notification msg"));
    }

    #[test]
    fn pending_only_checkpoints_typed_baseline_without_filesystem_projection() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\nContent\n<!-- /agent:exchange -->\n",
        );

        let items = vec!["snapshot item".to_string()];
        run(&doc, None, None, None, false, &items, &[], false).unwrap();

        let baseline = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .expect("typed baseline");
        assert!(baseline.contains("snapshot item"));
        assert!(
            !dir.path().join(".agent-doc/snapshots").exists(),
            "pending-only notify must not emit a content-bearing sidecar"
        );
    }

    #[test]
    fn auto_create_inserts_before_final_exchange() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "# Title\n\n<!-- agent:exchange patch=append -->\nContent\n<!-- /agent:exchange -->\n\n## Footer\n",
        );

        let items = vec!["test item".to_string()];
        run(&doc, None, None, None, false, &items, &[], false).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        let exchange_close = result.find("<!-- /agent:exchange -->").unwrap();
        let exchange_open = result.find("<!-- agent:exchange").unwrap();
        let backlog_open = result.find("<!-- agent:backlog").unwrap();
        assert!(
            backlog_open < exchange_open && exchange_open < exchange_close,
            "backlog should be inserted before the final exchange"
        );
    }

    #[test]
    fn message_required_without_pending() {
        let dir = setup_project();
        let doc = write_doc(
            dir.path(),
            "test.md",
            "<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n",
        );

        let result = run(&doc, None, None, None, false, &[], &[], false);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("message is required")
        );
    }

    // --- Recipient-side `[receive]` policy (GH #40) ---
    //
    // Distinct principals: the recipient workspace is owned by this test's OS
    // user (it created the store); the sender is a different uid passed to
    // `run_as`. Real files, real config, real document writes.

    fn recipient_project(receive: &str) -> TempDir {
        let dir = setup_project();
        std::fs::write(dir.path().join(".agent-doc/config.toml"), receive).unwrap();
        dir
    }

    fn recipient_owner() -> Principal {
        agent_doc_project_config_io::workspace_access::current_principal()
    }

    fn other_sender() -> Principal {
        Principal::os_user(recipient_owner().uid.wrapping_add(7919))
    }

    const NO_BACKLOG: &str =
        "<!-- agent:exchange patch=append -->\nContent\n<!-- /agent:exchange -->\n";

    #[test]
    fn recipient_policy_strict_refuses_a_distinct_sender_and_leaves_the_document() {
        let dir = recipient_project("[receive]\nauto_create_components = false\n");
        let doc = write_doc(dir.path(), "recipient.md", NO_BACKLOG);
        let items = vec!["from another user".to_string()];

        let err = run_as(
            other_sender(),
            &doc,
            None,
            None,
            None,
            false,
            &items,
            &[],
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("auto_create_components = false"), "{err}");
        assert!(err.contains(&other_sender().to_string()), "{err}");
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), NO_BACKLOG);
    }

    #[test]
    fn recipient_policy_strict_still_lets_the_recipient_create_its_own_backlog() {
        let dir = recipient_project("[receive]\nauto_create_components = []\n");
        let doc = write_doc(dir.path(), "recipient.md", NO_BACKLOG);
        let items = vec!["own item".to_string()];

        run_as(
            recipient_owner(),
            &doc,
            None,
            None,
            None,
            false,
            &items,
            &[],
            false,
        )
        .unwrap();
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("<!-- agent:backlog"));
        assert!(result.contains("own item"));
    }

    #[test]
    fn recipient_policy_backlog_allow_list_admits_a_distinct_sender() {
        let dir = recipient_project("[receive]\nauto_create_components = [\"pending\"]\n");
        let doc = write_doc(dir.path(), "recipient.md", NO_BACKLOG);
        let items = vec!["allowed backlog item".to_string()];

        run_as(
            other_sender(),
            &doc,
            None,
            None,
            None,
            false,
            &items,
            &[],
            false,
        )
        .unwrap();
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("<!-- agent:backlog"));
        assert!(result.contains("allowed backlog item"));
    }

    #[test]
    fn recipient_policy_allow_list_without_backlog_refuses_a_distinct_sender() {
        let dir = recipient_project("[receive]\nauto_create_components = [\"review\"]\n");
        let doc = write_doc(dir.path(), "recipient.md", NO_BACKLOG);
        let items = vec!["not allowed".to_string()];

        let err = run_as(
            other_sender(),
            &doc,
            None,
            None,
            None,
            false,
            &items,
            &[],
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("[\"review\"]"), "{err}");
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), NO_BACKLOG);
    }

    #[test]
    fn recipient_policy_unset_keeps_single_author_auto_create_for_any_sender() {
        let dir = setup_project();
        let doc = write_doc(dir.path(), "recipient.md", NO_BACKLOG);
        let items = vec!["permissive".to_string()];

        run_as(
            other_sender(),
            &doc,
            None,
            None,
            None,
            false,
            &items,
            &[],
            false,
        )
        .unwrap();
        assert!(
            std::fs::read_to_string(&doc)
                .unwrap()
                .contains("<!-- agent:backlog")
        );
    }

    #[test]
    fn recipient_policy_existing_backlog_needs_no_auto_create_permission() {
        let dir = recipient_project("[receive]\nauto_create_components = false\n");
        let doc = write_doc(
            dir.path(),
            "recipient.md",
            "<!-- agent:backlog priority queue -->\n<!-- /agent:backlog -->\n<!-- agent:exchange patch=append -->\n<!-- /agent:exchange -->\n",
        );
        let items = vec!["into the existing backlog".to_string()];

        run_as(
            other_sender(),
            &doc,
            None,
            None,
            None,
            false,
            &items,
            &[],
            false,
        )
        .unwrap();
        assert!(
            std::fs::read_to_string(&doc)
                .unwrap()
                .contains("into the existing backlog")
        );
    }

    #[test]
    fn recipient_policy_sender_opt_out_still_wins_over_a_permissive_recipient() {
        let dir = setup_project();
        let doc = write_doc(dir.path(), "recipient.md", NO_BACKLOG);
        let items = vec!["opted out".to_string()];

        run_as(
            other_sender(),
            &doc,
            None,
            None,
            None,
            false,
            &items,
            &[],
            true,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), NO_BACKLOG);
    }
}
