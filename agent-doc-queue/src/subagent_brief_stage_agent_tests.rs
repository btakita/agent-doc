//! Per-stage harness choice in the subagent brief (`#stageagentharness`).

use super::*;
use crate::stage_harness::DispatchSettingSource;

const FRONTMATTER: &str = concat!(
    "presets:\n",
    "  '#address': Address the review comments.\n",
    "  '#adversarial': Review the fix adversarially.\n",
    "  '#gh-fix':\n",
    "    params: [url]\n",
    "    default: Fix {{url}}.\n",
    "  '#review':\n",
    "    prompt: Review it.\n",
    "    agent: codex\n",
    "    model: preset-model\n",
);

fn doc(frontmatter: &str, queue_attr: &str, queue: &str) -> String {
    format!(
        "---\nagent_doc_session: s\nagent_doc_format: template\n{frontmatter}---\n\n\
         ## Queue\n\n<!-- agent:queue {queue_attr} go -->\n{queue}<!-- /agent:queue -->\n"
    )
}

#[test]
fn a_hand_off_stage_names_its_harness_and_beats_the_queue_per_field() {
    let content = doc(
        FRONTMATTER,
        "subagents model=queue-model effort=high",
        "- ✅ #address |>\n  - #adversarial agent=codex effort=xhigh\n",
    );
    let auth = subagent_authorization("doc.md", &content, "#adversarial agent=codex effort=xhigh");
    assert_eq!(auth.agent.as_deref(), Some("codex"), "{auth:#?}");
    assert_eq!(auth.agent_source, Some(DispatchSettingSource::Stage));
    assert_eq!(auth.agent_refusal, None);
    assert_eq!(auth.effort.as_deref(), Some("xhigh"));
    // The queue's model was written for the coordinator's harness: it does not
    // cross the stage's harness change.
    assert_eq!(auth.model, None);
    let preamble = &auth.subagent_prompt_preamble;
    assert!(preamble.contains("> agent: codex"), "{preamble}");
    assert!(preamble.contains("--harness <agent>"), "{preamble}");
    assert!(!preamble.contains("Stage harness refused"), "{preamble}");
}

#[test]
fn stage_one_settings_sit_before_the_hand_off_operator() {
    let content = doc(
        FRONTMATTER,
        "subagents",
        "- #address agent=claude model=opus |>\n  - #adversarial agent=codex\n",
    );
    let auth = subagent_authorization("doc.md", &content, "#address agent=claude model=opus |>");
    assert_eq!(auth.agent.as_deref(), Some("claude"), "{auth:#?}");
    assert_eq!(auth.model.as_deref(), Some("opus"));
    // Stage 1 is `#address` only; the later stage's preset is not its own.
    assert!(
        auth.presets
            .iter()
            .all(|preset| preset.name != "#adversarial")
    );
}

#[test]
fn the_token_binds_only_to_its_own_stage_row() {
    let content = doc(
        FRONTMATTER,
        "subagents",
        concat!(
            "- #address agent=claude |>\n",
            "  - #adversarial\n",
            "    - tidy the notes\n",
            "- #review-notes agent=codex\n",
        ),
    );
    // A later stage with no token does not inherit stage 1's harness.
    let auth = subagent_authorization("doc.md", &content, "#adversarial");
    assert_eq!(auth.agent, None, "{auth:#?}");
    // A nested sub-prompt row is part of its stage's task.
    let auth = subagent_authorization("doc.md", &content, "tidy the notes");
    assert_eq!(auth.agent, None, "{auth:#?}");
    // `#agentownagent`: a top-level row that is not a hand-off stage carries
    // its own row settings.
    let auth = subagent_authorization("doc.md", &content, "#review-notes agent=codex");
    assert_eq!(auth.agent.as_deref(), Some("codex"), "{auth:#?}");
    assert_eq!(auth.agent_source, Some(DispatchSettingSource::Row));
}

/// `#agentownagent`: the sdk-dev row `#review agent=codex [#q-…]` ran as a
/// Claude subagent because a plain row's `agent=` was ignored. A row token
/// now resolves the row's harness, ahead of the queue marker and the macro.
#[test]
fn a_plain_row_agent_token_chooses_the_harness_over_queue_and_macro() {
    let content = doc(
        FRONTMATTER,
        "subagents agent=claude model=queue-model",
        "- #review agent=codex [#q-47fcd35bc8d8]\n",
    );
    let auth = subagent_authorization("doc.md", &content, "#review agent=codex [#q-47fcd35bc8d8]");
    assert_eq!(auth.agent.as_deref(), Some("codex"), "{auth:#?}");
    assert_eq!(auth.agent_source, Some(DispatchSettingSource::Row));
    assert_eq!(auth.agent_refusal, None);
    // The queue's model was written for the queue's harness.
    assert_eq!(auth.model, None);
    let preamble = &auth.subagent_prompt_preamble;
    assert!(preamble.contains("> agent: codex"), "{preamble}");

    // The same harness name stays the same harness; a refused one fails closed.
    let content = doc(FRONTMATTER, "subagents", "- #review agent=grok\n");
    let auth = subagent_authorization("doc.md", &content, "#review agent=grok");
    assert_eq!(auth.agent.as_deref(), Some("grok"));
    assert_eq!(auth.agent_source, Some(DispatchSettingSource::Row));
    assert!(auth.agent_refusal.is_some(), "{auth:#?}");
}

