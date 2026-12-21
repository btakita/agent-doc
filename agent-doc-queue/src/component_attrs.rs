//! Pure component-attribute warning policy for queue-related document markers.
//!
//! This module owns classification for queue-only attributes misplaced on other
//! components, backlog/icebox queue-sync attributes, and component attribute
//! typo warnings. Callers own file IO and warning transport.

use agent_doc_element::element;

use crate::document_queue::BacklogQueueSyncMode;

/// Attributes that are only meaningful on the `agent:queue` component. Seeing
/// one of these on any other component is a misplaced-attribute mistake.
const QUEUE_ONLY_COMPONENT_ATTRS: &[&str] = &[
    "auto",
    "start",
    "go",
    "stop",
    "id",
    "after",
    "model",
    "effort",
    "agent",
    "response",
    crate::queue_auto_clear::QUEUE_CLEAR_ATTR,
    crate::queue_auto_clear::QUEUE_DISABLE_AUTO_CLEAR_ATTR,
    crate::queue_schedule::QUEUE_TIME_ATTR,
    crate::queue_schedule::QUEUE_LOOP_ATTR,
    crate::queue_schedule::QUEUE_KEEP_ATTR,
];

/// Prompt defaults shared by `agent:queue` and `agent:exchange`.
const PROMPT_COMPONENT_ATTRS: &[&str] = &[
    "macro",
    "preset",
    "presets",
    "subagents",
    "subagent",
    "fan-out",
];
/// `queue-legend` toggles the binary-owned queue marker legend line
/// (`#queuemarkerlegend`); `queue-legend=off` opts the document out.
const STATUS_COMPONENT_ATTRS: &[&str] = &["sync", "sync-mode", "queue-legend"];

/// Whether `key` is a flag/value attribute owned by `agent:queue`.
///
/// The parser intentionally preserves these attributes on other components so
/// preflight can report them as ignored without mutating operator text. Lint
/// adapters use the same vocabulary to avoid reclassifying a preserved bare
/// flag as malformed syntax.
pub fn is_queue_only_component_attr(key: &str) -> bool {
    QUEUE_ONLY_COMPONENT_ATTRS.contains(&key)
}

/// Whether `key` is meaningful on both prompt-bearing components.
pub fn is_prompt_component_attr(key: &str) -> bool {
    PROMPT_COMPONENT_ATTRS.contains(&key)
}

/// Whether `key` is part of the complete public `agent:queue` marker
/// vocabulary. Mutation commands and lint reconciliation share this owner so a
/// newly supported queue attribute cannot be writable-but-warned or
/// lint-clean-but-silently-ignored.
pub fn is_queue_component_attr(key: &str) -> bool {
    is_queue_only_component_attr(key)
        || is_prompt_component_attr(key)
        || key == crate::queue_schedule::QUEUE_INTERVAL_ATTR
        || key == "priority"
}

/// Whether `key` is part of the complete public `agent:status` marker
/// vocabulary. Status projection and lint reconciliation share this owner so a
/// supported sync policy cannot be writable-but-warned.
pub fn is_status_component_attr(key: &str) -> bool {
    STATUS_COMPONENT_ATTRS.contains(&key) || key == crate::queue_schedule::QUEUE_INTERVAL_ATTR
}

/// Whether `key` is valid on `agent:queue` without an explicit value.
pub fn is_queue_bare_flag_attr(key: &str) -> bool {
    matches!(
        key,
        "auto"
            | "start"
            | "go"
            | "stop"
            | "subagents"
            | "subagent"
            | "fan-out"
            | "clear"
            | "disable-auto-clear"
            | "loop"
            | "keep"
    )
}

/// Whether a tagpath component label denotes the active queue model.
pub fn is_queue_marker_component(component: &str) -> bool {
    matches!(component, "agent:queue" | "agent:run" | "agent:loop")
}

/// Whether a component (bare name, e.g. `review`) accepts the bare `priority`
/// ordering attribute (`#backlog-priority-attribute`, `#reviewpriority`).
///
/// Tracked-work lists (`backlog` / legacy `pending`, `icebox`, `review`) and
/// operator todos accept priority ordering; `queue` sorts its `do [#id]`
/// prompts by source-item rank. The binary-owned `active` projection carries
/// the flag to declare source-group order; legacy `open-items` accepts it for
/// migration. Preflight's attribute warning and the lint adapter both consult
/// this one vocabulary.
pub fn is_priority_component(name: &str) -> bool {
    matches!(
        name,
        "active"
            | "open-items"
            | "backlog"
            | "icebox"
            | "pending"
            | "review"
            | "todo"
            | "queue"
            | "run"
            | "loop"
    )
}

/// Whether tagpath's generic missing-value finding is expected for this
/// component/attribute pair. Misplaced bare flags stay warning-only so
/// preflight can report the component-specific mistake without lint failing
/// first.
pub fn is_recognized_bare_flag_attr(component: &str, key: &str) -> bool {
    if key == "priority" {
        // tagpath's own bare-`priority` allowlist predates `agent:review
        // priority` (`#reviewpriority`); reconcile against agent-doc's vocabulary.
        return component
            .strip_prefix("agent:")
            .is_some_and(is_priority_component);
    }
    if is_queue_only_component_attr(key) {
        return !is_queue_marker_component(component) || is_queue_bare_flag_attr(key);
    }
    if !is_prompt_component_attr(key) {
        return false;
    }
    if !is_queue_marker_component(component) && component != "agent:exchange" {
        return true;
    }
    matches!(key, "subagents" | "subagent" | "fan-out")
}

/// What a `queue=<value>` attribute on `agent:backlog` / `agent:pending` names,
/// judged against the document's own queue graph (`#queueidlintfalse`).
///
/// This is the rule backlog sync applies (`project_explicit_backlog_queue_routes`
/// and `collect_backlog_queue_placement_debt` in [`crate::backlog_sync`]): a sync
/// mode, or an id that [`crate::queue_set::QueueSet::block`] resolves. Lint
/// adapters consult it so a supported explicit route is never reported as an
/// unrecognized sync mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BacklogQueueAttrTarget {
    /// `sync`, `append`, `prepend`, or the bare flag.
    SyncMode,
    /// An id naming a queue block declared in this document.
    ExistingQueue,
    /// A well-formed id that names no queue block in this document.
    UnknownQueue { available: Vec<String> },
    /// Neither a sync mode nor a well-formed queue id. `available` is `None`
    /// when the document's queue graph does not resolve.
    InvalidValue { available: Option<Vec<String>> },
    /// A well-formed id that cannot be checked because the document's queue
    /// graph does not resolve; that topology error owns the diagnostic.
    UnverifiedQueue { topology_error: String },
}

