//! `#looseends`: the retired open-work count token is removed from
//! live queue rows.
//!
//! Earlier binaries (9d07673718) rendered a binary-owned count
//! token right after a top-level row's attempt projection prefix:
//!
//! ```text
//! - ### 🙋 (1 decision, 1 running) [from:recovery key=…] follow up on …
//! ```
//!
//! The operator dropped it (`#q-aee56b8c9aac`): the Loose ends digest and the
//! tree's 🔒/🗑️ Guidance are the open-work signal, and both keep their one
//! classifier ([`crate::loose_ends::node_loose_end`]). No pass renders the
//! token any more.
//!
//! # Healing
//!
//! Documents written by those binaries still carry the token, so preflight
//! (after the lifecycle paint, before the digest, and on the snapshot) and
//! `queue sync` (in the digest write) run [`clear_open_counts`]: every live
//! queue row, top-level or nested, loses any token in its projection prefix,
//! and every other byte of the row stays. Struck rows are never edited (their
//! strike id ignores the token, see
//! [`crate::struck_prompt_response::strike_response_id`]). A document with no
//! token is answered by one byte scan, without parsing the queue, so a second
//! pass is a cheap no-op.
//!
//! # Recognition stays
//!
//! The token grammar ([`agent_doc_element_queue::open_count_token`]) is still
//! read as leading projection by [`agent_doc_element_queue::strip_attempt_projection_prefix`]
//! and both `strip_priority_markers`, so a row's identity, claim key,
//! ack-text match and dedupe key are the same before and after it is cleaned.

use anyhow::Result;

use crate::queue_tree::{QueueTreeOptions, queue_tree};

/// `line` (one queue row's first line, without its line ending) with every
/// open-work count token removed from its projection prefix, or `None` when
/// it carries none (or the line is not a live list row this pass may edit).
pub fn line_without_open_count(line: &str) -> Option<String> {
    let indent = line.len() - line.trim_start().len();
    let after_indent = &line[indent..];
    let marker = ["- ", "* ", "+ "]
        .into_iter()
        .find(|marker| after_indent.starts_with(marker))?;
    let body_start = indent + marker.len();
    let body = &line[body_start..];
    let heading = body
        .strip_prefix("###")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(0, |rest| body.len() - rest.trim_start().len());
    let text = &body[heading..];
    if text.trim_start().starts_with("~~") {
        return None;
    }
    let work = agent_doc_element_queue::strip_attempt_projection_prefix(text);
    if work.trim().is_empty() {
        return None;
    }
    let (prefix, removed) = without_open_count_tokens(&text[..text.len() - work.len()]);
    // Only the token is ever removed: a row without one keeps every byte.
    if !removed {
        return None;
    }
    let prefix = prefix.trim_end();
    let mut rendered = String::with_capacity(line.len());
    rendered.push_str(&line[..body_start + heading]);
    if !prefix.is_empty() {
        rendered.push_str(prefix);
        rendered.push(' ');
    }
    rendered.push_str(work);
    (rendered != line).then_some(rendered)
}

/// A projection prefix without any open-work count token in it, and whether
/// it held one.
fn without_open_count_tokens(prefix: &str) -> (String, bool) {
    let mut out = String::with_capacity(prefix.len());
    let mut removed = false;
    let mut rest = prefix;
    while let Some(at) = rest.find('(') {
        out.push_str(&rest[..at]);
        match agent_doc_element_queue::strip_open_count_token(&rest[at..]) {
            Some(after) => {
                removed = true;
                rest = after.trim_start();
            }
            None => {
                out.push('(');
                rest = &rest[at + 1..];
            }
        }
    }
    out.push_str(rest);
    (out, removed)
}

/// Whether any `(` in `document` opens a count token, the cheap test that
/// lets a healed document skip the queue parse.
fn may_carry_open_count(document: &str) -> bool {
    document
        .match_indices('(')
        .any(|(at, _)| agent_doc_element_queue::open_count_token(&document[at..]).is_some())
}

/// Remove the retired open-work count token from every live queue row (see
/// the module docs). `None` when no row carries one, so a second pass is a
/// no-op.
pub fn clear_open_counts(document: &str) -> Result<Option<String>> {
    if !may_carry_open_count(document) {
        return Ok(None);
    }
    let tree = queue_tree(document, &QueueTreeOptions::default())?;
    let mut lines: Vec<usize> = tree
        .nodes
        .iter()
        .filter(|node| !node.closed)
        .map(|node| node.line)
        .collect();
    if lines.is_empty() {
        return Ok(None);
    }
    lines.sort_unstable();
    lines.dedup();
    let mut out = String::with_capacity(document.len());
    let mut changed = false;
    let mut pending = lines.iter().peekable();
    for (number, line) in document.split_inclusive('\n').enumerate() {
        let number = number + 1;
        let mut edit = false;
        while let Some(at) = pending.peek() {
            if **at < number {
                pending.next();
                continue;
            }
            if **at == number {
                edit = true;
                pending.next();
            }
            break;
        }
        let ending_len = line.len() - line.trim_end_matches(['\n', '\r']).len();
        let (content, ending) = line.split_at(line.len() - ending_len);
        match edit.then(|| line_without_open_count(content)).flatten() {
            Some(rendered) => {
                changed = true;
                out.push_str(&rendered);
                out.push_str(ending);
            }
            None => out.push_str(line),
        }
    }
    Ok(changed.then_some(out))
}

#[cfg(test)]
#[path = "open_count_tests.rs"]
mod tests;
