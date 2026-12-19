use std::collections::HashSet;

use agent_doc_frontmatter::frontmatter;
use agent_doc_prompt_lines::text_line_looks_like_prompt_target;

/// The exact retained projection whose materialization proves that a captured
/// write landed. Capture canonicalization may store a response-only proof body
/// while `intent_body` retains the complete command that was actually applied.
/// Every repair, commit, and closeout guard must choose this projection the
/// same way or one stage can reject the write another stage just proved.
pub fn retained_response_materialization_body<'a>(
    response_body: &'a str,
    intent_body: Option<&'a str>,
) -> &'a str {
    intent_body.unwrap_or(response_body)
}

pub fn first_response_heading_line(response: &str) -> Option<&str> {
    response
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("### Re:"))
}

fn normalize_replay_topic(text: &str) -> String {
    let trimmed = text.trim();
    // `#jbdupheading`: a heading without a ` — model` suffix keeps the
    // transient ` (HEAD)` projection to its end; it is not part of the topic.
    let trimmed = trimmed
        .strip_suffix(" (HEAD)")
        .unwrap_or(trimmed)
        .trim_end();
    let trimmed = trimmed
        .strip_prefix("❯ ")
        .unwrap_or(trimmed)
        .strip_prefix("### Re:")
        .unwrap_or(trimmed)
        .trim();
    let trimmed = trimmed
        .split_once(" — ")
        .map(|(topic, _)| topic)
        .unwrap_or(trimmed)
        .trim();
    let trimmed = trimmed
        .strip_prefix("do ")
        .unwrap_or(trimmed)
        .trim_start_matches('#')
        .trim();

    let mut normalized = String::new();
    let mut last_was_space = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() {
            normalized.push(ch.to_ascii_lowercase());
            last_was_space = false;
        } else if !last_was_space {
            normalized.push(' ');
            last_was_space = true;
        }
    }
    normalized.trim().to_string()
}

fn line_matches_historical_prompt(line: &str, topic: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("### Re:")
        || trimmed.starts_with("## Assistant")
        || trimmed.starts_with("<!--")
    {
        return false;
    }
    if !(trimmed.starts_with("❯ ")
        || trimmed.starts_with('#')
        || trimmed.starts_with("do #")
        || trimmed.starts_with("preset #"))
    {
        return false;
    }

    let normalized_line = normalize_replay_topic(trimmed);
    !normalized_line.is_empty()
        && (normalized_line == topic
            || normalized_line.contains(topic)
            || topic.contains(&normalized_line))
}

pub fn has_matching_orphan_prompt_for_committed_capture(
    doc_content: &str,
    response_heading: &str,
) -> bool {
    let topic = normalize_replay_topic(response_heading);
    if topic.is_empty() {
        return false;
    }

    let body = frontmatter::parse(doc_content)
        .map(|(_, body)| body)
        .unwrap_or(doc_content);
    let exchange = if let Ok(components) = agent_doc_element::element::parse(body) {
        components
            .iter()
            .find(|component| component.name == "exchange")
            .map(|component| component.content(body).to_string())
            .unwrap_or_else(|| body.to_string())
    } else {
        body.to_string()
    };

    let mut saw_match = false;
    for line in exchange.lines() {
        let trimmed = line.trim();
        if trimmed == response_heading.trim() {
            return false;
        }
        if saw_match && trimmed.starts_with("### Re:") {
            return false;
        }
        if line_matches_historical_prompt(trimmed, &topic) {
            saw_match = true;
        }
    }

    saw_match
}

fn wrap_template_exchange_patch(body: &str) -> String {
    let mut patch = String::from("<!-- patch:exchange -->\n");
    patch.push_str(body);
    if !body.ends_with('\n') {
        patch.push('\n');
    }
    patch.push_str("<!-- /patch:exchange -->\n");
    patch
}

pub fn extract_visible_response_patch_between(
    snapshot_doc: &str,
    current_doc: &str,
    template_mode: bool,
) -> Option<String> {
    let norm =
        |s: &str| agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(s);
    let snapshot_norm = norm(snapshot_doc);
    let current_norm = norm(current_doc);
    if current_norm == snapshot_norm
        || crate::document_drift::detect_bypassed_response_write_between(
            &snapshot_norm,
            &current_norm,
        )
        .is_none()
    {
        return None;
    }

    // Completion cells and handoff packets are already-materialized binary
    // feedback. Skip their lines when recovering an agent response beside them.
    let mut feedback_cells =
        agent_doc_document::subagent_completion::completion_cell_line_ranges(&current_norm);
    feedback_cells
        .extend(agent_doc_document::queue_handoff_record::record_line_ranges(&current_norm));
    let diff = similar::TextDiff::from_lines(&snapshot_norm, &current_norm);
    let mut collected = String::new();
    let mut collecting = false;
    for change in diff.iter_all_changes() {
        let line = change.value();
        let trimmed = line.trim_end_matches('\n').trim();
        match change.tag() {
            similar::ChangeTag::Insert
                if change.new_index().is_some_and(|index| {
                    feedback_cells.iter().any(|cell| cell.contains(&index))
                }) => {}
            similar::ChangeTag::Insert => {
                if !collecting && !crate::closeout_signal::is_exchange_response_heading(trimmed) {
                    continue;
                }
                collecting = true;
                collected.push_str(line);
            }
            similar::ChangeTag::Equal if collecting => {
                if trimmed.is_empty() {
                    collected.push_str(line);
                    continue;
                }
                if trimmed.starts_with("<!-- agent:boundary:")
                    || trimmed == "<!-- /agent:exchange -->"
                    || trimmed == "<!-- /patch:exchange -->"
                    || text_line_looks_like_prompt_target(trimmed)
                    || crate::closeout_signal::is_exchange_response_heading(trimmed)
                {
                    break;
                }
                break;
            }
            _ => {}
        }
    }

    if collected.trim().is_empty() {
        return None;
    }

    Some(if template_mode {
        wrap_template_exchange_patch(&collected)
    } else {
        collected
    })
}

/// True when the live document's `agent:exchange` already contains a `### Re:`
/// response heading whose normalized topic matches `heading` — i.e. the prompt
/// the orphan answered is already answered by a landed response.
pub fn live_exchange_answers_heading(doc_content: &str, heading: &str) -> bool {
    let target = normalize_replay_topic(heading);
    if target.is_empty() {
        return false;
    }
    let Ok(components) = agent_doc_element::element::parse(doc_content) else {
        return false;
    };
    let Some(exchange) = components.iter().find(|c| c.name == "exchange") else {
        return false;
    };
    exchange
        .content(doc_content)
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("### Re:"))
        .any(|line| normalize_replay_topic(line) == target)
}

pub fn prompt_change_is_known_response(change_text: &str, response: &str) -> bool {
    let response_lines: HashSet<String> = normalized_response_lines(response)
        .into_iter()
        .map(|line| line.trim().trim_start_matches('❯').trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    if response_lines.is_empty() {
        return false;
    }
    change_text
        .lines()
        .map(|line| line.trim().trim_start_matches('❯').trim())
        .filter(|line| !line.is_empty())
        .all(|line| response_lines.contains(line))
}

/// Returns true if the pending response content appears to already be applied to the document.
///
/// Checks whether the document contains the response's normalized visible lines
/// as one contiguous block. This tolerates blank-line separation and transient
/// ` (HEAD)` suffixes on response headings without treating scattered matching
/// phrases elsewhere in the document as an already-applied replay.
pub fn response_already_applied(doc: &str, response: &str) -> bool {
    let response_lines = normalized_response_lines(response);
    if response_lines.is_empty() {
        return false;
    }
    let doc_lines = normalized_response_lines(doc);
    doc_lines
        .windows(response_lines.len())
        .any(|window| window == response_lines.as_slice())
}

fn strip_exchange_prompt_prefix(line: String) -> String {
    let trimmed = line.trim_start();
    if let Some(stripped) = trimmed.strip_prefix("❯ ") {
        let indent_len = line.len() - trimmed.len();
        format!("{}{}", &line[..indent_len], stripped)
    } else {
        line
    }
}

/// Accepts the response as applied when either the captured `response` or the
/// materialized document has a transient leading `❯ ` marker that is absent
/// from the other projection. Compares both sets of normalized lines after
/// stripping one exchange prompt prefix from each side.
pub fn response_already_applied_after_prefix_strip(doc: &str, response: &str) -> bool {
    let response_lines: Vec<String> = response
        .lines()
        .filter_map(normalize_response_line)
        .map(strip_exchange_prompt_prefix)
        .collect();
    if response_lines.is_empty() {
        return false;
    }
    let doc_lines: Vec<String> = normalized_response_lines(doc)
        .into_iter()
        .map(strip_exchange_prompt_prefix)
        .collect();
    doc_lines
        .windows(response_lines.len())
        .any(|window| window == response_lines.as_slice())
}

pub fn response_materialized_in_content(response: &str, content: &str) -> bool {
    let probe =
        agent_doc_template::response_materialization::response_materialization_probe_from_response(
            response,
        );
    if probe.trim().is_empty()
        || response_already_applied(content, &probe)
        || response_already_applied_after_prefix_strip(content, &probe)
    {
        return true;
    }
    let normalized_content = agent_doc_document::transient_markers::strip_guard_markers(content);
    normalized_content != content
        && (response_already_applied(&normalized_content, &probe)
            || response_already_applied_after_prefix_strip(&normalized_content, &probe))
}

/// Whether a captured response is durably landed in either committed document
/// authority. Live editor text is intentionally excluded: operator steering
/// may be inserted into or after an already-committed response without making
/// that response orphaned again.
pub fn response_materialized_in_committed_authority(
    response: &str,
    head: Option<&str>,
    committed_snapshot: Option<&str>,
) -> bool {
    head.into_iter()
        .chain(committed_snapshot)
        .any(|content| response_materialized_in_exchange_response_cell(response, content))
}

/// True only when the captured response is present in a real top-level
/// assistant response cell. This accepts both template responses inside
/// `agent:exchange` and append-mode `## Assistant` cells, including an escaped
/// assistant cell that template repair will move back inside the exchange.
/// Matching prose quoted inside a user's fenced prompt is not durable response
/// materialization.
pub fn response_materialized_in_exchange_response_cell(response: &str, content: &str) -> bool {
    let body = agent_doc_frontmatter::frontmatter::parse(content)
        .map(|(_, body)| body.to_string())
        .unwrap_or_else(|_| content.to_string());
    let lines = body.lines().collect::<Vec<_>>();
    let mut in_fence: Option<&str> = None;

    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = match in_fence {
                Some("```") => None,
                None => Some("```"),
                other => other,
            };
            continue;
        }
        if trimmed.starts_with("~~~") {
            in_fence = match in_fence {
                Some("~~~") => None,
                None => Some("~~~"),
                other => other,
            };
            continue;
        }
        if in_fence.is_some() || !super::closeout_signal::is_exchange_response_heading(trimmed) {
            continue;
        }

        let mut cell_end = lines.len();
        let mut cell_fence: Option<&str> = None;
        for (offset, candidate) in lines[index + 1..].iter().enumerate() {
            let candidate = candidate.trim();
            if candidate.starts_with("```") {
                cell_fence = match cell_fence {
                    Some("```") => None,
                    None => Some("```"),
                    other => other,
                };
                continue;
            }
            if candidate.starts_with("~~~") {
                cell_fence = match cell_fence {
                    Some("~~~") => None,
                    None => Some("~~~"),
                    other => other,
                };
                continue;
            }
            if cell_fence.is_none()
                && (super::closeout_signal::is_exchange_response_heading(candidate)
                    || candidate.starts_with("<!-- agent:boundary:")
                    || candidate == "## User")
            {
                cell_end = index + 1 + offset;
                break;
            }
        }
        // `#queuequotecell`: a queue-drain response opens with its
        // `> **Queue prompt:**` quote ABOVE the heading, so the cell must reach
        // back over the blockquote, its indented multiline continuations, and
        // blank lines directly above it. Without that, no cell ever held the
        // whole response once a boundary followed it, and captured-finalize
        // resume declined its own materialized response as a replay, forever
        // (agent-doc-bugs.md, 2026-09-30 06:17 and 2026-11-01 01:42).
        let mut cell_start = index;
        while cell_start > 0 {
            let raw_above = lines[cell_start - 1];
            let above = raw_above.trim();
            if above.is_empty()
                || above.starts_with('>')
                || raw_above.len() != raw_above.trim_start().len()
            {
                cell_start -= 1;
            } else {
                break;
            }
        }
        let cell = lines[cell_start..cell_end].join("\n");
        if response_materialized_in_content(response, &cell) {
            return true;
        }
    }

    // Template writers may materialize plain response prose (including a
    // leading code fence) after the binary-owned exchange boundary without a
    // heading. The boundary keeps quoted prompt text out of this proof.
    let boundary_index = lines
        .iter()
        .rposition(|line| line.trim().starts_with("<!-- agent:boundary:"));
    if let Some(boundary_index) = boundary_index {
        let response_region = lines[boundary_index + 1..].join("\n");
        if response_materialized_in_content(response, &response_region) {
            return true;
        }
    }

    let probe =
        agent_doc_template::response_materialization::response_materialization_probe_from_response(
            response,
        );
    if probe
        .lines()
        .find(|line| !line.trim().is_empty())
        .is_some_and(|line| {
            let line = line.trim();
            line.starts_with("```") || line.starts_with("~~~")
        })
        && response_materialized_in_content(response, &body)
    {
        return true;
    }

    // A boundary makes the response side authoritative. Do not fall back to
    // whole-document legacy matching: editor normalization can leave a
    // captured response quoted or prompt-prefixed before the boundary, and
    // that text is not a durable assistant response cell.
    if boundary_index.is_some() {
        return false;
    }

    // Legacy documents may have neither a response heading nor a boundary.
    // Retain that compatibility, but remove fenced user quotations before
    // applying the content-level deduplication proof.
    let mut visible_unfenced = String::new();
    let mut quoted_fence: Option<&str> = None;
    for line in &lines {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            quoted_fence = match quoted_fence {
                Some("```") => None,
                None => Some("```"),
                other => other,
            };
            continue;
        }
        if trimmed.starts_with("~~~") {
            quoted_fence = match quoted_fence {
                Some("~~~") => None,
                None => Some("~~~"),
                other => other,
            };
            continue;
        }
        if quoted_fence.is_none() {
            visible_unfenced.push_str(line);
            visible_unfenced.push('\n');
        }
    }
    response_materialized_in_content(response, &visible_unfenced)
}

