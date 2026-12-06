//! Per-stage harness choice for queue dispatch (`#stageagentharness`).
//!
//! A ` |>` hand-off stage may name the harness that runs it
//! (`- #address |> #adversarial agent=codex`), so a reviewer from another
//! vendor checks the fix. The choice resolves per field, like `model=`:
//!
//! 1. the stage's own `agent=` / `model=` / `effort=` tokens
//!    ([`agent_doc_element_queue::stage_settings`]);
//! 2. a plain queue row's own trailing tokens (`#agentownagent`:
//!    `- #review agent=codex`; [`crate::hand_off::dispatch_settings_for_item`]);
//! 3. the selected queue marker's `agent=` / `model=` / `effort=`;
//! 4. a structured preset's `agent:` / `model:` / `effort:` (an item preset
//!    before a queue preset);
//! 5. frontmatter `subagent_agent` / `subagent_model` / `subagent_effort`;
//! 6. otherwise the coordinator's own harness (no `agent`).
//!
//! A `model=` / `effort=` set at a broader level than the one that chose the
//! harness does not carry across that harness change: it was written for
//! another vendor's model names. The stage then uses the new harness's
//! default unless the stage (or the level that set `agent`) names one.
//!
//! The choice fails closed: an unknown name, a harness this slice cannot
//! launch for a stage, or (checked by the IO layer) a harness whose program is
//! not installed refuses the claim and never falls back to another harness.

use serde::{Deserialize, Serialize};

/// The harnesses a stage may name in this slice.
pub const STAGE_AGENT_HARNESSES: [&str; 2] = ["claude", "codex"];

/// Where a resolved dispatch setting came from, most specific first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchSettingSource {
    /// A token ending the ` |>` stage segment itself.
    Stage,
    /// A token ending a plain (non-stage) top-level queue row
    /// (`#agentownagent`).
    Row,
    /// The selected queue marker's attribute.
    QueueAttr,
    /// A structured preset's field.
    Preset,
    /// Document frontmatter `subagent_*`.
    Frontmatter,
}

impl DispatchSettingSource {
    /// Every level, most specific first.
    pub const ORDER: [DispatchSettingSource; 5] = [
        DispatchSettingSource::Stage,
        DispatchSettingSource::Row,
        DispatchSettingSource::QueueAttr,
        DispatchSettingSource::Preset,
        DispatchSettingSource::Frontmatter,
    ];
}

/// One setting's value at each level, in [`DispatchSettingSource::ORDER`].
pub type SettingLevels<'a> = [Option<&'a str>; 5];

/// The resolved launch policy of one dispatch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchPolicy {
    /// Canonical harness name, or the raw name when refused. `None`: the
    /// coordinator's own harness.
    pub agent: Option<String>,
    /// The level that chose `agent`.
    pub agent_source: Option<DispatchSettingSource>,
    /// Why the named harness cannot run this stage (fail closed).
    pub agent_refusal: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// The canonical harness an `agent=` value names, or why a stage cannot use
