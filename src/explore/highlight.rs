//! Presentation of one authoritative document snapshot in the terminal.

use super::{clip_to_width, printable};
use agent_doc_document::markdown_highlight::{MarkdownSyntax, markdown_syntax_ranges};
use agent_doc_syntax::{VisualTokenKind, collect_visual_tokens};
use crossterm::cursor::MoveTo;
use crossterm::queue;
use crossterm::style::{
    Attribute, Color, ContentStyle, Print, ResetColor, SetAttribute, SetAttributes,
    SetForegroundColor,
};
use std::collections::{BTreeMap, btree_map::Entry};
use std::io::{self, Write};
use std::ops::Range;

pub(super) fn enabled() -> bool {
    !std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
        && std::env::var_os("TERM").as_deref() != Some("dumb".as_ref())
}

pub(super) type Highlights = Vec<(Range<usize>, ContentStyle)>;

#[derive(Clone)]
pub(super) struct PreviewRow {
    pub(super) index: usize,
    pub(super) bytes: Range<usize>,
    gutter: bool,
}

pub(super) struct SourcePreview {
    content: String,
    lines: Vec<Range<usize>>,
    highlights: Highlights,
}

impl SourcePreview {
    pub(super) fn new(content: String, enabled: bool) -> Self {
        let mut offset = 0;
        let lines = content
            .split_inclusive('\n')
            .map(|raw| {
                let line = raw
                    .strip_suffix('\n')
                    .map_or(raw, |line| line.strip_suffix('\r').unwrap_or(line));
                let range = offset..offset + line.len();
                offset += raw.len();
                range
            })
            .collect();
        // The projection owns both text and byte ranges, so refresh replaces
        // them together. Scrolling and resizing only read the visible spans.
        let highlights = if enabled {
            highlight_ranges(&content)
        } else {
            Vec::new()
        };
        Self {
            content,
            lines,
            highlights,
        }
    }

    pub(super) fn line_count(&self) -> usize {
        self.lines.len()
    }

    pub(super) fn line(&self, index: usize) -> &str {
        &self.content[self.lines[index].clone()]
    }

    pub(super) fn text(&self, lines: Range<usize>) -> &str {
        let start = self
            .lines
            .get(lines.start)
            .map_or(self.content.len(), |line| line.start);
        let end = self
            .lines
            .get(lines.end)
            .map_or(self.content.len(), |line| line.start);
        &self.content[start..end]
    }

    pub(super) fn line_row(&self, index: usize) -> PreviewRow {
        PreviewRow {
            index,
            bytes: 0..self.lines[index].len(),
            gutter: true,
        }
    }

    pub(super) fn wrapped_rows(&self, lines: Range<usize>, width: u16) -> Vec<PreviewRow> {
        let mut rows = Vec::new();
        for index in lines {
            let line = self.line(index);
            let prefix_width = line_prefix(index).len();
            let width = usize::from(width);
            let gutter = width >= prefix_width + 2;
            let text_width = if gutter { width - prefix_width } else { width };
            let mut start = 0;
            loop {
                let mut available = text_width;
                let mut end = start + clip_to_width(&line[start..], &mut available).len();
                if end == start
                    && let Some(c) = line[start..].chars().next()
                {
                    // A wide glyph on a one-column terminal cannot fit, but
                    // it must not prevent later text from being reached.
                    end += c.len_utf8();
                }
                rows.push(PreviewRow {
                    index,
                    bytes: start..end,
                    gutter,
                });
                if end == line.len() {
                    break;
                }
                start = end;
            }
        }
        rows
    }

    #[cfg(test)]
    fn print_line(
        &self,
        output: &mut impl Write,
        x: u16,
        y: u16,
        width: u16,
        index: usize,
        active: bool,
    ) -> io::Result<()> {
        self.print_row(output, x, y, width, &self.line_row(index), active)
    }

