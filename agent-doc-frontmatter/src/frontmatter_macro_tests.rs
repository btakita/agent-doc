//! Macro parameters in preset resolution (`specs/macros.md`).

use super::*;
use crate::macro_call::Binding;

fn resolved(yaml: &str) -> anyhow::Result<PromptPresets> {
    let (mut fm, _) = parse(&format!("---\npresets:\n{yaml}---\n")).unwrap();
    fm.prompt_presets.resolve_nested_references()?;
    Ok(fm.prompt_presets)
}

fn bound(pairs: &[(&str, &str)]) -> Vec<Binding> {
    pairs
        .iter()
        .map(|(name, value)| Binding {
            name: name.to_string(),
            value: value.to_string(),
            from_default: false,
        })
        .collect()
}

#[test]
fn deprecated_params_list_still_declares_placeholders_and_binds() {
    let presets = resolved(
        "  '#port':\n    params: [pr, to=main]\n    default: 'Cherry-pick {{pr}} onto {{to}}'\n",
    )
    .unwrap();
    assert_eq!(
        presets.get("#port").map(String::as_str),
        Some("Cherry-pick {{pr}} onto {{to}}")
    );
    let params = presets.macro_params("#port").unwrap();
    assert_eq!(
        params.iter().map(ToString::to_string).collect::<Vec<_>>(),
        vec!["pr", "to=main"]
    );
    assert_eq!(
        presets
            .instantiate("#port", &bound(&[("pr", "200"), ("to", "release-0.35")]))
            .unwrap()
            .unwrap(),
        "Cherry-pick 200 onto release-0.35"
    );
    let diagnostics = presets.diagnostics();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(diagnostics[0].contains("macros.#port.params: YAML sequences are deprecated"));
}

#[test]
fn parenthesized_params_bind_defaults_and_explicit_arguments() {
    let (mut fm, _) = parse(
        r#"---
macros:
  '#pr-template':
    params: (pr, step="")
    default: 'PR {{pr}} [{{step}}]'
  '#with-default': '#pr-template(42)'
  '#with-step': '#pr-template(42, #review)'
  '#quoted':
    params: '(note="topic: QA, #review")'
    default: 'Note [{{note}}]'
  '#with-quoted-default': '#quoted()'
---
"#,
    )
    .unwrap();
    let presets = &mut fm.prompt_presets;
    presets.resolve_nested_references().unwrap();
    assert_eq!(presets["#with-default"], "PR 42 []");
    assert_eq!(presets["#with-step"], "PR 42 [#review]");
    assert_eq!(presets["#with-quoted-default"], "Note [topic: QA, #review]");
    assert!(presets.diagnostics().is_empty());
}

#[test]
fn malformed_parenthesized_params_use_signature_diagnostics() {
    for (signature, expected) in [
        ("(pr", "must be a parenthesized signature"),
        ("(pr) trailing", "must be a parenthesized signature"),
        ("(pr, pr)", "parameter `pr` is declared twice"),
        (
            "(step=\"\", pr)",
            "required parameter `pr` follows a parameter with a default",
        ),
    ] {
        let document =
            format!("---\nmacros:\n  '#bad':\n    params: {signature}\n    default: x\n---\n");
        let (mut fm, _) = parse(&document).unwrap();
        let diagnostics = fm.prompt_presets.diagnostics();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].contains("macros.#bad.params"));
        assert!(diagnostics[0].contains(expected), "{diagnostics:?}");
        assert!(fm.prompt_presets.resolve_nested_references().is_err());
    }
}

#[test]
fn a_call_inside_a_body_passes_the_callers_argument_through() {
    let presets = resolved(concat!(
        "  '#adversarial':\n    params: [pr]\n    default: 'Make {{pr}} review-clean'\n",
        "  '#push': 'then push'\n",
        "  '#ship':\n    params: [pr]\n    default: '#adversarial({{pr}}): #push'\n",
        "  '#fixed': '#adversarial(200)'\n",
    ))
    .unwrap();
    assert_eq!(
        presets.get("#ship").map(String::as_str),
        Some("Make {{pr}} review-clean: then push")
    );
    assert_eq!(
        presets
            .instantiate("#ship", &bound(&[("pr", "#42")]))
            .unwrap()
            .unwrap(),
        "Make #42 review-clean: then push"
    );
    assert_eq!(
        presets.get("#fixed").map(String::as_str),
        Some("Make 200 review-clean")
    );
}

