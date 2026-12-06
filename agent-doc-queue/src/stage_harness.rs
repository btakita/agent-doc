//! Per-stage harness choice for queue dispatch (`#stageagentharness`).
//!
//! A ` |>` hand-off stage may name the harness that runs it
//! (`- #address |> #adversarial agent=codex`), so a reviewer from another
//! vendor checks the fix. The choice resolves per field, like `model=`:
//!
//! 1. the stage's own `agent=` / `model=` / `effort=` tokens
//!    ([`agent_doc_element_queue::stage_settings`]);
//! 2. the selected queue marker's `agent=` / `model=` / `effort=`;
//! 3. a structured preset's `agent:` / `model:` / `effort:` (an item preset
//!    before a queue preset);
//! 4. frontmatter `subagent_agent` / `subagent_model` / `subagent_effort`;
//! 5. otherwise the coordinator's own harness (no `agent`).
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
    /// The selected queue marker's attribute.
    QueueAttr,
    /// A structured preset's field.
    Preset,
    /// Document frontmatter `subagent_*`.
    Frontmatter,
}

impl DispatchSettingSource {
    /// Every level, most specific first.
    pub const ORDER: [DispatchSettingSource; 4] = [
        DispatchSettingSource::Stage,
        DispatchSettingSource::QueueAttr,
        DispatchSettingSource::Preset,
        DispatchSettingSource::Frontmatter,
    ];
}

/// One setting's value at each level, in [`DispatchSettingSource::ORDER`].
pub type SettingLevels<'a> = [Option<&'a str>; 4];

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

#[cfg(test)]
mod tests {
    use super::*;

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
            [Some("codex"), Some("claude"), None, None],
            [Some("gpt-5"), Some("opus"), None, None],
            [None, Some("high"), None, Some("low")],
        );
        assert_eq!(policy.agent.as_deref(), Some("codex"));
        assert_eq!(policy.agent_source, Some(DispatchSettingSource::Stage));
        assert_eq!(policy.model.as_deref(), Some("gpt-5"));
        // The queue's effort was set beside another harness choice.
        assert_eq!(policy.effort, None);

        let policy = resolve_launch_policy(
            [None, None, Some("codex"), None],
            [None, Some("queue-model"), Some("preset-model"), Some("fm")],
            [None, None, None, Some("medium")],
        );
        assert_eq!(policy.agent.as_deref(), Some("codex"));
        assert_eq!(policy.agent_source, Some(DispatchSettingSource::Preset));
        assert_eq!(policy.model.as_deref(), Some("queue-model"));
        assert_eq!(policy.effort, None, "frontmatter effort is broader");
    }

    #[test]
    fn no_agent_keeps_every_level_and_the_coordinator_harness() {
        let policy = resolve_launch_policy(
            [None; 4],
            [None, None, None, Some("fm-model")],
            [None, None, Some("high"), Some("low")],
        );
        assert_eq!(policy.agent, None);
        assert_eq!(policy.agent_source, None);
        assert_eq!(policy.model.as_deref(), Some("fm-model"));
        assert_eq!(policy.effort.as_deref(), Some("high"));
    }

    #[test]
    fn a_refused_name_is_kept_with_its_refusal_never_read_as_claude() {
        let policy = resolve_launch_policy([Some("grok"), None, None, None], [None; 4], [None; 4]);
        assert_eq!(policy.agent.as_deref(), Some("grok"));
        assert!(policy.agent_refusal.is_some());
        let policy = resolve_launch_policy(
            [Some("  "), None, Some("codex"), None],
            [None; 4],
            [None; 4],
        );
        assert_eq!(policy.agent.as_deref(), Some("codex"));
    }
}