    pub(super) fn print_row(
        &self,
        output: &mut impl Write,
        x: u16,
        y: u16,
        width: u16,
        row: &PreviewRow,
        active: bool,
    ) -> io::Result<()> {
        let mut columns = usize::from(width);
        let prefix = if row.gutter {
            let numbered = line_prefix(row.index);
            if row.bytes.start == 0 {
                numbered
            } else {
                " ".repeat(numbered.len())
            }
        } else {
            String::new()
        };
        let visible_prefix = clip_to_width(&prefix, &mut columns);
        if active {
            queue!(output, SetAttribute(Attribute::Reverse))?;
        }
        queue!(output, MoveTo(x, y), Print(visible_prefix))?;
        if visible_prefix.len() == prefix.len() {
            let start = self.lines[row.index].start + row.bytes.start;
            let end =
                start + clip_to_width(&self.line(row.index)[row.bytes.clone()], &mut columns).len();
            print_spans(output, &self.content, start..end, &self.highlights, active)?;
        }
        if active {
            queue!(output, SetAttribute(Attribute::Reset))?;
        }
        Ok(())
    }

    pub(super) fn outline_highlights(&self, label: &str, line: usize) -> Highlights {
        let Some(source) = self.lines.get(line) else {
            return highlight_ranges(label);
        };
        let source_text = &self.content[source.clone()];
        if let Some((heading, marker)) = label.rsplit_once(" · ")
            && projected_component_marker(source_text, marker)
        {
            let mut highlights = self.label_highlights(heading, source);
            highlights.push((label.len() - marker.len()..label.len(), marker_style()));
            highlights
        } else if projected_component_marker(source_text, label) {
            vec![(0..label.len(), marker_style())]
        } else {
            self.label_highlights(label, source)
        }
    }

    fn label_highlights(&self, label: &str, source: &Range<usize>) -> Highlights {
        let source_text = &self.content[source.clone()];
        // The outline compacts its labels and can add an ellipsis or project
        // text from a different line. Reuse source spans where the text aligns.
        let matching_text = match source_text.find(label) {
            Some(offset) => Some((offset, label.len())),
            None => label.strip_suffix('…').and_then(|prefix| {
                source_text
                    .find(prefix)
                    .map(|offset| (offset, prefix.len()))
            }),
        };
        let Some((offset, len)) = matching_text else {
            return highlight_ranges(label);
        };
        let start = source.start + offset;
        intersecting_spans(&self.highlights, start..start + len)
            .map(|(range, style)| (range.start - start..range.end - start, style))
            .collect()
    }
}

fn line_prefix(index: usize) -> String {
    format!("{:>4}  ", index + 1)
}

fn projected_component_marker(source: &str, label: &str) -> bool {
    let name = label.split_once(" (").map_or(label, |(name, _)| name);
    name.starts_with("agent:")
        && source.split_once("<!--").is_some_and(|(_, marker)| {
            marker.trim_start().strip_prefix(name).is_some_and(|rest| {
                rest.starts_with(char::is_whitespace) || rest.starts_with("-->")
            })
        })
}

fn marker_style() -> ContentStyle {
    ContentStyle {
        foreground_color: Syntax::Marker.style().0,
        ..ContentStyle::default()
    }
}

fn intersecting_spans(
    highlights: &[(Range<usize>, ContentStyle)],
    visible: Range<usize>,
) -> impl Iterator<Item = (Range<usize>, ContentStyle)> + '_ {
    let start = highlights.partition_point(|(range, _)| range.end <= visible.start);
    let end = visible.end;
    highlights[start..]
        .iter()
        .take_while(move |(range, _)| range.start < end)
        .map(move |(range, style)| (range.start.max(visible.start)..range.end.min(end), *style))
}

