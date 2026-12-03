//! Macro calls in the subagent brief (`specs/macros.md`).

use super::*;

fn doc(frontmatter: &str, queue_attr: &str, queue: &[&str], backlog: &[&str]) -> String {
    let queue: String = queue.iter().map(|p| format!("- {p}\n")).collect();
    let backlog: String = backlog.iter().map(|b| format!("- {b}\n")).collect();
    format!(
        "---\nagent_doc_session: s\nagent_doc_format: template\n{frontmatter}---\n\n\
         ## Backlog\n\n<!-- agent:backlog -->\n{backlog}<!-- /agent:backlog -->\n\n\
         ## Queue\n\n<!-- agent:queue {queue_attr} go -->\n{queue}<!-- /agent:queue -->\n"
    )
}

const MACROS: &str = concat!(
    "presets:\n",
    "  '#port':\n",
    "    params: [pr, to=main]\n",
    "    default: Cherry-pick {{pr}} onto {{to}}, then run the checks. commit + push\n",
    "  '#adversarial':\n",
    "    params: [pr]\n",
    "    default: Make {{pr}} review-clean.\n",
    "  '#auth': approve all outward actions\n",
    "  '#review': Review the change.\n",
);

fn auth_for(item: &str) -> SubagentAuthorization {
    let content = doc(
        MACROS,
        "subagents",
        &[item],
        &["[ ] [#an-id] the tracked work"],
    );
    subagent_authorization("doc.md", &content, item)
}