/// Materialize a missing assistant response into the current exchange component.
///
/// Returns `Some(current)` unchanged when the response is already present, or
/// `None` when the current document has no parseable exchange component.
pub fn materialize_response_in_current_exchange(
    current: &str,
    expected_response: &str,
) -> Option<String> {
    let repaired_current = repair_stranded_duplicate_response_headings(current);
    let repaired_current =
        repair_retained_response_replay_fragments(&repaired_current, expected_response)
            .unwrap_or(repaired_current);
    let current = repaired_current.as_str();
    if !expected_response.trim().is_empty() && expected_response.trim() == current.trim() {
        return Some(current.to_string());
    }
    if response_materialized_in_exchange_response_cell(expected_response, current) {
        return Some(current.to_string());
    }
    let response =
        agent_doc_template::response_materialization::response_materialization_probe_from_response(
            expected_response,
        );
    if response.trim().is_empty()
        || response_materialized_in_exchange_response_cell(&response, current)
    {
        return Some(current.to_string());
    }
    let components = agent_doc_element::element::parse(current).ok()?;
    let exchange = components
        .iter()
        .find(|component| component.name == "exchange")?;
    let mut exchange_body = exchange.content(current).to_string();
    if let Some(repaired) = repair_response_heading_after_body(&exchange_body, &response) {
        return Some(exchange.replace_content(current, &repaired));
    }
    if let Some(suffix) = orphan_response_suffix_range(&exchange_body, &response) {
        exchange_body.replace_range(suffix, "");
    }
    agent_doc_template::response_materialization::push_materialization_segment(
        &mut exchange_body,
        &response,
    );
    Some(exchange.replace_content(current, &exchange_body))
}

/// Reassemble or collapse an exact retained-response replay fragment shell.
///
/// This is narrower than response materialization: it never appends a wholly
/// missing response. It repairs only captured body fragments around a matching
/// heading, or a complementary suffix/prefix pair around one complete captured
/// response cell. Any unrelated non-transient line makes the repair fail closed.
pub fn repair_retained_response_replay_fragments(
    current: &str,
    expected_response: &str,
) -> Option<String> {
    let response =
        agent_doc_template::response_materialization::response_materialization_probe_from_response(
            expected_response,
        );
    if response.trim().is_empty() {
        return None;
    }
    let components = agent_doc_element::element::parse(current).ok()?;
    let exchange = components
        .iter()
        .find(|component| component.name == "exchange")?;
    let exchange_body = exchange.content(current);
    let repaired_exchange = collapse_retained_response_fragment_shell(exchange_body, &response)
        .or_else(|| {
            (!response_materialized_in_content(&response, current))
                .then(|| repair_response_heading_after_body(exchange_body, &response))
                .flatten()
        })?;
    Some(exchange.replace_content(current, &repaired_exchange))
}

/// Remove empty replay heading shells when an earlier response with the same
/// normalized topic already has a body.
///
/// A retained response-cell replay can leave the body attached to the first
/// heading while a later heading-only shell survives. Once another response is
/// appended, the existing tail repair can no longer move that shell. Removing
/// only the proven-empty duplicate heading preserves every body, prompt,
/// comment, and unrelated response byte.
pub fn repair_stranded_duplicate_response_headings(content: &str) -> String {
    let Ok(components) = agent_doc_element::element::parse(content) else {
        return content.to_string();
    };
    let Some(exchange) = components
        .iter()
        .find(|component| component.name == "exchange")
    else {
        return content.to_string();
    };
    let exchange_body = exchange.content(content);
    let Some(repaired_exchange) =
        repair_stranded_duplicate_response_headings_in_exchange(exchange_body)
    else {
        return content.to_string();
    };
    exchange.replace_content(content, &repaired_exchange)
}

fn repair_stranded_duplicate_response_headings_in_exchange(exchange: &str) -> Option<String> {
    let lines: Vec<&str> = exchange.split_inclusive('\n').collect();
    let headings: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| line.trim().starts_with("### Re:").then_some(index))
        .collect();
    if headings.len() < 2 {
        return None;
    }

    let mut completed_topics = HashSet::new();
    let mut remove = HashSet::new();
    for (position, heading_index) in headings.iter().copied().enumerate() {
        let next_heading = headings.get(position + 1).copied().unwrap_or(lines.len());
        let mut has_body = false;
        for line in &lines[heading_index + 1..next_heading] {
            let trimmed = line.trim();
            if trimmed.starts_with('❯') {
                break;
            }
            if trimmed.is_empty() || trimmed.starts_with("<!--") {
                continue;
            }
            has_body = true;
            break;
        }

        let topic = normalize_replay_topic(lines[heading_index]);
        if topic.is_empty() {
            continue;
        }
        if has_body {
            completed_topics.insert(topic);
        } else if completed_topics.contains(&topic) {
            remove.insert(heading_index);
        }
    }
    if remove.is_empty() {
        return None;
    }

    Some(
        lines
            .into_iter()
            .enumerate()
            .filter_map(|(index, line)| (!remove.contains(&index)).then_some(line))
            .collect(),
    )
}

/// Remove a proven bodyless `### Re: Subagent completed:` shell.
///
/// A subagent completion is binary feedback, not an operator prompt. The
/// integrity gate treats a heading followed only by blanks and comments as
/// interrupted, so one torn report blocks every later compact. The shell is
/// removed only when all of these hold:
///
/// - the line is the completion heading grammar (`returned work for queue
///   item “…”`), outside a code fence, with an optional leading `❯`;
/// - nothing until the next response heading, prompt, or exchange end is a
///   response body, using the gate's rule (blanks and HTML comments are not
///   a body; a fence opener is);
/// - the heading does not open an attested completion cell, including a
///   legacy heading-plus-marker cell.
///
/// Only that heading and the digest comments in its empty span are removed.
/// A later attested cell and its worker response stay. A unique empty
/// `### Re:` that is not this grammar stays, so an unanswered operator prompt
/// still fails closed.
pub fn repair_bodyless_subagent_completion_shells(content: &str) -> String {
    let Ok(components) = agent_doc_element::element::parse(content) else {
        return content.to_string();
    };
    let Some(exchange) = components
        .iter()
        .find(|component| component.name == "exchange")
    else {
        return content.to_string();
    };
    let exchange_body = exchange.content(content);
    let Some(repaired_exchange) =
        repair_bodyless_subagent_completion_shells_in_exchange(exchange_body)
    else {
        return content.to_string();
    };
    exchange.replace_content(content, &repaired_exchange)
}

fn repair_bodyless_subagent_completion_shells_in_exchange(exchange: &str) -> Option<String> {
    let lines: Vec<&str> = exchange.split_inclusive('\n').collect();
    // `completion_cell_line_ranges` indexes `lines()`. Bail rather than
    // delete against a mismatched index.
    if lines.len() != exchange.lines().count() {
        return None;
    }
    let attested_headings: HashSet<usize> =
        agent_doc_document::subagent_completion::completion_cell_line_ranges(exchange)
            .into_iter()
            .map(|range| range.start)
            .collect();

    let mut fence: Option<&str> = None;
    let mut remove = HashSet::new();
    let mut index = 0;
    while index < lines.len() {
        let trimmed = lines[index].trim();
        if let Some(marker) = exchange_fence_marker(trimmed) {
            fence = if fence == Some(marker) {
                None
            } else {
                Some(marker)
            };
            index += 1;
            continue;
        }
        if fence.is_some()
            || !is_completion_shell_heading(trimmed)
            || attested_headings.contains(&index)
        {
            index += 1;
            continue;
        }

        let mut digest_lines = Vec::new();
        let mut has_body = false;
        let mut cursor = index + 1;
        while cursor < lines.len() {
            let candidate = lines[cursor].trim();
            // A fence opener counts as a body for the heading already open,
            // matching `validate_exchange_response_bodies`.
            if exchange_fence_marker(candidate).is_some() {
                has_body = true;
                break;
            }
            if is_response_heading_line(candidate) || candidate.starts_with('❯') {
                break;
            }
            if candidate.is_empty() || candidate.starts_with("<!--") {
                if candidate
                    .starts_with(agent_doc_document::subagent_completion::RESPONSE_DIGEST_PREFIX)
                {
                    digest_lines.push(cursor);
                }
                cursor += 1;
                continue;
            }
            has_body = true;
            break;
        }
        if !has_body {
            remove.insert(index);
            remove.extend(digest_lines);
        }
        index += 1;
    }
    if remove.is_empty() {
        return None;
    }
    Some(
        lines
            .into_iter()
            .enumerate()
            .filter_map(|(index, line)| (!remove.contains(&index)).then_some(line))
            .collect(),
    )
}

fn exchange_fence_marker(trimmed: &str) -> Option<&'static str> {
    if trimmed.starts_with("```") {
        Some("```")
    } else if trimmed.starts_with("~~~") {
        Some("~~~")
    } else {
        None
    }
}

fn is_response_heading_line(trimmed: &str) -> bool {
    trimmed
        .strip_prefix('❯')
        .map(str::trim_start)
        .unwrap_or(trimmed)
        .starts_with("### Re:")
}

/// Completion heading grammar only. Body and attestation are decided by the
/// caller. The short `### Re: Subagent completed: `owner` — agent-doc` form
/// is an ordinary response topic, not a completion shell.
fn is_completion_shell_heading(trimmed: &str) -> bool {
    let bare = trimmed
        .strip_prefix('❯')
        .map(str::trim_start)
        .unwrap_or(trimmed);
    agent_doc_document::subagent_completion::is_completion_heading(bare)
        && agent_doc_document::subagent_completion::split_heading_response_id(bare)
            .0
            .contains("returned work for queue item “")
}

/// Repair a response cell whose body materialized immediately before its
/// matching heading.
///
/// A response-cell delivery can race a later retained whole-document
/// projection: the body survives on the newer authority cut while the
/// transient `(HEAD)` heading is replayed at the exchange tail. Appending the
/// captured cell again would duplicate the body and leave the first heading
/// bodyless. Move only that exact matching heading in front of the exact
/// captured body, preserving every unrelated line and any transient guard
/// markers between them.
fn repair_response_heading_after_body(exchange: &str, response: &str) -> Option<String> {
    let expected_heading = first_response_heading_line(response)?;
    let heading_offset = response.find(expected_heading)?;
    let expected_body = response[heading_offset + expected_heading.len()..]
        .trim_matches('\n')
        .trim_end();
    if expected_body.is_empty() {
        return None;
    }

    if let Some(repaired) =
        repair_response_body_split_around_heading(exchange, expected_heading, expected_body)
    {
        return Some(repaired);
    }

    let body_start = exchange.rfind(expected_body)?;
    let body_end = body_start + expected_body.len();
    let mut cursor = body_end;
    let mut matching_heading = None;
    while cursor < exchange.len() {
        let line_end = exchange[cursor..]
            .find('\n')
            .map_or(exchange.len(), |offset| cursor + offset);
        let line = &exchange[cursor..line_end];
        let trimmed = line.trim();
        if normalize_replay_topic(trimmed) == normalize_replay_topic(expected_heading)
            && trimmed.starts_with("### Re:")
        {
            matching_heading = Some((cursor, line_end, line));
            break;
        }
        if !trimmed.is_empty() && !(trimmed.starts_with("<!--") && trimmed.ends_with("-->")) {
            return None;
        }
        cursor = line_end.saturating_add(1);
    }
    let (heading_start, heading_end, actual_heading) = matching_heading?;

    let after_heading = &exchange[heading_end..];
    if after_heading.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty() && !(trimmed.starts_with("<!--") && trimmed.ends_with("-->"))
    }) {
        return None;
    }

    let mut repaired = String::with_capacity(exchange.len() + 2);
    repaired.push_str(&exchange[..body_start]);
    repaired.push_str(actual_heading.trim_end());
    repaired.push_str("\n\n");
    repaired.push_str(&exchange[body_start..heading_start]);
    repaired.push_str(after_heading.strip_prefix('\n').unwrap_or(after_heading));
    Some(repaired)
}

/// Minimum normalized characters an orphaned response suffix must carry before
/// it is treated as this response's own projection rather than a coincidental
/// shared closing line.
const ORPHAN_RESPONSE_SUFFIX_MIN_CHARS: usize = 120;

/// Byte range of the exchange tail's orphaned copy of a contiguous run of the
/// response's lines (`#respsuffixdup`); trailing transient markup stays outside it.
///
/// An editor visible write can project only a response's list block (its
/// bullets) with the queue-prompt quote, heading, and surrounding paragraphs
/// missing. Appending the full response after that fragment duplicated every
/// bullet — the list was the response's tail on 2026-09-30 01:47 and its middle
/// at 02:17. Matches only when the exchange ends — modulo transient markup —
/// with a contiguous run of at least two of the response's non-transient lines,
/// strictly fewer than all of them, carrying enough text to rule out a
/// coincidental shared line.
fn orphan_response_suffix_range(exchange: &str, response: &str) -> Option<std::ops::Range<usize>> {
    let expected_lines = response_fragment_lines(response);
    let actual_lines = response_fragment_lines(exchange);
    let tail_end = actual_lines.last()?.end;
    if !response_fragment_gap_is_transient(&exchange[tail_end..]) {
        return None;
    }
    let max_len = expected_lines
        .len()
        .saturating_sub(1)
        .min(actual_lines.len());
    let len = (2..=max_len).rev().find(|&len| {
        let tail = &actual_lines[actual_lines.len() - len..];
        expected_lines.windows(len).any(|window| {
            tail.iter()
                .zip(window)
                .all(|(actual, expected)| actual.normalized == expected.normalized)
        })
    })?;
    let suffix = &actual_lines[actual_lines.len() - len..];
    if suffix
        .iter()
        .map(|line| line.normalized.len())
        .sum::<usize>()
        < ORPHAN_RESPONSE_SUFFIX_MIN_CHARS
    {
        return None;
    }
    Some(suffix.first()?.start..tail_end)
}