pub(super) fn print_spans(
    output: &mut impl Write,
    text: &str,
    visible: Range<usize>,
    highlights: &[(Range<usize>, ContentStyle)],
    selected: bool,
) -> io::Result<()> {
    if visible.is_empty() {
        return Ok(());
    }
    let mut cursor = visible.start;
    let end = visible.end;
    for (range, style) in intersecting_spans(highlights, visible) {
        if cursor < range.start {
            print_text(output, &text[cursor..range.start])?;
        }
        if let Some(color) = style.foreground_color {
            queue!(output, SetForegroundColor(color))?;
        }
        queue!(output, SetAttributes(style.attributes))?;
        print_text(output, &text[range.clone()])?;
        queue!(output, ResetColor)?;
        // ResetColor emits SGR 0 on ANSI terminals and clears reverse video.
        if selected {
            queue!(output, SetAttribute(Attribute::Reverse))?;
        }
        cursor = range.end;
    }
    if cursor < end {
        print_text(output, &text[cursor..end])?;
    }
    Ok(())
}

fn print_text(output: &mut impl Write, text: &str) -> io::Result<()> {
    queue!(output, Print(printable(text).collect::<String>()))
}

// Later variants take foreground precedence. Attributes can compose, so a
// heading with an emphasized link preserves the heading and emphasis styles.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Syntax {
    Italic,
    Bold,
    Strike,
    Comment,
    Heading,
    Link,
    Marker,
    Tag,
    LocalReport,
    PublishedReport,
    PublishedLocalReport,
    Prompt,
    Code,
}

impl Syntax {
    fn markdown(kind: MarkdownSyntax) -> Self {
        match kind {
            MarkdownSyntax::Heading => Self::Heading,
            MarkdownSyntax::Emphasis => Self::Italic,
            MarkdownSyntax::Strong => Self::Bold,
            MarkdownSyntax::Strikethrough => Self::Strike,
            MarkdownSyntax::Link => Self::Link,
            MarkdownSyntax::Code => Self::Code,
        }
    }

    fn agent_doc(kind: VisualTokenKind) -> Option<Self> {
        match kind {
            VisualTokenKind::ComponentOpen
            | VisualTokenKind::ComponentClose
            | VisualTokenKind::PatchOpen
            | VisualTokenKind::PatchClose
            | VisualTokenKind::Boundary => Some(Self::Marker),
            VisualTokenKind::ScratchComment | VisualTokenKind::ScratchCommentBody => {
                Some(Self::Comment)
            }
            VisualTokenKind::Prompt => Some(Self::Prompt),
            VisualTokenKind::ResponseHeading => Some(Self::Heading),
            VisualTokenKind::TrackedId | VisualTokenKind::LabelTag => Some(Self::Tag),
            VisualTokenKind::QueueReportLocal => Some(Self::LocalReport),
            VisualTokenKind::QueueReportPublished => Some(Self::PublishedReport),
            VisualTokenKind::QueueReportPublishedLocal => Some(Self::PublishedLocalReport),
            VisualTokenKind::ComponentBody
            | VisualTokenKind::Recent1
            | VisualTokenKind::Recent2
            | VisualTokenKind::Recent3
            | VisualTokenKind::Bold
            | VisualTokenKind::Italic
            // Explore already bolds headings from the markdown parser. The
            // editor token must not paint that heading a second time.
            | VisualTokenKind::Header => None,
        }
    }

    fn style(self) -> (Option<Color>, Option<Attribute>) {
        match self {
            Self::Italic => (None, Some(Attribute::Italic)),
            Self::Bold => (None, Some(Attribute::Bold)),
            Self::Strike => (None, Some(Attribute::CrossedOut)),
            Self::Comment => (Some(Color::DarkGrey), None),
            Self::Heading => (Some(Color::Cyan), Some(Attribute::Bold)),
            Self::Link => (Some(Color::Blue), Some(Attribute::Underlined)),
            Self::Marker => (Some(Color::Magenta), None),
            Self::Tag => (Some(Color::Yellow), None),
            Self::LocalReport => (Some(Color::DarkYellow), None),
            Self::PublishedReport => (Some(Color::Green), None),
            Self::PublishedLocalReport => (Some(Color::Cyan), None),
            Self::Prompt => (Some(Color::Green), Some(Attribute::Bold)),
            Self::Code => (Some(Color::DarkCyan), None),
        }
    }