impl BacklogQueueAttrTarget {
    /// Whether backlog sync treats the value as a supported route.
    pub fn is_supported(&self) -> bool {
        matches!(self, Self::SyncMode | Self::ExistingQueue)
    }
}

/// Classify a backlog `queue=<value>` attribute against `content`'s queue graph.
pub fn classify_backlog_queue_attr(content: &str, value: &str) -> BacklogQueueAttrTarget {
    if BacklogQueueSyncMode::parse(value).is_some() {
        return BacklogQueueAttrTarget::SyncMode;
    }
    let well_formed_id = crate::queue_set::QueueId::parse(value).is_ok();
    let topology = element::parse(content)
        .map_err(|error| error.to_string())
        .and_then(|components| {
            let queues = crate::queue_set::QueueSet::parse(content, &components)
                .map_err(|error| error.to_string())?;
            let exists = queues.block(value).is_some();
            let available = queues
                .blocks()
                .iter()
                .map(|queue| queue.id.clone())
                .collect::<Vec<_>>();
            Ok((exists, available))
        });
    match (well_formed_id, topology) {
        (true, Ok((true, _))) => BacklogQueueAttrTarget::ExistingQueue,
        (true, Ok((false, available))) => BacklogQueueAttrTarget::UnknownQueue { available },
        (true, Err(topology_error)) => BacklogQueueAttrTarget::UnverifiedQueue { topology_error },
        (false, topology) => BacklogQueueAttrTarget::InvalidValue {
            available: topology.ok().map(|(_, available)| available),
        },
    }
}

