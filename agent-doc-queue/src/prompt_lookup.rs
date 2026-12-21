//! Prompt lookup inference (`#lookupinfer`).
//!
//! A prompt is not a lookup only when it is `<github url> merged` or
//! `closed`. Any GitHub pull or issue URL, or `owner/repo#n`, in live text
//! may be one. Plan's `required_commands` and the dispatch brief tell the
//! agent to infer and check those lookups. Struck text is not live. The
//! GitHub state cache stores `{state, observed_at}` only.

/// How many candidates one instruction names. The rest stay the agent's to infer.
const MAX_CANDIDATES: usize = 8;

/// One thing in prompt text that may be a lookup key.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LookupCandidate {
    Url(String),
    Shorthand {
        owner: String,
        repo: String,
        number: u64,
    },
}

/// The lookup-inference sentence for `text`, or nothing when it has no candidate.
pub fn lookup_instructions(text: &str) -> Vec<String> {
    instruction_for_texts(std::iter::once(text), None)
        .into_iter()
        .collect()
}

/// One sentence for every candidate in `texts`, deduped.
///
/// A shorthand is omitted when the same owner, repo, and number already has
/// an explicit pull or issue URL. When `submitted` contains a prompt tree,
/// that tree is context: a text that appears only there is not a candidate
/// (`#nestsubmit`).
pub fn instruction_for_texts<'a>(
    texts: impl IntoIterator<Item = &'a str>,
    submitted: Option<&str>,
) -> Option<String> {
    let mut candidates = Vec::new();
    for text in texts {
        if tree_context_only(text, submitted) {
            continue;
        }
        for candidate in candidates_in(text) {
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    let urls: Vec<LookupCandidate> = candidates
        .iter()
        .filter(|candidate| matches!(candidate, LookupCandidate::Url(_)))
        .cloned()
        .collect();
    candidates.retain(|candidate| match candidate {
        LookupCandidate::Shorthand {
            owner,
            repo,
            number,
        } => !urls
            .iter()
            .any(|other| candidate_covers(other, owner, repo, *number)),
        LookupCandidate::Url(_) => true,
    });
    if candidates.is_empty() {
        None
    } else {
        Some(render(&candidates))
    }
}

fn render(candidates: &[LookupCandidate]) -> String {
    let list = candidates
        .iter()
        .take(MAX_CANDIDATES)
        .map(LookupCandidate::label)
        .collect::<Vec<_>>()
        .join("; ");
    let mut sentence = format!(
        "Infer which of these may be a lookup and check each one before answering (#lookupinfer). Candidates: {list}."
    );
    if candidates.len() > MAX_CANDIDATES {
        sentence.push_str(" The prompt has more candidates; infer and check those too.");
    }
    sentence.push_str(
        " For a GitHub pull or issue, run `agent-doc decision cites <url>` and report every session item it lists. For `owner/repo#n`, run that command on both `https://github.com/<owner>/<repo>/pull/<n>` and `https://github.com/<owner>/<repo>/issues/<n>`. A decision id, a ⟦decision:…⟧ stamp, or a question you would otherwise ask is also a lookup: run `agent-doc decision search` and cite a hit instead of asking. The prompt does not have to be only `<url> merged` or `<url> closed`. The GitHub state cache stores only {state, observed_at}, not the queue, backlog, or todo rows that cite the artifact.",
    );
    // `#mergereport`: a merge or close the prompt reports makes every listed
    // row this turn's work, not a list to recite.
    sentence.push_str(
        " When the prompt says the artifact merged or closed, every item `decision cites` lists, `related` rows included, is work for this turn: address each one (run what it unblocks, strike or close what it finished, update what still has work), do not only report it.",
    );
    sentence
}

impl LookupCandidate {
    fn label(&self) -> String {
        match self {
            Self::Url(url) => format!("`{url}`"),
            Self::Shorthand {
                owner,
                repo,
                number,
            } => format!("`{owner}/{repo}#{number}`"),
        }
    }
}

fn tree_context_only(text: &str, submitted: Option<&str>) -> bool {
    let Some(submitted) = submitted else {
        return false;
    };
    let Some(at) = submitted.find(crate::document_queue::PROMPT_TREE_HEADER) else {
        return false;
    };
    let needle = text.trim();
    if needle.is_empty() || needle.contains(crate::document_queue::PROMPT_TREE_HEADER) {
        return false;
    }
    submitted[at..].contains(needle) && !submitted[..at].contains(needle)
}

fn work_portion(text: &str) -> &str {
    text.find(crate::document_queue::PROMPT_TREE_HEADER)
        .map(|at| text[..at].trim_end())
        .unwrap_or(text)
}

fn candidates_in(text: &str) -> Vec<LookupCandidate> {
    let visible = visible_text(work_portion(text));
    let mut out: Vec<LookupCandidate> = github_urls(&visible)
        .into_iter()
        .map(LookupCandidate::Url)
        .collect();
    for (owner, repo, number) in shorthands(&visible) {
        let covered = out
            .iter()
            .any(|candidate| candidate_covers(candidate, &owner, &repo, number));
        if !covered {
            out.push(LookupCandidate::Shorthand {
                owner,
                repo,
                number,
            });
        }
    }
    out
}

fn candidate_covers(candidate: &LookupCandidate, owner: &str, repo: &str, number: u64) -> bool {
    let LookupCandidate::Url(url) = candidate else {
        return false;
    };
    url.contains(&format!("/{owner}/{repo}/"))
        && (url.ends_with(&format!("/pull/{number}"))
            || url.ends_with(&format!("/issues/{number}")))
}

fn visible_text(text: &str) -> String {
    let mut out = String::new();
    let mut fenced = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || line_is_struck(line) {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&strip_struck_spans(line));
    }
    out
}

fn line_is_struck(line: &str) -> bool {
    let trimmed = line.trim();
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
    bare.len() >= 4 && bare.starts_with("~~") && bare.ends_with("~~")
}

fn strip_struck_spans(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(start) = rest.find("~~") {
        out.push_str(&rest[..start]);
        rest = &rest[start + 2..];
        if let Some(end) = rest.find("~~") {
            rest = &rest[end + 2..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn github_urls(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut offset = 0;
    let host = "github.com/";
    while let Some(at) = lower[offset..].find(host) {
        let start = offset + at + host.len();
        if let Some((url, consumed)) = parse_github_path(&lower[start..]) {
            if !out.contains(&url) {
                out.push(url);
            }
            offset = start + consumed;
        } else if start >= lower.len() {
            break;
        } else {
            offset = start;
        }
    }
    out
}

fn parse_github_path(text: &str) -> Option<(String, usize)> {
    let (owner, rest) = take_name(text)?;
    let rest = rest.strip_prefix('/')?;
    let (repo, rest) = take_name(rest)?;
    let rest = rest.strip_prefix('/')?;
    let (kind, rest) = if let Some(rest) = rest.strip_prefix("issues/") {
        ("issues", rest)
    } else if let Some(rest) = rest.strip_prefix("pull/") {
        ("pull", rest)
    } else {
        let rest = rest.strip_prefix("pulls/")?;
        ("pull", rest)
    };
    let (number, rest) = take_number(rest)?;
    if rest.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_') {
        return None;
    }
    if !is_github_name(&owner) || !is_github_name(&repo) {
        return None;
    }
    let consumed = text.len() - rest.len();
    Some((
        format!("https://github.com/{owner}/{repo}/{kind}/{number}"),
        consumed,
    ))
}

fn shorthands(text: &str) -> Vec<(String, String, u64)> {
    let lower = text.to_ascii_lowercase();
    let chars: Vec<char> = lower.chars().collect();
    let mut out = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '#' {
            index += 1;
            continue;
        }
        let number_start = index + 1;
        let mut number_end = number_start;
        while number_end < chars.len() && chars[number_end].is_ascii_digit() {
            number_end += 1;
        }
        let Some(number) = number_from(&chars[number_start..number_end]) else {
            index = number_end.max(index + 1);
            continue;
        };
        if let Some((owner, repo)) = owner_repo_before(&chars, index)
            && !owner.contains('.')
            && !repo.contains('.')
            && owner != "github.com"
            && is_github_name(&owner)
            && is_github_name(&repo)
            && !out.iter().any(|(seen_owner, seen_repo, seen_number)| {
                seen_owner == &owner && seen_repo == &repo && *seen_number == number
            })
        {
            out.push((owner, repo, number));
        }
        index = number_end;
    }
    out
}

fn owner_repo_before(chars: &[char], hash: usize) -> Option<(String, String)> {
    if hash == 0 {
        return None;
    }
    let repo_end = hash;
    let mut repo_start = repo_end;
    while repo_start > 0 && is_name_char(chars[repo_start - 1]) {
        repo_start -= 1;
    }
    if repo_start == repo_end || repo_start == 0 || chars[repo_start - 1] != '/' {
        return None;
    }
    let owner_end = repo_start - 1;
    let mut owner_start = owner_end;
    while owner_start > 0 && is_name_char(chars[owner_start - 1]) {
        owner_start -= 1;
    }
    if owner_start == owner_end || (owner_start > 0 && is_name_char(chars[owner_start - 1])) {
        return None;
    }
    let owner: String = chars[owner_start..owner_end].iter().collect();
    let repo: String = chars[repo_start..repo_end].iter().collect();
    (!owner.is_empty() && !repo.is_empty()).then_some((owner, repo))
}

fn take_name(text: &str) -> Option<(String, &str)> {
    let len = text
        .bytes()
        .take_while(|byte| is_name_char(*byte as char))
        .count();
    if len == 0 {
        None
    } else {
        Some((text[..len].to_string(), &text[len..]))
    }
}

fn take_number(text: &str) -> Option<(u64, &str)> {
    let len = text.bytes().take_while(u8::is_ascii_digit).count();
    let number = text[..len].parse().ok()?;
    (number > 0).then_some((number, &text[len..]))
}

fn number_from(chars: &[char]) -> Option<u64> {
    if chars.is_empty() {
        return None;
    }
    let text: String = chars.iter().collect();
    let number = text.parse().ok()?;
    (number > 0).then_some(number)
}

fn is_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.'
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
            instructions[0].contains(&format!("`{URL}`")),
            "{}",
            instructions[0]
        );
        assert!(instructions[0].contains("agent-doc decision cites <url>"));
        assert!(instructions[0].contains("Infer which of these may be a lookup"));
        assert!(instructions[0].contains("#lookupinfer"));
        assert!(instructions[0].contains("does not have to be only"));
    }

    /// `#mergereport`: the sentence tells the agent to address every listed
    /// row when the prompt reports a merge, not only to report them.
    #[test]
    fn a_merged_report_is_work_to_address_not_only_to_report() {
        let sentence = lookup_instructions("- https://github.com/o/r/pull/535 merged")
            .pop()
            .expect("a candidate");
        assert!(sentence.contains("address each one"), "{sentence}");
        assert!(sentence.contains("`related` rows included"), "{sentence}");
    }

    #[test]
    fn the_words_around_a_candidate_do_not_decide() {
        let landed = format!("blockers related to {URL} after it landed");
        let instructions = lookup_instructions(&landed);
        assert_eq!(instructions.len(), 1, "{instructions:?}");
        assert!(instructions[0].contains(&format!("`{URL}`")));
        let shorthand = lookup_instructions("see haiven-dev/haiven-api#1051");
        assert_eq!(shorthand.len(), 1);
        assert!(shorthand[0].contains("`haiven-dev/haiven-api#1051`"));
        assert!(shorthand[0].contains("/pull/<n>"));
        assert!(shorthand[0].contains("/issues/<n>"));
        assert!(shorthand[0].contains("agent-doc decision search"));
    }

    #[test]
    fn a_sentence_that_quotes_the_url_is_still_a_lookup() {
        let question = format!(
            "Does agent-doc have a database of blockers, so if I prompt the agent with `{URL} merged`, the agent can look up the blockers related to `{URL}`?"
        );
        let instructions = lookup_instructions(&question);
        assert_eq!(instructions.len(), 1, "{instructions:?}");
        assert_eq!(
            instructions[0].matches(URL).count(),
            1,
            "{}",
            instructions[0]
        );
    }

    #[test]
    fn queue_markers_a_nest_leaf_and_several_urls_share_one_sentence() {
        let row = format!("📥 `{URL}` has merged. [#q-abc]");
        let row_instructions = lookup_instructions(&row);
        assert!(row_instructions[0].contains(URL), "{}", row_instructions[0]);
        let nested = format!("parent heading: {URL} closed");
        let nested_instructions = lookup_instructions(&nested);
        assert!(
            nested_instructions[0].contains(URL),
            "{}",
            nested_instructions[0]
        );
        let hunk = format!("- do something\n- {URL} merged\n");
        assert_eq!(lookup_instructions(&hunk).len(), 1);
        let other = "https://github.com/btakita/agent-doc/issues/457";
        let both = instruction_for_texts([URL, &format!("also {other}")], None).unwrap();
        assert!(both.contains(URL));
        assert!(both.contains(other));
        assert_eq!(both.matches("#lookupinfer").count(), 1);
    }

    #[test]
    fn an_explicit_url_covers_the_same_shorthand() {
        let text = format!("{URL} and haiven-dev/haiven-api#1051");
        let instructions = lookup_instructions(&text);
        assert_eq!(instructions.len(), 1);
        assert!(!instructions[0].contains("haiven-dev/haiven-api#1051"));
    }

    #[test]
    fn struck_text_a_fence_and_a_path_are_not_candidates() {
        assert!(lookup_instructions("~~https://github.com/o/r/pull/1 merged~~").is_empty());
        assert!(lookup_instructions("```\nhttps://github.com/o/r/pull/1\n```\n").is_empty());
        assert!(lookup_instructions("see src/main.rs#10").is_empty());
        assert!(lookup_instructions("Don't overfix individual prompts.").is_empty());
        let mixed = format!("keep {URL} and drop ~~https://github.com/o/r/issues/2~~");
        let instructions = lookup_instructions(&mixed);
        assert!(instructions[0].contains(URL));
        assert!(!instructions[0].contains("github.com/o/r/issues/2"));
    }

    #[test]
    fn a_prompt_tree_is_context_not_a_candidate() {
        let tree_url = "https://github.com/btakita/agent-doc/pull/524";
        let submitted = format!(
            "{URL} merged\n{}\n- {tree_url}\n",
            crate::document_queue::PROMPT_TREE_HEADER
        );
        let instruction = instruction_for_texts(
            [
                submitted.as_str(),
                tree_url,
                "see haiven-dev/haiven-api#1051",
            ],
            Some(submitted.as_str()),
        )
        .unwrap();
        assert!(instruction.contains(URL), "{instruction}");
        assert!(!instruction.contains(tree_url), "{instruction}");
        assert!(
            !instruction.contains("haiven-dev/haiven-api#1051"),
            "{instruction}"
        );
    }
}
