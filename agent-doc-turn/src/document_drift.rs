//! Pure document-drift classifiers used by closeout/session-check policy.
//!
//! Callers own file, snapshot, git, and active-session IO. This module only
//! compares document text and classifies whether drift is prompt-bearing,
//! response-bearing, or metadata-only for turn closeout decisions.

use agent_doc_prompt_lines::text_line_looks_like_prompt_target;

pub fn exchange_has_new_appended_content(snapshot: &str, current: &str) -> bool {
    let Some(snapshot_exchange) = extract_normalized_exchange_body(snapshot) else {
        return false;
    };
    let Some(current_exchange) = extract_normalized_exchange_body(current) else {
        return false;
    };
    if current_exchange == snapshot_exchange {
        return false;
    }
    let snapshot_lines: Vec<&str> = snapshot_exchange.lines().collect();
    let current_lines: Vec<&str> = current_exchange.lines().collect();
    if current_lines.len() <= snapshot_lines.len() {
        return false;
    }
    for (i, line) in snapshot_lines.iter().enumerate() {
        if current_lines.get(i) != Some(line) {
            return false;
        }
    }
    let appended: String = current_lines[snapshot_lines.len()..].join("\n");
    if appended
        .lines()
        .map(str::trim)
        .any(crate::closeout_signal::is_exchange_response_heading)
    {
        return true;
    }
    if appended.lines().any(text_line_looks_like_prompt_target) {
        return false;
    }
    true
}

pub fn extract_normalized_exchange_body(doc: &str) -> Option<String> {
    let (_, body) = agent_doc_frontmatter::frontmatter::parse(doc).ok()?;
    let components = agent_doc_element::element::parse(body).ok()?;
    for component in &components {
        if component.name == "exchange" {
            return Some(component.content(body).to_string());
        }
    }
    None
}

pub fn exchange_only_promptless_content_drift(snapshot: &str, current: &str) -> bool {
    if snapshot == current {
        return true;
    }
    let Some(snapshot_masked) = mask_exchange_component_content(snapshot) else {
        return false;
    };
    let Some(current_masked) = mask_exchange_component_content(current) else {
        return false;
    };
    normalize_transient_markers(&snapshot_masked) == normalize_transient_markers(&current_masked)
}

pub fn active_session_drift_is_only_exchange_or_backlog_metadata(
    snapshot: &str,
    current: &str,
) -> bool {
    let Some(snapshot_masked) = mask_components_by_name(snapshot, &["exchange", "backlog"]) else {
        return false;
    };
    let Some(current_masked) = mask_components_by_name(current, &["exchange", "backlog"]) else {
        return false;
    };
    normalize_transient_markers(&snapshot_masked) == normalize_transient_markers(&current_masked)
}

pub fn promptless_comment_only_drift(snapshot: &str, current: &str) -> bool {
    if snapshot == current {
        return true;
    }
    normalize_transient_markers(&agent_doc_diff::strip_comments(snapshot))
        == normalize_transient_markers(&agent_doc_diff::strip_comments(current))
}

pub fn detect_bypassed_response_write_between(
    snapshot_doc: &str,
    current_doc: &str,
) -> Option<String> {
    let snap_norm = normalize_transient_markers(snapshot_doc);
    let cur_norm = normalize_transient_markers(current_doc);
    if cur_norm == snap_norm {
        return None;
    }
    if !crate::closeout_signal::has_new_response_heading_marker(&snap_norm, &cur_norm) {
        return None;
    }

    let diff_text = turn_unified_diff(&snap_norm, &cur_norm)?;

    // `#subagentcompletionfeedback`: a `### Re:` heading that opens a
    // binary-attested completion cell (completion heading grammar + fixed
    // attested response/legacy body + keyed marker) was written by `queue report-complete`, not
    // by an agent bypassing the write path. Recognize it structurally, by line
    // position in the current document, never by its prose.
    let mut feedback_headings =
        agent_doc_document::subagent_completion::completion_cell_heading_lines(&cur_norm);
    // `#exchangeresponseid`: so is an attested queue-response record, which a
    // queue strike writes for a response tree with no exchange response.
    feedback_headings
        .extend(agent_doc_document::queue_response_record::record_heading_lines(&cur_norm));
    // A retired completion cell kept as a hand-back record is the same
    // binary closeout. It has no digest; the heading grammar is the attestation.
    feedback_headings
        .extend(agent_doc_document::subagent_completion::handback_record_heading_lines(&cur_norm));
    // PreCompact can append several handoffs under the same title as claims change.
    feedback_headings.extend(
        agent_doc_document::queue_handoff_record::record_line_ranges(&cur_norm)
            .into_iter()
            .map(|range| range.start),
    );
    let mut found = None;
    for_each_turn_line_change(&snap_norm, &cur_norm, |tag, new_index, value| {
        if tag != similar::ChangeTag::Insert {
            return true;
        }
        let trimmed = value.trim();
        if crate::closeout_signal::is_binary_authored_recovery_diagnostic_heading(trimmed) {
            return true;
        }
        if new_index.is_some_and(|index| feedback_headings.contains(&index)) {
            return true;
        }
        if crate::closeout_signal::is_direct_response_patchback_heading(trimmed) {
            found = Some(
                agent_doc_diff::first_bare_prompt_prefix_target_before_marker(&diff_text, trimmed)
                    .map(|bare_target| {
                        format!("{trimmed} (bare prompt target missing `❯ `: {bare_target})")
                    })
                    .unwrap_or_else(|| trimmed.to_string()),
            );
            return false;
        }
        true
    });
    found
}