/// The operator-facing finding for an unsupported backlog `queue=<value>`
/// attribute, as `(message, fix_hint)`; `None` when the value is a supported
/// route.
pub fn backlog_queue_attr_finding(
    component: &str,
    value: &str,
    target: &BacklogQueueAttrTarget,
) -> Option<(String, String)> {
    let declared = |available: &[String]| {
        if available.is_empty() {
            "this document declares no queue block".to_string()
        } else {
            format!(
                "declared queue ids: {}",
                available
                    .iter()
                    .map(|id| format!("`{id}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    };
    let modes = "use `queue=sync`, `queue=append`, `queue=prepend`, bare `queue` (= append), or `queue=<queue id>`";
    match target {
        BacklogQueueAttrTarget::SyncMode | BacklogQueueAttrTarget::ExistingQueue => None,
        BacklogQueueAttrTarget::UnknownQueue { available } => Some((
            format!(
                "`queue={value}` on `{component}` is not a sync mode and names no queue in this document"
            ),
            format!("{modes}; {}", declared(available)),
        )),
        BacklogQueueAttrTarget::InvalidValue { available } => Some((
            format!(
                "`queue={value}` on `{component}` is neither a recognized sync mode nor a valid queue id"
            ),
            match available {
                Some(available) => format!("{modes}; {}", declared(available)),
                None => modes.to_string(),
            },
        )),
        BacklogQueueAttrTarget::UnverifiedQueue { topology_error } => Some((
            format!(
                "`queue={value}` on `{component}` names a queue id that cannot be verified because the document's queue graph does not resolve: {topology_error}"
            ),
            "fix the queue graph error, then confirm the id names a declared queue block"
                .to_string(),
        )),
    }
}

/// Component attribute keys recognized anywhere in the document, excluding the
/// queue-only set above.
const KNOWN_COMPONENT_ATTRS: &[&str] = &[
    "patch",
    "mode",
    "max_lines",
    "archive",
    "transfer-source",
    "timestamp",
    "broken",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentAttrWarning {
    pub issues: Vec<String>,
    pub has_fatal_schedule_issue: bool,
    pub compatibility_migration_count: usize,
    /// Spellings of the macro attribute (`macro=`, `preset=`, `presets=`)
    /// disagree on at least one marker. Neither value is applied. The message must not describe that as an ignored typo.
    pub has_preset_attr_conflict: bool,
    /// Issues that are operator questions from
    /// [`crate::marker_attr_reconcile`]: misplaced `agent:active` attributes
    /// queue maintenance could not move because the target queue is ambiguous.
    pub operator_question_count: usize,
}

impl ComponentAttrWarning {
    pub fn message_body(&self) -> String {
        if self.operator_question_count == self.issues.len() {
            return format!("{}.", self.issues.join("; "));
        }
        if self.has_preset_attr_conflict {
            return format!(
                "{}. No spelling is applied; keep one spelling or make the values identical.",
                self.issues.join("; ")
            );
        }
        if self.has_fatal_schedule_issue {
            return format!(
                "{}. Invalid schedule syntax is fail-closed: only the affected queue is held until corrected; sibling queues remain independent. Other invalid attributes are ignored (no mutation).",
                self.issues.join("; ")
            );
        }
        if self.compatibility_migration_count == self.issues.len() {
            return format!(
                "{}. The compatibility alias remains active, so ownership is preserved; rewrite the marker to the canonical spelling.",
                self.issues.join("; ")
            );
        }
        if self.compatibility_migration_count > 0 {
            return format!(
                "{}. Compatibility aliases remain active, so their ownership is preserved; rewrite them to the canonical spelling. Other invalid attributes are ignored (no mutation).",
                self.issues.join("; ")
            );
        }
        format!(
            "{}. The attribute is ignored (no mutation); the auto-loop triggers from `queue: start` (alias `go`) in frontmatter, the `start`/`go` marker control, or the legacy `<!-- agent:queue auto -->`.",
            self.issues.join("; ")
        )
    }
}

pub fn component_attr_warning(content: &str) -> Option<ComponentAttrWarning> {
    let components = element::parse(content).ok()?;
    let mut issues: Vec<String> = Vec::new();
    let mut has_fatal_schedule_issue = false;
    let mut compatibility_migration_count = 0;
    let mut has_preset_attr_conflict = false;
    let mut operator_question_count = 0;
    // `go`/`start`/`preset`/`presets` on `agent:active` are reconciled by
    // queue maintenance (`marker_attr_reconcile`): moved onto the one queue
    // marker, or reported here as one precise question when the target is
    // ambiguous. Either way the generic per-key misplaced issue is replaced.
    let reconciliation = crate::marker_attr_reconcile::reconcile_marker_attrs(content);
    for outcome in &reconciliation.active {
        match outcome {
            crate::marker_attr_reconcile::ActiveAttrOutcome::Question { question, .. } => {
                issues.push(question.clone());
                operator_question_count += 1;
            }
            crate::marker_attr_reconcile::ActiveAttrOutcome::Moved { keys, target } => {
                issues.push(format!(
                    "{} on `agent:active` belong on {target}; the next queue maintenance pass moves them there",
                    keys.iter()
                        .map(|key| format!("`{key}`"))
                        .collect::<Vec<_>>()
                        .join(" and ")
                ));
            }
        }
    }
    for (component_index, component) in components.iter().enumerate() {
        // `#componentattr`: a misplaced attribute's fix is one exact command.
        let remove_fix = |key: &str| {
            crate::component_attr_fix::component_attr_remove_command(
                &component.name,
                crate::component_attr_fix::same_name_occurrence(&components, component_index),
                &[key.to_string()],
            )
        };
        if let Some(conflict) =
            crate::prompt_component_attrs::preset_attr_conflict(&component.attrs)
        {
            has_preset_attr_conflict = true;
            let raw_name = content
                .get(component.open_start..component.open_end)
                .and_then(|marker| marker.split_once("agent:"))
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .filter(|name| !name.is_empty())
                .unwrap_or(component.name.as_str());
            issues.push(format!(
                "{} on `agent:{raw_name}` disagree; they alias one macro attribute, so neither value is applied",
                conflict.spellings()
            ));
        }
        for issue in hash_prefixed_id_reference_issues(content, component) {
            issues.push(issue);
            compatibility_migration_count += 1;
        }
        if component.name == "queue" {
            // `#queueschedule`: invalid `interval`/`time`/`loop` values are
            // reported here and hold only the queue that declares them.
            let (_, schedule_issues) =
                crate::queue_schedule::queue_schedule_spec_for_attrs(&component.attrs);
            has_fatal_schedule_issue |= schedule_issues.iter().any(|issue| issue.fatal);
            issues.extend(
                schedule_issues
                    .into_iter()
                    .map(|issue| format!("`{}` on `agent:queue`: {}", issue.attr, issue.message)),
            );
            if let Some(value) = component.attrs.get("response")
                && !matches!(value.as_str(), "summary" | "inline" | "lookup")
            {
                issues.push(format!(
                    "`response={value}` on `agent:queue`: expected `response=\"summary\"`, `response=\"inline\"`, or `response=\"lookup\"`"
                ));
            }
        }
        for (key, value) in &component.attrs {
            if component.name == "active"
                && crate::marker_attr_reconcile::is_active_misplaced_queue_attr(key)
                && !reconciliation.active.is_empty()
            {
                continue;
            }
            if matches!(component.name.as_str(), "queue" | "exchange")
                && crate::subagent_intent::is_queue_subagents_compat_alias(key)
                && match component.name.as_str() {
                    "queue" => crate::subagent_intent::parse_queue_subagents_value(value).is_ok(),
                    "exchange" => value.trim().is_empty(),
                    _ => false,
                }
            {
                issues.push(format!(
                    "`subagent` on `agent:{}` is a compatibility alias for canonical `subagents`; migrate this marker to `subagents`",
                    component.name
                ));
                compatibility_migration_count += 1;
            }
            if key == crate::queue_schedule::QUEUE_INTERVAL_ATTR {
                if component.name == "place" {
                    let mode = component
                        .attrs
                        .get("mode")
                        .map(String::as_str)
                        .unwrap_or("");
                    if mode != "sync" {
                        issues.push(
                            "`interval` on `agent:place` requires `mode=\"sync\"`".to_string(),
                        );
                    }
                } else if !matches!(component.name.as_str(), "queue" | "status") {
                    issues.push(format!(
                        "`interval` is a queue-or-status attribute but appears on `agent:{}` (use it on `agent:queue`, or on `agent:status` with `sync`)",
                        component.name,
                    ));
                } else if component.name == "status" && !component.attrs.contains_key("sync") {
                    issues.push(
                        "`interval` on `agent:status` requires a non-empty `sync` instruction"
                            .to_string(),
                    );
                }
            } else if key == "id" && component.name == "place" {
                if value.trim().is_empty() {
                    issues.push("`id` on `agent:place` must be a non-empty token".to_string());
                }
            } else if key == "prompt" && component.name != "place" {
                issues.push(format!(
                    "`prompt` is a place-only attribute but appears on `agent:{}` (use it on `agent:place`)",
                    component.name
                ));
            } else if key == "prompt" {
                // Quoted one-line instruction on `agent:place`. The body wins
                // when both are present.
            } else if is_queue_only_component_attr(key) {
                if component.name != "queue" {
                    issues.push(format!(
                        "`{key}` is a queue-only attribute but appears on `agent:{}` (did you mean `<!-- agent:queue {key} -->`? remove it with `{}`)",
                        component.name,
                        remove_fix(key),
                    ));
                }
            } else if is_prompt_component_attr(key) {
                if !matches!(component.name.as_str(), "queue" | "exchange") {
                    issues.push(format!(
                        "`{key}` is a prompt-component attribute but appears on `agent:{}` (use it on `agent:queue` or `agent:exchange`; remove it with `{}`)",
                        component.name,
                        remove_fix(key),
                    ));
                } else if crate::subagent_intent::is_queue_subagents_attr(key)
                    && component.name == "queue"
                    && let Err(reason) = crate::subagent_intent::parse_queue_subagents_value(value)
                {
                    issues.push(format!(
                        "`{key}={value}` on `agent:queue`: {reason} (use a bare `{key}` to dispatch every eligible head)"
                    ));
                } else if crate::subagent_intent::is_queue_subagents_attr(key)
                    && component.name == "exchange"
                    && !value.trim().is_empty()
                {
                    issues.push(format!(
                        "`{key}={value}` on `agent:exchange`: expected a bare `{key}` flag because exchange prompts dispatch one at a time"
                    ));
                }
            } else if STATUS_COMPONENT_ATTRS.contains(&key.as_str()) {
                if component.name != "status" {
                    issues.push(format!(
                        "`{key}` is a status-only attribute but appears on `agent:{}` (use it on `agent:status`)",
                        component.name
                    ));
                } else if key == "sync-mode" && !component.attrs.contains_key("sync") {
                    issues.push(
                        "`sync-mode` on `agent:status` requires a non-empty `sync` instruction"
                            .to_string(),
                    );
                } else if key == "queue-legend"
                    && !matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "" | "on" | "off" | "true" | "false" | "yes" | "no" | "1" | "0"
                    )
                {
                    issues.push(format!(
                        "`queue-legend={value}` on `agent:status` is not recognized (use `queue-legend=off` to hide the queue marker legend)"
                    ));
                }
            } else if key == "queue" && matches!(component.name.as_str(), "backlog" | "pending") {
                if BacklogQueueSyncMode::parse(value).is_none()
                    && crate::queue_set::QueueId::parse(value).is_err()
                {
                    issues.push(format!(
                        "`queue={value}` on `agent:{}` is neither a recognized sync mode nor a valid queue id",
                        component.name
                    ));
                }
            } else if key == "queue" && component.name == "icebox" {
                issues.push(
                    "`queue` on `agent:icebox` does not auto-populate `agent:queue`; move the item to `agent:backlog` or use a per-item enqueue marker".to_string(),
                );
            } else if key == crate::loose_ends::GROUP_LIMIT_ATTR
                && component.name == crate::loose_ends::LOOSE_ENDS_COMPONENT
            {
                // `#looseendscap`: entries per Loose ends group.
                if crate::loose_ends::group_limit_value(value).is_none() {
                    issues.push(format!(
                        "`limit={value}` on `agent:loose-ends` is not a number (use `limit=12`, or `limit=all` to show every entry)"
                    ));
                }
            } else if key == "scope" && component.name == element::WORK_COMPONENT {
                // `#agentworkscope`: the projection reports the same values in
                // the section body; preflight names them too.
                if let Some(report) = agent_doc_work_graph::scope::WorkScope::parse(value).report()
                {
                    issues.push(format!("`scope={value}` on `agent:work`: {report}"));
                }
            } else if key == "priority" && is_priority_component(&component.name) {
                // Bare component-level priority is recognized for tracked-work
                // (backlog/icebox/review) and queue ordering; per-item priority
                // remains item syntax.
            } else if !KNOWN_COMPONENT_ATTRS.contains(&key.as_str()) {
                issues.push(format!(
                    "`{key}` on `agent:{}` is not a recognized component attribute (possible typo)",
                    component.name
                ));
            }
        }
    }
    if issues.is_empty() {
        return None;
    }
    issues.sort();
    Some(ComponentAttrWarning {
        issues,
        has_fatal_schedule_issue,
        compatibility_migration_count,
        has_preset_attr_conflict,
        operator_question_count,
    })
}

/// `#hashidattr`: an id-reference attribute written with a leading `#`
/// (`id="#fpe-prs"`, `after=#main`, `queue=#main`) is accepted — the parser
/// canonicalizes it to the bare id — so it is a spelling hint, never a refusal.
/// The raw marker text is read because the parsed attrs already carry the
/// canonical value.
fn hash_prefixed_id_reference_issues(content: &str, component: &element::Component) -> Vec<String> {
    let Some(marker) = content.get(component.open_start..component.open_end) else {
        return Vec::new();
    };
    let tokens = match element::open_marker_attr_tokens(marker) {
        Ok(tokens) => tokens,
        // The component parser accepted this marker, so a token split failure
        // here is a parser disagreement, not an operator spelling: report it
        // instead of dropping the hint silently.
        Err(error) => {
            eprintln!(
                "[component-attrs] WARNING: could not re-read attrs of agent:{} marker for the `#id` hint: {error}",
                component.name
            );
            return Vec::new();
        }
    };
    let raw_name = marker
        .trim_start()
        .trim_start_matches("<!--")
        .trim_start()
        .strip_prefix("agent:")
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or(component.name.as_str());
    tokens
        .into_iter()
        .filter_map(|(key, value)| {
            let raw = value?;
            if !element::is_id_reference_attr(&key)
                || !element::has_hash_prefixed_id_reference(&raw)
            {
                return None;
            }
            let canonical = component.attrs.get(&key)?;
            Some(format!(
                "`{key}=\"{raw}\"` on `agent:{raw_name}` names the id `{canonical}` (the leading `#` is accepted); write `{key}=\"{canonical}\"`"
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_prefixed_component_id_is_a_spelling_hint_not_a_refusal() {
        // `#hashidattr`: the fpe.md markers. The id is accepted (the parser
        // canonicalizes it), so the only signal is a non-fatal hint naming the
        // bare spelling; nothing is held.
        let content = concat!(
            "## Run <!-- agent:run id=\"#fpe-prs\" subagents priority go -->\n",
            "- a\n",
            "<!-- /agent:run -->\n\n",
            "## Run <!-- agent:run id=\"#main\" subagents priority go -->\n",
            "- b\n",
            "<!-- /agent:run -->\n",
        );
        let warning = component_attr_warning(content).expect("`#id` spelling hint");
        assert!(!warning.has_fatal_schedule_issue);
        assert_eq!(warning.issues.len(), 2, "{:?}", warning.issues);
        assert_eq!(warning.compatibility_migration_count, 2);
        assert!(
            warning.issues.iter().any(|issue| issue.contains(
                "`id=\"#fpe-prs\"` on `agent:run` names the id `fpe-prs` (the leading `#` is accepted); write `id=\"fpe-prs\"`"
            )),
            "{:?}",
            warning.issues
        );
        assert!(warning.message_body().contains("canonical spelling"));

        // The bare spelling carries no hint at all.
        assert!(component_attr_warning(&content.replace("id=\"#", "id=\"")).is_none());
    }

    #[test]
    fn component_attr_warning_flags_auto_on_backlog() {
        let content = concat!(
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog auto -->\n",
            "- [ ] [#x1] keep this\n",
            "<!-- /agent:backlog -->\n",
        );
        let warning = component_attr_warning(content).expect("`auto` on agent:backlog should warn");
        let body = warning.message_body();
        assert!(body.contains("queue-only attribute"));
        assert!(body.contains("agent:backlog"));
        assert!(body.contains("agent:queue auto"));
        assert!(body.contains("no mutation"));
    }

    /// `#queuemarkerlegend`: `queue-legend` is a recognized status attribute.
    #[test]
    fn queue_legend_is_a_status_attribute_with_on_off_values() {
        for value in ["queue-legend=off", "queue-legend=on", "queue-legend"] {
            let status =
                format!("<!-- agent:status patch=replace {value} -->\n<!-- /agent:status -->\n");
            assert!(
                component_attr_warning(&status).is_none(),
                "{value}: {:?}",
                component_attr_warning(&status)
            );
        }
        let bad = "<!-- agent:status queue-legend=maybe -->\n<!-- /agent:status -->\n";
        let warning = component_attr_warning(bad).expect("unknown queue-legend value warns");
        assert!(warning.message_body().contains("queue-legend=maybe"));
        let misplaced = "<!-- agent:backlog queue-legend=off -->\n<!-- /agent:backlog -->\n";
        let warning = component_attr_warning(misplaced).expect("queue-legend off status warns");
        assert!(warning.message_body().contains("status-only attribute"));
    }

    #[test]
    fn clear_is_queue_only_and_valid_as_a_bare_queue_flag() {
        let queue = "<!-- agent:queue clear subagents -->\n- a\n<!-- /agent:queue -->\n";
        assert!(component_attr_warning(queue).is_none());

        let backlog =
            "<!-- agent:backlog clear -->\n- [ ] [#x1] keep this\n<!-- /agent:backlog -->\n";
        let warning = component_attr_warning(backlog).expect("clear on backlog must warn");
        assert!(warning.message_body().contains("queue-only attribute"));
        assert!(warning.message_body().contains("agent:queue clear"));
    }

    #[test]
    fn keep_is_queue_only_and_valid_as_a_bare_queue_flag() {
        for marker in ["agent:run", "agent:queue", "agent:loop"] {
            let queue = format!("<!-- {marker} keep -->\n- a\n<!-- /{marker} -->\n");
            assert!(
                component_attr_warning(&queue).is_none(),
                "{marker}: {:?}",
                component_attr_warning(&queue)
            );
        }

        let backlog =
            "<!-- agent:backlog keep -->\n- [ ] [#x1] keep this\n<!-- /agent:backlog -->\n";
        let warning = component_attr_warning(backlog).expect("keep on backlog must warn");
        assert!(warning.message_body().contains("queue-only attribute"));
        assert!(warning.message_body().contains("agent:queue keep"));
    }

    #[test]
    fn response_modes_are_valid_queue_only_values() {
        for mode in ["summary", "inline", "lookup"] {
            let queue =
                format!("<!-- agent:queue response=\"{mode}\" -->\n- a\n<!-- /agent:queue -->\n");
            assert!(component_attr_warning(&queue).is_none(), "{mode}");
        }

        let bad = "<!-- agent:queue response=full -->\n- a\n<!-- /agent:queue -->\n";
        let warning = component_attr_warning(bad).expect("unsupported response mode must warn");
        assert!(warning.message_body().contains("response=\"summary\""));

        let backlog =
            "<!-- agent:backlog response=\"inline\" -->\n- [ ] item\n<!-- /agent:backlog -->\n";
        let warning = component_attr_warning(backlog).expect("response is queue-only");
        assert!(warning.message_body().contains("queue-only attribute"));
    }

    #[test]
    fn component_attr_warning_accepts_valid_schedule_and_flags_bad_values() {
        let valid = "<!-- agent:queue interval=30m time=09:00,17:30 loop=3 -->\n- a\n<!-- /agent:queue -->\n";
        assert!(
            component_attr_warning(valid).is_none(),
            "{:?}",
            component_attr_warning(valid)
        );
        let bare_loop = "<!-- agent:queue loop -->\n- a\n<!-- /agent:queue -->\n";
        assert!(component_attr_warning(bare_loop).is_none());
        let bad = "<!-- agent:queue interval=soon time=25:00 -->\n- a\n<!-- /agent:queue -->\n";
        let warning = component_attr_warning(bad).expect("bad schedule values warn");
        assert_eq!(warning.issues.len(), 2, "{:?}", warning.issues);
        assert!(warning.has_fatal_schedule_issue);
        assert!(warning.message_body().contains("fail-closed"));
        let misplaced =
            "<!-- agent:backlog interval=5m -->\n- [ ] [#x1] a\n<!-- /agent:backlog -->\n";
        assert!(
            component_attr_warning(misplaced)
                .unwrap()
                .message_body()
                .contains("queue-or-status attribute")
        );
    }

    #[test]
    fn component_attr_warning_reads_agent_work_scope() {
        let doc = |marker: &str| format!("{marker}\n<!-- /agent:work -->\n");
        for marker in [
            "<!-- agent:work scope=pr -->",
            "<!-- agent:work scope=\"pr, issue,task,gate\" -->",
        ] {
            assert!(
                component_attr_warning(&doc(marker)).is_none(),
                "{marker} is a known scope"
            );
        }
        let warning = component_attr_warning(&doc("<!-- agent:work scope=pr,bogus -->"))
            .expect("an unknown scope value warns");
        let body = warning.message_body();
        assert!(body.contains("Unknown `scope=` value `bogus`"), "{body}");
        assert!(
            !body.contains("not a recognized component attribute"),
            "{body}"
        );
        let warning =
            component_attr_warning("<!-- agent:backlog scope=pr -->\n<!-- /agent:backlog -->\n")
                .expect("scope belongs to agent:work only");
        assert!(
            warning
                .message_body()
                .contains("not a recognized component attribute"),
        );
    }

    #[test]
    fn component_attr_warning_flags_unknown_attr_typo() {
        let content = concat!(
            "<!-- agent:backlog auot -->\n",
            "- [ ] [#x1] keep this\n",
            "<!-- /agent:backlog -->\n",
        );
        let warning = component_attr_warning(content).expect("typo'd attribute should warn");
        assert!(
            warning
                .message_body()
                .contains("not a recognized component attribute")
        );
        assert!(warning.message_body().contains("auot"));
    }

    #[test]
    fn component_attr_warning_allows_queue_sync_attr_on_backlog() {
        for marker in [
            "<!-- agent:backlog queue -->",
            "<!-- agent:backlog queue=sync -->",
            "<!-- agent:backlog queue=append -->",
            "<!-- agent:backlog queue=build -->",
        ] {
            let content = format!("{marker}\n- [ ] [#x1] keep this\n<!-- /agent:backlog -->\n");
            assert!(
                component_attr_warning(&content).is_none(),
                "recognized queue sync attr must not warn: {marker}"
            );
        }
    }

    /// `#queueidlintfalse`: an explicit route naming a declared queue block is
    /// supported; only a value that is neither a sync mode nor a declared id is
    /// an issue, and the hint names the ids the document does declare.
    #[test]
    fn classify_backlog_queue_attr_follows_backlog_sync_routing_rule() {
        let content = concat!(
            "<!-- agent:queue id=main priority -->\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:run id=build -->\n",
            "<!-- /agent:run -->\n\n",
            "<!-- agent:backlog priority queue=\"main\" -->\n",
            "- [ ] [#x1] keep this\n",
            "<!-- /agent:backlog -->\n",
        );
        for value in ["", "sync", "append", "prepend"] {
            assert_eq!(
                classify_backlog_queue_attr(content, value),
                BacklogQueueAttrTarget::SyncMode,
                "{value:?}"
            );
        }
        for value in ["main", "build", "#main"] {
            let target = classify_backlog_queue_attr(content, value);
            assert_eq!(target, BacklogQueueAttrTarget::ExistingQueue, "{value}");
            assert!(backlog_queue_attr_finding("agent:backlog", value, &target).is_none());
        }

        let unknown = classify_backlog_queue_attr(content, "nightly");
        assert_eq!(
            unknown,
            BacklogQueueAttrTarget::UnknownQueue {
                available: vec!["main".to_string(), "build".to_string()]
            }
        );
        let (message, hint) = backlog_queue_attr_finding("agent:backlog", "nightly", &unknown)
            .expect("an id naming no queue is an issue");
        assert!(
            message.contains("names no queue in this document"),
            "{message}"
        );
        assert!(
            hint.contains("declared queue ids: `main`, `build`"),
            "{hint}"
        );

        let invalid = classify_backlog_queue_attr(content, "not an id!");
        assert!(matches!(
            invalid,
            BacklogQueueAttrTarget::InvalidValue { available: Some(_) }
        ));
        let (message, hint) = backlog_queue_attr_finding("agent:backlog", "not an id!", &invalid)
            .expect("garbage is an issue");
        assert!(message.contains("neither a recognized sync mode nor a valid queue id"));
        assert!(hint.contains("`main`, `build`"), "{hint}");

        let no_queue =
            "<!-- agent:backlog queue=main -->\n- [ ] [#x1] a\n<!-- /agent:backlog -->\n";
        let target = classify_backlog_queue_attr(no_queue, "main");
        assert_eq!(
            target,
            BacklogQueueAttrTarget::UnknownQueue { available: vec![] }
        );
        let (_, hint) = backlog_queue_attr_finding("agent:backlog", "main", &target).unwrap();
        assert!(hint.contains("declares no queue block"), "{hint}");
    }

    #[test]
    fn component_attr_warning_flags_queue_sync_attr_on_icebox() {
        let content = concat!(
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:icebox queue=append -->\n",
            "- [ ] [#x1] parked work\n",
            "<!-- /agent:icebox -->\n",
        );
        let warning = component_attr_warning(content).expect("`queue` on icebox should warn");
        let body = warning.message_body();
        assert!(body.contains("agent:icebox"));
        assert!(body.contains("does not auto-populate"));
        assert!(body.contains("per-item enqueue"));
    }

    #[test]
    fn component_attr_warning_allows_priority_attr() {
        for content in [
            "<!-- agent:backlog priority -->\n- [ ] [#a] x\n<!-- /agent:backlog -->\n",
            "<!-- agent:backlog priority queue -->\n- [ ] [#a] x\n<!-- /agent:backlog -->\n",
            "<!-- agent:queue priority -->\n- do [#a]\n<!-- /agent:queue -->\n",
            "<!-- agent:icebox priority -->\n- [ ] [#a] x\n<!-- /agent:icebox -->\n",
            "<!-- agent:review priority -->\n- [/] [#a] x\n<!-- /agent:review -->\n",
            "<!-- agent:todo priority -->\n- [ ] [#a] x\n<!-- /agent:todo -->\n",
            "<!-- agent:active priority -->\n<!-- /agent:active -->\n",
            "<!-- agent:open-items priority -->\n<!-- /agent:open-items -->\n",
        ] {
            assert!(
                component_attr_warning(content).is_none(),
                "priority attr must not warn: {content}"
            );
        }
    }

    /// `#reviewpriority`: `agent:review` accepts `priority` but not `queue` —
    /// gated review work never auto-populates `agent:queue` — and `priority`
    /// stays unrecognized on components that carry no tracked-work ordering.
    #[test]
    fn component_attr_warning_review_accepts_priority_but_not_queue() {
        let warning = component_attr_warning(
            "<!-- agent:review priority queue -->\n- [/] [#a] x\n<!-- /agent:review -->\n",
        )
        .expect("queue on agent:review must warn");
        assert_eq!(warning.issues.len(), 1, "{:?}", warning.issues);
        assert!(
            warning.issues[0].contains("`queue` on `agent:review`"),
            "{:?}",
            warning.issues
        );

        let warning =
            component_attr_warning("<!-- agent:exchange priority -->\n<!-- /agent:exchange -->\n")
                .expect("priority on agent:exchange must still warn");
        assert!(
            warning.issues[0].contains("`priority` on `agent:exchange`"),
            "{:?}",
            warning.issues
        );
    }

    #[test]
    fn component_attr_warning_flags_invalid_queue_mode_or_id() {
        let content = concat!(
            "<!-- agent:backlog queue=bad/id -->\n",
            "- [ ] [#x1] keep this\n",
            "<!-- /agent:backlog -->\n",
        );
        let warning = component_attr_warning(content).expect("unrecognized queue mode should warn");
        let body = warning.message_body();
        assert!(body.contains("nor a valid queue id"));
        assert!(body.contains("queue=bad/id"));
    }

    #[test]
    fn component_attr_warning_allows_queue_auto_and_known_attrs() {
        let content = concat!(
            "<!-- agent:queue auto -->\n",
            "- do #fix1\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:exchange patch=append max_lines=50 -->\n",
            "### Re: prior - gpt-5\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#x1] keep this\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:done archive=tasks/x.done.md -->\n",
            "<!-- /agent:done -->\n",
        );
        assert!(component_attr_warning(content).is_none());
    }

    #[test]
    fn component_attr_warning_allows_queue_id_and_after_dependencies() {
        let content = concat!(
            "<!-- agent:queue id=release-a -->\n",
            "- release A\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:queue id=release-b after=release-a -->\n",
            "- release B\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(component_attr_warning(content).is_none());
    }

    #[test]
    fn component_attr_warning_allows_queue_control_markers() {
        for token in ["start", "go", "stop"] {
            let content = format!(
                "<!-- agent:queue preset=\"#p\" {token} -->\n- do #fix1\n<!-- /agent:queue -->\n",
            );
            assert!(
                component_attr_warning(&content).is_none(),
                "`{token}` on queue must be a recognized control marker"
            );
        }
    }

    #[test]
    fn component_attr_warning_allows_preset_on_queue() {
        let content = concat!(
            "<!-- agent:queue preset=\"#spec-test-build-install-commit-push\" -->\n",
            "- do #fix1\n",
            "<!-- /agent:queue -->\n",
        );
        assert!(component_attr_warning(content).is_none());
    }

    #[test]
    fn component_attr_warning_allows_exchange_prompt_attrs() {
        for marker in [
            "<!-- agent:exchange subagents macro=\"#review\" -->",
            "<!-- agent:exchange subagents preset=\"#review\" -->",
            "<!-- agent:exchange fan-out preset=#review -->",
        ] {
            let content = format!("{marker}\nfix it\n<!-- /agent:exchange -->\n");
            assert!(
                component_attr_warning(&content).is_none(),
                "valid exchange prompt attrs must not warn: {marker}"
            );
        }
    }

    /// Same value is one preset. Different values fail closed on every marker
    /// that accepts `preset=`, including the queue spellings and exchange.
    #[test]
    fn presets_alias_conflict_fails_closed_on_queue_run_loop_and_exchange() {
        for (marker, attrs) in [
            ("queue", "preset=\"#auth\" presets=\"#ship\""),
            ("run", "macro=\"#auth\" preset=\"#ship\""),
            ("loop", "macro=\"#auth\" presets=\"#ship\""),
            ("exchange", "preset=\"#auth\" presets=\"#ship\""),
            ("queue", "macro=\"#a\" preset=\"#a\" presets=\"#ship\""),
        ] {
            let conflict =
                format!("<!-- agent:{marker} {attrs} -->\n- a\n<!-- /agent:{marker} -->\n");
            let warning = component_attr_warning(&conflict).expect(marker);
            assert!(warning.has_preset_attr_conflict, "{marker}");
            let body = warning.message_body();
            assert!(body.contains("disagree"), "{marker}: {body}");
            assert!(
                body.contains("neither value is applied"),
                "{marker}: {body}"
            );
            assert!(
                body.contains("make the values identical"),
                "{marker}: {body}"
            );
            assert!(!body.contains("attribute is ignored"), "{marker}: {body}");

            let same = format!(
                "<!-- agent:{marker} preset=\"#auth\" presets=\"#auth\" -->\n- a\n<!-- /agent:{marker} -->\n"
            );
            assert!(
                component_attr_warning(&same).is_none(),
                "{marker}: {:?}",
                component_attr_warning(&same)
            );
        }
    }

    #[test]
    fn component_attr_warning_accepts_plural_presets_alias_on_prompt_components() {
        for component in ["queue", "exchange"] {
            let content = format!(
                "<!-- agent:{component} presets=\"#auth\" -->\nfix it\n<!-- /agent:{component} -->\n"
            );
            assert!(
                component_attr_warning(&content).is_none(),
                "{component}: {:?}",
                component_attr_warning(&content)
            );
        }
    }

    #[test]
    fn component_attr_warning_rejects_valued_exchange_subagents() {
        let content = "<!-- agent:exchange subagents=2 -->\nfix it\n<!-- /agent:exchange -->\n";
        let body = component_attr_warning(content)
            .expect("exchange concurrency is meaningless")
            .message_body();
        assert!(body.contains("expected a bare `subagents` flag"), "{body}");
    }

    #[test]
    fn bare_preset_is_warning_only_when_misplaced_but_malformed_on_prompt_components() {
        assert!(is_recognized_bare_flag_attr("agent:backlog", "preset"));
        assert!(!is_recognized_bare_flag_attr("agent:queue", "preset"));
        assert!(!is_recognized_bare_flag_attr("agent:run", "preset"));
        assert!(!is_recognized_bare_flag_attr("agent:loop", "preset"));
        assert!(!is_recognized_bare_flag_attr("agent:exchange", "preset"));
    }

    /// `#reviewpriority`: the lint adapter's bare-`priority` verdict follows the
    /// same component vocabulary as preflight's attribute warning.
    #[test]
    fn bare_priority_is_recognized_on_tracked_work_and_queue_components_only() {
        for component in [
            "agent:backlog",
            "agent:pending",
            "agent:icebox",
            "agent:review",
            "agent:queue",
            "agent:run",
            "agent:loop",
            "agent:active",
            "agent:open-items",
        ] {
            assert!(
                is_recognized_bare_flag_attr(component, "priority"),
                "{component} must accept bare priority"
            );
        }
        for component in ["agent:exchange", "agent:done", "agent:status", "review"] {
            assert!(
                !is_recognized_bare_flag_attr(component, "priority"),
                "{component} must not accept bare priority"
            );
        }
    }

    #[test]
    fn component_attr_warning_flags_preset_on_non_prompt_component() {
        let content = concat!(
            "<!-- agent:backlog preset=\"#spec-test-build-install-commit-push\" -->\n",
            "- [ ] [#x1] keep this\n",
            "<!-- /agent:backlog -->\n",
        );
        let warning = component_attr_warning(content)
            .expect("`preset` on backlog should warn as a prompt-component attribute");
        assert!(warning.message_body().contains("prompt-component"));
    }

    #[test]
    fn component_attr_warning_queue_subagents_attr() {
        for marker in [
            "<!-- agent:queue subagents -->",
            "<!-- agent:queue subagents=2 go -->",
            "<!-- agent:queue fan-out preset=\"#spec\" -->",
        ] {
            let content = format!("{marker}\n- do [#a]\n<!-- /agent:queue -->\n");
            assert!(
                component_attr_warning(&content).is_none(),
                "valid subagents attr must not warn: {marker}"
            );
        }
        let bad = "<!-- agent:queue subagents=0 -->\n- do [#a]\n<!-- /agent:queue -->\n";
        let body = component_attr_warning(bad)
            .expect("zero cap warns")
            .message_body();
        assert!(body.contains("subagents=0"), "{body}");
        assert!(body.contains("positive concurrency cap"), "{body}");
        assert!(body.contains("every eligible head"), "{body}");

        let misplaced = "<!-- agent:backlog fan-out -->\n- [ ] [#a] x\n<!-- /agent:backlog -->\n";
        let body = component_attr_warning(misplaced)
            .expect("fan-out on backlog warns")
            .message_body();
        assert!(body.contains("prompt-component attribute"), "{body}");
        assert!(body.contains("fan-out"), "{body}");
    }

    #[test]
    fn singular_subagent_attr_preserves_intent_and_warns_to_migrate() {
        for component in ["queue", "exchange"] {
            let content = format!(
                "<!-- agent:{component} subagent -->\n- do [#a]\n<!-- /agent:{component} -->\n"
            );
            let warning = component_attr_warning(&content)
                .expect("compatibility spelling should produce migration guidance");
            let body = warning.message_body();
            assert!(body.contains("compatibility alias"), "{body}");
            assert!(body.contains("canonical `subagents`"), "{body}");
            assert!(body.contains("ownership is preserved"), "{body}");
            assert!(!body.contains("attribute is ignored"), "{body}");
        }

        let limited = "<!-- agent:queue subagent=2 -->\n- do [#a]\n<!-- /agent:queue -->\n";
        let body = component_attr_warning(limited).unwrap().message_body();
        assert!(body.contains("ownership is preserved"), "{body}");
    }

    #[test]
    fn misplaced_active_queue_attrs_ask_one_question_when_the_queue_is_ambiguous() {
        let content = concat!(
            "## Active <!-- agent:active priority preset=#release go -->\n",
            "<!-- /agent:active -->\n",
            "<!-- agent:run id=\"a\" subagents -->\n",
            "<!-- /agent:run -->\n",
            "<!-- agent:run id=\"b\" subagents -->\n",
            "<!-- /agent:run -->\n",
        );
        let warning = component_attr_warning(content).expect("ambiguous move must ask");
        assert_eq!(warning.issues.len(), 1, "{:?}", warning.issues);
        assert_eq!(warning.operator_question_count, 1);
        let body = warning.message_body();
        assert!(
            body.contains("Which queue marker should carry them?")
                && body.contains("2 queue markers: `a`, `b`"),
            "{body}"
        );
        assert!(!body.contains("queue-only attribute"), "{body}");
        assert!(!body.contains("attribute is ignored"), "{body}");

        // With one queue the planner owns the move; preflight states it.
        let single = concat!(
            "<!-- agent:active go -->\n",
            "<!-- /agent:active -->\n",
            "<!-- agent:run subagents -->\n",
            "<!-- /agent:run -->\n",
        );
        let body = component_attr_warning(single).unwrap().message_body();
        assert!(body.contains("moves them there"), "{body}");
    }

    #[test]
    fn invalid_singular_alias_value_never_claims_ownership_is_preserved() {
        for content in [
            "<!-- agent:queue subagent=0 -->\n- do [#a]\n<!-- /agent:queue -->\n",
            "<!-- agent:exchange subagent=2 -->\nfix it\n<!-- /agent:exchange -->\n",
        ] {
            let body = component_attr_warning(content)
                .expect("invalid valued alias must warn")
                .message_body();
            assert!(!body.contains("ownership is preserved"), "{body}");
            assert!(body.contains("attribute is ignored"), "{body}");
        }
    }

    #[test]
    fn status_sync_attributes_are_status_only_and_require_an_instruction() {
        assert!(is_status_component_attr("sync"));
        assert!(is_status_component_attr("sync-mode"));
        assert!(is_status_component_attr("queue-legend"));
        assert!(is_status_component_attr("interval"));
        assert!(!is_status_component_attr("unknown"));

        let valid = concat!(
            "<!-- agent:status sync=\"Keep release current\" sync-mode=replace interval=5m -->\n",
            "old\n",
            "<!-- /agent:status -->\n",
        );
        assert!(component_attr_warning(valid).is_none());

        let misplaced =
            "<!-- agent:exchange sync=\"Keep release current\" -->\nq\n<!-- /agent:exchange -->\n";
        let body = component_attr_warning(misplaced)
            .expect("sync outside status warns")
            .message_body();
        assert!(body.contains("status-only attribute"), "{body}");

        let misplaced_interval =
            "<!-- agent:exchange interval=5m -->\nq\n<!-- /agent:exchange -->\n";
        let body = component_attr_warning(misplaced_interval)
            .expect("interval outside queue/status warns")
            .message_body();
        assert!(body.contains("queue-or-status attribute"), "{body}");

        let orphaned_mode =
            "<!-- agent:status sync-mode=replace -->\nold\n<!-- /agent:status -->\n";
        let body = component_attr_warning(orphaned_mode)
            .expect("sync-mode without sync warns")
            .message_body();
        assert!(
            body.contains("requires a non-empty `sync` instruction"),
            "{body}"
        );

        let orphaned_interval = "<!-- agent:status interval=5m -->\nold\n<!-- /agent:status -->\n";
        let body = component_attr_warning(orphaned_interval)
            .expect("interval without sync warns")
            .message_body();
        assert!(
            body.contains("requires a non-empty `sync` instruction"),
            "{body}"
        );
    }

    #[test]
    fn place_accepts_id_mode_interval_and_prompt() {
        let place = "\
<!-- agent:place id=\"step-1\" mode=\"sync\" interval=5m prompt=\"Keep it current\" -->
<!-- place:out -->
<!-- /place:out -->
<!-- /agent:place -->
";
        assert!(component_attr_warning(place).is_none(), "{place}");

        let once = "\
<!-- agent:place id=\"step-1\" -->
Rewrite it.
<!-- place:out -->
<!-- /place:out -->
<!-- /agent:place -->
";
        assert!(component_attr_warning(once).is_none());

        let misplaced_id = "<!-- agent:notes id=\"step-1\" -->\ntext\n<!-- /agent:notes -->\n";
        let body = component_attr_warning(misplaced_id)
            .expect("id on notes is queue-only")
            .message_body();
        assert!(body.contains("queue-only"), "{body}");

        let interval = "\
<!-- agent:place id=\"step-1\" interval=5m -->
<!-- place:out -->
<!-- /place:out -->
<!-- /agent:place -->
";
        let body = component_attr_warning(interval)
            .expect("interval without sync warns")
            .message_body();
        assert!(body.contains("requires `mode=\"sync\"`"), "{body}");

        let prompt = "<!-- agent:notes prompt=\"nope\" -->\ntext\n<!-- /agent:notes -->\n";
        let body = component_attr_warning(prompt)
            .expect("prompt is place-only")
            .message_body();
        assert!(body.contains("place-only"), "{body}");
    }
}
