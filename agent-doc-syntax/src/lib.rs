use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualTokenKind {
    ComponentOpen,
    ComponentClose,
    ComponentBody,
    PatchOpen,
    PatchClose,
    Boundary,
    ScratchComment,
    ScratchCommentBody,
    Prompt,
    ResponseHeading,
    TrackedId,
    LabelTag,
    /// Newest, second-newest, and third-newest queue rows by their durable
    /// `⟦addressed-at:...⟧` annotations. Editors derive rank glyphs and
    /// transient row highlights from these tokens.
    Recent1,
    Recent2,
    Recent3,
    QueueReportLocal,
    QueueReportPublished,
    QueueReportPublishedLocal,
    /// Markdown **strong** emphasis span (`**text**` or `__text__`), rendered
    /// bold in the editor (`#editor-bold-markdown-rendering`).
    Bold,
    /// Markdown *emphasis* span (`*text*` or `_text_`), rendered italic.
    Italic,
    /// Markdown ATX or setext heading, rendered bold in the editor. The span
    /// includes the heading markers. Host highlighters keep their own colors
    /// (`#editor-bold-markdown-headers`).
    Header,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VisualToken {
    pub kind: VisualTokenKind,
    pub start: usize,
    pub end: usize,
}

pub fn collect_visual_tokens(doc: &str) -> Vec<VisualToken> {
    let code_ranges = agent_doc_element::element::find_code_ranges(doc);
    let mut tokens = Vec::new();

    collect_comment_tokens(doc, &code_ranges, &mut tokens);
    collect_component_body_tokens(doc, &code_ranges, &mut tokens);
    collect_scratch_comment_body_tokens(doc, &code_ranges, &mut tokens);
    collect_line_tokens(doc, &code_ranges, &mut tokens);
    collect_label_tags(doc, &code_ranges, &mut tokens);
    collect_tracked_ids(doc, &code_ranges, &mut tokens);
    collect_queue_report_state_tokens(doc, &code_ranges, &mut tokens);
    collect_emphasis_tokens(doc, &code_ranges, &mut tokens);
    collect_header_tokens(doc, &mut tokens);
    collect_recent_queue_rows(doc, &mut tokens);

    tokens.sort_by_key(|token| (token.start, token.end));
    tokens
}

/// Associate each parsed closing marker with its opening tag's spelling and identity.
///
/// The key is the UTF-8 byte offset of the closing marker. The value is
/// `tag id="…"` when the opening tag declares an id, otherwise
/// `tag (line N)` with the 1-based opening line. An unparseable document
/// yields an empty map so coloring stays available.
pub fn component_close_contexts(doc: &str) -> HashMap<usize, String> {
    let Ok(components) = agent_doc_element::element::parse(doc) else {
        return HashMap::new();
    };
    let mut previous_open = 0;
    let mut opening_line = 1;
    components
        .iter()
        .filter_map(|component| {
            // The parser returns components in opening order, even when nested.
            opening_line += doc.as_bytes()[previous_open..component.open_start]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count();
            previous_open = component.open_start;
            let opener = doc[component.open_start..component.open_end]
                .trim_end()
                .strip_prefix("<!--")?
                .strip_suffix("-->")?;
            let tag = opener.split_whitespace().next()?;
            let context = match component.attrs.get("id").filter(|id| !id.is_empty()) {
                Some(id) => format!("{tag} id={id:?}"),
                None => format!("{tag} (line {opening_line})"),
            };
            Some((component.close_start, context))
        })
        .collect()
}

fn collect_recent_queue_rows(doc: &str, out: &mut Vec<VisualToken>) {
    const PREFIX: &str = "⟦addressed-at:";
    const SUFFIX: char = '⟧';

    let Ok(components) = agent_doc_element::element::parse(doc) else {
        return;
    };
    let mut rows = Vec::new();
    for component in components
        .iter()
        .filter(|component| component.name == "queue")
    {
        let body = &doc[component.open_end..component.close_start];
        let mut relative_start = 0usize;
        for line in body.split_inclusive('\n') {
            let line_without_newline = line.strip_suffix('\n').unwrap_or(line);
            let start = component.open_end + relative_start;
            relative_start += line.len();
            let trimmed = line_without_newline.trim_start();
            if !trimmed.starts_with("- ") {
                continue;
            }
            let Some(prefix) = line_without_newline.find(PREFIX) else {
                continue;
            };
            let value_start = prefix + PREFIX.len();
            let Some(suffix) = line_without_newline[value_start..].find(SUFFIX) else {
                continue;
            };
            let stamp = &line_without_newline[value_start..value_start + suffix];
            if !is_canonical_addressed_at(stamp) {
                continue;
            }
            rows.push((stamp.to_string(), start, start + line_without_newline.len()));
        }
    }

    rows.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    for (rank, (_, start, end)) in rows.into_iter().take(3).enumerate() {
        out.push(VisualToken {
            kind: match rank {
                0 => VisualTokenKind::Recent1,
                1 => VisualTokenKind::Recent2,
                _ => VisualTokenKind::Recent3,
            },
            start,
            end,
        });
    }
}

fn is_canonical_addressed_at(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 24
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[19] == b'.'
        && bytes[23] == b'Z'
        && bytes.iter().enumerate().all(|(index, byte)| {
            matches!(index, 4 | 7 | 10 | 13 | 16 | 19 | 23) || byte.is_ascii_digit()
        })
}

fn collect_queue_report_state_tokens(
    doc: &str,
    code_ranges: &[(usize, usize)],
    out: &mut Vec<VisualToken>,
) {
    let mut line_start = 0usize;
    for line in doc.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        let trimmed = content.trim_start();
        let is_live_list_row = trimmed
            .strip_prefix("- ")
            .is_some_and(|body| !body.trim_start().starts_with("~~"));
        if is_live_list_row
            && let Some((range, state)) =
                agent_doc_element_queue::queue_report_state_annotation(content)
        {
            let start = line_start + range.start;
            let end = line_start + range.end;
            if !overlaps_code(start, end, code_ranges) {
                let kind = match state {
                    agent_doc_element_queue::QueueReportState::Local => {
                        VisualTokenKind::QueueReportLocal
                    }
                    agent_doc_element_queue::QueueReportState::Published => {
                        VisualTokenKind::QueueReportPublished
                    }
                    agent_doc_element_queue::QueueReportState::PublishedLocal => {
                        VisualTokenKind::QueueReportPublishedLocal
                    }
                };
                out.push(VisualToken { kind, start, end });
            }
        }
        line_start += line.len();
    }
}

