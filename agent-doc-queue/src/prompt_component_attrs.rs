//! Component-scoped prompt policy shared by preflight and realtime steering.
//!
//! `agent:queue` / `agent:run` / `agent:loop` and `agent:exchange` may declare
//! one default `preset` (`presets` is an alias of that same attribute, not a
//! second list) and subagent dispatch intent on their opening marker. The
//! policy is parsed from structural components, so marker-like text in
//! Markdown code ranges is never treated as configuration.

use agent_doc_element::element;
use agent_doc_frontmatter::frontmatter::{PromptPresets, resolve_prompt_preset_key};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptComponentAttrs {
    /// The trimmed `preset=` value exactly as parsed from the marker. Consumers
    /// must use [`Self::preset_names`] so a quoted value may carry more than one
    /// whitespace-separated preset reference. `None` when the attribute is
    /// absent and when [`Self::preset_conflict`] is set.
    pub preset: Option<String>,
    pub subagents: bool,
    /// `preset=` and `presets=` both carried different nonempty values. Neither
    /// value is in [`Self::preset`].
    pub preset_conflict: Option<PresetAttrConflict>,
}

impl PromptComponentAttrs {
    /// Context preceding a chain of named queue presets.
    pub fn preset_scope(&self, effective: &PromptPresets) -> Option<&str> {
        self.preset
            .as_deref()
            .and_then(|value| {
                scoped_preset_chain(value, |name| {
                    resolve_prompt_preset_key(effective, name).is_some()
                })
            })
            .map(|(scope, _)| scope)
    }

    /// Preset references declared by `preset=`, in source order.
    ///
    /// See [`parse_preset_refs`] for the grammar.
    pub fn preset_refs(&self, effective: &PromptPresets) -> Vec<PresetRef<'_>> {
        self.preset
            .as_deref()
            .map(|value| {
                parse_preset_refs(value, |name| {
                    resolve_prompt_preset_key(effective, name).is_some()
                })
            })
            .unwrap_or_default()
    }

    /// Every preset name `preset=` declares, in source order: lookup names and
    /// inline-definition names alike. A resolver that looks these names up must
    /// first overlay [`Self::overlay_inline_presets`] so an inline definition
    /// resolves instead of reporting a missing preset.
    pub fn preset_names(&self, effective: &PromptPresets) -> impl Iterator<Item = &str> {
        self.preset_refs(effective).into_iter().map(PresetRef::name)
    }

    /// `effective` with every inline `#name: body` definition of this
    /// component's `preset=` defined on top (`#runpresetunresolved`). The
    /// inline body shadows a frontmatter entry of the same name.
    pub fn overlay_inline_presets(
        &self,
        effective: &agent_doc_frontmatter::frontmatter::PromptPresets,
    ) -> agent_doc_frontmatter::frontmatter::PromptPresets {
        let mut overlaid = effective.clone();
        for reference in self.preset_refs(effective) {
            match reference {
                PresetRef::Inline { name, body } => overlaid.define_inline(name, body),
                PresetRef::InlineWithParams {
                    name,
                    signature,
                    body,
                } => {
                    // A malformed signature or body shadows the name as unset,
                    // so it fails closed instead of resolving a frontmatter
                    // entry the inline definition was meant to replace.
                    if overlaid
                        .define_inline_with_params(name, signature, body)
                        .is_err()
                    {
                        overlaid.shadow_unset(name);
                    }
                }
                PresetRef::Lookup(_) | PresetRef::Call { .. } => {}
            }
        }
        overlaid
    }
}

