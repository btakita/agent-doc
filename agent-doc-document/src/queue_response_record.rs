//! `#exchangeresponseid`: the binary-owned `agent:exchange` record of a queue
//! response tree that no exchange response carries.
//!
//! Every response tree a queue row shows (`**Response [#r-…]**`) has a
//! corresponding `agent:exchange` entry that carries the same id. A worker
//! hand-back's entry is its completion cell (or the hand-back record it is
//! retired to), tagged with the id. A strike that answers a row from a short
//! summary, a failure, a stop explanation, or an already-done match has no
//! exchange response of its own, so the strike writes this record:
//!
//! ```text
//! ### Re: Queue response: “<row text>” — agent-doc [#r-…]
//! <!-- agent-doc-queue-response sha256=<body hash> -->
//! > - **Summary:** Applied the three title edits.
//! > - **State:** Complete.
//! ```
//!
//! The heading follows the ordinary `### Re: topic — attribution [#r-…]`
//! shape, so the response index and `response-toc` resolve the id to it. The
//! digest makes the record structural evidence of binary authorship: drift
//! classifiers skip a record whose body still hashes to its digest
//! ([`record_heading_lines`]), exactly as they skip completion cells, and an
//! edited record is ordinary text again.

use std::{collections::HashSet, ops::Range};

use crate::queue_handoff_record;

/// The heading prefix; the topic continues with the quoted row text.
pub const HEADING_PREFIX: &str = "### Re: Queue response: ";
/// The attribution that closes the heading topic, before the response id.
pub const HEADING_ATTRIBUTION_SUFFIX: &str = " — agent-doc";
/// The digest line that follows the heading.
pub const DIGEST_PREFIX: &str = "<!-- agent-doc-queue-response sha256=";

/// The record heading for queue row `item` and public `response_id`.
pub fn heading(item: &str, response_id: &str) -> String {
    let item = crate::subagent_completion::heading_item_text(item);
    format!("{HEADING_PREFIX}“{item}”{HEADING_ATTRIBUTION_SUFFIX} {response_id}")
}

/// The complete record (no trailing newline) for `item`, `response_id`, and
/// the tree's body lines (relative indent kept). `None` when the id is not a
/// public response id or the body is empty.
pub fn record(item: &str, response_id: &str, body_lines: &[String]) -> Option<String> {
    if !agent_doc_markdown_ast::exchange_tree::is_compact_response_id(response_id)
        || body_lines.iter().all(|line| line.trim().is_empty())
    {
        return None;
    }
    let body = body_lines
        .iter()
        .map(|line| {
            let line = line.trim_end();
            if line.is_empty() {
                ">".to_string()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let digest = agent_doc_hash::content_hash(&body);
    Some(format!(
        "{}\n{DIGEST_PREFIX}{digest} -->\n{body}",
        heading(item, response_id)
    ))
}

fn record_heading_topic(line: &str) -> Option<&str> {
    let line = line.trim();
    let line = line.strip_suffix(" (HEAD)").unwrap_or(line);
    let (base, id) = crate::subagent_completion::split_heading_response_id(line);
    id?;
    let topic = base
        .strip_prefix(HEADING_PREFIX)?
        .strip_suffix(HEADING_ATTRIBUTION_SUFFIX)?;
    (!topic.trim().is_empty()).then_some(topic)
}

fn digest(line: &str) -> Option<&str> {
    line.trim()
        .strip_prefix(DIGEST_PREFIX)?
        .strip_suffix(" -->")
        .filter(|digest| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        })
}

fn record_digest<'a>(lines: &[&'a str], next: usize, topic: &str) -> Option<(usize, &'a str)> {
    if let Some(expected) = digest(lines.get(next)?) {
        return Some((next, expected));
    }
    let item = topic.strip_prefix('“')?.strip_suffix('”')?;
    let item = agent_doc_element_queue::strip_queue_report_state_annotation(item);
    let (index, prompt) =
        crate::subagent_completion::queue_prompt_echo_before_digest(lines, next, |line| {
            digest(line).is_some()
        })?;
    // The record heading names the response's leaf. The generated echo
    // qualifies a nested leaf with its parent lineage.
    (prompt == item
        || prompt
            .strip_suffix(item)
            .and_then(|prefix| prefix.strip_suffix(": "))
            .is_some_and(|parent| !parent.trim().is_empty()))
    .then_some((index, digest(lines[index])?))
}