#[test]
fn trailing_word_and_defaults_bind_inside_bodies() {
    let presets = resolved(concat!(
        "  '#gh-fix':\n    params: [url, close=yes]\n    default: 'fix {{url}} (close: {{close}})'\n",
        "  '#batch': 'run #gh-fix https://x/issues/1: now'\n",
    ))
    .unwrap();
    assert_eq!(
        presets.get("#batch").map(String::as_str),
        Some("run fix https://x/issues/1 (close: yes) now")
    );
}

#[test]
fn bodies_without_params_keep_braces_literal() {
    let presets = resolved("  '#plain': 'keep {{x}} and \\{{y}} as written'\n").unwrap();
    assert_eq!(
        presets.get("#plain").map(String::as_str),
        Some("keep {{x}} and \\{{y}} as written")
    );
}

#[test]
fn escaped_braces_survive_display_and_instantiate_in_param_macros() {
    let presets =
        resolved("  '#lit':\n    params: [a]\n    default: 'set \\{{literal}} to {{a}}'\n")
            .unwrap();
    assert_eq!(
        presets.get("#lit").map(String::as_str),
        Some("set \\{{literal}} to {{a}}")
    );
    assert_eq!(
        presets
            .instantiate("#lit", &bound(&[("a", "{{a}}")]))
            .unwrap()
            .unwrap(),
        "set {{literal}} to {{a}}"
    );
}

#[test]
fn macro_errors_in_bodies_fail_closed() {
    let cases = [
        (
            "  '#bad':\n    params: [a]\n    default: 'use {{b}}'\n",
            "undeclared placeholder `{{b}}`",
        ),
        (
            "  '#port':\n    params: [pr]\n    default: '{{pr}}'\n  '#caller': 'run #port'\n",
            "is missing required argument `pr`",
        ),
        (
            "  '#plain': x\n  '#caller': '#plain(1)'\n",
            "takes no arguments",
        ),
        (
            "  '#port':\n    params: [pr]\n    default: '{{pr}}'\n  '#caller': '#port(1, 2)'\n",
            "takes at most 1 positional argument(s), 2 given",
        ),
        (
            "  '#port':\n    params: [pr]\n    default: '{{pr}}'\n  '#caller': 'Use {{#port}}'\n",
            "call it as `#port(...)`",
        ),
        (
            "  '#bad':\n    params: [to=main, pr]\n    default: x\n",
            "required parameter `pr` follows a parameter with a default",
        ),
        (
            "  '#port':\n    params: [pr]\n    default: '{{pr}}'\n  '#caller':\n    params: [a]\n    default: '#port({{b}})'\n",
            "undeclared placeholder `{{b}}`",
        ),
    ];
    for (yaml, expected) in cases {
        let err = resolved(yaml).unwrap_err();
        assert!(err.to_string().contains(expected), "{yaml}: {err:#}");
    }
}

#[test]
fn malformed_params_draw_a_diagnostic_not_an_ignored_field_warning() {
    let (fm, _) =
        parse("---\npresets:\n  '#bad':\n    params: oops\n    default: x\n---\n").unwrap();
    let diagnostics = fm.prompt_presets.diagnostics();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert!(
        diagnostics[0].contains("macros.#bad.params"),
        "{diagnostics:?}"
    );
    assert!(fm.prompt_presets.params("#bad").is_err());
}

#[test]
fn inline_signature_defines_a_parameterized_macro_without_interpolation() {
    let mut presets = PromptPresets::default();
    presets
        .define_inline_with_params(
            "#port",
            "pr, to=main",
            "Cherry-pick {{pr}} onto {{to}}: #other",
        )
        .unwrap();
    assert_eq!(
        presets.get("#port").map(String::as_str),
        Some("Cherry-pick {{pr}} onto {{to}}: #other")
    );
    assert_eq!(
        presets
            .macro_params("#port")
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec!["pr", "to=main"]
    );
    assert!(presets.diagnostics().is_empty());
    assert!(
        presets
            .define_inline_with_params("#bad", "pr", "use {{nope}}")
            .is_err()
    );
    assert!(!presets.contains_key("#bad"));
    assert!(
        presets
            .define_inline_with_params("#bad", "pr pr", "x")
            .is_err()
    );
}

#[test]
fn macro_shape_reports_trailing_word_binding() {
    let presets = resolved(concat!(
        "  '#one':\n    params: [a, b=x]\n    default: '{{a}}{{b}}'\n",
        "  '#two':\n    params: [a, b]\n    default: '{{a}}{{b}}'\n",
        "  '#none': x\n",
    ))
    .unwrap();
    assert!(presets.macro_shape("#one").unwrap().binds_trailing_word);
    assert!(!presets.macro_shape("#two").unwrap().binds_trailing_word);
    assert!(!presets.macro_shape("#none").unwrap().binds_trailing_word);
    assert!(presets.macro_shape("#missing").is_none());
}
