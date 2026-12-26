//! `agent-doc exchange` — structural operations on the `agent:exchange` component.
//!
//! Phase 4 of `tasks/agent-doc/plan-exchange-tree-seqcrdt-and-ipc-unify.md`. These
//! commands mutate the exchange as a tree of distinct nodes (one per response /
//! prompt) via [`agent_doc_markdown_ast::exchange_tree`], then re-baseline the
//! snapshot + CRDT via `reset --from-current --preserve-session`. This is the
//! binary-owned, node-safe replacement for a raw text edit + manual `reset` (the
//! flow used to remove the reitrades IPC-diagnostic pollution).

use agent_doc_element::element;
use agent_doc_markdown_ast::exchange_tree;
use anyhow::{Context, Result};
use std::io::Read;
use std::path::Path;

const EXCHANGE: &str = "exchange";

fn exchange_component(doc: &str) -> Result<element::Component> {
    element::parse(doc)
        .context("failed to parse document components")?
        .into_iter()
        .find(|c| c.name == EXCHANGE)
        .context("document has no <!-- agent:exchange --> component")
}

fn read_stdin() -> Result<String> {
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .context("failed to read body from stdin")?;
    Ok(buf)
}

/// `agent-doc exchange list <FILE>` — print the exchange nodes as JSON.
pub fn list(file: &Path) -> Result<()> {
    let doc = agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        "exchange_command_document",
    )
    .with_context(|| format!("failed to resolve {}", file.display()))?;
    let comp = exchange_component(&doc)?;
    let nodes = exchange_tree::list_exchange_nodes(comp.content(&doc));
    let out = serde_json::json!({
        "file": file.display().to_string(),
        "nodes": nodes
            .iter()
            .map(|n| serde_json::json!({ "id": n.node_id, "kind": n.kind, "label": n.label }))
            .collect::<Vec<_>>(),
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

/// Apply a pure `inner -> inner` transform to the exchange body, write it back, and
/// re-baseline the snapshot + CRDT (session preserved). `Ok(None)` from
/// `transform` leaves the document alone; returns whether it was written.
///
/// `transform` runs again when the write loses to a concurrent change
/// (`#q-05743df60840`), so it must refuse to discard text its first run did not
/// read.
fn mutate(
    file: &Path,
    operation: &str,
    mut transform: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<bool> {
    let landed =
        crate::compared_rewrite::rewrite(file, operation, "exchange_command_document", |doc| {
            let comp = exchange_component(doc)?;
            Ok(transform(comp.content(doc))?.map(|inner| (comp.replace_content(doc, &inner), ())))
        })?;
    let Some(landed) = landed else {
        return Ok(false);
    };
    // Re-baseline snapshot + CRDT while preserving the session and any active
    // response capture. Do not elect disk authority here: a console-steering
    // prompt can arrive while an editor owns the live buffer.
    crate::reset::rebaseline_after_structural_edit(file, || Ok(landed.checkpoint()?.baseline))
        .context("failed to re-baseline snapshot/CRDT after exchange mutation")?;
    eprintln!(
        "[exchange] mutated {} and re-baselined state projections",
        file.display()
    );
    Ok(true)
}

/// `agent-doc exchange remove <FILE> --id <NodeId>` — drop one node.
///
/// A node id covers the node's text, except that a progress node is named by
/// its cycle. A later attempt therefore removes only the text the first one
/// read.
pub fn remove(file: &Path, node_id: &str) -> Result<()> {
    let mut first_read: Option<Vec<String>> = None;
    mutate(file, "exchange_remove", |inner| {
        let next = exchange_tree::remove_exchange_node(inner, node_id)
            .with_context(|| format!("no exchange node with id `{node_id}`"))?;
        let removed: Vec<String> = exchange_tree::parse_exchange_nodes(inner)
            .iter()
            .filter(|node| node.node_id() == node_id)
            .map(|node| {
                agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(
                    node.render().trim_end(),
                )
            })
            .collect();
        let first_read = first_read.get_or_insert_with(|| removed.clone());
        anyhow::ensure!(
            removed.iter().all(|text| first_read.contains(text)),
            "another writer changed exchange node `{node_id}` in {} while this command ran, and removing it now would discard text it had not read. Nothing was written; check the document, then run the command again if it is still right (#q-05743df60840)",
            file.display()
        );
        Ok(Some(next))
    })
    .map(drop)
}

/// `agent-doc exchange add-response <FILE> --header <H>` — append a response turn
/// (body read from stdin).
pub fn add_response(file: &Path, header: &str) -> Result<()> {
    let body = read_stdin()?;
    append_response(file, header, &body)
}

/// Append one exchange response.
fn append_response(file: &Path, header: &str, body: &str) -> Result<()> {
    mutate(file, "exchange_add_response", |inner| {
        Ok(Some(exchange_tree::add_response(inner, header, body)))
    })
    .map(drop)
}

/// Append one exchange response unless the exchange already holds `body`.
/// Returns whether it was appended. `queue handoff --all` writes the resume
/// packet through this path (`#autohandoff`), and two of them can run at once.
pub fn append_response_once(file: &Path, header: &str, body: &str) -> Result<bool> {
    mutate(file, "exchange_add_response_once", |inner| {
        Ok((!inner.contains(body)).then(|| exchange_tree::add_response(inner, header, body)))
    })
}

/// `agent-doc exchange add-prompt <FILE>` — append a user prompt turn (text read
/// from stdin).
pub fn add_prompt(file: &Path) -> Result<()> {
    let text = read_stdin()?;
    add_prompt_content(file, &text)
}

pub(crate) fn add_prompt_content(file: &Path, text: &str) -> Result<()> {
    mutate(file, "exchange_add_prompt", |inner| {
        Ok(Some(exchange_tree::add_prompt(inner, text)))
    })
    .map(drop)
}

/// `agent-doc exchange move <FILE> --id <N> --before|--after <Anchor>`.
pub fn move_node(file: &Path, node_id: &str, anchor: &str, before: bool) -> Result<()> {
    mutate(file, "exchange_move", |inner| {
        exchange_tree::move_exchange_node(inner, node_id, anchor, before)
            .with_context(|| format!("move failed: missing node `{node_id}` or anchor `{anchor}`"))
            .map(Some)
    })
    .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_prompt_during_active_capture_preserves_and_rebases_the_response() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let baseline = concat!(
            "---\nagent_doc_format: template\nsession: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: original — test\n\n",
            "Original answer.\n",
            "<!-- agent:boundary:old -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: current work — test\n\n",
            "Retained response.\n",
            "<!-- /patch:exchange -->",
        );
        let capture = agent_doc_capture_io::capture_response(&doc, response).unwrap();

        add_prompt_content(
            &doc,
            "The same lender can have different vestings; preserve this follow-up.",
        )
        .unwrap();

        let current = std::fs::read_to_string(&doc).unwrap();
        assert!(current.contains("The same lender can have different vestings"));
        let active = agent_doc_capture_io::load_active(&doc)
            .unwrap()
            .expect("active capture survives prompt insertion");
        assert_eq!(active.capture_id, capture.capture_id);
        assert_eq!(active.response_body, response);
        agent_doc_capture_io::validate_replay_with_current_content(&doc, &active, &current)
            .expect("prompt insertion rebases the retained response");
    }
}