/// Line ranges (0-based, over `text.lines()`) of every attested record.
/// A canonical prompt echo may appear between the heading and the digest.
/// The quoted response below the digest must still hash to it.
pub fn record_line_ranges(text: &str) -> Vec<Range<usize>> {
    let lines: Vec<&str> = text.lines().collect();
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let Some(topic) = record_heading_topic(lines[index]) else {
            index += 1;
            continue;
        };
        let Some((digest_index, expected)) = record_digest(&lines, index + 1, topic) else {
            index += 1;
            continue;
        };
        let body_start = digest_index + 1;
        let body_end = body_start
            + lines[body_start..]
                .iter()
                .take_while(|line| line.trim_start().starts_with('>'))
                .count();
        let body = lines[body_start..body_end]
            .iter()
            .map(|line| line.trim())
            .collect::<Vec<_>>()
            .join("\n");
        if body_end > body_start && agent_doc_hash::content_hash(&body) == expected {
            ranges.push(index..body_end);
            index = body_end;
        } else {
            index += 1;
        }
    }
    ranges
}

/// 0-based heading lines of every attested record in `text`.
pub fn record_heading_lines(text: &str) -> Vec<usize> {
    record_line_ranges(text)
        .into_iter()
        .map(|range| range.start)
        .collect()
}

/// Comparison projection without binary-attested queue records, completion
/// cells, retired hand-back records, handoff packets, and consumed-prompt
/// echoes. Callers retain the original document for persistence and for
/// delivery evidence.
pub fn strip_attested_queue_feedback(text: &str) -> String {
    let mut ranges = record_line_ranges(text);
    ranges.extend(queue_handoff_record::record_line_ranges(text));
    ranges.extend(crate::subagent_completion::completion_cell_line_ranges(
        text,
    ));
    ranges.extend(crate::subagent_completion::handback_record_line_ranges(
        text,
    ));
    ranges.sort_unstable_by_key(|range| range.start);
    let stripped = crate::subagent_completion::strip_attested_line_ranges(text, ranges);
    strip_consumed_queue_prompt_echo_blocks(&stripped)
}

/// `current` without attested queue feedback that `baseline` does not already
/// carry.
///
/// An edited body loses its digest and stays. A hand-back whose heading or
/// response body no longer matches the record grammar stays too. Callers use
/// this to see whether any response-shaped exchange drift remains after
/// binary feedback is ignored.
pub fn strip_attested_queue_feedback_absent_from(current: &str, baseline: &str) -> String {
    let current = crate::subagent_completion::strip_completion_cells_absent_from(current, baseline);
    let current =
        crate::subagent_completion::strip_handback_records_absent_from(&current, baseline);
    let lines: Vec<&str> = current.lines().collect();
    let mut ranges: Vec<_> = record_line_ranges(&current)
        .into_iter()
        .filter(|range| {
            lines[range.clone()]
                .iter()
                .find_map(|line| digest(line))
                .is_some_and(|digest| !baseline.contains(digest))
        })
        .collect();
    let baseline_handoffs = handoff_identities(baseline);
    ranges.extend(
        queue_handoff_record::record_line_ranges(&current)
            .into_iter()
            .filter(|range| {
                !baseline_handoffs.contains(&queue_handoff_record::identity(&lines[range.clone()]))
            }),
    );
    ranges.sort_unstable_by_key(|range| range.start);
    let stripped = crate::subagent_completion::strip_attested_line_ranges(&current, ranges);
    strip_consumed_queue_prompt_echo_blocks_absent_from(&stripped, baseline)
}

fn quote_body(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let trimmed = trimmed
        .strip_prefix('❯')
        .map(str::trim_start)
        .unwrap_or(trimmed);
    Some(trimmed.strip_prefix('>')?.trim())
}

