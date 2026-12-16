//! The binary's cross-harness queue handoff packet (`#autohandoff`).
//!
//! The heading recurs whenever the set of running claims changes. Recognize
//! each packet by its complete claim list and matching resume commands so it
//! can travel as queue feedback without becoming an assistant replay.

use std::ops::Range;

use agent_doc_markdown_ast::code_fence::{fence_close, fence_open};

const DEFAULT_DESTINATION: &str = "the next harness";
const ATTRIBUTION: &str = " — agent-doc";
const RESUME_GUIDANCE: &str =
    "Resume each claim with its command. A conversation id is not a resume key.";
const CLAIM_PREFIX: &str = "- owner `";
const RESUME_PREFIX: &str = "  - resume: `agent-doc queue resume ";

pub fn heading(destination: Option<&str>) -> String {
    match destination.map(str::trim).filter(|text| !text.is_empty()) {
        Some(destination) => format!("handoff to {destination}{ATTRIBUTION}"),
        None => format!("cross-harness handoff{ATTRIBUTION}"),
    }
}

pub fn introduction(destination: Option<&str>, count: usize) -> String {
    let destination = destination
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or(DEFAULT_DESTINATION);
    let plural = if count == 1 { "" } else { "s" };
    format!(
        "**Handoff** (#autohandoff). {count} running claim{plural} recorded for {destination}.\n\n{RESUME_GUIDANCE}\n"
    )
}

/// Shell single quotes. A quote inside the value is the standard ` '\'' ` break.
pub fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn without_head_marker(line: &str) -> &str {
    line.strip_suffix(" (HEAD)").unwrap_or(line)
}

fn destination(heading: &str) -> Option<&str> {
    let topic = without_head_marker(heading)
        .strip_prefix("### Re: ")?
        .strip_suffix(ATTRIBUTION)?;
    match topic {
        "cross-harness handoff" => Some(DEFAULT_DESTINATION),
        _ => topic
            .strip_prefix("handoff to ")
            .filter(|text| !text.is_empty()),
    }
}

fn packet_end(lines: &[&str], start: usize) -> Option<usize> {
    let target = destination(lines[start])?;
    let mut cursor = start + 1;
    let first = next_content(lines, &mut cursor)?;
    let (count, _) = first
        .strip_prefix("**Handoff** (#autohandoff). ")?
        .split_once(" running ")?;
    let count: usize = count.parse().ok()?;
    let introduction = introduction(Some(target), count);
    if count == 0 || first != introduction.lines().next()? {
        return None;
    }
    if next_content(lines, &mut cursor)? != RESUME_GUIDANCE {
        return None;
    }
    for _ in 0..count {
        let claim = next_content(lines, &mut cursor)?.strip_prefix(CLAIM_PREFIX)?;
        let (owner, claim) = claim.split_once("` generation ")?;
        let (generation, worker) = claim.split_once(" worker `")?;
        let generation: u64 = generation.parse().ok()?;
        let worker = worker.strip_suffix('`')?;
        let first_item_line = lines.get(cursor)?.strip_prefix("  - item: ")?;
        // Claim text is kept verbatim. The same multiline item appears inside
        // the shell-quoted command, with the same line count.
        let resume_start = (cursor + 1..lines.len())
            .take_while(|index| {
                let line = lines[*index];
                !line.trim_start().starts_with("### Re: ") && !line.starts_with(CLAIM_PREFIX)
            })
            .find(|index| lines[*index].starts_with(RESUME_PREFIX))?;
        let resume_end = resume_start.checked_add(resume_start - cursor)?;
        let item = std::iter::once(first_item_line)
            .chain(lines[cursor + 1..resume_start].iter().copied())
            .collect::<Vec<_>>()
            .join("\n");
        let command = lines.get(resume_start..resume_end)?.join("\n");
        let command = command.strip_prefix(RESUME_PREFIX)?.strip_suffix('`')?;
        let arguments = format!(
            " --item {} --owner {} --generation {generation} --worker {}",
            shell_single_quote(&item),
            shell_single_quote(owner),
            shell_single_quote(worker),
        );
        let path = command
            .strip_suffix(&arguments)?
            .strip_prefix('\'')?
            .strip_suffix('\'')?;
        if owner.is_empty()
            || worker.is_empty()
            || item.is_empty()
            || path.is_empty()
            || path.split("'\\''").any(|part| part.contains('\''))
        {
            return None;
        }
        cursor = resume_end;

        let mut missing = Vec::new();
        for field in ["worktree", "branch", "head"] {
            let prefix = format!("  - {field}: ");
            if lines
                .get(cursor)
                .and_then(|line| line.strip_prefix(&prefix))
                .is_some_and(|value| !value.trim().is_empty())
            {
                cursor += 1;
            } else {
                missing.push(field);
            }
        }
        if !missing.is_empty() {
            if lines.get(cursor)?.strip_prefix("  - missing: ")? != missing.join(", ") {
                return None;
            }
            cursor += 1;
        }
    }
    let next = lines[cursor..].iter().find(|line| !line.trim().is_empty());
    if next.is_some_and(|line| line.starts_with(CLAIM_PREFIX) || line.starts_with("  - ")) {
        return None;
    }
    Some(cursor)
}