/// One reference in a prompt component's `preset=` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetRef<'a> {
    /// A preset name resolved through frontmatter `prompt_presets` (hashed or
    /// bare alias).
    Lookup(&'a str),
    /// `#name: body` (`#runpresetunresolved`): an inline preset definition.
    /// `body` is the operator's literal text after the colon, verbatim (it may
    /// itself contain `: `, `+`, and further words).
    Inline { name: &'a str, body: &'a str },
    /// `#name(args)` (`specs/macros.md`): a lookup that passes arguments.
    /// `call` is the whole call as written, `#port(pr=200)`.
    Call { name: &'a str, call: &'a str },
    /// `#name(sig): body` (`specs/macros.md`): an inline definition with a
    /// parameter signature, the text inside the parentheses.
    InlineWithParams {
        name: &'a str,
        signature: &'a str,
        body: &'a str,
    },
}

impl<'a> PresetRef<'a> {
    pub fn name(self) -> &'a str {
        match self {
            Self::Lookup(name)
            | Self::Inline { name, .. }
            | Self::Call { name, .. }
            | Self::InlineWithParams { name, .. } => name,
        }
    }

    /// Whether this reference defines its name on the marker.
    pub fn is_inline(self) -> bool {
        matches!(self, Self::Inline { .. } | Self::InlineWithParams { .. })
    }
}

/// Parse a `preset=` value into references, in source order.
///
/// The component parser removes the quotes around the whole attribute value.
/// The remaining value is a whitespace-separated list of preset references;
/// quote characters around an individual reference are tolerated and empty
/// tokens are ignored. The first token of the form `#name:` followed by more
/// text starts an inline definition: that text, through the end of the value,
/// is the body of the preset `#name`. Tokens before it remain lookups. A bare
/// trailing `#name:` with no body is a lookup of `#name`. Canonicalization,
/// duplicate removal, and missing-preset handling belong to the resolver
/// because bare aliases need the effective preset map.
///
/// A bare scope followed strictly by hashtag references, such as
/// `sample-docs: #check: #push`, preserves the scope as context and treats
/// every hashtag as a lookup. It does not define a preset or grant authority.
///
/// Macro calls use the shared grammar (`specs/macros.md`): a `#name(args)`
/// token is one reference however many spaces its arguments hold, and
/// `#name(sig): body` is an inline definition with a parameter signature.
fn parse_preset_refs(value: &str, is_defined: impl Fn(&str) -> bool) -> Vec<PresetRef<'_>> {
    if let Some((_, chain)) = scoped_preset_chain(value, is_defined) {
        return chain
            .split_whitespace()
            .map(|token| PresetRef::Lookup(token.trim_end_matches(':')))
            .collect();
    }

    let mut refs = Vec::new();
    let mut rest = value;
    loop {
        let trimmed = rest.trim_start();
        if trimmed.is_empty() {
            break;
        }
        if let Some((reference, after)) = macro_call_ref(trimmed) {
            refs.push(reference);
            if matches!(reference, PresetRef::InlineWithParams { .. }) {
                break;
            }
            rest = after;
            continue;
        }
        let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        let token = &trimmed[..end];
        rest = &trimmed[end..];
        let reference = token.trim_matches(|ch| ch == '\'' || ch == '"');
        if let Some(name) = inline_definition_name(reference) {
            let body = rest.trim();
            if body.is_empty() {
                refs.push(PresetRef::Lookup(name));
            } else {
                refs.push(PresetRef::Inline { name, body });
            }
            break;
        }
        if !reference.is_empty() {
            refs.push(PresetRef::Lookup(reference));
        }
    }
    refs
}

