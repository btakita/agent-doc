//! Pure template response materialization policy.

use anyhow::{Result, bail};

use crate::PatchBlock;

pub(crate) fn markdown_fence_marker(line: &str) -> Option<(u8, usize, bool)> {
    let indent = line.bytes().take_while(|byte| *byte == b' ').count();
    if indent > 3 {
        return None;
    }
    let trimmed = &line[indent..];
    let marker = *trimmed.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let len = trimmed.bytes().take_while(|byte| *byte == marker).count();
    (len >= 3).then_some((marker, len, trimmed[len..].trim().is_empty()))
}

/// Canonicalize response-cell heading depth in assistant-owned response text.
///
/// `agent:exchange` is a level-two document component, so a response cell is
/// always a level-three `### Re:` section. Harness models occasionally emit
/// `## Re:` (or a deeper `#### Re:` variant); accepting that text verbatim
/// either promotes one response to a document peer or makes response-node
/// parsing disagree with closeout validation.
///
/// The same pass also keeps the `#timestampresponseheader` invariant that a
/// response heading holds exactly ONE spaced em dash, between the topic and the
/// `model · timestamp` attribution. The parsers that read the heading disagree
/// about which dash bounds the attribution (three take the first, the
/// post-commit attribution strip takes the last), so a topic that itself
/// contains a spaced em dash would be read two different ways. The attribution
/// is always the text after the LAST spaced em dash, so every earlier one is
/// topic text and becomes a spaced en dash (see
/// [`canonicalize_response_heading_topic_dashes`]).
///
/// This function is intentionally scoped to a captured/generated response. It
/// is not a document-wide repair and therefore never rewrites an operator's
/// existing headings. Markdown fenced examples are kept byte-for-byte.
pub fn canonicalize_owned_response_heading_depth(response: &str) -> String {
    fn canonical_response_heading(line: &str) -> Option<String> {
        let indent = line.bytes().take_while(|byte| *byte == b' ').count();
        if indent > 3 {
            return None;
        }
        let trimmed = &line[indent..];
        let hashes = trimmed.bytes().take_while(|byte| *byte == b'#').count();
        if !(2..=6).contains(&hashes) || !trimmed[hashes..].starts_with(" Re:") {
            return None;
        }
        let title = &trimmed[hashes..];
        let dashes_fixed = canonicalize_response_heading_topic_dashes(title);
        if hashes == 3 && dashes_fixed.is_none() {
            return None;
        }
        Some(format!(
            "{}###{}",
            &line[..indent],
            dashes_fixed.as_deref().unwrap_or(title)
        ))
    }

    let mut out = String::with_capacity(response.len());
    let mut fence: Option<(u8, usize)> = None;
    let mut changed = false;
    for segment in response.split_inclusive('\n') {
        let (line, newline) = segment
            .strip_suffix('\n')
            .map_or((segment, ""), |line| (line, "\n"));
        if let Some((marker, minimum_len)) = fence {
            out.push_str(line);
            out.push_str(newline);
            if let Some((candidate, len, only_marker)) = markdown_fence_marker(line)
                && candidate == marker
                && len >= minimum_len
                && only_marker
            {
                fence = None;
            }
            continue;
        }
        if let Some((marker, len, _)) = markdown_fence_marker(line) {
            fence = Some((marker, len));
            out.push_str(line);
            out.push_str(newline);
            continue;
        }
        if let Some(canonical) = canonical_response_heading(line) {
            out.push_str(&canonical);
            changed = true;
        } else {
            out.push_str(line);
        }
        out.push_str(newline);
    }
    if changed { out } else { response.to_string() }
}

/// The spaced em dash that separates a `### Re:` topic from its attribution
/// (`agent_doc_turn::response_text::RESPONSE_TOPIC_ATTRIBUTION_SEPARATOR`).
const RESPONSE_TOPIC_ATTRIBUTION_SEPARATOR: &str = " \u{2014} ";
/// What a spaced em dash inside a response topic becomes.
const RESPONSE_TOPIC_INNER_DASH: &str = " \u{2013} ";

