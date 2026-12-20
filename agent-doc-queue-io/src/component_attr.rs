//! Opening-marker attribute mutation on ANY named component (`#componentattr`).
//!
//! `queue attr` edits queue markers, and `backlog`/`review set-attr` edit a
//! small fixed vocabulary on tracked-work markers. Nothing else could reach an
//! opening marker, so a misplaced attribute such as `preset=#goal go` on
//! `## Active <!-- agent:active ... -->` could only be removed by hand-editing a
//! document that may be open in a live editor. This command is the general
//! route.
//!
//! Like [`crate::queue_attr`], it is a read/plan/CAS-write transaction: the
//! planner is pure, and [`edit_with_effects`] holds the queue-edit lease and
//! submits the exact source/target pair to the editor/CRDT convergence path.
//! A queue component (`agent:run` / `agent:queue` / `agent:loop`) delegates to
//! the queue planner, so queue graph and schedule validation stay in one owner.

use std::collections::BTreeSet;
use std::path::Path;

use agent_doc_element::element;
use anyhow::{Context, Result, bail};

use crate::queue_attr::{QueueAttrSet, plan_queue_attr_edit};
use crate::queue_cmd::QueueCommandEffects;

/// Which component's opening marker to edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentSelector {
    /// Component name, with or without the `agent:` prefix (`active`,
    /// `agent:backlog`, `run`).
    pub component: String,
    /// Narrow to the component whose `id` attribute equals this value. For a
    /// queue component this is the canonical queue id.
    pub id: Option<String>,
    /// 1-based position among the matching components, required when more
    /// than one matches.
    pub occurrence: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentAttrEditPlan {
    pub target_content: String,
    pub changed: bool,
    /// Canonical component name (`queue` for `agent:run`).
    pub component: String,
    /// 1-based document line of the selected opening marker.
    pub line: usize,
    /// The opening marker before and after the edit (without trailing newline).
    pub before_marker: String,
    pub after_marker: String,
}

fn marker_line(content: &str, offset: usize) -> usize {
    content[..offset].matches('\n').count() + 1
}

fn trim_marker(marker: &str) -> String {
    marker.trim_end_matches(['\n', '\r']).to_string()
}

fn component_sequence(components: &[element::Component]) -> Vec<(String, Option<String>)> {
    components
        .iter()
        .map(|component| (component.name.clone(), component.attrs.get("id").cloned()))
        .collect()
}

fn warning_issues(content: &str) -> BTreeSet<String> {
    agent_doc_queue::component_attrs::component_attr_warning(content)
        .map(|warning| warning.issues.into_iter().collect())
        .unwrap_or_default()
}

fn validate_mutations(sets: &[QueueAttrSet], removes: &[String]) -> Result<()> {
    if sets.is_empty() && removes.is_empty() {
        bail!("component attr: provide at least one `--set KEY[=VALUE]` or `--remove KEY`");
    }
    let mut seen = BTreeSet::new();
    for key in sets
        .iter()
        .map(|set| set.key.as_str())
        .chain(removes.iter().map(|key| key.trim()))
    {
        if key.is_empty() {
            bail!("component attr: empty attribute name");
        }
        if !seen.insert(key) {
            bail!("component attr: attribute `{key}` is mutated more than once");
        }
    }
    Ok(())
}

fn normalize_component_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    let name = name.strip_prefix("agent:").unwrap_or(name);
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
    {
        bail!(
            "component attr: `{raw}` is not a component name (use e.g. `active` or `agent:backlog`)"
        );
    }
    Ok(element::canonical_component_name(name).to_string())
}