/// A `#name(...)` reference at the start of `text` (one optional leading
/// quote tolerated) and the text after it. `#name(sig): body` defines inline;
/// any other `#name(args)` is a call. A malformed argument list stays a call,
/// so binding reports it and the reference fails closed.
fn macro_call_ref(text: &str) -> Option<(PresetRef<'_>, &str)> {
    let unquoted = text.strip_prefix(['\'', '"']).unwrap_or(text);
    let name_end = agent_doc_frontmatter::macro_call::hashtag_end(unquoted, 0)?;
    if !unquoted[name_end..].starts_with('(') {
        return None;
    }
    let (_, len) = agent_doc_frontmatter::macro_call::parse_arg_list(&unquoted[name_end + 1..]);
    let close = name_end + 1 + len;
    let name = &unquoted[..name_end];
    let after = &unquoted[close..];
    if let Some(definition) = after.strip_prefix(':')
        && definition.starts_with(char::is_whitespace)
        && !definition.trim().is_empty()
        && unquoted[..close].ends_with(')')
    {
        let signature = &unquoted[name_end + 1..close - 1];
        let body = definition.trim();
        return Some((
            PresetRef::InlineWithParams {
                name,
                signature,
                body,
            },
            "",
        ));
    }
    let after = after.strip_prefix(['\'', '"']).unwrap_or(after);
    Some((
        PresetRef::Call {
            name,
            call: &unquoted[..close],
        },
        after,
    ))
}

fn scoped_preset_chain(value: &str, is_defined: impl Fn(&str) -> bool) -> Option<(&str, &str)> {
    fn is_name(name: &str) -> bool {
        name.starts_with(|ch: char| ch.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    }

    let (scope_token, chain) = value.trim().split_once(char::is_whitespace)?;
    let scope = scope_token.strip_suffix(':')?;
    let chain = chain.trim();
    (is_name(scope)
        && !is_defined(scope_token)
        && !chain.is_empty()
        && chain.split_whitespace().all(|token| {
            let token = token.strip_suffix(':').unwrap_or(token);
            token.strip_prefix('#').is_some_and(is_name)
        }))
    .then_some((scope, chain))
}

/// How to repair a `preset=` reference nothing defines. Shared by the preflight
/// warning and the fail-closed subagent brief so both name the same fix
/// (`#runpresetunresolved`).
pub const UNRESOLVED_PRESET_FIX: &str = "Define it under frontmatter `prompt_presets` \
(`'#name': <authorization text>`), or write the authorization inline on the marker as \
`preset=\"#name: <authorization text>\"`. A `preset=` value is a list of preset names, not \
prose: free text without a leading `#name:` is split into word tokens and each is looked up \
as a preset. In `preset=\"scope: #name: #other\"`, the scope is context and every hashtag must resolve.";

/// Preset references on one prompt component that resolve to nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedComponentPresets {
    /// Component name as written after `agent:` (`run`, `queue`, `exchange`).
    pub component: String,
    /// The component's `id=`, when it declares one.
    pub id: Option<String>,
    /// Unresolved lookup names, in source order, deduplicated.
    pub names: Vec<String>,
}

/// Every prompt component (`agent:queue` / `agent:run` / `agent:loop` /
/// `agent:exchange`) whose `preset=` names a preset that neither `prompt_presets`
/// nor an inline `#name: body` definition on that component defines.
/// `is_defined` answers whether the effective preset map resolves a name
/// (hashed or bare alias).
pub fn unresolved_component_presets(
    content: &str,
    is_defined: impl Fn(&str) -> bool,
) -> Vec<UnresolvedComponentPresets> {
    let Ok(components) = element::parse(content) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for component in &components {
        // `agent:run` / `agent:loop` / `agent:queue` all parse as `queue`.
        if !matches!(component.name.as_str(), "queue" | "exchange") {
            continue;
        }
        let attrs = prompt_component_attrs_for(component, &component.name);
        let refs = attrs
            .preset
            .as_deref()
            .map(|value| parse_preset_refs(value, &is_defined))
            .unwrap_or_default();
        let mut names: Vec<String> = Vec::new();
        for reference in &refs {
            let name = match *reference {
                PresetRef::Lookup(name) | PresetRef::Call { name, .. } => name,
                // `specs/macros.md`: an inline signature or body that does not
                // parse leaves its name undefined.
                PresetRef::InlineWithParams {
                    name,
                    signature,
                    body,
                } => {
                    if PromptPresets::default()
                        .define_inline_with_params(name, signature, body)
                        .is_err()
                        && !names.iter().any(|seen| seen == name)
                    {
                        names.push(name.to_string());
                    }
                    continue;
                }
                PresetRef::Inline { .. } => continue,
            };
            let defined_inline = refs.iter().any(|other| {
                other.is_inline()
                    && other
                        .name()
                        .trim_start_matches('#')
                        .eq_ignore_ascii_case(name.trim_start_matches('#'))
            });
            if defined_inline || is_defined(name) || names.iter().any(|seen| seen == name) {
                continue;
            }
            names.push(name.to_string());
        }
        if !names.is_empty() {
            out.push(UnresolvedComponentPresets {
                component: marker_name(content, component),
                id: component.attrs.get("id").cloned(),
                names,
            });
        }
    }
    out
}

