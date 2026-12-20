//! Nested sub-prompts of a runnable list row (`#nestedsubprompts`).
//!
//! In a runnable list component (`agent:run`, its `agent:queue` / `agent:loop`
//! aliases) prose bullets beneath an explicit tracked `do` row can be its
//! **sub-prompts**. They carry instructions for the same tracked work. The
//! representation also supports legacy folded free-text rows.
//!
//! ```text
//! - do [#sync]
//!   - Start with GitHub, read-only.
//!   - Never print the Jira token.
//! ```
//!
//! is ONE queue head. Its text is the parent row followed by the child rows,
//! verbatim; the children are never independent heads, never dispatched on
//! their own, and never carry a lifecycle projection of their own.
//!
//! The tracked command keeps its prose children through claims and steering.
//! The legacy free-text representation also supports claim-time splitting
//! (`#nestedclaimsteer`).
//!
//! This module owns the text-level contract every layer shares:
//!
//! * [`split_subprompt_block`] separates a head's text into the parent part
//!   (the row plus any bullet-less `#queuecruft` continuation) and the
//!   sub-prompt block (the first indented list line onward);
//! * [`head_without_subprompts`] is the parent part alone. The head's work
//!   identity is derived from it, so editing, adding, striking or removing a
//!   child never changes which work the row names (a claim stays put and the
//!   edit is steering for the claim's owner);
//! * [`subprompt_row_is_eligible`] decides whether an indented list row can be
//!   a sub-prompt at all. A tracked-id directive (`do [#id]`, a bare `[#id]`)
//!   cannot: a subtree that contains one keeps the `#queuenest` / `#f1s3`
//!   group semantics, where the parent is a non-executable label and each
//!   tracked leaf is its own head.
//!
//! The segmentation itself (which lines a parent absorbs) lives with the two
//! queue enumerators (`agent_doc_markdown_ast::overlay` and
//! `agent_doc_queue::document_queue`), which both call
//! `agent_doc_markdown_ast::overlay::queue_subprompt_block_end`.

use crate::{QueueItemIdentity, strip_attempt_projection_prefix, strip_intent_tags};

/// Leading indentation width of `line`: spaces count one column, a tab four.
pub fn line_indent_width(line: &str) -> usize {
    line.chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .map(|ch| if ch == '\t' { 4 } else { 1 })
        .sum()
}

/// The content after a Markdown list marker, when `line` (any indentation) is a
/// list item: `- x`, `* x`, `+ x`, `N. x`, `N) x`, or an empty marker (`-`,
/// `N.`) the operator is still typing. `None` for anything else.
pub fn list_item_content(line: &str) -> Option<&str> {
    let trimmed = line.trim_start_matches([' ', '\t']).trim_end();
    if matches!(trimmed, "-" | "*" | "+") {
        return Some("");
    }
    for bullet in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(bullet) {
            return Some(rest);
        }
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 9 {
        return None;
    }
    let after = &trimmed[digits..];
    for marker in [". ", ") "] {
        if let Some(rest) = after.strip_prefix(marker) {
            return Some(rest);
        }
    }
    matches!(after, "." | ")").then_some("")
}

/// A top-level editor placeholder list marker (`-`, `*`, `+`, `N.`, `N)`) with
/// no item text. A trailing space still counts. Pressing Enter after a
/// `- prompt` leaves one, so it is not operator content: queue projection
/// must not write it back as an item.
///
/// An indented empty marker is not this placeholder. It is a blank subitem
/// (`#blanksubitem`, [`is_blank_subitem_line`]), which the queue keeps like an
/// empty Obsidian comment (`%% %%`, `%%%%`, `#commentleaf`): projection keeps
/// the line, and a parent whose only child is that leaf is not claimed or run.
pub fn is_empty_list_placeholder_line(line: &str) -> bool {
    line_indent_width(line) == 0 && is_empty_list_marker_line(line)
}

/// Any list marker with no item text, at any indentation.
pub fn is_empty_list_marker_line(line: &str) -> bool {
    list_item_content(line).is_some_and(|content| content.trim().is_empty())
}

/// `#blanksubitem`: an indented list marker with no item text (`  - `, or
/// `  -` after an editor strips the trailing space).
///
/// The operator leaves one under a queue row as a placeholder for agent-doc to
/// fill, for example under a pull-request URL whose title, branch, and status
/// comments the binary writes. It is a comment leaf ([`is_comment_leaf_line`]),
/// not a prompt: the queue keeps the line where the operator put it, and a
/// parent whose only children are comment leaves is not claimed or run.
pub fn is_blank_subitem_line(line: &str) -> bool {
    line_indent_width(line) > 0 && is_empty_list_marker_line(line)
}

