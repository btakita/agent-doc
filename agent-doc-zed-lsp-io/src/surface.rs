//! Neovim measured layout, session-command notices, and the once-per-epoch
//! clear baseline (`editors/SPEC.md` § 6a and § 13).
//!
//! The client reports evidence. This module asks `derive_editor_from_json`
//! and publishes or notifies the answer. It does not shell `tmux`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Default, Serialize, Deserialize)]
struct EpochStore {
    #[serde(default)]
    epochs: BTreeMap<String, u64>,
    #[serde(default)]
    input_required: BTreeMap<String, bool>,
}

fn store_path(project: &Path) -> PathBuf {
    project.join(".agent-doc/editor-clear-epochs.json")
}

fn load_store(project: &Path) -> EpochStore {
    std::fs::read_to_string(store_path(project))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_store(project: &Path, store: &EpochStore) {
    let path = store_path(project);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(store) {
        let _ = std::fs::write(path, text);
    }
}

/// Once per `clear_epoch`. The first observation seeds the baseline and does
/// not notify. `None` (the projection omitted the field) does not retract or
/// re-raise it. The file survives a new bridge process.
pub(crate) fn deferred_clear_should_notify(project: &Path, key: &str, epoch: Option<u64>) -> bool {
    let Some(epoch) = epoch else {
        return false;
    };
    let mut store = load_store(project);
    match store.epochs.get(key).copied() {
        None => {
            store.epochs.insert(key.to_string(), epoch);
            save_store(project, &store);
            false
        }
        Some(previous) if previous == epoch => false,
        Some(_) => {
            store.epochs.insert(key.to_string(), epoch);
            save_store(project, &store);
            true
        }
    }
}

/// Rising edge of `input_required`. The first `true` notifies; a reconnect
/// that still sees `true` does not. `false` resets the edge.
pub(crate) fn input_required_should_notify(
    project: &Path,
    key: &str,
    input_required: bool,
) -> bool {
    let mut store = load_store(project);
    let previous = store.input_required.get(key).copied();
    if input_required {
        if previous == Some(true) {
            return false;
        }
        store.input_required.insert(key.to_string(), true);
        save_store(project, &store);
        return true;
    }
    if previous != Some(false) {
        store.input_required.insert(key.to_string(), false);
        save_store(project, &store);
    }
    false
}

pub(crate) fn superseded_notice(file: &str, pane: &str) -> Value {
    json!({
        "kind": "deferred_clear_superseded",
        "level": "info",
        "silent": false,
        "summary": format!(
            "Queued Clear Session Context was not sent for {file} (pane {pane}). Press Clear Session Context again, or Interrupt and clear, if you still want a fresh context."
        ),
        "actions": [{ "id": "clear", "label": "Clear Session Context" }],
    })
}

pub(crate) fn input_required_notice(file: &str) -> Value {
    json!({
        "kind": "input_required",
        "level": "info",
        "silent": false,
        "focusTerminal": true,
        "summary": format!("{file} is waiting for input in its terminal."),
        "actions": [],
    })
}

/// `session_command_outcome` as one notice. `Ok(None)` is the generic
/// outcome: the client keeps its own wording.
pub(crate) fn session_command_notice(
    command: &str,
    succeeded: bool,
    force: bool,
    output: &str,
    relative_path: &str,
) -> Result<Option<Value>> {
    let request = json!({
        "derivation": "session_command_outcome",
        "input": {
            "command": command,
            "succeeded": succeeded,
            "force": force,
            "output": output,
            "relative_path": relative_path,
        }
    });
    let derived = agent_doc_editor_surface_io::derive_editor_from_json(&request.to_string())
        .context("session_command_outcome")?;
    let output = derived.get("output").cloned().unwrap_or(json!({}));
    let kind = output
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("generic");
    if kind == "generic" {
        return Ok(None);
    }
    let mut summary = output
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(queued) = output.get("clear_queued") {
        if queued.get("rearmed").and_then(Value::as_bool) == Some(true)
            && !summary.contains("re-armed")
            && !summary.contains("already queued")
        {
            summary.push_str(" rearmed=true");
        }
        if let Some(age) = queued.get("evidence_age_secs").and_then(Value::as_i64)
            && !summary.contains("evidence_age_secs")
            && !summary.contains("old")
        {
            use std::fmt::Write as _;
            let _ = write!(summary, " evidence_age_secs={age}");
        }
    }
    let actions = match kind {
        "clear_refused" => choice_actions(&[
            ("interrupt_clear", "Interrupt and clear"),
            ("status", "Show status"),
            ("copy", "Copy details"),
        ]),
        "restart_refused_busy"
        | "restart_refused_starting"
        | "restart_refused_editor_holds_pane" => choice_actions(&[
            ("interrupt_restart", "Interrupt and restart"),
            ("status", "Show status"),
            ("copy", "Copy details"),
        ]),
        _ => Vec::new(),
    };
    let level = if actions.is_empty() { "info" } else { "warn" };
    let mut notice = json!({
        "kind": kind,
        "level": level,
        "silent": false,
        "summary": summary,
        "actions": actions,
    });
    if let Some(queued) = output.get("clear_queued") {
        if let Some(rearmed) = queued.get("rearmed") {
            notice["rearmed"] = rearmed.clone();
        }
        if let Some(age) = queued.get("evidence_age_secs") {
            notice["evidenceAgeSecs"] = age.clone();
        }
    }
    Ok(Some(notice))
}

fn choice_actions(pairs: &[(&str, &str)]) -> Vec<Value> {
    pairs
        .iter()
        .map(|(id, label)| json!({"id": id, "label": label}))
        .collect()
}

/// Derive columns and, when the snapshot is complete and names a file,
/// publish them with `observe_json`. Incomplete evidence publishes nothing.
pub(crate) fn publish_nvim_surface(project_root: &Path, evidence: &Value) -> Result<Value> {
    let request = json!({ "derivation": "nvim_winlayout", "input": evidence });
    let derived = agent_doc_editor_surface_io::derive_editor_from_json(&request.to_string())
        .context("nvim_winlayout")?;
    let output = derived.get("output").cloned().unwrap_or(json!({}));
    let complete = output
        .get("complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let columns_json = output.get("columns").cloned().unwrap_or(json!([]));
    let columns: Vec<agent_doc_editor_surface::SurfaceColumn> =
        serde_json::from_value(columns_json.clone()).unwrap_or_default();
    let has_file = columns
        .iter()
        .any(|column| column.files.iter().any(|file| !file.is_empty()));
    if !complete || !has_file {
        return Ok(json!({
            "complete": complete,
            "published": false,
            "columns": columns_json,
        }));
    }
    let focus = output
        .get("focus")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .or_else(|| {
            columns
                .iter()
                .flat_map(|column| column.files.iter())
                .find(|file| !file.is_empty())
                .cloned()
        })
        .unwrap_or_default();
    let visible = columns
        .iter()
        .flat_map(|column| column.files.iter().filter(|file| !file.is_empty()).cloned())
        .collect::<Vec<_>>();
    let surface = agent_doc_editor_surface::EditorSurface {
        focused: focus.clone(),
        visible: visible.clone(),
        open: visible,
        columns,
        column_order: agent_doc_editor_surface::SurfaceColumnOrder::Editor,
        ..agent_doc_editor_surface::EditorSurface::default()
    };
    let published = agent_doc_editor_surface_io::observe_json(
        project_root,
        &serde_json::to_string(&surface).unwrap_or_else(|_| "{}".to_string()),
    )
    .is_ok();
    Ok(json!({
        "complete": true,
        "published": published,
        "columns": columns_json,
        "focus": focus,
    }))
}

/// Manual sync. Refuses an incomplete or empty snapshot, so it never waits
/// on a JetBrains measured-layout lease.
pub(crate) fn sync_measured(project_root: &Path, evidence: &Value) -> Result<Value> {
    let request = json!({ "derivation": "nvim_winlayout", "input": evidence });
    let derived = agent_doc_editor_surface_io::derive_editor_from_json(&request.to_string())
        .context("nvim_winlayout")?;
    let output = derived.get("output").cloned().unwrap_or(json!({}));
    if output.get("complete").and_then(Value::as_bool) != Some(true) {
        anyhow::bail!("incomplete layout");
    }
    let columns: Vec<agent_doc_editor_surface::SurfaceColumn> =
        serde_json::from_value(output.get("columns").cloned().unwrap_or(json!([])))?;
    let joined = columns
        .iter()
        .map(|column| {
            column
                .files
                .iter()
                .filter(|file| !file.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|column| !column.is_empty())
        .collect::<Vec<_>>();
    let focus = output
        .get("focus")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_string);
    agent_doc_controller_io::project_controller::sync_measured_layout(project_root, joined, focus)?;
    Ok(json!({ "synced": true }))
}

pub(crate) fn document_outline(source: &str) -> Value {
    let request = json!({
        "derivation": "document_prompts",
        "input": { "source": source }
    });
    match agent_doc_editor_surface_io::derive_editor_from_json(&request.to_string()) {
        Ok(value) => value.get("output").cloned().unwrap_or(json!({})),
        Err(error) => json!({ "error": error.to_string() }),
    }
}

#[cfg(test)]
mod tests {
    use super::{deferred_clear_should_notify, input_required_should_notify};

    #[test]
    fn clear_epoch_seeds_once_and_notifies_on_the_next_epoch() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        assert!(!deferred_clear_should_notify(root, "doc", Some(1)));
        assert!(!deferred_clear_should_notify(root, "doc", Some(1)));
        assert!(deferred_clear_should_notify(root, "doc", Some(2)));
        assert!(!deferred_clear_should_notify(root, "doc", Some(2)));
        assert!(!deferred_clear_should_notify(root, "doc", None));
        assert!(!deferred_clear_should_notify(root, "doc", Some(2)));
    }

    #[test]
    fn input_required_notifies_on_the_rising_edge_only() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        assert!(!input_required_should_notify(root, "doc", false));
        assert!(input_required_should_notify(root, "doc", true));
        assert!(!input_required_should_notify(root, "doc", true));
        assert!(!input_required_should_notify(root, "doc", false));
        assert!(input_required_should_notify(root, "doc", true));
    }
}
