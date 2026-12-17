//! A prompt that is only a GitHub pull request or issue URL plus `merged` or
//! `closed` (`#mergedpromptlookup`).
//!
//! That prompt asks which session items cite the artifact. The GitHub state
//! cache stores `{state, observed_at}` only, so plan's `required_commands` and
//! the dispatch brief both tell the agent to run `agent-doc decision cites`.

/// One such prompt, normalized to the artifact's canonical URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedPromptLookup {
    pub url: String,
    /// `merged` or `closed`, as the prompt said it.
    pub state_word: &'static str,
}

/// The `Run \`agent-doc decision cites …\`` sentences in `text`.
///
/// The whole text is tried first. A diff hunk of several added lines is tried
/// line by line only when the whole text is not itself the prompt. A nest
/// vector's leaf (`parent: <url> merged`) counts. A longer sentence that merely
/// quotes the URL does not.
pub fn lookup_instructions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(instruction) = instruction_for_text(text) {
        out.push(instruction);
        return out;
    }
    for line in text.lines() {
        if let Some(instruction) = instruction_for_text(line)
            && !out.contains(&instruction)
        {
            out.push(instruction);
        }
    }
    out
}

fn instruction_for_text(text: &str) -> Option<String> {
    merged_prompt_lookup(text).map(|found| {
        format!(
            "Run `agent-doc decision cites {url}` and report every session item it lists. This prompt is `{url} {state}`. The GitHub state cache stores only that artifact's state, not the queue, backlog, or todo rows that cite it (#mergedpromptlookup).",
            url = found.url,
            state = found.state_word,
        )
    })
}

/// `Some` when `text` (or its nest-vector leaf) is only that prompt.
pub fn merged_prompt_lookup(text: &str) -> Option<MergedPromptLookup> {
    lookup_one(text).or_else(|| {
        let leaf = text.rsplit_once(": ")?.1;
        lookup_one(leaf)
    })
}

fn lookup_one(text: &str) -> Option<MergedPromptLookup> {
    let bare = live_work(text)?;
    let mut tokens: Vec<&str> = bare.split_whitespace().collect();
    let url = canonical_url(tokens.first()?)?;
    tokens.remove(0);
    if let Some(last) = tokens.last_mut() {
        *last = last.trim_end_matches('.');
    }
    let rest = tokens.join(" ");
    let state_word = match rest.as_str() {
        "merged" | "has merged" | "was merged" | "is merged" | "just merged" => "merged",
        "closed" | "has closed" | "was closed" | "is closed" | "just closed" => "closed",
        _ => return None,
    };
    Some(MergedPromptLookup { url, state_word })
}

fn live_work(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let without_bullet = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
        .unwrap_or(trimmed)
        .trim();
    let projected = agent_doc_element_queue::strip_attempt_projection_prefix(without_bullet);
    let prioritized = agent_doc_element_queue::strip_priority_markers(projected);
    let without_effect = crate::document_queue::strip_queue_effect_annotation(prioritized.trim());
    let without_id =
        agent_doc_element_queue::strip_generated_queue_prompt_id_annotation(&without_effect);
    let bare = without_id.trim();
    if bare.len() >= 4 && bare.starts_with("~~") && bare.ends_with("~~") {
        return None;
    }
    Some(bare.to_string())
}

fn canonical_url(token: &str) -> Option<String> {
    let token = token.trim().trim_matches('`');
    let token = token.trim_end_matches(|ch: char| matches!(ch, '.' | ',' | ';' | ')' | ']' | '>'));
    let lower = token.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://github.com/")
        .or_else(|| lower.strip_prefix("http://github.com/"))?;
    let mut parts = rest.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    let kind_raw = parts.next()?;
    let number_raw = parts.next()?;
    if parts.next().is_some() || !is_github_name(owner) || !is_github_name(repo) {
        return None;
    }
    let kind = match kind_raw {
        "pull" | "pulls" => "pull",
        "issues" => "issues",
        _ => return None,
    };
    let number = number_raw
        .split(['#', '?'])
        .next()
        .filter(|number| !number.is_empty() && *number != "0")?;
    if !number.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let suffix = &number_raw[number.len()..];
    if !suffix.is_empty() && !suffix.starts_with(['#', '?']) {
        return None;
    }
    Some(format!("https://github.com/{owner}/{repo}/{kind}/{number}"))
}

fn is_github_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['.', '-'])
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://github.com/haiven-dev/haiven-api/pull/1051";

    #[test]
    fn a_merged_url_prompt_names_decision_cites() {
        let instructions = lookup_instructions(&format!("`{URL}` merged"));
        assert_eq!(instructions.len(), 1);
        assert!(
            instructions[0].contains(&format!("agent-doc decision cites {URL}")),
            "{}",
            instructions[0]
        );
        assert!(instructions[0].contains("#mergedpromptlookup"));
    }

    #[test]
    fn queue_markers_and_a_nest_leaf_still_match() {
        let row = format!("📥 `{URL}` has merged. [#q-abc]");
        assert_eq!(merged_prompt_lookup(&row).unwrap().url, URL);
        let nested = format!("parent heading: {URL} closed");
        assert_eq!(merged_prompt_lookup(&nested).unwrap().state_word, "closed");
        let hunk = format!("- do something\n- {URL} merged\n");
        assert_eq!(lookup_instructions(&hunk).len(), 1);
    }

    #[test]
    fn a_sentence_that_quotes_the_url_is_not_the_prompt() {
        let question = format!(
            "Does agent-doc have a database of blockers, so if I prompt the agent with `{URL} merged`, the agent can look up the blockers related to `{URL}`?: How can agent-doc instruct an agent to query agent-doc for {URL} items when the agent is given a `{URL} merged` prompt?"
        );
        assert!(lookup_instructions(&question).is_empty(), "{question}");
        assert!(merged_prompt_lookup("~~https://github.com/o/r/pull/1 merged~~").is_none());
    }
}