fn line_opens_queue_prompt_echo(line: &str) -> bool {
    quote_body(line).is_some_and(|quoted| {
        quoted.starts_with("**Queue prompt:**") || quoted.starts_with("**Queue prompts:**")
    })
}

fn line_continues_queue_prompt_echo(line: &str) -> bool {
    quote_body(line).is_some()
}

fn fence_open(trimmed: &str) -> Option<(char, usize)> {
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let len = trimmed.chars().take_while(|c| *c == ch).count();
    (len >= 3).then_some((ch, len))
}

fn fence_closes(trimmed: &str, ch: char, len: usize) -> bool {
    let marker = trimmed.trim();
    let got = marker.chars().take_while(|c| *c == ch).count();
    got >= len && marker.chars().skip(got).all(|c| c.is_whitespace())
}

/// An echo directly under a queue-response heading belongs to that record.
/// An attested record already lost the echo with its range. An edited record
/// is ordinary prose, so the echo stays.
fn echo_under_queue_response_heading(lines: &[&str], index: usize) -> bool {
    let mut prev = index;
    while prev > 0 {
        prev -= 1;
        if lines[prev].trim().is_empty() {
            continue;
        }
        return record_heading_topic(lines[prev]).is_some();
    }
    false
}

/// Drop pure `> **Queue prompt:**` / `> **Queue prompts:**` quote blocks.
///
/// `#queueechoboundary`: the consumed-prompt echo sits outside the completion
/// cell (`#completion-cell-queue-echo`) and is still binary-owned feedback.
/// A blank line or a non-quote line ends the block, so operator prose stays.
/// A quote inside a code fence stays byte-for-byte. An echo under a
/// queue-response heading stays with that record.
pub fn strip_consumed_queue_prompt_echo_blocks(content: &str) -> String {
    strip_echo_blocks(content, |_| true)
}

/// Drop echo blocks in `current` whose exact text `baseline` does not already carry.
pub fn strip_consumed_queue_prompt_echo_blocks_absent_from(
    current: &str,
    baseline: &str,
) -> String {
    strip_echo_blocks(current, |block| !baseline.contains(block))
}

fn strip_echo_blocks(content: &str, drop_block: impl Fn(&str) -> bool) -> String {
    let mut out = String::with_capacity(content.len());
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    let mut index = 0usize;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim();
        if !in_fence {
            if let Some((ch, len)) = fence_open(trimmed) {
                in_fence = true;
                fence_char = ch;
                fence_len = len;
            }
        } else if fence_closes(trimmed, fence_char, fence_len) {
            in_fence = false;
        }
        if !in_fence
            && line_opens_queue_prompt_echo(line)
            && !echo_under_queue_response_heading(&lines, index)
        {
            let mut end = index + 1;
            while end < lines.len() && line_continues_queue_prompt_echo(lines[end]) {
                end += 1;
            }
            let block = lines[index..end].join("");
            if drop_block(block.trim_end()) {
                index = end;
                continue;
            }
        }
        out.push_str(line);
        index += 1;
    }
    out
}

fn handoff_identities(text: &str) -> HashSet<String> {
    let ranges = queue_handoff_record::record_line_ranges(text);
    if ranges.is_empty() {
        return HashSet::new();
    }
    let lines: Vec<_> = text.lines().collect();
    ranges
        .into_iter()
        .map(|range| queue_handoff_record::identity(&lines[range]))
        .collect()
}

/// `snapshot` differs from `head` only by attested queue feedback that `head`
/// does not already carry.
///
/// A refused commit can checkpoint that candidate before HEAD moves. Blank
/// lines and ` (HEAD)` heading markers are ignored. Any other drift, including
/// a queue edit, is not this case.
pub fn baseline_is_only_attested_feedback_ahead(snapshot: &str, head: &str) -> bool {
    if crate::transient_markers::strip_head_markers(snapshot) == head {
        return false;
    }
    let stripped = strip_attested_queue_feedback_absent_from(snapshot, head);
    if stripped == snapshot {
        return false;
    }
    let stripped_head = crate::transient_markers::strip_head_markers(&stripped);
    nonblank_lines(&stripped_head) == nonblank_lines(head)
}