/// A list row that is an empty comment leaf: an empty Obsidian comment
/// (`%% %%`, `%%%%`) at any indentation, or a blank subitem
/// ([`is_blank_subitem_line`]). `#commentleaf`, `#blanksubitem`.
pub fn is_comment_leaf_line(line: &str) -> bool {
    is_blank_subitem_line(line)
        || list_item_content(line)
            .is_some_and(|content| is_empty_obsidian_comment_content(content.trim()))
}

/// True when `trimmed` is only an Obsidian comment delimiter pair.
///
/// A real note (`%% author: tmstorm %%`) has a body and is a normal comment.
/// A bare `%%` opens a multiline comment and is not this leaf. Whitespace-only
/// pairs (`%% %%`, `%%%%`) are comment leaves, not editor placeholders.
pub fn is_empty_obsidian_comment_content(trimmed: &str) -> bool {
    let Some(inner) = trimmed
        .strip_prefix("%%")
        .and_then(|rest| rest.strip_suffix("%%"))
    else {
        return false;
    };
    inner.chars().all(char::is_whitespace)
}

/// True when `line` is an indented list item: the only line shape that can
/// open (or extend) a sub-prompt block beneath a parent row.
pub fn is_indented_list_line(line: &str) -> bool {
    line_indent_width(line) > 0 && list_item_content(line).is_some()
}

/// Whether an indented list row whose content (after its marker) is `content`
/// can be a sub-prompt of the row above it.
///
/// Everything is, except queue-native rows that carry their own scheduling
/// meaning:
///
/// * a tracked-id directive (`do [#id]`, `do #id`, a bare `[#id]` / `#id`
///   head), including one behind a stale lifecycle projection or a strike:
///   tracked work keeps its own lifecycle, `--done` target and backlog mirror
///   (`#queuenest` / `#f1s3`);
/// * a `preset ...` / `dispatch ...` line.
///
/// A `re [#id]` reference, an `[#id]: note` annotation, a struck child
/// (`~~done~~`), an intent-tagged line (`#gh-fix <url>`) and an empty
/// placeholder are all sub-prompt text.
pub fn subprompt_row_is_eligible(content: &str) -> bool {
    let work = strip_attempt_projection_prefix(content).trim();
    let work = strip_strike(work);
    let lower = work.to_ascii_lowercase();
    if lower.starts_with("preset ") || lower.starts_with("dispatch ") {
        return false;
    }
    if lower.starts_with("re [#") || lower.starts_with("re #") {
        return true;
    }
    if work.is_empty() {
        return true;
    }
    !QueueItemIdentity::from_prompt(&strip_intent_tags(work)).is_id_backed()
}

fn strip_strike(text: &str) -> &str {
    let text = text.trim();
    if let Some(inner) = text.strip_prefix("~~") {
        return inner.strip_suffix("~~").unwrap_or(inner).trim();
    }
    text
}

/// Split a queue head's text into its parent part and its sub-prompt block.
///
/// The block starts at the first line after the first that is an indented list
/// item ([`is_indented_list_line`]); the parent part is everything before it,
/// without the joining newline. `#queuecruft` continuation never carries a list
/// marker, so the split is unambiguous for every list-item head the queue
/// enumerators produce. Text without a block returns `(text, None)` unchanged.
pub fn split_subprompt_block(text: &str) -> (&str, Option<&str>) {
    let mut offset = 0usize;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        if index > 0 && is_indented_list_line(line.trim_end_matches(['\n', '\r'])) {
            let head = text[..offset].trim_end_matches(['\n', '\r']);
            return (head, Some(&text[offset..]));
        }
        offset += line.len();
    }
    (text, None)
}

/// The parent part of a head's text ([`split_subprompt_block`]).
pub fn head_without_subprompts(text: &str) -> &str {
    split_subprompt_block(text).0
}

/// True when `text` carries a sub-prompt block.
pub fn has_subprompts(text: &str) -> bool {
    split_subprompt_block(text).1.is_some()
}

/// A tracked command can own its nested prose without assigning it a second
/// work identity. Bare references retain their ordinary tree semantics.
pub fn is_tracked_do(text: &str) -> bool {
    let work = strip_attempt_projection_prefix(head_without_subprompts(text)).trim();
    let work = strip_intent_tags(work);
    work.split_once(' ')
        .is_some_and(|(verb, _)| verb.eq_ignore_ascii_case("do"))
        && QueueItemIdentity::from_prompt(&work).is_id_backed()
}