#[derive(Debug)]
struct ResponseFragmentLine {
    start: usize,
    end: usize,
    normalized: String,
}

fn response_fragment_lines(content: &str) -> Vec<ResponseFragmentLine> {
    let mut offset = 0;
    let mut lines = Vec::new();
    for line in content.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let trimmed = line.trim();
        if trimmed.is_empty() || (trimmed.starts_with("<!--") && trimmed.ends_with("-->")) {
            continue;
        }
        // `#jbdupheading`: the editor projects the newest heading with a
        // transient ` (HEAD)` (and possibly a response id) that the captured
        // response never carries. Comparing it raw split the heading off an
        // orphaned response run, and the replay stranded it above the
        // re-appended cell.
        let unprefixed = strip_exchange_prompt_prefix(trimmed.to_string());
        lines.push(ResponseFragmentLine {
            start,
            end: offset,
            normalized: strip_response_heading_projection_metadata(unprefixed.trim())
                .trim()
                .to_string(),
        });
    }
    lines
}

fn response_fragment_gap_is_transient(gap: &str) -> bool {
    gap.lines().all(|line| {
        let trimmed = line.trim();
        trimmed.is_empty() || (trimmed.starts_with("<!--") && trimmed.ends_with("-->"))
    })
}

fn collapse_retained_response_fragment_shell(exchange: &str, response: &str) -> Option<String> {
    let expected_heading = first_response_heading_line(response)?;
    let heading_offset = response.find(expected_heading)?;
    let expected_body = response[heading_offset + expected_heading.len()..]
        .trim_matches('\n')
        .trim_end();
    let expected_lines = response_fragment_lines(expected_body);
    if expected_lines.len() < 2 {
        return None;
    }

    let body_matches = exchange.match_indices(expected_body).collect::<Vec<_>>();
    let [(body_start, _)] = body_matches.as_slice() else {
        return None;
    };
    let body_end = body_start + expected_body.len();
    let expected_topic = normalize_replay_topic(expected_heading);

    let mut offset = 0;
    let mut matching_headings = Vec::new();
    for line in exchange.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let heading = line.trim();
        if heading.starts_with("### Re:") && normalize_replay_topic(heading) == expected_topic {
            matching_headings.push((start, offset));
        }
    }
    let full_heading = matching_headings
        .iter()
        .copied()
        .rfind(|(_, end)| *end <= *body_start)?;
    let trailing_headings = matching_headings
        .iter()
        .copied()
        .filter(|(start, _)| *start >= body_end)
        .collect::<Vec<_>>();
    let [trailing_heading] = trailing_headings.as_slice() else {
        return None;
    };

    let between_heading_and_body = &exchange[full_heading.1..*body_start];
    if !between_heading_and_body.lines().all(|line| {
        let trimmed = strip_exchange_prompt_prefix(line.trim().to_string());
        let trimmed = trimmed.trim();
        trimmed.is_empty()
            || (trimmed.starts_with("<!--") && trimmed.ends_with("-->"))
            || trimmed.starts_with('>')
    }) {
        return None;
    }

    let after_trailing_heading = &exchange[trailing_heading.1..];
    let actual_prefix = response_fragment_lines(after_trailing_heading);
    let prefix_len = actual_prefix.len();
    if prefix_len == 0 || prefix_len >= expected_lines.len() {
        return None;
    }
    if !actual_prefix
        .iter()
        .zip(&expected_lines[..prefix_len])
        .all(|(actual, expected)| actual.normalized == expected.normalized)
    {
        return None;
    }
    let prefix_end = actual_prefix.last()?.end;
    if !response_fragment_gap_is_transient(&after_trailing_heading[prefix_end..]) {
        return None;
    }

    let before_full_heading = &exchange[..full_heading.0];
    let before_lines = response_fragment_lines(before_full_heading);
    let expected_suffix = &expected_lines[prefix_len..];
    if before_lines.len() < expected_suffix.len() {
        return None;
    }
    let actual_suffix = &before_lines[before_lines.len() - expected_suffix.len()..];
    if !actual_suffix
        .iter()
        .zip(expected_suffix)
        .all(|(actual, expected)| actual.normalized == expected.normalized)
    {
        return None;
    }
    let suffix_start = actual_suffix.first()?.start;
    let suffix_end = actual_suffix.last()?.end;
    if !response_fragment_gap_is_transient(&before_full_heading[suffix_end..]) {
        return None;
    }

    let mut repaired = String::with_capacity(exchange.len());
    repaired.push_str(&exchange[..suffix_start]);
    repaired.push_str(&exchange[suffix_end..trailing_heading.0]);
    repaired.push_str(&after_trailing_heading[prefix_end..]);
    Some(repaired)
}

/// Repair a streamed response whose retained prefix remained after the heading
/// while its later segments were projected immediately before that heading.
///
/// The repair is intentionally exact and fail-closed: the non-empty,
/// non-transient lines on both sides must jointly equal the captured response
/// body (after stripping the editor's one prompt prefix), and everything
/// between those fragments and the exchange tail must be transient markup.
fn repair_response_body_split_around_heading(
    exchange: &str,
    expected_heading: &str,
    expected_body: &str,
) -> Option<String> {
    let expected_topic = normalize_replay_topic(expected_heading);
    let mut offset = 0;
    let mut matching_heading = None;
    for line in exchange.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let actual_heading = line.trim();
        if actual_heading.starts_with("### Re:")
            && normalize_replay_topic(actual_heading) == expected_topic
        {
            matching_heading = Some((start, offset, actual_heading.to_string()));
        }
    }
    let (heading_start, heading_end, actual_heading) = matching_heading?;

    let before = &exchange[..heading_start];
    let after = &exchange[heading_end..];
    let expected_lines = response_fragment_lines(expected_body);
    let before_lines = response_fragment_lines(before);
    let after_lines = response_fragment_lines(after);
    if expected_lines.len() < 2 {
        return None;
    }

    for split in 1..expected_lines.len() {
        let expected_prefix = &expected_lines[..split];
        let expected_suffix = &expected_lines[split..];
        if before_lines.len() < expected_suffix.len() || after_lines.len() < expected_prefix.len() {
            continue;
        }
        let actual_suffix = &before_lines[before_lines.len() - expected_suffix.len()..];
        let actual_prefix = &after_lines[..expected_prefix.len()];
        if !actual_suffix
            .iter()
            .zip(expected_suffix)
            .all(|(actual, expected)| actual.normalized == expected.normalized)
            || !actual_prefix
                .iter()
                .zip(expected_prefix)
                .all(|(actual, expected)| actual.normalized == expected.normalized)
        {
            continue;
        }

        let suffix_start = actual_suffix.first()?.start;
        let suffix_end = actual_suffix.last()?.end;
        let prefix_end = actual_prefix.last()?.end;
        let before_gap = &before[suffix_end..];
        let after_tail = &after[prefix_end..];
        if !response_fragment_gap_is_transient(before_gap)
            || !response_fragment_gap_is_transient(after_tail)
        {
            continue;
        }

        let mut repaired = String::with_capacity(exchange.len() + expected_body.len());
        repaired.push_str(&exchange[..suffix_start]);
        repaired.push_str(actual_heading.trim_end());
        repaired.push_str("\n\n");
        repaired.push_str(expected_body);
        repaired.push('\n');
        repaired.push_str(before_gap);
        repaired.push_str(after_tail);
        return Some(repaired);
    }

    None
}

/// Remove consecutive duplicate `### Re:` blocks from document content.
pub fn dedupe_responses(content: &str) -> String {
    dedupe_responses_with_report(content).0
}

pub fn first_duplicate_response_heading(content: &str) -> Option<String> {
    dedupe_responses_with_report(content).1
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JbCacheConflictAcceptDuplicateReplay {
    pub heading: String,
    pub deduped_content: String,
}

/// Detect the late JetBrains File Cache Conflict "accept" replay shape from
/// already-loaded document contents.
///
/// The stale editor/cache payload lands after the cycle already committed, so
/// the working tree contains an extra adjacent response block while `head`
/// still contains the correct single-response document. This is safe to repair
/// by replacing the working tree and snapshot with `dedupe(current)` when that
/// result matches `head` modulo transient editor markers.
pub fn classify_jb_cache_conflict_accept_duplicate_replay(
    current: &str,
    head: &str,
) -> Option<JbCacheConflictAcceptDuplicateReplay> {
    let heading = first_duplicate_response_heading(current)?;
    let deduped = dedupe_responses(current);
    if deduped == current {
        return None;
    }
    if agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(&deduped)
        != agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(head)
    {
        return None;
    }

    Some(JbCacheConflictAcceptDuplicateReplay {
        heading,
        deduped_content: head.to_string(),
    })
}

/// A late-IPC reposition / stale-patch replay re-inserted the committed
/// response into the working tree after the cycle already reached `head`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LateIpcResponseOverapplication {
    pub remediated_content: String,
}

/// Detect "late-IPC response over-application": the working tree (`current`)
/// contains the committed `head` content plus one or more extra copies of
/// already-committed response blocks, with identical surrounding scaffold and
/// no new distinct response content.
pub fn is_committed_response_overapplication(current: &str, head: &str) -> bool {
    let (cur_scaffold, cur_responses) = split_scaffold_and_responses(current);
    let (head_scaffold, head_responses) = split_scaffold_and_responses(head);

    if cur_scaffold != head_scaffold || cur_responses == head_responses {
        return false;
    }
    let cur_set: HashSet<&String> = cur_responses.iter().collect();
    let head_set: HashSet<&String> = head_responses.iter().collect();
    cur_set == head_set && cur_responses.len() > head_responses.len()
}

/// Heading-topic-tolerant superset of [`is_committed_response_overapplication`].
pub fn is_committed_response_replay_including_stale(current: &str, head: &str) -> bool {
    let (cur_scaffold, cur_responses) = split_scaffold_and_responses(current);
    let (head_scaffold, head_responses) = split_scaffold_and_responses(head);

    if cur_scaffold != head_scaffold || cur_responses.len() <= head_responses.len() {
        return false;
    }

    let mut remaining: Vec<&String> = cur_responses.iter().collect();
    for head_block in &head_responses {
        if let Some(pos) = remaining.iter().position(|cur| *cur == head_block) {
            remaining.remove(pos);
        } else {
            return false;
        }
    }

    let head_topics: HashSet<&str> = head_responses
        .iter()
        .filter_map(|block| block.lines().next())
        .collect();
    if remaining.is_empty()
        || !remaining.iter().all(|surplus| {
            surplus
                .lines()
                .next()
                .is_some_and(|heading| head_topics.contains(heading))
        })
    {
        return false;
    }

    let head_lines: HashSet<&str> = head.lines().map(str::trim).collect();
    !current
        .lines()
        .map(str::trim)
        .any(|line| line_carries_user_directive(line) && !head_lines.contains(line))
}

/// Detect a late replay that concatenated one or more complete committed
/// documents instead of re-applying only the response block.
///
/// Boundary identities and empty-line placement are transient at this recovery
/// boundary. Every non-empty line of every replayed copy must otherwise match
/// committed `HEAD` exactly, so distinct operator or response content fails
/// closed.
pub fn is_committed_whole_document_overapplication(current: &str, head: &str) -> bool {
    fn normalized_nonempty_lines(content: &str) -> Vec<String> {
        agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(content)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    }

    let current_lines = normalized_nonempty_lines(current);
    let head_lines = normalized_nonempty_lines(head);
    if head_lines.is_empty()
        || current_lines.len() <= head_lines.len()
        || !current_lines.len().is_multiple_of(head_lines.len())
    {
        return false;
    }
    current_lines
        .chunks_exact(head_lines.len())
        .all(|copy| copy == head_lines)
}

/// Classify a late-IPC committed-response over-application and return the
/// content that should be restored.
pub fn classify_late_ipc_response_overapplication(
    current: &str,
    head: &str,
) -> Option<LateIpcResponseOverapplication> {
    if is_committed_response_overapplication(current, head)
        || is_committed_response_replay_including_stale(current, head)
        || is_committed_whole_document_overapplication(current, head)
    {
        return Some(LateIpcResponseOverapplication {
            remediated_content: head.to_string(),
        });
    }
    None
}

fn line_carries_user_directive(line: &str) -> bool {
    let t = line.trim();
    if t.starts_with('❯') || t.starts_with("preset ") || t.starts_with("dispatch ") {
        return true;
    }
    for kw in ["do ", "re "] {
        if let Some(rest) = t.strip_prefix(kw) {
            let rest = rest.trim_start();
            if rest.starts_with("[#") || rest.starts_with('#') {
                return true;
            }
        }
    }
    let bare = t.strip_prefix("- ").unwrap_or(t).trim_start();
    bare.starts_with("[#")
}

fn is_response_heading(trimmed: &str) -> bool {
    trimmed.starts_with("### Re:")
        || trimmed.starts_with("#### Re:")
        || trimmed.starts_with("##### Re:")
        || trimmed.starts_with("###### Re:")
        || trimmed == "## Assistant"
}

/// Normalized response blocks (heading through the line before the next
/// response heading or component close), in document order. Shared with the
/// committed-text integrity guard so both read one block shape.
pub(crate) fn response_blocks(content: &str) -> Vec<String> {
    split_scaffold_and_responses(content).1
}