    fn css_class(self) -> (Option<&'static str>, Option<&'static str>) {
        match self {
            Self::Italic => (None, Some("hl-italic")),
            Self::Bold => (None, Some("hl-bold")),
            Self::Strike => (None, Some("hl-strike")),
            Self::Comment => (Some("hl-comment"), None),
            Self::Heading => (Some("hl-heading"), Some("hl-bold")),
            Self::Link => (Some("hl-link"), Some("hl-underline")),
            Self::Marker => (Some("hl-marker"), None),
            Self::Tag => (Some("hl-tag"), None),
            Self::LocalReport => (Some("hl-local"), None),
            Self::PublishedReport => (Some("hl-published"), None),
            Self::PublishedLocalReport => (Some("hl-published-local"), None),
            Self::Prompt => (Some("hl-prompt"), Some("hl-bold")),
            Self::Code => (Some("hl-code"), None),
        }
    }
}

fn syntax_spans(content: &str) -> Vec<(Range<usize>, BTreeMap<Syntax, usize>)> {
    let markdown =
        markdown_syntax_ranges(content).map(|(range, kind)| (range, Syntax::markdown(kind)));
    let agent_doc = collect_visual_tokens(content)
        .into_iter()
        .filter_map(|token| Syntax::agent_doc(token.kind).map(|s| (token.start..token.end, s)));
    let mut edges: Vec<_> = markdown
        .chain(agent_doc)
        .filter(|(range, _)| !range.is_empty())
        .flat_map(|(range, syntax)| [(range.start, true, syntax), (range.end, false, syntax)])
        .collect();
    edges.sort_unstable();

    let mut spans: Vec<(Range<usize>, BTreeMap<Syntax, usize>)> = Vec::new();
    let mut active = BTreeMap::<Syntax, usize>::new();
    let mut start = 0;
    for (offset, entering, syntax) in edges {
        if start < offset && !active.is_empty() {
            if let Some((previous, previous_active)) = spans.last_mut()
                && previous.end == start
                && *previous_active == active
            {
                previous.end = offset;
            } else {
                spans.push((start..offset, active.clone()));
            }
        }
        if entering {
            *active.entry(syntax).or_default() += 1;
        } else if let Entry::Occupied(mut entry) = active.entry(syntax) {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
        start = offset;
    }
    spans
}

fn highlight_ranges(content: &str) -> Highlights {
    syntax_spans(content)
        .into_iter()
        .map(|(range, active)| (range, active_style(&active)))
        .collect()
}

/// HTML for the browser editor's highlight layer. Classes follow the same
/// precedence as the terminal source pane. The result is escaped text plus
/// `<span class="...">` wrappers, safe to assign as `innerHTML`.
pub(crate) fn browser_highlight_html(content: &str) -> String {
    let mut html = String::with_capacity(content.len());
    let mut cursor = 0;
    for (range, active) in syntax_spans(content) {
        if cursor < range.start {
            push_html_text(&mut html, &content[cursor..range.start]);
        }
        let class = syntax_css_classes(&active);
        if class.is_empty() {
            push_html_text(&mut html, &content[range.clone()]);
        } else {
            html.push_str("<span class=\"");
            html.push_str(&class);
            html.push_str("\">");
            push_html_text(&mut html, &content[range.clone()]);
            html.push_str("</span>");
        }
        cursor = range.end;
    }
    if cursor < content.len() {
        push_html_text(&mut html, &content[cursor..]);
    }
    html
}

fn syntax_css_classes(active: &BTreeMap<Syntax, usize>) -> String {
    if active.contains_key(&Syntax::Code) {
        return "hl-code".to_owned();
    }
    // Same rule as `active_style`: later variants replace the foreground.
    // Attributes still compose. The first color used to win, so a link inside
    // a heading stayed heading-cyan in the browser and link-blue in `explore`.
    let mut classes = Vec::new();
    let mut color: Option<&'static str> = None;
    for syntax in active.keys() {
        let (syntax_color, attribute) = syntax.css_class();
        if syntax_color.is_some() {
            color = syntax_color;
        }
        if let Some(attribute) = attribute
            && !classes.contains(&attribute)
        {
            classes.push(attribute);
        }
    }
    if let Some(color) = color {
        classes.insert(0, color);
    }
    classes.join(" ")
}

fn push_html_text(html: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            _ => html.push(ch),
        }
    }
}