/// The sub-prompt rows of `text`: each indented list line's content after its
/// marker, with any following continuation lines of that row joined by `\n`.
pub fn subprompt_rows(text: &str) -> Vec<String> {
    let Some(block) = split_subprompt_block(text).1 else {
        return Vec::new();
    };
    let mut rows: Vec<String> = Vec::new();
    for line in block.lines() {
        if let Some(content) = list_item_content(line) {
            rows.push(content.trim().to_string());
        } else if let Some(last) = rows.last_mut() {
            last.push('\n');
            last.push_str(line.trim());
        }
    }
    rows
}

/// True when a sub-prompt row is closed: its content (after the list marker
/// and any stale projection prefix) is struck (`  - ~~done~~`). An answered
/// child reads as closed because the parent's strike strikes it too
/// ([`strike_subprompt_block`]); an operator can also close one by hand.
pub fn subprompt_row_is_struck(content: &str) -> bool {
    strip_attempt_projection_prefix(content)
        .trim_start()
        .starts_with("~~")
}

/// Whether the sub-prompt block beneath a **struck** parent carries new live
/// work (`#struckparentkids`): it holds at least one closed (struck) child and
/// at least one live, non-empty child.
///
/// The binary closes a parent by striking it and every child
/// ([`strike_subprompt_block`]), so a canonical closed block has no live
/// child. A live child beside struck ones was written under the closed
/// parent afterwards: it is new operator work for that parent, so the block
/// reopens as one live head instead of being swallowed by the strike.
///
/// A block with no struck child at all is the whole-block strike shape (a
/// parent struck by hand, or a strike from 0.35.558 that left the children
/// unstruck). It stays closed as before, and the next projection pass makes it
/// canonical by striking its children.
pub fn struck_parent_block_reopens(block: &str) -> bool {
    let mut struck = false;
    let mut live = false;
    for line in block.lines() {
        let Some(content) = list_item_content(line) else {
            continue;
        };
        if content.trim().is_empty() {
            continue;
        }
        if subprompt_row_is_struck(content) {
            struck = true;
        } else {
            live = true;
        }
    }
    struck && live
}

/// Strike every live child row of a sub-prompt block (`#struckparentkids`).
///
/// Closing a parent closes its children, and the document has to say so: an
/// answered child left unstruck under a struck parent reads as open work the
/// state already considers done. A child keeps its indentation and list
/// marker; the strike wraps its work text, from the first line through its
/// last wrapped line, and drops a stale binary-owned projection prefix as a
/// struck row does. Already-struck children and editor placeholders are kept
/// byte for byte. Returns the block unchanged when nothing is live.
pub fn strike_subprompt_block(block: &str) -> String {
    let lines: Vec<&str> = block.split_inclusive('\n').collect();
    let mut out = String::with_capacity(block.len() + 8);
    let mut index = 0usize;
    while index < lines.len() {
        let line = lines[index];
        let body = line.trim_end_matches(['\n', '\r']);
        let Some(content) = list_item_content(body) else {
            out.push_str(line);
            index += 1;
            continue;
        };
        // The row's wrapped lines: following lines that are not list items.
        let mut last = index;
        while last + 1 < lines.len()
            && list_item_content(lines[last + 1].trim_end_matches(['\n', '\r'])).is_none()
            && !lines[last + 1].trim().is_empty()
        {
            last += 1;
        }
        if content.trim().is_empty() || subprompt_row_is_struck(content) {
            for row_line in &lines[index..=last] {
                out.push_str(row_line);
            }
            index = last + 1;
            continue;
        }
        let marker_len = body.len() - content.len();
        // `#pipeprompt`: a stage glyph is bookkeeping, never struck text.
        let work = crate::struck_work_text(crate::pipe::strip_stage_glyph(content));
        out.push_str(&body[..marker_len]);
        out.push_str("~~");
        if last == index {
            out.push_str(work);
            out.push_str("~~");
            out.push_str(&line[body.len()..]);
        } else {
            out.push_str(work);
            out.push_str(&line[body.len()..]);
            for row_line in &lines[index + 1..last] {
                out.push_str(row_line);
            }
            let tail = lines[last];
            let tail_body = tail.trim_end_matches(['\n', '\r']);
            out.push_str(tail_body.trim_end());
            out.push_str("~~");
            out.push_str(&tail[tail_body.len()..]);
        }
        index = last + 1;
    }
    out
}