fn nonblank_lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect()
}

/// Copy attested queue feedback present in `source` and absent from `base` into
/// `base`'s exchange.
///
/// Operator prose and every other component stay byte-for-byte on `base`.
/// A record or cell whose body was edited is not attested and is not copied.
/// A hand-back is attested by its heading grammar and quoted response body,
/// which is all that remains after a completion cell is retired.
/// `None` when `source` adds no attested feedback.
pub fn merge_missing_attested_queue_feedback(base: &str, source: &str) -> Option<String> {
    let with_cells =
        crate::subagent_completion::merge_missing_attested_completion_cells(base, source)
            .unwrap_or_else(|| base.to_string());
    let source_lines: Vec<&str> = source.lines().collect();
    let mut additions = record_line_ranges(source)
        .into_iter()
        .filter_map(|range| {
            let text = source_lines[range.clone()].join("\n");
            let digest = text.lines().find_map(digest)?;
            (!with_cells.contains(digest)).then_some(text)
        })
        .collect::<Vec<_>>();
    additions.extend(
        crate::subagent_completion::handback_record_line_ranges(source)
            .into_iter()
            .filter_map(|range| {
                let heading = source_lines.get(range.start)?;
                if crate::subagent_completion::handback_heading_is_in_baseline(heading, &with_cells)
                {
                    return None;
                }
                Some(source_lines[range].join("\n"))
            }),
    );
    let mut handoffs = handoff_identities(&with_cells);
    additions.extend(
        queue_handoff_record::record_line_ranges(source)
            .into_iter()
            .filter_map(|range| {
                let record = queue_handoff_record::identity(&source_lines[range]);
                handoffs.insert(record.clone()).then_some(record)
            }),
    );
    if additions.is_empty() {
        return (with_cells != base).then_some(with_cells);
    }
    let appended = append_exchange_additions(&with_cells, &additions.join("\n\n"))?;
    Some(appended)
}

