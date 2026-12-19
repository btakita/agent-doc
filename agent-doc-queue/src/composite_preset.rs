//! Composite presets (`#compositepreset`).
//!
//! A preset whose authored body only chains other presets, such as
//! `'#address-adversarial-push': '#address |> #adversarial | #push'`, is the
//! same work as writing that chain on the row. Nested resolution splices each
//! callee's body into the composite's resolved body, so the resolved text no
//! longer starts with a `/goal`, and the head names `#address-adversarial-push`
//! instead of `#address`. Read by name, such a row declared no final states,
//! was no address run and had no preset order, so any prose hand-back
//! completed it (sdk-dev 2026-12-19, haiven-sdk PR 533: a leaf
//! `#address-adversarial-push` was struck `🗑️` on a hand-back that did no
//! work and named no final state).
//!
//! [`expand_composite_presets`] rewrites a head so every composite token in
//! directive position reads as its authored chain. Contracts that key on
//! preset names (final states, the address-run receipt, inline threads, the
//! temporal order) then see the composite's callees, exactly as for the
//! written chain.

use agent_doc_frontmatter::frontmatter::PromptPresets;

/// Recursion cap. Nested resolution already refuses reference cycles.
const MAX_DEPTH: usize = 8;

/// Pipe operators a composite body may use between preset calls.
const OPERATORS: &[&str] = &["|>", "|", "|+", "then"];

/// The presets a composite `body` chains, in order, or `None` when `body` is
/// not a composite: it must consist only of preset calls (`#name` or
/// `#name()`) naming a declared preset, joined by pipe operators, with at
/// least one call.
pub fn preset_composition(body: &str, is_preset: impl Fn(&str) -> bool) -> Option<Vec<String>> {
    let mut calls: Vec<String> = Vec::new();
    for token in body.split_whitespace() {
        if OPERATORS
            .iter()
            .any(|operator| token.eq_ignore_ascii_case(operator))
        {
            continue;
        }
        let name = token.strip_suffix("()").unwrap_or(token);
        if !name.starts_with('#') || name.len() < 2 || !is_preset(name) {
            return None;
        }
        calls.push(name.to_string());
    }
    (!calls.is_empty()).then_some(calls)
}

/// `(name, authored chain)` for every composite preset in `presets`.
pub fn composites(presets: &PromptPresets) -> Vec<(String, String)> {
    let declared = |name: &str| presets.keys().any(|key| key.eq_ignore_ascii_case(name));
    presets
        .keys()
        .filter_map(|key| {
            let authored = presets.authored_body(key)?;
            preset_composition(&authored, |name| {
                !name.eq_ignore_ascii_case(key) && declared(name)
            })?;
            Some((
                key.clone(),
                authored.split_whitespace().collect::<Vec<_>>().join(" "),
            ))
        })
        .collect()
}

/// `head` with every directive-position composite token replaced by its
/// authored chain, recursively. A quoted or code-span mention stays as written.
pub fn expand_composite_presets(head: &str, composites: &[(String, String)]) -> String {
    let mut text = head.to_string();
    if composites.is_empty() {
        return text;
    }
    for _ in 0..MAX_DEPTH {
        let next = expand_once(&text, composites);
        if next == text {
            break;
        }
        text = next;
    }
    text
}

/// The names `head` composes beyond its own tokens: the callees of every
/// composite it calls (recursively). Empty when it calls none.
pub fn composed_preset_names(head: &str, composites: &[(String, String)]) -> Vec<String> {
    let expanded = expand_composite_presets(head, composites);
    if expanded == head {
        return Vec::new();
    }
    let mut names: Vec<String> = Vec::new();
    for token in expanded.split_whitespace() {
        let name = token.strip_suffix("()").unwrap_or(token);
        if name.starts_with('#')
            && !names.iter().any(|seen| seen.eq_ignore_ascii_case(name))
            && composites.iter().any(|(_, chain)| {
                chain.split_whitespace().any(|call| {
                    call.strip_suffix("()")
                        .unwrap_or(call)
                        .eq_ignore_ascii_case(name)
                })
            })
        {
            names.push(name.to_string());
        }
    }
    names
}