/// The parent part of a struck row without its strike wrapper, so a strike of
/// an already-struck parent (a reopened block, `#struckparentkids`) never
/// nests `~~~~x~~~~`. Accepts `~~x~~` and the annotated `#qstrikenote` shape
/// (`~~x~~ — auto-struck: …`); anything else is returned unchanged.
pub fn unwrap_struck_parent(head: &str) -> &str {
    let trimmed = head.trim();
    let Some(rest) = trimmed.strip_prefix("~~") else {
        return trimmed;
    };
    let inner = match rest.find("~~ — auto-struck: ") {
        Some(close) => &rest[..close],
        None => match rest.strip_suffix("~~") {
            Some(inner) => inner,
            None => return trimmed,
        },
    };
    let inner = inner.trim();
    if inner.is_empty() { trimmed } else { inner }
}

/// Remove binary-owned lifecycle projections that a child row carries.
///
/// Children never carry their own projection: the parent row's marker is the
/// item's progress (`#nestedsubprompts`). Rows written before sub-prompts were
/// folded into their parent were each projected as an independent head, so a
/// legacy child can still start with `🟡 [#subagent:x#1]` or a bare `📥`. The
/// binary owns those bytes, so the next projection pass removes them, with or
/// without an owner annotation. An operator pin on a child stays. Operator
/// text (including a struck child) is never touched. Returns `None` when
/// nothing changed.
pub fn strip_subprompt_projections(text: &str) -> Option<String> {
    let (head, block) = split_subprompt_block(text);
    let block = block?;
    let mut changed = false;
    let mut out = String::with_capacity(text.len());
    out.push_str(head);
    out.push('\n');
    for line in block.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let newline = &line[body.len()..];
        if let Some(content) = list_item_content(body)
            && !content.is_empty()
            && let Some(stripped) = crate::without_child_lifecycle_projection(content)
        {
            let prefix_len = body.len() - content.len();
            out.push_str(&body[..prefix_len]);
            out.push_str(&stripped);
            out.push_str(newline);
            changed = true;
            continue;
        }
        out.push_str(line);
    }
    changed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_separates_parent_from_its_nested_rows() {
        let text =
            "Parent work\n  continuation prose\n  - child one\n    child one wraps\n  - child two";
        let (head, block) = split_subprompt_block(text);
        assert_eq!(head, "Parent work\n  continuation prose");
        assert_eq!(
            block,
            Some("  - child one\n    child one wraps\n  - child two")
        );
        assert_eq!(
            subprompt_rows(text),
            vec![
                "child one\nchild one wraps".to_string(),
                "child two".to_string()
            ]
        );
        assert_eq!(split_subprompt_block("flat row"), ("flat row", None));
        assert_eq!(
            split_subprompt_block("row\n  wrapped prose only"),
            ("row\n  wrapped prose only", None)
        );
    }

    #[test]
    fn tracked_directives_are_not_subprompts_but_references_and_prose_are() {
        for ineligible in [
            "do [#a]",
            "🟡 [#subagent:x#1] do [#a]",
            "[#a]",
            "~~do [#a]~~",
            "preset #spec",
            "dispatch #spec",
        ] {
            assert!(!subprompt_row_is_eligible(ineligible), "{ineligible}");
        }
        for eligible in [
            "So this is the first subtask.",
            "🟡 [#subagent:pmsync#1] This is the second subtask.",
            "re [#a]",
            "[#a]: note about a",
            "~~done child~~",
            "#gh-fix https://github.com/o/r/issues/1",
            "",
        ] {
            assert!(subprompt_row_is_eligible(eligible), "{eligible:?}");
        }
    }

    #[test]
    fn empty_obsidian_comment_is_a_leaf_not_a_placeholder() {
        for line in ["  - %% %%", "  - %%%%", "  - %%   %%", "- %% %%"] {
            assert!(
                !is_empty_list_placeholder_line(line),
                "comment leaf must stay in the queue: {line}"
            );
            let content = list_item_content(line).unwrap().trim();
            assert!(is_empty_obsidian_comment_content(content), "{line}");
        }
        assert!(is_empty_list_placeholder_line("- "));
        assert!(is_empty_list_placeholder_line("-"));
        assert!(!is_empty_obsidian_comment_content("%% author: tmstorm %%"));
        assert!(!is_empty_obsidian_comment_content("%%"));
        for line in ["  - %% %%", "  - %%%%", "- %%%%"] {
            assert!(is_comment_leaf_line(line), "{line}");
            assert!(!is_blank_subitem_line(line), "{line}");
        }
    }

    /// `#blanksubitem`: an indented empty marker is a blank subitem the
    /// operator keeps as a placeholder, with or without the trailing space an
    /// editor may strip. A top-level empty marker is still an editor
    /// placeholder.
    #[test]
    fn blank_subitem_is_a_comment_leaf_top_level_marker_is_a_placeholder() {
        for line in ["  - ", "  -", "    - ", "\t-", "  * ", "  1. ", "  2)"] {
            assert!(is_blank_subitem_line(line), "{line:?}");
            assert!(is_comment_leaf_line(line), "{line:?}");
            assert!(!is_empty_list_placeholder_line(line), "{line:?}");
        }
        for line in ["- ", "-", "* ", "1. "] {
            assert!(is_empty_list_placeholder_line(line), "{line:?}");
            assert!(!is_blank_subitem_line(line), "{line:?}");
            assert!(!is_comment_leaf_line(line), "{line:?}");
        }
        for line in ["  - text", "  - %% note %%", "  text", ""] {
            assert!(!is_blank_subitem_line(line), "{line:?}");
        }
    }

    /// `#struckparentkids`: closing a parent strikes every live child so an
    /// answered child reads closed; struck children and placeholders keep
    /// their bytes, a wrapped child is struck through its last line, and a
    /// stale child projection is dropped inside the strike.
    #[test]
    fn striking_a_block_closes_every_live_child() {
        assert_eq!(
            strike_subprompt_block(concat!(
                "  - Describe the choices. Why do we need a SBX/STG id?\n",
                "  - ~~already done~~\n",
                "  - 🚧 [#subagent:x#1] legacy marked\n",
                "  - wrapped child\n",
                "    second line\n",
                "  1. ordered child",
            )),
            concat!(
                "  - ~~Describe the choices. Why do we need a SBX/STG id?~~\n",
                "  - ~~already done~~\n",
                "  - ~~legacy marked~~\n",
                "  - ~~wrapped child\n",
                "    second line~~\n",
                "  1. ~~ordered child~~",
            )
        );
        let closed = "  - ~~a~~\n  - ~~b~~\n";
        assert_eq!(strike_subprompt_block(closed), closed);
    }

    /// A struck parent reopens only for a live child beside struck ones; the
    /// whole-block strike shape (no child struck) and a fully struck block
    /// stay closed.
    #[test]
    fn a_live_child_beside_struck_children_reopens_a_struck_parent() {
        assert!(struck_parent_block_reopens(
            "  - ~~Describe the choices.~~\n  - I don't know if you understand that we moved onto project templates."
        ));
        assert!(!struck_parent_block_reopens("  - ~~a~~\n  - ~~b~~"));
        assert!(!struck_parent_block_reopens("  - a\n  - b"));
        assert!(!struck_parent_block_reopens("  - ~~a~~\n  - "));
        assert_eq!(unwrap_struck_parent("~~#req-id~~"), "#req-id");
        assert_eq!(
            unwrap_struck_parent("~~x~~ — auto-struck: answered (#ftstrike)"),
            "x"
        );
        assert_eq!(unwrap_struck_parent("live parent"), "live parent");
    }

    #[test]
    fn legacy_child_projections_are_binary_owned_and_removed() {
        let text = "📥 Parent\n  - 🚧 [#subagent:pmsync#1] first\n  - 🟡 [#subagent:pmsync#1] second\n  - ~~done~~";
        assert_eq!(
            strip_subprompt_projections(text).as_deref(),
            Some("📥 Parent\n  - first\n  - second\n  - ~~done~~")
        );
        // A bare lifecycle marker is the same projection, not operator text.
        // A pin on a child stays, on either side of the marker.
        assert_eq!(
            strip_subprompt_projections(
                "📥 Parent\n  - 📥 review the pull request\n  - 📌 📥 keep this pin\n  - 📥 📍 and this one\n"
            )
            .as_deref(),
            Some("📥 Parent\n  - review the pull request\n  - 📌 keep this pin\n  - 📍 and this one\n")
        );
        assert_eq!(
            strip_subprompt_projections("Parent\n  - 📌 first\n  - ~~done~~"),
            None
        );
        assert_eq!(
            strip_subprompt_projections("Parent\n  - first\n  - ~~done~~"),
            None
        );
        assert_eq!(strip_subprompt_projections("flat"), None);
    }
}