/// Collect markdown headings (`#editor-bold-markdown-headers`) as
/// [`VisualTokenKind::Header`]. Uses the same pulldown options as the explore
/// highlighter, so ATX and setext headings match and code blocks do not.
/// Inline code can be part of a heading and does not exclude its span.
/// A trailing newline is not part of the span. Markers are included.
fn collect_header_tokens(doc: &str, out: &mut Vec<VisualToken>) {
    let parser = pulldown_cmark::Parser::new_ext(
        doc,
        pulldown_cmark::Options::ENABLE_STRIKETHROUGH
            | pulldown_cmark::Options::ENABLE_YAML_STYLE_METADATA_BLOCKS,
    );
    for (event, range) in parser.into_offset_iter() {
        if !matches!(
            event,
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Heading { .. })
        ) {
            continue;
        }
        let mut end = range.end.min(doc.len());
        while end > range.start && matches!(doc.as_bytes()[end - 1], b'\n' | b'\r') {
            end -= 1;
        }
        if range.start < end {
            out.push(VisualToken {
                kind: VisualTokenKind::Header,
                start: range.start,
                end,
            });
        }
    }
}

/// Collect markdown emphasis spans (`#editor-bold-markdown-rendering`): `**…**`
/// / `__…__` → [`VisualTokenKind::Bold`], `*…*` / `_…_` → [`VisualTokenKind::Italic`].
/// Scans per line (no cross-line matches), skips code ranges. Bold and italic use
/// **independent** consumed maps, so italic nests inside bold — `**_x_**` emits
/// both a Bold span and an inner Italic span and the editor renders the inner
/// text bold+italic (`#editor-nested-bold-italic-rendering`) — while two bolds
/// (or two italics) never overlap. Markers are ASCII so byte-index scanning stays
/// on char boundaries; emitted offsets are byte offsets (FFI converts to UTF-16).
fn collect_emphasis_tokens(doc: &str, code_ranges: &[(usize, usize)], out: &mut Vec<VisualToken>) {
    let mut line_start = 0usize;
    for line in doc.split_inclusive('\n') {
        let base = line_start;
        line_start += line.len();
        let bytes = line.as_bytes();
        let mut consumed_bold = vec![false; bytes.len()];
        let mut consumed_italic = vec![false; bytes.len()];
        // Strong (double markers) first, then italic (single). The two levels keep
        // separate consumed maps so an inner italic inside a bold run is still found.
        scan_emphasis_runs(
            bytes,
            base,
            b'*',
            2,
            VisualTokenKind::Bold,
            &mut consumed_bold,
            code_ranges,
            out,
        );
        scan_emphasis_runs(
            bytes,
            base,
            b'_',
            2,
            VisualTokenKind::Bold,
            &mut consumed_bold,
            code_ranges,
            out,
        );
        scan_emphasis_runs(
            bytes,
            base,
            b'*',
            1,
            VisualTokenKind::Italic,
            &mut consumed_italic,
            code_ranges,
            out,
        );
        scan_emphasis_runs(
            bytes,
            base,
            b'_',
            1,
            VisualTokenKind::Italic,
            &mut consumed_italic,
            code_ranges,
            out,
        );
    }
}