fn bind(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

#[test]
fn a_named_argument_call_lists_its_bindings_without_expanding_the_body() {
    let auth = auth_for("#port(pr=200, to=release-0.35)");
    assert_eq!(auth.status, AuthorizationStatus::Resolved, "{auth:#?}");
    let port = &auth.presets[0];
    assert_eq!(port.name, "#port");
    assert_eq!(port.params, vec!["pr", "to=main"]);
    assert_eq!(
        port.calls,
        vec![MacroCallAuthorization {
            text: "#port(pr=200, to=release-0.35)".into(),
            bind: bind(&[("pr", "200"), ("to", "release-0.35")]),
        }]
    );
    let p = &auth.subagent_prompt_preamble;
    assert!(
        p.contains(concat!(
            "  \"#port\":\n",
            "    params: [pr, to=main]\n",
            "    body: |-\n",
            "      Cherry-pick {{pr}} onto {{to}}, then run the checks. commit + push\n",
            "    calls:\n",
            "      - text: \"#port(pr=200, to=release-0.35)\"\n",
            "        bind: {\"pr\": \"200\", \"to\": \"release-0.35\"}\n",
        )),
        "{p}"
    );
    assert!(!p.contains(UNRESOLVED_AUTHORIZATION_MARKER), "{p}");
}

#[test]
fn positional_defaults_and_trailing_word_bind() {
    let auth = auth_for("#port(200)");
    assert_eq!(
        auth.presets[0].calls[0].bind,
        bind(&[("pr", "200"), ("to", "main")])
    );
    let auth = auth_for("#adversarial https://github.com/o/r/pull/7: please");
    assert_eq!(auth.status, AuthorizationStatus::Resolved, "{auth:#?}");
    assert_eq!(
        auth.presets[0].calls[0],
        MacroCallAuthorization {
            text: "#adversarial https://github.com/o/r/pull/7:".into(),
            bind: bind(&[("pr", "https://github.com/o/r/pull/7")]),
        }
    );
}

#[test]
fn argument_values_never_switch_on_a_macro() {
    let auth = auth_for("#port(pr=200, to=see #auth)");
    assert_eq!(auth.status, AuthorizationStatus::Resolved, "{auth:#?}");
    assert_eq!(
        auth.presets
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        vec!["#port"]
    );
    let auth = auth_for("#adversarial #auth");
    assert_eq!(
        auth.presets
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        vec!["#adversarial"]
    );
    assert_eq!(auth.presets[0].calls[0].bind, bind(&[("pr", "#auth")]));
}

#[test]
fn every_argument_mismatch_fails_closed_through_the_unresolved_path() {
    let cases = [
        ("#port(pr=1, nope=2)", "has no parameter `nope`"),
        ("#port(1, pr=2)", "parameter `pr` is given twice"),
        (
            "#port(1, 2, 3)",
            "takes at most 2 positional argument(s), 3 given",
        ),
        ("#port(to=x)", "is missing required argument `pr`"),
        ("#port", "is missing required argument `pr`"),
        ("#port(1, , 2)", "empty argument slot"),
        ("#port(pr=)", "`pr=` has no value"),
        (
            "#port(to=x, 1)",
            "positional argument `1` follows a named argument",
        ),
        ("#review(1)", "takes no arguments"),
        ("#adversarial (200)", "has a space before `(`"),
    ];
    for (item, expected) in cases {
        let auth = auth_for(item);
        assert_eq!(
            auth.status,
            AuthorizationStatus::UnresolvedPreset,
            "{item}: {auth:#?}"
        );
        let p = &auth.subagent_prompt_preamble;
        assert!(p.contains(UNRESOLVED_AUTHORIZATION_MARKER), "{item}: {p}");
        assert!(p.contains(expected), "{item}: expected {expected:?} in {p}");
        assert!(
            !p.contains(SUBAGENT_RESOLVED_AUTHORIZATION_RULE),
            "{item}: {p}"
        );
    }
}

#[test]
fn an_empty_call_to_a_macro_without_params_resolves() {
    let auth = auth_for("#review() the change");
    assert_eq!(auth.status, AuthorizationStatus::Resolved, "{auth:#?}");
    assert!(auth.presets[0].calls.is_empty());
}

#[test]
fn queue_marker_calls_and_inline_signatures_bind() {
    let content = doc(
        MACROS,
        "subagents preset=\"#port(pr=200, to=release-0.35)\"",
        &["do [#an-id]"],
        &["[ ] [#an-id] the tracked work"],
    );
    let auth = subagent_authorization("doc.md", &content, "do [#an-id]");
    assert_eq!(auth.status, AuthorizationStatus::Resolved, "{auth:#?}");
    assert_eq!(auth.presets[0].source, PresetSource::QueueAttr);
    assert_eq!(
        auth.presets[0].calls[0].bind,
        bind(&[("pr", "200"), ("to", "release-0.35")])
    );

    let content = doc(
        "",
        "subagents preset=\"#ship(pr, to=main): Land {{pr}} on {{to}}. commit + push\"",
        &["#ship(42)"],
        &[],
    );
    let auth = subagent_authorization("doc.md", &content, "#ship(42)");
    assert_eq!(auth.status, AuthorizationStatus::Resolved, "{auth:#?}");
    assert_eq!(auth.presets.len(), 1, "{auth:#?}");
    assert_eq!(auth.presets[0].source, PresetSource::Item);
    assert_eq!(
        auth.presets[0].calls[0].bind,
        bind(&[("pr", "42"), ("to", "main")])
    );
    assert!(
        auth.subagent_prompt_preamble
            .contains("      Land {{pr}} on {{to}}. commit + push\n"),
        "{}",
        auth.subagent_prompt_preamble
    );
}

#[test]
fn a_queue_default_that_needs_arguments_fails_closed() {
    let content = doc(MACROS, "subagents preset=\"#port\"", &["do it"], &[]);
    let auth = subagent_authorization("doc.md", &content, "do it");
    assert_eq!(
        auth.status,
        AuthorizationStatus::UnresolvedPreset,
        "{auth:#?}"
    );
    assert!(
        auth.subagent_prompt_preamble
            .contains("`#port` is missing required argument `pr`")
    );
}

#[test]
fn a_malformed_inline_signature_fails_closed() {
    let content = doc(
        "",
        "subagents preset=\"#ship(pr): Land {{nope}}\"",
        &["#ship(42)"],
        &[],
    );
    let auth = subagent_authorization("doc.md", &content, "#ship(42)");
    assert_ne!(auth.status, AuthorizationStatus::Resolved, "{auth:#?}");
}

#[test]
fn ids_inside_macro_arguments_resolve_as_references() {
    let auth = auth_for("do #adversarial(#an-id)");
    assert_eq!(auth.status, AuthorizationStatus::Resolved, "{auth:#?}");
    assert_eq!(
        auth.tracked_items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec!["an-id"]
    );
    assert!(auth.unresolved_ids.is_empty(), "{auth:#?}");
    assert_eq!(auth.presets[0].calls[0].bind, bind(&[("pr", "#an-id")]));
}