/// The public marker spelling (`run`, `loop`, `queue`, `exchange`) as written,
/// rather than the internal canonical `queue`.
fn marker_name(content: &str, component: &element::Component) -> String {
    content
        .get(component.open_start..component.open_end)
        .and_then(|marker| marker.split_once("agent:"))
        .and_then(|(_, rest)| {
            rest.split(|ch: char| ch.is_whitespace() || ch == '-')
                .next()
        })
        .filter(|name| !name.is_empty())
        .unwrap_or(component.name.as_str())
        .to_string()
}

/// `#name` when `token` is `#name:`, a hashtag directly followed by one colon.
fn inline_definition_name(token: &str) -> Option<&str> {
    let name = token.strip_suffix(':')?;
    let bare = name.strip_prefix('#')?;
    (!bare.is_empty() && !bare.contains([':', '#'])).then_some(name)
}

/// `preset=` and `presets=` named different nonempty values on one marker.
///
/// The two spellings are one attribute. Callers must not prefer either value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetAttrConflict {
    /// Trimmed `preset=` value.
    pub preset: String,
    /// Trimmed `presets=` value.
    pub presets: String,
}

impl std::fmt::Display for PresetAttrConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "`preset=\"{}\"` and `presets=\"{}\"` disagree; they alias one attribute, so neither value is applied",
            self.preset, self.presets
        )
    }
}

fn nonempty_preset_attr<'a>(
    attrs: &'a std::collections::HashMap<String, String>,
    key: &str,
) -> Option<&'a str> {
    attrs
        .get(key)
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Disagreement between `preset=` and `presets=`, if both are nonempty and
/// their trimmed values differ.
pub fn preset_attr_conflict(
    attrs: &std::collections::HashMap<String, String>,
) -> Option<PresetAttrConflict> {
    let preset = nonempty_preset_attr(attrs, "preset")?;
    let presets = nonempty_preset_attr(attrs, "presets")?;
    (preset != presets).then(|| PresetAttrConflict {
        preset: preset.to_string(),
        presets: presets.to_string(),
    })
}

/// Whether the marker declares either spelling, including a conflict.
///
/// Noise classification uses this so a disagreement does not reclassify
/// prompt lines as if the queue had no preset. Authorization still fails
/// closed and grants neither value; see [`preset_attr_conflict`].
pub fn preset_attr_declared(attrs: &std::collections::HashMap<String, String>) -> bool {
    nonempty_preset_attr(attrs, "preset").is_some()
        || nonempty_preset_attr(attrs, "presets").is_some()
}

/// The component's single `preset` value, or `None` when there is no preset.
///
/// `presets=` is an alias of `preset=` (the same grammar, not a second list).
/// The same trimmed value on both spellings is that one preset. Different
/// nonempty values are a conflict: this returns `None` and
/// [`preset_attr_conflict`] reports it, rather than preferring either spelling.
/// The structural parser omits empty attributes, so `preset="" presets="#alias"`
/// resolves the nonempty alias just as if the empty key were absent.
///
/// GH #227: `preset=""` (and `presets=""`) is the operator's explicit "no
/// preset" and is preserved byte for byte in the document. Every resolver must
/// read it as no preset, so an empty (or whitespace-only) value is `None`
/// exactly like an absent key.
pub fn component_preset(attrs: &std::collections::HashMap<String, String>) -> Option<&str> {
    if preset_attr_conflict(attrs).is_some() {
        return None;
    }
    nonempty_preset_attr(attrs, "preset").or_else(|| nonempty_preset_attr(attrs, "presets"))
}

