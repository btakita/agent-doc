//! Generate host-neutral Lazily View revisions using only controller-owned action maps.
//! The editor keeps its native control instances and checks the scoped event receipt before dispatch.

use anyhow::{Result, anyhow, ensure};
use lazily::{Context, view::View};
use serde::Deserialize;
use serde_json::{Value, json};

const REPOSITORY_EXPLORER: &str = include_str!("generated_view/repository-explorer.json");
const DIFF_REVIEW: &str = include_str!("generated_view/diff-review.json");

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Panel {
    Explorer,
    DiffReview,
}

#[derive(Deserialize)]
pub(crate) struct Evidence {
    panel: Panel,
    #[serde(default)]
    results: Vec<Row>,
    #[serde(default)]
    related: Vec<Row>,
    #[serde(default)]
    selection: bool,
    #[serde(default)]
    session: bool,
    #[serde(default)]
    answer: bool,
    #[serde(default)]
    changes: String,
    #[serde(default)]
    preview: Option<String>,
}

#[derive(Deserialize)]
struct Row {
    id: String,
    text: String,
}

pub(crate) fn derive(evidence: Evidence) -> Result<Value> {
    let (template, groups) = match evidence.panel {
        Panel::Explorer => (
            REPOSITORY_EXPLORER,
            vec![
                ("results", evidence.results, "select"),
                ("related", evidence.related, "openLink"),
            ],
        ),
        Panel::DiffReview => (
            DIFF_REVIEW,
            vec![("diff-files", changed_files(&evidence.changes)?, "openDiff")],
        ),
    };
    let mut frame: Value = serde_json::from_str(template)?;
    let nodes = frame["definition"]["nodes"]
        .as_object_mut()
        .ok_or_else(|| anyhow!("Generated View must define nodes"))?;
    let mut actions = Vec::new();
    for (group, rows, action) in groups {
        let mut order = Vec::new();
        for row in rows {
            ensure!(
                !row.id.is_empty() && !nodes.contains_key(&row.id),
                "Invalid generated View row ID {:?}",
                row.id
            );
            order.push(row.id.clone());
            nodes.insert(row.id.clone(), json!({"role": "button", "text": row.text}));
            actions.push((row.id, json!({"activate": action})));
        }
        nodes.get_mut(group).expect("generated View list")["children"] = json!(order);
    }
    match evidence.panel {
        Panel::Explorer => {
            for (id, enabled) in [
                ("submit-question", evidence.selection),
                ("open-source", evidence.selection),
                ("open-session", evidence.session),
                ("open-answer", evidence.answer),
            ] {
                nodes.get_mut(id).expect("generated Explorer control")["disabled"] =
                    json!(!enabled);
            }
        }
        Panel::DiffReview => {
            nodes
                .get_mut("refresh-diff")
                .expect("generated Diff Review control")["disabled"] = json!(!evidence.session);
            if let Some(preview) = evidence.preview {
                nodes
                    .get_mut("diff-preview")
                    .expect("generated Diff Review preview")["text"] = json!(preview);
            }
        }
    }
    for (id, handler) in actions {
        frame["actions"][id] = handler;
    }
    // #stategraphjoin-allow: The controller sends observed data in each request.
    // Installing this pure projection validates the definition before a host
    // atomically replaces its current revision. There is no I/O or durable state.
    let context = Context::new();
    let view = View::install(&context, &frame["definition"]).map_err(|error| anyhow!("{error}"))?;
    // Evaluate the expressions before exposing a definition to either host.
    view.expressions_json(&context);
    Ok(frame)
}

fn changed_files(changes: &str) -> Result<Vec<Row>> {
    if changes.is_empty() {
        return Ok(vec![]);
    }
    let entries = changes
        .strip_suffix('\0')
        .ok_or_else(|| anyhow!("Expected NUL-delimited Git paths"))?;
    entries
        .split('\0')
        .map(|path| {
            ensure!(!path.is_empty(), "Git reported an empty changed path");
            Ok(Row {
                id: format!("diff-file:{path}"),
                text: path.into(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::derive_editor_from_json;

    fn project(input: Value) -> Value {
        derive_editor_from_json(
            &json!({"derivation": "generated_view", "input": input}).to_string(),
        )
        .unwrap()["output"]
            .clone()
    }

    #[test]
    fn both_panels_share_view_shape_and_bind_only_controller_actions() {
        let explorer = project(json!({
            "panel": "explorer",
            "results": [{"id": "results:a", "text": "One"}],
            "related": [{"id": "related:a", "text": "Two"}],
        }));
        assert_eq!(
            explorer["definition"]["nodes"]["results"]["children"],
            json!(["results:a"])
        );
        assert_eq!(explorer["definition"]["nodes"]["question"]["role"], "field");
        assert_eq!(
            explorer["definition"]["nodes"]["submit-question"]["disabled"],
            true
        );
        assert_eq!(explorer["actions"]["related:a"]["activate"], "openLink");
        assert_eq!(explorer["bindings"], json!({}));

        let review = project(json!({
            "panel": "diff_review", "session": true,
            "changes": "src/two files.rs\0src/name\npart.rs\0",
        }));
        assert_eq!(
            review["definition"]["nodes"]["diff-files"]["children"],
            json!(["diff-file:src/two files.rs", "diff-file:src/name\npart.rs"])
        );
        assert_eq!(
            review["actions"]["diff-file:src/name\npart.rs"]["activate"],
            "openDiff"
        );
        assert_eq!(
            review["definition"]["nodes"]["refresh-diff"]["disabled"],
            false
        );
    }

    #[test]
    fn untrusted_rows_cannot_overwrite_a_static_control() {
        let evidence = serde_json::from_value(json!({
            "panel": "explorer",
            "results": [{"id": "submit-question", "text": "Overwrite"}],
        }))
        .unwrap();
        assert!(
            derive(evidence)
                .unwrap_err()
                .to_string()
                .contains("Invalid generated View row ID")
        );
    }
}