/// Plan one opening-marker edit. Pure: every byte outside the selected marker
/// is preserved, and the successor must keep the component sequence and
/// introduce no new component-attribute warning.
pub fn plan_component_attr_edit(
    current: &str,
    selector: &ComponentSelector,
    sets: &[QueueAttrSet],
    removes: &[String],
) -> Result<ComponentAttrEditPlan> {
    validate_mutations(sets, removes)?;
    let name = normalize_component_name(&selector.component)?;
    let components =
        element::parse(current).context("component attr: parse document components")?;

    if name == element::QUEUE_COMPONENT {
        return plan_queue_component(current, &components, selector, sets, removes);
    }

    let matches = components
        .iter()
        .filter(|component| component.name == name)
        .filter(|component| {
            selector
                .id
                .as_deref()
                .is_none_or(|id| component.attrs.get("id").map(String::as_str) == Some(id))
        })
        .collect::<Vec<_>>();
    let label = match &selector.id {
        Some(id) => format!("`agent:{name} id=\"{id}\"`"),
        None => format!("`agent:{name}`"),
    };
    let target = match (matches.as_slice(), selector.occurrence) {
        ([], _) => bail!("component attr: no {label} component in this document"),
        (_, Some(0)) => bail!("component attr: `--occurrence` is 1-based"),
        (found, Some(occurrence)) => *found.get(occurrence - 1).ok_or_else(|| {
            anyhow::anyhow!(
                "component attr: `--occurrence {occurrence}` but the document has {} {label} component(s)",
                found.len()
            )
        })?,
        ([only], None) => *only,
        (found, None) => {
            let candidates = found
                .iter()
                .enumerate()
                .map(|(index, component)| {
                    format!(
                        "--occurrence {} (line {}: {})",
                        index + 1,
                        marker_line(current, component.open_start),
                        trim_marker(&current[component.open_start..component.open_end])
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            bail!(
                "component attr: {} {label} components match; refusing an ambiguous target. Pick one with {candidates}",
                found.len()
            )
        }
    };

    let marker = &current[target.open_start..target.open_end];
    let mut next_marker = marker.to_string();
    for key in removes {
        next_marker = element::unset_open_marker_attr(&next_marker, key.trim())
            .with_context(|| format!("component attr: remove `{}`", key.trim()))?;
    }
    for set in sets {
        next_marker = element::set_open_marker_attr(&next_marker, &set.key, set.value.as_deref())
            .with_context(|| format!("component attr: set `{}`", set.key))?;
    }
    let line = marker_line(current, target.open_start);
    if next_marker == marker {
        return Ok(ComponentAttrEditPlan {
            target_content: current.to_string(),
            changed: false,
            component: name,
            line,
            before_marker: trim_marker(marker),
            after_marker: trim_marker(marker),
        });
    }

    let mut target_content = String::with_capacity(current.len() + next_marker.len());
    target_content.push_str(&current[..target.open_start]);
    target_content.push_str(&next_marker);
    target_content.push_str(&current[target.open_end..]);

    // The successor is the validation evidence: it must keep every component
    // (names, ids, order) and must not add an attribute the warning policy
    // reports as ignored, misplaced, or malformed.
    let next_components =
        element::parse(&target_content).context("component attr: parse successor components")?;
    if component_sequence(&next_components) != component_sequence(&components) {
        bail!("component attr: the edit would change the document's component sequence");
    }
    let before = warning_issues(current);
    let introduced = warning_issues(&target_content)
        .into_iter()
        .filter(|issue| !before.contains(issue))
        .collect::<Vec<_>>();
    if !introduced.is_empty() {
        bail!(
            "component attr: refusing an attribute that would be ignored or invalid on {label}: {}",
            introduced.join("; ")
        );
    }

    Ok(ComponentAttrEditPlan {
        target_content,
        changed: true,
        component: name,
        line,
        before_marker: trim_marker(marker),
        after_marker: trim_marker(&next_marker),
    })
}

/// A queue component resolves through the canonical queue graph (`--id`), so
/// the queue planner owns vocabulary, graph, and schedule validation.
fn plan_queue_component(
    current: &str,
    components: &[element::Component],
    selector: &ComponentSelector,
    sets: &[QueueAttrSet],
    removes: &[String],
) -> Result<ComponentAttrEditPlan> {
    if selector.occurrence.is_some() {
        bail!("component attr: select a queue component by `--id <QUEUE_ID>`, not `--occurrence`");
    }
    let queue_id = match &selector.id {
        Some(id) => id.clone(),
        None => {
            let graph = agent_doc_queue::queue_graph::QueueGraph::parse(current, components)
                .map_err(anyhow::Error::new)?;
            match graph.blocks() {
                [] => bail!("component attr: no queue component in this document"),
                [only] => only.id.clone(),
                many => bail!(
                    "component attr: {} queue components match; refusing an ambiguous target. Pick one with --id {}",
                    many.len(),
                    many.iter()
                        .map(|block| format!("`{}`", block.id))
                        .collect::<Vec<_>>()
                        .join(" / ")
                ),
            }
        }
    };
    let plan = plan_queue_attr_edit(current, &queue_id, sets, removes)
        .map_err(|error| anyhow::anyhow!("component attr: {error:#}"))?;
    let graph = agent_doc_queue::queue_graph::QueueGraph::parse(current, components)
        .map_err(anyhow::Error::new)?;
    let block = graph
        .blocks()
        .iter()
        .find(|block| block.occurrence == plan.occurrence)
        .ok_or_else(|| anyhow::anyhow!("component attr: selected queue disappeared"))?;
    let open_start = block.component.open_start;
    let before_marker = trim_marker(&current[open_start..block.component.open_end]);
    let after_marker = if plan.changed {
        let next_components = element::parse(&plan.target_content)?;
        let next_graph =
            agent_doc_queue::queue_graph::QueueGraph::parse(&plan.target_content, &next_components)
                .map_err(anyhow::Error::new)?;
        next_graph
            .blocks()
            .iter()
            .find(|block| block.occurrence == plan.occurrence)
            .map(|block| {
                trim_marker(
                    &plan.target_content[block.component.open_start..block.component.open_end],
                )
            })
            .unwrap_or_default()
    } else {
        before_marker.clone()
    };
    Ok(ComponentAttrEditPlan {
        target_content: plan.target_content,
        changed: plan.changed,
        component: element::QUEUE_COMPONENT.to_string(),
        line: marker_line(current, open_start),
        before_marker,
        after_marker,
    })
}

/// Apply the edit through the queue-edit lease and the CAS-safe editor/CRDT
/// write boundary. `dry_run` plans from the same authority read and writes
/// nothing.
pub fn edit_with_effects(
    effects: &impl QueueCommandEffects,
    file: &Path,
    selector: &ComponentSelector,
    sets: &[QueueAttrSet],
    removes: &[String],
    dry_run: bool,
) -> Result<ComponentAttrEditPlan> {
    let _queue_edit_guard = (!dry_run)
        .then(|| crate::queue_edit_owner::QueueEditGuard::acquire(file))
        .transpose()?;
    let current = effects.current_document_content(file, "component_attr")?;
    let plan = plan_component_attr_edit(&current, selector, sets, removes)
        .with_context(|| format!("{}: component attr refused", file.display()))?;
    if !plan.changed || dry_run {
        return Ok(plan);
    }
    effects.converge_document_or_disk(file, &plan.target_content, &current, "component_attr")?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "component_attr_applied component={} line={} source_hash={} target_hash={}",
            plan.component,
            plan.line,
            agent_doc_hash::content_hash(&current),
            agent_doc_hash::content_hash(&plan.target_content),
        ),
    );
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sdk-dev.md shape that motivated `#componentattr`: queue-only attrs
    /// on `agent:active` in a document with two queues.
    const SDK_DEV: &str = concat!(
        "# sdk\n\n",
        "## Active <!-- agent:active priority preset=#sdk-release-goal go -->\n",
        "- item\n",
        "<!-- /agent:active -->\n\n",
        "## scratch <!-- agent:run id=\"scratch\" subagents go -->\n",
        "- do [#a]\n",
        "<!-- /agent:run -->\n\n",
        "## main <!-- agent:run id=\"main\" subagents preset=\"#ip\" -->\n",
        "- do [#b]\n",
        "<!-- /agent:run -->\n",
    );

    fn selector(component: &str) -> ComponentSelector {
        ComponentSelector {
            component: component.to_string(),
            id: None,
            occurrence: None,
        }
    }

    #[test]
    fn removes_bare_flag_and_valued_attr_from_active_preserving_every_other_byte() {
        let plan = plan_component_attr_edit(
            SDK_DEV,
            &selector("active"),
            &[],
            &["preset".into(), "go".into()],
        )
        .unwrap();
        assert!(plan.changed);
        assert_eq!(plan.line, 3);
        assert_eq!(
            plan.target_content,
            SDK_DEV.replace(
                "<!-- agent:active priority preset=#sdk-release-goal go -->",
                "<!-- agent:active priority -->"
            )
        );
        assert_eq!(plan.after_marker, "<!-- agent:active priority -->");
        // The misplaced-attr question that motivated the command is gone.
        assert!(
            agent_doc_queue::marker_attr_reconcile::reconcile_marker_attrs(&plan.target_content)
                .questions()
                .next()
                .is_none()
        );
        // Idempotent: a second run is a no-op.
        let again = plan_component_attr_edit(
            &plan.target_content,
            &selector("agent:active"),
            &[],
            &["preset".into(), "go".into()],
        )
        .unwrap();
        assert!(!again.changed);
        assert_eq!(again.target_content, plan.target_content);
    }

    #[test]
    fn the_printed_preflight_fix_command_resolves_to_this_edit() {
        let question = agent_doc_queue::marker_attr_reconcile::reconcile_marker_attrs(SDK_DEV)
            .questions()
            .next()
            .expect("several queues must ask")
            .to_string();
        assert!(
            question.contains(
                "agent-doc component attr <FILE> --component active --remove preset --remove go"
            ),
            "{question}"
        );
    }

    #[test]
    fn refuses_setting_a_queue_only_attribute_on_a_non_queue_component() {
        let cleaned = SDK_DEV.replace(" preset=#sdk-release-goal go", "");
        let error = plan_component_attr_edit(
            &cleaned,
            &selector("active"),
            &[QueueAttrSet::parse("go").unwrap()],
            &[],
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("would be ignored or invalid"),
            "{error:#}"
        );
        let typo = plan_component_attr_edit(
            &cleaned,
            &selector("active"),
            &[QueueAttrSet::parse("priorty").unwrap()],
            &[],
        )
        .unwrap_err();
        assert!(format!("{typo:#}").contains("not a recognized component attribute"));
    }

    #[test]
    fn sets_a_recognized_attribute_and_keeps_order() {
        let content = "<!-- agent:backlog -->\n- [ ] [#x] a\n<!-- /agent:backlog -->\n";
        let plan = plan_component_attr_edit(
            content,
            &selector("backlog"),
            &[QueueAttrSet::parse("priority").unwrap()],
            &[],
        )
        .unwrap();
        assert_eq!(
            plan.target_content,
            "<!-- agent:backlog priority -->\n- [ ] [#x] a\n<!-- /agent:backlog -->\n"
        );
    }

    #[test]
    fn ambiguous_missing_and_out_of_range_targets_refuse() {
        let two = "<!-- agent:active go -->\n<!-- /agent:active -->\n<!-- agent:active go -->\n<!-- /agent:active -->\n";
        let error =
            plan_component_attr_edit(two, &selector("active"), &[], &["go".into()]).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("ambiguous"), "{message}");
        assert!(
            message.contains("--occurrence 1 (line 1")
                && message.contains("--occurrence 2 (line 3"),
            "{message}"
        );

        let second = plan_component_attr_edit(
            two,
            &ComponentSelector {
                occurrence: Some(2),
                ..selector("active")
            },
            &[],
            &["go".into()],
        )
        .unwrap();
        assert_eq!(
            second.target_content,
            "<!-- agent:active go -->\n<!-- /agent:active -->\n<!-- agent:active -->\n<!-- /agent:active -->\n"
        );

        for (sel, needle) in [
            (selector("icebox"), "no `agent:icebox`"),
            (
                ComponentSelector {
                    occurrence: Some(3),
                    ..selector("active")
                },
                "--occurrence 3",
            ),
            (
                ComponentSelector {
                    occurrence: Some(0),
                    ..selector("active")
                },
                "1-based",
            ),
            (selector("bad name"), "not a component name"),
        ] {
            let error = plan_component_attr_edit(two, &sel, &[], &["go".into()]).unwrap_err();
            assert!(format!("{error:#}").contains(needle), "{needle}: {error:#}");
        }
        assert!(plan_component_attr_edit(two, &selector("active"), &[], &[]).is_err());
        assert!(
            plan_component_attr_edit(
                two,
                &selector("active"),
                &[QueueAttrSet::parse("go").unwrap()],
                &["go".into()]
            )
            .is_err()
        );
    }

    #[test]
    fn queue_components_delegate_to_the_queue_planner_by_id() {
        let error =
            plan_component_attr_edit(SDK_DEV, &selector("run"), &[], &["go".into()]).unwrap_err();
        assert!(
            format!("{error:#}").contains("--id `scratch` / `main`"),
            "{error:#}"
        );
        let plan = plan_component_attr_edit(
            SDK_DEV,
            &ComponentSelector {
                id: Some("main".into()),
                ..selector("agent:run")
            },
            &[QueueAttrSet::parse("preset=#sdk-release-goal").unwrap()],
            &[],
        )
        .unwrap();
        assert!(plan.changed);
        assert_eq!(plan.component, "queue");
        assert_eq!(plan.line, 11);
        assert!(
            plan.after_marker
                .contains("<!-- agent:run id=main subagents preset=#sdk-release-goal -->"),
            "{}",
            plan.after_marker
        );
        // Queue vocabulary stays owned by the queue planner.
        assert!(
            plan_component_attr_edit(
                SDK_DEV,
                &ComponentSelector {
                    id: Some("main".into()),
                    ..selector("queue")
                },
                &[QueueAttrSet::parse("intervaal=1h").unwrap()],
                &[],
            )
            .is_err()
        );
    }
}