fn is_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')
}

fn expand_once(text: &str, composites: &[(String, String)]) -> String {
    let masked: Vec<char> = crate::queue_continuation::mask_directive_scan(text)
        .chars()
        .collect();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < chars.len() {
        let (at, ch) = chars[index];
        let live = masked.get(index) == Some(&'#');
        let starts_token =
            index == 0 || (!is_name_char(chars[index - 1].1) && chars[index - 1].1 != '#');
        if ch != '#' || !live || !starts_token {
            index += 1;
            continue;
        }
        let end_index = (index + 1..chars.len())
            .find(|&next| !is_name_char(chars[next].1))
            .unwrap_or(chars.len());
        let end = chars.get(end_index).map_or(text.len(), |(at, _)| *at);
        let token = &text[at..end];
        let mut call_end = end;
        if text[end..].starts_with("()") {
            call_end = end + 2;
        }
        if let Some((_, chain)) = composites
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(token))
        {
            out.push_str(&text[cursor..at]);
            out.push_str(chain);
            cursor = call_end;
        }
        index = end_index;
    }
    out.push_str(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presets() -> PromptPresets {
        let (fm, _) = agent_doc_frontmatter::frontmatter::parse(concat!(
            "---\npresets:\n",
            "  '#address': 'Address every actionable review item.'\n",
            "  '#adversarial': '/goal Make the work review-clean.'\n",
            "  '#push': 'Commit and push.'\n",
            "  '#justdoit': 'Do it.'\n",
            "  '#adversarial-push': '#adversarial | #push'\n",
            "  '#address-adversarial-push': '#address |> #adversarial | #push'\n",
            "  '#address-adversarial': '#justdoit() #address |> #adversarial'\n",
            "  '#address-then-ap': '#address then #adversarial-push'\n",
            "  '#rebase': 'Rebase onto the base. #push'\n",
            "---\n",
        ))
        .unwrap();
        let mut presets = fm.prompt_presets;
        presets.resolve_nested_references().unwrap();
        presets
    }

    #[test]
    fn only_a_pure_chain_of_declared_presets_is_a_composite() {
        let found = composites(&presets());
        let names: Vec<&str> = found.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "#adversarial-push",
                "#address-adversarial-push",
                "#address-adversarial",
                "#address-then-ap"
            ]
        );
        assert!(preset_composition("Rebase onto the base. #push", |_| true).is_none());
        assert!(preset_composition("#address |> #unknown", |name| name == "#address").is_none());
        assert!(preset_composition("", |_| true).is_none());
    }

    #[test]
    fn a_composite_head_reads_as_its_authored_chain() {
        let composites = composites(&presets());
        let url = "https://github.com/sample-org/sample-repo/pull/533";
        assert_eq!(
            expand_composite_presets(&format!("{url}: #address-adversarial-push"), &composites),
            format!("{url}: #address |> #adversarial | #push")
        );
        // Nested composites expand all the way down.
        assert_eq!(
            expand_composite_presets("#address-then-ap", &composites),
            "#address then #adversarial | #push"
        );
        // A quoted or code-span mention is not a call.
        for quoted in [
            "the row `#address-adversarial-push` was struck",
            "the row \"#address-adversarial-push\" was struck",
        ] {
            assert_eq!(expand_composite_presets(quoted, &composites), quoted);
        }
        // A longer name sharing the prefix is a different token.
        assert_eq!(
            expand_composite_presets("#address-adversarial-push-later", &composites),
            "#address-adversarial-push-later"
        );
        assert_eq!(
            composed_preset_names(&format!("{url}: #address-adversarial-push"), &composites),
            ["#address", "#adversarial", "#push"]
        );
        assert!(composed_preset_names("#address", &composites).is_empty());
    }
}