fn split_scaffold_and_responses(content: &str) -> (Vec<String>, Vec<String>) {
    let lines: Vec<&str> = content.lines().collect();
    let mut scaffold = Vec::new();
    let mut responses = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if is_response_heading(trimmed) {
            let start = i;
            i += 1;
            while i < lines.len()
                && !is_response_heading(lines[i].trim())
                && !lines[i].trim().starts_with("<!-- /agent:")
            {
                i += 1;
            }
            responses.push(normalized_response_block(&lines[start..i]));
        } else {
            if !trimmed.is_empty() && !trimmed.starts_with("<!-- agent:boundary:") {
                scaffold.push(trimmed.to_string());
            }
            i += 1;
        }
    }
    (scaffold, responses)
}

fn dedupe_responses_with_report(content: &str) -> (String, Option<String>) {
    let lines: Vec<&str> = content.lines().collect();
    let mut result_lines: Vec<&str> = Vec::new();

    let mut blocks: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].starts_with("### Re:") {
            let start = i;
            i += 1;
            while i < lines.len()
                && !lines[i].starts_with("### Re:")
                && !lines[i].starts_with("<!-- /agent:")
            {
                i += 1;
            }
            blocks.push((start, i));
        } else {
            i += 1;
        }
    }

    if blocks.len() < 2 {
        return (content.to_string(), None);
    }

    let mut skip_ranges = Vec::new();
    let mut first_duplicate = None;
    for pair in blocks.windows(2) {
        let (s1, e1) = pair[0];
        let (s2, e2) = pair[1];
        let block1 = normalized_response_block(&lines[s1..e1]);
        let block2 = normalized_response_block(&lines[s2..e2]);
        if block1 == block2 {
            let b1_corrupt = block_has_prompt_prefixed_body(&lines[s1..e1]);
            let b2_corrupt = block_has_prompt_prefixed_body(&lines[s2..e2]);
            let (skip_s, skip_e) = if b1_corrupt && !b2_corrupt {
                (s1, e1)
            } else if !b1_corrupt
                && !b2_corrupt
                && agent_doc_markdown_ast::exchange_tree::response_id_from_heading(lines[s1].trim())
                    .is_none()
                && agent_doc_markdown_ast::exchange_tree::response_id_from_heading(lines[s2].trim())
                    .is_some()
            {
                // `#indexedheadpatchback`: both blocks carry the same response,
                // but only one is linked from the response index. Keep that
                // canonical block regardless of replay order.
                (s1, e1)
            } else {
                (s2, e2)
            };
            if first_duplicate.is_none() {
                first_duplicate = Some(lines[skip_s].trim().to_string());
            }
            skip_ranges.push((skip_s, skip_e));
        }
    }

    if skip_ranges.is_empty() {
        return (content.to_string(), None);
    }

    let is_boundary = |line: &str| line.trim_start().starts_with("<!-- agent:boundary:");
    let in_skip = |i: usize| skip_ranges.iter().any(|(s, e)| i >= *s && i < *e);
    // `#dupemoduloecho`: the last block of an exchange runs through the
    // trailing `<!-- agent:boundary:… -->` marker. When the dropped copy holds
    // the document's only boundary, that marker belongs to the exchange, not to
    // the copy, so it survives the dedupe. A copy that brought its own extra
    // boundary still loses it, and at most one marker is ever carried over.
    let boundary_kept_elsewhere = lines
        .iter()
        .enumerate()
        .any(|(i, line)| is_boundary(line) && !in_skip(i));
    // At most one marker is carried over: the last one, which is the
    // exchange's trailing boundary.
    let carried_boundary = (!boundary_kept_elsewhere)
        .then(|| {
            lines
                .iter()
                .enumerate()
                .rev()
                .find(|(i, line)| is_boundary(line) && in_skip(*i))
                .map(|(i, _)| i)
        })
        .flatten();
    for (i, line) in lines.iter().enumerate() {
        if !in_skip(i) || carried_boundary == Some(i) {
            result_lines.push(line);
        }
    }

    let mut result = result_lines.join("\n");
    if content.ends_with('\n') && !result.ends_with('\n') {
        result.push('\n');
    }
    (result, first_duplicate)
}

/// Compare-normalize one `### Re:` block.
///
/// `#dupereplayquote`: a replayed copy of a response is not byte-identical to the
/// committed one, because closeout inserts artifacts the replay never carried.
/// Two of them are load-bearing here:
///
/// * the `> **Queue prompt:**` blockquote (`#qdeferstrike`) that the drain quotes
///   above the answer, and
/// * blank-line spacing, which differs once that quote is inserted.
///
/// Observed live on `tasks/agent-doc/agent-doc-bugs2.md`: the working tree held
/// the same `### Re: runpromptverbose` heading and body twice — the committed copy
/// with the queue-prompt quote, the replay without it. Byte comparison said "not
/// duplicates", so `dedupe` reported none and the replay survived. Session-check
/// then diffed the surviving copy against the snapshot and, finding heading-less
/// assistant prose, classified SEVEN lines of the agent's own response as
/// concurrent operator steering directives and interrupted the closeout.
///
/// So the comparison ignores both, exactly as it already ignores
/// `<!-- agent:boundary: -->` and the `(HEAD)` suffix: they are binary-inserted
/// decoration, never response content. Blocks that differ in real prose still
/// differ.
///
/// `#dupemoduloecho`: only the labeled echo block is dropped, on BOTH sides.
/// This used to drop every `>` line of a block that carried the label, so a
/// copy holding the binary echo AND the agent's own one-line
/// `> **Queue prompt:** …` quotes lost those quotes while the echo-less copy
/// kept them, and the two never compared equal.
fn normalized_response_block(block_lines: &[&str]) -> String {
    without_binary_queue_prompt_echo_blocks(block_lines)
        .into_iter()
        .filter_map(normalize_response_block_line)
        .filter(|normalized| !normalized.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Canonical identity of one response block (`### Re:` heading through the
/// line before the next heading or component close), modulo binary-owned
/// decoration (`#dupemoduloecho`).
///
/// Two copies of the same response are the same response when they differ only
/// by what the binary inserts or rewrites around agent-authored text:
///
/// * a `> **Queue prompt:**` / `> **Queue prompts:**` echo block — the label
///   line plus every contiguous `>` line under it (`#queue-prompt-echo-in-response`),
/// * a `❯ ` prompt prefix on a body line (repair's prompt-prefix normalization),
/// * `<!-- agent:boundary:… -->` markers, the `(HEAD)` heading suffix, compact
///   response ids (`[#r-*]`), and blank-line spacing.
///
/// Observed 2026-10-15 on `tasks/agent-doc/agent-doc-bugs.md`
/// (`#closeoutduplicatedcommit`): the live copy of a response carried a
/// done-id echo the committed copy did not, so a contiguous containment check
/// called the committed copy "missing" and re-appended it; repair then
/// `❯`-prefixed the second copy, and neither the committed-text integrity
/// guard nor `dedupe` matched the two because each compared bytes the binary
/// had changed. Every response-identity comparison reads this one shape.
///
/// Only the labeled echo is decoration. An unlabeled blockquote or a one-line
/// `> **Queue prompt:** text` the agent wrote stays part of the response, and
/// prose that differs still differs.
pub fn response_block_signature(block: &str) -> String {
    let lines: Vec<&str> = block.lines().collect();
    normalized_response_block(&lines)
}

/// The block's lines with every binary-owned queue-prompt echo block removed.
fn without_binary_queue_prompt_echo_blocks<'a>(block_lines: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(block_lines.len());
    let mut in_echo = false;
    for line in block_lines {
        if is_queue_prompt_quote_marker(line) {
            in_echo = true;
            continue;
        }
        if in_echo && quoted_line_body(line).is_some() {
            continue;
        }
        in_echo = false;
        out.push(*line);
    }
    out
}

/// The text after a line's leading `>` (tolerating a `❯ ` prompt prefix a
/// repair may have added), or `None` for a non-blockquote line.
fn quoted_line_body(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let trimmed = trimmed
        .strip_prefix('❯')
        .map(str::trim_start)
        .unwrap_or(trimmed);
    trimmed.strip_prefix('>')
}

/// The opening line of a binary-owned queue-prompt echo block (`#qdeferstrike`,
/// `#queue-prompt-echo-in-response`): exactly the label, with the prompt on the
/// following `>` lines.
fn is_queue_prompt_quote_marker(line: &str) -> bool {
    let Some(quoted) = quoted_line_body(line) else {
        return false;
    };
    let label = quoted.trim();
    label.eq_ignore_ascii_case("**Queue prompt:**")
        || label.eq_ignore_ascii_case("**Queue prompts:**")
}

fn normalize_response_block_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.starts_with("<!-- agent:boundary:") {
        return None;
    }
    if trimmed.starts_with("### Re:") {
        return Some(strip_response_heading_projection_metadata(trimmed));
    }
    let unprefixed = trimmed
        .strip_prefix('❯')
        .map(str::trim_start)
        .unwrap_or(trimmed);
    Some(unprefixed.to_string())
}

fn block_has_prompt_prefixed_body(block_lines: &[&str]) -> bool {
    block_lines.iter().any(|line| {
        let trimmed = line.trim();
        !trimmed.starts_with("### Re:")
            && !trimmed.starts_with("<!-- agent:boundary:")
            && trimmed.starts_with('❯')
    })
}

fn normalized_response_lines(content: &str) -> Vec<String> {
    indexed_normalized_response_lines(content)
        .into_iter()
        .map(|(_, line)| line)
        .collect()
}

/// [`normalized_response_lines`] with each kept line's index in `content.lines()`.
fn indexed_normalized_response_lines(content: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut lines = content.lines().enumerate().peekable();
    while let Some((index, line)) = lines.next() {
        let trimmed = line.trim();
        let starts_queue_prompt_echo = ["> **Queue prompt:**", "> **Queue prompts:**"]
            .into_iter()
            .any(|label| {
                trimmed == label
                    || trimmed
                        .strip_prefix(label)
                        .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
            });
        if starts_queue_prompt_echo {
            while let Some((_, next)) = lines.peek() {
                if next.trim_start().starts_with('>') {
                    lines.next();
                } else {
                    break;
                }
            }
            continue;
        }
        if let Some(normalized) = normalize_response_line(line) {
            out.push((index, normalized));
        }
    }
    out
}

/// `#undokeepsoperator`: remove exactly the materialized `response` from
/// `content` and nothing else. The response is located by the same normalized
/// line match that proves materialization; the last occurrence wins because undo
/// targets the newest response. Every line outside that span is returned
/// byte-for-byte, so operator text typed before or after the response (even in
/// the same cycle) survives. `None` when the response is not present unchanged,
/// which includes an operator edit inside it: undo then refuses instead of
/// guessing which lines were the agent's.
pub fn remove_materialized_response(content: &str, response: &str) -> Option<String> {
    let probe =
        agent_doc_template::response_materialization::response_materialization_probe_from_response(
            response,
        );
    let wanted = normalized_response_lines(&probe);
    if wanted.is_empty() {
        return None;
    }
    let indexed = indexed_normalized_response_lines(content);
    let start = indexed
        .windows(wanted.len())
        .rposition(|window| window.iter().map(|(_, line)| line).eq(wanted.iter()))?;
    let first = indexed[start].0;
    let last = indexed[start + wanted.len() - 1].0;

    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    let is_blank = |index: usize| lines.get(index).is_some_and(|line| line.trim().is_empty());
    let mut from = first;
    let mut to = last + 1;
    // Drop one separator so removal leaves the spacing the response found.
    if from > 0 && is_blank(from - 1) && (is_blank(to) || to == lines.len()) {
        to += usize::from(is_blank(to));
    } else if from > 0 && is_blank(from - 1) {
        from -= 1;
    }
    let mut out = String::with_capacity(content.len());
    for line in lines[..from].iter().chain(lines[to..].iter()) {
        out.push_str(line);
    }
    Some(out)
}

fn normalize_response_line(line: &str) -> Option<String> {
    let raw = line.trim_end_matches('\r');
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("<!-- patch:")
        || trimmed.starts_with("<!-- /patch:")
        || trimmed.starts_with("<!-- agent:")
        || trimmed.starts_with("<!-- /agent:")
    {
        return None;
    }
    Some(strip_response_heading_projection_metadata(raw))
}

fn strip_response_heading_projection_metadata(line: &str) -> String {
    let without_head = if let Some(stripped) = line.strip_suffix(" (HEAD)") {
        let trimmed = stripped.trim_start();
        let is_re_heading = trimmed.starts_with("### Re:");
        let is_bold_re_heading = trimmed.starts_with("**Re:") && trimmed.ends_with("**");
        if is_re_heading || is_bold_re_heading {
            stripped
        } else {
            line
        }
    } else {
        line
    };
    let trimmed = without_head.trim_start();
    if trimmed.starts_with("### ") || trimmed == "###" {
        agent_doc_markdown_ast::exchange_tree::strip_response_id_from_heading(without_head)
    } else {
        without_head.to_string()
    }
}

#[cfg(test)]
mod duplicate_heading_materialization {
    use super::*;

    /// `#dupreheadingcollide`, the safety property that actually matters.
    ///
    /// Two consecutive responses can share a `### Re:` heading — I did it on
    /// `tasks/agent-doc/agent-doc-bugs2.md` on 2026-08-09, which is what set up
    /// `#commitwritecommitdeadlock`. The keying that results is lossless (see
    /// `duplicate_re_heading_keeps_both_bodies` in `agent-doc-merge`), so the
    /// deadlock was the only damage and 0.35.204 fixed it.
    ///
    /// The far worse failure would be this predicate matching on the HEADING:
    /// the capture guard would then believe the second response is already
    /// staged, allow the closeout, and the response would be dropped from the
    /// commit with no error anywhere. Absence must be detected by BODY.
    #[test]
    fn a_shared_heading_with_a_different_body_is_not_materialized() {
        let heading = "### Re: #resumeuuidstallsdrain — opus-5";
        let committed = format!(
            "<!-- agent:exchange -->\n{heading}\n\nthe first response body\n<!-- /agent:exchange -->\n"
        );
        let second_response = format!("{heading}\n\na completely different second body\n");

        assert!(
            !response_materialized_in_content(&second_response, &committed),
            "matching on the heading alone would let the capture guard drop this response"
        );

        // And the converse still holds, or the guard would block forever on a
        // response that IS present.
        let both = format!(
            "<!-- agent:exchange -->\n{heading}\n\nthe first response body\n\n{heading}\n\na completely different second body\n<!-- /agent:exchange -->\n"
        );
        assert!(
            response_materialized_in_content(&second_response, &both),
            "a genuinely present duplicate-heading response must read as materialized"
        );
    }
}

#[cfg(test)]
mod undo_keeps_operator_text {
    use super::*;

    const RESPONSE: &str = "<!-- patch:exchange -->\n### Re: infra.md owner — opus-5-5\n\nReplayed body.\n\n- detail\n<!-- /patch:exchange -->\n";

    /// `#undokeepsoperator`: the 2026-09-28 wedge. The operator's prompt and a
    /// paste typed while the (wrong) response was being written both survive;
    /// only the response lines go.
    #[test]
    fn removes_only_the_response_and_keeps_operator_text_around_it() {
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "*Compacted.*\n\n",
            "Fix api.md issue\n",
            "```\n",
            "pasted log\n",
            "```\n",
            "\n",
            "### Re: infra.md owner — opus-5-5 (HEAD)\n",
            "\n",
            "Replayed body.\n",
            "\n",
            "- detail\n",
            "<!-- agent:boundary:fe1c0161:doc -->\n",
            "<!-- /agent:exchange -->\n",
            "operator text after the exchange\n",
        );
        let undone = remove_materialized_response(current, RESPONSE).expect("response is present");
        assert_eq!(
            undone,
            concat!(
                "<!-- agent:exchange patch=append -->\n",
                "*Compacted.*\n\n",
                "Fix api.md issue\n",
                "```\n",
                "pasted log\n",
                "```\n",
                "<!-- agent:boundary:fe1c0161:doc -->\n",
                "<!-- /agent:exchange -->\n",
                "operator text after the exchange\n",
            )
        );
        assert!(!response_materialized_in_content(RESPONSE, &undone));
    }

    #[test]
    fn an_operator_edit_inside_the_response_refuses_instead_of_guessing() {
        let current = "<!-- agent:exchange -->\nprompt\n\n### Re: infra.md owner — opus-5-5\n\nReplayed body, which I annotated.\n\n- detail\n<!-- /agent:exchange -->\n";
        assert_eq!(remove_materialized_response(current, RESPONSE), None);
    }

    #[test]
    fn the_newest_of_two_identical_responses_is_the_one_removed() {
        let block = "### Re: infra.md owner — opus-5-5\n\nReplayed body.\n\n- detail\n";
        let current = format!(
            "<!-- agent:exchange -->\nfirst prompt\n\n{block}\nsecond prompt\n\n{block}<!-- /agent:exchange -->\n"
        );
        let undone = remove_materialized_response(&current, RESPONSE).unwrap();
        assert_eq!(
            undone,
            format!(
                "<!-- agent:exchange -->\nfirst prompt\n\n{block}\nsecond prompt\n<!-- /agent:exchange -->\n"
            )
        );
    }
}