/// `#timestampresponseheader`: rewrite every spaced em dash in a response
/// heading except the last one, which bounds the attribution, as a spaced en
/// dash. Returns `None` when the heading already holds at most one.
///
/// Example: `Re: Subagent completed: `x` — orphan error — opus-5-5 · <ts>`
/// becomes `Re: Subagent completed: `x` – orphan error — opus-5-5 · <ts>`.
pub fn canonicalize_response_heading_topic_dashes(heading: &str) -> Option<String> {
    let last = heading.rfind(RESPONSE_TOPIC_ATTRIBUTION_SEPARATOR)?;
    let topic = &heading[..last];
    if !topic.contains(RESPONSE_TOPIC_ATTRIBUTION_SEPARATOR) {
        return None;
    }
    Some(format!(
        "{}{}",
        topic.replace(
            RESPONSE_TOPIC_ATTRIBUTION_SEPARATOR,
            RESPONSE_TOPIC_INNER_DASH
        ),
        &heading[last..]
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateResponseWriteProof {
    pub explicit_components: Vec<String>,
    pub unmatched_len: usize,
}

impl TemplateResponseWriteProof {
    pub fn has_real_body(&self) -> bool {
        !self.explicit_components.is_empty() || self.unmatched_len > 0
    }
}

pub fn template_response_write_proof(
    patches: &[PatchBlock],
    unmatched: &str,
) -> TemplateResponseWriteProof {
    TemplateResponseWriteProof {
        explicit_components: patches
            .iter()
            .filter(|patch| patch.name != "frontmatter")
            .filter(|patch| patch.name != agent_doc_element::recap::RECAP_COMPONENT)
            .filter(|patch| !agent_doc_element::element::is_backlog_component(&patch.name))
            .filter(|patch| !agent_doc_element::element::is_review_component(&patch.name))
            .filter(|patch| !patch.content.trim().is_empty())
            .map(|patch| patch.name.clone())
            .collect(),
        unmatched_len: unmatched.trim().len(),
    }
}

pub fn ensure_template_response_write_proof(patches: &[PatchBlock], unmatched: &str) -> Result<()> {
    let proof = template_response_write_proof(patches, unmatched);
    if proof.has_real_body() {
        return Ok(());
    }

    anyhow::bail!(
        "template response contains no real response-body write — include at least one non-empty response patch or non-empty unmatched response body"
    );
}

pub fn ensure_strict_template_response_heading(
    patches: &[PatchBlock],
    unmatched: &str,
) -> Result<()> {
    if template_response_has_heading(patches, unmatched) {
        return Ok(());
    }

    anyhow::bail!(
        "strict template closeout response must include a `### Re:` response heading in `patch:exchange` or unmatched response body"
    );
}

/// Strict template closeout is an exact protocol boundary: a free-form capture
/// is too ambiguous to distinguish response materialization from a malformed
/// transcript. Require a parsed patch block so both opening and closing markers
/// were present before any pending state or document mutation is recorded.
pub fn ensure_strict_template_patch_markers(
    template_mode: bool,
    parsed_marker_count: usize,
    patches: &[PatchBlock],
    unmatched: &str,
) -> Result<()> {
    if !template_mode
        || parsed_marker_count > 0
        || !patches.is_empty()
        || unmatched.trim().is_empty()
    {
        return Ok(());
    }
    anyhow::bail!(
        "strict template closeout response must wrap its response in matching `<!-- patch:exchange -->` and `<!-- /patch:exchange -->` markers"
    );
}

/// Refusal for an agent-authored strict template closeout that has no recap
/// (`#agentrecap`). Binary-owned replay does not call this: a Stop hook can
/// capture only `patch:exchange`, and requiring a recap there would strand
/// the turn.
pub const MISSING_STRICT_TEMPLATE_RECAP: &str = "strict template closeout requires a non-blank `<!-- patch:recap -->` ... `<!-- /patch:recap -->` block beside the exchange (see runbooks/recap.md); a missing or blank recap is refused before capture";

pub fn refuse_missing_strict_template_recap(patches: &[PatchBlock]) -> Result<()> {
    if crate::recap_patch_body(patches).is_none() {
        bail!("{MISSING_STRICT_TEMPLATE_RECAP}");
    }
    Ok(())
}

/// Refusal for an agent-authored strict template closeout whose recap counts
/// queue rows without naming each by id (`#recapids`): `- 4 decisions for
/// you: …` with fewer than four `[#…]` ids. Like
/// [`refuse_missing_strict_template_recap`], binary-owned replay does not
/// call this, so an already captured response still lands. A closeout with no
/// recap is left to that refusal.
pub fn refuse_strict_template_recap_without_row_ids(patches: &[PatchBlock]) -> Result<()> {
    let Some(recap) = crate::recap_patch_body(patches) else {
        return Ok(());
    };
    let findings = agent_doc_element::recap::recap_row_id_findings(recap);
    if findings.is_empty() {
        return Ok(());
    }
    let details = findings
        .iter()
        .map(|finding| format!("- {finding}"))
        .collect::<Vec<_>>()
        .join("\n");
    bail!(
        "strict template closeout recap counts queue rows without naming them; it is refused before capture:\n{details}"
    );
}

/// Advisories for a strict closeout's recap (`#agentrecap`).
///
/// A missing or blank recap is an advisory only on paths that do not require
/// one (binary-owned replay). Format findings stay advisory on every path:
/// they never refuse a closeout. Agent-authored template closeouts refuse a
/// missing recap through [`refuse_missing_strict_template_recap`] before these
/// advisories run.
pub fn recap_closeout_advisories(patches: &[PatchBlock]) -> Vec<String> {
    let Some(recap) = crate::recap_patch_body(patches) else {
        return vec![
            "this closeout carries no `patch:recap`, so the previous recap stays in place; see runbooks/recap.md"
                .to_string(),
        ];
    };
    agent_doc_element::recap::recap_format_findings(recap)
        .iter()
        .map(|finding| format!("{finding}; see runbooks/recap.md"))
        .collect()
}

/// Normalize the retired `agent:patch:*` wrapper only while replaying an
/// already-durable closeout capture.
///
/// New closeouts must still use the strict `patch:*` protocol and fail before
/// capture when they do not. This narrow compatibility step prevents an older
/// malformed capture from becoming an unrecoverable retry loop: it accepts only
/// complete marker-only payloads with a real exchange response and never
/// rewrites prose or partial markers.
pub fn normalize_retained_legacy_patch_markers(response: &str) -> Option<String> {
    if response.contains("<!-- patch:") || !response.contains("<!-- agent:patch:") {
        return None;
    }

    fn normalize_marker_line(line: &str) -> Option<String> {
        let (closing, rest) = line
            .strip_prefix("<!-- /agent:patch:")
            .map(|rest| (true, rest))
            .or_else(|| {
                line.strip_prefix("<!-- agent:patch:")
                    .map(|rest| (false, rest))
            })?;
        let name = rest.strip_suffix(" -->")?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return None;
        }
        Some(if closing {
            format!("<!-- /patch:{name} -->")
        } else {
            format!("<!-- patch:{name} -->")
        })
    }

    let mut normalized = String::with_capacity(response.len());
    let mut changed = false;
    for segment in response.split_inclusive('\n') {
        let (line, newline) = if let Some(line) = segment.strip_suffix("\r\n") {
            (line, "\r\n")
        } else if let Some(line) = segment.strip_suffix('\n') {
            (line, "\n")
        } else {
            (segment, "")
        };
        if let Some(marker) = normalize_marker_line(line) {
            normalized.push_str(&marker);
            normalized.push_str(newline);
            changed = true;
        } else {
            normalized.push_str(segment);
        }
    }
    if !changed {
        return None;
    }

    let (patches, unmatched) = crate::parse_patches(&normalized).ok()?;
    if !unmatched.trim().is_empty()
        || !patches.iter().any(|patch| {
            patch.name == "exchange" && response_text_has_heading(patch.content.as_str())
        })
    {
        return None;
    }
    Some(normalized)
}

pub fn ensure_strict_template_response_heading_for_current_doc(
    current_content: &str,
    patches: &[PatchBlock],
    unmatched: &str,
) -> Result<()> {
    match ensure_strict_template_response_heading(patches, unmatched) {
        Ok(()) => Ok(()),
        Err(_)
            if live_exchange_tail_proves_streamed_response_heading(
                current_content,
                patches,
                unmatched,
            ) =>
        {
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub fn template_response_has_heading(patches: &[PatchBlock], unmatched: &str) -> bool {
    response_text_has_heading(unmatched)
        || patches.iter().any(|patch| {
            patch.name == "exchange"
                && !patch.content.trim().is_empty()
                && response_text_has_heading(&patch.content)
        })
}

pub fn live_exchange_tail_proves_streamed_response_heading(
    current_content: &str,
    patches: &[PatchBlock],
    unmatched: &str,
) -> bool {
    if !unmatched.trim().is_empty() {
        return false;
    }

    let mut non_empty = patches
        .iter()
        .filter(|patch| !patch.content.trim().is_empty());
    let Some(patch) = non_empty.next() else {
        return false;
    };
    if non_empty.next().is_some() || patch.name != "exchange" {
        return false;
    }

    let Ok(components) = agent_doc_element::element::parse(current_content) else {
        return false;
    };
    let Some(exchange) = components
        .iter()
        .rev()
        .find(|component| component.name == "exchange")
    else {
        return false;
    };
    let exchange_content = exchange.content(current_content);
    let Some(tail_start) = offset_after_last_prompt_line(exchange_content) else {
        return false;
    };

    response_text_has_heading(&exchange_content[tail_start..])
}

pub fn offset_after_last_prompt_line(text: &str) -> Option<usize> {
    let mut offset = 0usize;
    let mut last = None;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with('❯') {
            last = Some(offset + line.len());
        }
        offset += line.len();
    }
    last
}

pub fn response_text_has_heading(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("### Re:")
            || trimmed.starts_with("#### Re:")
            || trimmed.starts_with("##### Re:")
            || trimmed.starts_with("###### Re:")
            || trimmed.starts_with("## Re:")
    })
}

/// Canonicalize a semantically complete strict-closeout response before it is
/// captured. This is the production owner of response-heading materialization:
/// agents author model attribution and timestamps from the preflight contract,
/// while this function preserves a canonical H3 heading byte-for-byte on the
/// write path. Agents often use a descriptive leading heading such as `### Plan:`;
/// requiring a retry solely to rename that heading creates a new closeout attempt
/// without adding response information.
///
/// Existing canonical `### Re:` headings are preserved byte-for-byte. An
/// assistant-owned `## Re:` or `#### Re:` through `###### Re:` heading is
/// normalized to H3 outside code fences. A leading Markdown heading in
/// `patch:exchange` (or unmatched response text) is relabeled, while
/// body-only prose receives a small canonical heading. Empty response shells and
/// non-exchange patchbacks are left untouched so the ordinary strict validators
/// still reject them.
pub fn canonicalize_strict_closeout_response_heading(response: &str) -> String {
    let normalized = normalize_fully_escaped_exchange_patch(response);
    let response = normalized.as_deref().unwrap_or(response);
    let heading_depth_normalized = canonicalize_owned_response_heading_depth(response);
    let response = heading_depth_normalized.as_str();
    if response.trim().is_empty() || response_text_has_heading(response) {
        return response.to_string();
    }

    let exchange_open = "<!-- patch:exchange";
    let any_patch_open = "<!-- patch:";
    if let Some(open_start) = response.find(exchange_open) {
        let Some(marker_end_rel) = response[open_start..].find("-->") else {
            return response.to_string();
        };
        let body_start = open_start + marker_end_rel + 3;
        let body_end = response[body_start..]
            .find("<!-- /patch:exchange -->")
            .map(|offset| body_start + offset)
            .unwrap_or(response.len());
        return canonicalize_response_region(response, body_start, body_end);
    }
    if response.contains(any_patch_open) {
        return response.to_string();
    }
    canonicalize_response_region(response, 0, response.len())
}

/// Recover a shell-quoted strict-template response whose line endings reached
/// stdin as literal `\n` / `\r\n` sequences.
///
/// The repair is deliberately narrow: the original input must be one physical
/// line, and decoding must produce exactly one complete exchange patch with no
/// unmatched text and a real response heading. This keeps ordinary prose and
/// already-multiline examples containing literal escape sequences byte-exact.
fn normalize_fully_escaped_exchange_patch(response: &str) -> Option<String> {
    if response.contains('\n') || response.contains('\r') || !response.contains("\\n") {
        return None;
    }

    let decoded = decode_escaped_line_endings(response);
    let (patches, unmatched) = crate::parse_patches(&decoded).ok()?;
    let [patch] = patches.as_slice() else {
        return None;
    };
    if patch.name != "exchange"
        || !unmatched.trim().is_empty()
        || !response_text_has_heading(&patch.content)
    {
        return None;
    }
    Some(decoded)
}

fn decode_escaped_line_endings(response: &str) -> String {
    let mut decoded = String::with_capacity(response.len());
    let mut chars = response.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\\' {
            decoded.push(character);
            continue;
        }

        let mut slash_count = 1usize;
        while chars.peek() == Some(&'\\') {
            chars.next();
            slash_count += 1;
        }
        for _ in 0..slash_count / 2 {
            decoded.push('\\');
        }
        let escaped_line_ending = slash_count % 2 == 1 && matches!(chars.peek(), Some('n' | 'r'));
        if escaped_line_ending {
            match chars.next() {
                Some('n') => decoded.push('\n'),
                Some('r') => decoded.push('\r'),
                _ => unreachable!("peeked escaped line ending"),
            }
        } else {
            if slash_count % 2 == 1 {
                decoded.push('\\');
            }
        }
    }
    decoded
}

