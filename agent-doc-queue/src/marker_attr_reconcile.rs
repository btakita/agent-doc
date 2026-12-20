//! Binary-owned reconciliation of legacy and misplaced queue marker attributes.
//!
//! Two marker shapes are unambiguous operator intent that the parser already
//! understands, so queue maintenance repairs them instead of asking the
//! operator to hand-edit a live document:
//!
//! - the compatibility spelling `subagent` on `agent:queue` / `agent:run` /
//!   `agent:loop` (or a bare `subagent` on `agent:exchange`) is rewritten in
//!   place to the canonical `subagents`, keeping its value and position;
//! - the queue start control (`go`, alias `start`) and the prompt default
//!   `preset` (alias `presets`) written on `agent:active`, where they do
//!   nothing, move onto the document's one queue marker.
//!
//! When the move target is not provable (no queue, several queues, a queue that
//! is stopped, or a queue that already carries a different preset), nothing is
//! rewritten and the plan carries one precise operator question instead. The
//! caller owns persistence: preflight queue maintenance applies the returned
//! content through its normal authority write, and `component_attrs` turns the
//! question into the `misplaced_component_attr` warning text.

use agent_doc_element::element::{self, Component};

fn queue_tag_token_key(token: &str) -> &str {
    token.split_once('=').map(|(key, _)| key).unwrap_or(token)
}

/// What one `agent:active` marker's misplaced queue attributes resolve to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveAttrOutcome {
    /// The attributes move onto (or are already present on) `target`.
    Moved { keys: Vec<String>, target: String },
    /// The target is ambiguous; the marker is left unchanged.
    Question { keys: Vec<String>, question: String },
}

/// The result of planning marker-attribute reconciliation over a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarkerAttrReconciliation {
    /// The reconciled document, or `None` when nothing changes.
    pub content: Option<String>,
    /// Human-readable descriptions of each applied rewrite.
    pub applied: Vec<String>,
    /// One entry per `agent:active` marker carrying misplaced queue attributes.
    pub active: Vec<ActiveAttrOutcome>,
}

impl MarkerAttrReconciliation {
    /// Operator questions for markers that were left unchanged.
    pub fn questions(&self) -> impl Iterator<Item = &str> {
        self.active.iter().filter_map(|outcome| match outcome {
            ActiveAttrOutcome::Question { question, .. } => Some(question.as_str()),
            ActiveAttrOutcome::Moved { .. } => None,
        })
    }
}

/// Keys on `agent:active` that this reconciliation moves onto a queue marker.
pub fn is_active_misplaced_queue_attr(key: &str) -> bool {
    matches!(key, "go" | "start") || is_macro_attr(key)
}

/// The prompt-default macro attribute and its permanent `preset` aliases.
fn is_macro_attr(key: &str) -> bool {
    matches!(key, "macro" | "preset" | "presets")
}

struct MarkerTag {
    tokens: Vec<String>,
    tail: String,
}

impl MarkerTag {
    fn read(marker: &str) -> Option<Self> {
        let (tokens, tail) = element::normalized_queue_tag_tokens(marker)?;
        Some(Self {
            tokens,
            tail: tail.to_string(),
        })
    }

    fn render(&self) -> String {
        format!("<!-- {} -->{}", self.tokens.join(" "), self.tail)
    }

    /// Attribute tokens, excluding the leading `agent:<name>` token.
    fn attrs(&self) -> impl Iterator<Item = (usize, &str)> {
        self.tokens
            .iter()
            .enumerate()
            .skip(1)
            .map(|(index, token)| (index, token.as_str()))
    }

    fn find(&self, keys: &[&str]) -> Option<(usize, &str)> {
        self.attrs()
            .find(|(_, token)| keys.contains(&queue_tag_token_key(token)))
    }
}

