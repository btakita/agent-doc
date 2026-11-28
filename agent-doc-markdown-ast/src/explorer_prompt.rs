//! Document Explorer's receipt-bearing prompt and its editable quote.

use std::ops::Range;

pub const PROMPT_HEADER: &str = "Document Explorer prompt";
pub const LEGACY_PROMPT_HEADERS: &[&str] = &[
    "Document Context Explorer prompt",
    "Repo Context Explorer question",
];
pub const ANSWER_INSTRUCTION: &str =
    "Please answer the quoted request and include a standalone HTML comment whose text is ";
pub const ANSWER_PREFIX: &str = "repo-context-answer:";

pub fn valid_receipt(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn request_id(line: &str) -> Option<&str> {
    let (_, suffix) = line.rsplit_once(ANSWER_INSTRUCTION)?;
    let suffix = suffix.strip_prefix(ANSWER_PREFIX)?;
    let (id, after_id) = suffix.split_at_checked(32)?;
    (valid_receipt(id) && after_id.starts_with(" in your matching response.")).then_some(id)
}

pub fn answer_receipt(line: &str) -> Option<&str> {
    let id = line
        .trim()
        .strip_prefix("<!-- repo-context-answer:")?
        .strip_suffix(" -->")?;
    valid_receipt(id).then_some(id)
}

/// The header after its caret, optional running marker, and Explorer title.
pub fn exchange_request_header(line: &str) -> Option<(&str, bool)> {
    let header = line.trim().strip_prefix('❯')?.trim_start();
    let active = header.strip_prefix("🚧 ");
    let header = active.unwrap_or(header);
    let header = header.strip_prefix(PROMPT_HEADER).or_else(|| {
        LEGACY_PROMPT_HEADERS
            .iter()
            .find_map(|prefix| header.strip_prefix(prefix))
    })?;
    Some((header, active.is_some()))
}

pub struct Quote<'a> {
    pub range: Range<usize>,
    pub prefix: &'a str,
    pub draft: String,
}

/// The consecutive quoted lines immediately after an exact request header.
pub fn quote_at<'a>(source: &'a str, start: usize, receipt: &str) -> Option<Quote<'a>> {
    let mut lines = source.get(start..)?.split_inclusive('\n');
    let header = lines.next()?;
    if request_id(header) != Some(receipt) {
        return None;
    }
    let start = start + header.len();
    let first = lines.next()?;
    let trimmed = first.trim_start();
    trimmed.strip_prefix("> ")?;
    let prefix = &first[..first.len() - trimmed.len() + 2];
    let mut end = start;
    let mut body = Vec::new();
    for line in std::iter::once(first).chain(lines) {
        let Some(text) = line.strip_prefix(prefix) else {
            break;
        };
        body.push(text.trim_end_matches(['\r', '\n']));
        end += line.len();
    }
    Some(Quote {
        range: start..end,
        prefix,
        draft: body.join("\n"),
    })
}