/// Whole-document line Myers above this many bytes is replaced by the changed
/// span. Admit and turn closeout must not wait on the size of the exchange.
const TURN_LINE_DIFF_MAX_BYTES: usize = 64 * 1024;

fn split_diff_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

/// `(head, old_end, new_end)` of the lines the shared head and tail do not cover.
fn changed_line_bounds(old: &[&str], new: &[&str]) -> (usize, usize, usize) {
    let mut head = 0usize;
    let shared = old.len().min(new.len());
    while head < shared && old[head] == new[head] {
        head += 1;
    }
    let mut old_end = old.len();
    let mut new_end = new.len();
    while old_end > head && new_end > head && old[old_end - 1] == new[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }
    (head, old_end, new_end)
}

/// Visit line changes. Documents at or under [`TURN_LINE_DIFF_MAX_BYTES`] use
/// the same whole-document `TextDiff` as before. Larger documents peel the
/// unchanged head and tail, then diff that span; a span that is still large
/// is anchored on lines unique to both sides instead of a character Myers.
pub(crate) fn for_each_turn_line_change(
    old: &str,
    new: &str,
    mut visit: impl FnMut(similar::ChangeTag, Option<usize>, &str) -> bool,
) {
    if old.len() <= TURN_LINE_DIFF_MAX_BYTES && new.len() <= TURN_LINE_DIFF_MAX_BYTES {
        let diff = similar::TextDiff::from_lines(old, new);
        for change in diff.iter_all_changes() {
            if !visit(change.tag(), change.new_index(), change.value()) {
                return;
            }
        }
        return;
    }
    let old_lines = split_diff_lines(old);
    let new_lines = split_diff_lines(new);
    let (head, old_end, new_end) = changed_line_bounds(&old_lines, &new_lines);
    let _ = emit_scoped_line_changes(
        &old_lines[head..old_end],
        &new_lines[head..new_end],
        head,
        &mut visit,
    );
}

fn emit_scoped_line_changes(
    old: &[&str],
    new: &[&str],
    index_base: usize,
    visit: &mut impl FnMut(similar::ChangeTag, Option<usize>, &str) -> bool,
) -> bool {
    let old_bytes: usize = old.iter().map(|line| line.len()).sum();
    let new_bytes: usize = new.iter().map(|line| line.len()).sum();
    if old_bytes <= TURN_LINE_DIFF_MAX_BYTES && new_bytes <= TURN_LINE_DIFF_MAX_BYTES {
        let old_text: String = old.concat();
        let new_text: String = new.concat();
        let diff = similar::TextDiff::from_lines(&old_text, &new_text);
        for change in diff.iter_all_changes() {
            let new_index = change.new_index().map(|index| index + index_base);
            if !visit(change.tag(), new_index, change.value()) {
                return false;
            }
        }
        return true;
    }
    emit_anchored_line_changes(old, new, index_base, visit)
}