fn canonicalize_response_region(response: &str, start: usize, end: usize) -> String {
    let region = &response[start..end];
    let Some(non_whitespace) = region.find(|character: char| !character.is_whitespace()) else {
        return response.to_string();
    };
    let content_start = start + non_whitespace;
    let line_end = response[content_start..end]
        .find('\n')
        .map(|offset| content_start + offset)
        .unwrap_or(end);
    let first_line = response[content_start..line_end].trim_end_matches('\r');

    let replacement = markdown_heading_title(first_line)
        .map(|title| format!("### Re: {title}"))
        .unwrap_or_else(|| format!("### Re: Response\n\n{first_line}"));

    let mut canonical = String::with_capacity(response.len() + replacement.len());
    canonical.push_str(&response[..content_start]);
    canonical.push_str(&replacement);
    canonical.push_str(&response[line_end..]);
    canonical
}

fn markdown_heading_title(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&hashes) || trimmed.as_bytes().get(hashes) != Some(&b' ') {
        return None;
    }
    let title = trimmed[hashes + 1..].trim();
    (!title.is_empty()).then_some(title)
}

/// Extract `### Re:` response headings from a slice of template patch blocks.
///
/// Used by late-fallback gates to decide whether an "already committed"
/// cycle's state belongs to the incoming response or to a different operation
/// that landed mid-turn. Only the leading `### Re: ...` line of each patch's
/// content is considered. Section bodies and subheadings are ignored so callers
/// can compare against HEAD content without false positives from common
/// boilerplate.
pub fn extract_response_headings_from_patches(patches: &[PatchBlock]) -> Vec<String> {
    let mut out = Vec::new();
    for patch in patches {
        for line in patch.content.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("### Re:") {
                out.push(trimmed.to_string());
                break;
            }
        }
    }
    out
}

pub fn same_ignoring_trailing_newlines(left: &str, right: &str) -> bool {
    left.trim_end_matches('\n') == right.trim_end_matches('\n')
}

pub fn serialize_template_response(patches: &[PatchBlock], unmatched: &str) -> String {
    let mut out = String::new();
    for patch in patches {
        out.push_str("<!-- patch:");
        out.push_str(&patch.name);
        if !patch.attrs.is_empty() {
            let mut attrs: Vec<_> = patch.attrs.iter().collect();
            attrs.sort_by_key(|(left, _)| *left);
            for (key, value) in attrs {
                out.push(' ');
                out.push_str(key);
                out.push_str("=\"");
                out.push_str(&value.replace('"', "&quot;"));
                out.push('"');
            }
        }
        out.push_str(" -->\n");
        out.push_str(&patch.content);
        if !patch.content.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("<!-- /patch:");
        out.push_str(&patch.name);
        out.push_str(" -->\n");
    }
    if !unmatched.trim().is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(unmatched.trim());
        out.push('\n');
    }
    out
}

pub fn response_materialization_probe(patches: &[PatchBlock], unmatched: &str) -> String {
    let mut selected = patches
        .iter()
        .filter(|patch| patch.name == "exchange")
        .cloned()
        .collect::<Vec<_>>();
    let selected_exchange = !selected.is_empty();
    if selected.is_empty() && unmatched.trim().is_empty() {
        selected = patches
            .iter()
            .filter(|patch| patch.name != "frontmatter")
            .filter(|patch| !agent_doc_element::element::is_backlog_component(&patch.name))
            .filter(|patch| !agent_doc_element::element::is_review_component(&patch.name))
            .cloned()
            .collect();
    }
    let probe_unmatched = if selected_exchange { "" } else { unmatched };
    materialized_template_response(&selected, probe_unmatched)
}