fn append_exchange_additions(base: &str, additions: &str) -> Option<String> {
    let components = agent_doc_element::element::parse(base).ok()?;
    let mut exchanges = components
        .iter()
        .filter(|component| component.name == "exchange");
    let exchange = exchanges.next()?;
    if exchanges.next().is_some() {
        return None;
    }
    let body = exchange.content(base);
    let boundary_id = body.lines().find_map(|line| {
        line.trim()
            .strip_prefix("<!-- agent:boundary:")?
            .strip_suffix(" -->")
            .filter(|id| !id.is_empty())
    });
    Some(match boundary_id {
        Some(boundary_id) => exchange.append_with_boundary(base, additions, boundary_id),
        None => exchange.append_with_caret(base, additions, None),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "[#r-0123456789ab]";

    fn body() -> Vec<String> {
        vec![
            "- **Summary:** Applied the edits.".to_string(),
            "- **State:** Complete.".to_string(),
        ]
    }

    #[test]
    fn record_carries_the_id_on_its_heading_and_is_attested() {
        let record = record("#justdoit", ID, &body()).unwrap();
        let first = record.lines().next().unwrap();
        assert_eq!(
            first,
            "### Re: Queue response: “#justdoit” — agent-doc [#r-0123456789ab]"
        );
        assert_eq!(
            agent_doc_markdown_ast::exchange_tree::response_id_from_heading(first),
            Some(ID)
        );
        let text = format!("intro\n\n{record}\n\nafter\n");
        assert_eq!(record_heading_lines(&text), vec![2]);
        assert_eq!(record_line_ranges(&text), vec![2..6]);
    }

    #[test]
    fn an_edited_record_is_ordinary_text() {
        let record = record("#justdoit", ID, &body()).unwrap();
        let edited = record.replace("Applied", "Reverted");
        assert!(record_line_ranges(&edited).is_empty());
        let forged =
            "### Re: Queue response: “x” — agent-doc [#r-0123456789ab]\n> - **Summary:** hi\n";
        assert!(record_line_ranges(forged).is_empty());
    }

    #[test]
    fn attested_record_accepts_its_canonical_nested_prompt_echo() {
        let record = record("#review", ID, &body()).unwrap();
        let (heading, attestation) = record.split_once('\n').unwrap();
        let prompt_echo = "> **Queue prompt:**\n>\n> Review the change: #review";
        let decorated = format!("{heading}\n\n{prompt_echo}\n\n{attestation}");
        let text = format!("Before.\n\n{decorated}\n\nAfter.\n");
        assert_eq!(record_heading_lines(&text), vec![2]);
        assert_eq!(strip_attested_queue_feedback(&text), "Before.\n\nAfter.\n");

        let published = decorated.replace("“#review”", "“#review ⟦published⟧”");
        assert_eq!(record_heading_lines(&published), vec![0]);

        // `#queueechoboundary`: a block that still opens with `> **Queue prompt:**`
        // is consumed feedback. Editing its text, or the record body, drops the
        // record's attestation and still removes the echo. Prose that replaces
        // the echo stays.
        let unrelated = decorated.replace("#review\n\n", "#unrelated\n\n");
        assert!(record_line_ranges(&unrelated).is_empty(), "{unrelated}");
        assert_eq!(
            strip_attested_queue_feedback(&unrelated),
            format!("{heading}\n\n\n{attestation}")
        );

        let prose = decorated.replace(prompt_echo, "> Some arbitrary prose");
        assert!(record_line_ranges(&prose).is_empty(), "{prose}");
        assert_eq!(strip_attested_queue_feedback(&prose), prose);

        let with_new = decorated.replace(prompt_echo, &format!("{prompt_echo}\n\nNew prompt."));
        assert!(record_line_ranges(&with_new).is_empty(), "{with_new}");
        let new_stripped = strip_attested_queue_feedback(&with_new);
        assert!(
            !new_stripped.contains("**Queue prompt:**"),
            "{new_stripped}"
        );
        assert!(new_stripped.contains("New prompt."), "{new_stripped}");
        assert!(
            new_stripped.contains("Applied the edits."),
            "{new_stripped}"
        );

        let reverted = decorated.replace("Applied", "Reverted");
        assert!(record_line_ranges(&reverted).is_empty(), "{reverted}");
        let reverted_stripped = strip_attested_queue_feedback(&reverted);
        assert!(
            !reverted_stripped.contains("**Queue prompt:**"),
            "{reverted_stripped}"
        );
        assert!(
            reverted_stripped.contains("Reverted the edits."),
            "{reverted_stripped}"
        );
    }

    #[test]
    fn a_handback_record_is_attested_feedback() {
        let base = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: pending — agent-doc\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n",
        );
        let handback = concat!(
            "### Re: Subagent hand-back: `subagent:work` for queue item “finish the row” [#r-0123456789ab]\n",
            "> **Subagent response:**\n",
            ">\n",
            "> Pinned.\n",
        );
        let source = base.replace(
            "<!-- /agent:exchange -->",
            &format!("{handback}<!-- /agent:exchange -->"),
        );
        let stripped = strip_attested_queue_feedback(&source);
        assert!(
            !stripped.contains("Subagent hand-back"),
            "a hand-back record is binary feedback:\n{stripped}"
        );
        assert!(stripped.contains("Done."), "{stripped}");
        let edited = source.replace("> **Subagent response:**", "> **Operator note:**");
        assert!(
            strip_attested_queue_feedback(&edited).contains("Subagent hand-back"),
            "an edited hand-back is ordinary exchange prose"
        );
        let merged =
            merge_missing_attested_queue_feedback(base, &source).expect("hand-back merges");
        assert!(merged.contains("Subagent hand-back"), "{merged}");
        assert!(merged.contains("> Pinned."), "{merged}");
        assert!(merge_missing_attested_queue_feedback(base, base).is_none());
    }

    #[test]
    fn a_record_needs_a_public_id_and_a_body() {
        assert!(record("x", "[#q-0123456789ab]", &body()).is_none());
        assert!(record("x", ID, &[String::new()]).is_none());
    }

    #[test]
    fn merge_copies_attested_feedback_and_leaves_an_edited_record() {
        let base = "<!-- agent:exchange -->\n### Re: done — agent-doc\n\nLanded.\n<!-- /agent:exchange -->\n";
        let record = record("#row", ID, &body()).unwrap();
        let cell = crate::subagent_completion::cell("subagent:work", "finish the row", "abc123");
        let source = format!(
            "<!-- agent:exchange -->\n### Re: done — agent-doc\n\nLanded.\n\n{cell}\n\n{record}\n<!-- /agent:exchange -->\n"
        );
        let merged = merge_missing_attested_queue_feedback(base, &source).unwrap();
        assert!(merged.contains("<!-- agent-doc-subagent-completion key=abc123 -->"));
        assert!(merged.contains(DIGEST_PREFIX));
        assert!(merged.contains("Landed."));
        assert_eq!(
            merge_missing_attested_queue_feedback(&merged, &source),
            None
        );

        let edited = source.replace("Applied", "Reverted");
        let merged_edited = merge_missing_attested_queue_feedback(base, &edited).unwrap();
        assert!(merged_edited.contains("key=abc123"));
        assert!(!merged_edited.contains("Reverted"));
        assert!(!strip_attested_queue_feedback_absent_from(&source, base).contains(DIGEST_PREFIX));
    }

    #[test]
    fn only_attested_feedback_ahead_rejects_a_queue_edit_and_unattested_prose() {
        let base = "<!-- agent:exchange -->\n### Re: done — agent-doc\n\nLanded.\n<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n- keep this row\n<!-- /agent:queue -->\n";
        let record = record("#row", ID, &body()).unwrap();
        let cell = crate::subagent_completion::cell("subagent:work", "finish the row", "abc123");
        let source = format!(
            "<!-- agent:exchange -->\n### Re: done — agent-doc\n\nLanded.\n\n{cell}\n\n{record}\n<!-- /agent:exchange -->\n\n<!-- agent:queue -->\n- keep this row\n<!-- /agent:queue -->\n"
        );
        let merged = merge_missing_attested_queue_feedback(base, &source).unwrap();
        assert!(baseline_is_only_attested_feedback_ahead(&merged, base));
        assert!(!baseline_is_only_attested_feedback_ahead(base, base));

        let with_queue_edit = merged.replace(
            "- keep this row\n",
            "- keep this row\n- operator typed this\n",
        );
        assert!(!baseline_is_only_attested_feedback_ahead(
            &with_queue_edit,
            base
        ));

        let with_prose = merged.replace("Landed.\n", "Landed.\n\nOperator wrote this.\n");
        assert!(!baseline_is_only_attested_feedback_ahead(&with_prose, base));
    }

    /// `#queueechoboundary`: an outside-cell consumed-prompt echo is attested
    /// feedback. Operator prose beside it, and a fenced copy, are not.
    #[test]
    fn outside_cell_queue_prompt_echo_is_attested_feedback() {
        let base = "<!-- agent:exchange -->\n### Re: done — agent-doc\n\nLanded.\n<!-- /agent:exchange -->\n";
        let echo = "> **Queue prompt:**\n>\n> finish the row\n\n";
        let cell = crate::subagent_completion::cell("subagent:work", "finish the row", "abc123");
        let source = format!(
            "<!-- agent:exchange -->\n### Re: done — agent-doc\n\n{echo}Landed.\n\n{cell}\n<!-- /agent:exchange -->\n"
        );
        assert!(
            baseline_is_only_attested_feedback_ahead(&source, base),
            "echo plus completion cell is attested feedback"
        );
        let with_prose = source.replace("Landed.\n", "Landed.\n\nOperator wrote this.\n");
        assert!(!baseline_is_only_attested_feedback_ahead(&with_prose, base));
        let fenced = format!("{base}\n```\n> **Queue prompt:**\n>\n> keep me\n```\n");
        let stripped = strip_attested_queue_feedback(&fenced);
        assert!(
            stripped.contains("> keep me"),
            "a fenced echo stays: {stripped}"
        );
    }
}