fn emit_anchored_line_changes(
    old: &[&str],
    new: &[&str],
    index_base: usize,
    visit: &mut impl FnMut(similar::ChangeTag, Option<usize>, &str) -> bool,
) -> bool {
    let mut old_cursor = 0usize;
    let mut new_cursor = 0usize;
    for (old_index, new_index) in unique_increasing_anchors(old, new) {
        if !emit_line_gap(
            old, new, old_cursor, old_index, new_cursor, new_index, index_base, visit,
        ) {
            return false;
        }
        if !visit(
            similar::ChangeTag::Equal,
            Some(index_base + new_index),
            new[new_index],
        ) {
            return false;
        }
        old_cursor = old_index + 1;
        new_cursor = new_index + 1;
    }
    emit_line_gap(
        old,
        new,
        old_cursor,
        old.len(),
        new_cursor,
        new.len(),
        index_base,
        visit,
    )
}

fn emit_line_gap(
    old: &[&str],
    new: &[&str],
    old_start: usize,
    old_end: usize,
    new_start: usize,
    new_end: usize,
    index_base: usize,
    visit: &mut impl FnMut(similar::ChangeTag, Option<usize>, &str) -> bool,
) -> bool {
    if old_start == old_end && new_start == new_end {
        return true;
    }
    let old_gap = &old[old_start..old_end];
    let new_gap = &new[new_start..new_end];
    let old_bytes: usize = old_gap.iter().map(|line| line.len()).sum();
    let new_bytes: usize = new_gap.iter().map(|line| line.len()).sum();
    if old_bytes <= TURN_LINE_DIFF_MAX_BYTES && new_bytes <= TURN_LINE_DIFF_MAX_BYTES {
        return emit_scoped_line_changes(old_gap, new_gap, index_base + new_start, visit);
    }
    for line in old_gap {
        if !visit(similar::ChangeTag::Delete, None, line) {
            return false;
        }
    }
    for (offset, line) in new_gap.iter().enumerate() {
        if !visit(
            similar::ChangeTag::Insert,
            Some(index_base + new_start + offset),
            line,
        ) {
            return false;
        }
    }
    true
}

fn unique_increasing_anchors(old: &[&str], new: &[&str]) -> Vec<(usize, usize)> {
    use std::collections::HashMap;

    let mut old_counts: HashMap<&str, usize> = HashMap::new();
    let mut new_counts: HashMap<&str, usize> = HashMap::new();
    for line in old {
        *old_counts.entry(*line).or_default() += 1;
    }
    for line in new {
        *new_counts.entry(*line).or_default() += 1;
    }
    let mut old_at: HashMap<&str, usize> = HashMap::new();
    for (index, line) in old.iter().enumerate() {
        if old_counts.get(line) == Some(&1) && new_counts.get(line) == Some(&1) {
            old_at.insert(*line, index);
        }
    }
    let mut anchors = Vec::new();
    let mut last_old = -1isize;
    for (new_index, line) in new.iter().enumerate() {
        let Some(&old_index) = old_at.get(line) else {
            continue;
        };
        if (old_index as isize) <= last_old {
            continue;
        }
        anchors.push((old_index, new_index));
        last_old = old_index as isize;
    }
    anchors
}

fn turn_unified_diff(old: &str, new: &str) -> Option<String> {
    if old.len() <= TURN_LINE_DIFF_MAX_BYTES && new.len() <= TURN_LINE_DIFF_MAX_BYTES {
        return agent_doc_diff::unified_diff_from_contents(old, new);
    }
    let old_lines = split_diff_lines(old);
    let new_lines = split_diff_lines(new);
    let (head, old_end, new_end) = changed_line_bounds(&old_lines, &new_lines);
    let old_mid = &old_lines[head..old_end];
    let new_mid = &new_lines[head..new_end];
    let old_bytes: usize = old_mid.iter().map(|line| line.len()).sum();
    let new_bytes: usize = new_mid.iter().map(|line| line.len()).sum();
    if old_bytes <= TURN_LINE_DIFF_MAX_BYTES && new_bytes <= TURN_LINE_DIFF_MAX_BYTES {
        return agent_doc_diff::unified_diff_from_contents(&old_mid.concat(), &new_mid.concat());
    }
    let mut body = String::new();
    let mut any = false;
    let _ = emit_anchored_line_changes(old_mid, new_mid, 0, &mut |tag, _, line| {
        match tag {
            similar::ChangeTag::Insert => {
                any = true;
                body.push('+');
                body.push_str(line.trim_end_matches(['\r', '\n']));
                body.push('\n');
            }
            similar::ChangeTag::Delete => {
                any = true;
                body.push('-');
                body.push_str(line.trim_end_matches(['\r', '\n']));
                body.push('\n');
            }
            _ => {}
        }
        true
    });
    any.then(|| format!("--- snapshot\n+++ document\n@@\n{body}"))
}