pub fn response_materialization_probe_from_response(response: &str) -> String {
    let probe = match crate::parse_patches(response) {
        Ok((mut patches, mut unmatched)) => {
            // Materialization must compare against the exact representation the
            // writer places in the document. Agent component examples are
            // escaped before patch application; probing the unsanitized response
            // makes an already-visible response look absent and can replay it.
            crate::sanitize::sanitize_patches(&mut patches);
            crate::sanitize::sanitize_unmatched(&mut unmatched);
            response_materialization_probe(&patches, &unmatched)
        }
        Err(_) => crate::sanitize::sanitize_component_tags(response),
    };
    agent_doc_document::transient_markers::strip_guard_markers(&probe)
}

pub fn strip_partial_response_materialization_from_exchange(
    content: &str,
    response: &str,
) -> Option<String> {
    let headings = response
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("### Re:"))
        .collect::<Vec<_>>();
    if headings.is_empty() {
        return None;
    }

    let components = agent_doc_element::element::parse(content).ok()?;
    let exchange = components
        .iter()
        .find(|component| component.name == "exchange")?;
    let exchange_body = &content[exchange.open_end..exchange.close_start];
    let mut repaired_exchange = String::with_capacity(exchange_body.len());
    let mut removed = false;
    let mut skipping_partial = false;

    for segment in exchange_body.split_inclusive('\n') {
        let line = segment.trim_end_matches('\n');
        let trimmed = line.trim();
        let is_target_response_heading = headings.contains(&trimmed);
        let is_structural_boundary = trimmed.starts_with("<!-- agent:boundary:")
            || trimmed.starts_with("<!-- /agent:")
            || trimmed.starts_with("<!-- agent:");
        let is_other_response_heading =
            trimmed.starts_with("### Re:") && !is_target_response_heading;
        let is_user_prompt_line = trimmed.starts_with('❯');

        if skipping_partial
            && (is_structural_boundary || is_other_response_heading || is_user_prompt_line)
        {
            skipping_partial = false;
        }

        if is_target_response_heading {
            skipping_partial = true;
            removed = true;
            continue;
        }

        if skipping_partial {
            removed = true;
            continue;
        }

        repaired_exchange.push_str(segment);
    }

    if !removed {
        return None;
    }

    let mut repaired = String::with_capacity(content.len());
    repaired.push_str(&content[..exchange.open_end]);
    repaired.push_str(&repaired_exchange);
    repaired.push_str(&content[exchange.close_start..]);
    Some(repaired)
}

pub fn materialized_template_response(patches: &[PatchBlock], unmatched: &str) -> String {
    let mut out = String::new();
    for patch in patches {
        push_materialization_segment(&mut out, &patch.content);
    }
    push_materialization_segment(&mut out, unmatched);
    out
}