fn active_style(active: &BTreeMap<Syntax, usize>) -> ContentStyle {
    if active.contains_key(&Syntax::Code) {
        // Markup inside code stays literal, even for overlapping outer styles.
        return ContentStyle {
            foreground_color: Syntax::Code.style().0,
            ..ContentStyle::default()
        };
    }
    let mut style = ContentStyle::default();
    for syntax in active.keys() {
        let (foreground, attribute) = syntax.style();
        style.foreground_color = foreground.or(style.foreground_color);
        if let Some(attribute) = attribute {
            style.attributes.set(attribute);
        }
    }
    style
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outline_uses_source_syntax_and_styles_projected_component_labels() {
        let source = concat!(
            "## Plan **now** <!-- agent:run id=main -->\n",
            "- ~~Ship~~ [#item] and [Docs][ref]\n",
            "\n[ref]: https://example.test\n",
        );
        let preview = SourcePreview::new(source.to_owned(), true);
        let at = |spans: &Highlights, byte| {
            spans
                .iter()
                .find(|(range, _)| range.contains(&byte))
                .unwrap()
                .1
        };

        let heading = "Plan **now** · agent:run (main)";
        let spans = preview.outline_highlights(heading, 0);
        assert_eq!(at(&spans, 0).foreground_color, Some(Color::Cyan));
        assert_eq!(
            at(&spans, heading.find("agent:run").unwrap()).foreground_color,
            Some(Color::Magenta),
        );
        assert_eq!(
            preview.outline_highlights("agent:run (main)", 0),
            [(0..16, marker_style())],
        );

        let row = "~~Ship~~ [#item] and [Docs][ref]";
        let spans = preview.outline_highlights(row, 1);
        assert!(
            at(&spans, row.find("Ship").unwrap())
                .attributes
                .has(Attribute::CrossedOut)
        );
        assert_eq!(
            at(&spans, row.find("[#item]").unwrap()).foreground_color,
            Some(Color::Yellow),
        );
        assert_eq!(
            at(&spans, row.find("[Docs]").unwrap()).foreground_color,
            Some(Color::Blue),
        );

        let spans = preview.outline_highlights("~~Ship~~ [#item]…", 1);
        assert_eq!(spans.last().unwrap().0.end, "~~Ship~~ [#item]".len());
        let spans = preview.outline_highlights("`fallback`", 2);
        assert_eq!(at(&spans, 0).foreground_color, Some(Color::DarkCyan));
    }

    #[test]
    fn highlights_markdown_and_agent_doc_without_interpreting_code_contents() {
        let source = "# Hé界ding **_nested_** [link](https://example.test)

<!-- agent:exchange -->

❯ Prompt

### Re: Reply

<!-- /agent:exchange -->

- Work [#task] [recommended] ⟦local⟧

<!-- comment -->

~~struck~~ `[#literal] **inline**`

```rust
<!-- agent:queue -->
# Code [#fenced]
```

    # [#indented]
";
        let highlights = highlight_ranges(source);
        let style_at = |needle: &str| {
            let byte = source.find(needle).unwrap();
            highlights
                .iter()
                .find_map(|(range, style)| range.contains(&byte).then_some(*style))
                .unwrap_or_else(|| panic!("missing highlight for {needle}"))
        };
        assert_eq!(style_at("Hé界ding").foreground_color, Some(Color::Cyan));
        let nested = style_at("nested");
        assert!(nested.attributes.has(Attribute::Bold));
        assert!(nested.attributes.has(Attribute::Italic));
        assert_eq!(nested.foreground_color, Some(Color::Cyan));
        assert!(style_at("link").attributes.has(Attribute::Underlined));
        assert!(style_at("struck").attributes.has(Attribute::CrossedOut));
        assert_eq!(
            style_at("agent:exchange").foreground_color,
            Some(Color::Magenta)
        );
        assert_eq!(style_at("❯ Prompt").foreground_color, Some(Color::Green));
        assert_eq!(style_at("Re: Reply").foreground_color, Some(Color::Cyan));
        assert_eq!(style_at("[#task]").foreground_color, Some(Color::Yellow));
        assert_eq!(
            style_at("[recommended]").foreground_color,
            Some(Color::Yellow)
        );
        assert_eq!(
            style_at("⟦local⟧").foreground_color,
            Some(Color::DarkYellow)
        );
        assert_eq!(style_at("comment").foreground_color, Some(Color::DarkGrey));
        for needle in [
            "[#literal]",
            "```rust",
            "agent:queue",
            "[#fenced]",
            "[#indented]",
        ] {
            let code = style_at(needle);
            assert_eq!(code.foreground_color, Some(Color::DarkCyan), "{needle}");
            assert!(code.attributes.is_empty(), "{needle}");
        }
        assert!(
            highlights
                .windows(2)
                .all(|pair| pair[0].0.end <= pair[1].0.start)
        );
    }

    #[test]
    fn renders_styled_source_without_leaking_controls_or_counting_escape_sequences_as_cells() {
        let content = "first\r\n**é界**\x1bnext\r\n".to_owned();
        let preview = SourcePreview::new(content.clone(), true);
        assert_eq!(preview.line_count(), 2);
        let mut styled = Vec::new();
        preview.print_line(&mut styled, 0, 0, 15, 1, false).unwrap();
        let styled = String::from_utf8(styled).unwrap();
        assert!(styled.ends_with("   2  \x1b[1m**é界**\x1b[0m n"));

        let mut plain = Vec::new();
        SourcePreview::new(content, false)
            .print_line(&mut plain, 0, 0, 15, 1, false)
            .unwrap();
        let plain = String::from_utf8(plain).unwrap();
        assert!(plain.ends_with("   2  **é界** n"));
        assert!(!plain.contains("\x1b[1m"));

        let preview = SourcePreview::new("# 界".to_owned(), true);
        let mut clipped = Vec::new();
        preview.print_line(&mut clipped, 0, 0, 9, 0, false).unwrap();
        let clipped = String::from_utf8(clipped).unwrap();
        assert!(clipped.ends_with("# \x1b[0m"));
        assert!(!clipped.contains('界'));
    }

    #[test]
    fn browser_highlight_html_uses_terminal_classes_and_escapes_text() {
        let html =
            browser_highlight_html("# Title\n<!-- agent:status -->\n- [#id] `code` <raw> & more\n");
        assert!(html.contains("<span class=\"hl-heading hl-bold\">"));
        assert!(html.contains("Title"));
        assert!(html.contains("hl-marker"));
        assert!(html.contains("hl-tag"));
        assert!(html.contains("hl-code"));
        assert!(html.contains("&lt;raw&gt;"));
        assert!(html.contains("&amp; more"));
        assert!(!html.contains("<raw>"));
        assert!(!html.contains("<script"));
    }

    #[test]
    fn browser_highlight_html_lets_later_syntax_take_the_foreground() {
        let html = browser_highlight_html("## See [docs](https://example.test)\n");
        let docs = html.find("docs").expect("link text");
        let open = html[..docs].rfind("<span class=\"").expect("span");
        let class_start = open + "<span class=\"".len();
        let class_end = html[class_start..]
            .find('"')
            .map(|end| class_start + end)
            .expect("class end");
        let class = &html[class_start..class_end];
        assert_eq!(
            class.split_whitespace().next(),
            Some("hl-link"),
            "a link inside a heading uses the link color, matching explore: {class} in {html}"
        );
        assert!(
            class.split_whitespace().any(|item| item == "hl-bold"),
            "{class}"
        );
        assert!(
            class.split_whitespace().any(|item| item == "hl-underline"),
            "{class}"
        );
        assert!(
            !class.split_whitespace().any(|item| item == "hl-heading"),
            "{class}"
        );
    }
}