pub fn mask_exchange_component_content(doc: &str) -> Option<String> {
    mask_components_by_name(doc, &["exchange"])
}

pub fn mask_components_by_name(doc: &str, names: &[&str]) -> Option<String> {
    let components = agent_doc_element::element::parse(doc).ok()?;
    let mut masked = doc.to_string();
    let mut saw_target = false;
    for component in components.iter().rev() {
        if !names.contains(&component.name.as_str()) {
            continue;
        }
        saw_target = true;
        masked.replace_range(component.open_end..component.close_start, "\n");
    }
    saw_target.then_some(masked)
}

fn normalize_transient_markers(doc: &str) -> String {
    agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(doc)
}

/// True when editor authority is exactly the committed projection plus one or
/// more transient response `(HEAD)` annotations. Git intentionally strips
/// those annotations, while the live editor may display them after closeout.
pub fn authority_is_committed_with_only_head_markers(authority: &str, committed: &str) -> bool {
    authority != committed
        && agent_doc_document::transient_markers::strip_head_markers(authority) == committed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_has_new_appended_content_requires_append_shape() {
        let snapshot = session_doc("original line\n");
        let response_append = session_doc("original line\n### Re: task - gpt-5\n\nDone.\n");
        let prompt_append = session_doc("original line\ndo #next\n");
        let replacement = session_doc("rewritten line\n");

        assert!(exchange_has_new_appended_content(
            &snapshot,
            &response_append
        ));
        assert!(!exchange_has_new_appended_content(
            &snapshot,
            &prompt_append
        ));
        assert!(!exchange_has_new_appended_content(&snapshot, &replacement));
    }

    #[test]
    fn active_session_drift_allows_answered_exchange_and_backlog_metadata() {
        let snapshot = concat!(
            "---\nagent_doc_session: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "Prompt text\n",
            "### Re: task - gpt-5\n\n",
            "Fixed.\n",
            "<!-- agent:boundary:old -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Pending / Not Built\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#34qd] old wording\n",
            "<!-- /agent:backlog -->\n",
        );
        let current = concat!(
            "---\nagent_doc_session: sid\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "Prompt text\n",
            "### Re: task - gpt-5 (HEAD)\n\n",
            "Fixed.\n",
            "<!-- agent:boundary:new -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Pending / Not Built\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#34qd] updated wording\n",
            "<!-- /agent:backlog -->\n",
        );

        assert!(active_session_drift_is_only_exchange_or_backlog_metadata(
            snapshot, current
        ));
    }

    #[test]
    fn bypassed_response_write_ignores_a_handback_record() {
        let head = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: pending — agent-doc\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n",
        );
        let with_handback = head.replace(
            "<!-- /agent:exchange -->",
            "### Re: Subagent hand-back: `subagent:work` for queue item “finish the row”\n> **Subagent response:**\n>\n> Pinned.\n<!-- /agent:exchange -->",
        );
        assert!(
            detect_bypassed_response_write_between(head, &with_handback).is_none(),
            "a retired hand-back is binary closeout, not a bypassed agent response"
        );
        let with_response = head.replace(
            "<!-- /agent:exchange -->",
            "### Re: operator answer — gpt-5\n\nSecret.\n<!-- /agent:exchange -->",
        );
        assert!(detect_bypassed_response_write_between(head, &with_response).is_some());
    }

    #[test]
    fn committed_head_marker_projection_is_directional() {
        let committed = "### Re: recovery — gpt-5\n\nDone.\n";
        let authority = "### Re: recovery — gpt-5 (HEAD)\n\nDone.\n";

        assert!(authority_is_committed_with_only_head_markers(
            authority, committed
        ));
        assert!(!authority_is_committed_with_only_head_markers(
            committed, authority
        ));
        assert!(!authority_is_committed_with_only_head_markers(
            "### Re: recovery — gpt-5 (HEAD)\n\nRewritten.\n",
            committed
        ));
    }

    #[test]
    fn promptless_comment_only_drift_ignores_ordinary_comments() {
        let snapshot = session_doc("body\n<!-- scratch -->\n");
        let current = session_doc("body\n");

        assert!(promptless_comment_only_drift(&snapshot, &current));
    }

    #[test]
    fn bypassed_response_write_reports_heading_and_bare_prompt_target() {
        let snapshot =
            "<!-- agent:exchange patch=append -->\n❯ Prior question?\n<!-- /agent:exchange -->\n";
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ Prior question?\n",
            "Why was this missed?\n",
            "### Re: test - gpt-5\n\n",
            "Body\n",
            "<!-- /agent:exchange -->\n",
        );

        let marker = detect_bypassed_response_write_between(snapshot, current).unwrap();

        assert!(marker.contains("### Re: test - gpt-5"));
        assert!(marker.contains("Why was this missed?"));
    }

    #[test]
    fn a_large_exchange_response_diff_does_not_myers_the_whole_document() {
        let mut snapshot =
            String::from("<!-- agent:exchange patch=append -->\nintro line that will change\n");
        let mut topic = 0usize;
        while snapshot.len() < 200_000 {
            topic += 1;
            snapshot.push_str(&format!(
                "### Re: history {topic} — gpt-5\n\nCommitted response {topic} stayed put.\n"
            ));
        }
        snapshot.push_str("tail line that will change\n<!-- /agent:exchange -->\n");
        assert!(snapshot.len() > 64 * 1024, "{}", snapshot.len());
        let current = snapshot
            .replacen("intro line that will change", "intro line CHANGED", 1)
            .replacen("tail line that will change", "tail line CHANGED", 1)
            .replacen(
                "<!-- /agent:exchange -->",
                "### Re: operator answer — gpt-5\n\nSecret.\n<!-- /agent:exchange -->",
                1,
            );
        let started = std::time::Instant::now();
        let marker = detect_bypassed_response_write_between(&snapshot, &current)
            .expect("the appended response is a bypass");
        let elapsed = started.elapsed();
        assert!(
            marker.contains("### Re: operator answer — gpt-5"),
            "{marker}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "turn diff took {elapsed:?}"
        );
        let patch = crate::response_replay::extract_visible_response_patch_between(
            &snapshot, &current, false,
        )
        .expect("the response patch is the inserted heading");
        assert!(patch.contains("### Re: operator answer — gpt-5"), "{patch}");
    }

    #[test]
    fn bypassed_response_write_ignores_identity_neutral_response_heading_id() {
        let snapshot = session_doc("### Re: task — gpt-5\n\nDone.\n");
        let current = session_doc("### Re: task — gpt-5 [#r-0123456789ab]\n\nDone.\n");

        assert_eq!(
            detect_bypassed_response_write_between(&snapshot, &current),
            None
        );
    }

    #[test]
    fn bypassed_response_write_still_reports_new_heading_with_response_id() {
        let snapshot = session_doc("### Re: earlier — gpt-5\n\nDone.\n");
        let current = session_doc(concat!(
            "### Re: earlier — gpt-5\n\nDone.\n\n",
            "### Re: bypassed — gpt-5 [#r-0123456789ab]\n\n",
            "This response bypassed the write boundary.\n",
        ));

        assert_eq!(
            detect_bypassed_response_write_between(&snapshot, &current).as_deref(),
            Some("### Re: bypassed — gpt-5 [#r-0123456789ab]")
        );
    }

    /// `#exchangeresponseid`: a strike's attested queue-response record is
    /// binary-owned, not a bypassed response; an edited one is ordinary text.
    #[test]
    fn a_queue_response_record_is_not_a_bypassed_response_write() {
        let snapshot = session_doc("### Re: earlier — gpt-5\n\nDone.\n");
        let record = agent_doc_document::queue_response_record::record(
            "#justdoit",
            "[#r-0123456789ab]",
            &["- **Summary:** Applied the edits.".to_string()],
        )
        .unwrap();
        let current = session_doc(&format!("### Re: earlier — gpt-5\n\nDone.\n\n{record}\n"));
        assert_eq!(
            detect_bypassed_response_write_between(&snapshot, &current),
            None
        );

        let edited = current.replace("Applied", "Reverted");
        assert!(detect_bypassed_response_write_between(&snapshot, &edited).is_some());
    }

    #[test]
    fn a_nested_queue_response_with_prompt_echo_keeps_the_patchback_guard_on_real_responses() {
        let snapshot = session_doc("### Re: earlier — gpt-5\n\nDone.\n");
        let record = agent_doc_document::queue_response_record::record(
            "#review",
            "[#r-0123456789ab]",
            &["- **Summary:** Reviewed the change.".to_string()],
        )
        .unwrap();
        let (heading, digest_and_body) = record.split_once('\n').unwrap();
        let current = session_doc(&format!(
            "### Re: earlier — gpt-5\n\nDone.\n\n{heading}\n\n> **Queue prompt:**\n>\n> Verify the feature: #review\n\n{digest_and_body}\n"
        ));
        assert_eq!(
            detect_bypassed_response_write_between(&snapshot, &current),
            None
        );

        let bypass = "### Re: A manual answer — gpt-5";
        let mixed = current.replace(
            "<!-- /agent:exchange -->",
            &format!("\n{bypass}\n\nA direct response.\n<!-- /agent:exchange -->"),
        );
        assert_eq!(
            detect_bypassed_response_write_between(&snapshot, &mixed).as_deref(),
            Some(bypass)
        );
    }

    #[test]
    fn bypassed_response_write_ignores_non_response_local_drift() {
        let snapshot = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "After.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older - gpt-5\n\n",
            "Completed.\n",
            "<!-- /agent:exchange -->\n",
        );
        let current = concat!(
            "---\nagent_doc_session: test\nagent_doc_format: template\n---\n\n",
            "## Status\n\n",
            "<!-- agent:status patch=replace -->\n",
            "After. Tuned manually.\n",
            "<!-- /agent:status -->\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older - gpt-5\n\n",
            "Completed.\n",
            "<!-- /agent:exchange -->\n",
        );

        assert_eq!(
            detect_bypassed_response_write_between(snapshot, current),
            None
        );
    }

    /// `#subagentcompletionfeedback`: a binary-attested completion cell is not
    /// a direct patchback, but the same heading words without an attested response
    /// and keyed marker still are.
    #[test]
    fn bypassed_response_write_exempts_only_binary_attested_completion_cells() {
        let snapshot = session_doc("### Re: older — gpt-5\n\nDone.\n");
        let cell = agent_doc_document::subagent_completion::cell("subagent:a", "finish a", "k1");
        let current = session_doc(&format!("### Re: older — gpt-5\n\nDone.\n\n{cell}\n"));
        assert_eq!(
            detect_bypassed_response_write_between(&snapshot, &current),
            None
        );

        let forged = session_doc(concat!(
            "### Re: older — gpt-5\n\nDone.\n\n",
            "### Re: Subagent completed: `subagent:a` returned work for queue item “finish a” — agent-doc\n\n",
            "I wrote this directly.\n",
        ));
        assert!(
            detect_bypassed_response_write_between(&snapshot, &forged)
                .is_some_and(|marker| marker.contains("Subagent completed"))
        );
    }

    /// `#committed-cycle-completion-heading-drift`: replacing a binary completion
    /// cell can make an unchanged durable response look inserted to a line diff
    /// when projection ordering moves it. The completion cell must not open the
    /// response-heading gate in the first place.
    #[test]
    fn bypassed_response_write_ignores_moved_durable_response_during_completion_replacement() {
        let old_cell = agent_doc_document::subagent_completion::cell_with_response(
            "subagent:old",
            "old delegated work",
            "old-key",
            "Old worker result.",
        )
        .unwrap();
        let new_item = "new delegated work";
        let new_cell = agent_doc_document::subagent_completion::cell_with_response(
            "subagent:new",
            new_item,
            "new-key",
            "New worker result.",
        )
        .unwrap()
        .replacen(
            "\n<!-- agent-doc-subagent-response",
            &format!(
                "\n\n> **Queue prompt:**\n>\n> {new_item} ⟦local⟧\n\n<!-- agent-doc-subagent-response"
            ),
            1,
        );
        let durable = "### Re: recovered response — gpt-5\n\nThe cycle is committed.\n";
        let snapshot = session_doc(&format!("{durable}\n{old_cell}\n"));
        let current = session_doc(&format!("{new_cell}\n\n{durable}"));

        assert_eq!(
            detect_bypassed_response_write_between(&snapshot, &current),
            None
        );
    }

    fn session_doc(exchange_body: &str) -> String {
        format!(
            concat!(
                "---\n",
                "agent_doc_session: sid\n",
                "agent_doc_format: template\n",
                "---\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "{}",
                "<!-- /agent:exchange -->\n"
            ),
            exchange_body
        )
    }
}
