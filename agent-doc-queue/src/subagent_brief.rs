//! Operator authorization carried to a dispatched queue subagent
//! (`#waypostauthorization`).
//!
//! A background subagent dispatched for a `queue_subagent_dispatch` item sees
//! only the prompt its coordinator writes. Without help it gets none of the
//! operator's authorization: the queue's `preset=` symbol lookup, the item's own
//! directive text, or the backlog (or Todo) text an `do [#id]` head points at. It then
//! either refuses outward actions (commit, push) the operator authorized, or the
//! coordinator paraphrases the authorization by hand.
//!
//! This module resolves that authorization from the document, verbatim, and
//! renders a ready-to-paste `subagent_prompt_preamble`. It fails closed: a
//! declared preset that frontmatter does not define is reported as
//! unresolved, its body is never invented, and the preamble tells the
//! subagent no authorization beyond the verbatim item text was resolved.
//! Resolved item and preset directives are current task authorization: a
//! worker must not ask the operator to repeat `go`, `push`, or `#auth` merely
//! to reconfirm an action already named there. Harness-native tool permission
//! remains a separate grant and still uses the operator-request handback.

use agent_doc_element::element;
use serde::{Deserialize, Serialize};

use crate::document_queue::QueueEntry;

/// How much operator authorization was resolved for a dispatch item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizationStatus {
    /// Every declared preset resolved to a frontmatter body.
    Resolved,
    /// No preset applies: the verbatim item (and its backlog text) is the
    /// whole authorization.
    ItemTextOnly,
    /// A preset the queue declares has no frontmatter definition. Fail
    /// closed: nothing beyond the verbatim item text is authorized.
    UnresolvedPreset,
    /// The selected queue's `preset=` and `presets=` carry different nonempty
    /// values. Fail closed: neither spelling is authorization.
    ConflictingPresetAttrs,
}

/// Where a preset applied to the item came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetSource {
    /// `<!-- agent:queue preset="#name" -->` on the selected queue.
    QueueAttr,
    /// `<!-- agent:run preset="#name: body" -->` on the selected queue: an
    /// inline definition whose body is the operator's literal text after the
    /// colon (`#runpresetunresolved`).
    QueueAttrInline,
    /// A body-level `preset #name` line in the selected queue.
    QueueLine,
    /// A registered `#name` token in the item text itself.
    Item,
    /// A callee of a composite preset the item or queue calls
    /// (`#compositepreset`): `#address` under `#address-adversarial-push`
    /// authored as `#address |> #adversarial | #push`.
    Composed,
}

/// One preset whose body is part of the item's authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetAuthorization {
    /// The preset name as declared (canonical frontmatter key when resolved).
    pub name: String,
    pub source: PresetSource,
    /// Whether frontmatter `prompt_presets` / `presets` defines it.
    pub resolved: bool,
    /// The effective preset body after project/session interpolation. `None`
    /// when unresolved (never invented).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// The preset's declared runbook path, as written in frontmatter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runbook: Option<String>,
    /// Optional model policy carried by this structured preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional reasoning-effort policy carried by this structured preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Optional harness (`agent:`) carried by this structured preset
    /// (`#stageagentharness`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// `#multiharnessreview`: canonical harnesses from this preset's
    /// `reviewers:` sequence. Empty when the preset names none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviewers: Vec<String>,
    /// Declared macro parameters (`specs/macros.md`), as `name` or
    /// `name=default`. Empty for a macro without `params`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<String>,
    /// Calls the queue or item makes to a macro that declares `params`, with
    /// their bindings. The body itself stays unexpanded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<MacroCallAuthorization>,
    /// Why a call does not bind or the declaration does not parse. Set only
    /// when [`Self::resolved`] is false: the call fails closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The authored chain of a composite preset (`#compositepreset`), such as
    /// `#address |> #adversarial | #push`. Its callees are listed as their own
    /// [`PresetSource::Composed`] entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composes: Option<String>,
}

/// One macro call and its bound arguments (`specs/macros.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacroCallAuthorization {
    /// The call as written.
    pub text: String,
    /// `(parameter, value)` in declaration order. Values are inert text.
    pub bind: Vec<(String, String)>,
}

/// One tracked item an id-backed head names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedItemAuthorization {
    /// The tracked id, without `#`.
    pub id: String,
    /// The component that holds it (`backlog`, `review`, `pending`, `todo`).
    pub component: String,
    /// The item's text, verbatim, with any continuation lines.
    pub text: String,
}

/// The operator authorization for one dispatched queue item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentAuthorization {
    pub status: AuthorizationStatus,
    /// The queue item, verbatim.
    pub item: String,
    /// Queue-local provenance captured when this item was dispatched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_id: Option<String>,
    /// Tracked items the head names, resolved to their text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracked_items: Vec<TrackedItemAuthorization>,
    /// Ids the head names that no backlog/review/pending/todo item carries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_ids: Vec<String>,
    /// Presets that apply to the item (queue-scoped first, then item tokens).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub presets: Vec<PresetAuthorization>,
    /// Set when the selected queue's `preset=` and `presets=` disagree. The
    /// marker values are not in [`Self::presets`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_attr_conflict: Option<String>,
    /// Resolved harness model override for this dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Resolved harness reasoning-effort override for this dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// `#stageagentharness`: the harness that runs this dispatch (`claude`,
    /// `codex`). `None` keeps the coordinator's own harness. When
    /// [`Self::agent_refusal`] is set this is the refused name as written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The level that chose [`Self::agent`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_source: Option<crate::stage_harness::DispatchSettingSource>,
    /// Why the named harness cannot run this dispatch. Fail closed: the claim
    /// is refused and no other harness is substituted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_refusal: Option<String>,
    /// `#multiharnessreview`: union of preset `reviewers:` lists and the row's
    /// `reviewers=` token. Two or more names require an independent review
    /// from each harness before `REVIEW-CLEAN`. This does not change
    /// [`Self::agent`], the one harness that runs the loop.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviewers: Vec<String>,
    /// Machine-readable copy of the one packet serialized into the submitted prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_context: Option<agent_doc_prompt_context::lineage::PromptContextPacket>,
    /// Paste this verbatim at the top of the subagent's prompt.
    pub subagent_prompt_preamble: String,
    /// `#goalpresetterminal`: the interrupted goal-loop attempt this row was
    /// requeued after. Its hand-back is also appended to the preamble as data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_goal_attempt: Option<crate::goal_preset_terminal::GoalLoopHandoff>,
    /// `#pipeprompt` ` |>`: the previous stage's hand-back this stage takes as
    /// its input. Its data-framed section is part of the preamble.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hand_off_input: Option<crate::hand_off::HandOffInput>,
}

impl SubagentAuthorization {
    /// `#stageagentharness`: refuse the named harness (`reason`), keep the
    /// row unclaimed, and say so in the preamble. Idempotent per reason.
    pub fn refuse_agent(&mut self, reason: String) {
        if self.agent_refusal.as_deref() == Some(reason.as_str()) {
            return;
        }
        if !self.subagent_prompt_preamble.ends_with('\n') {
            self.subagent_prompt_preamble.push('\n');
        }
        self.subagent_prompt_preamble
            .push_str(&agent_refusal_section(&reason));
        self.agent_refusal = Some(reason);
    }

    /// `#stageagentharness`: run the IO availability `probe` (program name in,
    /// `Err(detail)` when it is not installed) on the resolved harness and
    /// refuse it when missing. A refusal already recorded is kept.
    pub fn check_agent_available(&mut self, probe: impl FnOnce(&str) -> Result<(), String>) {
        if self.agent_refusal.is_some() {
            return;
        }
        let Some(agent) = self.agent.clone() else {
            return;
        };
        if let Err(detail) = probe(crate::stage_harness::stage_agent_program(&agent)) {
            self.refuse_agent(crate::stage_harness::unavailable_agent_refusal(
                &agent, &detail,
            ));
        }
    }

    /// Carry `handoff` (an interrupted attempt on this same row) to the next
    /// worker: record it and append its data-framed section to the preamble.
    pub fn attach_prior_goal_attempt(
        &mut self,
        handoff: crate::goal_preset_terminal::GoalLoopHandoff,
    ) {
        if self.prior_goal_attempt.as_ref() == Some(&handoff) {
            return;
        }
        if !self.subagent_prompt_preamble.is_empty()
            && !self.subagent_prompt_preamble.ends_with('\n')
        {
            self.subagent_prompt_preamble.push('\n');
        }
        self.subagent_prompt_preamble.push_str(
            &crate::goal_preset_terminal::prior_attempt_brief_section(&handoff),
        );
        self.prior_goal_attempt = Some(handoff);
    }
}

const TRACKED_COMPONENTS: &[&str] = &["backlog", "review", "pending"];

/// Resolve the item an id-backed head names: tracked work first, then the
/// `agent:todo` item that OWNS the id (`#todosync`). A `do [#id]` head may name
/// an operator Todo; its brief quotes the Todo with its nested sub-items and
/// replies verbatim, exactly as it quotes a backlog item.
pub(crate) fn tracked_item(
    content: &str,
    components: &[element::Component],
    id: &str,
) -> Option<TrackedItemAuthorization> {
    tracked_work_item(content, components, id).or_else(|| {
        agent_doc_element::todo::todo_item_owning_id(content, id).map(|todo| {
            TrackedItemAuthorization {
                id: todo.id,
                component: "todo".to_string(),
                text: todo.text,
            }
        })
    })
}

fn tracked_work_item(
    content: &str,
    components: &[element::Component],
    id: &str,
) -> Option<TrackedItemAuthorization> {
    components
        .iter()
        .filter(|c| TRACKED_COMPONENTS.contains(&c.name.as_str()))
        .find_map(|comp| {
            let (_, items, _) =
                agent_doc_element_backlog::backlog::parse_items(comp.content(content));
            items
                .into_iter()
                .find(|item| !item.id.is_empty() && item.id.eq_ignore_ascii_case(id))
                .map(|item| {
                    let mut text = item.text.trim_end().to_string();
                    let continuation = item.continuation.trim_end();
                    if !continuation.trim().is_empty() {
                        text.push('\n');
                        text.push_str(continuation);
                    }
                    TrackedItemAuthorization {
                        id: item.id,
                        component: comp.name.clone(),
                        text,
                    }
                })
        })
}

/// The plan's origin queue for `item`.
///
/// A plan ranges across every `agent:run` and `agent:loop`. The origin is the
/// section that contains the head, so a later section's subprompts and
/// follow-ups stay in that section. When the selected queue also contains the
/// head, the origin stays the selected queue: a mirrored head does not move.
/// An unmatched item keeps the selected queue.
/// [`origin_queue_id`] for `content`: the queue a worker's follow-up rows
/// land in. `queue report-complete` uses it to place a hand-back's open items
/// in the same queue the dispatch brief named (`#workerresponsestructure`).
pub fn origin_queue_id_for_item(content: &str, item: &str) -> Option<String> {
    let components = element::parse(content).ok()?;
    origin_queue_id(content, &components, item)
}

fn origin_queue_id(content: &str, components: &[element::Component], item: &str) -> Option<String> {
    let queues = crate::queue_graph::QueueSet::parse(content, components).ok()?;
    let contains = |block: &crate::queue_graph::QueueBlock<'_>| block_contains_head(block, item);
    if let Some(selected) = queues.selected()
        && contains(selected)
    {
        return Some(selected.id.clone());
    }
    if let Some(block) = queues.blocks().iter().find(|block| contains(block)) {
        return Some(block.id.clone());
    }
    queues.selected().map(|block| block.id.clone())
}

fn block_contains_head(block: &crate::queue_graph::QueueBlock<'_>, item: &str) -> bool {
    let entries = crate::nested_claim_steer::expand_slice_if_installed(&block.entries);
    entries.iter().enumerate().any(|(index, entry)| {
        matches!(entry, QueueEntry::Prompt(_))
            && crate::document_queue::row_matches_submitted_head_text(entries.as_ref(), index, item)
    })
}

/// The selected queue's `preset=` attribute policy.
fn selected_queue_prompt_attrs(
    content: &str,
    components: &[element::Component],
) -> crate::prompt_component_attrs::PromptComponentAttrs {
    match crate::queue_set::selected_component(content, components) {
        Ok(Some(queue)) => {
            crate::prompt_component_attrs::prompt_component_attrs_for(queue, "queue")
        }
        _ => Default::default(),
    }
}

/// Preset names the selected queue declares: every reference in its
/// `preset=` attr (lookup names and inline `#name: body` definitions alike),
/// then any body-level `preset <name>` lines.
fn queue_preset_names(
    content: &str,
    components: &[element::Component],
    attrs: &crate::prompt_component_attrs::PromptComponentAttrs,
    effective: &agent_doc_frontmatter::frontmatter::PromptPresets,
) -> Vec<(String, PresetSource, Option<String>)> {
    let mut names = Vec::new();
    let Ok(Some(queue)) = crate::queue_set::selected_component(content, components) else {
        return names;
    };
    for reference in attrs.preset_refs(effective) {
        use crate::prompt_component_attrs::PresetRef;
        let (source, call) = match reference {
            PresetRef::Lookup(_) => (PresetSource::QueueAttr, None),
            PresetRef::Call { call, .. } => (PresetSource::QueueAttr, Some(call.to_string())),
            PresetRef::Inline { .. } => (PresetSource::QueueAttrInline, None),
            // `specs/macros.md`: an inline signature defines a macro for the
            // items to call; it is not applied to every item without arguments.
            PresetRef::InlineWithParams { .. } => continue,
        };
        names.push((reference.name().to_string(), source, call));
    }
    if let Ok(entries) = crate::document_queue::parse(queue.content(content)) {
        for entry in entries {
            if let QueueEntry::Preset(name) = entry {
                names.push((name, PresetSource::QueueLine, None));
            }
        }
    }
    names
}

/// Bind one queue-attribute call (`#port(pr=200)`) or bare queue reference
/// against `key`'s declaration.
fn bind_queue_reference(
    presets: &agent_doc_frontmatter::frontmatter::PromptPresets,
    key: &str,
    call: Option<&str>,
) -> crate::queue_response::QueueMacroCall {
    use agent_doc_frontmatter::macro_call;
    let text = call.unwrap_or(key).to_string();
    let args = call
        .and_then(|call| macro_call::parse_call_at(call, 0, |_| Some(Default::default())))
        .map(|parsed| parsed.args)
        .unwrap_or(macro_call::CallArgs::Bare { trailing: None });
    let bindings = presets
        .macro_params(key)
        .and_then(|params| macro_call::bind(&params, &args).map_err(|err| err.to_string()))
        .map_err(|err| format!("`{text}` {err}"));
    crate::queue_response::QueueMacroCall {
        name: key.to_string(),
        text,
        bindings,
    }
}

/// A queue item's structural own id, if any, and its explicit tracked
/// references in brief order. Tracking and steering share this resolver.
pub fn tracked_ids_for_item(item: &str) -> Vec<String> {
    let mut ids = crate::queue_claim::referenced_queue_ids(item);
    if let agent_doc_element_queue::QueueItemIdentity::Id(id) =
        crate::queue_claim::claim_identity(item)
    {
        let id = id.to_ascii_lowercase();
        ids.retain(|reference| reference != &id);
        ids.insert(0, id);
    }
    ids
}

/// Resolve the operator authorization for dispatch item `item` of `content`.
/// `document` is the path the preamble names.
pub fn subagent_authorization(document: &str, content: &str, item: &str) -> SubagentAuthorization {
    let components = element::parse(content).unwrap_or_default();
    let frontmatter = agent_doc_frontmatter::frontmatter::parse(content)
        .ok()
        .map(|(fm, _)| fm);
    let presets = frontmatter
        .as_ref()
        .map(|fm| fm.prompt_presets.clone())
        .unwrap_or_default();
    let submitted = crate::queue_response::submitted_queue_prompt_with_context(content, item);
    subagent_authorization_with_presets(
        document,
        content,
        item,
        &components,
        &presets,
        Some(submitted.as_str()),
    )
}