fn token_value(token: &str) -> &str {
    let value = token.split_once('=').map(|(_, value)| value).unwrap_or("");
    let value = value.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

fn same_preset(left: &str, right: &str) -> bool {
    left.split_whitespace().eq(right.split_whitespace())
}

fn subagents_value_is_valid(component: &Component, token: &str) -> bool {
    let value = token_value(token);
    match component.name.as_str() {
        "queue" => crate::subagent_intent::parse_queue_subagents_value(value).is_ok(),
        "exchange" => value.trim().is_empty(),
        _ => false,
    }
}

/// Rename `subagent` to `subagents` on one queue/exchange marker. Returns the
/// rewritten tag when anything changed.
fn reconcile_subagent_spelling(component: &Component, tag: &mut MarkerTag) -> bool {
    if !matches!(component.name.as_str(), "queue" | "exchange") {
        return false;
    }
    let Some((alias_index, alias)) = tag
        .attrs()
        .find(|(_, token)| {
            crate::subagent_intent::is_queue_subagents_compat_alias(queue_tag_token_key(token))
        })
        .map(|(index, token)| (index, token.to_string()))
    else {
        return false;
    };
    if !subagents_value_is_valid(component, &alias) {
        // An invalid value is reported by the attribute warning; renaming it
        // would hide the operator's spelling without fixing the value.
        return false;
    }
    match tag
        .find(&["subagents"])
        .map(|(index, token)| (index, token.to_string()))
    {
        // Both spellings present: drop the alias only when it says the same
        // thing. Different capacities are a real disagreement the warning owns.
        Some((_, canonical)) => {
            if token_value(&canonical).trim() != token_value(&alias).trim() {
                return false;
            }
            tag.tokens.remove(alias_index);
        }
        None => {
            let rest = &alias[queue_tag_token_key(&alias).len()..];
            tag.tokens[alias_index] = format!("subagents{rest}");
        }
    }
    true
}

fn marker_label(component: &Component, tag: &MarkerTag, queue_id: Option<&str>) -> String {
    let name = tag
        .tokens
        .first()
        .map(String::as_str)
        .unwrap_or(component.name.as_str());
    match queue_id {
        Some(id) => format!("`{name} id=\"{id}\"`"),
        None => format!("`{name}`"),
    }
}

fn quote_keys(tokens: &[String]) -> String {
    tokens
        .iter()
        .map(|token| format!("`{token}`"))
        .collect::<Vec<_>>()
        .join(" and ")
}

/// Plan reconciliation over `content`. Pure: the caller persists
/// [`MarkerAttrReconciliation::content`] through the document authority.
pub fn reconcile_marker_attrs(content: &str) -> MarkerAttrReconciliation {
    let Ok(components) = element::parse(content) else {
        return MarkerAttrReconciliation::default();
    };
    let mut tags: Vec<Option<MarkerTag>> = components
        .iter()
        .map(|component| {
            content
                .get(component.open_start..component.open_end)
                .and_then(MarkerTag::read)
        })
        .collect();
    let mut changed = vec![false; components.len()];
    let mut applied = Vec::new();
    let mut active = Vec::new();

    for (index, component) in components.iter().enumerate() {
        let Some(tag) = tags[index].as_mut() else {
            continue;
        };
        if reconcile_subagent_spelling(component, tag) {
            changed[index] = true;
            applied.push(format!(
                "renamed legacy `subagent` to `subagents` on `{}`",
                tag.tokens
                    .first()
                    .map(String::as_str)
                    .unwrap_or("agent:queue")
            ));
        }
    }

    let queue_indices = components
        .iter()
        .enumerate()
        .filter(|(_, component)| component.name == "queue")
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let queue_ids = crate::queue_set::QueueSet::parse(content, &components)
        .ok()
        .map(|queues| {
            queues
                .blocks()
                .iter()
                .map(|block| (block.component.open_start, block.id.clone()))
                .collect::<std::collections::HashMap<_, _>>()
        })
        .unwrap_or_default();

    for (active_index, component) in components.iter().enumerate() {
        if component.name != "active" {
            continue;
        }
        let Some(active_tag) = tags[active_index].as_ref() else {
            continue;
        };
        let misplaced = active_tag
            .attrs()
            .filter(|(_, token)| is_active_misplaced_queue_attr(queue_tag_token_key(token)))
            .map(|(_, token)| token.to_string())
            .collect::<Vec<_>>();
        if misplaced.is_empty() {
            continue;
        }
        let keys = misplaced
            .iter()
            .map(|token| queue_tag_token_key(token).to_string())
            .collect::<Vec<_>>();
        let shown = quote_keys(&misplaced);
        // `#componentattr`: name the exact commands instead of asking for a
        // hand edit of a marker that may be open in a live editor.
        let remove_command = crate::component_attr_fix::component_attr_remove_command(
            "active",
            crate::component_attr_fix::same_name_occurrence(&components, active_index),
            &keys,
        );
        let move_command = crate::component_attr_fix::queue_attr_set_command(
            crate::component_attr_fix::QUEUE_ID_PLACEHOLDER,
            &misplaced
                .iter()
                .map(|token| {
                    let key = queue_tag_token_key(token).to_string();
                    let value = token.contains('=').then(|| token_value(token).to_string());
                    (key, value)
                })
                .collect::<Vec<_>>(),
        );
        let ask = |reason: String| ActiveAttrOutcome::Question {
            keys: keys.clone(),
            question: format!(
                "{shown} on `agent:active` do nothing there and agent-doc cannot tell which queue they belong on ({reason}). Which queue marker should carry them? Move them onto that marker with `{move_command}`, then delete them from `agent:active` with `{remove_command}` (or run only the delete to drop them)"
            ),
        };

        let control = misplaced
            .iter()
            .find(|token| matches!(queue_tag_token_key(token), "go" | "start"))
            .cloned();
        let presets = misplaced
            .iter()
            .filter(|token| is_macro_attr(queue_tag_token_key(token)))
            .cloned()
            .collect::<Vec<_>>();
        let preset = match presets.as_slice() {
            [] => None,
            [only] => Some(only.clone()),
            [first, rest @ ..] => {
                if rest
                    .iter()
                    .any(|other| !same_preset(token_value(first), token_value(other)))
                {
                    active.push(ask("its `macro`/`preset` spellings disagree".to_string()));
                    continue;
                }
                Some(first.clone())
            }
        };
        if preset
            .as_deref()
            .is_some_and(|token| token_value(token).trim().is_empty())
        {
            active.push(ask(
                "an empty `preset` there could mean \"no preset\" or nothing at all".to_string(),
            ));
            continue;
        }

        let target_index = match queue_indices.as_slice() {
            [only] => *only,
            [] => {
                active.push(ask("this document has no queue marker".to_string()));
                continue;
            }
            many => {
                let ids = many
                    .iter()
                    .filter_map(|index| queue_ids.get(&components[*index].open_start))
                    .map(|id| format!("`{id}`"))
                    .collect::<Vec<_>>();
                let listed = if ids.len() == many.len() {
                    format!(": {}", ids.join(", "))
                } else {
                    String::new()
                };
                active.push(ask(format!(
                    "this document has {} queue markers{listed}",
                    many.len()
                )));
                continue;
            }
        };
        let target_component = &components[target_index];
        let Some(target_tag) = tags[target_index].as_ref() else {
            continue;
        };
        let target_label = marker_label(
            target_component,
            target_tag,
            queue_ids
                .get(&target_component.open_start)
                .map(String::as_str)
                .filter(|_| target_component.attrs.contains_key("id")),
        );

        let mut add_to_target = Vec::new();
        if let Some(control) = &control {
            let has_control = target_tag.find(&["go", "start"]).is_some();
            if !has_control {
                if target_tag.find(&["stop", "pause"]).is_some() {
                    active.push(ask(format!(
                        "the only queue, {target_label}, is marked stopped, so moving `{control}` would contradict it"
                    )));
                    continue;
                }
                add_to_target.push(control.clone());
            }
        }
        if let Some(preset) = &preset {
            match target_tag.find(&["macro", "preset", "presets"]) {
                Some((_, existing)) => {
                    if !same_preset(token_value(existing), token_value(preset)) {
                        active.push(ask(format!(
                            "the only queue, {target_label}, already carries `{existing}`"
                        )));
                        continue;
                    }
                }
                None => {
                    // Keep the operator's spelling; `preset` and `presets`
                    // are permanent aliases of `macro`.
                    add_to_target.push(preset.clone());
                }
            }
        }

        let target_tag = tags[target_index].as_mut().expect("target tag was read");
        target_tag.tokens.extend(add_to_target.iter().cloned());
        if !add_to_target.is_empty() {
            changed[target_index] = true;
        }
        let active_tag = tags[active_index].as_mut().expect("active tag was read");
        active_tag
            .tokens
            .retain(|token| !is_active_misplaced_queue_attr(queue_tag_token_key(token)));
        changed[active_index] = true;
        applied.push(if add_to_target.is_empty() {
            format!("removed {shown} from `agent:active`; {target_label} already carries them")
        } else {
            format!("moved {shown} from `agent:active` onto {target_label}")
        });
        active.push(ActiveAttrOutcome::Moved {
            keys,
            target: target_label,
        });
    }

    if !changed.iter().any(|changed| *changed) {
        return MarkerAttrReconciliation {
            content: None,
            applied,
            active,
        };
    }
    let mut rebuilt = String::with_capacity(content.len());
    let mut cursor = 0usize;
    for (index, component) in components.iter().enumerate() {
        if !changed[index] {
            continue;
        }
        let Some(tag) = tags[index].as_ref() else {
            continue;
        };
        rebuilt.push_str(&content[cursor..component.open_start]);
        rebuilt.push_str(&tag.render());
        cursor = component.open_end;
    }
    rebuilt.push_str(&content[cursor..]);
    MarkerAttrReconciliation {
        content: Some(rebuilt),
        applied,
        active,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRONT: &str = "---\nagent_doc_session: test\n---\n\n";

    fn doc(body: &str) -> String {
        format!("{FRONT}{body}")
    }

    #[test]
    fn legacy_subagent_spelling_is_renamed_in_place_on_every_queue() {
        let content = doc(concat!(
            "## a <!-- agent:run id=\"a\" subagent preset=\"x: #ip\" keep -->\n",
            "- do [#one]\n",
            "<!-- /agent:run -->\n\n",
            "## b <!-- agent:run id=\"b\" subagent=3 -->\n",
            "- do [#two]\n",
            "<!-- /agent:run -->\n\n",
            "## c <!-- agent:run id=\"c\" subagents -->\n",
            "<!-- /agent:run -->\n",
        ));
        let plan = reconcile_marker_attrs(&content);
        let updated = plan.content.expect("legacy spelling must be rewritten");
        assert!(
            updated.contains("## a <!-- agent:run id=\"a\" subagents preset=\"x: #ip\" keep -->\n"),
            "{updated}"
        );
        assert!(
            updated.contains("## b <!-- agent:run id=\"b\" subagents=3 -->\n"),
            "{updated}"
        );
        assert!(!updated.contains(" subagent "), "{updated}");
        assert_eq!(plan.applied.len(), 2);
        // The successor carries no compatibility-alias warning.
        let warning = crate::component_attrs::component_attr_warning(&updated);
        assert!(warning.is_none(), "{warning:?}");
        // Idempotent.
        assert_eq!(reconcile_marker_attrs(&updated).content, None);
    }

    #[test]
    fn legacy_subagent_with_conflicting_canonical_value_is_left_for_the_warning() {
        let content = doc(concat!(
            "<!-- agent:queue subagent=2 subagents=4 -->\n",
            "<!-- /agent:queue -->\n",
        ));
        assert_eq!(reconcile_marker_attrs(&content).content, None);
        let same = doc(concat!(
            "<!-- agent:queue subagent subagents -->\n",
            "<!-- /agent:queue -->\n",
        ));
        let updated = reconcile_marker_attrs(&same).content.unwrap();
        assert!(
            updated.contains("<!-- agent:queue subagents -->\n"),
            "{updated}"
        );
    }

    #[test]
    fn invalid_legacy_subagent_value_is_not_renamed() {
        let content = doc(concat!(
            "<!-- agent:queue subagent=0 -->\n",
            "<!-- /agent:queue -->\n",
        ));
        assert_eq!(reconcile_marker_attrs(&content).content, None);
    }

    #[test]
    fn active_go_and_preset_move_onto_the_single_queue() {
        let content = doc(concat!(
            "## Active <!-- agent:active priority preset=#release-goal go -->\n",
            "<!-- /agent:active -->\n\n",
            "## Main <!-- agent:run subagents keep -->\n",
            "- do [#a]\n",
            "<!-- /agent:run -->\n",
        ));
        let plan = reconcile_marker_attrs(&content);
        let updated = plan.content.clone().expect("move must apply");
        assert!(
            updated.contains("## Active <!-- agent:active priority -->\n"),
            "{updated}"
        );
        assert!(
            updated.contains("## Main <!-- agent:run subagents keep go preset=#release-goal -->\n"),
            "{updated}"
        );
        assert_eq!(plan.questions().count(), 0);
        let components = element::parse(&updated).unwrap();
        let queue = components.iter().find(|c| c.name == "queue").unwrap();
        assert_eq!(
            crate::prompt_component_attrs::component_preset(&queue.attrs),
            Some("#release-goal")
        );
        assert!(crate::component_attrs::component_attr_warning(&updated).is_none());
        assert_eq!(reconcile_marker_attrs(&updated).content, None);
    }

    #[test]
    fn macro_spellings_move_and_compare_as_one_attribute() {
        let moved = doc(concat!(
            "<!-- agent:active macro=\"#ship\" -->\n",
            "<!-- /agent:active -->\n",
            "<!-- agent:queue keep -->\n",
            "<!-- /agent:queue -->\n",
        ));
        let updated = reconcile_marker_attrs(&moved).content.unwrap();
        assert!(updated.contains("<!-- agent:active -->\n"), "{updated}");
        assert!(
            updated.contains("<!-- agent:queue keep macro=\"#ship\" -->\n"),
            "{updated}"
        );

        let same = doc(concat!(
            "<!-- agent:active preset=#ship -->\n",
            "<!-- /agent:active -->\n",
            "<!-- agent:queue macro=\"#ship\" -->\n",
            "<!-- /agent:queue -->\n",
        ));
        let updated = reconcile_marker_attrs(&same).content.unwrap();
        assert!(updated.contains("<!-- agent:active -->\n"), "{updated}");
        assert!(
            updated.contains("<!-- agent:queue macro=\"#ship\" -->\n"),
            "{updated}"
        );

        let conflicting = doc(concat!(
            "<!-- agent:active preset=#ship -->\n",
            "<!-- /agent:active -->\n",
            "<!-- agent:queue macro=\"#other\" -->\n",
            "<!-- /agent:queue -->\n",
        ));
        let plan = reconcile_marker_attrs(&conflicting);
        assert_eq!(plan.content, None);
        assert!(
            plan.questions()
                .next()
                .unwrap()
                .contains("macro=\"#other\"")
        );
    }

    #[test]
    fn active_attrs_already_on_the_queue_are_only_removed() {
        let content = doc(concat!(
            "<!-- agent:active start preset=\"#a  #b\" -->\n",
            "<!-- /agent:active -->\n",
            "<!-- agent:queue go preset=\"#a #b\" -->\n",
            "<!-- /agent:queue -->\n",
        ));
        let updated = reconcile_marker_attrs(&content).content.unwrap();
        assert!(updated.contains("<!-- agent:active -->\n"), "{updated}");
        assert!(
            updated.contains("<!-- agent:queue go preset=\"#a #b\" -->\n"),
            "{updated}"
        );
    }

    #[test]
    fn several_queues_leave_active_unchanged_and_ask_one_question() {
        let content = doc(concat!(
            "## Active <!-- agent:active priority preset=#sdk-release-goal go -->\n",
            "<!-- /agent:active -->\n",
            "## scratch <!-- agent:run id=\"scratch\" subagents go -->\n",
            "<!-- /agent:run -->\n",
            "## main <!-- agent:run id=\"main\" subagents preset=\"#ip\" -->\n",
            "<!-- /agent:run -->\n",
        ));
        let plan = reconcile_marker_attrs(&content);
        assert_eq!(plan.content, None);
        let questions = plan.questions().collect::<Vec<_>>();
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert!(
            questions[0].contains("`preset=#sdk-release-goal` and `go` on `agent:active`")
                && questions[0].contains("2 queue markers: `scratch`, `main`")
                && questions[0].contains("Which queue marker should carry them?"),
            "{}",
            questions[0]
        );
        // `#componentattr`: the question names the exact commands, never a
        // hand edit of the marker.
        assert!(
            questions[0].contains(
                "`agent-doc component attr <FILE> --component active --remove preset --remove go`"
            ) && questions[0].contains(
                "`agent-doc queue attr <FILE> --id <QUEUE_ID> --set 'preset=#sdk-release-goal' --set go`"
            ),
            "{}",
            questions[0]
        );
    }

    #[test]
    fn single_queue_with_a_different_preset_or_stop_is_a_question() {
        let conflicting = doc(concat!(
            "<!-- agent:active preset=#goal -->\n",
            "<!-- /agent:active -->\n",
            "<!-- agent:queue preset=\"#other\" -->\n",
            "<!-- /agent:queue -->\n",
        ));
        let plan = reconcile_marker_attrs(&conflicting);
        assert_eq!(plan.content, None);
        let question = plan.questions().next().expect("conflict must ask");
        assert!(
            question.contains("already carries `preset=\"#other\"`"),
            "{question}"
        );

        let explicit_none = doc(concat!(
            "<!-- agent:active preset=#goal -->\n",
            "<!-- /agent:active -->\n",
            "<!-- agent:queue preset=\"\" -->\n",
            "<!-- /agent:queue -->\n",
        ));
        assert_eq!(reconcile_marker_attrs(&explicit_none).content, None);

        let stopped = doc(concat!(
            "<!-- agent:active go -->\n",
            "<!-- /agent:active -->\n",
            "<!-- agent:queue stop -->\n",
            "<!-- /agent:queue -->\n",
        ));
        let plan = reconcile_marker_attrs(&stopped);
        assert_eq!(plan.content, None);
        assert!(plan.questions().next().unwrap().contains("marked stopped"));
    }

    #[test]
    fn subagent_rename_still_applies_when_the_active_move_is_ambiguous() {
        let content = doc(concat!(
            "<!-- agent:active go -->\n",
            "<!-- /agent:active -->\n",
            "<!-- agent:run id=\"a\" subagent -->\n",
            "<!-- /agent:run -->\n",
            "<!-- agent:run id=\"b\" subagents -->\n",
            "<!-- /agent:run -->\n",
        ));
        let plan = reconcile_marker_attrs(&content);
        let updated = plan.content.clone().unwrap();
        assert!(
            updated.contains("<!-- agent:run id=\"a\" subagents -->"),
            "{updated}"
        );
        assert!(updated.contains("<!-- agent:active go -->"), "{updated}");
        assert_eq!(plan.questions().count(), 1);
    }
}