/// Scan one line for emphasis runs of a single `marker`/`mlen` level, emitting a
/// token per matched span and marking its byte range in `consumed` so the same
/// level does not re-match it. See [`collect_emphasis_tokens`].
#[allow(clippy::too_many_arguments)]
fn scan_emphasis_runs(
    bytes: &[u8],
    base: usize,
    marker: u8,
    mlen: usize,
    kind: VisualTokenKind,
    consumed: &mut [bool],
    code_ranges: &[(usize, usize)],
    out: &mut Vec<VisualToken>,
) {
    // Marker-char test (does not read `consumed`, so it never conflicts with the
    // mutable borrow when marking a span consumed below).
    let is_marker_chars = |i: usize| -> bool {
        if i + mlen > bytes.len() {
            return false;
        }
        (0..mlen).all(|k| bytes[i + k] == marker)
            // A single-marker italic must not be part of a double marker.
            && (mlen == 2
                || ((i == 0 || bytes[i - 1] != marker)
                    && (i + 1 >= bytes.len() || bytes[i + 1] != marker)))
    };
    let is_marker = |i: usize, consumed: &[bool]| -> bool {
        is_marker_chars(i) && (0..mlen).all(|k| !consumed[i + k])
    };
    let is_open_marker = |i: usize, consumed: &[bool]| -> bool {
        is_marker(i, consumed)
            && (marker != b'_'
                || i == 0
                || !is_ascii_identifier_continue(bytes[i.saturating_sub(1)]))
    };
    let is_close_marker = |i: usize, consumed: &[bool]| -> bool {
        is_marker(i, consumed)
            && (marker != b'_'
                || i + mlen >= bytes.len()
                || !is_ascii_identifier_continue(bytes[i + mlen]))
    };
    let mut i = 0usize;
    while i + mlen <= bytes.len() {
        if is_open_marker(i, consumed) {
            let mut j = i + mlen;
            let mut close = None;
            while j + mlen <= bytes.len() {
                if is_close_marker(j, consumed) {
                    close = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(close) = close
                && close > i + mlen
            {
                let tok_start = base + i;
                let tok_end = base + close + mlen;
                if !overlaps_code(tok_start, tok_end, code_ranges) {
                    out.push(VisualToken {
                        kind,
                        start: tok_start,
                        end: tok_end,
                    });
                    for slot in consumed.iter_mut().take(close + mlen).skip(i) {
                        *slot = true;
                    }
                }
                i = close + mlen;
                continue;
            }
        }
        i += 1;
    }
}

fn is_ascii_identifier_continue(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphanumeric()
}

enum CommentKind<'a> {
    ComponentOpen(&'a str),
    ComponentClose(&'a str),
    PatchOpen,
    PatchClose,
    Boundary,
    ScratchComment,
}

fn classify_comment_inner(inner: &str) -> CommentKind<'_> {
    if inner.starts_with("agent:boundary:") {
        CommentKind::Boundary
    } else if let Some(rest) = inner.strip_prefix("agent:") {
        let name = rest.split_whitespace().next().unwrap_or_default();
        if name.is_empty() {
            CommentKind::ScratchComment
        } else {
            CommentKind::ComponentOpen(name)
        }
    } else if let Some(rest) = inner.strip_prefix("/agent:") {
        let name = rest.split_whitespace().next().unwrap_or_default();
        if name.is_empty() {
            CommentKind::ScratchComment
        } else {
            CommentKind::ComponentClose(name)
        }
    } else if inner.starts_with("patch:") {
        CommentKind::PatchOpen
    } else if inner.starts_with("/patch:") {
        CommentKind::PatchClose
    } else {
        CommentKind::ScratchComment
    }
}

fn collect_comment_tokens(doc: &str, code_ranges: &[(usize, usize)], out: &mut Vec<VisualToken>) {
    let mut search_from = 0usize;
    while let Some(rel) = doc[search_from..].find("<!--") {
        let start = search_from + rel;
        let Some(close_rel) = doc[start + 4..].find("-->") else {
            break;
        };
        let end = start + 4 + close_rel + 3;
        search_from = end;

        if overlaps_code(start, end, code_ranges) {
            continue;
        }

        let inner = doc[start + 4..end - 3].trim();
        let kind = match classify_comment_inner(inner) {
            CommentKind::ComponentOpen(_) => VisualTokenKind::ComponentOpen,
            CommentKind::ComponentClose(_) => VisualTokenKind::ComponentClose,
            CommentKind::PatchOpen => VisualTokenKind::PatchOpen,
            CommentKind::PatchClose => VisualTokenKind::PatchClose,
            CommentKind::Boundary => VisualTokenKind::Boundary,
            CommentKind::ScratchComment => VisualTokenKind::ScratchComment,
        };
        out.push(VisualToken { kind, start, end });
    }
}

fn collect_component_body_tokens(
    doc: &str,
    code_ranges: &[(usize, usize)],
    out: &mut Vec<VisualToken>,
) {
    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = doc[search_from..].find("<!--") {
        let start = search_from + rel;
        let Some(close_rel) = doc[start + 4..].find("-->") else {
            break;
        };
        let end = start + 4 + close_rel + 3;
        search_from = end;

        if overlaps_code(start, end, code_ranges) {
            continue;
        }

        let inner = doc[start + 4..end - 3].trim();
        match classify_comment_inner(inner) {
            CommentKind::ComponentOpen(name) => {
                stack.push((name.to_string(), end));
            }
            CommentKind::ComponentClose(name) => {
                if let Some(idx) = stack.iter().rposition(|(open_name, _)| open_name == name) {
                    let (_, body_start) = stack.remove(idx);
                    if body_start < start && !doc[body_start..start].trim().is_empty() {
                        out.push(VisualToken {
                            kind: VisualTokenKind::ComponentBody,
                            start: body_start,
                            end: start,
                        });
                    }
                }
            }
            CommentKind::PatchOpen
            | CommentKind::PatchClose
            | CommentKind::Boundary
            | CommentKind::ScratchComment => {}
        }
    }
}

fn collect_scratch_comment_body_tokens(
    doc: &str,
    code_ranges: &[(usize, usize)],
    out: &mut Vec<VisualToken>,
) {
    let mut search_from = 0usize;
    while let Some(rel) = doc[search_from..].find("<!--") {
        let start = search_from + rel;
        let Some(close_rel) = doc[start + 4..].find("-->") else {
            break;
        };
        let end = start + 4 + close_rel + 3;
        search_from = end;

        if overlaps_code(start, end, code_ranges) {
            continue;
        }

        let inner = doc[start + 4..end - 3].trim();
        if !matches!(classify_comment_inner(inner), CommentKind::ScratchComment) {
            continue;
        }

        let body_start = start + 4;
        let body_end = end - 3;
        if body_start < body_end && !doc[body_start..body_end].trim().is_empty() {
            out.push(VisualToken {
                kind: VisualTokenKind::ScratchCommentBody,
                start: body_start,
                end: body_end,
            });
        }
    }
}

fn collect_line_tokens(doc: &str, code_ranges: &[(usize, usize)], out: &mut Vec<VisualToken>) {
    let mut offset = 0usize;
    let mut in_queue_prompt_quote = false;
    for chunk in doc.split_inclusive('\n') {
        let line = chunk.strip_suffix('\n').unwrap_or(chunk);
        let line_end = offset + line.len();
        if !overlaps_code(offset, line_end, code_ranges) {
            let leading_ws = line.len() - line.trim_start_matches([' ', '\t']).len();
            let trimmed = &line[leading_ws..];
            let undecorated = trimmed.strip_prefix("❯ ").unwrap_or(trimmed);
            let is_queue_prompt_header = undecorated.starts_with("> **Queue prompt:**");
            if is_queue_prompt_header {
                in_queue_prompt_quote = true;
            } else if !undecorated.starts_with('>') {
                in_queue_prompt_quote = false;
            }
            if trimmed.starts_with("❯ ") || (in_queue_prompt_quote && undecorated.starts_with('>'))
            {
                out.push(VisualToken {
                    kind: VisualTokenKind::Prompt,
                    start: offset + leading_ws,
                    end: line_end,
                });
            }
            if trimmed.starts_with("### Re:") {
                out.push(VisualToken {
                    kind: VisualTokenKind::ResponseHeading,
                    start: offset + leading_ws,
                    end: line_end,
                });
            }
        }
        offset += chunk.len();
    }
}

fn collect_tracked_ids(doc: &str, code_ranges: &[(usize, usize)], out: &mut Vec<VisualToken>) {
    let mut search_from = 0usize;
    while let Some(rel) = doc[search_from..].find("[#") {
        let start = search_from + rel;
        let rest = &doc[start + 2..];
        let Some(close_rel) = rest.find(']') else {
            break;
        };
        let end = start + 2 + close_rel + 1;
        search_from = end;

        if overlaps_code(start, end, code_ranges) {
            continue;
        }

        let inner = &rest[..close_rel];
        if !inner.is_empty()
            && inner
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            out.push(VisualToken {
                kind: VisualTokenKind::TrackedId,
                start,
                end,
            });
        }
    }
}

fn collect_label_tags(doc: &str, code_ranges: &[(usize, usize)], out: &mut Vec<VisualToken>) {
    let mut search_from = 0usize;
    while let Some(rel) = doc[search_from..].find('[') {
        let start = search_from + rel;
        let rest = &doc[start + 1..];
        let Some(close_rel) = rest.find(']') else {
            break;
        };
        let end = start + 1 + close_rel + 1;
        search_from = end;

        if overlaps_code(start, end, code_ranges) {
            continue;
        }
        if start > 0 && doc.as_bytes()[start - 1] == b'!' {
            continue;
        }
        if doc[end..].starts_with('(') {
            continue;
        }

        let inner = &rest[..close_rel];
        if inner.starts_with('#') || inner == "x" {
            continue;
        }
        if inner.len() <= 1 {
            continue;
        }
        if !inner
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_')
        {
            continue;
        }
        if !inner.chars().any(|ch| ch.is_ascii_alphabetic()) {
            continue;
        }

        out.push(VisualToken {
            kind: VisualTokenKind::LabelTag,
            start,
            end,
        });
    }
}

fn overlaps_code(start: usize, end: usize, code_ranges: &[(usize, usize)]) -> bool {
    code_ranges
        .iter()
        .any(|&(code_start, code_end)| start < code_end && end > code_start)
}

#[cfg(test)]
mod tests {
    use super::{VisualTokenKind, collect_visual_tokens};

    fn tokens_of(doc: &str, kind: VisualTokenKind) -> Vec<String> {
        collect_visual_tokens(doc)
            .into_iter()
            .filter(|t| t.kind == kind)
            .map(|t| doc[t.start..t.end].to_string())
            .collect()
    }

    #[test]
    fn collects_bold_emphasis_spans() {
        // #editor-bold-markdown-rendering: ** ** and __ __ → Bold.
        let doc = "this is **bold** and __also bold__ here\n";
        assert_eq!(
            tokens_of(doc, VisualTokenKind::Bold),
            vec!["**bold**".to_string(), "__also bold__".to_string()]
        );
    }

    #[test]
    fn collects_italic_emphasis_spans_not_overlapping_bold() {
        let doc = "**strong** then *soft* and _under_\n";
        assert_eq!(tokens_of(doc, VisualTokenKind::Bold), vec!["**strong**"]);
        assert_eq!(
            tokens_of(doc, VisualTokenKind::Italic),
            vec!["*soft*".to_string(), "_under_".to_string()]
        );
    }

    #[test]
    fn underscore_emphasis_does_not_match_inside_identifiers() {
        let doc = "foo_bar_baz foo__bar__baz _foo_ __foo__ word _bar_ next\n";
        assert_eq!(tokens_of(doc, VisualTokenKind::Bold), vec!["__foo__"]);
        assert_eq!(
            tokens_of(doc, VisualTokenKind::Italic),
            vec!["_foo_".to_string(), "_bar_".to_string()]
        );
    }

    #[test]
    fn bold_pin_marker_renders_bold() {
        // The operator pin marker `**prioritized**` / `**pin**` is bold emphasis.
        let doc = "- **prioritized** do [#x]\n- **pin** do [#y]\n";
        assert_eq!(
            tokens_of(doc, VisualTokenKind::Bold),
            vec!["**prioritized**".to_string(), "**pin**".to_string()]
        );
    }

    #[test]
    fn nested_bold_italic_emits_both_spans() {
        // #editor-nested-bold-italic-rendering: `**_x_**` emits a Bold span over
        // the whole run AND an Italic span over the inner text, so the editor
        // renders the inner text bold+italic.
        let doc = "a **_bold italic_** b\n";
        let bold = tokens_of(doc, VisualTokenKind::Bold);
        let italic = tokens_of(doc, VisualTokenKind::Italic);
        assert_eq!(bold, vec!["**_bold italic_**".to_string()]);
        assert_eq!(italic, vec!["_bold italic_".to_string()]);
    }

    #[test]
    fn emphasis_inside_code_is_ignored() {
        let doc = "before\n```\n**not bold**\n```\nafter **yes**\n";
        assert_eq!(tokens_of(doc, VisualTokenKind::Bold), vec!["**yes**"]);
    }

    #[test]
    fn collects_markdown_headers_for_bold_rendering() {
        // #editor-bold-markdown-headers: ATX headings, including closing hashes,
        // are header spans. Seven hashes and an indented code line are not.
        let doc = "# Title\n\n## Section ##\n\nnot a heading\n####### seven\n    # indented\n";
        assert_eq!(
            tokens_of(doc, VisualTokenKind::Header),
            vec!["# Title".to_string(), "## Section ##".to_string()]
        );
    }

    #[test]
    fn setext_header_is_a_header_span_and_a_rule_after_a_blank_line_is_not() {
        let doc = "Title\n=====\n\npara\n\n---\n";
        assert_eq!(
            tokens_of(doc, VisualTokenKind::Header),
            vec!["Title\n=====".to_string()]
        );
    }

    #[test]
    fn markdown_headers_with_inline_code_are_header_spans() {
        let doc = concat!(
            "### Re: `sample` completed\n\n",
            "- ### Queue heading with `inline code`\n\n",
            "Title with `inline code`\n=====\n",
        );
        assert_eq!(
            tokens_of(doc, VisualTokenKind::Header),
            vec![
                "### Re: `sample` completed",
                "### Queue heading with `inline code`",
                "Title with `inline code`\n=====",
            ],
        );
    }

    #[test]
    fn markdown_headers_inside_fences_are_not_tokens() {
        let doc = "```\n# hidden\n```\n# shown\n";
        assert_eq!(tokens_of(doc, VisualTokenKind::Header), vec!["# shown"]);
    }

    #[test]
    fn unclosed_emphasis_marker_is_not_a_span() {
        let doc = "a ** dangling and b * lonely\n";
        assert!(tokens_of(doc, VisualTokenKind::Bold).is_empty());
        assert!(tokens_of(doc, VisualTokenKind::Italic).is_empty());
    }

    #[test]
    fn collects_agent_and_scratch_comments() {
        let doc = "\
<!-- agent:exchange patch=append -->
hello
<!-- /agent:exchange -->
<!-- patch:exchange -->
<!-- /patch:exchange -->
<!-- agent:boundary:abc12345 -->
<!-- scratch note -->
";
        let tokens = collect_visual_tokens(doc);
        let kinds: Vec<VisualTokenKind> = tokens.iter().map(|token| token.kind).collect();
        assert_eq!(
            kinds,
            vec![
                VisualTokenKind::ComponentOpen,
                VisualTokenKind::ComponentBody,
                VisualTokenKind::ComponentClose,
                VisualTokenKind::PatchOpen,
                VisualTokenKind::PatchClose,
                VisualTokenKind::Boundary,
                VisualTokenKind::ScratchComment,
                VisualTokenKind::ScratchCommentBody,
            ]
        );
    }

    #[test]
    fn ignores_visual_markers_inside_fenced_code() {
        let doc = "\
```md
<!-- agent:exchange -->
❯ hidden prompt
### Re: hidden
[#hide]
```
";
        assert!(collect_visual_tokens(doc).is_empty());
    }

    #[test]
    fn collects_prompts_response_headings_and_tracked_ids() {
        let doc = "\
❯ do #qey0. spec-test-build-install-commit-push
### Re: #qey0 editor highlighting — gpt-5
- [ ] [#qey0] Track this work item
- [ ] [#multi-user] Alias-style id should still highlight
- [ ] [recommended] Treat labels as metadata, not broken markdown refs
";
        let tokens = collect_visual_tokens(doc);
        assert!(
            tokens
                .iter()
                .any(|token| token.kind == VisualTokenKind::Prompt)
        );
        assert!(
            tokens
                .iter()
                .any(|token| token.kind == VisualTokenKind::ResponseHeading)
        );
        assert_eq!(
            tokens
                .iter()
                .filter(|token| token.kind == VisualTokenKind::TrackedId)
                .count(),
            2
        );
        assert!(
            tokens
                .iter()
                .any(|token| token.kind == VisualTokenKind::LabelTag)
        );
    }

    #[test]
    fn subagent_operator_request_id_uses_tracked_id_highlighting() {
        let doc = "[#subagent-operator-request-pr645] subagent operator request\n";
        assert_eq!(
            tokens_of(doc, VisualTokenKind::TrackedId),
            vec!["[#subagent-operator-request-pr645]"]
        );
        assert!(tokens_of(doc, VisualTokenKind::LabelTag).is_empty());
    }

    #[test]
    fn collects_binary_queue_prompt_quote_blocks_as_prompts() {
        let doc = "\
### Re: queued work — gpt-5

> **Queue prompt:**
>
> do [#queued-work]

Answer.
";

        assert_eq!(
            tokens_of(doc, VisualTokenKind::Prompt),
            vec![
                "> **Queue prompt:**".to_string(),
                ">".to_string(),
                "> do [#queued-work]".to_string(),
            ]
        );
    }

    #[test]
    fn ignores_image_alt_text_and_checklists_for_label_tags() {
        let doc = "\
- [ ] keep checklist
![img_1.png](img_1.png)
- [recommended] keep label
";
        let tokens = collect_visual_tokens(doc);
        let label_tags: Vec<&super::VisualToken> = tokens
            .iter()
            .filter(|token| token.kind == VisualTokenKind::LabelTag)
            .collect();
        assert_eq!(label_tags.len(), 1);
        assert_eq!(
            &doc[label_tags[0].start..label_tags[0].end],
            "[recommended]"
        );
    }

    #[test]
    fn collects_multiline_scratch_comment_body() {
        let doc = "\
<!--
scratch note
```md
![img_3.png](img_3.png)
```
-->
";
        let tokens = collect_visual_tokens(doc);
        let body = tokens
            .iter()
            .find(|token| token.kind == VisualTokenKind::ScratchCommentBody)
            .expect("expected scratch comment body token");
        let body_text = &doc[body.start..body.end];
        assert!(body_text.contains("scratch note"));
        assert!(body_text.contains("![img_3.png](img_3.png)"));
    }

    #[test]
    fn derives_the_three_newest_addressed_queue_rows() {
        let doc = "\
<!-- agent:run id=first -->
- ~~oldest~~ — auto-struck: addressed this cycle ⟦addressed-at:2026-10-29T10:00:00.000Z⟧
- ~~newest~~ — auto-struck: addressed this cycle ⟦addressed-at:2026-10-29T13:00:00.000Z⟧
<!-- /agent:run -->
<!-- agent:run id=second -->
- ~~fourth~~ — auto-struck: addressed this cycle ⟦addressed-at:2026-10-29T09:00:00.000Z⟧
- ~~third~~ — auto-struck: addressed this cycle ⟦addressed-at:2026-10-29T11:00:00.000Z⟧
- ~~second~~ — auto-struck: addressed this cycle ⟦addressed-at:2026-10-29T12:00:00.000Z⟧
<!-- /agent:run -->
";
        let tokens = collect_visual_tokens(doc);
        let recent = tokens
            .iter()
            .filter(|token| {
                matches!(
                    token.kind,
                    VisualTokenKind::Recent1 | VisualTokenKind::Recent2 | VisualTokenKind::Recent3
                )
            })
            .map(|token| (token.kind, &doc[token.start..token.end]))
            .collect::<Vec<_>>();

        assert_eq!(recent.len(), 3);
        assert!(recent.contains(&(VisualTokenKind::Recent1, "- ~~newest~~ — auto-struck: addressed this cycle ⟦addressed-at:2026-10-29T13:00:00.000Z⟧")));
        assert!(recent.contains(&(VisualTokenKind::Recent2, "- ~~second~~ — auto-struck: addressed this cycle ⟦addressed-at:2026-10-29T12:00:00.000Z⟧")));
        assert!(recent.contains(&(VisualTokenKind::Recent3, "- ~~third~~ — auto-struck: addressed this cycle ⟦addressed-at:2026-10-29T11:00:00.000Z⟧")));
        assert!(recent.iter().all(|(_, row)| !row.contains("fourth")));
    }

    #[test]
    fn ignores_malformed_or_non_queue_addressed_annotations() {
        let doc = "\
⟦addressed-at:2026-10-29T14:00:00.000Z⟧
<!-- agent:run -->
- ~~bad~~ — auto-struck: addressed this cycle ⟦addressed-at:yesterday⟧
<!-- /agent:run -->
";
        assert!(collect_visual_tokens(doc).iter().all(|token| !matches!(
            token.kind,
            VisualTokenKind::Recent1 | VisualTokenKind::Recent2 | VisualTokenKind::Recent3
        )));
    }

    #[test]
    fn queue_report_annotations_emit_exact_live_row_tokens() {
        let doc = "- local work ⟦local⟧\n- shipped ⟦published⟧\n- changed ⟦published+local⟧\n- ~~done ⟦local⟧~~\nprose ⟦published⟧\n";
        assert_eq!(
            tokens_of(doc, VisualTokenKind::QueueReportLocal),
            vec!["⟦local⟧"]
        );
        assert_eq!(
            tokens_of(doc, VisualTokenKind::QueueReportPublished),
            vec!["⟦published⟧"]
        );
        assert_eq!(
            tokens_of(doc, VisualTokenKind::QueueReportPublishedLocal),
            vec!["⟦published+local⟧"]
        );
    }
}