/// Resolve subagent authorization with caller-provided effective presets.
///
/// `submitted_prompt` is the `#nestsubmit` text for this item. `None` resolves
/// the first live row whose work text matches `item`.
pub fn subagent_authorization_with_presets(
    document: &str,
    content: &str,
    item: &str,
    components: &[element::Component],
    presets_map: &agent_doc_frontmatter::frontmatter::PromptPresets,
    submitted_prompt: Option<&str>,
) -> SubagentAuthorization {
    // `#runpresetunresolved`: an inline `preset="#name: body"` definition on
    // the selected queue resolves exactly like a frontmatter entry, for the
    // queue attribute and for item/lineage tokens naming it alike.
    let queue_prompt_attrs = selected_queue_prompt_attrs(content, components);
    let preset_attr_conflict = queue_prompt_attrs
        .preset_conflict
        .as_ref()
        .map(ToString::to_string);
    let queue_default_names =
        queue_preset_names(content, components, &queue_prompt_attrs, presets_map);
    let preset_scope = queue_prompt_attrs.preset_scope(presets_map);
    let overlaid = queue_prompt_attrs.overlay_inline_presets(presets_map);
    let presets_map = &overlaid;
    let composite_chains = crate::composite_preset::composites(presets_map);
    // `#compositepreset`: the macros the queue and item call by name, read
    // before the push closure borrows `presets`, so their callees can follow.
    let called_names = queue_default_names
        .iter()
        .map(|(name, _, _)| name.clone())
        .collect::<Vec<_>>()
        .join(" ");
    let mut presets: Vec<PresetAuthorization> = Vec::new();
    // `specs/macros.md`: each call's bindings are listed beside the macro, and
    // a call that does not bind fails closed like an undefined preset.
    let mut push_preset =
        |requested: &str,
         source: PresetSource,
         call: Option<crate::queue_response::QueueMacroCall>| {
            let requested = requested.trim().trim_matches(|c| c == '"' || c == '\'');
            if requested.is_empty() {
                return;
            }
            let key = agent_doc_frontmatter::frontmatter::resolve_prompt_preset_key(
                presets_map,
                requested,
            );
            let name = key.clone().unwrap_or_else(|| requested.to_string());
            let index = match presets
                .iter()
                .position(|p| p.name.eq_ignore_ascii_case(&name))
            {
                Some(index) => index,
                None => {
                    let (body, runbook, model, effort, agent, reviewers) = match &key {
                        Some(key) => (
                            presets_map.get(key.as_str()).cloned(),
                            presets_map.runbook(key).map(str::to_string),
                            presets_map.model(key).map(str::to_string),
                            presets_map.effort(key).map(str::to_string),
                            presets_map.agent(key).map(str::to_string),
                            presets_map.reviewers(key),
                        ),
                        None => (None, None, None, None, None, Vec::new()),
                    };
                    let (params, error) = match key.as_deref().map(|key| presets_map.params(key)) {
                        Some(Ok(params)) => (
                            params
                                .unwrap_or_default()
                                .iter()
                                .map(ToString::to_string)
                                .collect(),
                            None,
                        ),
                        Some(Err(err)) => (Vec::new(), Some(format!("`{name}` params: {err}"))),
                        None => (Vec::new(), None),
                    };
                    presets.push(PresetAuthorization {
                        name: name.clone(),
                        source,
                        resolved: body.is_some() && error.is_none(),
                        body,
                        runbook,
                        model,
                        effort,
                        agent,
                        reviewers,
                        params,
                        calls: Vec::new(),
                        error,
                        composes: key.as_deref().and_then(|key| {
                            composite_chains
                                .iter()
                                .find(|(name, _)| name == key)
                                .map(|(_, chain)| chain.clone())
                        }),
                    });
                    presets.len() - 1
                }
            };
            let preset = &mut presets[index];
            let call = match (call, key.as_deref()) {
                (Some(call), _) => Some(call),
                (None, Some(key)) if preset.resolved => {
                    Some(bind_queue_reference(presets_map, key, None))
                }
                _ => None,
            };
            let Some(call) = call else {
                return;
            };
            match call.bindings {
                Ok(bindings) if !preset.params.is_empty() => {
                    let entry = MacroCallAuthorization {
                        text: call.text,
                        bind: bindings
                            .into_iter()
                            .map(|binding| (binding.name, binding.value))
                            .collect(),
                    };
                    if !preset.calls.contains(&entry) {
                        preset.calls.push(entry);
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    preset.resolved = false;
                    preset.error.get_or_insert(err);
                }
            }
        };
    for (name, source, call) in queue_default_names {
        let call = call.map(|call| {
            let key =
                agent_doc_frontmatter::frontmatter::resolve_prompt_preset_key(presets_map, &name)
                    .unwrap_or_else(|| name.clone());
            bind_queue_reference(presets_map, &key, Some(&call))
        });
        push_preset(&name, source, call);
    }
    // A nested leaf inherits its parent lineage as prompt context. Resolve
    // preset tokens from that lineage as well as from the leaf itself; after
    // parents became context-only, looking at `item` alone silently dropped a
    // parent `#review` / `#rebase` authorization from the dispatched leaf.
    let item_preset_scope = crate::queue_response::nest_vector_in_document(content, item)
        .unwrap_or_else(|| item.into());
    for call in crate::queue_response::queue_prompt_macro_calls(&item_preset_scope, presets_map) {
        let name = call.name.clone();
        push_preset(&name, PresetSource::Item, Some(call));
    }
    // `#compositepreset`: a composite's callees authorize the item exactly as
    // the written chain would, so their bodies, final states and binding
    // rules reach the worker.
    let called = format!("{called_names} {}", &*item_preset_scope);
    for name in crate::composite_preset::composed_preset_names(&called, &composite_chains) {
        push_preset(&name, PresetSource::Composed, None);
    }

    let ids = tracked_ids_for_item(item);
    let mut tracked_items = Vec::new();
    let mut unresolved_ids = Vec::new();
    for id in ids {
        match tracked_item(content, components, &id) {
            Some(found) => tracked_items.push(found),
            None => {
                // A preset-only id (`#gh-fix`) is a command, not missing work.
                // A reserved operator-request id is the worker's own question
                // annotation, not a backlog item to invent (`#nestedoutwardauth`).
                if id.starts_with(SUBAGENT_OPERATOR_REQUEST_ID_PREFIX)
                    || presets
                        .iter()
                        .any(|p| p.name.trim_start_matches('#').eq_ignore_ascii_case(&id))
                {
                    continue;
                }
                unresolved_ids.push(id);
            }
        }
    }

    let status = if preset_attr_conflict.is_some() {
        AuthorizationStatus::ConflictingPresetAttrs
    } else if presets.iter().any(|p| !p.resolved) {
        AuthorizationStatus::UnresolvedPreset
    } else if presets.is_empty() {
        AuthorizationStatus::ItemTextOnly
    } else {
        AuthorizationStatus::Resolved
    };
    let queue_id = origin_queue_id(content, components, item);
    let queue_policy = crate::queue_set::selected_component(content, components)
        .ok()
        .flatten()
        .map(|queue| {
            (
                queue.attrs.get("model").map(String::as_str),
                queue.attrs.get("effort").map(String::as_str),
                queue.attrs.get("agent").map(String::as_str),
            )
        });
    let frontmatter = agent_doc_frontmatter::frontmatter::parse(content)
        .ok()
        .map(|(fm, _)| fm)
        .unwrap_or_default();
    let preset_policy = |field: fn(&PresetAuthorization) -> Option<&String>| {
        presets
            .iter()
            .filter(|preset| preset.source == PresetSource::Item)
            .chain(
                presets
                    .iter()
                    .filter(|preset| preset.source != PresetSource::Item),
            )
            .find_map(field)
            .map(String::as_str)
    };
    // `#stageagentharness`: a ` |>` stage's own `agent=` / `model=` /
    // `effort=` tokens come first, then a plain row's own tokens
    // (`#agentownagent`); then the queue marker, the presets and the
    // frontmatter defaults, per field (`stage_harness::resolve_launch_policy`).
    let (own, own_source) = crate::hand_off::dispatch_settings_for_item(content, item).unwrap_or((
        Default::default(),
        crate::stage_harness::DispatchSettingSource::Stage,
    ));
    let empty = agent_doc_element_queue::stage_settings::StageSettings::default();
    let (stage, row) = match own_source {
        crate::stage_harness::DispatchSettingSource::Row => (&empty, &own),
        _ => (&own, &empty),
    };
    let policy = crate::stage_harness::resolve_launch_policy(
        [
            stage.agent.as_deref(),
            row.agent.as_deref(),
            queue_policy.and_then(|policy| policy.2),
            preset_policy(|preset| preset.agent.as_ref()),
            frontmatter.subagent_agent.as_deref(),
        ],
        [
            stage.model.as_deref(),
            row.model.as_deref(),
            queue_policy.and_then(|policy| policy.0),
            preset_policy(|preset| preset.model.as_ref()),
            frontmatter.subagent_model.as_deref(),
        ],
        [
            stage.effort.as_deref(),
            row.effort.as_deref(),
            queue_policy.and_then(|policy| policy.1),
            preset_policy(|preset| preset.effort.as_ref()),
            frontmatter.subagent_effort.as_deref(),
        ],
    );
    let crate::stage_harness::LaunchPolicy {
        agent,
        agent_source,
        agent_refusal,
        model,
        effort,
    } = policy;
    let mut reviewers = Vec::new();
    for preset in presets.iter().filter(|preset| preset.resolved) {
        for harness in &preset.reviewers {
            if !reviewers.contains(harness) {
                reviewers.push(harness.clone());
            }
        }
    }
    for settings in [stage, row] {
        for harness in crate::goal_preset_terminal::review_harnesses_from_setting(
            settings.reviewers.as_deref(),
        ) {
            if !reviewers.contains(&harness) {
                reviewers.push(harness);
            }
        }
    }
    let mut authorization = SubagentAuthorization {
        status,
        item: item.trim().to_string(),
        queue_id,
        tracked_items,
        unresolved_ids,
        presets,
        preset_attr_conflict,
        model,
        effort,
        agent,
        agent_source,
        agent_refusal: None,
        reviewers,
        prompt_context: None,
        subagent_prompt_preamble: String::new(),
        prior_goal_attempt: None,
        hand_off_input: None,
    };
    let computed;
    let attached;
    let submitted = match submitted_prompt {
        Some(prompt) if agent_doc_prompt_context::lineage::split(prompt).0.is_some() => prompt,
        Some(prompt) => {
            computed = crate::queue_response::submitted_queue_prompt_with_context(content, item);
            if let Some(packet) = agent_doc_prompt_context::lineage::split(&computed).0 {
                attached = agent_doc_prompt_context::lineage::attach(&packet, prompt);
                attached.as_str()
            } else {
                // Queue slash commands such as `/goal ...` intentionally have no
                // lineage envelope. Preserve the submitted command verbatim
                // instead of assuming every canonical queue prompt has context.
                prompt
            }
        }
        None => {
            computed = crate::queue_response::submitted_queue_prompt_with_context(content, item);
            computed.as_str()
        }
    };
    authorization.prompt_context = agent_doc_prompt_context::lineage::split(submitted).0;
    authorization.subagent_prompt_preamble =
        render_preamble(document, content, &authorization, submitted, preset_scope);
    // `#pipeprompt` ` |>`: a later stage runs in a new worker, so the previous
    // stage's hand-back is carried here, read from the current document.
    if let Some(input) = crate::hand_off::hand_off_input_for_item(content, item) {
        if !authorization.subagent_prompt_preamble.ends_with('\n') {
            authorization.subagent_prompt_preamble.push('\n');
        }
        authorization
            .subagent_prompt_preamble
            .push_str(&crate::hand_off::hand_off_input_brief_section(&input));
        authorization.hand_off_input = Some(input);
    }
    if let Some(refusal) = agent_refusal {
        authorization.refuse_agent(refusal);
    }
    authorization
}

/// `#multiharnessreview`: one independent review per named harness before
/// `REVIEW-CLEAN`. `agent=` still names only the loop worker.
fn multi_harness_review_section(harnesses: &[String]) -> String {
    let list = harnesses
        .iter()
        .map(|harness| format!("`{harness}`"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "\nMulti-harness review (`#multiharnessreview`): this item requires an independent review from each of {list}. \
`agent=` still names only the harness that runs this loop. A review by the owning harness alone does not count. \
Dispatch one reviewer per named harness with `queue claim --harness <name>` or the owning session's native spawn. \
The reviewer must not have implemented the tree. Before `REVIEW-CLEAN`, the hand-back has one line per harness and every line names the same target (at least 7 characters, not a placeholder): \
`HARNESS-REVIEW <harness> tree=<sha>` or `HARNESS-REVIEW <harness> head=<sha>`. \
`BLOCKED` does not need those lines.\n"
    )
}

/// `#stageagentharness`: the preamble section of a refused stage harness.
fn agent_refusal_section(reason: &str) -> String {
    format!(
        "\nStage harness refused (`#stageagentharness`): {reason}. Do not start this worker on any harness: the claim is refused, and substituting another harness would run a stage the operator assigned elsewhere. The coordinator leaves the row unclaimed and reports this blocker; the operator fixes the stage's `agent=` (or installs the harness).\n"
    )
}

/// Live nested sub-prompts that name `push` or `publish` (`#nestedoutwardauth`).
///
/// A trailing `⟦effect:N⟧` marker is not part of the directive. A struck child
/// and a negated line (`do not push`, `never publish`) grant nothing.
fn nested_outward_action_lines(item: &str) -> Vec<String> {
    agent_doc_element_queue::subprompts::subprompt_rows(item)
        .into_iter()
        .filter(|row| !agent_doc_element_queue::subprompts::subprompt_row_is_struck(row))
        .filter_map(|row| {
            let row = agent_doc_element_queue::strip_attempt_projection_prefix(&row);
            let row = crate::document_queue::strip_queue_effect_annotation(row.trim());
            let row = row.trim().to_string();
            (!row.is_empty() && line_names_outward_action(&row)).then_some(row)
        })
        .collect()
}

fn line_names_outward_action(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    ["push", "publish"].into_iter().any(|token| {
        if !lower
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .any(|word| word == token)
        {
            return false;
        }
        let negated = [
            format!("not {token}"),
            format!("never {token}"),
            format!("without {token}"),
            format!("no {token}"),
            format!("don't {token}"),
            format!("dont {token}"),
        ];
        !negated.iter().any(|phrase| lower.contains(phrase.as_str()))
    })
}

fn quote(text: &str) -> String {
    text.trim_end()
        .lines()
        .map(|line| {
            if line.is_empty() {
                ">".to_string()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The scratch-isolation coordinator rule, as a string literal so other
/// crates can `concat!` it into their own `&'static str` guidance
/// (exchange-subagent dispatch has no preamble). Concurrent subagents
/// dispatched by one coordinator share its scratchpad, and a fixed
/// message-file path there let one subagent's commit carry a sibling's
/// message.
#[macro_export]
macro_rules! subagent_scratch_isolation_rule {
    () => {
        "Scratch isolation: concurrent subagents share one scratchpad, so each subagent passes its \
         commit message through `git commit -F -` (a stdin heredoc) or a file inside its own \
         worktree, never a file in a shared scratchpad or /tmp, and puts any other temp file in its \
         own worktree or a unique `mktemp` path."
    };
}

/// The scratch-isolation rule (`subagent_scratch_isolation_rule!`), restated
/// in every preamble and appended to the exchange-subagent dispatch texts.
pub const SUBAGENT_SCRATCH_ISOLATION_RULE: &str = subagent_scratch_isolation_rule!();

/// The live-tmux isolation coordinator rule (`#tmuxkittyterminal`), as a
/// string literal so other crates can `concat!` it like the scratch rule.
/// Subagents run inside the operator's tmux, so `$TMUX` points every bare
/// `tmux` command at the operator's server, and tmux reads `$TMUX` before
/// `TMUX_TMPDIR`. On 2026-10-26 a subagent tore down its test server with
/// `TMUX_TMPDIR=<dir> tmux kill-server` and killed the operator's server,
/// every agent pane, and the terminal. The `PreToolUse` hook enforces the
/// kill half of this rule; the brief states all of it.
#[macro_export]
macro_rules! subagent_tmux_isolation_rule {
    () => {
        "Live tmux isolation: you run inside the operator's live tmux server, and `$TMUX` points \
         every bare `tmux` command at it. tmux reads `$TMUX` before `TMUX_TMPDIR`, so \
         `TMUX_TMPDIR=<dir>` alone isolates nothing. Run every tmux command against a test \
         server, setup and teardown included, with BOTH `env -u TMUX` and a private socket \
         (`env -u TMUX tmux -L <unique-name> ...`, or `-S <path>`), and tear it down by that \
         name or by its exact pid only. Never kill, \
         respawn, send keys to, or resize the operator's server, sessions, windows, or panes, and \
         never `pkill`/`killall` tmux or the terminal."
    };
}

/// The live-tmux isolation rule (`subagent_tmux_isolation_rule!`), restated
/// in every preamble and appended to the exchange-subagent dispatch texts.
pub const SUBAGENT_TMUX_ISOLATION_RULE: &str = subagent_tmux_isolation_rule!();

/// `#workerresponsestructure`: the hand-back shape every brief asks for.
/// `queue report-complete` renders a hand-back with these labels into the
/// response structure and queues each **Action items** entry as a follow-up
/// row after the originating head, so work the worker reports is never buried.
/// Each bullet names its owner (`agent:` / `human (<who>):` / `operator:`), so
/// a row only a person can close waits on the operator instead of reading as
/// dispatchable agent work (`#humanfollowupowner`). **Notes** are never queued
/// (`#handbackopenitemstriage`).
#[macro_export]
macro_rules! subagent_handback_shape_rule {
    () => {
        "Report back in this shape, one bold label per section, so `agent-doc queue report-complete` renders it into the response structure: **Summary** (one or two sentences); **Answers** (only when the queue item asks two or more questions: one `- ` bullet per question, in order, that names the question and answers it directly, saying what exists, where, and what is still missing; report-complete refuses a sectioned hand-back with fewer bullets than questions, and the queue response tree shows every bullet, `#q-ec7db1a1e445`); **What changed** (branch, every commit SHA, files changed); **Verification** (the exact commands run and their results); **Action items** (one `- ` bullet per piece of work someone still has to do, or `none`; first do every action the authorization above covers yourself, such as waiting for CI and fixing what it finds, committing, and pushing, so an `agent:` bullet names only agent work you could not do in this attempt, such as an install the coordinator rules reserve for the coordinator; the coordinator does each `agent:` bullet in the same turn, before closeout, so it never waits for the operator (`#finishactionable`); start each bullet with its owner: `- agent: …` for work an agent can do, `- human (<who>): …` or `- operator: …` for an action only a person can take, such as another reviewer approving a pull request, an org owner or repo admin changing a setting, or an operator decision; report-complete queues each bullet as a follow-up row after the originating head, where an `agent:` row is agent work to finish now and a `human`/`operator` row waits on the operator as `[operator-verify]` (`#humanfollowupowner`). When remaining work is agent work that should run once a pull request merges, an issue closes, or a time is reached, encode that listener on the `agent:` bullet as `until=pr:merged:<pull URL>` with no space inside the token (also `until=issue:closed:<issue URL>` or `until=time:<ISO-8601>`). Do not write `operator: after #N merges, <agent work>`: an `[operator-verify]` row is not dispatched when the merge is detected (`#prompteventlistener`). Example: `- agent: re-run Preflight on haiven-api #1006 until=pr:merged:https://github.com/haiven-dev/haiven-api/pull/1028`. When a bullet belongs to a subject headed in the queue by a `- ### <title> [#<slug>]` row, add `subject=#<slug>` to that bullet with no space inside the token, for example `- operator: approve the invoice export subject=#billing`: report-complete places the row under that subject head, and Loose ends names the subject on its line (`#subjectgroup`). To start a new subject, name a new slug and give its title in double quotes right after a `:`, for example `subject=#billing:\"Invoice export\"`: report-complete creates the `- ### <title> [#<slug>]` head after the originating head and places the row under it, and later bullets name the same slug. Reuse a live head's slug rather than coining a near-duplicate, and never edit a head's title: the operator owns it. Before a new `🙋` follow-up is added, check the live `🙋` rows and update a matching ask instead of appending a duplicate (`#consolidateasks`): a re-review or approval of the same pull request stays one row pointed at the current head, and report-complete does that update when this Action item names the current head. Do not add another row per commit, so put nothing else here and do not also list those as follow-ups. When a live `🙋` row already asks what this Action item asks, write `updates [#<id>]` with that row's trailing id and only what changed: report-complete adds it to that row as an update instead of a second row (`#consolidateasks`). Write an operator decision so it can be answered where it appears: name each option and what choosing it does.); **Notes** (one `- ` bullet per limit, state, or FYI that asks for no work, or `none`; never queued); **Next actions** (remaining steps, and any follow-up queue heads in order). Keep every section short (`#responsetreeshape`): use `Label: value` lines and one-fact bullets instead of paragraphs, break longer prose into a nested list under one headline, end each list by saying whether it is complete (or `none`), and prefer several top-level bullets over deep nesting. Complete the prompt before handing back. A blocker is only the review structure (`<!-- agent-doc:prompt-blocker -->` with the incomplete work, **Complete by:**, and **Prompt:** as quoted in the brief). In **Complete by:** name who needs to do what, including the specific decision or confirmation when a person must act. This step appears on the queue response. Continue any authorized action you can do now before declaring a blocker. Use **Evidence:** only for an external condition that must change before an agent can resume, with the concrete current observation, such as `artifact service status: unavailable`. The exact row then waits until a fresh observation changes that evidence or an operator resolves the review. When the row waits on one outside dependency that no agent can advance, such as another pull request a person must merge, hand back one line `BLOCKED-BEHIND #<id> <reason and link>` instead, for example `BLOCKED-BEHIND #pr461 waiting on https://github.com/o/r/pull/461 to merge`: report-complete records `(stays open: blocked behind #<id>; …)` on the row's tracked item, releases the attempt, and parks the row as ⛔ until that dependency resolves (`#externalblockerhandback`). When that dependency is a pull request merging, an issue closing, or a point in time, name it as a typed condition instead, in the `until=` token form the document parser reads, with no space inside the condition, for example `BLOCKED-BEHIND until=pr:merged:https://github.com/o/r/pull/461 <reason>`, `until=issue:closed:<issue URL>`, or `until=time:<ISO-8601 instant>`: report-complete records `(stays open: until <condition>; …)`, and the row returns to 📥 by itself once background maintenance observes the condition true, with no model turn (`#untilcondition`). A `#<id>` line whose reason links exactly that pull request or issue is recorded the same way. Otherwise, prose in `agent:exchange` does not complete the prompt, and a non-completing prose blocker is requeued (`#promptpressure`)."
    };
}

/// [`subagent_handback_shape_rule!`] as a constant.
pub const SUBAGENT_HANDBACK_SHAPE_RULE: &str = subagent_handback_shape_rule!();

/// Marker line that opens every preamble.
pub const SUBAGENT_PREAMBLE_MARKER: &str =
    "[agent-doc] operator authorization for a dispatched queue item (#waypostauthorization)";

/// Reserved tracked-id prefix for a blocking request a worker routes through
/// its coordinator. Every request packet appends a request-specific suffix so
/// two pending questions never claim the same document identity.
pub const SUBAGENT_OPERATOR_REQUEST_ID_PREFIX: &str = "subagent-operator-request-";

/// Marker template that opens a blocking request. Workers replace
/// `<unique-id>` with a short request-specific suffix.
pub const SUBAGENT_OPERATOR_REQUEST_MARKER: &str =
    "[#subagent-operator-request-<unique-id>] subagent operator request";

/// Read compatibility for packets emitted before request-specific ids.
pub const LEGACY_SUBAGENT_OPERATOR_REQUEST_MARKER: &str =
    "[#subagent-operator-request] subagent operator request";

/// Agent-owned lifecycle/disposition choices are not operator questions.
///
/// The worker and coordinator already have the queue item, prompt tree,
/// resolved presets, and current evidence needed to choose how authorized work
/// continues. Routing that bookkeeping back to the operator stalls the queue
/// without obtaining any product or authorization input.
pub const SUBAGENT_PROCEDURAL_CHOICE_RULE: &str = concat!(
    "Before sending an operator request, classify the missing input. Do not ask the operator to ",
    "choose an agent-doc lifecycle or work-disposition step for already-authorized work. Choices ",
    "such as `leave-tracked`, `review`, or `address`, queue/review/todo placement, which worker ",
    "continues, or whether to keep incomplete work open are agent-owned procedural choices. ",
    "Resolve them from the queue item, its prompt tree, resolved macros, current evidence, and ",
    "completion state: continue the concrete authorized objective while actionable work remains; ",
    "use a genuine review/external gate only when execution is complete; otherwise keep the item ",
    "tracked with its concrete blocker. Ask the operator only when the answer changes product ",
    "behavior or scope, supplies an external fact the agents cannot know, authorizes an outward ",
    "action not already authorized, or must be granted by the harness permission UI.\n"
);

/// A child-role capability restriction is coordinator work, not an operator
/// question. Some harnesses expose an action only to their main session even
/// though the dispatched worker has all authorization and inputs needed for it.
pub const SUBAGENT_COORDINATOR_ACTION_FALLBACK_RULE: &str = concat!(
    "If the harness blocks an action only because this subagent role cannot invoke a tool or ",
    "capability that the coordinator's main session can invoke, do not turn that role restriction ",
    "into an operator question or a permission denial. Send the coordinator the exact blocked ",
    "action, all inputs and target scope, the exact harness block, and any prepared artifact through ",
    "the native parent-message mechanism; if messaging is unavailable, return them as your result ",
    "under `Coordinator action fallback`. Keep the queue item incomplete while that effect remains. ",
    "The coordinator must perform the already-authorized action from the main session, invoke any ",
    "main-session approval UI for that exact action, verify its receipt, and send the receipt back to ",
    "the same worker when continuation is available. Use the operator-request packet only when ",
    "authorization or genuinely operator-owned input is missing, or when the main session also ",
    "cannot perform or present the action. (`#harnessactionfallback`)\n"
);

/// The tracked id carried by a subagent operator-request marker line.
///
/// New markers require a non-empty alphanumeric/hyphen suffix. The fixed
/// legacy marker remains readable so existing session history and retained
/// closeouts still parse, but the worker protocol never emits it.
pub fn subagent_operator_request_id(line: &str) -> Option<&str> {
    const MARKER_SUFFIX: &str = "] subagent operator request";
    let line = line.trim();
    if line == LEGACY_SUBAGENT_OPERATOR_REQUEST_MARKER {
        return Some("subagent-operator-request");
    }
    let id = line.strip_prefix("[#")?.strip_suffix(MARKER_SUFFIX)?;
    let suffix = id.strip_prefix(SUBAGENT_OPERATOR_REQUEST_ID_PREFIX)?;
    let mut chars = suffix.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphanumeric() || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '-') {
        return None;
    }
    Some(id)
}

/// Cross-harness fallback for questions and permission requests that a background
/// worker cannot present to the operator itself. The field names are deliberately
/// stable and emphasized in a Markdown list so people can scan the packet while
/// the coordinator can preserve the complete request in `agent:exchange`. The
/// free-text values of `queue_item`, `request`, and `context` are nested beneath
/// their key bullet so a long value never runs on beside the key.
pub const SUBAGENT_OPERATOR_REQUEST_PROTOCOL: &str = concat!(
    "After applying `#harnessactionfallback`, if required scope or a choice is still missing, or a protected tool action still requires ",
    "harness approval, do not guess or silently deny it. Send the coordinator this exact packet ",
    "before ",
    "stopping; use the harness's native parent-message mechanism when available, otherwise ",
    "return the packet as your result:\n\n",
    "[#subagent-operator-request-<unique-id>] subagent operator request\n",
    "- *queue_item:*\n",
    "  - <origin-queue-item>\n",
    "- *kind:* question | permission\n",
    "- *blocking:* true\n",
    "- *request:*\n",
    "  - <exact question or exact tool/action requiring permission>\n",
    "- *context:*\n",
    "  - <why it is needed>\n",
    "  - <current state>\n",
    "  - <target/scope>\n",
    "  - <risk or effect>\n",
    "- *recommendation:*\n",
    "  - **<label>**: <reason, from the current evidence>\n",
    "- *choices:*\n",
    "  - **<label>**: <effect>\n\n",
    "Replace `<unique-id>` with a short request-specific lowercase suffix using letters, digits, ",
    "and hyphens. Use a different marker id for every request packet in the session document; ",
    "never reuse the legacy fixed `[#subagent-operator-request]` id. ",
    "Put the `queue_item`, `request`, and `context` text in a nested list beneath its key line, ",
    "never on the key line itself; split the context into short bullets, one fact per bullet. ",
    "The context renders beside the choices in the operator's queue row, so state there what each ",
    "term in a choice refers to: a bare `#4` needs its repository and what it does. ",
    "Keep the rendered `queue_item` value unchanged; it links this packet to the exact queue row. ",
    "Include every offered choice; write `- *choices:* []` only when the harness supplied none. ",
    "When you recommend one choice, write `recommendation` above `choices`, as one row naming its ",
    "exact label; otherwise omit the field. Prose outside the packet does not reach the operator's ",
    "structured row. ",
    "Claude Code may surface a background worker's tool-permission prompt natively, and Codex ",
    "provides inter-agent messaging; Grok Build and OpenCode may require returning the packet ",
    "through the child result. In every harness, the coordinator records the packet verbatim in ",
    "`agent:exchange`, presents the request from the main session, and sends the operator's answer ",
    "back to the same worker when continuation is available. A chat reply is context, not a tool ",
    "permission grant: retry a protected action only after the harness permission system records ",
    "the grant for that exact action.\n"
);

/// Task authorization guidance emitted only when all declared presets resolved
/// (or when the item text is the whole authorization). An unresolved preset
/// must not inherit example outward actions from this text.
/// `#effectbeforecloseout`: resolved authorization makes named effects worker
/// work, not coordinator-closeout leftovers.
pub const SUBAGENT_RESOLVED_AUTHORIZATION_RULE: &str = concat!(
    "The queue item and resolved macro lookup values above are current operator authorization for the ",
    "work and actions they name. If they say `go`, `push`, `publish`, `commit + push`, or carry an ",
    "authorizing macro such as `#auth`, do the work without asking the operator to repeat those ",
    "words, reconfirm, or invoke the macro again. Complete each authorized outward effect before ",
    "handback and include its result or receipt; returning a prepared artifact does not defer the ",
    "effect to coordinator closeout (`#effectbeforecloseout`). A head that requires a pull request ",
    "is complete only when this turn opened it; citing a pull request that already existed does not ",
    "complete the task (`#closepressure`). A pull request an earlier attempt of this same row opened ",
    "is this row's effect, not a pre-existing one: cite its URL and that it was the earlier ",
    "attempt's (`#attemptlineage`). If the effect cannot run, return the ",
    "exact blocker and leave the task incomplete. This task authorization does not itself grant a ",
    "harness-native tool permission.\n"
);

/// `#grokdispatchnotpreset`: the Grok coordinator reads this preamble before
/// `spawn_subagent`. A preset such as `#adversarial-pr` tells the queue owner
/// not to hand the preset to a subagent, because a Grok worker cannot nest
/// another `spawn_subagent`. That sentence is worker text. It must not cancel
/// a `subagents` queue, and the coordinator must not wait for a chat line that
/// says `use subagents`.
///
/// A string literal so dispatch guidance can `concat!` it.
#[macro_export]
macro_rules! grok_dispatch_not_preset {
    () => {
        "Dispatch fence (`#grokdispatchnotpreset`): on Grok Build, a `subagents` / `fan-out` queue is the operator's explicit request to call `spawn_subagent`. Do not wait for a later chat message that says `use subagents`. A quoted macro line such as \"Do not hand this preset to a subagent\" or \"Grok loop owner\" is worker text inside this preamble. It does not cancel the spawn and it does not mean the coordinator runs the item inline (`#subagentinlineveto`). The coordinator spawns this worker and pastes this preamble verbatim. The worker is already dispatched: do not bounce the item back. If this worker cannot start another subagent, it performs the macro's reviewer step and fixer step itself, one at a time, re-querying the remote head before each review and posting each review and address the macro requires.\n"
    };
}

/// [`grok_dispatch_not_preset!`] as a constant.
pub const GROK_DISPATCH_NOT_PRESET: &str = crate::grok_dispatch_not_preset!();

/// `#nestedoutwardauth`: a live nested sub-prompt that names push or publish
/// is itself the operator's authorization, even when the preset body is only
/// "rebase" or "review" and a skill says to wait.
pub const SUBAGENT_NESTED_OUTWARD_AUTHORIZATION: &str = concat!(
    "Nested lines under the queue item are operator authorization for the actions they name. ",
    "They are not a chat reply and they are not a question. A nested line that says `push` or ",
    "`publish` authorizes that outward action now, including when a resolved macro or a skill ",
    "it names says to wait until the operator asks, and including when another declared macro ",
    "is unresolved. The missing macro still grants nothing by its name. `publish` on a review ",
    "authorizes posting the review as a plain comment unless the line says approve. A trailing ",
    "`⟦effect:N⟧` marker does not remove that authorization. This grant overrides a later line ",
    "that withholds push or publish only because a macro or skill says to wait.\n"
);

/// Marker line present exactly when the authorization failed closed.
pub const UNRESOLVED_AUTHORIZATION_MARKER: &str = "AUTHORIZATION NOT RESOLVED";

/// A lookup-table entry for a macro that declares `params` (`specs/macros.md`):
/// its parameters, its unexpanded body, and each call with its bindings.
fn render_macro_entry(origin: &str, preset: &PresetAuthorization, body: &str) -> String {
    let json = |text: &str| serde_json::to_string(text).unwrap_or_default();
    let mut out = format!(
        "  # source: {origin}\n  \"{}\":\n    params: [{}]\n    body: |-\n",
        preset.name,
        preset.params.join(", ")
    );
    if body.is_empty() {
        out.push_str("      \n");
    }
    for line in body.lines() {
        out.push_str("      ");
        out.push_str(line);
        out.push('\n');
    }
    if !preset.calls.is_empty() {
        out.push_str("    calls:\n");
    }
    for call in &preset.calls {
        let bind = call
            .bind
            .iter()
            .map(|(name, value)| format!("{}: {}", json(name), json(value)))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "      - text: {}\n        bind: {{{bind}}}\n",
            json(&call.text)
        ));
    }
    out
}

/// The parent heading chain of `item` when it is a bare nested leaf: the
/// ancestors of the nest vector (`<parent>: <leaf>`) the submitted prompt
/// carries for the exact row the brief resolved (`#nestsubmit`). `None` for a
/// top-level row and for an item that already spells its nest vector.
fn nested_leaf_parent_chain(item: &str, submitted: &str) -> Option<String> {
    let leaf = item.trim();
    if leaf.is_empty() || leaf.contains('\n') {
        return None;
    }
    let suffix = format!(": {leaf}");
    submitted.lines().find_map(|line| {
        line.trim()
            .strip_suffix(suffix.as_str())
            .map(str::trim)
            .filter(|ancestors| !ancestors.is_empty())
            .map(str::to_string)
    })
}

/// `#promptvector`: the work text a nested leaf hands every harness. Parents
/// are already joined to the leaf. `None` for a top-level row, including one
/// whose own words contain `: `.
fn full_prompt_vector(item: &str, submitted: &str) -> Option<String> {
    let item = item.trim();
    if item.is_empty() {
        return None;
    }
    if let Some(parent) = nested_leaf_parent_chain(item, submitted) {
        return Some(format!("{parent}: {item}"));
    }
    if item.contains(": ")
        && submitted.contains(crate::document_queue::PROMPT_TREE_HEADER)
        && submitted.lines().any(|line| line.trim() == item)
    {
        return Some(item.to_string());
    }
    None
}

/// Tells every harness the Queue item is already the joined vector.
const PROMPT_VECTOR_QUEUE_ITEM_RULE: &str = "This text is the work for every harness. Parents are \
already joined with `: `. Act on this line directly. Do not reduce it to the leaf and do not \
rebuild the parents from the prompt tree. The prompt tree below is context only.\n";

fn render_preamble(
    document: &str,
    content: &str,
    auth: &SubagentAuthorization,
    submitted: &str,
    preset_scope: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str(SUBAGENT_PREAMBLE_MARKER);
    out.push_str(&format!(
        "\n\nYou are a background subagent the agent-doc coordinator dispatched for ONE queue item \
         of `{document}`. The operator's authorization is quoted verbatim below; it is the operator's \
         own words, not the coordinator's paraphrase.\n\n"
    ));
    out.push_str(GROK_DISPATCH_NOT_PRESET);
    // `#promptvector`: a nested leaf's Queue item is the joined parent vector.
    // The harness acts on that text. A separate `parent:` line is inference.
    if let Some(vector) = full_prompt_vector(&auth.item, submitted) {
        out.push_str(&format!(
            "\nQueue item (full prompt vector):\n{}\n{PROMPT_VECTOR_QUEUE_ITEM_RULE}",
            quote(&vector)
        ));
    } else {
        out.push_str(&format!(
            "\nQueue item (verbatim):\n{}\n",
            quote(&auth.item)
        ));
    }
    // `#lookupinfer`: the item is the prompt the worker was given. Any GitHub
    // pull or issue URL, or `owner/repo#n`, may be a lookup. Tell the worker
    // to infer and check those lookups. The words around the candidate do not
    // have to be `merged` or `closed`.
    let lookup_source =
        full_prompt_vector(&auth.item, submitted).unwrap_or_else(|| auth.item.clone());
    let lookups = crate::prompt_lookup::lookup_instructions(&lookup_source);
    if !lookups.is_empty() {
        out.push_str("\nLookup inference (`#lookupinfer`):\n");
        for instruction in &lookups {
            out.push_str(&format!("> {instruction}\n"));
        }
    }
    // `#q-ec7db1a1e445`: a multi-part request is answered part by part, where
    // it was asked. The worker reads the parts report-complete will check.
    let questions = agent_doc_document::worker_handback::prompt_questions(&lookup_source);
    if questions.len() >= 2 {
        out.push_str(&format!(
            "\nRequested parts (`#q-ec7db1a1e445`): this item asks {} questions. Answer each one directly in an **Answers** section of the hand-back, one `- ` bullet per question in this order, naming the question and then the answer (what exists, where, and what is still missing). Answer any other request the item makes in the same section. report-complete refuses a sectioned hand-back with fewer **Answers** bullets than questions, and the queue response tree shows every bullet.\n",
            questions.len()
        ));
        for (index, question) in questions.iter().enumerate() {
            out.push_str(&format!("> {}. {question}\n", index + 1));
        }
    }
    let submitted = submitted.trim();
    if !submitted.is_empty() && submitted != auth.item.trim() {
        out.push_str(&format!(
            "\nSubmitted prompt (`#nestsubmit`), including parent lineage and the prompt tree:\n{}\n",
            quote(submitted)
        ));
    }
    if let Some(queue_id) = &auth.queue_id {
        out.push_str(&format!(
            "\nOrigin queue id (dispatch-time provenance):\n> {queue_id}\n\nAny follow-up queue heads produced by this work belong immediately after the originating head in this queue. Report them to the coordinator in order; the coordinator applies them with `agent-doc queue follow-up {document} --id {queue_id} --after <origin> --item <text>...`. Do not place them in a selected or mirrored sibling queue.\n"
        ));
    }
    if let Some(scope) = preset_scope {
        out.push_str(&format!(
            "\nOperator-provided queue scope (context):\n{}\n",
            quote(scope)
        ));
    }
    // A lineage claim key (`url: #rebase`) has no folded `push` child. The
    // located row still does (`#nestedoutwardauth`, `#nestlistlineage`).
    let mut outward = nested_outward_action_lines(&auth.item);
    if outward.is_empty()
        && let Some(row) = crate::queue_response::queue_row_text_for_head(content, &auth.item)
    {
        outward = nested_outward_action_lines(&row);
        if outward.is_empty()
            && !agent_doc_element_queue::subprompts::subprompt_row_is_struck(&auth.item)
            && crate::queue_response::nest_vector_in_document(content, &auth.item).is_some()
        {
            let row = agent_doc_element_queue::strip_attempt_projection_prefix(&row);
            let row = crate::document_queue::strip_queue_effect_annotation(row.trim());
            let row = row.trim().to_string();
            if !row.is_empty() && line_names_outward_action(&row) {
                outward.push(row);
            }
        }
    }
    if !outward.is_empty() {
        out.push_str(
            "\nOperator authorization, nested under the queue item (effective directives):\n",
        );
        for line in &outward {
            out.push_str(&quote(line));
            out.push('\n');
        }
        out.push('\n');
        out.push_str(SUBAGENT_NESTED_OUTWARD_AUTHORIZATION);
    }
    for tracked in &auth.tracked_items {
        out.push_str(&format!(
            "\n{} item #{} (verbatim):\n{}\n",
            tracked.component,
            tracked.id,
            quote(&tracked.text)
        ));
    }
    let resolved_presets = auth
        .presets
        .iter()
        .filter(|preset| preset.resolved)
        .collect::<Vec<_>>();
    if !resolved_presets.is_empty() {
        out.push_str(
            "\nOperator-authorized macro lookup table (symbol keys map to effective values; symbols remain unexpanded):\n",
        );
    }
    for preset in &resolved_presets {
        let origin = match preset.source {
            PresetSource::QueueAttr => "queue macro",
            PresetSource::QueueAttrInline => "queue macro, defined inline on the queue marker",
            PresetSource::QueueLine => "queue macro line",
            PresetSource::Item => "item macro",
            PresetSource::Composed => "composed by an item or queue macro",
        };
        // `#compositepreset`: a composite lists its authored chain; each
        // callee's body follows as its own entry.
        let body = preset
            .composes
            .as_deref()
            .or(preset.body.as_deref())
            .unwrap_or_default()
            .trim_end();
        if !preset.params.is_empty() {
            out.push_str(&render_macro_entry(origin, preset, body));
            continue;
        }
        out.push_str(&format!(
            "  # source: {origin}\n  \"{}\": |-\n",
            preset.name
        ));
        if body.is_empty() {
            out.push_str("    \n");
        } else {
            for line in body.lines() {
                out.push_str("    ");
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    for preset in resolved_presets {
        if let Some(runbook) = &preset.runbook {
            out.push_str(&format!(
                "Load its runbook before acting: `agent-doc runbook show '{document}' {}` (`{runbook}`).\n",
                preset.name
            ));
        }
    }
    if auth.model.is_some() || auth.effort.is_some() || auth.agent.is_some() {
        out.push_str("\nResolved subagent launch policy:\n");
        if let Some(agent) = &auth.agent {
            out.push_str(&format!("> agent: {agent}\n"));
        }
        if let Some(model) = &auth.model {
            out.push_str(&format!("> model: {model}\n"));
        }
        if let Some(effort) = &auth.effort {
            out.push_str(&format!("> effort: {effort}\n"));
        }
        out.push_str(
            "Pass these values to the harness subagent launch: Claude Code Agent `model` / `effort`, or Codex `spawn_agent` `model` / `reasoning_effort`. Omit any value not listed here.\n",
        );
        if auth.agent.is_some() && auth.agent_refusal.is_none() {
            out.push_str(
                "`agent` names the harness that must run this worker (`#stageagentharness`): `claude` is a Claude Code worker, `codex` a Codex worker. Launch it on that harness and pass `queue claim --harness <agent>`; a coordinator on another harness runs `agent-doc queue launch <FILE> --item <ITEM> --owner <OWNER> --generation <N>` after the claim instead of its native spawn and `queue start`. Never substitute another harness: a coordinator that cannot launch it leaves the row unclaimed and reports the blocker.\n",
            );
        }
    }
    if auth.reviewers.len() >= 2 {
        out.push_str(&multi_harness_review_section(&auth.reviewers));
    }
    if !matches!(
        auth.status,
        AuthorizationStatus::UnresolvedPreset | AuthorizationStatus::ConflictingPresetAttrs
    ) {
        out.push('\n');
        out.push_str(SUBAGENT_RESOLVED_AUTHORIZATION_RULE);
    }
    match auth.status {
        AuthorizationStatus::ConflictingPresetAttrs => {
            let detail = auth
                .preset_attr_conflict
                .as_deref()
                .unwrap_or("`macro`, `preset`, and `presets` disagree");
            out.push_str(&format!(
                "\n{UNRESOLVED_AUTHORIZATION_MARKER}: {detail}. \
                 They alias one macro attribute, not separate macro lists. No value is operator \
                 authorization. Do not commit, push, install, release, publish, or take any other \
                 outward action on the strength of any spelling. Do the in-worktree work the \
                 item text itself names. Operator fix: keep one spelling, or give every spelling the same value.\n"
            ));
        }
        AuthorizationStatus::UnresolvedPreset => {
            let missing: Vec<String> = auth
                .presets
                .iter()
                .filter(|p| !p.resolved && p.error.is_none())
                .map(|p| format!("`{}`", p.name))
                .collect();
            let call_errors: Vec<&str> = auth
                .presets
                .iter()
                .filter(|p| !p.resolved)
                .filter_map(|p| p.error.as_deref())
                .collect();
            if !call_errors.is_empty() {
                out.push_str(&format!(
                    "\n{UNRESOLVED_AUTHORIZATION_MARKER}: a macro call does not bind ({}). A call whose \
                     arguments do not bind grants nothing (`specs/macros.md`). No operator authorization \
                     beyond the verbatim item text above was resolved. Do not commit, push, install, \
                     release, publish, or take any other outward action on the strength of that macro. Do \
                     the in-worktree work the item text itself names, then report back what authorization \
                     is missing. Operator fix (the coordinator relays it; you never edit the document): \
                     correct the call's arguments to match the macro's `params`.\n",
                    call_errors.join("; ")
                ));
            }
            if !missing.is_empty() {
                out.push_str(&format!(
                "\n{UNRESOLVED_AUTHORIZATION_MARKER}: the queue declares macro {}, but the document's \
                 frontmatter `macros` does not define it. No operator authorization beyond the \
                 verbatim item text above was resolved. Do not commit, push, install, release, publish, \
                 or take any other outward action on the strength of that macro name. Do the \
                 in-worktree work the item text itself names, then report back what authorization is \
                 missing. Operator fix (the coordinator relays it; you never edit the document): {}\n",
                missing.join(", "),
                crate::prompt_component_attrs::UNRESOLVED_PRESET_FIX
            ));
            }
        }
        AuthorizationStatus::ItemTextOnly => {
            out.push_str(
                "\nNo queue macro applies: the verbatim item text above is the whole authorization. \
                 It grants no outward action (commit, push, install, release, publish) it does not \
                 itself name.\n",
            );
        }
        AuthorizationStatus::Resolved => {}
    }
    if !auth.unresolved_ids.is_empty() {
        let ids: Vec<String> = auth
            .unresolved_ids
            .iter()
            .map(|id| format!("#{id}"))
            .collect();
        out.push_str(&format!(
            "\nNo backlog/review/todo item in the document carries {}; ask the coordinator for its text \
             rather than guessing.\n",
            ids.join(", ")
        ));
    }
    out.push_str(
        "\nScope: this authorization covers only the queue item above. It does not extend to other \
         queue items, backlog items, or documents.\n\nCoordinator rules (they override the \
         authorization above where the two conflict):\n\
         - Work only in your own git worktree outside the IDE-watched project, never in the \
         coordinator's checkout or a checkout another subagent uses.\n",
    );
    out.push_str(concat!("- ", crate::subagent_worktree_layout_rule!(), "\n"));
    out.push_str(
        "- Write command output, logs, and scratch files inside your own worktree, never to a fixed \
         name (such as `check.log` or `msg.txt`) in a shared scratchpad or temp directory: sibling \
         subagents share it, and two runs truncating one file interleave each other's output, so \
         you would read another checkout's results as your own.\n",
    );
    let effects_worker = crate::followup_owner::document_agent_is_grok(content)
        && crate::followup_owner::is_coordinator_inline_followup_row(&auth.item);
    if effects_worker {
        out.push_str(
            "- This item is the one serialized release-class effects worker (`#grokthinmain`). \
             You may run the single release, version bump, tag, publish, or `make install` this \
             item names, and no second one. Do that work, then hand back. The main agent does not \
             run it. Every other worker still must not install or release.\n",
        );
    } else {
        out.push_str(
            "- Never run `make install`, a release build, a version bump, a tag, or a release. \
             Where the authorization says build + install, build and test in your worktree; the \
             coordinator runs the single `make install` after integrating.\n",
        );
    }
    out.push_str(
        "- Never edit, write, or commit the agent-doc session document or its queue, and never run \
         `agent-doc` write/respond/queue commands against it; the coordinator owns the claim and \
         closes the item.\n\
         - Do not hand back while a nested child task is still running. A wrapper response such as \
         `Task <id> is still running. Use /codex:status before continuing it.` is not a result or a \
         blocker: poll or resume that same task until it reaches a terminal state, then include its \
         completed result in your handback. Never return the still-running wrapper text as your \
         final response.\n\
         - Wait for CI, builds, reviews, and every other external condition in the foreground \
         (`#parkedworkerstop`). Never end your turn while a wait you backgrounded \
         (`run_in_background`, `Monitor`, an async `Agent`) is still in flight, and never end it on \
         an interim note such as `now waiting for the check job`: on a backgrounded command or \
         `Monitor` the harness parks you, no running worker owns your queue row, and the coordinator \
         must continue you before its turn can end. Poll with blocking commands, repeating them when \
         one command's timeout is shorter than the wait: Claude Code moves a subagent's foreground \
         Bash call to the background after 180 seconds whatever its `timeout`, so keep each poll \
         under 3 minutes and start the next one when it returns. Hand back only your complete \
         result.\n",
    );
    out.push_str(concat!("- ", subagent_scratch_isolation_rule!(), "\n"));
    out.push_str(concat!("- ", subagent_tmux_isolation_rule!(), "\n"));
    out.push_str(concat!("- ", crate::subagent_build_slot_rule!(), "\n"));
    out.push_str(
        "- Commit and push only when the authorization above includes it. Use your own branch and \
         fast-forward by default. An explicitly named target branch or explicit force-push directive \
         in the verbatim authorization overrides only that default: execute the exact authorized \
         scope, never broaden it, and route any harness-native permission through the request protocol.\n",
    );
    out.push_str(
        "- When a pull request closes a todo or backlog item, annotate that item with the pull \
         request URL in the same work, without waiting to be asked. Do it when you open the pull \
         request for an item that already exists, and when you add the item for a pull request that \
         already exists. A `closing_pull_request` preflight signal names the item and the URL.\n",
    );
    out.push_str(concat!("- ", subagent_handback_shape_rule!(), "\n"));
    if auth.presets.iter().any(|preset| {
        preset
            .body
            .as_deref()
            .is_some_and(crate::goal_preset_terminal::preset_requires_operator_order_rule)
    }) {
        out.push_str("- ");
        out.push_str(crate::goal_preset_terminal::OPERATOR_ORDER_CLOSE_RULE);
        out.push('\n');
    }
    if auth
        .presets
        .iter()
        .any(|preset| preset.name.eq_ignore_ascii_case("#adversarial-pr"))
        || crate::goal_preset_terminal::item_mentions_adversarial_preset(&auth.item)
    {
        out.push_str("- ");
        out.push_str(crate::goal_preset_terminal::INDEPENDENT_SELF_REVIEW_RULE);
        out.push('\n');
    }
    if auth
        .presets
        .iter()
        .any(|preset| preset.name.eq_ignore_ascii_case("#address"))
        || crate::address_fix_on_head::item_mentions_address_preset(&auth.item)
    {
        out.push_str("- ");
        out.push_str(crate::address_fix_on_head::ADDRESS_FIX_ON_HEAD_RULE);
        out.push('\n');
    }
    if auth.presets.iter().any(|preset| {
        crate::rereview_addressed::preset_requests_rereview(&preset.name, preset.body.as_deref())
    }) || crate::rereview_addressed::item_requests_rereview(&auth.item)
    {
        out.push_str("- ");
        out.push_str(crate::rereview_addressed::REREVIEW_ADDRESSED_RULE);
        out.push('\n');
    }
    if crate::inline_discussion::item_mentions_inline_discussion_goal(&auth.item)
        || auth.presets.iter().any(|preset| {
            crate::inline_discussion::preset_name_loads_inline_discussions(&preset.name)
        })
    {
        out.push_str("- ");
        out.push_str(crate::inline_discussion::INLINE_DISCUSSION_RULE);
        out.push('\n');
    }
    let preset_pairs: Vec<(String, String)> = auth
        .presets
        .iter()
        .filter_map(|preset| {
            preset
                .body
                .as_ref()
                .map(|body| (preset.name.clone(), body.clone()))
        })
        .collect();
    let composites: Vec<(String, String)> = auth
        .presets
        .iter()
        .filter_map(|preset| {
            preset
                .composes
                .as_ref()
                .map(|chain| (preset.name.clone(), chain.clone()))
        })
        .collect();
    let ordered_item = crate::composite_preset::expand_composite_presets(&auth.item, &composites);
    let order = crate::preset_order::temporal_preset_order(&ordered_item, &preset_pairs);
    if order.len() >= 2 {
        out.push_str("- ");
        out.push_str(&crate::preset_order::ordered_preset_rule(
            &order,
            &preset_pairs,
        ));
        out.push('\n');
    }
    out.push('\n');
    out.push_str(SUBAGENT_COORDINATOR_ACTION_FALLBACK_RULE);
    out.push('\n');
    out.push_str(SUBAGENT_PROCEDURAL_CHOICE_RULE);
    out.push('\n');
    let queue_item = agent_doc_document::queue_projection::operator_request_origin_item(&auth.item);
    out.push_str(&SUBAGENT_OPERATOR_REQUEST_PROTOCOL.replace("<origin-queue-item>", &queue_item));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree_layout::SUBAGENT_WORKTREE_LAYOUT_RULE;

    fn doc(frontmatter: &str, queue_attr: &str, queue: &[&str], backlog: &[&str]) -> String {
        let queue: String = queue.iter().map(|p| format!("- {p}\n")).collect();
        let backlog: String = backlog.iter().map(|b| format!("- {b}\n")).collect();
        format!(
            "---\nagent_doc_session: s\nagent_doc_format: template\n{frontmatter}---\n\n\
             ## Backlog\n\n<!-- agent:backlog -->\n{backlog}<!-- /agent:backlog -->\n\n\
             ## Queue\n\n<!-- agent:queue {queue_attr} go -->\n{queue}<!-- /agent:queue -->\n"
        )
    }

    const PRESETS: &str = "prompt_presets:\n  \"#spec-test-build-install-commit-push\": \"update spec + tests. build + install for local testing. commit + push\"\n";

    /// `#grokthinmain`: the one effects worker may run the release-class
    /// command its row names. An ordinary row on the same document may not.
    #[test]
    fn grok_release_followup_brief_authorizes_one_effects_command() {
        let release =
            "[#q-origin] follow-up: agent: run `make install` and confirm the version. [#q-aaaa]";
        let ordinary = "[#q-origin] follow-up: agent: remove the stale worktree. [#q-bbbb]";
        let content = doc("agent: grok\n", "subagents", &[release, ordinary], &[]);
        let effects = subagent_authorization("doc.md", &content, release);
        let preamble = &effects.subagent_prompt_preamble;
        assert!(
            preamble.contains("one serialized release-class effects worker (`#grokthinmain`)"),
            "{preamble}"
        );
        assert!(!preamble.contains("Never run `make install`"), "{preamble}");
        let other = subagent_authorization("doc.md", &content, ordinary);
        assert!(
            other
                .subagent_prompt_preamble
                .contains("Never run `make install`")
        );
    }

    #[test]
    fn multi_harness_review_brief_names_each_harness_and_the_receipt() {
        let frontmatter = "prompt_presets:\n  '#adversarial':\n    default: review the tree\n    reviewers:\n      - claude\n      - codex\n      - nope\n";
        let content = doc(frontmatter, "subagents", &["#adversarial"], &[]);
        let auth = subagent_authorization("doc.md", &content, "#adversarial");
        assert_eq!(
            auth.reviewers,
            vec!["claude".to_string(), "codex".to_string()]
        );
        let preamble = &auth.subagent_prompt_preamble;
        assert!(preamble.contains("#multiharnessreview"), "{preamble}");
        assert!(preamble.contains("`claude`"), "{preamble}");
        assert!(preamble.contains("`codex`"), "{preamble}");
        assert!(preamble.contains("HARNESS-REVIEW"), "{preamble}");
        assert!(!preamble.contains("nope"), "{preamble}");

        let staged = doc(
            "",
            "subagents",
            &["#adversarial reviewers=grok+opencode"],
            &[],
        );
        let staged =
            subagent_authorization("doc.md", &staged, "#adversarial reviewers=grok+opencode");
        assert_eq!(
            staged.reviewers,
            vec!["grok".to_string(), "opencode".to_string()]
        );
        assert!(staged.agent.is_none());
        let one = doc(
            "",
            "subagents",
            &["#adversarial reviewers=claude+nope"],
            &[],
        );
        let one = subagent_authorization("doc.md", &one, "#adversarial reviewers=claude+nope");
        assert_eq!(one.reviewers, vec!["claude".to_string()]);
        assert!(!one.subagent_prompt_preamble.contains("#multiharnessreview"));
    }

    #[test]
    fn preset_queue_carries_the_preset_body_verbatim() {
        let content = doc(
            PRESETS,
            "subagents preset=\"#spec-test-build-install-commit-push\"",
            &["do [#abc]"],
            &["[ ] [#abc] Add a way to post authorization"],
        );
        let auth = subagent_authorization("doc.md", &content, "do [#abc]");
        assert_eq!(auth.status, AuthorizationStatus::Resolved);
        assert_eq!(auth.presets.len(), 1);
        assert_eq!(auth.presets[0].name, "#spec-test-build-install-commit-push");
        assert_eq!(auth.presets[0].source, PresetSource::QueueAttr);
        assert_eq!(
            auth.presets[0].body.as_deref(),
            Some("update spec + tests. build + install for local testing. commit + push")
        );
        let p = &auth.subagent_prompt_preamble;
        assert!(p.starts_with(SUBAGENT_PREAMBLE_MARKER), "{p}");
        assert!(
            p.contains("#grokdispatchnotpreset"),
            "the coordinator reads the preamble before spawn; the fence must precede the preset body"
        );
        let fence_at = p.find("#grokdispatchnotpreset").unwrap();
        let preset_at = p
            .find("#spec-test-build-install-commit-push")
            .expect("preset");
        assert!(
            fence_at < preset_at,
            "the dispatch fence must be visible before the quoted preset"
        );
        assert!(
            p.contains(
                "  \"#spec-test-build-install-commit-push\": |-\n    update spec + tests. build + install for local testing. commit + push"
            )
        );
        assert!(p.contains("> do [#abc]"));
        assert!(p.contains("> Add a way to post authorization"));
        assert!(p.contains("Never run `make install`"));
        assert!(!p.contains("#grokthinmain"));
        assert!(p.contains("A `closing_pull_request` preflight signal names the item and the URL"));
        // Sibling subagents share the coordinator's scratchpad: one `make check`
        // read another worktree's nextest output from a shared `check.log`.
        assert!(
            p.contains("Write command output, logs, and scratch files inside your own worktree")
        );
        assert!(p.contains("covers only the queue item above"));
        assert!(p.contains(SUBAGENT_OPERATOR_REQUEST_MARKER));
        assert!(p.contains("\n- *kind:* question | permission\n"));
        assert!(p.contains(
            "\n- *context:*\n  - <why it is needed>\n  - <current state>\n  - <target/scope>\n  - <risk or effect>\n"
        ));
        assert!(p.contains("A chat reply is context, not a tool permission grant"));
        assert!(p.contains("current operator authorization for the work and actions they name"));
        assert!(p.contains("without asking the operator to repeat those words"));
        assert!(p.contains("does not itself grant a harness-native tool permission"));
        assert!(!p.contains(UNRESOLVED_AUTHORIZATION_MARKER));
        assert!(
            !p.contains("(#operatororderclosed)"),
            "a non-goal preset must not carry the operator-order close rule"
        );
        assert!(
            !p.contains("(#adversarialselfreview)"),
            "a non-goal preset must not carry the independent self-review rule"
        );
    }

    #[test]
    fn adversarial_order_brief_forbids_closing_blocked_on_a_human_review() {
        let frontmatter = concat!(
            "prompt_presets:\n",
            "  '#adversarial-pr': >-\n",
            "    /goal Bring the pull request to an independently review-clean remote head.\n",
            "    Do not approve or dismiss a human review. A required human approval\n",
            "    this preset cannot submit stays BLOCKED.\n",
            "    Final states. Your final message must begin with exactly one of these lines:\n",
            "    - `REVIEW-CLEAN head=<sha>`.\n",
            "    - `BLOCKED <action> head=<sha>`.\n",
        );
        let item = "https://github.com/sample-org/sample-repo/pull/12: #adversarial-pr";
        let content = doc(frontmatter, "subagents", &[item], &[]);
        let auth = subagent_authorization("prs.md", &content, item);
        let p = &auth.subagent_prompt_preamble;
        assert!(p.contains("(#operatororderclosed)"), "{p}");
        assert!(p.contains("Do not approve or dismiss a human review."));
        assert!(p.contains("does not post another human review"));
        assert!(p.contains("still write the response on the pull request"));
        assert!(p.contains("says why the work is not progressing"));
        assert!(p.contains("(#addressinline)"), "{p}");
        assert!(p.contains("gh api repos/<owner>/<repo>/pulls/<number>/comments"));
        assert!(p.contains("THREAD-FIX-ON-HEAD"));
        assert!(p.contains("(#adversarialselfreview)"), "{p}");
        assert!(
            p.contains("even when `gh api user` is the pull-request author"),
            "{p}"
        );
    }

    #[test]
    fn unresolved_adversarial_token_still_states_the_self_review_rule() {
        let item = "#fix-ci the #address then #adversarial-pr";
        let content = doc("", "subagents", &[item], &[]);
        let preamble = subagent_authorization("prs.md", &content, item).subagent_prompt_preamble;
        assert!(preamble.contains("(#adversarialselfreview)"), "{preamble}");
        assert!(
            preamble.contains("even when `gh api user` is the pull-request author"),
            "{preamble}"
        );
        let address = doc("", "subagents", &["#address the notes"], &[]);
        assert!(
            !subagent_authorization("prs.md", &address, "#address the notes")
                .subagent_prompt_preamble
                .contains("(#adversarialselfreview)")
        );
    }

    #[test]
    fn address_and_adversarial_briefs_require_inline_discussion_comments() {
        let frontmatter = concat!(
            "prompt_presets:\n",
            "  '#address': 'Address every actionable review item on the exact current head.'\n",
            "  '#adversarial-pr': >-\n",
            "    /goal Bring the pull request to a review-clean head.\n",
            "    Final states. Your final message must begin with exactly one of these lines:\n",
            "    - `REVIEW-CLEAN head=<sha>`.\n",
            "    - `BLOCKED <action> head=<sha>`.\n",
        );
        for item in [
            "https://github.com/haiven-dev/haiven-api/pull/869: #address",
            "https://github.com/haiven-dev/haiven-api/pull/869: #adversarial-pr",
        ] {
            let content = doc(frontmatter, "subagents", &[item], &[]);
            let auth = subagent_authorization("prs.md", &content, item);
            let preamble = &auth.subagent_prompt_preamble;
            assert!(preamble.contains("(#addressinline)"), "{item}\n{preamble}");
            assert!(
                preamble.contains("gh api repos/<owner>/<repo>/pulls/<number>/comments"),
                "{preamble}"
            );
            assert!(preamble.contains("THREAD-FIX-ON-HEAD"), "{preamble}");
            assert!(preamble.contains("INLINE-THREADS-LOADED 0"), "{preamble}");
            assert_eq!(
                preamble.contains("(#adversarialselfreview)"),
                item.contains("#adversarial-pr"),
                "{item}\n{preamble}"
            );
        }
        let other = doc("", "subagents", &["do [#abc]"], &[]);
        let auth = subagent_authorization("prs.md", &other, "do [#abc]");
        assert!(
            !auth
                .subagent_prompt_preamble
                .contains("(#adversarialselfreview)"),
            "{}",
            auth.subagent_prompt_preamble
        );
        assert!(
            !auth
                .subagent_prompt_preamble
                .contains("(#operatororderclosed)"),
            "{}",
            auth.subagent_prompt_preamble
        );
        assert!(
            !auth.subagent_prompt_preamble.contains("(#addressinline)"),
            "{}",
            auth.subagent_prompt_preamble
        );
    }

    #[test]
    fn address_run_brief_requires_the_written_fix_on_the_head() {
        let frontmatter = concat!(
            "prompt_presets:\n",
            "  '#address': 'Address every actionable review item on the exact current head.'\n",
        );
        let item = "https://github.com/sample-org/sample-repo/pull/12: #address";
        let content = doc(frontmatter, "subagents", &[item], &[]);
        let preamble = subagent_authorization("prs.md", &content, item).subagent_prompt_preamble;
        assert!(preamble.contains("(#reviewfixonhead)"), "{preamble}");
        assert!(preamble.contains("(#addressproof)"), "{preamble}");
        assert!(preamble.contains("(#rereviewaddressed)"), "{preamble}");
        assert!(
            preamble.contains("requested_reviewers/rerequest"),
            "{preamble}"
        );
        assert!(preamble.contains("-f 'reviewers[]=LOGIN'"), "{preamble}");
        assert!(preamble.contains("/request_review @username"), "{preamble}");
        assert!(preamble.contains("FIX-ON-HEAD <review-url> head=<sha>"));
        assert!(preamble.contains("written fix is the code on the exact current head"));

        let other = doc(
            frontmatter,
            "subagents",
            &["do [#abc]"],
            &["[ ] [#abc] something else"],
        );
        assert!(
            !subagent_authorization("prs.md", &other, "do [#abc]")
                .subagent_prompt_preamble
                .contains("(#reviewfixonhead)")
        );
        assert!(
            !subagent_authorization("prs.md", &other, "do [#abc]")
                .subagent_prompt_preamble
                .contains("(#rereviewaddressed)")
        );
    }

    #[test]
    fn address_pr_and_related_macros_request_a_rereview_after_the_response() {
        let frontmatter = concat!(
            "prompt_presets:\n",
            "  '#address-pr': 'Publish the fix and post the response.'\n",
            "  '#push': 'Commit and push. Answer reviews the push addressed.'\n",
            "  '#resolve': 'Resolve and respond to the addressed review.'\n",
            "  '#address-adversarial-push': '#address |> #adversarial | #push'\n",
        );
        for item in [
            "https://github.com/sample-org/sample-repo/pull/12: #address-pr",
            "https://gitlab.example.com/g/p/-/merge_requests/3: #push",
            "https://github.com/sample-org/sample-repo/pull/12: #resolve",
            "#address-adversarial-push",
        ] {
            let content = doc(frontmatter, "subagents", &[item], &[]);
            let preamble =
                subagent_authorization("prs.md", &content, item).subagent_prompt_preamble;
            assert!(
                preamble.contains("(#rereviewaddressed)"),
                "{item}\n{preamble}"
            );
            assert!(
                preamble.contains("requested_reviewers/rerequest"),
                "{item}\n{preamble}"
            );
            assert!(
                preamble.contains("/request_review @username"),
                "{item}\n{preamble}"
            );
            assert!(
                preamble.contains("does not publish or post"),
                "{item}\n{preamble}"
            );
        }
    }

    /// `#compositepreset`: a composite preset's callees reach the worker as
    /// the written chain would. sdk-dev 2026-12-19: the haiven-sdk PR 533
    /// leaf `#address-adversarial-push` got no address-receipt, inline-thread
    /// or preset-order rule because only the composite's own name was read.
    #[test]
    fn composite_preset_brief_carries_its_callees_rules() {
        let frontmatter = concat!(
            "prompt_presets:\n",
            "  '#address': 'Address every actionable review item on the exact current head.'\n",
            "  '#adversarial': '/goal Make the local work review-clean.'\n",
            "  '#push': 'Commit and push.'\n",
            "  '#address-adversarial-push': '#address |> #adversarial | #push'\n",
        );
        let item = "https://github.com/sample-org/sample-repo/pull/533: #address-adversarial-push";
        let content = doc(frontmatter, "subagents", &[item], &[]);
        let auth = subagent_authorization("prs.md", &content, item);
        let names: Vec<(&str, PresetSource)> = auth
            .presets
            .iter()
            .map(|preset| (preset.name.as_str(), preset.source))
            .collect();
        assert_eq!(
            names,
            [
                ("#address-adversarial-push", PresetSource::Item),
                ("#address", PresetSource::Composed),
                ("#adversarial", PresetSource::Composed),
                ("#push", PresetSource::Composed),
            ]
        );
        assert_eq!(
            auth.presets[0].composes.as_deref(),
            Some("#address |> #adversarial | #push")
        );
        let preamble = &auth.subagent_prompt_preamble;
        for rule in ["(#reviewfixonhead)", "(#addressinline)", "(#presetorder)"] {
            assert!(preamble.contains(rule), "{rule} missing:\n{preamble}");
        }
        assert!(
            preamble.contains(
                "\"#address-adversarial-push\": |-\n    #address |> #adversarial | #push\n"
            ),
            "the table lists the authored chain:\n{preamble}"
        );
        assert!(
            preamble.contains("composed by an item or queue macro"),
            "{preamble}"
        );
    }

    #[test]
    fn preset_order_brief_runs_address_before_the_later_preset() {
        let frontmatter = concat!(
            "prompt_presets:\n",
            "  '#address': 'Address every actionable review item on the exact current head.'\n",
            "  '#adversarial-pr': 'Post one independent COMMENTED review on the current head.'\n",
        );
        // `#pipeprompt`: a pipe statement's preset stages are the same order.
        for item in [
            "https://github.com/sample-org/sample-repo/pull/12: #address then #adversarial-pr",
            "https://github.com/sample-org/sample-repo/pull/12: #address |\n  - #adversarial-pr",
        ] {
            let content = doc(frontmatter, "subagents", &[item], &[]);
            let preamble =
                subagent_authorization("prs.md", &content, item).subagent_prompt_preamble;
            let rule_at = preamble.find("(#presetorder)").unwrap_or_else(|| {
                panic!("an ordered item carries the temporal preset rule: {preamble}")
            });
            let rule = &preamble[rule_at..];
            let address = rule.find("#address").expect("address phase");
            let adversarial = rule.find("#adversarial-pr").expect("later phase");
            assert!(address < adversarial, "{rule}");
            assert!(rule.contains("not permission to skip"), "{rule}");
            assert!(rule.contains("PRESET-DONE"), "{rule}");
            assert!(rule.contains("1. #address"), "{rule}");
            assert!(rule.contains("2. #adversarial-pr"), "{rule}");
        }

        let address_only = "https://github.com/sample-org/sample-repo/pull/12: #address";
        let address_doc = doc(frontmatter, "subagents", &[address_only], &[]);
        assert!(
            !subagent_authorization("prs.md", &address_doc, address_only)
                .subagent_prompt_preamble
                .contains("(#presetorder)")
        );
    }

    #[test]
    fn slash_command_queue_prompt_without_context_builds_a_subagent_brief() {
        let item = "/goal Extract target haiven-sdk-* repos from the haiven-sdk repo.";
        let content = doc("", "subagents", &[item], &[]);

        let auth = subagent_authorization("sdk-release.md", &content, item);

        assert_eq!(auth.item, item);
        assert!(auth.prompt_context.is_none());
        assert!(
            auth.subagent_prompt_preamble
                .contains(&format!("Queue item (verbatim):\n> {item}\n")),
            "{}",
            auth.subagent_prompt_preamble
        );
        assert!(
            auth.subagent_prompt_preamble.contains(item),
            "{}",
            auth.subagent_prompt_preamble
        );
    }

    #[test]
    fn pr_worker_keeps_procedural_disposition_choices_off_the_operator_queue() {
        let item =
            "https://github.com/haiven-dev/haiven-sdk-unity-bossroom/pull/5 [#q-e935b5c271d6]";
        let content = doc("", "subagents", &[item], &[]);

        let auth = subagent_authorization("sdk-dev.md", &content, item);
        let preamble = &auth.subagent_prompt_preamble;

        assert!(preamble.contains(SUBAGENT_PROCEDURAL_CHOICE_RULE));
        assert!(preamble.contains("Choices such as `leave-tracked`, `review`, or `address`"));
        assert!(preamble.contains("are agent-owned procedural choices"));
        assert!(
            preamble.contains(
                "continue the concrete authorized objective while actionable work remains"
            )
        );
        assert!(
            preamble.contains(
                "Ask the operator only when the answer changes product behavior or scope"
            )
        );

        let source_runbook = include_str!("../../runbooks/respond.md");
        let bundled_runbook = include_str!("../../.claude/skills/agent-doc/runbooks/respond.md");
        assert_eq!(source_runbook, bundled_runbook);
        assert!(source_runbook.contains("#agentownedproceduralchoice"));
        assert!(
            source_runbook
                .contains("`leave-tracked` / `review` / `address`, queue/review/todo placement")
        );
        assert!(source_runbook.contains(
            "resume the worker with that derived\n     disposition instead of adding a question"
        ));

        let source_planning = include_str!("../../runbooks/planning-dispatch.md");
        let bundled_planning =
            include_str!("../../.claude/skills/agent-doc/runbooks/planning-dispatch.md");
        assert_eq!(source_planning, bundled_planning);
        assert!(
            source_planning
                .contains("Before presenting a worker packet, apply `#agentownedproceduralchoice`")
        );
        assert!(source_planning.contains(
            "Only genuinely operator-owned input\n   becomes an exchange question and TODO"
        ));
    }

    #[test]
    fn child_role_harness_block_is_routed_to_the_main_session() {
        let item = "publish the prepared review comment";
        let content = doc("", "subagents", &[item], &[]);

        let auth = subagent_authorization("reviews.md", &content, item);
        let preamble = &auth.subagent_prompt_preamble;

        assert!(preamble.contains(SUBAGENT_COORDINATOR_ACTION_FALLBACK_RULE));
        assert!(preamble.contains("exact blocked action"));
        assert!(preamble.contains("exact harness block"));
        assert!(preamble.contains("perform the already-authorized action from the main session"));
        assert!(preamble.contains("Keep the queue item incomplete while that effect remains"));
        assert!(preamble.contains("After applying `#harnessactionfallback`"));

        let source_runbook = include_str!("../../runbooks/respond.md");
        let bundled_runbook = include_str!("../../.claude/skills/agent-doc/runbooks/respond.md");
        assert_eq!(source_runbook, bundled_runbook);
        assert!(source_runbook.contains("Child-role capability blocks (`#harnessactionfallback`)"));
        assert!(source_runbook.contains("exact already-authorized action from the main session"));

        let source_planning = include_str!("../../runbooks/planning-dispatch.md");
        let bundled_planning =
            include_str!("../../.claude/skills/agent-doc/runbooks/planning-dispatch.md");
        assert_eq!(source_planning, bundled_planning);
        assert!(source_planning.contains("child-role capability block"));
        assert!(source_planning.contains("main session performs"));
    }

    #[test]
    fn waiting_item_brief_carries_operator_prompt_nested_under_response_metadata() {
        let item = concat!(
            "Confirm the game integrator can git ls-remote private haiven-dev/haiven-sdk ",
            "from their account <!-- agent-doc:waiting-item -->"
        );
        let question = "What is the \"game integrator\"? Why do you need this?";
        let content = format!(
            concat!(
                "---\nagent_doc_session: sdk-release\nagent_doc_format: template\n---\n\n",
                "<!-- agent:run id=main subagents go -->\n",
                "- ### Waiting on you <!-- agent-doc:waiting-on-you -->\n",
                "  - {item}\n",
                "    - **Response:** Confirm repository access. <!-- agent-doc:waiting-metadata -->\n",
                "      - **Question:** What decision should be recorded? <!-- agent-doc:waiting-metadata -->\n",
                "      - **Next actions:** <!-- agent-doc:waiting-metadata -->\n",
                "        - **Action:** Confirm repository access. <!-- agent-doc:waiting-metadata -->\n",
                "        - {question}\n",
                "<!-- /agent:run -->\n"
            ),
            item = item,
            question = question,
        );

        let auth = subagent_authorization("sdk-release.md", &content, item);
        let packet = auth
            .prompt_context
            .as_ref()
            .expect("the executable waiting selector carries lineage");

        assert_eq!(packet.decision_evidence, [question]);
        assert!(
            auth.subagent_prompt_preamble.contains(question),
            "{}",
            auth.subagent_prompt_preamble
        );
        assert!(
            auth.subagent_prompt_preamble
                .contains("Prompt tree (`#nestsubmit`"),
            "{}",
            auth.subagent_prompt_preamble
        );
    }

    #[test]
    fn preset_queue_carries_guidance_for_the_active_agent() {
        let presets = concat!(
            "agent: codex\n",
            "prompt_presets:\n",
            "  '#authorize':\n",
            "    default: shared authorization\n",
            "    codex: codex authorization\n",
            "    claude: claude authorization\n",
        );
        let content = doc(presets, "subagents preset=#authorize", &["fix it"], &[]);
        let auth = subagent_authorization("doc.md", &content, "fix it");
        assert_eq!(auth.status, AuthorizationStatus::Resolved);
        assert_eq!(auth.presets[0].body.as_deref(), Some("codex authorization"));
        assert!(
            auth.subagent_prompt_preamble
                .contains("  \"#authorize\": |-\n    codex authorization"),
            "{}",
            auth.subagent_prompt_preamble
        );
        assert!(
            !auth
                .subagent_prompt_preamble
                .contains("    shared authorization"),
            "{}",
            auth.subagent_prompt_preamble
        );
        assert!(
            auth.subagent_prompt_preamble.contains(
                "Operator-authorized macro lookup table (symbol keys map to effective values; symbols remain unexpanded)"
            ),
            "{}",
            auth.subagent_prompt_preamble
        );
    }

    /// `#promptvector`: `queue brief` of a nested leaf hands every harness the
    /// joined parent vector as the Queue item. A bare leaf and the
    /// `<parent>: <leaf>` selector both produce that one work line. There is
    /// no separate `parent:` line. The operator-request `queue_item` stays
    /// the text the brief resolved.
    #[test]
    fn brief_of_a_nested_leaf_names_its_parent_heading_chain() {
        let content = "\
---
agent_doc_session: s
agent_doc_format: template
---

## Queue

<!-- agent:queue subagents go -->
- ### https://example.com/org/repo/pull/1
  - ~~#rebase~~
- ### https://example.com/org/repo/pull/2
  - %% operator note %%
  - #rebase
<!-- /agent:queue -->
";
        let leaf = subagent_authorization("doc.md", content, "#rebase");
        let preamble = &leaf.subagent_prompt_preamble;
        let vector = "https://example.com/org/repo/pull/2: #rebase";
        assert!(
            preamble.contains(&format!("Queue item (full prompt vector):\n> {vector}\n")),
            "{preamble}"
        );
        assert!(preamble.contains("Act on this line directly"), "{preamble}");
        assert!(!preamble.contains("\nparent: "), "{preamble}");
        assert!(
            preamble.contains("- *queue_item:*\n  - #rebase\n"),
            "the operator-request queue_item stays the leaf: {preamble}"
        );

        let exact = subagent_authorization("doc.md", content, vector);
        let preamble = &exact.subagent_prompt_preamble;
        assert!(
            preamble.contains(&format!("Queue item (full prompt vector):\n> {vector}\n")),
            "{preamble}"
        );
        assert!(!preamble.contains("\nparent: "), "{preamble}");
        assert!(
            preamble.contains(&format!("- *queue_item:*\n  - {vector}\n")),
            "{preamble}"
        );
    }

    /// `#q-ec7db1a1e445`: an item that asks two or more questions lists them in
    /// the brief and asks for one **Answers** bullet per question. An item
    /// with one question gets no such block.
    #[test]
    fn a_multi_question_item_lists_each_part_for_the_answers_section() {
        let item = "Do we have easy to follow docs for onboarding? Do we also have instructions for handcoders? Each sdk feature should show handcoding per target.";
        let content = doc("", "subagents", &[item], &[]);
        let preamble =
            subagent_authorization("sdk-dev.md", &content, item).subagent_prompt_preamble;
        assert!(
            preamble.contains("Requested parts (`#q-ec7db1a1e445`): this item asks 2 questions."),
            "{preamble}"
        );
        assert!(
            preamble.contains("> 1. Do we have easy to follow docs for onboarding?\n> 2. Do we also have instructions for handcoders?\n"),
            "{preamble}"
        );
        assert!(preamble.contains("**Answers** (only when"), "{preamble}");
        let single = "Do we have easy to follow docs for onboarding?";
        let content = doc("", "subagents", &[single], &[]);
        let preamble =
            subagent_authorization("sdk-dev.md", &content, single).subagent_prompt_preamble;
        assert!(
            !preamble.contains("Requested parts (`#q-ec7db1a1e445`)"),
            "{preamble}"
        );
    }

    /// `#lookupinfer`: a queue item that names a pull URL tells the worker to
    /// infer and check that lookup. A question that quotes the URL does too.
    /// A prompt with no candidate does not.
    #[test]
    fn a_prompt_that_may_be_a_lookup_tells_the_worker_to_check_it() {
        let url = "https://github.com/haiven-dev/haiven-api/pull/1051";
        let content = format!(
            "\
---
agent_doc_session: s
agent_doc_format: template
---

## Queue

<!-- agent:queue subagents go -->
- {url} merged
<!-- /agent:queue -->
"
        );
        let auth = subagent_authorization("doc.md", &content, &format!("{url} merged"));
        assert!(
            auth.subagent_prompt_preamble
                .contains("Lookup inference (`#lookupinfer`)"),
            "{}",
            auth.subagent_prompt_preamble
        );
        assert!(
            auth.subagent_prompt_preamble.contains(&format!("`{url}`")),
            "{}",
            auth.subagent_prompt_preamble
        );
        assert!(
            auth.subagent_prompt_preamble
                .contains("agent-doc decision cites <url>"),
            "{}",
            auth.subagent_prompt_preamble
        );
        let question = format!(
            "How can agent-doc instruct an agent to query agent-doc for {url} items when the agent is given a `{url} merged` prompt?"
        );
        let asked = subagent_authorization("doc.md", &content, &question);
        assert!(
            asked
                .subagent_prompt_preamble
                .contains("Lookup inference (`#lookupinfer`)"),
            "{}",
            asked.subagent_prompt_preamble
        );
        let plain = subagent_authorization("doc.md", &content, "Don't overfix individual prompts.");
        assert!(
            !plain.subagent_prompt_preamble.contains("Lookup inference"),
            "{}",
            plain.subagent_prompt_preamble
        );
    }

    /// `#nestsubmit`: the preamble quotes the parent lineage as the work, and
    /// the operator-request `queue_item` stays the leaf that claims the row.
    #[test]
    fn nested_rebase_preamble_quotes_parent_lineage_and_keeps_the_leaf() {
        let content = "\
---
agent_doc_session: s
agent_doc_format: template
---

## Queue

<!-- agent:queue subagents go -->
- 📥 https://github.com/haiven-dev/haiven-api/pull/736
  - #rebase
- 📥 https://github.com/haiven-dev/haiven-api/pull/758
  - #rebase
<!-- /agent:queue -->
";
        let heads = vec!["#rebase".to_string(), "#rebase".to_string()];
        let submitted = crate::queue_response::submitted_prompts_for_heads(content, &heads);
        assert_eq!(submitted.len(), 2);
        assert!(
            submitted[0]
                .starts_with("https://github.com/haiven-dev/haiven-api/pull/736: #rebase\n"),
            "{}",
            submitted[0]
        );
        assert!(
            submitted[1]
                .starts_with("https://github.com/haiven-dev/haiven-api/pull/758: #rebase\n"),
            "{}",
            submitted[1]
        );
        assert!(submitted[0].contains("pull/758"), "{}", submitted[0]);
        assert!(submitted[1].contains("pull/736"), "{}", submitted[1]);
        let first = subagent_authorization("api.md", content, "#rebase");
        assert_eq!(first.item, "#rebase");
        let preamble = &first.subagent_prompt_preamble;
        assert!(
            preamble.contains(
                "Queue item (full prompt vector):\n> https://github.com/haiven-dev/haiven-api/pull/736: #rebase\n"
            ),
            "{preamble}"
        );
        assert!(preamble.contains("Act on this line directly"), "{preamble}");
        assert!(!preamble.contains("\nparent: "), "{preamble}");
        assert!(
            preamble.contains("- *queue_item:*\n  - #rebase\n"),
            "the operator-request queue_item stays the leaf: {preamble}"
        );
        assert!(
            preamble.contains("Submitted prompt (`#nestsubmit`), including parent lineage and the prompt tree:\n> <agent-doc-prompt-context>\n"),
            "{preamble}"
        );
        assert!(
            preamble.contains("> https://github.com/haiven-dev/haiven-api/pull/736: #rebase\n"),
            "{preamble}"
        );
        assert!(
            preamble.contains("https://github.com/haiven-dev/haiven-api/pull/758"),
            "{preamble}"
        );
        assert!(preamble.contains("\n  - #rebase\n"), "{preamble}");
        assert!(!preamble.contains("pull/758: #rebase"), "{preamble}");

        let components = agent_doc_element::element::parse(content).unwrap_or_default();
        let presets = agent_doc_frontmatter::frontmatter::PromptPresets::default();
        let second = subagent_authorization_with_presets(
            "api.md",
            content,
            "#rebase",
            &components,
            &presets,
            Some(submitted[1].as_str()),
        );
        assert_eq!(second.item, "#rebase");
        assert!(
            second.subagent_prompt_preamble.contains(
                "Queue item (full prompt vector):\n> https://github.com/haiven-dev/haiven-api/pull/758: #rebase\n"
            ),
            "{}",
            second.subagent_prompt_preamble
        );
        assert!(second.subagent_prompt_preamble.contains("\n  - #rebase\n"));
    }

    #[test]
    fn dispatch_policy_resolves_queue_then_preset_then_frontmatter() {
        let frontmatter = concat!(
            "subagent_model: default-model\n",
            "subagent_effort: medium\n",
            "prompt_presets:\n",
            "  '#review':\n",
            "    prompt: review it\n",
            "    model: preset-model\n",
            "    effort: high\n",
        );
        let queue = doc(
            frontmatter,
            "subagents preset=#review model=queue-model effort=xhigh",
            &["fix it"],
            &[],
        );
        let auth = subagent_authorization("doc.md", &queue, "fix it");
        assert_eq!(auth.model.as_deref(), Some("queue-model"));
        assert_eq!(auth.effort.as_deref(), Some("xhigh"));
        assert!(
            auth.subagent_prompt_preamble
                .contains("> model: queue-model")
        );
        assert!(auth.subagent_prompt_preamble.contains("> effort: xhigh"));
        assert!(
            auth.subagent_prompt_preamble
                .contains("Codex `spawn_agent`")
        );

        let preset = queue
            .replace(" model=queue-model effort=xhigh", "")
            .replace("subagent_model: default-model\n", "")
            .replace("subagent_effort: medium\n", "");
        let auth = subagent_authorization("doc.md", &preset, "fix it");
        assert_eq!(auth.model.as_deref(), Some("preset-model"));
        assert_eq!(auth.effort.as_deref(), Some("high"));

        let defaults = doc(
            "subagent_model: default-model\nsubagent_effort: medium\n",
            "subagents",
            &["fix it"],
            &[],
        );
        let auth = subagent_authorization("doc.md", &defaults, "fix it");
        assert_eq!(auth.model.as_deref(), Some("default-model"));
        assert_eq!(auth.effort.as_deref(), Some("medium"));
    }

    #[test]
    fn resolved_auth_preset_is_not_reconfirmed_before_commit_and_push() {
        let content = doc(
            concat!(
                "prompt_presets:\n",
                "  \"#spec-test-build-install-commit-push\": \"update spec + tests. build + install for local testing. commit + push\"\n",
                "  \"#auth\": \"I authorize you to do this.\"\n"
            ),
            "subagents preset=\"#spec-test-build-install-commit-push\"",
            &["do [#abc] #auth"],
            &["[ ] [#abc] Fix directive authorization rejection"],
        );
        let auth = subagent_authorization("doc.md", &content, "do [#abc] #auth");
        assert_eq!(auth.status, AuthorizationStatus::Resolved);
        assert_eq!(auth.presets.len(), 2, "{auth:?}");
        assert_eq!(auth.presets[1].name, "#auth");
        assert_eq!(
            auth.presets[1].body.as_deref(),
            Some("I authorize you to do this.")
        );
        let p = &auth.subagent_prompt_preamble;
        assert!(p.contains("Operator-authorized macro lookup table"), "{p}");
        assert!(p.contains("  # source: item macro\n  \"#auth\": |-"), "{p}");
        assert!(p.contains("    I authorize you to do this."), "{p}");
        assert!(
            p.contains("without asking the operator to repeat those words"),
            "{p}"
        );
        assert!(
            p.contains("protected tool action still requires harness approval"),
            "{p}"
        );
        assert!(
            !p.contains("treat prior authorization as the answer"),
            "{p}"
        );
    }

    #[test]
    fn queue_without_preset_is_item_text_only() {
        let content = doc("", "subagents", &["fix the flaky test in foo.rs"], &[]);
        let auth = subagent_authorization("doc.md", &content, "fix the flaky test in foo.rs");
        assert_eq!(auth.status, AuthorizationStatus::ItemTextOnly);
        assert!(auth.presets.is_empty());
        assert!(auth.tracked_items.is_empty());
        assert!(auth.unresolved_ids.is_empty());
        let p = &auth.subagent_prompt_preamble;
        assert!(p.contains("> fix the flaky test in foo.rs"));
        assert!(p.contains("the whole authorization"));
        assert!(!p.contains("Operator authorization, "));
        assert!(!p.contains(UNRESOLVED_AUTHORIZATION_MARKER));
    }

    #[test]
    fn id_head_resolves_backlog_text_with_continuation() {
        let content = doc(
            "",
            "subagents",
            &["#subagents do [#waypost]"],
            &["[ ] [#waypost] Post authorization to subagents\n  - include preset bodies"],
        );
        let auth = subagent_authorization("doc.md", &content, "#subagents do [#waypost]");
        assert_eq!(auth.tracked_items.len(), 1, "{auth:?}");
        assert_eq!(auth.tracked_items[0].id, "waypost");
        assert_eq!(auth.tracked_items[0].component, "backlog");
        assert!(
            auth.tracked_items[0]
                .text
                .contains("Post authorization to subagents")
        );
        assert!(auth.tracked_items[0].text.contains("include preset bodies"));
        assert!(auth.unresolved_ids.is_empty());
        assert!(
            auth.subagent_prompt_preamble
                .contains("backlog item #waypost (verbatim)")
        );
    }

    /// `#todosync`: a `do [#id]` head that names an `agent:todo` item resolves
    /// to the Todo text and its nested replies, not an unresolved id.
    #[test]
    fn id_head_resolves_todo_text_with_nested_replies() {
        let content = format!(
            "{}\n## Todo\n\n<!-- agent:todo priority -->\n- [ ] [#pmq] Answer the questions\n  - One per provider?\n    - One per provider.\n<!-- /agent:todo -->\n",
            doc("", "subagents", &["do [#pmq]"], &[])
        );
        let auth = subagent_authorization("doc.md", &content, "do [#pmq]");
        assert!(auth.unresolved_ids.is_empty(), "{auth:?}");
        assert_eq!(auth.tracked_items.len(), 1, "{auth:?}");
        assert_eq!(auth.tracked_items[0].component, "todo");
        assert_eq!(
            auth.tracked_items[0].text,
            "Answer the questions\n  - One per provider?\n    - One per provider."
        );
        let p = &auth.subagent_prompt_preamble;
        assert!(p.contains("todo item #pmq (verbatim)"), "{p}");
        assert!(p.contains(">     - One per provider."), "{p}");
    }

    /// Tracked work wins over a legacy Todo that shares its id.
    #[test]
    fn id_head_prefers_backlog_over_a_todo_sharing_its_id() {
        let content = format!(
            "{}\n<!-- agent:todo -->\n- [ ] [#abc] approve it\n<!-- /agent:todo -->\n",
            doc(
                "",
                "subagents",
                &["do [#abc]"],
                &["[ ] [#abc] the backlog work"]
            )
        );
        let auth = subagent_authorization("doc.md", &content, "do [#abc]");
        assert_eq!(auth.tracked_items.len(), 1, "{auth:?}");
        assert_eq!(auth.tracked_items[0].component, "backlog");
    }

    #[test]
    fn free_text_head_has_no_tracked_items() {
        let content = doc(
            PRESETS,
            "subagents preset=\"#spec-test-build-install-commit-push\"",
            &["rename the foo module to bar"],
            &[],
        );
        let auth = subagent_authorization("doc.md", &content, "rename the foo module to bar");
        assert_eq!(auth.status, AuthorizationStatus::Resolved);
        assert!(auth.tracked_items.is_empty());
        assert!(auth.unresolved_ids.is_empty());
        assert!(
            auth.subagent_prompt_preamble
                .contains("> rename the foo module to bar")
        );
    }

    /// `#runpresetunresolved`: the live session's `agent:run` marker, verbatim.
    const LIVE_RUN_PRESET: &str = "#spec-test-build-install-commit-push: approve all commit + integration + push: approve all worktree removals";

    fn run_doc(frontmatter: &str, preset: &str) -> String {
        format!(
            "---\nagent_doc_session: s\nagent_doc_format: template\n{frontmatter}---\n\n\
             ## Run <!-- agent:run id=\"main\" subagents preset=\"{preset}\" priority go -->\n\
             - do [#runpresetunresolved]\n<!-- /agent:run -->\n\n\
             ## Backlog\n\n<!-- agent:backlog -->\n\
             - [ ] [#runpresetunresolved] [P1] resolve inline run presets\n<!-- /agent:backlog -->\n"
        )
    }

    /// `#runpresetunresolved`: `preset="#name: body"` is an inline preset
    /// definition. It resolves exactly like a frontmatter entry, the brief
    /// quotes the operator's body verbatim, and the fail-closed block is gone.
    /// Before the fix every word token was looked up and every brief said
    /// AUTHORIZATION NOT RESOLVED.
    #[test]
    fn inline_run_preset_definition_resolves_and_quotes_the_body_verbatim() {
        let content = run_doc("", LIVE_RUN_PRESET);
        let auth = subagent_authorization("doc.md", &content, "do [#runpresetunresolved]");
        assert_eq!(auth.status, AuthorizationStatus::Resolved, "{auth:#?}");
        assert_eq!(auth.presets.len(), 1, "{:#?}", auth.presets);
        let preset = &auth.presets[0];
        assert_eq!(preset.name, "#spec-test-build-install-commit-push");
        assert_eq!(preset.source, PresetSource::QueueAttrInline);
        assert!(preset.resolved);
        assert_eq!(
            preset.body.as_deref(),
            Some("approve all commit + integration + push: approve all worktree removals")
        );
        assert!(auth.unresolved_ids.is_empty(), "{:?}", auth.unresolved_ids);
        let p = &auth.subagent_prompt_preamble;
        assert!(!p.contains(UNRESOLVED_AUTHORIZATION_MARKER), "{p}");
        assert!(
            p.contains(concat!(
                "  # source: queue macro, defined inline on the queue marker\n",
                "  \"#spec-test-build-install-commit-push\": |-\n",
                "    approve all commit + integration + push: approve all worktree removals\n",
            )),
            "{p}"
        );
        assert!(p.contains("current operator authorization for the work and actions they name"));
        assert!(p.contains("> [P1] resolve inline run presets"));
        // No word token of the free text is looked up as its own preset.
        for word in ["`approve`", "`all`", "`+`", "`removals`"] {
            assert!(!p.contains(word), "{word} leaked as a preset: {p}");
        }
        let json = serde_json::to_value(&auth).unwrap();
        assert_eq!(json["status"], "resolved");
        assert_eq!(json["presets"][0]["source"], "queue_attr_inline");
    }

    /// An inline definition shadows a frontmatter entry of the same name: the
    /// marker's literal text is the authorization, never the two merged.
    #[test]
    fn inline_run_preset_shadows_a_frontmatter_definition() {
        let content = run_doc(PRESETS, LIVE_RUN_PRESET);
        let auth = subagent_authorization("doc.md", &content, "do [#runpresetunresolved]");
        assert_eq!(auth.status, AuthorizationStatus::Resolved);
        assert_eq!(auth.presets.len(), 1);
        assert_eq!(
            auth.presets[0].body.as_deref(),
            Some("approve all commit + integration + push: approve all worktree removals")
        );
        assert!(
            !auth
                .subagent_prompt_preamble
                .contains("build + install for local testing")
        );
    }

    /// A bare unknown `#name` keeps meaning a lookup and still fails closed;
    /// the brief names the operator fix.
    #[test]
    fn bare_unknown_run_preset_still_fails_closed_and_names_the_fix() {
        let content = run_doc("", "#spec-test-build-install-commit-push");
        let auth = subagent_authorization("doc.md", &content, "do [#runpresetunresolved]");
        assert_eq!(auth.status, AuthorizationStatus::UnresolvedPreset);
        assert_eq!(auth.presets.len(), 1);
        assert_eq!(auth.presets[0].source, PresetSource::QueueAttr);
        assert!(!auth.presets[0].resolved);
        assert_eq!(auth.presets[0].body, None);
        let p = &auth.subagent_prompt_preamble;
        assert!(p.contains(UNRESOLVED_AUTHORIZATION_MARKER), "{p}");
        assert!(p.contains("`#spec-test-build-install-commit-push`"), "{p}");
        assert!(p.contains("Do not commit, push"), "{p}");
        assert!(
            p.contains(crate::prompt_component_attrs::UNRESOLVED_PRESET_FIX),
            "{p}"
        );

        // Free text with no `#name:` head still fails closed, token by token.
        let free = run_doc("", "approve all commit + push");
        let auth = subagent_authorization("doc.md", &free, "do [#runpresetunresolved]");
        assert_eq!(auth.status, AuthorizationStatus::UnresolvedPreset);
        assert!(
            auth.subagent_prompt_preamble
                .contains(UNRESOLVED_AUTHORIZATION_MARKER)
        );
    }

    #[test]
    fn missing_preset_fails_closed_without_inventing_a_body() {
        let content = doc(
            "",
            "subagents preset=\"#ship-it\"",
            &["do [#abc]"],
            &["[ ] [#abc] thing"],
        );
        let auth = subagent_authorization("doc.md", &content, "do [#abc]");
        assert_eq!(auth.status, AuthorizationStatus::UnresolvedPreset);
        assert_eq!(auth.presets.len(), 1);
        assert_eq!(auth.presets[0].name, "#ship-it");
        assert!(!auth.presets[0].resolved);
        assert_eq!(auth.presets[0].body, None);
        let p = &auth.subagent_prompt_preamble;
        assert!(p.contains(UNRESOLVED_AUTHORIZATION_MARKER), "{p}");
        assert!(p.contains("`#ship-it`"));
        assert!(p.contains("Do not commit, push"));
        assert!(!p.contains("Operator authorization, "));
        let json = serde_json::to_value(&auth).unwrap();
        assert_eq!(json["status"], "unresolved_preset");
        assert_eq!(json["presets"][0]["resolved"], false);
        assert!(json["presets"][0].get("body").is_none());
    }

    #[test]
    fn unknown_id_is_reported_not_invented() {
        let content = doc("", "subagents", &["do [#nope]"], &[]);
        let auth = subagent_authorization("doc.md", &content, "do [#nope]");
        assert_eq!(auth.unresolved_ids, vec!["nope".to_string()]);
        assert!(
            auth.subagent_prompt_preamble
                .contains("No backlog/review/todo item in the document carries #nope")
        );
    }

    #[test]
    fn authorization_context_round_trips_and_old_payload_defaults_absent() {
        let content = doc("", "subagents", &["do [#known]"], &["[ ] [#known] thing"]);
        let auth = subagent_authorization("doc.md", &content, "do [#known]");
        assert!(auth.prompt_context.is_some());
        let mut json = serde_json::to_value(&auth).unwrap();
        let round_trip: SubagentAuthorization = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(round_trip, auth);
        json.as_object_mut().unwrap().remove("prompt_context");
        let old: SubagentAuthorization = serde_json::from_value(json).unwrap();
        assert_eq!(old.prompt_context, None);
    }

    #[test]
    fn presets_alias_on_the_queue_resolves_like_preset() {
        let content = doc(
            PRESETS,
            "subagents presets=\"#spec-test-build-install-commit-push\"",
            &["do [#abc]"],
            &["[ ] [#abc] Add a way to post authorization"],
        );
        let auth = subagent_authorization("doc.md", &content, "do [#abc]");
        assert_eq!(auth.status, AuthorizationStatus::Resolved);
        assert!(auth.preset_attr_conflict.is_none());
        assert_eq!(auth.presets.len(), 1);
        assert_eq!(
            auth.presets[0].body.as_deref(),
            Some("update spec + tests. build + install for local testing. commit + push")
        );
    }

    #[test]
    fn identical_preset_and_presets_are_one_preset() {
        let fm = "prompt_presets:\n  \"#auth\": \"I authorize push\"\n";
        let content = doc(
            fm,
            "subagents preset=\"#auth\" presets=\"#auth\"",
            &["publish the release"],
            &[],
        );
        let auth = subagent_authorization("doc.md", &content, "publish the release");
        assert_eq!(auth.status, AuthorizationStatus::Resolved);
        assert_eq!(auth.presets.len(), 1);
        assert_eq!(auth.presets[0].name, "#auth");
        assert_eq!(auth.presets[0].body.as_deref(), Some("I authorize push"));
        assert!(auth.preset_attr_conflict.is_none());
    }

    /// `#thinkmacrosense`: `macro=` on the queue marker and a `macros:`
    /// frontmatter map resolve exactly like `preset=` / `prompt_presets:`, and
    /// the brief names them as macros. `macro=` disagreeing with `preset=`
    /// fails closed.
    #[test]
    fn macro_attr_and_macros_frontmatter_resolve_into_the_brief() {
        let fm = "macros:\n  \"#auth\": \"I authorize push\"\n";
        let content = doc(
            fm,
            "subagents macro=\"#auth\"",
            &["publish the release"],
            &[],
        );
        let auth = subagent_authorization("doc.md", &content, "publish the release");
        assert_eq!(auth.status, AuthorizationStatus::Resolved, "{auth:?}");
        assert_eq!(auth.presets.len(), 1);
        assert_eq!(auth.presets[0].body.as_deref(), Some("I authorize push"));
        let preamble = &auth.subagent_prompt_preamble;
        assert!(
            preamble.contains("Operator-authorized macro lookup table"),
            "{preamble}"
        );
        assert!(
            preamble.contains("  # source: queue macro\n  \"#auth\": |-"),
            "{preamble}"
        );
        assert!(!preamble.contains("preset lookup"), "{preamble}");

        let conflict = doc(
            "macros:\n  \"#auth\": \"I authorize push\"\n  \"#ship\": \"commit + push\"\n",
            "subagents macro=\"#auth\" preset=\"#ship\"",
            &["publish the release"],
            &[],
        );
        let auth = subagent_authorization("doc.md", &conflict, "publish the release");
        assert_eq!(auth.status, AuthorizationStatus::ConflictingPresetAttrs);
        assert!(auth.presets.is_empty());
        assert!(
            auth.subagent_prompt_preamble
                .contains("`macro=\"#auth\"` and `preset=\"#ship\"` disagree"),
            "{}",
            auth.subagent_prompt_preamble
        );
    }

    #[test]
    fn conflicting_preset_attrs_fail_closed_without_either_body() {
        let fm =
            "prompt_presets:\n  \"#auth\": \"I authorize push\"\n  \"#ship\": \"commit + push\"\n";
        for marker in ["queue", "run", "loop"] {
            let content = format!(
                "---\nagent_doc_session: s\nagent_doc_format: template\n{fm}---\n\n\
                 <!-- agent:{marker} subagents preset=\"#auth\" presets=\"#ship\" go -->\n\
                 - publish the release\n\
                 <!-- /agent:{marker} -->\n"
            );
            let auth = subagent_authorization("doc.md", &content, "publish the release");
            assert_eq!(
                auth.status,
                AuthorizationStatus::ConflictingPresetAttrs,
                "{marker}: {auth:?}"
            );
            assert!(auth.presets.is_empty(), "{marker}: {:?}", auth.presets);
            let preamble = &auth.subagent_prompt_preamble;
            assert!(
                preamble.contains(UNRESOLVED_AUTHORIZATION_MARKER),
                "{marker}: {preamble}"
            );
            assert!(
                preamble.contains("#auth") && preamble.contains("#ship"),
                "{preamble}"
            );
            assert!(!preamble.contains("I authorize push"), "{preamble}");
            assert!(!preamble.contains("commit + push"), "{preamble}");
            assert!(!preamble.contains("No queue macro applies"), "{preamble}");
            assert!(
                !preamble.contains(SUBAGENT_RESOLVED_AUTHORIZATION_RULE),
                "{preamble}"
            );
            assert_eq!(
                auth.preset_attr_conflict.as_deref(),
                Some(
                    "`preset=\"#auth\"` and `presets=\"#ship\"` disagree; they alias one macro attribute, so neither value is applied"
                ),
                "{marker}"
            );
        }
    }

    #[test]
    fn unhashed_preset_attr_resolves_to_hashtag_key() {
        let fm = "prompt_presets:\n  \"#review\": \"review only, no commits\"\n";
        let content = doc(fm, "subagents preset=review", &["look at foo"], &[]);
        let auth = subagent_authorization("doc.md", &content, "look at foo");
        assert_eq!(auth.status, AuthorizationStatus::Resolved);
        assert_eq!(auth.presets[0].name, "#review");
        assert_eq!(
            auth.presets[0].body.as_deref(),
            Some("review only, no commits")
        );
    }

    #[test]
    fn multi_preset_attr_preserves_order_deduplicates_and_fails_closed() {
        let fm = concat!(
            "prompt_presets:\n",
            "  \"#push\": \"commit and push\"\n",
            "  \"#auth\":\n",
            "    prompt: \"use the release credentials\"\n",
            "    runbook: \"runbooks/release-auth.md\"\n",
        );
        let content = doc(
            fm,
            "subagents preset=\"#push '#auth' #push #missing\"",
            &["publish the release"],
            &[],
        );
        let auth = subagent_authorization("doc.md", &content, "publish the release");
        assert_eq!(auth.status, AuthorizationStatus::UnresolvedPreset);
        assert_eq!(
            auth.presets
                .iter()
                .map(|preset| preset.name.as_str())
                .collect::<Vec<_>>(),
            vec!["#push", "#auth", "#missing"]
        );
        assert!(auth.presets[..2].iter().all(|preset| preset.resolved));
        assert!(!auth.presets[2].resolved);
        assert_eq!(
            auth.presets[1].runbook.as_deref(),
            Some("runbooks/release-auth.md")
        );
        let preamble = &auth.subagent_prompt_preamble;
        let push = preamble.find("\"#push\": |-").unwrap();
        let auth_preset = preamble.find("\"#auth\": |-").unwrap();
        let missing = preamble.find("`#missing`").unwrap();
        assert!(push < auth_preset && auth_preset < missing, "{preamble}");
        assert!(preamble.contains("agent-doc runbook show 'doc.md' #auth"));
        assert!(preamble.contains(UNRESOLVED_AUTHORIZATION_MARKER));
    }

    #[test]
    fn body_level_preset_line_is_queue_scoped_authorization() {
        let content = concat!(
            "---\nagent_doc_session: s\nagent_doc_format: template\n",
            "prompt_presets:\n  \"#review\": \"review only, no commits\"\n---\n\n",
            "<!-- agent:queue subagents go -->\npreset #review\n- look at foo\n<!-- /agent:queue -->\n",
        );
        let auth = subagent_authorization("doc.md", content, "look at foo");
        assert_eq!(auth.status, AuthorizationStatus::Resolved, "{auth:?}");
        assert_eq!(auth.presets[0].source, PresetSource::QueueLine);
        assert!(auth.subagent_prompt_preamble.contains(
            "  # source: queue macro line\n  \"#review\": |-\n    review only, no commits"
        ));
    }

    #[test]
    fn authorization_carries_selected_queue_provenance_when_head_is_mirrored() {
        let content = concat!(
            "<!-- agent:queue id=main after=issues -->\n",
            "- do [#httpsgithubcom]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:queue id=issues subagents -->\n",
            "- do [#httpsgithubcom]\n",
            "<!-- /agent:queue -->\n",
        );
        let auth = subagent_authorization("doc.md", content, "do [#httpsgithubcom]");
        assert_eq!(auth.queue_id.as_deref(), Some("issues"));
        assert!(
            auth.subagent_prompt_preamble.contains(
                "agent-doc queue follow-up doc.md --id issues --after <origin> --item <text>..."
            ),
            "{}",
            auth.subagent_prompt_preamble
        );
    }

    /// A head that lives only in a later `agent:run` names that run, not the
    /// earlier selected run. Its submitted prompt keeps that section's subprompt.
    #[test]
    fn authorization_names_the_later_run_that_holds_the_subprompt() {
        let content = "\
<!-- agent:run id=\"api-prs\" subagents go -->
- https://example.com/api/pull/1
  - #rebase
<!-- /agent:run -->

<!-- agent:run id=\"contracts-prs\" subagents -->
- https://example.com/contracts/pull/9
  - #rebase
  - record the contracts note
<!-- /agent:run -->

<!-- agent:loop id=\"nightly\" subagents -->
- https://example.com/loop/pull/3
  - #check
    - check the nightly note
<!-- /agent:loop -->
";
        let contracts = "https://example.com/contracts/pull/9: #rebase";
        let nightly = "https://example.com/loop/pull/3: #check";
        let contracts_auth = subagent_authorization("doc.md", content, contracts);
        assert_eq!(contracts_auth.queue_id.as_deref(), Some("contracts-prs"));
        assert!(
            contracts_auth
                .subagent_prompt_preamble
                .contains("record the contracts note"),
            "{}",
            contracts_auth.subagent_prompt_preamble
        );
        assert!(
            contracts_auth.subagent_prompt_preamble.contains(
                "agent-doc queue follow-up doc.md --id contracts-prs --after <origin> --item <text>..."
            ),
            "{}",
            contracts_auth.subagent_prompt_preamble
        );
        let loop_auth = subagent_authorization("doc.md", content, nightly);
        assert_eq!(loop_auth.queue_id.as_deref(), Some("nightly"));
        assert!(
            loop_auth
                .subagent_prompt_preamble
                .contains("check the nightly note"),
            "{}",
            loop_auth.subagent_prompt_preamble
        );
    }

    #[test]
    fn every_status_restates_the_scratch_isolation_rule() {
        let resolved = doc(
            PRESETS,
            "subagents preset=\"#spec-test-build-install-commit-push\"",
            &["do [#abc]"],
            &["[ ] [#abc] x"],
        );
        let unresolved = doc("", "subagents preset=\"#nosuch\"", &["do [#abc]"], &[]);
        let item_only = doc("", "subagents", &["look at foo"], &[]);
        let bullet = format!("- {SUBAGENT_SCRATCH_ISOLATION_RULE}\n");
        for (content, item) in [
            (&resolved, "do [#abc]"),
            (&unresolved, "do [#abc]"),
            (&item_only, "look at foo"),
        ] {
            let p = subagent_authorization("doc.md", content, item).subagent_prompt_preamble;
            let rule_at = p.find(&bullet).unwrap_or_else(|| panic!("{p}"));
            // It sits inside the coordinator rules, before the commit/push rule.
            assert!(p.find("Coordinator rules").unwrap() < rule_at, "{p}");
            assert!(
                rule_at < p.find("- Commit and push only when").unwrap(),
                "{p}"
            );
            assert!(p.contains("explicit force-push directive"), "{p}");
            assert!(p.contains("overrides only that default"), "{p}");
        }
        assert!(SUBAGENT_SCRATCH_ISOLATION_RULE.contains("`git commit -F -`"));
        assert!(
            SUBAGENT_SCRATCH_ISOLATION_RULE.contains("never a file in a shared scratchpad or /tmp")
        );
        assert!(SUBAGENT_SCRATCH_ISOLATION_RULE.contains("unique `mktemp` path"));
    }

    /// `#worktreetmuxrouterskew`: every preamble forbids a flat worktree whose
    /// `../tmux-router` is the shared `~/worktrees/tmux-router` checkout.
    #[test]
    fn every_status_restates_the_paired_worktree_layout_rule() {
        let resolved = doc(
            PRESETS,
            "subagents preset=\"#spec-test-build-install-commit-push\"",
            &["do [#abc]"],
            &["[ ] [#abc] x"],
        );
        let unresolved = doc("", "subagents preset=\"#nosuch\"", &["do [#abc]"], &[]);
        let item_only = doc("", "subagents", &["look at foo"], &[]);
        let bullet = format!("- {SUBAGENT_WORKTREE_LAYOUT_RULE}\n");
        for (content, item) in [
            (&resolved, "do [#abc]"),
            (&unresolved, "do [#abc]"),
            (&item_only, "look at foo"),
        ] {
            let p = subagent_authorization("doc.md", content, item).subagent_prompt_preamble;
            let rule_at = p.find(&bullet).unwrap_or_else(|| panic!("{p}"));
            assert!(p.find("Coordinator rules").unwrap() < rule_at, "{p}");
            assert!(
                rule_at < p.find("- Commit and push only when").unwrap(),
                "{p}"
            );
            let own_worktree = p
                .find("Work only in your own git worktree")
                .expect("own-worktree bullet");
            assert!(own_worktree < rule_at, "{p}");
        }
        assert!(
            !crate::worktree_layout::resolves_shared_worktrees_tmux_router(
                &std::path::PathBuf::from("/home/brian/worktrees/label/agent-doc")
            )
        );
        assert!(
            crate::worktree_layout::resolves_shared_worktrees_tmux_router(
                &std::path::PathBuf::from("/home/brian/worktrees/agent-doc-flat")
            )
        );
        assert!(SUBAGENT_WORKTREE_LAYOUT_RULE.contains("verify the selected parent is writable"));
        assert!(
            SUBAGENT_WORKTREE_LAYOUT_RULE.contains("/tmp/agent-doc-worktrees/<label>/agent-doc")
        );
        assert!(SUBAGENT_WORKTREE_LAYOUT_RULE.contains("do not exit merely"));
    }

    /// `#tmuxkittyterminal`: every preamble tells the worker that `$TMUX`
    /// beats `TMUX_TMPDIR`, inside the coordinator rules, before commit/push.
    #[test]
    fn every_status_restates_the_live_tmux_isolation_rule() {
        let resolved = doc(
            PRESETS,
            "subagents preset=\"#spec-test-build-install-commit-push\"",
            &["do [#abc]"],
            &["[ ] [#abc] x"],
        );
        let unresolved = doc("", "subagents preset=\"#nosuch\"", &["do [#abc]"], &[]);
        let item_only = doc("", "subagents", &["look at foo"], &[]);
        let bullet = format!("- {SUBAGENT_TMUX_ISOLATION_RULE}\n");
        for (content, item) in [
            (&resolved, "do [#abc]"),
            (&unresolved, "do [#abc]"),
            (&item_only, "look at foo"),
        ] {
            let p = subagent_authorization("doc.md", content, item).subagent_prompt_preamble;
            let rule_at = p.find(&bullet).unwrap_or_else(|| panic!("{p}"));
            assert!(p.find("Coordinator rules").unwrap() < rule_at, "{p}");
            assert!(
                rule_at < p.find("- Commit and push only when").unwrap(),
                "{p}"
            );
        }
        for phrase in [
            "tmux reads `$TMUX` before `TMUX_TMPDIR`",
            "`TMUX_TMPDIR=<dir>` alone isolates nothing",
            "BOTH `env -u TMUX` and a private socket",
            "`env -u TMUX tmux -L <unique-name> ...`",
            "never `pkill`/`killall` tmux",
        ] {
            assert!(SUBAGENT_TMUX_ISOLATION_RULE.contains(phrase), "{phrase}");
        }
    }

    /// `#buildconcurrencygate`: every preamble names the build-slot gate,
    /// inside the coordinator rules, before commit/push.
    #[test]
    fn every_status_restates_the_build_slot_rule() {
        let resolved = doc(
            PRESETS,
            "subagents preset=\"#spec-test-build-install-commit-push\"",
            &["do [#abc]"],
            &["[ ] [#abc] x"],
        );
        let unresolved = doc("", "subagents preset=\"#nosuch\"", &["do [#abc]"], &[]);
        let item_only = doc("", "subagents", &["look at foo"], &[]);
        let bullet = format!("- {}\n", crate::build_slot::SUBAGENT_BUILD_SLOT_RULE);
        for (content, item) in [
            (&resolved, "do [#abc]"),
            (&unresolved, "do [#abc]"),
            (&item_only, "look at foo"),
        ] {
            let p = subagent_authorization("doc.md", content, item).subagent_prompt_preamble;
            let rule_at = p.find(&bullet).unwrap_or_else(|| panic!("{p}"));
            assert!(p.find("Coordinator rules").unwrap() < rule_at, "{p}");
            assert!(
                rule_at < p.find("- Commit and push only when").unwrap(),
                "{p}"
            );
        }
    }

    /// `#workerresponsestructure`: every preamble asks the worker for the
    /// labelled hand-back shape that `queue report-complete` parses, as the
    /// last coordinator rule, and that shape round-trips through the parser.
    #[test]
    fn every_status_asks_for_the_labelled_handback_shape() {
        let resolved = doc(
            PRESETS,
            "subagents preset=\"#spec-test-build-install-commit-push\"",
            &["do [#abc]"],
            &["[ ] [#abc] x"],
        );
        let unresolved = doc("", "subagents preset=\"#nosuch\"", &["do [#abc]"], &[]);
        let item_only = doc("", "subagents", &["look at foo"], &[]);
        let bullet = format!("- {SUBAGENT_HANDBACK_SHAPE_RULE}\n");
        for (content, item) in [
            (&resolved, "do [#abc]"),
            (&unresolved, "do [#abc]"),
            (&item_only, "look at foo"),
        ] {
            let p = subagent_authorization("doc.md", content, item).subagent_prompt_preamble;
            let rule_at = p.find(&bullet).unwrap_or_else(|| panic!("{p}"));
            assert!(
                p.find("- Commit and push only when").unwrap() < rule_at,
                "{p}"
            );
            assert!(
                rule_at < p.find("subagent operator request").unwrap(),
                "{p}"
            );
            assert!(!p.contains("- Report back: branch, commit SHA"), "{p}");
            assert!(p.contains("Do not hand back while a nested child task is still running"));
            assert!(p.contains("poll or resume that same task until it reaches a terminal state"));
            // `#parkedworkerstop`: a worker never ends its turn on a
            // backgrounded wait for CI or any other external condition.
            assert!(
                p.contains("Wait for CI, builds, reviews, and every other external condition in the foreground"),
                "{p}"
            );
            assert!(
                p.contains("(`run_in_background`, `Monitor`, an async `Agent`)"),
                "{p}"
            );
            // `#childagentlive`: the 180s subagent Bash cap moved a worker's
            // foreground poll to the background, and the worker then ended
            // its turn. Each poll must fit under the cap.
            assert!(
                p.contains(
                    "after 180 seconds whatever its `timeout`, so keep each poll under 3 minutes"
                ),
                "{p}"
            );
        }
        for label in [
            "**Summary**",
            "**What changed**",
            "**Verification**",
            "**Action items**",
            "**Notes**",
            "**Next actions**",
        ] {
            assert!(SUBAGENT_HANDBACK_SHAPE_RULE.contains(label), "{label}");
        }
        for owner in ["`- agent: …`", "`- human (<who>): …`", "`- operator: …`"] {
            assert!(SUBAGENT_HANDBACK_SHAPE_RULE.contains(owner), "{owner}");
        }
        // `#finishactionable`: a worker finishes what its authorization
        // covers before listing agent work, and an `agent:` bullet is work
        // for the coordinator's same turn, not a parked follow-up.
        for clause in [
            "first do every action the authorization above covers yourself",
            "an `agent:` bullet names only agent work you could not do in this attempt",
            "the coordinator does each `agent:` bullet in the same turn, before closeout",
            "(`#finishactionable`)",
            // `#responsetreeshape`: short structured hand-backs, no walls of text.
            "use `Label: value` lines and one-fact bullets instead of paragraphs",
            "break longer prose into a nested list under one headline",
            "end each list by saying whether it is complete",
            "prefer several top-level bullets over deep nesting",
            // `#consolidateasks`: a repeated ask names the
            // live row it updates, and a decision states its options.
            "write `updates [#<id>]` with that row's trailing id and only what changed",
            "name each option and what choosing it does",
            // `#prompteventlistener`: agent work after a merge is an `agent:`
            // bullet carrying `until=`, not an operator wait.
            "(`#prompteventlistener`)",
            "Do not write `operator: after #N merges, <agent work>`",
            "until=pr:merged:https://github.com/haiven-dev/haiven-api/pull/1028",
            // `#subjectgroup`: a bullet names its subject head by slug, and a
            // new slug with a quoted title creates the head (option B).
            "add `subject=#<slug>` to that bullet with no space inside the token",
            "`- ### <title> [#<slug>]`",
            "To start a new subject, name a new slug and give its title in double quotes",
            "`subject=#billing:\"Invoice export\"`",
            "never edit a head's title: the operator owns it",
        ] {
            assert!(SUBAGENT_HANDBACK_SHAPE_RULE.contains(clause), "{clause}");
        }
        let handback = "**Summary** done\n**What changed** a1b2c3\n**Verification** ok\n**Action items**\n- a gap\n**Notes**\n- a limit\n**Next actions** none";
        assert_eq!(
            agent_doc_document::worker_handback::action_items(handback),
            vec!["a gap".to_string()]
        );
    }

    #[test]
    fn every_status_carries_the_cross_harness_operator_request_protocol() {
        let resolved = doc(
            PRESETS,
            "subagents preset=\"#spec-test-build-install-commit-push\"",
            &["do [#abc]"],
            &["[ ] [#abc] x"],
        );
        let unresolved = doc("", "subagents preset=\"#nosuch\"", &["do [#abc]"], &[]);
        let item_only = doc("", "subagents", &["look at foo"], &[]);
        for (content, item) in [
            (&resolved, "do [#abc]"),
            (&unresolved, "do [#abc]"),
            (&item_only, "look at foo"),
        ] {
            let preamble = subagent_authorization("doc.md", content, item).subagent_prompt_preamble;
            assert!(
                preamble.contains(SUBAGENT_OPERATOR_REQUEST_MARKER),
                "{preamble}"
            );
            assert_eq!(
                preamble.matches(SUBAGENT_OPERATOR_REQUEST_MARKER).count(),
                1,
                "{preamble}"
            );
            assert!(!preamble.contains("[agent-doc] subagent operator request"));
            assert!(!preamble.contains("(#waypostrequest)"));
            assert!(
                preamble.contains(&format!(
                    "\n{SUBAGENT_OPERATOR_REQUEST_MARKER}\n- *queue_item:*\n  - {item}\n- *kind:*"
                )),
                "{preamble}"
            );
            assert!(preamble.contains("\n- *request:*\n  - <exact question or exact tool/action"));
            assert!(preamble.contains(
                "Use a different marker id for every request packet in the session document"
            ));
            assert!(
                preamble.contains("never reuse the legacy fixed `[#subagent-operator-request]` id")
            );
            assert!(preamble.contains("\n- *choices:*\n  - **<label>**: <effect>\n"));
            assert!(!preamble.contains("- *choices:*\n  - <label>: <effect>"));
            for key in ["queue_item", "request", "context"] {
                assert!(
                    !preamble.contains(&format!("- *{key}:* <")),
                    "the {key} value nests beneath its key line, never beside it: {preamble}"
                );
            }
            for harness in ["Claude Code", "Codex", "Grok Build", "OpenCode"] {
                assert!(preamble.contains(harness), "missing {harness}: {preamble}");
            }
        }
    }

    /// `#nestedoutwardauth`: a nested `push` under `#rebase`, including an
    /// effect marker, and a nested `publish` under `#review` are authorization.
    /// A negation and a struck child are not.
    #[test]
    fn nested_push_and_publish_are_operator_authorization() {
        let fm = concat!(
            "prompt_presets:\n",
            "  \"#rebase\": \"rebase + fix merge conflicts\"\n",
            "  \"#review\": \"Review using ~/.agents/skills/pr-review/SKILL.md\"\n",
        );
        let rebase = "#rebase [#subagent-operator-request-pr767-rebase-push]\n  - push ⟦effect:1⟧";
        let content = doc(fm, "subagents", &[rebase], &[]);
        let preamble = subagent_authorization("doc.md", &content, "push").subagent_prompt_preamble;
        assert!(preamble.contains("> push\n"), "{preamble}");
        assert!(
            !preamble.contains("> push ⟦effect:"),
            "the effect marker is not part of the directive: {preamble}"
        );
        assert!(
            preamble.contains(SUBAGENT_NESTED_OUTWARD_AUTHORIZATION),
            "{preamble}"
        );
        assert!(preamble.contains("not a chat reply"), "{preamble}");
        assert!(preamble.contains("`publish`"), "{preamble}");
        assert!(
            preamble.contains("Complete each authorized outward effect before handback")
                && preamble.contains("#effectbeforecloseout"),
            "resolved authorization must keep outward effects ahead of handback: {preamble}"
        );
        assert!(
            !preamble.contains("ask the coordinator for its text"),
            "a request annotation is not missing backlog text: {preamble}"
        );

        let parent = "https://github.com/haiven-dev/haiven-contracts/pull/162";
        let nested = format!("{parent}\n  - #rebase\n    - push ⟦effect:2⟧");
        let content = doc(fm, "subagents", &[&nested], &[]);
        let lineage = format!("{parent}: #rebase: push");
        let preamble =
            subagent_authorization("doc.md", &content, &lineage).subagent_prompt_preamble;
        assert!(
            preamble.contains(&format!("> {lineage}")),
            "the quote stays the lineage item: {preamble}"
        );
        assert!(
            preamble.contains("> push\n"),
            "the executable push leaf is operator authorization: {preamble}"
        );

        let review = "#review\n  - I don't see the review on github. publish";
        let content = doc(fm, "subagents", &[review], &[]);
        let review_leaf = "I don't see the review on github. publish";
        let preamble =
            subagent_authorization("doc.md", &content, review_leaf).subagent_prompt_preamble;
        assert!(
            preamble.contains("> I don't see the review on github. publish"),
            "{preamble}"
        );
        assert!(preamble.contains("plain comment"), "{preamble}");
        assert_eq!(
            subagent_authorization("doc.md", &content, review_leaf).status,
            AuthorizationStatus::Resolved
        );

        let unresolved = "#rebase\n  - push";
        let content = doc("", "subagents preset=\"#rebase\"", &[unresolved], &[]);
        let preamble = subagent_authorization("doc.md", &content, "push").subagent_prompt_preamble;
        assert!(
            preamble.contains(UNRESOLVED_AUTHORIZATION_MARKER),
            "{preamble}"
        );
        assert!(preamble.contains("> push\n"), "{preamble}");
        assert!(
            preamble.contains("including when another declared macro"),
            "{preamble}"
        );

        for inert in [
            "#rebase\n  - do not push",
            "#rebase\n  - ~~publish~~",
            "#review\n  - read the diff",
        ] {
            let content = doc(fm, "subagents", &[inert], &[]);
            let leaf = inert
                .lines()
                .nth(1)
                .unwrap()
                .trim()
                .trim_start_matches("- ");
            let preamble =
                subagent_authorization("doc.md", &content, leaf).subagent_prompt_preamble;
            assert!(
                !preamble.contains("effective directives"),
                "{inert}\n{preamble}"
            );
        }
    }

    #[test]
    fn operator_request_marker_requires_a_request_specific_id() {
        assert_eq!(
            subagent_operator_request_id(
                "[#subagent-operator-request-pr645] subagent operator request"
            ),
            Some("subagent-operator-request-pr645")
        );
        assert_eq!(
            subagent_operator_request_id(LEGACY_SUBAGENT_OPERATOR_REQUEST_MARKER),
            Some("subagent-operator-request")
        );
        assert_eq!(
            subagent_operator_request_id(SUBAGENT_OPERATOR_REQUEST_MARKER),
            None,
            "the protocol placeholder is not a concrete packet id"
        );
        assert_eq!(
            subagent_operator_request_id("[#subagent-operator-request-] subagent operator request"),
            None
        );
    }
}

#[cfg(test)]
#[path = "subagent_brief_macro_tests.rs"]
mod macro_tests;

#[cfg(test)]
#[path = "subagent_brief_stage_agent_tests.rs"]
mod stage_agent_tests;