pub fn push_materialization_segment(out: &mut String, segment: &str) {
    let segment = segment.trim_matches(|c| c == '\n' || c == '\r');
    if segment.trim().is_empty() {
        return;
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(segment);
    out.push('\n');
}

pub fn reject_marker_response_with_zero_patches(
    marker_count: usize,
    patch_count: usize,
) -> Result<()> {
    if patch_count == 0 && marker_count > 0 {
        anyhow::bail!(
            "template patchback parsed zero patches despite {marker_count} patch marker(s); refusing to capture a malformed response"
        );
    }
    Ok(())
}

/// GH 90 — decide, from the response bytes alone, whether a response can EVER
/// land, so the write path refuses it before durable capture instead of
/// capturing it and then refusing the same bytes on every retry forever.
///
/// Two validators decide landability after capture, and this runs both on the
/// same bytes the capture would hold:
///
/// 1. the replay guard's component-marker rule
///    ([`crate::replay_guard::component_marker_dump_refusal`]) — what
///    `agent-doc repair` applies to a captured payload;
/// 2. the structural-corruption gate
///    ([`agent_doc_element::element::structural_corruption_reason`]) — what
///    every canonical document target must pass. Each response segment is
///    sanitized exactly as the write path sanitizes it and placed alone inside
///    a component. A segment that breaks that minimal document (an
///    unterminated `<!-- /agent:queue`, an orphan `-->` line, an unclosed
///    fence that swallows the component close) breaks every document it is
///    written into, so no retry can land it.
///
/// Returns `None` for a landable response. Patch-shape problems are left to the
/// strict patch validators, which already run before capture.
pub fn response_landability_refusal(response: &str) -> Option<String> {
    let trimmed = response.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(reason) = crate::replay_guard::component_marker_dump_refusal(trimmed) {
        return Some(reason);
    }
    let Ok((mut patches, mut unmatched)) = crate::parse_patches(response) else {
        return None;
    };
    crate::sanitize::sanitize_patches(&mut patches);
    crate::sanitize::sanitize_unmatched(&mut unmatched);
    let segments = patches
        .iter()
        .map(|patch| (patch.name.as_str(), patch.content.as_str()))
        .chain(std::iter::once(("unmatched", unmatched.as_str())));
    for (name, content) in segments {
        let body = content.trim_matches(|c| c == '\n' || c == '\r');
        if body.trim().is_empty() {
            continue;
        }
        let probe = format!(
            "<!-- agent:landability-probe -->\n{body}\n<!-- /agent:landability-probe -->\n"
        );
        if let Some(reason) = agent_doc_element::element::structural_corruption_reason(&probe) {
            return Some(format!(
                "its `{name}` body makes any document it is written into structurally invalid ({reason}; line numbers count the enclosing component marker as line 1)"
            ));
        }
    }
    None
}

/// GH 90 escape hatch — rewrite ONLY the marker-shaped bytes that make a
/// response unlandable, so the same response can be re-captured and landed.
///
/// Every component-marker occurrence outside code and quoted prose
/// ([`agent_doc_element::element::structural_marker_occurrences`]) has its
/// `<` (and its same-line `-->`, when present) HTML-escaped — the exact
/// transformation [`crate::sanitize::sanitize_component_tags`] already applies
/// on every write — and every standalone orphan `-->` line has its `>`
/// escaped. Nothing is deleted and no other byte changes; text inside code
/// spans and fences is untouched. The caller must re-run
/// [`response_landability_refusal`] on the result: this function does not
/// claim success, it only performs the escape.
pub fn requote_unlandable_marker_text(response: &str) -> String {
    let mut out = response.to_string();
    let occurrences = agent_doc_element::element::structural_marker_occurrences(&out);
    for occurrence in occurrences.iter().rev() {
        let start = occurrence.start;
        let line_end = out[start..]
            .find('\n')
            .map_or(out.len(), |relative| start + relative);
        if let Some(terminator) = out[start..line_end].find("-->") {
            let terminator = start + terminator;
            out.replace_range(terminator..terminator + "-->".len(), "--&gt;");
        }
        out.replace_range(start..start + 1, "&lt;");
    }
    let orphans = agent_doc_element::element::standalone_orphan_comment_terminator_lines(&out);
    for (line_start, line_end) in orphans.into_iter().rev() {
        if let Some(relative) = out[line_start..line_end].find("-->") {
            let terminator = line_start + relative;
            out.replace_range(terminator..terminator + "-->".len(), "--&gt;");
        }
    }
    out
}

pub fn sanitize_template_patchback_response(response: &mut String) -> Result<()> {
    let Ok((patches, unmatched)) = crate::parse_patches(response) else {
        return Ok(());
    };
    if unmatched.trim().is_empty() || !patches.iter().any(|patch| patch.name == "exchange") {
        return Ok(());
    }

    match crate::replay_guard::classify_replay_payload(response) {
        crate::replay_guard::ReplayPayloadClassification::Replayable(payload) => {
            let sanitized = payload.into_owned();
            if sanitized != response.trim() {
                *response = sanitized;
            }
            Ok(())
        }
        crate::replay_guard::ReplayPayloadClassification::Empty => {
            anyhow::bail!("empty response — nothing to write")
        }
        crate::replay_guard::ReplayPayloadClassification::Blocked(reason) => {
            anyhow::bail!(
                "template response contains unsafe unmatched content around patch blocks: {reason}"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#inlinecodemarker` — the exact response line that a coordinator
    /// wrote into its session document (2026-10-12), quoting an opening
    /// `agent:queue` marker inside an inline code span. It must be landable,
    /// must survive the escape hatch byte-for-byte, and applying it must
    /// leave a document whose only `agent:queue` is the real one.
    #[test]
    fn inlinecodemarker_quoted_queue_opener_response_lands_and_keeps_doc_parseable() {
        let line = "- **`<!-- agent:queue disable-auto-clear ... -->`** turns it off, and preflight reports the setting.\n";
        let fenced = "```markdown\n<!-- agent:queue disable-auto-clear ... -->\n```\n";
        for body in [line.to_string(), format!("{line}\n{fenced}")] {
            let response = format!(
                "<!-- patch:exchange -->\n### Re: auto-clear default — opus\n\nAgreed:\n{body}<!-- /patch:exchange -->\n"
            );
            assert_eq!(response_landability_refusal(&response), None, "{response}");
            assert_eq!(requote_unlandable_marker_text(&response), response);

            let doc = "<!-- agent:exchange -->\nprompt\n<!-- /agent:exchange -->\n<!-- agent:queue preset=\"#p\" priority go -->\n- do [#a]\n<!-- /agent:queue -->\n";
            let (patches, unmatched) = crate::parse_patches(&response).unwrap();
            let empty_str = std::collections::HashMap::new();
            let empty_usize = std::collections::HashMap::new();
            let applied = crate::apply_patches_pure(
                doc,
                &patches,
                &unmatched,
                None,
                &empty_str,
                &empty_usize,
            )
            .expect("quoted marker prose applies");
            assert!(applied.contains(line), "prose kept verbatim:\n{applied}");
            assert_eq!(
                agent_doc_element::element::structural_corruption_reason(&applied),
                None,
                "{applied}"
            );
            let queues: Vec<_> = agent_doc_element::element::parse(&applied)
                .unwrap()
                .into_iter()
                .filter(|c| c.name == "queue")
                .collect();
            assert_eq!(queues.len(), 1, "{applied}");
            assert_eq!(queues[0].content(&applied), "- do [#a]\n");
        }
    }

    /// `#inlinecodemarker` — the same marker as a standalone line (no code
    /// span) can never land: it is refused before capture and the escape
    /// hatch neutralizes exactly its marker bytes.
    #[test]
    fn inlinecodemarker_unquoted_queue_opener_response_is_refused_before_capture() {
        let response = "<!-- patch:exchange -->\n### Re: auto-clear default — opus\n\n<!-- agent:queue disable-auto-clear -->\nturns it off.\n<!-- /patch:exchange -->\n";
        let reason = response_landability_refusal(response)
            .expect("a live opener in a response body can never land");
        assert!(
            reason.contains("payload line 4") && reason.contains("backticks"),
            "the refusal names the offending line and the fix: {reason}"
        );
        let requoted = requote_unlandable_marker_text(response);
        assert_eq!(response_landability_refusal(&requoted), None, "{requoted}");
        assert!(requoted.contains("&lt;!-- agent:queue disable-auto-clear --&gt;"));
    }

    /// GH 90 — the laptop.md payload names a marker inside backticks; it is
    /// landable and must not be refused at write time.
    #[test]
    fn gh90_landability_accepts_marker_prose_in_backticks() {
        for response in [
            "### Re: marker — claude\n\n`i<!-- /agent:queue -->`. Fixed: marker restored.\n",
            "<!-- patch:exchange -->\n### Re: marker — claude\n\n<details>\n`i<!-- /agent:queue -->`. Fixed.\n</details>\n<!-- /patch:exchange -->\n",
            "### Re: marker — claude\n\nInline prose <!-- /agent:queue --> gets escaped on write.\n",
        ] {
            assert_eq!(response_landability_refusal(response), None, "{response}");
        }
    }

    /// GH 90 — the escape hatch makes each unlandable shape landable, changes
    /// nothing else, and leaves code spans verbatim.
    #[test]
    fn gh90_requote_makes_unlandable_bodies_landable_without_touching_code() {
        for response in [
            "### Re: x — claude\n\n<!-- agent:queue -->\n- leaked\n<!-- /agent:queue -->\nkeep `<!-- agent:status -->` verbatim\n",
            "### Re: x — claude\n\nThe marker was <!-- /agent:queue\n",
            "<!-- patch:exchange -->\n### Re: x — claude\n\nBody\n-->\n<!-- /patch:exchange -->\n",
        ] {
            assert!(
                response_landability_refusal(response).is_some(),
                "{response}"
            );
            let requoted = requote_unlandable_marker_text(response);
            assert_eq!(
                response_landability_refusal(&requoted),
                None,
                "requoted body must land:\n{requoted}"
            );
            assert_eq!(
                requoted.replace("&lt;", "<").replace("&gt;", ">"),
                response,
                "only marker bytes may change"
            );
        }
        let requoted = requote_unlandable_marker_text(
            "### Re: x — claude\n\n<!-- agent:queue -->\nkeep `<!-- agent:status -->` verbatim\n",
        );
        assert!(requoted.contains("`<!-- agent:status -->`"), "{requoted}");
        assert!(
            requoted.contains("&lt;!-- agent:queue --&gt;"),
            "{requoted}"
        );
    }

    /// GH 90 — shapes no retry can ever land are refused from the bytes alone.
    #[test]
    fn gh90_landability_refuses_deterministically_unlandable_bodies() {
        let dump = "### Re: x — claude\n\n<!-- agent:queue -->\n- a\n<!-- /agent:queue -->\n";
        assert!(
            response_landability_refusal(dump)
                .is_some_and(|reason| reason.contains("full document component dump")),
        );
        let unterminated = "### Re: x — claude\n\nThe marker was <!-- /agent:queue\n";
        let reason = response_landability_refusal(unterminated)
            .expect("an unterminated marker can never land");
        assert!(reason.contains("structurally invalid"), "{reason}");
        let orphan =
            "<!-- patch:exchange -->\n### Re: x — claude\n\nBody\n-->\n<!-- /patch:exchange -->\n";
        assert!(
            response_landability_refusal(orphan)
                .is_some_and(|reason| reason.contains("orphan_html_comment_terminator")),
        );
    }

    #[test]
    fn template_response_write_proof_rejects_empty_response_shells() {
        let patches = vec![
            PatchBlock::new("exchange", ""),
            PatchBlock::new("frontmatter", "agent: codex"),
        ];
        let err = ensure_template_response_write_proof(&patches, "").unwrap_err();
        assert!(err.to_string().contains("no real response-body write"));
    }

    #[test]
    fn template_response_write_proof_ignores_a_recap_beside_an_empty_exchange() {
        let patches = vec![
            PatchBlock::new("exchange", ""),
            PatchBlock::new("recap", "Committed.\n"),
        ];
        let proof = template_response_write_proof(&patches, "");
        assert!(proof.explicit_components.is_empty());
        assert!(!proof.has_real_body());
        let err = ensure_template_response_write_proof(&patches, "").unwrap_err();
        assert!(err.to_string().contains("no real response-body write"));
    }

    #[test]
    fn template_response_write_proof_counts_real_response_body() {
        let patches = vec![
            PatchBlock::new("frontmatter", "agent: codex"),
            PatchBlock::new("backlog", "- [ ] follow-up"),
            PatchBlock::new("review", "- [ ] check"),
            PatchBlock::new("exchange", "### Re: item\n\nDone."),
        ];
        let proof = template_response_write_proof(&patches, "");
        assert_eq!(proof.explicit_components, vec!["exchange"]);
        assert!(proof.has_real_body());
    }

    #[test]
    fn strict_template_response_heading_accepts_exchange_patch_heading() {
        let patches = vec![PatchBlock::new(
            "exchange",
            "### Re: queue head - gpt-5\n\nAnswered.\n",
        )];

        ensure_strict_template_response_heading(&patches, "").unwrap();
    }

    #[test]
    fn strict_template_response_heading_accepts_unmatched_heading() {
        ensure_strict_template_response_heading(&[], "### Re: queue head - gpt-5\n\nAnswered.\n")
            .unwrap();
    }

    #[test]
    fn strict_closeout_canonicalizes_descriptive_exchange_heading() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Plan: durable effects\n\n",
            "Use an effect sink.\n",
            "<!-- /patch:exchange -->\n",
        );

        let canonical = canonicalize_strict_closeout_response_heading(response);

        assert!(canonical.contains("### Re: Plan: durable effects"));
        assert!(!canonical.contains("### Plan:"));
        assert!(canonical.contains("Use an effect sink."));
    }

    #[test]
    fn strict_closeout_canonicalizes_response_heading_depth_outside_fences() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "## Re: promoted response — gpt-5\n\n",
            "Implemented.\n\n",
            "```markdown\n",
            "## Re: example that must stay h2\n",
            "```\n\n",
            "#### Re: second response — gpt-5\n\n",
            "Also implemented.\n",
            "<!-- /patch:exchange -->\n",
        );

        let canonical = canonicalize_strict_closeout_response_heading(response);

        assert!(canonical.contains("### Re: promoted response — gpt-5"));
        assert!(canonical.contains("### Re: second response — gpt-5"));
        assert!(canonical.contains("```markdown\n## Re: example that must stay h2\n```"));
        assert!(!canonical.contains("\n## Re: promoted response"));
        assert!(!canonical.contains("\n#### Re: second response"));
    }

    /// `#timestampresponseheader`: the coordinator wrote a
    /// topic that itself held a spaced em dash, so the committed heading carried
    /// two and the first-dash and last-dash parsers read different topics. The
    /// closeout keeps the attribution after the last dash and turns every
    /// earlier one into an en dash, outside fences only.
    #[test]
    fn strict_closeout_keeps_one_spaced_em_dash_in_response_heading() {
        let heading = "### Re: Subagent completed: `subagent:orphanref` \u{2014} session-check orphan error [#q-424c2ebadf3d] \u{2014} opus-5-5 \u{00B7} 2026-12-20T22:58-05:00";
        let expected = "### Re: Subagent completed: `subagent:orphanref` \u{2013} session-check orphan error [#q-424c2ebadf3d] \u{2014} opus-5-5 \u{00B7} 2026-12-20T22:58-05:00";
        let fenced = "### Re: literal \u{2014} example \u{2014} gpt-5";
        let response = format!(
            "<!-- patch:exchange -->\n{heading}\n\nDone.\n\n```markdown\n{fenced}\n```\n<!-- /patch:exchange -->\n"
        );

        let canonical = canonicalize_strict_closeout_response_heading(&response);

        assert!(
            canonical.contains(&format!("\n{expected}\n")),
            "{canonical}"
        );
        assert!(canonical.contains(&format!("```markdown\n{fenced}\n```")));
        assert_eq!(expected.matches(" \u{2014} ").count(), 1);
        // An h2 heading with an extra dash gets both repairs in one pass.
        assert_eq!(
            canonicalize_owned_response_heading_depth(&heading.replacen("###", "##", 1)),
            expected
        );
        // Already-canonical headings and headings without attribution are untouched.
        assert_eq!(
            canonicalize_response_heading_topic_dashes(expected.trim_start_matches("### ")),
            None
        );
        assert_eq!(
            canonicalize_owned_response_heading_depth("### Re: plain topic\n"),
            "### Re: plain topic\n"
        );
    }

    #[test]
    fn strict_closeout_adds_heading_to_body_without_losing_prose() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "Implemented and verified.\n",
            "<!-- /patch:exchange -->\n",
        );

        let canonical = canonicalize_strict_closeout_response_heading(response);

        assert!(canonical.contains("### Re: Response\n\nImplemented and verified."));
    }

    #[test]
    fn strict_closeout_decodes_fully_escaped_exchange_patch_before_heading_canonicalization() {
        let response = concat!(
            "<!-- patch:exchange -->\\n",
            "### Re: escaped transport — gpt-5\\n\\n",
            "Implemented and verified.\\n",
            "<!-- /patch:exchange -->",
        );

        let canonical = canonicalize_strict_closeout_response_heading(response);

        assert_eq!(
            canonical,
            concat!(
                "<!-- patch:exchange -->\n",
                "### Re: escaped transport — gpt-5\n\n",
                "Implemented and verified.\n",
                "<!-- /patch:exchange -->",
            )
        );
        assert!(!canonical.contains("### Re: Response"));
    }

    #[test]
    fn strict_closeout_preserves_literal_newline_examples_in_multiline_response() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: newline example — gpt-5\n\n",
            "Use `\\n` for a literal newline escape.\n",
            "<!-- /patch:exchange -->\n",
        );

        assert_eq!(
            canonicalize_strict_closeout_response_heading(response),
            response
        );
    }

    #[test]
    fn strict_closeout_keeps_even_backslash_runs_literal_while_decoding_transport_newlines() {
        let response = concat!(
            "<!-- patch:exchange -->\\n",
            "### Re: escaped example — gpt-5\\n\\n",
            "Use `\\\\n` for a literal newline escape.\\n",
            "<!-- /patch:exchange -->",
        );

        let canonical = canonicalize_strict_closeout_response_heading(response);

        assert!(canonical.contains("Use `\\n` for a literal newline escape.\n"));
    }

    #[test]
    fn fully_escaped_exchange_patch_normalization_rejects_ambiguous_shapes() {
        for (label, response) in [
            (
                "unmatched prefix",
                "prefix\\n<!-- patch:exchange -->\\n### Re: topic — gpt-5\\nBody.\\n<!-- /patch:exchange -->",
            ),
            (
                "unmatched suffix",
                "<!-- patch:exchange -->\\n### Re: topic — gpt-5\\nBody.\\n<!-- /patch:exchange -->\\ntrailer",
            ),
            (
                "multiple patches",
                concat!(
                    "<!-- patch:exchange -->\\n### Re: first — gpt-5\\nOne.\\n<!-- /patch:exchange -->\\n",
                    "<!-- patch:exchange -->\\n### Re: second — gpt-5\\nTwo.\\n<!-- /patch:exchange -->",
                ),
            ),
            (
                "missing response heading",
                "<!-- patch:exchange -->\\nBody without a response heading.\\n<!-- /patch:exchange -->",
            ),
        ] {
            assert_eq!(
                normalize_fully_escaped_exchange_patch(response),
                None,
                "{label}"
            );
        }
    }

    #[test]
    fn strict_closeout_preserves_valid_and_empty_responses() {
        let valid = "<!-- patch:exchange -->\n### Re: Done\n\nBody\n<!-- /patch:exchange -->\n";
        let empty = "<!-- patch:exchange -->\n\n<!-- /patch:exchange -->\n";
        let wrong_patch = "<!-- patch:status -->\n### Plan: status\n<!-- /patch:status -->\n";

        assert_eq!(canonicalize_strict_closeout_response_heading(valid), valid);
        assert_eq!(canonicalize_strict_closeout_response_heading(empty), empty);
        assert_eq!(
            canonicalize_strict_closeout_response_heading(wrong_patch),
            wrong_patch
        );
    }

    #[test]
    fn strict_template_closeout_rejects_unmarked_response_before_mutation() {
        let err = ensure_strict_template_patch_markers(
            true,
            0,
            &[],
            "### Re: queue head - gpt-5\n\nAnswered.\n",
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("matching `<!-- patch:exchange -->`")
        );
    }

    #[test]
    fn append_mode_keeps_legacy_unmatched_response_compatibility() {
        ensure_strict_template_patch_markers(
            false,
            0,
            &[],
            "### Re: queue head - gpt-5\n\nAnswered.\n",
        )
        .unwrap();
    }

    #[test]
    fn strict_template_response_heading_rejects_body_only_exchange_patch() {
        let patches = vec![PatchBlock::new(
            "exchange",
            "- changed paths\n- verification\n",
        )];

        let err = ensure_strict_template_response_heading(&patches, "").unwrap_err();

        assert!(
            err.to_string()
                .contains("strict template closeout response")
        );
    }

    #[test]
    fn strict_template_response_heading_accepts_streamed_visible_prefix() {
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ do #stream. spec-test-build-install-commit-push\n",
            "<!-- patch:exchange -->\n",
            "### Re: streamed - gpt-5\n",
            "<!-- agent:boundary:streamed -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let patches = vec![PatchBlock::new("exchange", "\nImplemented and verified.\n")];

        ensure_strict_template_response_heading_for_current_doc(current, &patches, "").unwrap();
    }

    #[test]
    fn strict_template_response_heading_rejects_prior_heading_before_live_prompt() {
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior - gpt-5\n\n",
            "Done.\n",
            "❯ do #new. spec-test-build-install-commit-push\n",
            "<!-- agent:boundary:new -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let patches = vec![PatchBlock::new("exchange", "\nImplemented and verified.\n")];

        let err = ensure_strict_template_response_heading_for_current_doc(current, &patches, "")
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("strict template closeout response")
        );
    }

    #[test]
    fn extract_response_headings_returns_re_lines_in_order() {
        let patches = vec![
            PatchBlock::new("exchange", "### Re: first topic - gpt-5\n\nDone.\n"),
            PatchBlock::new("exchange", "### Re: second topic - gpt-5\n\nDone.\n"),
            PatchBlock::new("status", "Just a status update.\n"),
        ];

        let headings = extract_response_headings_from_patches(&patches);

        assert_eq!(
            headings,
            vec![
                "### Re: first topic - gpt-5".to_string(),
                "### Re: second topic - gpt-5".to_string(),
            ]
        );
    }

    #[test]
    fn extract_response_headings_picks_first_re_per_patch() {
        let patch = PatchBlock::new(
            "exchange",
            "### Re: outer - gpt-5\n\nbody mentioning ### Re: inner - gpt-5 elsewhere\n",
        );

        let headings = extract_response_headings_from_patches(&[patch]);

        assert_eq!(headings, vec!["### Re: outer - gpt-5".to_string()]);
    }

    #[test]
    fn materialization_probe_uses_patch_body_not_patch_markers() {
        let patches = vec![PatchBlock::new(
            "exchange",
            "### Re: materialized — gpt-5\n\nCommitted through boundary insertion.\n",
        )];

        let probe = response_materialization_probe(&patches, "");

        assert!(probe.contains("### Re: materialized — gpt-5"));
        assert!(!probe.contains("<!-- patch:exchange -->"));
        assert!(!probe.contains("<!-- /patch:exchange -->"));
    }

    #[test]
    fn materialization_probe_from_response_strips_transient_guard_markers() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: committed - gpt-5\n\n",
            "<!-- no-pending-capture -->\n",
            "Done.\n",
            "<!-- /patch:exchange -->\n",
        );

        let probe = response_materialization_probe_from_response(response);

        assert!(probe.contains("### Re: committed - gpt-5"));
        assert!(probe.contains("Done."));
        assert!(!probe.contains("no-pending-capture"));
        assert!(!probe.contains("<!-- patch:exchange -->"));
    }

    #[test]
    fn materialization_probe_matches_writer_sanitization_of_component_examples() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: queue halted - gpt-5\n\n",
            "The frontmatter says `queue: start`, while `<!-- agent:queue go -->` is stale.\n",
            "<!-- /patch:exchange -->\n",
        );

        let probe = response_materialization_probe_from_response(response);

        // GH #61: a marker quoted in a code span is not escaped by the writer,
        // so the probe keeps it verbatim too.
        assert!(probe.contains("`<!-- agent:queue go -->`"));
        assert!(!probe.contains("&lt;!-- agent:queue go --&gt;"));
    }

    #[test]
    fn strip_partial_response_materialization_removes_target_block() {
        let content = concat!(
            "<!-- agent:exchange -->\n",
            "❯ do #one\n",
            "### Re: keep - gpt-5\n\n",
            "Keep this response.\n",
            "### Re: target - gpt-5\n\n",
            "Partial response body that should be removed.\n",
            "❯ next prompt\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = "### Re: target - gpt-5\n\nFull retry response.\n";

        let repaired =
            strip_partial_response_materialization_from_exchange(content, response).unwrap();

        assert!(repaired.contains("### Re: keep - gpt-5"));
        assert!(repaired.contains("Keep this response."));
        assert!(!repaired.contains("### Re: target - gpt-5"));
        assert!(!repaired.contains("Partial response body"));
        assert!(repaired.contains("❯ next prompt"));
    }

    #[test]
    fn strip_partial_response_materialization_returns_none_without_heading() {
        assert!(
            strip_partial_response_materialization_from_exchange(
                "<!-- agent:exchange -->\nBody\n<!-- /agent:exchange -->\n",
                "Body without heading",
            )
            .is_none()
        );
    }

    #[test]
    fn materialization_probe_uses_non_tracked_patch_when_no_exchange_or_unmatched() {
        let patches = vec![
            PatchBlock::new("frontmatter", "agent: codex"),
            PatchBlock::new("backlog", "- [ ] follow-up"),
            PatchBlock::new("findings", "Shipped."),
        ];

        let probe = response_materialization_probe(&patches, "");

        assert_eq!(probe, "Shipped.\n");
    }

    #[test]
    fn serialize_template_response_preserves_sorted_attrs_and_unmatched_tail() {
        let mut patch = PatchBlock::new("exchange", "Body");
        patch
            .attrs
            .insert("z".to_string(), "\"quoted\"".to_string());
        patch.attrs.insert("a".to_string(), "first".to_string());

        let serialized = serialize_template_response(&[patch], "tail");

        assert!(
            serialized.contains("<!-- patch:exchange a=\"first\" z=\"&quot;quoted&quot;\" -->")
        );
        assert!(serialized.ends_with("tail\n"));
    }

    #[test]
    fn marker_bearing_zero_patch_parse_is_rejected_before_capture() {
        let err = reject_marker_response_with_zero_patches(1, 0).unwrap_err();

        assert!(
            err.to_string()
                .contains("parsed zero patches despite 1 patch marker")
        );
        assert!(reject_marker_response_with_zero_patches(0, 0).is_ok());
        assert!(reject_marker_response_with_zero_patches(2, 1).is_ok());
    }

    #[test]
    fn sanitize_template_patchback_response_extracts_patch_only_payload() {
        let mut response = concat!(
            "Implemented the requested change.\n\n",
            "<!-- patch:exchange -->\n",
            "### Re: topic - gpt-5\n\n",
            "Done.\n",
            "<!-- /patch:exchange -->\n",
        )
        .to_string();

        sanitize_template_patchback_response(&mut response).unwrap();

        assert!(response.starts_with("<!-- patch:exchange -->"));
        assert!(!response.contains("Implemented the requested change"));
        assert!(response.contains("### Re: topic - gpt-5"));
    }

    #[test]
    fn retained_legacy_patch_markers_normalize_only_a_complete_response_payload() {
        let legacy = concat!(
            "<!-- agent:patch:exchange -->\n",
            "### Re: retained — gpt-5\n\nRecovered.\n",
            "<!-- /agent:patch:exchange -->\n",
        );
        let normalized = normalize_retained_legacy_patch_markers(legacy).unwrap();
        assert_eq!(
            normalized,
            concat!(
                "<!-- patch:exchange -->\n",
                "### Re: retained — gpt-5\n\nRecovered.\n",
                "<!-- /patch:exchange -->\n",
            )
        );
        assert!(
            normalize_retained_legacy_patch_markers(
                "prefix\n<!-- agent:patch:exchange -->\n### Re: x — gpt-5\n\nx\n<!-- /agent:patch:exchange -->\n"
            )
            .is_none(),
            "unmatched transcript text must not be normalized into a replayable capture"
        );
        assert!(
            normalize_retained_legacy_patch_markers(
                "<!-- agent:patch:exchange append -->\n### Re: x — gpt-5\n\nx\n<!-- /agent:patch:exchange -->\n"
            )
            .is_none(),
            "legacy markers with attributes remain malformed"
        );
    }

    #[test]
    fn sanitize_template_patchback_response_blocks_transcript_payload() {
        let mut response = concat!(
            "❯ do #item\n",
            "<!-- patch:exchange -->\n",
            "### Re: topic - gpt-5\n\n",
            "Done.\n",
            "<!-- /patch:exchange -->\n",
        )
        .to_string();

        let err = sanitize_template_patchback_response(&mut response).unwrap_err();

        assert!(err.to_string().contains("unsafe unmatched content"));
    }

    #[test]
    fn trailing_newline_comparison_is_stable() {
        assert!(same_ignoring_trailing_newlines("a\n", "a"));
        assert!(!same_ignoring_trailing_newlines("a\nb", "a"));
    }

    /// `#recapids`: a recap bullet that counts rows must name each by id.
    #[test]
    fn recapids_recap_counting_rows_without_ids_is_refused_before_capture() {
        let exchange = PatchBlock::new("exchange", "\n### Re: x\n\nBody.\n");
        let counted = PatchBlock::new(
            "recap",
            "Loose ends.\n\n- 3 blocked on outside releases or features.\n",
        );
        let err =
            refuse_strict_template_recap_without_row_ids(&[exchange.clone(), counted]).unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("`- 3 blocked on outside releases or features.`")
                && message.contains("counts 3 row(s) but names 0"),
            "{message}"
        );
        let named = PatchBlock::new(
            "recap",
            "Loose ends.\n\n- 3 blocked: [#jbfrontendswap], [#ghrecvpolicy], [#prompt-blocker-b0ddfbae2f94]\n",
        );
        refuse_strict_template_recap_without_row_ids(&[exchange.clone(), named]).unwrap();
        let prose = PatchBlock::new("recap", "The cycle committed; nothing is blocked.\n");
        refuse_strict_template_recap_without_row_ids(&[exchange.clone(), prose]).unwrap();
        // No recap at all is the missing-recap refusal's job, not this one.
        refuse_strict_template_recap_without_row_ids(&[exchange]).unwrap();
    }

    /// `#agentrecap`: a missing recap refuses an agent-authored template
    /// closeout. Format findings stay advisories. A blank recap is missing.
    #[test]
    fn recap_advisories_cover_a_missing_recap_and_format_findings() {
        let exchange = PatchBlock::new("exchange", "### Re: x — gpt-5\n\nBody.\n");

        let missing = recap_closeout_advisories(std::slice::from_ref(&exchange));
        assert_eq!(missing.len(), 1);
        assert!(missing[0].contains("no `patch:recap`"), "{missing:?}");
        let missing_err = refuse_missing_strict_template_recap(std::slice::from_ref(&exchange))
            .unwrap_err()
            .to_string();
        assert!(
            missing_err.contains(MISSING_STRICT_TEMPLATE_RECAP),
            "{missing_err}"
        );

        let blank = PatchBlock::new("recap", "\n");
        assert_eq!(
            recap_closeout_advisories(&[exchange.clone(), blank.clone()]),
            missing,
            "a blank recap is no recap"
        );
        assert!(refuse_missing_strict_template_recap(&[exchange.clone(), blank]).is_err());

        let good = PatchBlock::new("recap", "Committed, nothing to read.\n");
        assert!(recap_closeout_advisories(&[exchange.clone(), good.clone()]).is_empty());
        refuse_missing_strict_template_recap(&[exchange.clone(), good]).unwrap();

        let stray = PatchBlock::new("recap", "- starts with a list\n");
        let advisories = recap_closeout_advisories(&[exchange, stray]);
        assert_eq!(advisories.len(), 1);
        assert!(
            advisories[0].contains("outcome paragraph"),
            "{advisories:?}"
        );
    }

    #[test]
    fn a_recap_is_not_the_response() {
        let (patches, unmatched) =
            crate::parse_patches("<!-- patch:recap -->\nDone.\n<!-- /patch:recap -->\n").unwrap();
        let template = "---\nagent_doc_format: template\n---\n\n<!-- agent:exchange -->\n<!-- /agent:exchange -->\n";
        assert!(
            ensure_strict_template_response_heading_for_current_doc(template, &patches, &unmatched)
                .is_err(),
            "a recap alone must not satisfy the strict response heading"
        );
    }
}