/// it. Never a fallback: an unknown name is refused, not read as Claude.
pub fn resolve_stage_agent(raw: &str) -> Result<&'static str, String> {
    let name = raw.trim();
    match name.to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => Ok("claude"),
        "codex" => Ok("codex"),
        "opencode" | "open-code" | "open_code" | "grok" | "grok-build" => Err(format!(
            "`agent={name}` is not supported for a stage yet: this slice launches `claude` and `codex` stages only (Grok Build and OpenCode return a worker's result only through the child result) (#stageagentharness)"
        )),
        _ => Err(format!(
            "`agent={name}` names no harness a stage can run on; expected one of {} (#stageagentharness)",
            STAGE_AGENT_HARNESSES
                .iter()
                .map(|harness| format!("`{harness}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// The program a harness launch runs, for the availability check.
pub fn stage_agent_program(agent: &str) -> &str {
    agent
}

fn clean(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Resolve `agent`, `model` and `effort` over their levels.
pub fn resolve_launch_policy(
    agent: SettingLevels<'_>,
    model: SettingLevels<'_>,
    effort: SettingLevels<'_>,
) -> LaunchPolicy {
    let chosen = agent
        .iter()
        .enumerate()
        .find_map(|(level, value)| clean(*value).map(|value| (level, value)));
    // A broader level's model/effort does not cross a harness change.
    let reach = chosen.map_or(agent.len(), |(level, _)| level + 1);
    let pick = |levels: SettingLevels<'_>| {
        levels[..reach]
            .iter()
            .find_map(|value| clean(*value))
            .map(str::to_string)
    };
    let mut policy = LaunchPolicy {
        model: pick(model),
        effort: pick(effort),
        ..LaunchPolicy::default()
    };
    if let Some((level, raw)) = chosen {
        policy.agent_source = Some(DispatchSettingSource::ORDER[level]);
        match resolve_stage_agent(raw) {
            Ok(harness) => policy.agent = Some(harness.to_string()),
            Err(refusal) => {
                policy.agent = Some(raw.to_string());
                policy.agent_refusal = Some(refusal);
            }
        }
    }
    policy
}

/// The refusal for a named harness whose program the availability probe could
/// not find (`detail` is the probe's error).
pub fn unavailable_agent_refusal(agent: &str, detail: &str) -> String {
    format!(
        "`agent={agent}` is unavailable: {detail}. The stage never falls back to another harness; install `{agent}` or change the stage's `agent=` (#stageagentharness)"
    )
}

/// `#stageagentharness`: one live row whose resolved stage harness is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageAgentHold {
    /// The row's dispatch item (its claim lineage).
    pub item: String,
    /// The refused harness name as written.
    pub agent: String,
    /// The refusal `queue claim` and `queue brief` print for it.
    pub refusal: String,
}

impl StageAgentHold {
    /// The blocker citation the projection paints, `⟦agent=<name> unavailable⟧`.
    pub fn citation(&self) -> String {
        agent_doc_document::queue_projection::agent_unavailable_citation(&self.agent)
    }
}

/// `#stageagentharness`: the live rows a refused stage harness parks.
///
/// A row whose resolved harness is refused (unknown, not supported for a
/// stage yet, or not installed) would be refused by every `queue claim`, so
/// it is not offered: the projection paints `⛔ ⟦agent=<name> unavailable⟧`,
/// subagent dispatch and the pool's refill heads omit it, and the Stop-hook
/// closeout gate treats it as quiescent. The set is derived from the current
/// document and harness availability on every read and never recorded, so a
/// cleared refusal returns the row to `📥` on the next projection pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StageAgentHolds {
    holds: Vec<(agent_doc_element_queue::QueueItemIdentity, StageAgentHold)>,
}

impl StageAgentHolds {
    /// Hold every row of `items` (claim lineages) for which `refusal` returns
    /// `(agent, refusal)`; `None` keeps the row runnable.
    pub fn from_rows<I, F>(items: I, mut refusal: F) -> Self
    where
        I: IntoIterator<Item = String>,
        F: FnMut(&str) -> Option<(String, String)>,
    {
        let mut holds: Vec<(agent_doc_element_queue::QueueItemIdentity, StageAgentHold)> =
            Vec::new();
        for item in items {
            let identity = crate::queue_claim::claim_identity(&item);
            if holds.iter().any(|(held, _)| held == &identity) {
                continue;
            }
            if let Some((agent, refusal)) = refusal(&item) {
                holds.push((
                    identity,
                    StageAgentHold {
                        item,
                        agent,
                        refusal,
                    },
                ));
            }
        }
        Self { holds }
    }

    /// True when no row is held.
    pub fn is_empty(&self) -> bool {
        self.holds.is_empty()
    }

    /// The hold of the row with work identity `identity`.
    pub fn hold_for_identity(
        &self,
        identity: &agent_doc_element_queue::QueueItemIdentity,
    ) -> Option<&StageAgentHold> {
        self.holds
            .iter()
            .find(|(held, _)| held == identity)
            .map(|(_, hold)| hold)
    }

    /// The hold of the row a dispatch head or row text names.
    pub fn hold_for_head(&self, head: &str) -> Option<&StageAgentHold> {
        if self.holds.is_empty() {
            return None;
        }
        self.hold_for_identity(&crate::queue_claim::claim_identity(head))
    }

    /// True when the row a dispatch head or row text names is held.
    pub fn holds_head(&self, head: &str) -> bool {
        self.hold_for_head(head).is_some()
    }

    /// `citations` plus the held row's `agent=<name>` citation, for a `⛔`
    /// row's annotation. Another blocker outranks it when rendered
    /// ([`agent_doc_document::queue_projection::format_blocked_annotation`]).
    pub fn with_citation(
        &self,
        mut citations: Vec<String>,
        identity: &agent_doc_element_queue::QueueItemIdentity,
    ) -> Vec<String> {
        if let Some(hold) = self.hold_for_identity(identity) {
            let citation = hold.citation();
            if !citations.contains(&citation) {
                citations.push(citation);
            }
        }
        citations
    }

    /// Every held row's dispatch item, in document order.
    pub fn items(&self) -> Vec<String> {
        self.holds
            .iter()
            .map(|(_, hold)| hold.item.clone())
            .collect()
    }

    /// `(identity, hold)` pairs in document order.
    pub fn iter(
        &self,
    ) -> impl Iterator<Item = (&agent_doc_element_queue::QueueItemIdentity, &StageAgentHold)> {
        self.holds.iter().map(|(identity, hold)| (identity, hold))
    }
}

/// `#stageagentharness`: whether any row of `content` can resolve a stage
/// harness at all: an `agent=` token or queue attribute, frontmatter
/// `subagent_agent`, or a structured preset's `agent:` (`presets_name_agent`).
/// A cheap gate: callers skip the per-row derivation when it is false.
pub fn may_name_stage_agent(content: &str, presets_name_agent: bool) -> bool {
    presets_name_agent || content.contains("agent=") || content.contains("subagent_agent")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_agent_holds_key_rows_by_work_identity_and_cite_the_agent() {
        let holds = StageAgentHolds::from_rows(
            [
                "#adversarial agent=grok".to_string(),
                "#adversarial agent=grok".to_string(),
                "#address".to_string(),
            ],
            |item| {
                item.contains("agent=grok")
                    .then(|| ("grok".to_string(), "not supported".to_string()))
            },
        );
        assert_eq!(holds.items(), vec!["#adversarial agent=grok".to_string()]);
        assert!(holds.holds_head("⛔ ⟦agent=grok unavailable⟧ #adversarial agent=grok"));
        assert!(holds.holds_head("📥 #adversarial agent=grok"));
        assert!(!holds.holds_head("#address"));
        let identity = crate::queue_claim::claim_identity("#adversarial agent=grok");
        assert_eq!(
            holds.with_citation(Vec::new(), &identity),
            vec!["agent=grok".to_string()]
        );
        assert_eq!(
            holds.with_citation(vec!["agent=grok".to_string()], &identity),
            vec!["agent=grok".to_string()]
        );
        assert!(StageAgentHolds::default().is_empty());
        assert!(!may_name_stage_agent("- #address", false));
        assert!(may_name_stage_agent("- #address", true));
        assert!(may_name_stage_agent("- #a |> #b agent=codex", false));
        assert!(may_name_stage_agent(
            "---\nsubagent_agent: codex\n---\n",
            false
        ));
    }

    #[test]
    fn known_names_canonicalize_and_others_fail_closed() {
        assert_eq!(resolve_stage_agent("claude"), Ok("claude"));
        assert_eq!(resolve_stage_agent("Claude-Code"), Ok("claude"));
        assert_eq!(resolve_stage_agent(" codex "), Ok("codex"));
        for unsupported in ["grok", "grok-build", "opencode", "open-code"] {
            let err = resolve_stage_agent(unsupported).unwrap_err();
            assert!(err.contains("not supported for a stage yet"), "{err}");
        }
        let err = resolve_stage_agent("junie").unwrap_err();
        assert!(err.contains("names no harness"), "{err}");
        assert!(err.contains("`claude`, `codex`"), "{err}");
    }

    #[test]
    fn stage_beats_queue_beats_preset_beats_frontmatter_per_field() {
        let policy = resolve_launch_policy(
            [Some("codex"), None, Some("claude"), None, None],
            [Some("gpt-5"), None, Some("opus"), None, None],
            [None, None, Some("high"), None, Some("low")],
        );
        assert_eq!(policy.agent.as_deref(), Some("codex"));
        assert_eq!(policy.agent_source, Some(DispatchSettingSource::Stage));
        assert_eq!(policy.model.as_deref(), Some("gpt-5"));
        // The queue's effort was set beside another harness choice.
        assert_eq!(policy.effort, None);

        let policy = resolve_launch_policy(
            [None, None, None, Some("codex"), None],
            [
                None,
                None,
                Some("queue-model"),
                Some("preset-model"),
                Some("fm"),
            ],
            [None, None, None, None, Some("medium")],
        );
        assert_eq!(policy.agent.as_deref(), Some("codex"));
        assert_eq!(policy.agent_source, Some(DispatchSettingSource::Preset));
        assert_eq!(policy.model.as_deref(), Some("queue-model"));
        assert_eq!(policy.effort, None, "frontmatter effort is broader");
    }

    /// `#agentownagent`: a plain row's own `agent=` beats the queue marker,
    /// and the queue's model does not cross that harness change.
    #[test]
    fn a_row_token_beats_the_queue_marker() {
        let policy = resolve_launch_policy(
            [None, Some("codex"), Some("claude"), None, None],
            [None, None, Some("opus"), None, None],
            [None, Some("high"), None, None, None],
        );
        assert_eq!(policy.agent.as_deref(), Some("codex"));
        assert_eq!(policy.agent_source, Some(DispatchSettingSource::Row));
        assert_eq!(policy.model, None);
        assert_eq!(policy.effort.as_deref(), Some("high"));
    }

    #[test]
    fn no_agent_keeps_every_level_and_the_coordinator_harness() {
        let policy = resolve_launch_policy(
            [None; 5],
            [None, None, None, None, Some("fm-model")],
            [None, None, None, Some("high"), Some("low")],
        );
        assert_eq!(policy.agent, None);
        assert_eq!(policy.agent_source, None);
        assert_eq!(policy.model.as_deref(), Some("fm-model"));
        assert_eq!(policy.effort.as_deref(), Some("high"));
    }

    #[test]
    fn a_refused_name_is_kept_with_its_refusal_never_read_as_claude() {
        let policy =
            resolve_launch_policy([Some("grok"), None, None, None, None], [None; 5], [None; 5]);
        assert_eq!(policy.agent.as_deref(), Some("grok"));
        assert!(policy.agent_refusal.is_some());
        let policy = resolve_launch_policy(
            [Some("  "), None, None, Some("codex"), None],
            [None; 5],
            [None; 5],
        );
        assert_eq!(policy.agent.as_deref(), Some("codex"));
    }
}