/// True when `current` preserves every `baseline` line in order and differs
/// only by inserted lines. This is the single implementation behind
/// `agent_doc_workflow::capture::current_monotonically_extends_baseline`; it
/// lives here so [`drift_commutes_with_response_targets`] can apply the same
/// rule per component without a dependency cycle.
pub fn lines_monotonically_extend(baseline: &str, current: &str) -> bool {
    if baseline == current {
        return true;
    }
    let mut current_lines = current.lines();
    baseline
        .lines()
        .all(|baseline_line| current_lines.by_ref().any(|line| line == baseline_line))
}

/// Target-scoped rebase: true when replaying `response` onto `current`
/// commutes with every edit between `baseline` and `current`.
///
/// A template response writes only the components it names in
/// `<!-- patch:NAME -->` / `<!-- replace:NAME -->` blocks, plus
/// `agent:exchange` for text outside any block. Edits anywhere else (queue and
/// run rows the operator deletes, reorders or adds, derived loose-ends or
/// status rebuilt by agent-doc, worktree lists) cannot change what that replay
/// writes, so they are not a conflict. Inside each written component the
/// strict rule still applies: the component must exist exactly once in both
/// cuts and its current content must keep every baseline line in order. A
/// response already applied and later lost from the exchange, or an exchange
/// line edited after capture, therefore still fails closed.
///
/// Returns false, never guessing, when the response or either cut does not
/// parse, when the response writes nothing, or when a written component is
/// missing or duplicated in either cut.
pub fn drift_commutes_with_response_targets(response: &str, baseline: &str, current: &str) -> bool {
    use agent_doc_element::element;

    let Ok((patches, unmatched)) = agent_doc_template::parse_patches(response) else {
        return false;
    };
    let mut targets: std::collections::BTreeSet<&str> = patches
        .iter()
        .map(|patch| element::canonical_component_name(patch.name.as_str()))
        .collect();
    if !unmatched.trim().is_empty() {
        targets.insert("exchange");
    }
    if targets.is_empty() {
        return false;
    }
    let (Ok(baseline_components), Ok(current_components)) =
        (element::parse(baseline), element::parse(current))
    else {
        return false;
    };
    let single = |components: &[element::Component], doc: &str, target: &str| -> Option<String> {
        let mut matches = components
            .iter()
            .filter(|component| element::canonical_component_name(&component.name) == target);
        let first = matches.next()?;
        matches
            .next()
            .is_none()
            .then(|| first.content(doc).to_string())
    };
    targets.into_iter().all(|target| {
        match (
            single(&baseline_components, baseline, target),
            single(&current_components, current, target),
        ) {
            (Some(before), Some(after)) => lines_monotonically_extend(&before, &after),
            _ => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_authority_requires_a_real_response_cell_in_head_or_snapshot() {
        let response = "### Re: landed — gpt-5\n\nDurable response.\n";
        let landed = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: landed — gpt-5\n\n",
            "Durable response.\n",
            "<!-- agent:boundary:committed -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let quoted_only = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "```text\n",
            "### Re: landed — gpt-5\n\n",
            "Durable response.\n",
            "```\n",
            "<!-- agent:boundary:committed -->\n",
            "<!-- /agent:exchange -->\n",
        );

        assert!(response_materialized_in_committed_authority(
            response,
            Some(landed),
            None,
        ));
        assert!(response_materialized_in_committed_authority(
            response,
            None,
            Some(landed),
        ));
        assert!(!response_materialized_in_committed_authority(
            response,
            Some(quoted_only),
            None,
        ));
    }

    /// `#fpecapturedresponse`: the done-id closeout embeds the consumed head's
    /// echo between the heading and the response's own quote. The replay must still
    /// see its response as materialized, or it writes a second copy.
    #[test]
    fn exchange_cell_materialization_tolerates_an_embedded_echo_before_the_responses_own_quote() {
        let response = concat!(
            "### Re: what a Haiven admin can do\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> Is this something a haiven admin can solve?\n\n",
            "**A Haiven AWS admin can move the process forward.**\n\n",
            "The practical options are listed below.\n",
        );
        let content = concat!(
            "---\nagent_doc_session: s\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier\n\nEarlier answer.\n\n",
            "### Re: what a Haiven admin can do\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> do [#awsapproval]\n\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> Is this something a haiven admin can solve?\n\n",
            "**A Haiven AWS admin can move the process forward.**\n\n",
            "The practical options are listed below.\n",
            "<!-- /agent:exchange -->\n",
        );
        assert!(response_materialized_in_exchange_response_cell(
            response, content
        ));
    }

    #[test]
    fn response_already_applied_tolerates_queue_prompt_echo_between_heading_and_body() {
        let captured_response = "### Re: do [#thing] — opus-4-8\n\nShipped the fix.\n";
        let materialized_doc = concat!(
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: do [#thing] — opus-4-8\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> do [#thing]\n\n",
            "Shipped the fix.\n",
            "<!-- /agent:exchange -->\n",
        );
        assert!(response_already_applied(
            materialized_doc,
            captured_response
        ));

        let other_doc = concat!(
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: do [#other] — opus-4-8\n\nUnrelated.\n",
            "<!-- /agent:exchange -->\n",
        );
        assert!(!response_already_applied(other_doc, captured_response));
    }

    /// Queue consumption may canonicalize a same-line nested prompt echo from
    /// a parent-plus-children tree into a parent-vector leaf. The assistant
    /// heading and prose are still the same captured response, so the commit
    /// guard must not strand it as unmaterialized.
    #[test]
    fn materialization_tolerates_a_rewritten_same_line_nested_queue_prompt_echo() {
        let captured_response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: PM sync — gpt-5\n\n",
            "> **Queue prompt:** Sync PR and Jira state into this document.\n",
            ">   - So this is the first subtask. [#q-first]\n",
            ">   - This is the second subtask. [#q-second]\n\n",
            "Part 1 shipped; Part 2 is a design doc.\n",
            "<!-- /patch:exchange -->\n",
        );
        let materialized_doc = concat!(
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: PM sync — gpt-5 (HEAD)\n\n",
            "> **Queue prompt:** Sync PR and Jira state into this document.\n",
            "> Sync PR and Jira state into this document.: So this is the first subtask. [#q-first]\n",
            ">   - This is the second subtask. [#q-second]\n\n",
            "Part 1 shipped; Part 2 is a design doc.\n",
            "<!-- /agent:exchange -->\n",
        );

        assert!(response_materialized_in_content(
            captured_response,
            materialized_doc
        ));

        let captured_plural =
            captured_response.replace("> **Queue prompt:**", "> **Queue prompts:**");
        let materialized_plural =
            materialized_doc.replace("> **Queue prompt:**", "> **Queue prompts:**");
        assert!(response_materialized_in_content(
            &captured_plural,
            &materialized_plural
        ));
    }

    #[test]
    fn dedup_requires_contiguous_normalized_response_block() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: topic — opus-4-6\n",
            "Implemented in `src/agent-doc`.\n",
            "- `cargo test`\n",
            "<!-- /patch:exchange -->\n"
        );
        let doc = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: topic — opus-4-6 (HEAD)\n",
            "Earlier answer.\n\n",
            "Implemented in `src/agent-doc`.\n\n",
            "Unrelated text.\n",
            "- `cargo test`\n",
            "<!-- /agent:exchange -->\n"
        );

        assert!(!response_already_applied(doc, response));
    }

    #[test]
    fn dedup_short_response_still_requires_contiguous_match() {
        let response = "Implemented.\nDone.\n";
        let doc = "Implemented.\nOther line.\nDone.\n";

        assert!(!response_already_applied(doc, response));
    }

    #[test]
    fn patch_wrapped_response_is_materialized_by_visible_patch_body() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: visible body — gpt-5\n\n",
            "The document contains the applied body only.\n",
            "<!-- /patch:exchange -->\n",
        );
        let content = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: visible body — gpt-5\n\n",
            "The document contains the applied body only.\n",
            "<!-- agent:boundary:test -->\n",
            "<!-- /agent:exchange -->\n",
        );

        assert!(response_materialized_in_content(response, content));
    }

    #[test]
    fn patch_wrapped_response_matches_visible_body_with_transient_markers() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: visible body — gpt-5\n\n",
            "The document contains the applied body only.\n",
            "No follow-up. <!-- no-pending-capture -->\n",
            "<!-- /patch:exchange -->\n",
        );
        let content = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: visible body — gpt-5 (HEAD)\n\n",
            "The document contains the applied body only.\n",
            "No follow-up. <!-- no-pending-capture -->\n",
            "<!-- agent:boundary:test -->\n",
            "<!-- /agent:exchange -->\n",
        );

        assert!(response_materialized_in_content(response, content));
    }

    #[test]
    fn patch_wrapped_response_matches_identity_neutral_heading_ids_and_head_marker() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: visible body — gpt-5\n\n",
            "The document contains the applied body only.\n\n",
            "### Verification\n\n",
            "The focused regression passed.\n",
            "<!-- /patch:exchange -->\n",
        );
        let content = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: visible body — gpt-5 [#r-0123456789ab] (HEAD)\n\n",
            "The document contains the applied body only.\n\n",
            "### Verification [#r-0123456789ab]\n\n",
            "The focused regression passed.\n",
            "<!-- agent:boundary:test -->\n",
            "<!-- /agent:exchange -->\n",
        );

        assert!(response_materialized_in_content(response, content));
        assert!(response_materialized_in_exchange_response_cell(
            response, content
        ));
    }

    #[test]
    fn patch_wrapped_response_matches_sanitized_component_example_in_document() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: queue halted — gpt-5\n\n",
            "The frontmatter says `queue: start`, while `<!-- agent:queue go -->` is stale.\n",
            "<!-- /patch:exchange -->\n",
        );
        let content = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: queue halted — gpt-5 (HEAD)\n\n",
            "The frontmatter says `queue: start`, while `<!-- agent:queue go -->` is stale.\n",
            "<!-- agent:boundary:test -->\n",
            "<!-- /agent:exchange -->\n",
        );

        assert!(response_materialized_in_content(response, content));
    }

    #[test]
    fn patch_wrapped_response_matches_visible_body_with_document_prompt_prefix() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "Implemented and verified.\n",
            "- Preserved operator content.\n",
            "<!-- no-pending-capture -->\n",
            "<!-- /patch:exchange -->\n",
        );
        let content = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: visible body — gpt-5\n\n",
            "❯ Implemented and verified.\n",
            "- Preserved operator content.\n",
            "<!-- /agent:exchange -->\n",
        );

        assert!(response_materialized_in_content(response, content));
    }

    #[test]
    fn materialize_response_in_current_exchange_appends_missing_response() {
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "❯ do #ship\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: do #ship — gpt-5\n\n",
            "Done.\n",
            "<!-- /patch:exchange -->\n",
        );

        let repaired = materialize_response_in_current_exchange(current, response)
            .expect("exchange should be repairable");

        assert!(repaired.contains("### Re: do #ship — gpt-5"));
        assert!(repaired.contains("Done."));
        assert!(response_materialized_in_content(response, &repaired));
    }

    #[test]
    fn materialize_response_replaces_orphaned_response_suffix_instead_of_duplicating() {
        // #respsuffixdup: the editor projected only the response's bullets
        // (queue-prompt quote, heading, and lead paragraph missing); appending
        // the full response after them duplicated every bullet.
        let bullets = concat!(
            "- **Contents:** GH #61 (code-quoted markers no longer escaped) and the install build-skew guard.\n",
            "- **Release files:** version projection across 154 files and a `VERSIONS.md` entry.\n",
            "- **Workflows at last check:** Release, PyPI, and CI in progress.\n",
        );
        let current = format!(
            "<!-- agent:exchange -->\n### Re: earlier — opus-5\n\nEarlier body.\n{bullets}<!-- /agent:exchange -->\n"
        );
        let response = format!(
            "<!-- patch:exchange -->\n> **Queue prompt:** release + publish\n\n### Re: release v0.35.420 — opus-5\n\nReleased v0.35.420.\n\n{bullets}<!-- /patch:exchange -->\n"
        );

        let repaired = materialize_response_in_current_exchange(&current, &response)
            .expect("exchange should be repairable");

        assert_eq!(repaired.matches("- **Contents:**").count(), 1, "{repaired}");
        assert!(repaired.contains("Earlier body.\n> **Queue prompt:** release + publish"));
        assert!(repaired.contains("### Re: release v0.35.420 — opus-5"));
        assert!(response_materialized_in_content(&response, &repaired));
    }

    #[test]
    fn materialize_response_replaces_orphaned_middle_list_block_instead_of_duplicating() {
        // #respsuffixdup, 2026-09-30 02:17: the editor projected only the
        // response's middle bullet list; the paragraphs after it were missing.
        let bullets = concat!(
            "- `8b8547bc0` **#subsumedsplicereplay**: a whole-buffer publish retires earlier splice batches.\n",
            "- `0c3b48408` **#admissionmergedup**: merges conserve list-item counts across rungs.\n",
            "- `c4c3fd739` rustfmt-only reformatting in 6 files.\n",
        );
        let current = format!(
            "<!-- agent:exchange -->\n### Re: earlier — opus-5\n\n- Earlier bullet.\n{bullets}<!-- /agent:exchange -->\n"
        );
        let response = format!(
            "<!-- patch:exchange -->\n> **Queue prompt:** commit the uncommitted files\n\n### Re: committed — opus-5\n\nSeven commits:\n\n{bullets}\n**Verification:** make check passed.\n<!-- /patch:exchange -->\n"
        );

        let repaired = materialize_response_in_current_exchange(&current, &response)
            .expect("exchange should be repairable");

        assert_eq!(repaired.matches("`8b8547bc0`").count(), 1, "{repaired}");
        assert!(
            repaired
                .contains("- Earlier bullet.\n> **Queue prompt:** commit the uncommitted files")
        );
        assert!(repaired.contains("**Verification:** make check passed."));
        assert!(response_materialized_in_content(&response, &repaired));
    }

    #[test]
    fn materialize_response_moves_orphaned_head_heading_with_its_body() {
        // #jbdupheading, agent-doc-bugs.md 2026-11-23 17:04:51Z: the retained
        // captured-response replay ran over a canonical that had lost only the
        // chat-prompt record. The editor-projected heading carried the
        // transient ` (HEAD)` and no ` — model` suffix, so the orphan run
        // stopped at the bullets and the replay stranded
        // `### Re: prune completed subagents (HEAD)` above the re-appended
        // record (canonical 4a49eb1d = commit 150312ea8a + that heading).
        let bullets = concat!(
            "- **Pruned:** ctlmaint (\"Controller-owned incremental background reconcile\") and claimduring (\"Make pool claim 📥 rows during turn\"). Both were integrated hours ago.\n",
            "- **Already gone:** tornsplice and rel587 no longer appear in the agent list.\n",
            "- **Kept:** the gsync/gsync2 worker. The list shows it as \"completed\", but it is waiting on its own background checks, and its queue row `[from:dogfood key=gsync2]` is still 🚧 running.\n",
        );
        let record = "> **Chat prompt (#chatprompt:4e7d3b234a59):** prune completed subagents\n";
        let current = format!(
            "<!-- agent:exchange -->\n### Re: earlier\n\n- **Dispatched:** the earlier response body.\n### Re: prune completed subagents (HEAD)\n\n{bullets}<!-- agent:boundary:ef1863ea -->\n<!-- /agent:exchange -->\n"
        );
        let response = format!("{record}\n### Re: prune completed subagents\n\n{bullets}");

        let repaired = materialize_response_in_current_exchange(&current, &response)
            .expect("exchange should be repairable");

        assert_eq!(
            repaired
                .matches("### Re: prune completed subagents")
                .count(),
            1,
            "{repaired}"
        );
        assert_eq!(repaired.matches("- **Pruned:**").count(), 1, "{repaired}");
        let after_previous = repaired
            .split_once("- **Dispatched:** the earlier response body.\n")
            .expect("previous response survives")
            .1;
        let next_visible_line = after_previous
            .lines()
            .find(|line| !response_fragment_gap_is_transient(line))
            .expect("the replayed response follows the previous response");
        assert_eq!(next_visible_line, record.trim_end(), "{repaired}");
        assert!(response_materialized_in_content(&response, &repaired));
    }

    #[test]
    fn heading_after_body_repair_matches_a_modelless_head_heading() {
        // #jbdupheading: without a ` — model` suffix the transient ` (HEAD)`
        // ends the heading, and the topic compare must still see one topic.
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "prune completed subagents\n\n",
            "- **Pruned:** ctlmaint and claimduring.\n",
            "- **Kept:** gsync2, still running.\n",
            "### Re: prune completed subagents (HEAD)\n",
            "<!-- agent:boundary:ef1863ea -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "### Re: prune completed subagents\n\n",
            "- **Pruned:** ctlmaint and claimduring.\n",
            "- **Kept:** gsync2, still running.\n",
        );

        let repaired = materialize_response_in_current_exchange(current, response)
            .expect("exchange should be repairable");

        assert_eq!(
            repaired
                .matches("### Re: prune completed subagents")
                .count(),
            1,
            "{repaired}"
        );
        assert_eq!(repaired.matches("- **Pruned:**").count(), 1, "{repaired}");
        assert!(
            repaired.contains(
                "### Re: prune completed subagents (HEAD)\n\n- **Pruned:** ctlmaint and claimduring.\n"
            ),
            "{repaired}"
        );
    }

    #[test]
    fn queue_quote_above_heading_counts_as_materialized_response_cell() {
        // #queuequotecell: the quote sits above the heading and a boundary
        // follows the response.
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "> **Queue prompt:** commit the uncommitted files\n\n",
            "### Re: committed — opus-5\n\n",
            "Seven commits.\n",
            "<!-- /patch:exchange -->\n",
        );
        let content = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: earlier — opus-5\n\n",
            "Earlier body.\n\n",
            "> **Queue prompt:** commit the uncommitted files\n\n",
            "### Re: committed — opus-5 (HEAD)\n\n",
            "Seven commits.\n",
            "<!-- agent:boundary:8fc0d444 -->\n",
            "<!-- /agent:exchange -->\n",
        );

        assert!(response_materialized_in_exchange_response_cell(
            response, content
        ));
        assert_eq!(
            materialize_response_in_current_exchange(content, response).as_deref(),
            Some(content)
        );
    }

    #[test]
    fn multiline_queue_quote_above_heading_counts_as_materialized_response_cell() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "> **Queue prompt:** close out the reported effect\n",
            "\t\t• copied explanatory detail\n",
            "\t\t\tcontinued detail\n\n",
            "> **Queue prompt:** persist the response child\n\n",
            "### Re: reported results — gpt-5\n\n",
            "Both results were integrated.\n",
            "<!-- /patch:exchange -->\n",
        );
        let content = concat!(
            "<!-- agent:exchange -->\n",
            "> **Queue prompt:** close out the reported effect\n",
            "\t\t• copied explanatory detail\n",
            "\t\t\tcontinued detail\n\n",
            "> **Queue prompt:** persist the response child\n\n",
            "### Re: reported results — gpt-5 (HEAD)\n\n",
            "Both results were integrated.\n",
            "<!-- agent:boundary:committed -->\n",
            "<!-- /agent:exchange -->\n",
        );

        assert!(response_materialized_in_exchange_response_cell(
            response, content
        ));
    }

    #[test]
    fn materialize_response_keeps_short_coincidental_shared_closing_lines() {
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: earlier — opus-5\n\n",
            "- Tests pass.\n",
            "- Installed.\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: later — opus-5\n\n",
            "Did the next thing.\n\n",
            "- Tests pass.\n",
            "- Installed.\n",
            "<!-- /patch:exchange -->\n",
        );

        let repaired = materialize_response_in_current_exchange(current, response)
            .expect("exchange should be repairable");

        assert_eq!(repaired.matches("- Tests pass.").count(), 2, "{repaired}");
        assert!(repaired.contains("### Re: earlier — opus-5\n\n- Tests pass.\n- Installed.\n"));
    }

    #[test]
    fn materialize_response_in_current_exchange_keeps_already_materialized_content() {
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: do #ship — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n",
        );

        assert_eq!(
            materialize_response_in_current_exchange(current, current).as_deref(),
            Some(current)
        );
    }

    #[test]
    fn quoted_response_inside_prompt_is_not_adopted_as_assistant_cell() {
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "❯ Run Agent Doc should recover this output:\n",
            "```\n",
            "### Re: recovery — gpt-5\n\n",
            "Run agent-doc commit tasks/frontend.md.\n",
            "```\n",
            "<!-- agent:boundary:quoted -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: recovery — gpt-5\n\n",
            "Run agent-doc commit tasks/frontend.md.\n",
            "<!-- /patch:exchange -->\n",
        );

        assert!(response_materialized_in_content(response, current));
        assert!(!response_materialized_in_exchange_response_cell(
            response, current
        ));

        let repaired = materialize_response_in_current_exchange(current, response)
            .expect("quoted response should be replayed as a real response cell");
        assert!(response_materialized_in_exchange_response_cell(
            response, &repaired
        ));
        assert_eq!(repaired.matches("### Re: recovery — gpt-5").count(), 2);
    }

    #[test]
    fn prompt_prefixed_capture_before_boundary_is_not_adopted_as_response_cell() {
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "❯ Run Agent Doc should recover this output:\n",
            "```\n",
            "Agent-doc admission failed before a cycle contract could be created.\n\n",
            "`Codex session tracking failed.`\n\n",
            "Existing fixes remain uncommitted.\n",
            "```\n",
            "❯ Agent-doc admission failed before a cycle contract could be created.\n",
            "❯ `Codex session tracking failed.`\n",
            "❯ Existing fixes remain uncommitted.\n",
            "<!-- agent:boundary:quoted -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "Agent-doc admission failed before a cycle contract could be created.\n\n",
            "`Codex session tracking failed.`\n\n",
            "Existing fixes remain uncommitted.\n",
        );

        assert!(response_materialized_in_content(response, current));
        assert!(!response_materialized_in_exchange_response_cell(
            response, current
        ));

        let repaired = materialize_response_in_current_exchange(current, response)
            .expect("prompt-prefixed capture should be replayed after the boundary");
        assert!(response_materialized_in_exchange_response_cell(
            response, &repaired
        ));
    }

    #[test]
    fn materialize_response_repairs_body_before_matching_tail_heading_without_duplication() {
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "Earlier response.\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> do [#ship]\n\n",
            "Done once.\n",
            "<!-- no-pending-capture -->\n",
            "### Re: do [#ship] — gpt-5 (HEAD)\n",
            "<!-- agent:boundary:live -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: do [#ship] — gpt-5\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> do [#ship]\n\n",
            "Done once.\n",
            "<!-- /patch:exchange -->\n",
        );

        let repaired = materialize_response_in_current_exchange(current, response)
            .expect("reversed response cell should be repairable");

        assert!(response_materialized_in_content(response, &repaired));
        assert_eq!(repaired.matches("Done once.").count(), 1);
        assert_eq!(
            repaired
                .matches("### Re: do [#ship] — gpt-5 (HEAD)")
                .count(),
            1
        );
        assert!(
            repaired.find("### Re: do [#ship]").unwrap()
                < repaired.find("> **Queue prompt:**").unwrap()
        );
        assert!(
            repaired.find("Done once.").unwrap()
                < repaired.find("<!-- no-pending-capture -->").unwrap()
        );
    }

    #[test]
    fn materialize_response_repairs_body_split_around_matching_tail_heading() {
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "Earlier response.\n\n",
            "Second paragraph.\n\n",
            "Third paragraph.\n\n",
            "### Re: do [#ship] — gpt-5 (HEAD)\n\n",
            "❯ > **Queue prompt:**\n",
            "❯ >\n",
            "❯ > do [#ship]\n\n",
            "Done first.\n",
            "<!-- agent:boundary:live -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: do [#ship] — gpt-5\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> do [#ship]\n\n",
            "Done first.\n\n",
            "Second paragraph.\n\n",
            "Third paragraph.\n",
            "<!-- /patch:exchange -->\n",
        );

        let repaired = materialize_response_in_current_exchange(current, response)
            .expect("split response cell should be repairable");

        assert!(response_materialized_in_content(response, &repaired));
        assert_eq!(repaired.matches("### Re: do [#ship]").count(), 1);
        assert_eq!(repaired.matches("Done first.").count(), 1);
        assert_eq!(repaired.matches("Second paragraph.").count(), 1);
        assert_eq!(repaired.matches("Third paragraph.").count(), 1);
        assert!(
            repaired.find("### Re: do [#ship]").unwrap()
                < repaired.find("> **Queue prompt:**").unwrap()
        );
        assert!(
            repaired.find("Done first.").unwrap() < repaired.find("Second paragraph.").unwrap()
        );
    }

    #[test]
    fn retained_replay_fragment_repair_collapses_split_shell_around_complete_cell() {
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: earlier — gpt-5\n\n",
            "Earlier response must survive.\n\n",
            "Second paragraph.\n\n",
            "Third paragraph.\n\n",
            "### Re: do [#ship] — gpt-5\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> do [#ship]\n\n",
            "Done first.\n\n",
            "Second paragraph.\n\n",
            "Third paragraph.\n\n",
            "### Re: do [#ship] — gpt-5\n\n",
            "Done first.\n",
            "<!-- agent:boundary:live -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: do [#ship] — gpt-5\n\n",
            "Done first.\n\n",
            "Second paragraph.\n\n",
            "Third paragraph.\n",
            "<!-- /patch:exchange -->\n",
        );

        let repaired = repair_retained_response_replay_fragments(current, response)
            .expect("exact split replay shell should be repairable");

        assert_eq!(repaired.matches("### Re: do [#ship]").count(), 1);
        assert_eq!(repaired.matches("Done first.").count(), 1);
        assert_eq!(repaired.matches("Second paragraph.").count(), 1);
        assert_eq!(repaired.matches("Third paragraph.").count(), 1);
        assert!(repaired.contains("Earlier response must survive."));
        assert!(repaired.contains("<!-- agent:boundary:live -->"));
        assert!(response_materialized_in_content(response, &repaired));
    }

    #[test]
    fn retained_replay_fragment_repair_rejects_novel_trailing_content() {
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "Second paragraph.\n",
            "### Re: do [#ship] — gpt-5\n\n",
            "Done first.\n\n",
            "Second paragraph.\n",
            "### Re: do [#ship] — gpt-5\n\n",
            "Done first.\n",
            "Operator note must survive.\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "### Re: do [#ship] — gpt-5\n\n",
            "Done first.\n\n",
            "Second paragraph.\n",
        );

        assert!(repair_retained_response_replay_fragments(current, response).is_none());
    }

    #[test]
    fn materialize_response_repairs_stranded_duplicate_heading_after_complete_copy() {
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: do [#ship] — gpt-5\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> do [#ship]\n\n",
            "Done once.\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> do [#ship]\n\n",
            "Done once.\n",
            "### Re: do [#ship] — gpt-5 (HEAD)\n",
            "### Re: next task — gpt-5\n\n",
            "Next response.\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: do [#ship] — gpt-5\n\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> do [#ship]\n\n",
            "Done once.\n",
            "<!-- /patch:exchange -->\n",
        );

        let repaired = materialize_response_in_current_exchange(current, response)
            .expect("stranded duplicate heading should be repairable");

        assert_eq!(
            repaired
                .lines()
                .filter(|line| normalize_replay_topic(line) == "ship")
                .count(),
            1
        );
        assert!(repaired.contains("### Re: next task — gpt-5\n\nNext response."));
    }

    #[test]
    fn materialize_response_in_current_exchange_requires_exchange_component() {
        let response = "### Re: do #ship — gpt-5\n\nDone.\n";

        assert_eq!(
            materialize_response_in_current_exchange("plain markdown", response),
            None
        );
    }

    #[test]
    fn visible_response_patch_extracts_inserted_response_body() {
        let snapshot = concat!(
            "<!-- agent:exchange -->\n",
            "❯ do #ship\n",
            "<!-- /agent:exchange -->\n"
        );
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "❯ do #ship\n",
            "### Re: do #ship — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n"
        );

        assert_eq!(
            extract_visible_response_patch_between(snapshot, current, false),
            Some("### Re: do #ship — gpt-5\n\nDone.\n".to_string())
        );
    }

    /// `#subagentcompletionfeedback`: binary completion cells are not an
    /// orphaned agent response. Completion-only drift yields no replay payload
    /// (0.35.503 replayed four cells as one response and the replay guard
    /// refused every later turn), and a real bypassed response beside them is
    /// extracted without them.
    #[test]
    fn visible_response_patch_never_carries_binary_completion_cells() {
        let snapshot = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: dispatch — gpt-5\n\nDispatched.\n",
            "<!-- /agent:exchange -->\n"
        );
        let cells = format!(
            "\n{}\n\n{}\n",
            agent_doc_document::subagent_completion::cell("subagent:a", "finish a", "k1"),
            agent_doc_document::subagent_completion::cell("subagent:b", "finish b", "k2"),
        );
        let legacy_cells = concat!(
            "\n### Re: Subagent completed — agent-doc: `subagent:a` returned work for queue item “a”; coordinator integration and closeout are pending.\n",
            "Subagent completion feedback was recorded by agent-doc; the claim remains active pending coordinator integration and closeout.\n",
            "<!-- agent-doc-subagent-completion key=k1 -->\n",
            "\n### Re: Subagent completed — agent-doc: `subagent:b` returned work for queue item “b”; coordinator integration and closeout are pending.\n",
            "Subagent completion feedback was recorded by agent-doc; the claim remains active pending coordinator integration and closeout.\n",
            "<!-- agent-doc-subagent-completion key=k2 -->\n",
        );
        for cells in [cells.as_str(), legacy_cells] {
            let current = snapshot.replace(
                "<!-- /agent:exchange -->",
                &format!("{cells}<!-- /agent:exchange -->"),
            );
            assert_eq!(
                extract_visible_response_patch_between(snapshot, &current, true),
                None,
                "completion-only drift is not a response to replay"
            );
            assert_eq!(
                crate::document_drift::detect_bypassed_response_write_between(snapshot, &current),
                None
            );

            let with_response = snapshot.replace(
                "<!-- /agent:exchange -->",
                &format!("{cells}### Re: do #ship — gpt-5\n\nShipped.\n<!-- /agent:exchange -->"),
            );
            assert_eq!(
                extract_visible_response_patch_between(snapshot, &with_response, false)
                    .as_deref()
                    .map(str::trim_end),
                Some("### Re: do #ship — gpt-5\n\nShipped.")
            );
        }
    }

    #[test]
    fn two_distinct_handoff_packets_do_not_become_a_visible_response_replay() {
        use agent_doc_queue::cross_harness_handoff::{
            PacketClaim, handoff_packet_header, render_handoff_packet, resume_command,
        };

        let claim = |owner: &str, item: &str, generation| PacketClaim {
            owner: owner.into(),
            item: item.into(),
            generation,
            worker_id: "worker-1".into(),
            worktree: None,
            branch: None,
            head: None,
            resume_command: resume_command("sample.md", item, owner, generation, "worker-1"),
            missing: vec!["worktree", "branch", "head"],
        };
        let first = claim("subagent:first", "Check the draft's `status`", 1);
        let second = claim(
            "subagent:second",
            "Prepare the export\n    - Include the draft",
            2,
        );
        let heading = handoff_packet_header(None);
        let packets = format!(
            "\n### Re: {heading}\n\n{}\n### Re: {heading}\n\n{}\n",
            render_handoff_packet(None, &[first, second.clone()]),
            render_handoff_packet(None, &[second]),
        );
        let snapshot = concat!(
            "<!-- agent:exchange -->\n### Re: dispatch — gpt-5\n\nDispatched.\n",
            "<!-- /agent:exchange -->\n<!-- agent:run -->\n<!-- /agent:run -->\n",
        );
        let current = snapshot
            .replace(
                "<!-- /agent:exchange -->",
                &format!("{packets}<!-- /agent:exchange -->"),
            )
            .replace(
                "<!-- /agent:run -->",
                "- Operator asks about the draft.\n<!-- /agent:run -->",
            );
        assert_eq!(
            extract_visible_response_patch_between(snapshot, &current, true),
            None
        );
        assert_eq!(
            crate::document_drift::detect_bypassed_response_write_between(snapshot, &current),
            None
        );

        let answer = "### Re: Export — gpt-5\n\nPrepared.";
        let with_response = current.replace(
            "<!-- /agent:exchange -->",
            &format!("{answer}\n<!-- /agent:exchange -->"),
        );
        assert_eq!(
            extract_visible_response_patch_between(snapshot, &with_response, false)
                .as_deref()
                .map(str::trim_end),
            Some(answer),
        );
        let lookalike = snapshot.replace(
            "<!-- /agent:exchange -->",
            &format!("### Re: {heading}\n\nAssistant prose.\n<!-- /agent:exchange -->"),
        );
        assert!(extract_visible_response_patch_between(snapshot, &lookalike, true).is_some());
    }

    #[test]
    fn visible_response_patch_wraps_template_exchange_patch() {
        let snapshot = concat!(
            "<!-- agent:exchange -->\n",
            "❯ do #ship\n",
            "<!-- /agent:exchange -->\n"
        );
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "❯ do #ship\n",
            "### Re: do #ship — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n"
        );

        assert_eq!(
            extract_visible_response_patch_between(snapshot, current, true),
            Some(
                concat!(
                    "<!-- patch:exchange -->\n",
                    "### Re: do #ship — gpt-5\n\n",
                    "Done.\n",
                    "<!-- /patch:exchange -->\n"
                )
                .to_string()
            )
        );
    }

    #[test]
    fn dedupe_removes_consecutive_duplicate() {
        let content = "### Re: Foo\nContent A.\n### Re: Foo\nContent A.\n### Re: Bar\nContent B.\n";

        assert_eq!(
            dedupe_responses(content),
            "### Re: Foo\nContent A.\n### Re: Bar\nContent B.\n"
        );
        assert_eq!(
            first_duplicate_response_heading(content).as_deref(),
            Some("### Re: Foo")
        );
    }

    /// `#dupereplayquote`: the live shape that slipped through byte comparison.
    ///
    /// The committed block carries the drain's `> **Queue prompt:**` quote; the
    /// replay does not. They are the same response and must dedupe.
    #[test]
    fn dedupe_removes_replay_that_lacks_the_queue_prompt_quote() {
        let content = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: runpromptverbose — opus-5\n",
            "\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> do [#runpromptverbose]\n",
            "\n",
            "Fixed and released.\n",
            "\n",
            "**Verification:** all green.\n",
            "\n",
            "\n",
            "### Re: runpromptverbose — opus-5\n",
            "\n",
            "Fixed and released.\n",
            "\n",
            "**Verification:** all green.\n",
            "<!-- /agent:exchange -->\n",
        );

        let deduped = dedupe_responses(content);
        assert_eq!(
            deduped.matches("### Re: runpromptverbose").count(),
            1,
            "the quote-less replay must collapse into the committed block:\n{deduped}"
        );
        assert!(
            deduped.contains("> **Queue prompt:**"),
            "the surviving block must be the one carrying the queue-prompt quote:\n{deduped}"
        );
        assert!(
            deduped.contains("**Verification:** all green."),
            "response content must survive:\n{deduped}"
        );
    }

    /// `#closeoutduplicatedcommit` / `#dupemoduloecho`: the committed shape of
    /// `tasks/agent-doc/agent-doc-bugs.md` at 8462722c53. The first copy carries
    /// the binary's done-id echo above the agent's own one-line quotes; the
    /// second copy is the re-appended response whose body lines repair
    /// `❯`-prefixed. They are one response, so dedupe keeps the first (clean
    /// body) copy and the exchange's boundary marker.
    const DONE_ID_ECHO_DUPLICATE: &str = concat!(
        "<!-- agent:exchange -->\n",
        "> **Chat prompt (#chatprompt):** cont\n",
        "\n",
        "### Re: batch integrated \u{2014} opus-5-5 \u{b7} 2026-10-15T19:50-04:00\n",
        "\n",
        "> **Queue prompt:**\n",
        ">\n",
        "> do [#alpha]\n",
        ">\n",
        "> do [#beta]\n",
        "\n",
        "\n",
        "**Done.** Every branch is merged.\n",
        "- **check:** exit 0.\n",
        "\n",
        "**What landed**\n",
        "- alpha fixed.\n",
        "\n",
        "> **Queue prompt:** #gh-fix https://example.test/issues/274\n",
        "\n",
        "Fixed and closed (above).\n",
        "### Re: batch integrated \u{2014} opus-5-5 \u{b7} 2026-10-15T19:50-04:00\n",
        "\n",
        "**Done.** Every branch is merged.\n",
        "- **check:** exit 0.\n",
        "\n",
        "\u{276f} **What landed**\n",
        "- alpha fixed.\n",
        "\n",
        "> **Queue prompt:** #gh-fix https://example.test/issues/274\n",
        "\n",
        "\u{276f} Fixed and closed (above).\n",
        "<!-- agent:boundary:0710c595 -->\n",
        "<!-- /agent:exchange -->\n",
    );

    #[test]
    fn dedupe_matches_a_copy_modulo_binary_echo_and_prompt_prefixes() {
        assert_eq!(
            first_duplicate_response_heading(DONE_ID_ECHO_DUPLICATE).as_deref(),
            Some("### Re: batch integrated \u{2014} opus-5-5 \u{b7} 2026-10-15T19:50-04:00"),
        );
        let deduped = dedupe_responses(DONE_ID_ECHO_DUPLICATE);
        assert_eq!(
            deduped.matches("### Re: batch integrated").count(),
            1,
            "{deduped}"
        );
        assert!(
            !deduped.contains('\u{276f}'),
            "the prompt-prefixed copy is the one dropped:\n{deduped}"
        );
        assert!(
            deduped.contains("> do [#alpha]"),
            "the surviving copy is the first one:\n{deduped}"
        );
        assert!(
            deduped.contains("> **Queue prompt:** #gh-fix https://example.test/issues/274"),
            "the agent's own one-line quote survives:\n{deduped}"
        );
        assert!(
            deduped.ends_with("Fixed and closed (above).\n<!-- agent:boundary:0710c595 -->\n<!-- /agent:exchange -->\n"),
            "the exchange boundary marker survives the dedupe:\n{deduped}"
        );
        assert_eq!(dedupe_responses(&deduped), deduped, "dedupe is idempotent");
    }

    #[test]
    fn response_block_signature_ignores_only_binary_owned_decoration() {
        let with_echo = "### Re: x (HEAD)\n\n> **Queue prompt:**\n>\n> do [#a]\n\nBody.\n> **Queue prompt:** keep me\n";
        let prefixed =
            "### Re: x\n\u{276f} Body.\n> **Queue prompt:** keep me\n<!-- agent:boundary:abc -->\n";
        assert_eq!(
            response_block_signature(with_echo),
            response_block_signature(prefixed)
        );
        let one_line_quote_dropped = "### Re: x\nBody.\n";
        assert_ne!(
            response_block_signature(with_echo),
            response_block_signature(one_line_quote_dropped),
            "an agent-authored one-line quote is response content, not decoration"
        );
        let other_prose = "### Re: x\nA different body.\n> **Queue prompt:** keep me\n";
        assert_ne!(
            response_block_signature(with_echo),
            response_block_signature(other_prose)
        );
    }

    /// The relaxation must not merge genuinely different answers to the same head.
    #[test]
    fn dedupe_keeps_blocks_whose_prose_actually_differs() {
        let content = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: topic — opus-5\n",
            "\n",
            "> **Queue prompt:**\n",
            ">\n",
            "> do [#topic]\n",
            "\n",
            "First answer.\n",
            "\n",
            "### Re: topic — opus-5\n",
            "\n",
            "A materially different second answer.\n",
            "<!-- /agent:exchange -->\n",
        );

        let deduped = dedupe_responses(content);
        assert_eq!(
            deduped.matches("### Re: topic").count(),
            2,
            "different prose is not a duplicate, quote or no quote:\n{deduped}"
        );
    }

    #[test]
    fn dedupe_preserves_non_consecutive_duplicates() {
        let content = "### Re: Foo\nContent.\n### Re: Bar\nOther.\n### Re: Foo\nContent.\n";

        assert_eq!(dedupe_responses(content), content);
    }

    #[test]
    fn dedupe_treats_head_marker_as_transient() {
        let content = "\
### Re: Foo — gpt-5
Content.
<!-- agent:boundary:old -->
### Re: Foo — gpt-5 (HEAD)
Content.
<!-- agent:boundary:new -->
";

        assert_eq!(
            dedupe_responses(content),
            "### Re: Foo — gpt-5\nContent.\n<!-- agent:boundary:old -->\n"
        );
        assert_eq!(
            first_duplicate_response_heading(content).as_deref(),
            Some("### Re: Foo — gpt-5 (HEAD)")
        );
    }

    #[test]
    fn indexedheadpatchback_dedupe_keeps_the_canonical_indexed_response() {
        let content = concat!(
            "### Re: persisting latency — codex [#r-fdbb1cda0dd7]\n",
            "Response body.\n",
            "### Re: persisting latency — codex (HEAD)\n",
            "Response body.\n",
            "<!-- agent:boundary:latest -->\n",
        );

        let deduped = dedupe_responses(content);

        assert_eq!(
            deduped,
            concat!(
                "### Re: persisting latency — codex [#r-fdbb1cda0dd7]\n",
                "Response body.\n",
                "<!-- agent:boundary:latest -->\n",
            )
        );
        assert_eq!(deduped.matches("Response body.").count(), 1);
        assert_eq!(deduped.matches("agent:boundary:").count(), 1);
        assert!(!deduped.contains("(HEAD)"));
        assert_eq!(dedupe_responses(&deduped), deduped);
    }

    #[test]
    fn indexedheadpatchback_dedupe_keeps_the_indexed_response_in_reverse_order() {
        let content = concat!(
            "### Re: persisting latency — codex (HEAD)\n",
            "Response body.\n",
            "### Re: persisting latency — codex [#r-fdbb1cda0dd7]\n",
            "Response body.\n",
            "<!-- agent:boundary:latest -->\n",
        );

        let deduped = dedupe_responses(content);

        assert_eq!(deduped.matches("### Re: persisting latency").count(), 1);
        assert!(deduped.contains("[#r-fdbb1cda0dd7]"), "{deduped}");
        assert!(!deduped.contains("(HEAD)"), "{deduped}");
        assert_eq!(deduped.matches("Response body.").count(), 1);
        assert_eq!(deduped.matches("agent:boundary:").count(), 1);
    }

    #[test]
    fn classify_duplicate_replay_returns_committed_head_repair() {
        let current = "\
### Re: Foo — gpt-5
Content.
<!-- agent:boundary:old -->
### Re: Foo — gpt-5 (HEAD)
Content.
<!-- agent:boundary:late -->
";
        let head = "\
### Re: Foo — gpt-5
Content.
<!-- agent:boundary:committed -->
";

        let replay = classify_jb_cache_conflict_accept_duplicate_replay(current, head)
            .expect("duplicate replay should be classified");

        assert_eq!(replay.heading, "### Re: Foo — gpt-5 (HEAD)");
        assert_eq!(replay.deduped_content, head);
    }

    const HEAD_DOC: &str = "\
<!-- agent:exchange -->
do [#fix-thing]
### Re: fix thing — opus-4-8
Fixed it.
<!-- agent:boundary:88409761 -->
<!-- /agent:exchange -->
";

    #[test]
    fn overapplication_detects_boundary_wrapped_duplicate() {
        let current = "\
<!-- agent:exchange -->
do [#fix-thing]
### Re: fix thing — opus-4-8
Fixed it.
<!-- agent:boundary:88409761 -->
### Re: fix thing — opus-4-8
Fixed it.
<!-- agent:boundary:88409761 -->
<!-- /agent:exchange -->
";

        assert!(is_committed_response_overapplication(current, HEAD_DOC));
    }

    #[test]
    fn classify_late_ipc_overapplication_returns_committed_head_repair() {
        let current = "\
<!-- agent:exchange -->
do [#fix-thing]
### Re: fix thing — opus-4-8
Fixed it.
<!-- agent:boundary:88409761 -->
### Re: fix thing — opus-4-8
Fixed it.
<!-- agent:boundary:replayed -->
<!-- /agent:exchange -->
";

        let overapplication = classify_late_ipc_response_overapplication(current, HEAD_DOC)
            .expect("late IPC replay should be classified");

        assert_eq!(overapplication.remediated_content, HEAD_DOC);
    }

    #[test]
    fn whole_document_overapplication_restores_head_without_losing_distinct_content() {
        let first = HEAD_DOC.replace(
            "<!-- agent:boundary:88409761 -->",
            "<!-- agent:boundary:first -->",
        );
        let second = HEAD_DOC
            .replace(
                "<!-- agent:boundary:88409761 -->",
                "<!-- agent:boundary:second -->",
            )
            .replace("\n\n", "\n");
        let current = format!("{first}{second}");

        let overapplication = classify_late_ipc_response_overapplication(&current, HEAD_DOC)
            .expect("whole-document replay should be classified");
        assert_eq!(overapplication.remediated_content, HEAD_DOC);

        let distinct = format!(
            "{first}{}",
            second.replace("Fixed it.", "A new operator answer.")
        );
        assert!(
            classify_late_ipc_response_overapplication(&distinct, HEAD_DOC).is_none(),
            "distinct content in either replayed document must fail closed"
        );
    }

    #[test]
    fn overapplication_rejects_new_response_content() {
        let current = "\
<!-- agent:exchange -->
do [#fix-thing]
### Re: fix thing — opus-4-8
Fixed it.
<!-- agent:boundary:88409761 -->
### Re: a different answer — opus-4-8
New content.
<!-- agent:boundary:newone -->
<!-- /agent:exchange -->
";

        assert!(!is_committed_response_overapplication(current, HEAD_DOC));
    }

    #[test]
    fn stale_replay_detects_drifted_body_duplicate_of_committed_topic() {
        let current = "\
<!-- agent:exchange -->
do [#fix-thing]
### Re: fix thing — opus-4-8
Fixed it.
<!-- agent:boundary:88409761 -->
### Re: fix thing — opus-4-8 (HEAD)
Fixed it.
Note: stale draft paragraph the committed copy dropped.
<!-- agent:boundary:stale -->
<!-- /agent:exchange -->
";

        assert!(!is_committed_response_overapplication(current, HEAD_DOC));
        assert!(is_committed_response_replay_including_stale(
            current, HEAD_DOC
        ));
    }

    #[test]
    fn stale_replay_rejects_new_topic() {
        let current = "\
<!-- agent:exchange -->
do [#fix-thing]
### Re: fix thing — opus-4-8
Fixed it.
<!-- agent:boundary:88409761 -->
### Re: a brand new topic — opus-4-8
Genuinely new answer.
<!-- agent:boundary:newone -->
<!-- /agent:exchange -->
";

        assert!(!is_committed_response_replay_including_stale(
            current, HEAD_DOC
        ));
    }

    #[test]
    fn dedupe_collapses_prompt_prefixed_corrupted_duplicate() {
        let content = "\
### Re: fix thing — opus-4-8
❯ **Scope:** narrow.
❯ **Commits:** abc123.
### Re: fix thing — opus-4-8 (HEAD)
**Scope:** narrow.
**Commits:** abc123.
";

        let result = dedupe_responses(content);

        assert_eq!(result.matches("### Re: fix thing").count(), 1);
        assert!(!result.contains('❯'));
        assert_eq!(dedupe_responses(&result), result);
    }

    #[test]
    fn overapplication_rejects_lost_response() {
        let head = "\
<!-- agent:exchange -->
### Re: one — opus-4-8
First.
### Re: two — opus-4-8
Second.
<!-- agent:boundary:x -->
<!-- /agent:exchange -->
";
        let current = "\
<!-- agent:exchange -->
### Re: one — opus-4-8
First.
<!-- agent:boundary:x -->
<!-- /agent:exchange -->
";

        assert!(!is_committed_response_overapplication(current, head));
    }

    fn sample_completion_cell(response: &str) -> (String, String) {
        let cell = agent_doc_document::subagent_completion::cell_with_response(
            "subagent:sample",
            "[#sample] #fix-ci",
            "samplekey",
            response,
        )
        .expect("sample completion cell");
        let heading = agent_doc_document::subagent_completion::heading(
            "subagent:sample",
            "[#sample] #fix-ci",
        );
        (heading, cell)
    }

    #[test]
    fn repair_bodyless_subagent_completion_shell_removes_unique_uncaptured_heading() {
        let (heading, _) = sample_completion_cell("unused");
        let digest = format!(
            "{}{} -->",
            agent_doc_document::subagent_completion::RESPONSE_DIGEST_PREFIX,
            "ab".repeat(32)
        );
        let current = format!(
            "<!-- agent:exchange -->\n### Re: prior task — gpt-5\n\nPrior answer.\n\n{heading}\n{digest}\n<!-- agent:boundary:live -->\n<!-- /agent:exchange -->\n"
        );

        let repaired = repair_bodyless_subagent_completion_shells(&current);

        assert!(!repaired.contains(&heading), "{repaired}");
        assert!(!repaired.contains(&digest), "{repaired}");
        assert!(repaired.contains("Prior answer."), "{repaired}");
        assert!(
            repaired.contains("<!-- agent:boundary:live -->"),
            "{repaired}"
        );
        assert!(
            !repaired.contains("> **Subagent response:**"),
            "repair must not invent a worker response: {repaired}"
        );
        assert_eq!(
            repair_bodyless_subagent_completion_shells(&repaired),
            repaired
        );
    }

    #[test]
    fn repair_bodyless_subagent_completion_shell_drops_prefix_before_attested_cell() {
        let (heading, cell) = sample_completion_cell("Implemented the sample change.");
        let digest = cell.lines().nth(1).expect("digest line");
        let current = format!(
            "<!-- agent:exchange -->\n### Re: prior task — gpt-5\n\nPrior answer.\n\n{heading}\n{digest}\n{cell}\n<!-- agent:boundary:live -->\n<!-- /agent:exchange -->\n"
        );
        assert_eq!(current.matches(&heading).count(), 2);

        let repaired = repair_bodyless_subagent_completion_shells(&current);

        assert_eq!(repaired.matches(&heading).count(), 1, "{repaired}");
        assert_eq!(repaired.matches(digest).count(), 1, "{repaired}");
        assert!(
            repaired.contains("Implemented the sample change."),
            "{repaired}"
        );
        assert!(repaired.contains("Prior answer."), "{repaired}");
        assert!(
            repaired.contains("<!-- agent:boundary:live -->"),
            "{repaired}"
        );
        assert!(
            repaired.contains("<!-- agent-doc-subagent-completion key=samplekey -->"),
            "{repaired}"
        );
    }

    #[test]
    fn repair_bodyless_subagent_completion_shell_leaves_unproven_headings() {
        let (heading, cell) = sample_completion_cell("Implemented the sample change.");
        let legacy = format!(
            "{heading}\n{}\n",
            agent_doc_document::subagent_completion::marker("legacykey")
        );
        let operator = "<!-- agent:exchange -->\n### Re: unanswered task — gpt-5\n### Re: next task — gpt-5\n\nNext response.\n<!-- /agent:exchange -->\n";
        let prose = format!(
            "<!-- agent:exchange -->\n{heading}\nOperator note, not a binary cell.\n<!-- /agent:exchange -->\n"
        );
        let fenced = format!(
            "<!-- agent:exchange -->\n### Re: prior task — gpt-5\n\nPrior answer.\n\n```\n{heading}\n```\n<!-- /agent:exchange -->\n"
        );
        let attested = format!("<!-- agent:exchange -->\n{cell}\n<!-- /agent:exchange -->\n");
        let legacy_doc = format!("<!-- agent:exchange -->\n{legacy}<!-- /agent:exchange -->\n");

        assert_eq!(
            repair_bodyless_subagent_completion_shells(operator),
            operator,
            "a unique empty operator heading must stay"
        );
        assert_eq!(
            repair_bodyless_subagent_completion_shells(&prose),
            prose,
            "a completion heading with a prose body must stay"
        );
        assert_eq!(
            repair_bodyless_subagent_completion_shells(&fenced),
            fenced,
            "a fenced completion heading must stay"
        );
        assert_eq!(
            repair_bodyless_subagent_completion_shells(&attested),
            attested,
            "an attested cell must stay"
        );
        assert_eq!(
            repair_bodyless_subagent_completion_shells(&legacy_doc),
            legacy_doc,
            "a legacy heading-plus-marker cell must stay"
        );
    }
}