#[test]
fn queue_marker_then_preset_then_frontmatter_choose_the_harness() {
    let queue = doc(FRONTMATTER, "subagents agent=codex", "- fix it\n");
    let auth = subagent_authorization("doc.md", &queue, "fix it");
    assert_eq!(auth.agent.as_deref(), Some("codex"));
    assert_eq!(auth.agent_source, Some(DispatchSettingSource::QueueAttr));

    let preset = doc(FRONTMATTER, "subagents", "- #review the change\n");
    let auth = subagent_authorization("doc.md", &preset, "#review the change");
    assert_eq!(auth.agent.as_deref(), Some("codex"), "{auth:#?}");
    assert_eq!(auth.agent_source, Some(DispatchSettingSource::Preset));
    assert_eq!(auth.model.as_deref(), Some("preset-model"));

    let defaults = doc(
        &format!("subagent_agent: claude\nsubagent_model: fm-model\n{FRONTMATTER}"),
        "subagents",
        "- fix it\n",
    );
    let auth = subagent_authorization("doc.md", &defaults, "fix it");
    assert_eq!(auth.agent.as_deref(), Some("claude"));
    assert_eq!(auth.agent_source, Some(DispatchSettingSource::Frontmatter));
    assert_eq!(auth.model.as_deref(), Some("fm-model"));

    let none = doc(FRONTMATTER, "subagents", "- fix it\n");
    let auth = subagent_authorization("doc.md", &none, "fix it");
    assert_eq!(auth.agent, None);
    assert!(!auth.subagent_prompt_preamble.contains("> agent:"));
}

#[test]
fn an_unknown_or_unsupported_harness_fails_closed() {
    for (name, expected) in [
        ("junie", "names no harness"),
        ("grok", "not supported for a stage yet"),
        ("opencode", "not supported for a stage yet"),
    ] {
        let content = doc(
            FRONTMATTER,
            "subagents",
            &format!("- ✅ #address |>\n  - #adversarial agent={name}\n"),
        );
        let item = format!("#adversarial agent={name}");
        let auth = subagent_authorization("doc.md", &content, &item);
        assert_eq!(auth.agent.as_deref(), Some(name));
        let refusal = auth.agent_refusal.as_deref().unwrap_or_default();
        assert!(refusal.contains(expected), "{name}: {refusal}");
        assert!(
            auth.subagent_prompt_preamble
                .contains("Stage harness refused"),
            "{name}"
        );
    }
}

#[test]
fn a_missing_harness_program_is_refused_never_replaced() {
    let content = doc(
        FRONTMATTER,
        "subagents",
        "- ✅ #address |>\n  - #adversarial agent=codex\n",
    );
    let mut auth = subagent_authorization("doc.md", &content, "#adversarial agent=codex");
    let mut probed = Vec::new();
    auth.check_agent_available(|program| {
        probed.push(program.to_string());
        Err("harness program `codex` was not found".to_string())
    });
    assert_eq!(probed, vec!["codex"]);
    assert_eq!(auth.agent.as_deref(), Some("codex"));
    let refusal = auth.agent_refusal.clone().unwrap_or_default();
    assert!(
        refusal.contains("`agent=codex` is unavailable"),
        "{refusal}"
    );
    assert!(
        auth.subagent_prompt_preamble
            .contains("Stage harness refused")
    );

    let mut installed = subagent_authorization("doc.md", &content, "#adversarial agent=codex");
    installed.check_agent_available(|_| Ok(()));
    assert_eq!(installed.agent_refusal, None);
}

#[test]
fn a_stage_setting_is_never_a_macro_argument() {
    let content = doc(
        FRONTMATTER,
        "subagents",
        "- ✅ #address |>\n  - #gh-fix https://example.test/1 agent=codex\n",
    );
    let item = "#gh-fix https://example.test/1 agent=codex";
    let auth = subagent_authorization("doc.md", &content, item);
    assert_eq!(auth.status, AuthorizationStatus::Resolved, "{auth:#?}");
    let gh_fix = auth
        .presets
        .iter()
        .find(|preset| preset.name == "#gh-fix")
        .expect("gh-fix preset");
    assert_eq!(gh_fix.calls.len(), 1, "{gh_fix:#?}");
    assert_eq!(
        gh_fix.calls[0].bind,
        vec![("url".to_string(), "https://example.test/1".to_string())]
    );
    assert_eq!(auth.agent.as_deref(), Some("codex"));
}

#[test]
fn toggling_a_stage_setting_keeps_the_work_identity() {
    use crate::queue_claim::claim_identity;
    assert_eq!(
        claim_identity("#adversarial agent=codex [#q-0123456789ab]"),
        claim_identity("#adversarial [#q-0123456789ab]")
    );
    assert_eq!(
        claim_identity("#address agent=claude model=opus |>"),
        claim_identity("#address |>")
    );
    assert_eq!(
        claim_identity("#address |>: #adversarial agent=codex"),
        claim_identity("#address |>: #adversarial")
    );
}