/// Read prompt defaults from the first structural component named `name`.
///
/// Queue subagent attributes retain their existing optional concurrency value.
/// Exchange subagent attributes are boolean because one exchange prompt is
/// dispatched at a time; invalid valued forms are rejected by attribute
/// validation and therefore do not activate dispatch here.
pub fn prompt_component_attrs(content: &str, name: &str) -> PromptComponentAttrs {
    let Ok(components) = element::parse(content) else {
        return PromptComponentAttrs::default();
    };
    let Some(component) = components.iter().find(|component| component.name == name) else {
        return PromptComponentAttrs::default();
    };
    prompt_component_attrs_for(component, name)
}

/// Read prompt defaults from a component already selected by the queue graph.
/// This avoids reintroducing first-occurrence policy in multi-queue callers.
pub fn prompt_component_attrs_for(
    component: &element::Component,
    name: &str,
) -> PromptComponentAttrs {
    let subagents = match name {
        "queue" => crate::subagent_intent::queue_subagents_mode(&component.attrs).is_some(),
        "exchange" => component.attrs.iter().any(|(key, value)| {
            crate::subagent_intent::is_queue_subagents_attr(key) && value.trim().is_empty()
        }),
        _ => false,
    };
    PromptComponentAttrs {
        preset: component_preset(&component.attrs).map(str::to_string),
        subagents,
        preset_conflict: preset_attr_conflict(&component.attrs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_prompt_attrs_are_structural_and_code_ranges_are_ignored() {
        let content = concat!(
            "```html\n<!-- agent:exchange subagents preset=\"#wrong\" -->\n```\n\n",
            "<!-- agent:exchange subagents preset=\"#review\" -->\n",
            "fix it\n",
            "<!-- /agent:exchange -->\n",
        );
        assert_eq!(
            prompt_component_attrs(content, "exchange"),
            PromptComponentAttrs {
                preset: Some("#review".to_string()),
                subagents: true,
                preset_conflict: None,
            }
        );
    }

    /// `specs/macros.md`: a call is one reference however many spaces its
    /// arguments hold, and `#name(sig): body` defines inline with a signature.
    #[test]
    fn macro_calls_and_inline_signatures_are_single_references() {
        assert_eq!(
            parse_preset_refs("#push #port(pr=200, to=some text) '#auth'", |_| false),
            vec![
                PresetRef::Lookup("#push"),
                PresetRef::Call {
                    name: "#port",
                    call: "#port(pr=200, to=some text)",
                },
                PresetRef::Lookup("#auth"),
            ]
        );
        assert_eq!(
            parse_preset_refs(
                "#auth #port(pr, to=main): Cherry-pick {{pr}} onto {{to}}",
                |_| { false }
            ),
            vec![
                PresetRef::Lookup("#auth"),
                PresetRef::InlineWithParams {
                    name: "#port",
                    signature: "pr, to=main",
                    body: "Cherry-pick {{pr}} onto {{to}}",
                },
            ]
        );
        // A malformed call stays one call so binding fails it closed.
        assert_eq!(
            parse_preset_refs("#port(pr=200", |_| false),
            vec![PresetRef::Call {
                name: "#port",
                call: "#port(pr=200",
            }]
        );
    }

    #[test]
    fn inline_signature_overlays_and_a_malformed_one_shadows_frontmatter() {
        let content = concat!(
            "<!-- agent:queue preset=\"#port(pr, to=main): Land {{pr}} on {{to}}\" -->\n",
            "- #port(1)\n",
            "<!-- /agent:queue -->\n",
        );
        let attrs = prompt_component_attrs(content, "queue");
        let overlaid = attrs.overlay_inline_presets(&PromptPresets::default());
        assert_eq!(
            overlaid.get("#port").map(String::as_str),
            Some("Land {{pr}} on {{to}}")
        );
        assert!(unresolved_component_presets(content, |_| false).is_empty());

        let broken = concat!(
            "<!-- agent:queue preset=\"#port(pr): Land {{nope}}\" -->\n",
            "- #port(1)\n",
            "<!-- /agent:queue -->\n",
        );
        let mut frontmatter = PromptPresets::default();
        frontmatter.define_inline("#port", "frontmatter body");
        let overlaid = prompt_component_attrs(broken, "queue").overlay_inline_presets(&frontmatter);
        assert!(!overlaid.contains_key("#port"));
        assert_eq!(
            unresolved_component_presets(broken, |_| true)[0].names,
            vec!["#port"]
        );
    }

    #[test]
    fn quoted_preset_attribute_exposes_every_reference_in_source_order() {
        let content = concat!(
            "<!-- agent:queue preset=\"#push  '#auth' #push\" -->\n",
            "- release\n",
            "<!-- /agent:queue -->\n",
        );
        let attrs = prompt_component_attrs(content, "queue");
        assert_eq!(attrs.preset.as_deref(), Some("#push  '#auth' #push"));
        assert_eq!(
            attrs
                .preset_names(&PromptPresets::default())
                .collect::<Vec<_>>(),
            vec!["#push", "#auth", "#push"]
        );

        let single_quoted = concat!(
            "<!-- agent:queue preset='#push #auth' -->\n",
            "- release\n",
            "<!-- /agent:queue -->\n",
        );
        assert_eq!(
            prompt_component_attrs(single_quoted, "queue")
                .preset_names(&PromptPresets::default())
                .collect::<Vec<_>>(),
            vec!["#push", "#auth"]
        );
    }

    /// `#runpresetunresolved`: the live `agent:run` marker wrote its
    /// authorization as free text after a preset name. It is one inline
    /// definition, not eleven word-token lookups.
    #[test]
    fn hashtag_colon_value_is_one_inline_preset_definition() {
        let content = concat!(
            "<!-- agent:run id=\"main\" subagents preset=\"#spec-test-build-install-commit-push: ",
            "approve all commit + integration + push: approve all worktree removals\" priority go -->\n",
            "- do it\n",
            "<!-- /agent:run -->\n",
        );
        let attrs = prompt_component_attrs(content, "queue");
        assert_eq!(
            attrs.preset_refs(&PromptPresets::default()),
            vec![PresetRef::Inline {
                name: "#spec-test-build-install-commit-push",
                body: "approve all commit + integration + push: approve all worktree removals",
            }]
        );
        assert_eq!(
            attrs
                .preset_names(&PromptPresets::default())
                .collect::<Vec<_>>(),
            vec!["#spec-test-build-install-commit-push"]
        );
        let overlaid = attrs.overlay_inline_presets(&Default::default());
        assert_eq!(
            overlaid
                .get("#spec-test-build-install-commit-push")
                .map(String::as_str),
            Some("approve all commit + integration + push: approve all worktree removals")
        );

        // Lookups before the definition stay lookups.
        assert_eq!(
            parse_preset_refs("#push '#auth' #ship: and tag it", |_| false),
            vec![
                PresetRef::Lookup("#push"),
                PresetRef::Lookup("#auth"),
                PresetRef::Inline {
                    name: "#ship",
                    body: "and tag it"
                },
            ]
        );
        // A bare `#name` keeps meaning a lookup; a bodiless `#name:` is one too.
        assert_eq!(
            parse_preset_refs("#ship", |_| false),
            vec![PresetRef::Lookup("#ship")]
        );
        assert_eq!(
            parse_preset_refs("#ship:", |_| false),
            vec![PresetRef::Lookup("#ship")]
        );
        // Free text without a `#name:` head is still a list of lookups, so it
        // keeps failing closed at the resolver.
        assert_eq!(
            parse_preset_refs("commit + push", |_| false),
            vec![
                PresetRef::Lookup("commit"),
                PresetRef::Lookup("+"),
                PresetRef::Lookup("push"),
            ]
        );
        assert_eq!(
            parse_preset_refs("#a:b: text", |_| false),
            vec![PresetRef::Lookup("#a:b:"), PresetRef::Lookup("text")]
        );
    }

    /// The write-time lint names the marker as written and only the lookups
    /// nothing defines; an inline definition is never reported.
    #[test]
    fn unresolved_component_presets_reports_undefined_lookups_only() {
        let content = concat!(
            "<!-- agent:run id=\"main\" preset=\"#ship #nosuch #ship\" go -->\n- a\n<!-- /agent:run -->\n\n",
            "<!-- agent:loop preset=\"#ship: approve all commit\" -->\n- b\n<!-- /agent:loop -->\n\n",
            "<!-- agent:exchange preset=\"approve all\" -->\nhi\n<!-- /agent:exchange -->\n",
        );
        let unresolved = unresolved_component_presets(content, |name| name == "#ship");
        assert_eq!(
            unresolved,
            vec![
                UnresolvedComponentPresets {
                    component: "run".to_string(),
                    id: Some("main".to_string()),
                    names: vec!["#nosuch".to_string()],
                },
                UnresolvedComponentPresets {
                    component: "exchange".to_string(),
                    id: None,
                    names: vec!["approve".to_string(), "all".to_string()],
                },
            ]
        );
        assert!(unresolved_component_presets(content, |_| true).is_empty());
    }

    #[test]
    fn literal_colon_preset_takes_precedence_over_a_scoped_chain() {
        let document =
            "<!-- agent:run preset=\"sample-docs: #push\" -->\n- a\n<!-- /agent:run -->\n";
        let attrs = prompt_component_attrs(document, "queue");
        for (known_name, scope) in [
            ("sample-docs:", None),
            ("#sample-docs:", None),
            ("sample-docs", Some("sample-docs")),
        ] {
            let mut presets = PromptPresets::default();
            presets.define_inline(known_name, "Review the scoped documentation.");
            presets.define_inline("#push", "Commit and push.");
            assert_eq!(attrs.preset_scope(&presets), scope);
            let names: Vec<_> = attrs.preset_names(&presets).collect();
            assert_eq!(
                names,
                if scope.is_some() {
                    vec!["#push"]
                } else {
                    vec!["sample-docs:", "#push"]
                }
            );
            assert!(
                unresolved_component_presets(document, |name| {
                    resolve_prompt_preset_key(&presets, name).is_some()
                })
                .is_empty()
            );
        }
    }

    /// `presets=` is `preset=` on every marker that already accepts it: the
    /// same reference grammar, one value when the spellings match, and no
    /// value when they disagree.
    #[test]
    fn presets_alias_matches_preset_grammar_on_queue_run_loop_and_exchange() {
        for marker in ["queue", "run", "loop", "exchange"] {
            let name = if marker == "exchange" {
                "exchange"
            } else {
                "queue"
            };
            let plural = format!(
                "<!-- agent:{marker} presets=\"#push #auth\" -->\n- release\n<!-- /agent:{marker} -->\n"
            );
            let attrs = prompt_component_attrs(&plural, name);
            assert!(attrs.preset_conflict.is_none(), "{marker}");
            assert_eq!(
                attrs
                    .preset_names(&PromptPresets::default())
                    .collect::<Vec<_>>(),
                vec!["#push", "#auth"],
                "{marker}"
            );

            let inline = format!(
                "<!-- agent:{marker} presets=\"#ship: approve all commit\" -->\n- release\n<!-- /agent:{marker} -->\n"
            );
            assert_eq!(
                prompt_component_attrs(&inline, name).preset_refs(&PromptPresets::default()),
                vec![PresetRef::Inline {
                    name: "#ship",
                    body: "approve all commit",
                }],
                "{marker}"
            );
        }

        let same = concat!(
            "<!-- agent:run preset=\"#auth\" presets=\" #auth \" -->\n",
            "- release\n",
            "<!-- /agent:run -->\n",
        );
        let same_attrs = prompt_component_attrs(same, "queue");
        assert_eq!(same_attrs.preset.as_deref(), Some("#auth"));
        assert!(same_attrs.preset_conflict.is_none());
        assert_eq!(
            same_attrs
                .preset_names(&PromptPresets::default())
                .collect::<Vec<_>>(),
            vec!["#auth"]
        );

        let both = concat!(
            "<!-- agent:loop preset=\"#canonical\" presets=\"#alias\" -->\n",
            "- release\n",
            "<!-- /agent:loop -->\n",
        );
        let conflicted = prompt_component_attrs(both, "queue");
        assert_eq!(conflicted.preset, None);
        assert!(
            conflicted
                .preset_names(&PromptPresets::default())
                .next()
                .is_none()
        );
        assert_eq!(
            conflicted.preset_conflict,
            Some(PresetAttrConflict {
                preset: "#canonical".to_string(),
                presets: "#alias".to_string(),
            })
        );
        assert!(unresolved_component_presets(both, |_| false).is_empty());

        let empty_canonical = concat!(
            "<!-- agent:queue preset=\"\" presets=\"#alias\" -->\n",
            "- release\n",
            "<!-- /agent:queue -->\n",
        );
        assert_eq!(
            prompt_component_attrs(empty_canonical, "queue")
                .preset
                .as_deref(),
            Some("#alias")
        );

        let mut attrs = std::collections::HashMap::new();
        attrs.insert("preset".to_string(), "  ".to_string());
        attrs.insert("presets".to_string(), "#alias".to_string());
        assert_eq!(component_preset(&attrs), Some("#alias"));
        assert!(preset_attr_conflict(&attrs).is_none());
        attrs.insert("preset".to_string(), "#auth".to_string());
        assert_eq!(component_preset(&attrs), None);
        assert!(preset_attr_declared(&attrs));
        assert_eq!(
            preset_attr_conflict(&attrs).map(|conflict| conflict.preset),
            Some("#auth".to_string())
        );
    }

    /// GH #227: `preset=""` resolves to no preset on both prompt components.
    #[test]
    fn explicit_empty_preset_resolves_to_no_preset() {
        let queue =
            "<!-- agent:queue subagents preset=\"\" priority -->\n- a\n<!-- /agent:queue -->\n";
        assert_eq!(
            prompt_component_attrs(queue, "queue"),
            PromptComponentAttrs {
                preset: None,
                subagents: true,
                preset_conflict: None,
            }
        );
        let exchange = "<!-- agent:exchange preset=\"\" -->\nfix it\n<!-- /agent:exchange -->\n";
        assert_eq!(prompt_component_attrs(exchange, "exchange").preset, None);

        let mut attrs = std::collections::HashMap::new();
        attrs.insert("preset".to_string(), "  ".to_string());
        assert_eq!(component_preset(&attrs), None);
        attrs.insert("preset".to_string(), "#ship".to_string());
        assert_eq!(component_preset(&attrs), Some("#ship"));
    }

    #[test]
    fn valued_exchange_subagents_does_not_activate_boolean_dispatch() {
        let content = "<!-- agent:exchange subagents=2 -->\nfix it\n<!-- /agent:exchange -->\n";
        assert!(!prompt_component_attrs(content, "exchange").subagents);
    }

    #[test]
    fn singular_subagent_marker_alias_preserves_prompt_intent() {
        for name in ["queue", "exchange"] {
            let content =
                format!("<!-- agent:{name} subagent -->\nfix it\n<!-- /agent:{name} -->\n");
            assert!(
                prompt_component_attrs(&content, name).subagents,
                "singular compatibility alias must not downgrade {name} ownership"
            );
        }
    }
}