fn next_content<'a>(lines: &[&'a str], cursor: &mut usize) -> Option<&'a str> {
    while let Some(line) = lines.get(*cursor) {
        *cursor += 1;
        if !line.trim().is_empty() {
            return Some(line);
        }
    }
    None
}

/// Complete packet line ranges in a document's exchange, or an exchange fragment.
pub fn record_line_ranges(text: &str) -> Vec<Range<usize>> {
    if !text.contains("**Handoff** (#autohandoff). ") {
        return Vec::new();
    }
    let Ok(components) = agent_doc_element::element::parse(text) else {
        return Vec::new();
    };
    if components.is_empty() {
        return fragment_line_ranges(text, 0);
    }
    components
        .iter()
        .filter(|component| {
            component.name == "exchange" && text[..component.open_end].ends_with('\n')
        })
        .flat_map(|component| {
            let start = text[..component.open_end].lines().count();
            fragment_line_ranges(component.content(text), start)
        })
        .collect()
}

fn fragment_line_ranges(text: &str, offset: usize) -> Vec<Range<usize>> {
    let lines: Vec<_> = text.lines().collect();
    let mut ranges = Vec::new();
    let mut fence = None;
    let mut index = 0;
    while index < lines.len() {
        let trimmed = lines[index].trim_start();
        if let Some((delimiter, length)) = fence {
            if fence_close(trimmed, delimiter, length) {
                fence = None;
            }
        } else if let Some(open) = fence_open(trimmed) {
            fence = Some(open);
        } else if let Some(end) = packet_end(&lines, index) {
            ranges.push(offset + index..offset + end);
            index = end;
            continue;
        }
        index += 1;
    }
    ranges
}

/// The full record is its identity. A trailing `(HEAD)` is editor metadata.
pub(crate) fn identity(lines: &[&str]) -> String {
    std::iter::once(without_head_marker(lines[0]))
        .chain(lines[1..].iter().copied())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_unquoted_exchange_packets_are_records() {
        let record = concat!(
            "### Re: handoff to codex — agent-doc (HEAD)\n\n",
            "**Handoff** (#autohandoff). 1 running claim recorded for codex.\n\n",
            "Resume each claim with its command. A conversation id is not a resume key.\n\n",
            "- owner `subagent:review` generation 2 worker `worker-1`\n",
            "  - item: Review [#q-1a2b3c4d5e6f]\n",
            "  - resume: `agent-doc queue resume '/tmp/sample task.md' --item 'Review [#q-1a2b3c4d5e6f]' --owner 'subagent:review' --generation 2 --worker 'worker-1'`\n",
            "  - worktree: /tmp/worktree\n",
            "  - missing: branch, head\n",
        );
        let len = record.lines().count();
        assert_eq!(record_line_ranges(record), vec![0..len]);
        let doc = format!("<!-- agent:exchange -->\n{record}<!-- /agent:exchange -->\n");
        assert_eq!(record_line_ranges(&doc), vec![1..len + 1]);
        for edited in [
            format!("```markdown\n{record}```\n"),
            format!("<!-- agent:backlog -->\n{record}<!-- /agent:backlog -->\n"),
            record.replace("--generation 2", "--generation 3"),
            record.replace("1 running claim", "2 running claims"),
            record.replace("  - missing: branch, head\n", ""),
            record.replace("agent-doc queue resume", "some other command"),
        ] {
            assert!(record_line_ranges(&edited).is_empty(), "{edited}");
        }
    }
}
