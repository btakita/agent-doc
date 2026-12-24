//! # Module: element
//!
//! ## Spec
//! - Defines `Component`, the parsed representation of a bounded document region delimited by
//!   `<!-- agent:name [attrs...] -->` (open) and `<!-- /agent:name -->` (close) HTML comments.
//! - `parse(doc)` scans the raw document bytes for `<!--` / `-->` comment pairs, builds a
//!   stack-based nesting model, and returns all `Component` values sorted by `open_start`.
//! - Markers that appear inside fenced code blocks (backtick or tilde) or inline code spans are
//!   skipped; `find_code_ranges(doc)` uses the `pulldown-cmark` AST (CommonMark-compliant) to
//!   locate these regions, plus same-line backtick spans (`find_line_local_code_spans`) that the
//!   AST does not report inside HTML blocks or after an unmatched backtick (GH 90).
//!   `structural_marker_occurrences(text)` is the shared "marker outside prose" scanner used by
//!   the replay guard and the write-time landability check.
//! - `is_agent_marker(comment_text)` classifies whether the inner text of a comment is an
//!   agent open/close marker vs. an ordinary HTML comment.
//! - Component names must match `[a-zA-Z0-9][a-zA-Z0-9-]*`; invalid names, unmatched opens,
//!   unmatched closes, and mismatched open/close pairs all return `Err`.
//! - `Unclosed` and `Mismatched` errors carry the 1-based line of the offending opening (and
//!   closing) marker, so a refusal names the exact line to fix (`#inlinecodemarker`).
//! - `boundary:*` prefixed markers (`<!-- agent:boundary:ID -->`) are recognised and skipped
//!   during component parsing; they are not treated as component open tags.
//! - Opening markers may carry space-separated `key=value` inline attributes
//!   (e.g., `patch=append`). `patch=` takes precedence over the legacy `mode=` alias;
//!   `patch_mode()` encapsulates this lookup.
//! - An opening marker may share a line with any ATX heading (`#`..`######`, any
//!   heading text), e.g. `## Queue: Main <!-- agent:run id="main" -->`. Closing
//!   markers and all other opening-marker shapes remain standalone; see
//!   [`component_heading_prefix_matches_tag`].
//! - Tag-related parse and structural errors preserve the exact source spelling
//!   (`agent:run`, not the internal `queue` projection) and report its line in
//!   the document target being validated.
//! - The non-agent comment fast path only previews comment text on UTF-8 char boundaries, so
//!   ordinary prose comments near multibyte glyphs never panic the parser.
//! - Marker `open_end` / `close_end` byte offsets include a trailing newline when present,
//!   so that content slices are clean.
//! - `replace_content(doc, new_content)` rebuilds the document preserving both markers,
//!   replacing only the bytes between them.
//! - `append_with_caret(doc, content, caret_offset)` appends content after existing text, or
//!   inserts before the caret line when the caret falls inside the component.
//! - `append_with_boundary(doc, content, boundary_id)` locates `<!-- agent:boundary:ID -->`
//!   inside the component (skipping any occurrence that lives inside a code block), replaces it
//!   with the new content, and re-inserts a fresh boundary marker; falls back to
//!   `append_with_caret` when no boundary is found.
//!
//! ## Agentic Contracts
//! - `parse` is pure and deterministic: identical input always yields identical output.
//! - All byte offsets (`open_start`, `open_end`, `close_start`, `close_end`) are valid UTF-8
//!   char boundaries within the document string they were parsed from.
//! - `content(doc)` returns exactly `&doc[open_end..close_start]` — no allocation.
//! - `replace_content` and `append_with_*` never mutate the original `&str`; they return a
//!   new `String` with all offsets consistent for a fresh `parse` call.
//! - Markers inside any code region (fenced block or inline span) are never parsed as
//!   components and never mutated by any append/replace operation.
//! - `append_with_boundary` always re-inserts a boundary marker with a fresh UUID, preserving
//!   the invariant that exactly one boundary exists inside the component after each write.
//! - Unknown or malformed `key=value` tokens in inline attributes are silently discarded;
//!   they never cause a parse error.
//!
//! ## Evals
//! - single_range: doc with one component → one `Component`, correct name and content slice
//! - nested_ranges: outer + inner components → two entries sorted outer-first
//! - siblings: two adjacent components → two entries, each with correct content
//! - no_ranges: plain markdown → empty vec, no error
//! - unmatched_open_error: open without close → `Err` containing "unclosed component"
//! - unmatched_close_error: close without open → `Err` containing "without matching open"
//! - mismatched_names_error: `<!-- agent:foo -->…<!-- /agent:bar -->` → `Err` "mismatched"
//! - invalid_name: name starting with `-` → `Err` "invalid component name"
//! - markers_in_fenced_code_block_ignored: marker inside ``` block → not parsed as component
//! - markers_in_inline_code_ignored: marker inside `` `…` `` span → not parsed
//! - markers_in_tilde_fence_ignored: marker inside ~~~ block → not parsed
//! - markers_in_indented_fenced_code_block_ignored: up-to-3-space-indented fence → not parsed
//! - double_backtick_comment_before_agent_marker: `` `<!--` `` followed by real marker → one component
//! - parse_component_with_patch_attr: `patch=append` on opening tag → `patch_mode()` = "append"
//! - patch_attr_takes_precedence_over_mode: both `patch=` and `mode=` present → `patch=` wins
//! - mode_attr_backward_compat: only `mode=append` present → `patch_mode()` = "append"
//! - replace_roundtrip: replace content, re-parse → one component with new content
//! - append_with_boundary_no_code_block: boundary found → content inserted, old ID consumed, new boundary present
//! - append_with_boundary_skips_code_block: boundary inside code block skipped, real boundary used

use anyhow::Result;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::collections::HashMap;
use std::fmt;

/// Canonical component name for the backlog/pending component.
pub const BACKLOG_COMPONENT: &str = "backlog";

/// Canonical document marker name for the runnable work component.
pub const RUN_COMPONENT: &str = "run";

/// Backward-compatible document marker alias for [`RUN_COMPONENT`].
pub const QUEUE_COMPONENT_ALIAS: &str = "queue";

/// Legacy alias for the backlog component.
pub const BACKLOG_ALIAS: &str = "pending";

/// Canonical component name for the completed/reaped backlog archive.
pub const BACKLOG_DONE_COMPONENT: &str = "done";

/// Canonical component name for tracked work awaiting human review.
pub const REVIEW_COMPONENT: &str = "review";

/// Canonical component name for the binary-owned active-work index.
pub const ACTIVE_COMPONENT: &str = "active";

/// Canonical component name for the live worktree inventory.
pub const WORKTREES_COMPONENT: &str = "worktrees";

/// Empty `agent:worktrees` section. The leading newline is the blank line
/// between managed sections in the document template.
pub const WORKTREES_SECTION: &str =
    "\n## Worktrees <!-- agent:worktrees -->\n<!-- /agent:worktrees -->\n";

/// Canonical component name for the synced-graph frontier (`#agentwork`).
pub const WORK_COMPONENT: &str = "work";

/// Empty `agent:work` section. It sits immediately after `agent:status` and
/// before `agent:loose-ends` in the document template.
pub const WORK_SECTION: &str = "\n## Work <!-- agent:work -->\n<!-- /agent:work -->\n";

/// Legacy alias for [`ACTIVE_COMPONENT`].
pub const OPEN_ITEMS_COMPONENT_ALIAS: &str = "open-items";

/// Canonical component name for the icebox component.
pub const ICEBOX_COMPONENT: &str = "icebox";

/// Canonical component name for the conversation exchange.
const EXCHANGE_COMPONENT: &str = "exchange";

/// Internal component name for runnable queue work.
///
/// `agent:loop` is the canonical spelling for a repeating run, while the
/// legacy `agent:queue loop` spelling remains accepted. Both project onto the
/// same queue model internally; the raw marker bytes remain untouched.
pub const QUEUE_COMPONENT: &str = "queue";

/// Canonical component name for repeating queue work.
pub const LOOP_COMPONENT: &str = "loop";

/// Normalize public document marker names to the stable internal queue model.
///
/// Queue is retained as the internal semantic name so persisted node keys, IPC
/// operations, and existing integrations do not churn. New documents use
/// `agent:run` or `agent:loop`; all three public spellings project to `queue`.
pub fn canonical_component_name(name: &str) -> &str {
    match name {
        RUN_COMPONENT | QUEUE_COMPONENT_ALIAS | LOOP_COMPONENT => QUEUE_COMPONENT,
        OPEN_ITEMS_COMPONENT_ALIAS => ACTIVE_COMPONENT,
        _ => name,
    }
}

/// Every public marker spelling that projects to [`QUEUE_COMPONENT`]
/// (`agent:run`, `agent:queue`, `agent:loop`).
pub const QUEUE_MARKER_NAMES: [&str; 3] = [RUN_COMPONENT, QUEUE_COMPONENT_ALIAS, LOOP_COMPONENT];

/// Cheap pre-check before a queue parse (`#treestatusquery`): false only
/// when `text` holds none of the [`QUEUE_MARKER_NAMES`] as `agent:<name>`, so
/// it cannot contain a queue component. A true answer is only a maybe; the
/// parser decides. Editor surfaces call this (or their port of it) to skip the
/// native call on documents without a queue; checking the legacy
/// `<!-- agent:queue` bytes alone skipped every `agent:run` document.
pub fn may_contain_queue_component(text: &str) -> bool {
    QUEUE_MARKER_NAMES
        .iter()
        .any(|name| text.contains(&format!("agent:{name}")))
}

/// Queue-centric order used by new template scaffolds and by repairs that must
/// insert a missing managed component. Existing components are never moved.
pub const CANONICAL_MANAGED_COMPONENT_ORDER: [&str; 13] = [
    "status",
    "work",
    "worktrees",
    "recap",
    "active",
    "queue",
    "review",
    "todo",
    "backlog",
    "icebox",
    "notes",
    "done",
    "exchange",
];

/// Return a managed component's queue-centric scaffold rank.
///
/// Public marker aliases share their canonical semantic slot: `run`, `queue`,
/// and `loop` are runnable work, while legacy `pending` is backlog work.
pub fn canonical_managed_component_rank(name: &str) -> Option<usize> {
    let name = if is_backlog_component(name) {
        BACKLOG_COMPONENT
    } else {
        canonical_component_name(name)
    };
    CANONICAL_MANAGED_COMPONENT_ORDER
        .iter()
        .position(|candidate| *candidate == name)
}

/// Choose the canonical slot for a missing managed component without moving
/// any established component.
///
/// Prefer the last canonical predecessor already present. If none exists, put
/// the new component before the first canonical successor. This makes a
/// structure repair converge toward the current scaffold order while leaving
/// an otherwise valid legacy-order document byte-for-byte stable.
pub fn canonical_managed_component_insertion_offset(
    content: &str,
    components: &[Component],
    name: &str,
) -> usize {
    let Some(target_rank) = canonical_managed_component_rank(name) else {
        return content.len();
    };
    components
        .iter()
        .filter_map(|component| {
            let rank = canonical_managed_component_rank(&component.name)?;
            (rank < target_rank).then_some(component.close_end)
        })
        .max()
        .or_else(|| {
            components
                .iter()
                .filter_map(|component| {
                    let rank = canonical_managed_component_rank(&component.name)?;
                    (rank > target_rank).then(|| section_start(content, component.open_start))
                })
                .min()
        })
        .unwrap_or(content.len())
}

/// Where the section headed by the opener at `open_start` begins: the opener
/// itself, or the ATX heading that owns it, on the same line or the one above.
/// Inserting at a bare opener offset would split that heading from its marker.
/// A level-one heading above a standalone opener is the document title, so it
/// stays above whatever is inserted.
fn section_start(content: &str, open_start: usize) -> usize {
    let line_start = content[..open_start]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    if is_atx_heading_prefix(content[line_start..open_start].trim_end()) {
        return line_start;
    }
    let above = content[..line_start].trim_end();
    let above_start = above.rfind('\n').map_or(0, |index| index + 1);
    let heading = above[above_start..].trim_start();
    if is_atx_heading_prefix(heading) && !heading.starts_with("# ") {
        return above_start;
    }
    open_start
}

/// Byte range of the section a component owns: its heading, when one sits on
/// the opener's line or the line above, through the end of its closing marker.
pub(crate) fn component_section_span(
    content: &str,
    component: &Component,
) -> std::ops::Range<usize> {
    section_start(content, component.open_start)..component.close_end
}

/// Add semantics implied by a component's canonical marker spelling.
fn apply_component_implied_attrs(name: &str, attrs: &mut HashMap<String, String>) {
    if name == LOOP_COMPONENT {
        // `agent:loop` is the canonical replacement for `agent:queue loop`.
        // An explicit `loop=N` still wins and preserves finite-pass behavior.
        attrs.entry("loop".to_string()).or_default();
        // Repeating queues need their struck rows as restoration evidence, so
        // `agent:loop` also projects the public retention default explicitly.
        attrs.entry("keep".to_string()).or_default();
    }
}

/// Check whether a component name refers to the backlog component
/// (accepts both canonical `"backlog"` and legacy `"pending"`).
pub fn is_backlog_component(name: &str) -> bool {
    name == BACKLOG_COMPONENT || name == BACKLOG_ALIAS
}

/// Check whether a component name refers to the completed/reaped backlog archive.
pub fn is_backlog_done_component(name: &str) -> bool {
    name == BACKLOG_DONE_COMPONENT
}

/// Whether a line is the generated routing comment for an external done archive.
pub fn is_done_archive_pointer(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("<!-- completed work archived in ") && line.ends_with(" -->")
}

/// Check whether a component name refers to the review component.
pub fn is_review_component(name: &str) -> bool {
    name == REVIEW_COMPONENT
}

/// Check whether a component name refers to the icebox component.
pub fn is_icebox_component(name: &str) -> bool {
    name == ICEBOX_COMPONENT
}

/// Check whether a component name refers to tracked work that participates in
/// `do #id` closeout (`agent:backlog` / legacy `agent:pending`,
/// `agent:review`, and `agent:icebox`).
pub fn is_tracked_work_component(name: &str) -> bool {
    is_backlog_component(name) || is_review_component(name) || is_icebox_component(name)
}

/// Strip deprecated `patch=...` (and legacy `mode=...`) attributes from
/// backlog/pending component opening tags. The backlog component's patch mode
/// is always `replace` by built-in default; the inline attribute is redundant
/// since the binary owns all backlog mutations via `--pending-*` flags.
///
/// Emits a deprecation warning to stderr for each stripped attribute.
pub fn strip_backlog_patch_attr(doc: &str) -> String {
    let mut result = doc.to_string();
    let mut warned = false;

    for name in &[BACKLOG_COMPONENT, BACKLOG_ALIAS] {
        let prefix = format!("<!-- agent:{} ", name);
        while let Some(start) = result.find(&prefix) {
            let tag_start = start;
            let rest = &result[start + prefix.len()..];
            let Some(end_rel) = rest.find("-->") else {
                break;
            };
            let attrs_text = &rest[..end_rel];
            let tag_end = start + prefix.len() + end_rel + 3; // past `-->`

            let tokens: Vec<&str> = attrs_text.split_whitespace().collect();
            let has_patch_or_mode = tokens.iter().any(|t| {
                t.split_once('=')
                    .map(|(k, _)| k == "patch" || k == "mode")
                    .unwrap_or(false)
            });

            if !has_patch_or_mode {
                break;
            }

            if !warned {
                eprintln!(
                    "[deprecation] patch/mode attribute on agent:{} is deprecated and will be stripped — \
                     the binary owns backlog mutations via --pending-* flags",
                    name
                );
                warned = true;
            }

            let remaining: Vec<&str> = tokens
                .iter()
                .filter(|t| {
                    t.split_once('=')
                        .map(|(k, _)| k != "patch" && k != "mode")
                        .unwrap_or(true)
                })
                .copied()
                .collect();

            let new_tag = if remaining.is_empty() {
                format!("<!-- agent:{} -->", name)
            } else {
                format!("<!-- agent:{} {} -->", name, remaining.join(" "))
            };

            result.replace_range(tag_start..tag_end, &new_tag);
        }
    }

    result
}

/// A parsed component in a document.
///
/// Components are bounded regions marked by `<!-- agent:name -->...<!-- /agent:name -->`.
/// Opening tags may contain inline attributes: `<!-- agent:name key=value -->`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    pub name: String,
    /// Inline attributes parsed from the opening tag (e.g., `patch=append`).
    pub attrs: HashMap<String, String>,
    /// Byte offset of `<` in opening marker.
    pub open_start: usize,
    /// Byte offset past `>` in opening marker (includes trailing newline if present).
    pub open_end: usize,
    /// Byte offset of `<` in closing marker.
    pub close_start: usize,
    /// Byte offset past `>` in closing marker (includes trailing newline if present).
    pub close_end: usize,
}

/// Structural failures emitted while parsing document components.
///
/// Callers that implement narrowly scoped repairs should branch on these
/// variants instead of coupling recovery behavior to the rendered diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentParseError {
    InvalidName {
        name: String,
        /// Whether the invalid name came from a closing tag.
        closing: bool,
        /// 1-based line of the invalid tag.
        line: usize,
    },
    Mismatched {
        open_name: String,
        close_name: String,
        /// 1-based line of the opening marker the close failed to match.
        open_line: usize,
        /// 1-based line of the mismatched closing marker.
        close_line: usize,
    },
    UnmatchedClose {
        name: String,
        /// 1-based line of the closing tag with no opener.
        line: usize,
    },
    Unclosed {
        name: String,
        /// 1-based line of the opening marker left without a close, so a
        /// refusal names the exact line an operator (or a requote repair) must
        /// fix — e.g. marker-shaped prose whose closing backtick was lost.
        line: usize,
    },
}

impl fmt::Display for ComponentParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName {
                name,
                closing,
                line,
            } => {
                let slash = if *closing { "/" } else { "" };
                write!(
                    f,
                    "invalid component name in tag '{slash}agent:{name}' at line {line}"
                )
            }
            Self::Mismatched {
                open_name,
                close_name,
                open_line,
                close_line,
            } => write!(
                f,
                "mismatched component tags: opened 'agent:{open_name}' but closed '/agent:{close_name}' (opening marker at line {open_line}, closing marker at line {close_line})"
            ),
            Self::UnmatchedClose { name, line } => write!(
                f,
                "closing tag '/agent:{name}' for component '{name}' without matching opening tag 'agent:{name}' (closing marker at line {line})"
            ),
            Self::Unclosed { name, line } => write!(
                f,
                "unclosed component: the component has no close `/agent:{name}` (opening marker at line {line})"
            ),
        }
    }
}

impl std::error::Error for ComponentParseError {}

/// `#componentownclose`: the component parse failure in `doc` — an unclosed
/// opener, a close that names a different component, a close with no opener,
/// or an invalid tag name — rendered with the marker lines, or `None` when
/// every component ends at its own matching close tag.
///
/// A component's span ends only at its OWN close. A missing or mismatched close
/// is a structural failure, never a reason to extend the component to the
/// next close marker or to a sibling's close. Every binary write, merge, and
/// authority adoption that would rewrite or adopt a document must fail closed
/// on `Some(..)` instead of guessing a span.
pub fn component_parse_failure(doc: &str) -> Option<String> {
    parse(doc).err().map(|error| format!("{error:#}"))
}

/// Operator-facing repair guidance for a [`component_parse_failure`] reason:
/// which document, which markers and lines, and how to recover without
/// agent-doc rewriting operator text on its own.
pub fn component_structure_repair_guidance(file: &str, reason: &str) -> String {
    let (dir, name) = match file.rsplit_once('/') {
        Some((dir, name)) if !dir.is_empty() => (dir, name),
        _ => (".", file),
    };
    format!(
        "{file} has broken component markers ({reason}). agent-doc will not adopt, \
         snapshot, commit, or rewrite this text until every `<!-- agent:NAME -->` \
         opener has its own `<!-- /agent:NAME -->` close. Fix the markers at the lines \
         named above in the editor (restore the deleted close or opener line), or copy \
         the lost component back from the last committed revision: \
         `git -C {dir} show HEAD:./{name}`."
    )
}

/// Return the component name when an error chain contains an unmatched close.
pub fn unmatched_component_close_name(error: &anyhow::Error) -> Option<&str> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<ComponentParseError>()
            .and_then(|parse_error| match parse_error {
                ComponentParseError::UnmatchedClose { name, .. } => Some(name.as_str()),
                _ => None,
            })
    })
}

impl Component {
    /// Extract the content between the opening and closing markers.
    #[allow(dead_code)] // public API — used by tests and future consumers
    pub fn content<'a>(&self, doc: &'a str) -> &'a str {
        &doc[self.open_end..self.close_start]
    }

    pub fn is_external_done_archive(&self) -> bool {
        is_backlog_done_component(&self.name) && self.attrs.contains_key("archive")
    }

    /// Whether this done archive still holds inline content to move.
    pub fn has_inline_done_archive_content(&self, doc: &str) -> bool {
        self.is_external_done_archive()
            && self
                .content(doc)
                .lines()
                .any(|line| !line.trim().is_empty() && !is_done_archive_pointer(line))
    }

    /// Get the patch mode from inline attributes.
    ///
    /// Checks `patch=` first, falls back to `mode=` for backward compatibility.
    ///
    /// `agent:place` uses `mode` for `once` / `sync`, not the patch alias.
    pub fn patch_mode(&self) -> Option<&str> {
        if self.name == "place" {
            return self.attrs.get("patch").map(|s| s.as_str());
        }
        self.attrs
            .get("patch")
            .map(|s| s.as_str())
            .or_else(|| self.attrs.get("mode").map(|s| s.as_str()))
    }

    /// Replace the content between markers, returning the new document.
    /// The markers themselves are preserved.
    pub fn replace_content(&self, doc: &str, new_content: &str) -> String {
        let mut result = String::with_capacity(doc.len() + new_content.len());
        result.push_str(&doc[..self.open_end]);
        result.push_str(new_content);
        result.push_str(&doc[self.close_start..]);
        result
    }

    /// Append content into this component, inserting before the caret position
    /// if the caret is inside the component. Falls back to normal append if the
    /// caret is outside the component.
    ///
    /// `caret_offset`: byte offset of the caret in the document. Pass `None` for
    /// normal append behavior.
    pub fn append_with_caret(
        &self,
        doc: &str,
        content: &str,
        caret_offset: Option<usize>,
    ) -> String {
        let existing = &doc[self.open_end..self.close_start];
        if append_patch_already_present(existing, content) {
            return doc.to_string();
        }

        if let Some(caret) = caret_offset {
            // Check if caret is inside this component
            if caret > self.open_end && caret <= self.close_start {
                // Find the line boundary before the caret
                let insert_at = doc[..caret]
                    .rfind('\n')
                    .map(|i| i + 1)
                    .unwrap_or(self.open_end);

                // Clamp to component bounds
                let insert_at = insert_at.max(self.open_end);
                let prior = &doc[self.open_end..insert_at];

                let mut result = String::with_capacity(doc.len() + content.len() + 1);
                result.push_str(&doc[..insert_at]);
                if needs_exchange_heading_separator(&self.name, prior, content) {
                    result.push('\n');
                }
                result.push_str(content.trim_end());
                result.push('\n');
                result.push_str(&doc[insert_at..]);
                return result;
            }
        }

        // Normal append: add after existing content
        let mut result = String::with_capacity(doc.len() + content.len() + 1);
        result.push_str(&doc[..self.open_end]);
        let trimmed_existing = existing.trim_end();
        result.push_str(trimmed_existing);
        if needs_exchange_heading_separator(&self.name, trimmed_existing, content) {
            result.push('\n');
        }
        result.push('\n');
        result.push_str(content.trim_end());
        result.push('\n');
        result.push_str(&doc[self.close_start..]);
        result
    }

    /// Append content into this component at the boundary marker position.
    ///
    /// Finds `<!-- agent:boundary:ID -->` inside the component. If found,
    /// inserts content at the line start of the boundary marker (replacing
    /// the marker). Falls back to normal append if the boundary is not found.
    pub fn append_with_boundary(&self, doc: &str, content: &str, boundary_id: &str) -> String {
        let boundary_marker = format!("<!-- agent:boundary:{} -->", boundary_id);
        let content_region = &doc[self.open_end..self.close_start];
        if append_patch_already_present(content_region, content) {
            return doc.to_string();
        }
        let code_ranges = find_code_ranges(doc);

        // Search for boundary marker, skipping matches inside code blocks
        let mut search_from = 0;
        let found_pos = loop {
            match content_region[search_from..].find(&boundary_marker) {
                Some(rel_pos) => {
                    let abs_pos = self.open_end + search_from + rel_pos;
                    if code_ranges
                        .iter()
                        .any(|&(cs, ce)| abs_pos >= cs && abs_pos < ce)
                    {
                        // Inside a code block — skip and keep searching
                        search_from += rel_pos + boundary_marker.len();
                        continue;
                    }
                    break Some(abs_pos);
                }
                None => break None,
            }
        };

        if let Some(abs_pos) = found_pos {
            // Find start of the line containing the marker
            let line_start = doc[..abs_pos]
                .rfind('\n')
                .map(|i| i + 1)
                .unwrap_or(self.open_end)
                .max(self.open_end);

            // Find end of the marker line (including trailing newline)
            let marker_end = abs_pos + boundary_marker.len();
            let line_end = if marker_end < self.close_start
                && doc.as_bytes().get(marker_end) == Some(&b'\n')
            {
                marker_end + 1
            } else {
                marker_end
            };
            let line_end = line_end.min(self.close_start);

            // Replace the boundary marker with response content + the SAME
            // boundary, moved to the new end of the component.
            //
            // `#boundarystableid`: this used to mint a fresh id on every append,
            // which is why 162 snapshots of one document held 162 distinct
            // boundary ids. The marker is a position, not an event: re-minting
            // gives the live projection and the committed blob different ids for
            // the same boundary, so they differ by exactly that line and no later
            // cycle can settle it — each side keeps re-minting its own. Moving the
            // existing id keeps the two convergent.
            //
            // The old comment claimed this matched `apply_patches_with_overrides`,
            // but that path mints only when the boundary was LOST (its snowball
            // guard), never on an ordinary append. The two were never actually
            // matched.
            let new_marker = crate::id::format_boundary_marker(boundary_id);
            let mut result = String::with_capacity(doc.len() + content.len() + new_marker.len());
            let prior = &doc[self.open_end..line_start];
            result.push_str(&doc[..line_start]);
            if needs_exchange_heading_separator(&self.name, prior, content) {
                result.push('\n');
            }
            result.push_str(content.trim_end());
            result.push('\n');
            result.push_str(&new_marker);
            result.push('\n');
            result.push_str(&doc[line_end..]);
            return result;
        }

        // Boundary not found — fall back to normal append
        self.append_with_caret(doc, content, None)
    }
}

/// Converge the `agent:queue` opening-tag `auto` attribute to `want_auto`.
///
/// A content patch (the only editor-visible IPC seam for template documents)
/// replaces a component's *body* between its markers — it cannot add or remove
/// an attribute on the `<!-- agent:queue auto -->` opening tag. After a queue
/// halt strips `auto` on disk, a live route-owned editor buffer that still shows
/// `<!-- agent:queue auto -->` re-diverges from the committed inactive snapshot on
/// its next flush, regenerating the snapshot/HEAD drift loop on every preflight
/// (`#adoc-queue-ipc-buffer-divergence`). Editor plugins call this (via the
/// `agent_doc_converge_queue_auto` FFI export) to converge the live buffer's queue
/// tag to the committed shape.
///
/// Returns `Some(new_doc)` when the tag changed, `None` when there is no `queue`
/// component or the tag already matches `want_auto`. Other opening-tag attributes
/// (e.g. `patch=append`) are preserved.
pub fn converge_queue_auto(doc: &str, want_auto: bool) -> Option<String> {
    let components = parse(doc).ok()?;
    let queue = components.iter().find(|c| c.name == "queue")?;
    let raw_tag = &doc[queue.open_start..queue.open_end];
    let new_tag = set_auto_in_queue_tag(raw_tag, want_auto);
    if new_tag == *raw_tag {
        return None;
    }
    let mut result = String::with_capacity(doc.len());
    result.push_str(&doc[..queue.open_start]);
    result.push_str(&new_tag);
    result.push_str(&doc[queue.open_end..]);
    Some(result)
}

/// Rebuild an `agent:queue` opening tag with the `auto` attribute present or
/// absent per `want_auto`, preserving every other token (the `agent:queue` name,
/// `patch=…`, etc.) and any trailing whitespace/newline after `-->`.
fn set_auto_in_queue_tag(tag: &str, want_auto: bool) -> String {
    let Some((mut tokens, tail)) = normalized_queue_tag_tokens(tag) else {
        return tag.to_string();
    };
    let has_auto = tokens.iter().any(|token| token == "auto");
    if want_auto == has_auto {
        return format!("<!-- {} -->{}", tokens.join(" "), tail);
    }
    if want_auto {
        // Insert `auto` right after the `agent:queue` name token so it stays the
        // first attribute (matches how route/queue activation writes the tag).
        let insert_at = if tokens.is_empty() { 0 } else { 1 };
        tokens.insert(insert_at, "auto".to_string());
    } else {
        tokens.retain(|token| token != "auto");
    }
    format!("<!-- {} -->{}", tokens.join(" "), tail)
}

/// Tokenize a queue opening tag and normalize serialized Boolean flags and
/// quoted preset values. Preserve attribute order and the text after the tag.
pub fn normalized_queue_tag_tokens(tag: &str) -> Option<(Vec<String>, &str)> {
    let close_idx = tag.find("-->")?;
    let core = &tag[..close_idx + 3];
    let tail = &tag[close_idx + 3..];
    let inner = core
        .trim_start_matches("<!--")
        .trim_end_matches("-->")
        .trim();
    let tokens = split_marker_tokens(inner)
        .into_iter()
        .map(|token| normalize_queue_tag_token(&token))
        .collect();
    Some((tokens, tail))
}

fn split_marker_tokens(inner: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in inner.chars() {
        if ch.is_whitespace() && quote.is_none() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        if matches!(ch, '"' | '\'') {
            if quote == Some(ch) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(ch);
            }
        }
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn normalize_queue_tag_token(token: &str) -> String {
    let Some((key, value)) = token.split_once('=') else {
        return token.to_string();
    };
    if is_queue_boolean_attr(key) && value.eq_ignore_ascii_case("true") {
        return key.to_string();
    }
    if matches!(key, "macro" | "preset" | "presets")
        && let Some(stripped) = strip_malformed_true_suffix(value)
    {
        return format!("{key}={stripped}");
    }
    token.to_string()
}

fn is_queue_boolean_attr(key: &str) -> bool {
    matches!(
        key,
        "auto"
            | "priority"
            | "go"
            | "start"
            | "stop"
            | "pause"
            | "clear"
            | "keep"
            | "disable-auto-clear"
    )
}

fn strip_malformed_true_suffix(value: &str) -> Option<&str> {
    let stripped = value.strip_suffix("=true")?;
    if (stripped.starts_with('"') && stripped.ends_with('"'))
        || (stripped.starts_with('\'') && stripped.ends_with('\''))
    {
        Some(stripped)
    } else {
        None
    }
}

/// Why an opening-marker attribute edit could not be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkerAttrError {
    /// The text is not a well-formed `<!-- agent:<name> ... -->` opening marker.
    NotAnOpeningMarker,
    /// The attribute key is empty or carries characters the parser cannot read
    /// back (whitespace, `=`, or a comment terminator).
    InvalidAttrKey { attr: String },
    /// The value would not survive a parse/render round trip.
    InvalidAttrValue { value: String },
}

impl std::fmt::Display for MarkerAttrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAnOpeningMarker => {
                write!(f, "not a well-formed `<!-- agent:<name> ... -->` marker")
            }
            Self::InvalidAttrKey { attr } => {
                write!(f, "`{attr}` is not a usable attribute key")
            }
            Self::InvalidAttrValue { value } => {
                write!(f, "`{value}` is not a usable attribute value")
            }
        }
    }
}

impl std::error::Error for MarkerAttrError {}

/// Set `attr` on a component's opening marker, returning the rewritten marker.
///
/// `#bkqattrcli`: attributes are a marker-span mutation, not a content patch, so
/// no content command could ever reach them — which left `queue` on
/// `agent:backlog` reachable only by hand-editing a file that may be open in a
/// live editor. `value` is `None` for a bare flag (`queue`) and `Some` for a
/// `key=value` pair; an existing token for the same key is replaced in place so
/// attribute order stays stable, and everything else in the marker (including any
/// trailing newline) is preserved byte for byte.
pub fn set_open_marker_attr(
    marker: &str,
    attr: &str,
    value: Option<&str>,
) -> Result<String, MarkerAttrError> {
    let attr = attr.trim();
    if attr.is_empty()
        || attr.contains(char::is_whitespace)
        || attr.contains('=')
        || attr.contains("--")
    {
        return Err(MarkerAttrError::InvalidAttrKey {
            attr: attr.to_string(),
        });
    }
    if let Some(value) = value
        && (value.contains('"') || value.contains("--"))
    {
        return Err(MarkerAttrError::InvalidAttrValue {
            value: value.to_string(),
        });
    }
    let parts = split_open_marker(marker)?;
    let mut tokens = split_attr_tokens(&parts.attr_text);
    let replacement = (attr.to_string(), value.map(|v| v.to_string()));
    match tokens.iter().position(|(key, _)| key == attr) {
        Some(index) => tokens[index] = replacement,
        None => tokens.push(replacement),
    }
    Ok(render_open_marker(&parts, &tokens))
}

/// Remove `attr` from a component's opening marker, returning the rewritten
/// marker. Removing an absent attribute is a no-op, not an error.
pub fn unset_open_marker_attr(marker: &str, attr: &str) -> Result<String, MarkerAttrError> {
    let attr = attr.trim();
    let parts = split_open_marker(marker)?;
    let tokens: Vec<(String, Option<String>)> = split_attr_tokens(&parts.attr_text)
        .into_iter()
        .filter(|(key, _)| key != attr)
        .collect();
    Ok(render_open_marker(&parts, &tokens))
}

/// Parse the raw attribute tokens from one opening marker without collapsing
/// malformed empty pairs into absence.
///
/// Unlike [`parse_attrs`], this preserves `key=` as `Some("")`. Exact marker
/// mutation commands use that distinction to refuse a malformed selector
/// instead of accidentally treating it as an omitted legacy attribute.
pub fn open_marker_attr_tokens(
    marker: &str,
) -> Result<Vec<(String, Option<String>)>, MarkerAttrError> {
    let parts = split_open_marker(marker)?;
    Ok(split_attr_tokens(&parts.attr_text))
}

/// The byte-preserving decomposition of an opening marker.
struct OpenMarkerParts {
    /// Everything up to and including the component name, e.g. `<!-- agent:backlog`.
    head: String,
    /// The raw attribute text between the name and `-->`.
    attr_text: String,
    /// Everything after `-->`, e.g. a trailing newline.
    tail: String,
}

fn split_open_marker(marker: &str) -> Result<OpenMarkerParts, MarkerAttrError> {
    let open = marker
        .find("<!--")
        .ok_or(MarkerAttrError::NotAnOpeningMarker)?;
    let close_rel = marker[open..]
        .find("-->")
        .ok_or(MarkerAttrError::NotAnOpeningMarker)?;
    let close = open + close_rel;
    let inner = marker[open + 4..close].trim_start();
    let name_rel = marker[open + 4..close].len() - inner.len();
    let name_start = open + 4 + name_rel;
    let name = inner
        .split_whitespace()
        .next()
        .ok_or(MarkerAttrError::NotAnOpeningMarker)?;
    // A closing marker (`<!-- /agent:backlog -->`) has no attribute span to edit.
    if !name.starts_with("agent:") {
        return Err(MarkerAttrError::NotAnOpeningMarker);
    }
    let name_end = name_start + name.len();
    Ok(OpenMarkerParts {
        head: marker[..name_end].to_string(),
        attr_text: marker[name_end..close].to_string(),
        tail: marker[close + 3..].to_string(),
    })
}

fn render_open_marker(parts: &OpenMarkerParts, tokens: &[(String, Option<String>)]) -> String {
    let rendered: Vec<String> = tokens
        .iter()
        .map(|(key, value)| render_attr_token(key, value.as_deref()))
        .collect();
    if rendered.is_empty() {
        return format!("{} -->{}", parts.head, parts.tail);
    }
    format!("{} {} -->{}", parts.head, rendered.join(" "), parts.tail)
}

fn render_attr_token(key: &str, value: Option<&str>) -> String {
    match value {
        None => key.to_string(),
        // A value with whitespace only survives a round trip when quoted; an
        // empty value is a malformed pair the parser drops, so render the flag.
        Some("") => key.to_string(),
        Some(value) if value.chars().any(char::is_whitespace) => format!("{key}=\"{value}\""),
        Some(value) => format!("{key}={value}"),
    }
}

/// Valid name: `[a-zA-Z0-9][a-zA-Z0-9-]*`
fn is_valid_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let first = name.as_bytes()[0];
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn append_patch_already_present(existing: &str, content: &str) -> bool {
    let patch = normalize_append_patch_content(content);
    if patch.is_empty() {
        return false;
    }
    let existing_norm = normalize_append_patch_content(existing);
    if existing_norm.contains(&patch) {
        return true;
    }
    // #prompt-duplicated-while-typing (L1 structural buffer-snapshot race): a
    // synthesized boundary-aware exchange patch carries an *earlier* keystroke
    // snapshot of the live user region (T1 — e.g. a half-typed line "Add to ")
    // while the editor buffer kept being typed (T2 — "Add to resume"). The two
    // texts then diverge mid-region, so the `contains` substring check above
    // misses the duplicate and the whole tail re-appends from the divergence
    // point. Recognize when the patch aligns to a contiguous run of the existing
    // region under per-line prefix matching (each patch line is a prefix of, or
    // equal to, the aligned existing line) and treat it as already present.
    // This can only *suppress* re-appending text the live region already
    // supersedes — the no-op keeps the longer live buffer — so it can never
    // delete content or collapse a genuinely distinct prompt.
    patch_is_typing_snapshot_of(&existing_norm, &patch)
}

/// True when `patch` is an in-progress keystroke-snapshot of a contiguous run
/// already present in `existing`: every patch line equals, or is a non-empty
/// prefix of, the aligned existing line, with at least one such prefix
/// divergence (an exact run is already handled by the `contains` check). Both
/// inputs must already be normalized via `normalize_append_patch_content`.
fn patch_is_typing_snapshot_of(existing: &str, patch: &str) -> bool {
    let e: Vec<&str> = existing.lines().collect();
    let p: Vec<&str> = patch.lines().collect();
    if p.is_empty() || p.len() > e.len() {
        return false;
    }
    'outer: for start in 0..=(e.len() - p.len()) {
        let mut saw_prefix_divergence = false;
        for (j, pl) in p.iter().enumerate() {
            let el = e[start + j];
            if pl == &el {
                continue;
            }
            // An empty patch line must match exactly — `starts_with("")` is
            // always true and would let a blank line align to anything.
            if !pl.is_empty() && el.starts_with(pl) {
                saw_prefix_divergence = true;
                continue;
            }
            continue 'outer;
        }
        if saw_prefix_divergence {
            return true;
        }
    }
    false
}

fn needs_exchange_heading_separator(component_name: &str, prior: &str, content: &str) -> bool {
    component_name == EXCHANGE_COMPONENT
        && !prior.trim().is_empty()
        && !prior.ends_with("\n\n")
        && starts_with_response_heading(content)
}

fn starts_with_response_heading(content: &str) -> bool {
    content.trim_start().starts_with("### Re:")
}

fn normalize_append_patch_content(content: &str) -> String {
    content
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.starts_with("<!-- agent:boundary:") && trimmed.ends_with(" -->") {
                None
            } else if markdown_heading_has_head_marker(line) {
                Some(strip_user_prompt_prefix(line.trim_end_matches(" (HEAD)")))
            } else {
                Some(strip_user_prompt_prefix(line))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Strip a leading `❯ ` / `❯` user-prompt prefix from a line for dedup comparison.
///
/// The exchange user-prompt normalization adds a `❯ ` prefix to user lines, but a
/// synthesized boundary-aware exchange patch and the live editor buffer can differ
/// only by that prefix (one normalized, the other not). Without stripping it, the
/// `append_patch_already_present` `contains` check misses the duplicate and the
/// prompt is re-appended — the `#prompt-duplicated-while-typing` duplication. The
/// `❯` glyph is a presentation prefix, not prompt content, so stripping it for
/// comparison cannot drop a genuinely distinct prompt. Lines without the prefix are
/// returned unchanged.
fn strip_user_prompt_prefix(line: &str) -> String {
    let trimmed_start = line.trim_start();
    if let Some(rest) = trimmed_start.strip_prefix("❯ ") {
        rest.to_string()
    } else if let Some(rest) = trimmed_start.strip_prefix('❯') {
        rest.trim_start().to_string()
    } else {
        line.to_string()
    }
}

fn markdown_heading_has_head_marker(line: &str) -> bool {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
    (1..=6).contains(&hashes)
        && trimmed.as_bytes().get(hashes) == Some(&b' ')
        && line.ends_with(" (HEAD)")
}

/// True if the text inside `<!-- ... -->` is an agent component marker.
///
/// Matches `agent:NAME [attrs...]` (open) or `/agent:NAME` (close).
pub fn is_agent_marker(comment_text: &str) -> bool {
    let trimmed = comment_text.trim();
    if let Some(rest) = trimmed.strip_prefix("/agent:") {
        is_valid_name(rest)
    } else if let Some(rest) = trimmed.strip_prefix("agent:") {
        // Opening marker may have attributes after the name: `agent:NAME key=value`
        let name_part = rest.split_whitespace().next().unwrap_or("");
        is_valid_name(name_part)
    } else {
        false
    }
}

fn is_agent_boundary_marker(comment_text: &str) -> bool {
    let trimmed = comment_text.trim();
    if let Some(rest) = trimmed.strip_prefix("/agent:") {
        rest.starts_with("boundary:")
    } else if let Some(rest) = trimmed.strip_prefix("agent:") {
        rest.split_whitespace()
            .next()
            .is_some_and(|name| name.starts_with("boundary:"))
    } else {
        false
    }
}

fn bounded_preview(doc: &str, start: usize, max_bytes: usize) -> &str {
    debug_assert!(doc.is_char_boundary(start));
    let mut end = doc.len().min(start.saturating_add(max_bytes));
    while end > start && !doc.is_char_boundary(end) {
        end -= 1;
    }
    &doc[start..end]
}

/// Parse `key=value` pairs from the attribute portion of an opening marker.
///
/// Given the text after `agent:NAME `, parses space-separated `key=value` pairs.
///
/// Values MAY be quoted with `"` or `'`. Quoting does two things: it lets a value
/// contain spaces, and — the reason this exists — it is a form agent-doc's own
/// writers emit, so the parser has to accept it.
///
/// This used to keep the value verbatim, quotes included, on the assumption that
/// "values are unquoted (no quote support needed)". A compact wrote
/// `agent:done archive="tasks/x.done.md"` and every subsequent preflight and
/// session-check on that document hard-failed with
/// `archive=… must point to a .done.md file` — because the parsed value ended in a
/// quote character, so the `.done.md` suffix check could never match. The document
/// was unusable until the quotes were hand-stripped. A parser that rejects what
/// the writers emit is the bug; be liberal here.
///
/// Id-reference attributes ([`ID_REFERENCE_ATTRS`]: `id`, `after`, `queue`) are
/// canonicalized through [`canonical_id_reference`], so `id="#fpe-prs"` parses
/// as `fpe-prs` for every reader (`#hashidattr`).
pub fn parse_attrs(attr_text: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    for (key, value) in split_attr_tokens(attr_text) {
        if key.is_empty() {
            continue;
        }
        match value {
            Some(value) if !value.is_empty() => {
                let value = if is_id_reference_attr(&key) {
                    canonical_id_reference_list(&value)
                } else {
                    value
                };
                attrs.insert(key, value);
            }
            // `key=` with an empty value is not a flag — it is a malformed pair,
            // and dropping it preserves the previous behaviour.
            Some(_) => {}
            None => {
                attrs.insert(key, String::new());
            }
        }
    }
    attrs
}

/// Attributes whose value names (or lists, comma-separated) component ids:
/// `id=` on runnable components, `after=a,b` predecessors, and `queue=` on
/// `agent:backlog` (a sync mode or a target queue id).
pub const ID_REFERENCE_ATTRS: &[&str] = &["id", "after", "queue"];

/// Whether `key` is an id-reference attribute ([`ID_REFERENCE_ATTRS`]).
pub fn is_id_reference_attr(key: &str) -> bool {
    ID_REFERENCE_ATTRS.contains(&key)
}

/// The canonical spelling of one component-id reference (`#hashidattr`).
///
/// Operators address ids as `#id` everywhere else (`do [#id]`, `re [#id]:`,
/// backlog `id=#spec1`), so `id="#fpe-prs"` on a marker is the natural spelling
/// and names the same id as `fpe-prs`. Exactly one leading `#` is dropped, and
/// only when something follows it: `#` alone and `##x` (which canonicalizes to
/// `#x`) stay invalid, so the queue graph still refuses them. Surrounding
/// whitespace is trimmed first so ` #main ` and `main` agree too.
pub fn canonical_id_reference(value: &str) -> &str {
    let trimmed = value.trim();
    match trimmed.strip_prefix('#') {
        Some(rest) if !rest.is_empty() => rest,
        _ => value,
    }
}

/// Whether `value` (a single id or a comma-separated id list) carries a
/// `#`-prefixed id that [`canonical_id_reference`] rewrites. Lint uses this to
/// suggest the bare spelling without refusing the marker.
pub fn has_hash_prefixed_id_reference(value: &str) -> bool {
    value
        .split(',')
        .any(|item| canonical_id_reference(item) != item)
}

/// [`canonical_id_reference`] applied to each item of a comma-separated list
/// (`after=#build,#test`). Item separators and empty items are preserved so
/// the queue graph's `after` validation still sees malformed lists verbatim.
fn canonical_id_reference_list(value: &str) -> String {
    if !value.contains('#') {
        return value.to_string();
    }
    value
        .split(',')
        .map(canonical_id_reference)
        .collect::<Vec<_>>()
        .join(",")
}

/// Split an attribute string into `(key, Some(value) | None)` pairs, honouring
/// quotes around values so a quoted value may contain spaces.
///
/// `None` marks a bare token (a boolean flag); `Some("")` marks a `key=` pair
/// with no value.
fn split_attr_tokens(attr_text: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut chars = attr_text.chars().peekable();

    loop {
        // Skip separating whitespace.
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }

        // Key: up to `=` or whitespace. A key is never quoted.
        let mut key = String::new();
        let mut saw_eq = false;
        while let Some(&c) = chars.peek() {
            if c == '=' {
                saw_eq = true;
                chars.next();
                break;
            }
            if c.is_whitespace() {
                break;
            }
            key.push(c);
            chars.next();
        }

        if !saw_eq {
            out.push((key, None));
            continue;
        }

        // Value: quoted (spaces allowed, closing quote consumed) or bare.
        let mut value = String::new();
        match chars.peek().copied() {
            Some(quote @ ('"' | '\'')) => {
                chars.next();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == quote {
                        closed = true;
                        break;
                    }
                    value.push(c);
                }
                // An unterminated quote is tolerated: everything to end-of-input
                // is the value. Failing closed here would make one stray quote
                // unparse the whole marker, which is the failure mode this
                // function is being fixed for.
                let _ = closed;
            }
            _ => {
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() {
                        break;
                    }
                    value.push(c);
                    chars.next();
                }
            }
        }
        out.push((key, Some(value)));
    }

    out
}

/// Find byte ranges of code regions (fenced code blocks + inline code spans).
/// Markers inside these ranges are treated as literal text, not component markers.
///
/// Uses `pulldown-cmark` AST parsing with `offset_iter()` to accurately detect
/// code regions per the CommonMark spec.
pub fn find_code_ranges(doc: &str) -> Vec<(usize, usize)> {
    // `#incrementalreconcile`: CommonMark code is a backtick span, a backtick
    // or tilde fence, or a block indented four columns or more. Text with none
    // of those (most single queue rows, which the row parsers pass here once
    // per ancestor) holds no code, so skip the Markdown parse.
    if !could_hold_code(doc) {
        return Vec::new();
    }
    if doc.len() <= SMALL_CODE_RANGE_TEXT {
        return small_code_ranges(doc);
    }
    find_code_ranges_uncached(doc)
}

/// Texts this short (a queue row, a heading) are memoized per thread by their
/// exact bytes: the row parsers re-read the same rows once per ancestor.
const SMALL_CODE_RANGE_TEXT: usize = 4096;
const SMALL_CODE_RANGE_ENTRIES: usize = 8192;

type CodeRanges = Vec<(usize, usize)>;

fn small_code_ranges(text: &str) -> CodeRanges {
    thread_local! {
        static MEMO: std::cell::RefCell<HashMap<Box<str>, CodeRanges>> =
            std::cell::RefCell::new(HashMap::new());
    }
    if let Some(hit) = MEMO.with(|memo| memo.borrow().get(text).cloned()) {
        return hit;
    }
    let ranges = find_code_ranges_uncached(text);
    MEMO.with(|memo| {
        let mut memo = memo.borrow_mut();
        if memo.len() >= SMALL_CODE_RANGE_ENTRIES {
            memo.clear();
        }
        memo.insert(text.into(), ranges.clone());
    });
    ranges
}

fn find_code_ranges_uncached(doc: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let parser = Parser::new_ext(doc, Options::empty());
    let mut iter = parser.into_offset_iter();
    while let Some((event, range)) = iter.next() {
        match event {
            // Inline code span: `code` or ``code``
            Event::Code(_) => {
                ranges.push((range.start, range.end));
            }
            // Fenced or indented code block: consume until End(CodeBlock)
            Event::Start(Tag::CodeBlock(_)) => {
                let block_start = range.start;
                let mut block_end = range.end;
                for (inner_event, inner_range) in iter.by_ref() {
                    block_end = inner_range.end;
                    if matches!(inner_event, Event::End(TagEnd::CodeBlock)) {
                        break;
                    }
                }
                ranges.push((block_start, block_end));
            }
            _ => {}
        }
    }
    // GH 90: the CommonMark AST answers "is this inline code?" only where the
    // surrounding block admits inline parsing. Inside an HTML block (a line
    // after `<details>`, `<div>`, `<br>`, an unterminated `<!-- note`, ...) or
    // after an unmatched backtick earlier in the same paragraph, a
    // backtick-quoted `` `i<!-- /agent:queue -->` `` is not a code span to
    // pulldown-cmark, so the marker parser read prose about a marker as a real
    // close and refused the whole document as
    // `non_standalone_component_marker`. Whether those bytes are a component
    // marker must not depend on what an unrelated earlier line looked like:
    // a same-line backtick pair always quotes what it encloses.
    for span in find_line_local_code_spans(doc) {
        let covered = ranges
            .iter()
            .any(|&(start, end)| span.0 >= start && span.1 <= end);
        if !covered {
            ranges.push(span);
        }
    }
    ranges.sort_unstable();
    // `#perfpanebleed`: no timing line here. This pure parser runs on every
    // document read of a hot supervisor poll (steering, idle queue, closeout),
    // and an unconditional `eprintln!` from it was the `[perf]
    // find_code_ranges: 2ms` text painted over a live Claude composer. A pure
    // crate owns no I/O; latency belongs to the `-io` caller's ops-log phase.
    ranges
}

/// Whether `text` has anything CommonMark code needs: a backtick, a tilde, a
/// tab, or four spaces in a row (indented code, also after a block quote or
/// list marker).
fn could_hold_code(text: &str) -> bool {
    text.bytes().any(|byte| matches!(byte, b'`' | b'~' | b'\t')) || text.contains("    ")
}

/// Byte ranges whose contents Markdown classifies as literal rather than
/// ordinary prose: code spans/blocks and raw HTML nodes.
///
/// Consumers that recognize agent-doc syntax embedded in Markdown must gate
/// that recognition on these AST ranges. In particular, line-shaped examples
/// inside a fenced block or HTML comment/block are examples, not live queue or
/// tracked-work records.
pub fn find_markdown_literal_ranges(doc: &str) -> Vec<(usize, usize)> {
    let mut ranges = Parser::new_ext(doc, Options::empty())
        .into_offset_iter()
        .filter_map(|(event, range)| match event {
            Event::Code(_) | Event::Html(_) | Event::InlineHtml(_) => {
                Some((range.start, range.end))
            }
            Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)) => Some((range.start, range.end)),
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_)))
                if fenced_code_block_is_balanced(&doc[range.clone()]) =>
            {
                Some((range.start, range.end))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    for span in find_line_local_code_spans(doc) {
        if !ranges
            .iter()
            .any(|&(start, end)| span.0 >= start && span.1 <= end)
        {
            ranges.push(span);
        }
    }
    ranges.sort_unstable();
    ranges
}

fn fenced_code_block_is_balanced(block: &str) -> bool {
    let mut lines = block.lines();
    let opener = lines.next().unwrap_or_default().trim_start();
    let Some(fence_char) = opener.chars().next().filter(|ch| matches!(ch, '`' | '~')) else {
        return false;
    };
    let opener_len = opener.chars().take_while(|ch| *ch == fence_char).count();
    if opener_len < 3 {
        return false;
    }
    let closer = block.lines().last().unwrap_or_default().trim();
    let closer_len = closer.chars().take_while(|ch| *ch == fence_char).count();
    closer_len >= opener_len && closer[closer_len..].trim().is_empty()
}

/// Byte ranges of inline code spans found by pairing backtick runs within a
/// single line, independent of the enclosing Markdown block context
/// (GH 90).
///
/// A run of `n` backticks opens a span that closes at the next run of exactly
/// `n` backticks on the same line (the CommonMark pairing rule, restricted to
/// one line). An unmatched run is literal text. Because the pairing never
/// crosses a newline, it can never mask a marker that stands alone on its own
/// line: such a line has no backtick before its `<!--`.
pub fn find_line_local_code_spans(doc: &str) -> Vec<(usize, usize)> {
    let bytes = doc.as_bytes();
    let mut spans = Vec::new();
    let mut offset = 0usize;
    for raw_line in doc.split_inclusive('\n') {
        let line_start = offset;
        let line_end = line_start + raw_line.len();
        offset = line_end;
        if !raw_line.contains('`') {
            continue;
        }
        let run_len = |at: usize| {
            bytes[at..line_end]
                .iter()
                .take_while(|b| **b == b'`')
                .count()
        };
        let mut i = line_start;
        while i < line_end {
            if bytes[i] != b'`' {
                i += 1;
                continue;
            }
            let open_len = run_len(i);
            let mut j = i + open_len;
            let mut close = None;
            while j < line_end {
                if bytes[j] != b'`' {
                    j += 1;
                    continue;
                }
                let len = run_len(j);
                if len == open_len {
                    close = Some(j + len);
                    break;
                }
                j += len;
            }
            match close {
                Some(end) => {
                    spans.push((i, end));
                    i = end;
                }
                None => i += open_len,
            }
        }
    }
    spans
}

/// Byte ranges in which marker-shaped text is prose rather than structure:
/// code (fenced blocks, AST inline spans, and same-line backtick spans) plus
/// same-line double-quoted spans. This is the one masking rule shared by the
/// component parser, the structural-corruption gate, and the replay/write
/// payload classifiers (GH 90), so they cannot disagree about whether a
/// quoted marker is a marker.
pub fn find_marker_prose_ranges(doc: &str) -> Vec<(usize, usize)> {
    let mut ranges = find_code_ranges(doc);
    ranges.extend(find_quoted_ranges(doc));
    ranges
}

/// One component-marker occurrence that is NOT masked as prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuralMarkerOccurrence {
    /// Byte offset of the marker's `<!--`.
    pub start: usize,
    /// 1-based line number.
    pub line: usize,
    /// Whether the marker has a valid structural anchor: either it leads its
    /// own line, or an opening tag follows an ATX heading on the same line.
    ///
    /// The field keeps its historical name for API compatibility.
    pub line_anchored: bool,
}

/// Return the exact document tag token (`agent:run`, `/agent:run`, ...)
/// carried by one component marker.
fn component_marker_tag(doc: &str, marker_start: usize, marker_end: usize) -> Option<&str> {
    let inner = doc
        .get(marker_start + 4..marker_end.checked_sub(3)?)?
        .trim();
    let tag = inner.split_whitespace().next()?;
    (tag.starts_with("agent:") || tag.starts_with("/agent:")).then_some(tag)
}

/// A component opener may share a line with any ATX heading, for example
/// `## Run <!-- agent:run priority subagents -->` or
/// `## Queue: Main <!-- agent:run id="main" subagents -->`.
///
/// The heading prefix is strict: optional indentation of at most three spaces
/// (no tabs), one to six `#`, a space or tab, then any heading text (including
/// none) that carries no other HTML comment (`<!--` / `-->`) and leaves no
/// code span or double-quoted span open at the marker. An open span would
/// make the element parser mask the marker as prose while a line scanner still
/// saw an opener. Only opening tags qualify: closing tags remain standalone,
/// and callers still require nothing but whitespace after the marker. The
/// heading text is outside the component: the body starts after the opener.
///
/// `prefix` is the raw line text before `<!--` (indentation included) and
/// `tag` is the exact opening tag token (`agent:run`). This is the single
/// owner of the heading-anchor rule: the element parser, the structural gate,
/// and the markdown-AST overlay that respond/queue mutations resolve
/// components through all call it, so no scanner can accept a heading-anchored
/// opener that another rejects (GH #374). Fenced code is excluded by each
/// caller's code mask, never by this predicate. The function keeps its
/// historical name for API compatibility; the heading text no longer has to
/// match the tag name.
pub fn component_heading_prefix_matches_tag(prefix: &str, tag: &str) -> bool {
    let Some(name) = tag.strip_prefix("agent:") else {
        return false;
    };
    if name.is_empty() || name.starts_with('/') {
        return false;
    }
    if prefix.contains(['\n', '\r']) || prefix.contains("<!--") || prefix.contains("-->") {
        return false;
    }
    let indent_len = prefix.len() - prefix.trim_start_matches([' ', '\t']).len();
    if indent_len > 3 || prefix[..indent_len].contains('\t') {
        return false;
    }
    let heading = &prefix[indent_len..];
    let hash_count = heading.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&hash_count) {
        return false;
    }
    if !heading[hash_count..].starts_with([' ', '\t']) {
        return false;
    }
    // The marker must not sit inside a span the element parser masks as
    // prose: probe the byte where `<!--` would start.
    let probe = format!("{prefix}<!-- {tag} -->");
    let marker_at = prefix.len();
    !find_code_ranges(&probe)
        .iter()
        .chain(find_quoted_ranges(&probe).iter())
        .any(|&(start, end)| marker_at >= start && marker_at < end)
}

/// Whether `prefix` — the raw line text before a component CLOSING marker's
/// `<!--` — is stray operator text the document tolerates (`#strayclosemarker`).
///
/// One stray keystroke typed at the start of a closing-marker line
/// (`t<!-- /agent:run -->`, fpe.md 2026-11-04) used to make the structural
/// gate refuse the whole document: every turn, every commit, and the
/// parent-pointer commit. The text is tolerated as component content, exactly
/// as if it sat on its own line just above the marker: the element parser
/// already places it inside the component (`open_end..close_start`), and the
/// markdown overlay and document-cell merge scan the line the same way
/// through [`split_tolerated_close_marker_line`]. A non-blocking lint
/// ([`stray_text_before_close_markers`]) names the line so the operator can
/// move it.
///
/// The tolerance is narrow. It refuses (returns `false`):
/// - blank prefixes (a standalone marker needs no tolerance);
/// - any prefix carrying another HTML comment delimiter (`<!--` / `-->`): two
///   markers fused onto one line are structure, not a stray keystroke;
/// - an ATX heading prefix (`## Done <!-- /agent:run -->`): a heading may
///   anchor an opener, never a closer, so a heading before a closer stays a
///   structural refusal;
/// - a prefix spanning lines.
///
/// Opening markers, and any text AFTER a marker, keep their existing rules.
pub fn stray_close_marker_prefix_is_tolerated(prefix: &str) -> bool {
    if prefix.trim().is_empty()
        || prefix.contains(['\n', '\r'])
        || prefix.contains("<!--")
        || prefix.contains("-->")
    {
        return false;
    }
    !is_atx_heading_prefix(prefix)
}

/// True when `prefix` opens an ATX heading: at most three spaces of
/// indentation, one to six `#`, then a space, a tab, or the end of the text.
fn is_atx_heading_prefix(prefix: &str) -> bool {
    let indent_len = prefix.len() - prefix.trim_start_matches(' ').len();
    if indent_len > 3 {
        return false;
    }
    let heading = &prefix[indent_len..];
    let hash_count = heading.bytes().take_while(|byte| *byte == b'#').count();
    (1..=6).contains(&hash_count)
        && (heading.len() == hash_count || heading[hash_count..].starts_with([' ', '\t']))
}

/// Split one source line (without its terminator) that ends with a component
/// closing marker preceded by tolerated stray text (`#strayclosemarker`).
///
/// Returns the byte length of the stray prefix, i.e. the offset of the
/// marker's `<!--`, when the line is `<prefix><!-- /agent:NAME -->` (or the
/// legacy `<!-- agent:/NAME -->` spelling) followed only by whitespace, the
/// prefix passes [`stray_close_marker_prefix_is_tolerated`], and the element
/// parser would read the marker as structure (it is not inside a code span, a
/// same-line quote, or an explicit blockquote). Returns `None` for a
/// standalone marker, any other line, and every shape the structural gate
/// still refuses.
///
/// Line scanners call this so they treat the prefix as one content line and
/// the marker as the next line, which is the reading the element parser and
/// the structural gate already apply.
pub fn split_tolerated_close_marker_line(line: &str) -> Option<usize> {
    let content = line.strip_suffix('\r').unwrap_or(line).trim_end();
    if !content.ends_with("-->") {
        return None;
    }
    let marker_start = content.rfind("<!--")?;
    let prefix = &content[..marker_start];
    if !stray_close_marker_prefix_is_tolerated(prefix) {
        return None;
    }
    let inner = content[marker_start + 4..content.len() - 3].trim();
    if inner.contains("-->") {
        return None;
    }
    let tag = inner.split_whitespace().next()?;
    let name = tag
        .strip_prefix("/agent:")
        .or_else(|| tag.strip_prefix("agent:/"))?;
    if !is_valid_name(name) || inner != tag {
        return None;
    }
    if explicit_blockquote_contains(content, marker_start)
        || find_marker_prose_ranges(content)
            .iter()
            .any(|&(start, end)| marker_start >= start && marker_start < end)
    {
        return None;
    }
    Some(marker_start)
}

/// Byte offset, inside one component BODY (`&doc[open_end..close_start]`),
/// where tolerated stray close-marker text begins (`#straytextqueueitem`).
///
/// A standalone closing marker starts its own line, so a component body
/// always ends with a line terminator (or is empty). The only body whose
/// final segment is unterminated is one whose closer had text glued before
/// it on the same line (`t<!-- /agent:run -->`, `#strayclosemarker`): that
/// unterminated final segment IS the stray text. It is returned only when it
/// is non-blank and passes [`stray_close_marker_prefix_is_tolerated`], so the
/// shape is exactly the one the structural gate tolerates and
/// [`stray_text_before_close_markers`] lints.
///
/// Readers that interpret a body (queue parsing, dispatch, steering) treat
/// the bytes from this offset to the end of the body as lint-only content,
/// never as work. Text on its own line above a standalone closer is ordinary
/// content and is not matched.
///
/// The caller must pass a real component body. A hand-built string without a
/// trailing newline is indistinguishable from a body that ends at a welded
/// closer.
pub fn stray_close_text_start_in_body(body: &str) -> Option<usize> {
    if body.is_empty() || body.ends_with('\n') {
        return None;
    }
    let start = body.rfind('\n').map_or(0, |newline| newline + 1);
    stray_close_marker_prefix_is_tolerated(&body[start..]).then_some(start)
}

/// Stray text typed before a component closing marker on the same line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrayCloseMarkerText {
    /// 1-based line number of the closing marker.
    pub line: usize,
    /// The exact closing tag token (`/agent:run`).
    pub tag: String,
    /// The tolerated stray text, verbatim.
    pub text: String,
}

/// Every component closing marker that carries tolerated stray text before it
/// on its line (`#strayclosemarker`), in document order.
///
/// This is the non-blocking lint companion of the structural gate's
/// tolerance: the document stays writable and committable, and the lint names
/// each line so the operator can move the text onto its own line. Returns an
/// empty list when the document does not parse.
pub fn stray_text_before_close_markers(doc: &str) -> Vec<StrayCloseMarkerText> {
    let Ok(components) = parse(doc) else {
        return Vec::new();
    };
    let mut out: Vec<StrayCloseMarkerText> = components
        .iter()
        .filter_map(|component| {
            let marker_start = component.close_start;
            let marker_end = find_comment_end(doc.as_bytes(), marker_start)?;
            let line_start = doc[..marker_start].rfind('\n').map_or(0, |pos| pos + 1);
            let line_end = doc[marker_end..]
                .find('\n')
                .map_or(doc.len(), |relative| marker_end + relative);
            let prefix = &doc[line_start..marker_start];
            // Text after the marker is still refused by the structural gate,
            // so only the tolerated shape is linted here.
            if !stray_close_marker_prefix_is_tolerated(prefix)
                || !doc[marker_end..line_end].trim().is_empty()
            {
                return None;
            }
            let tag = component_marker_tag(doc, marker_start, marker_end)?;
            Some(StrayCloseMarkerText {
                line: line_number_at(doc.as_bytes(), marker_start),
                tag: tag.to_string(),
                text: prefix.to_string(),
            })
        })
        .collect();
    out.sort_by_key(|stray| stray.line);
    out
}

/// Every `<!-- agent:` / `<!-- /agent:` occurrence outside code and quoted
/// prose, in document order (GH 90).
///
/// Unterminated markers are included — a `<!-- /agent:queue` with no `-->` is
/// still marker-shaped structure, and the structural gate fails closed on it.
/// Exchange-boundary markers are excluded; they are binary scaffolding with
/// their own duplicate check.
pub fn structural_marker_occurrences(text: &str) -> Vec<StructuralMarkerOccurrence> {
    let masked = find_marker_prose_ranges(text);
    let mut out = Vec::new();
    let mut search_from = 0usize;
    while let Some(relative) = text[search_from..].find("<!--") {
        let start = search_from + relative;
        search_from = start + "<!--".len();
        let inner = text[search_from..].trim_start_matches([' ', '\t']);
        if !(inner.starts_with("agent:") || inner.starts_with("/agent:")) {
            continue;
        }
        let inner_end = inner.find("-->").unwrap_or(inner.len());
        let marker_body = &inner[..inner_end];
        if is_agent_boundary_marker(marker_body) {
            continue;
        }
        if byte_in_ranges(start, &masked) {
            continue;
        }
        let line_start = text[..start].rfind('\n').map_or(0, |pos| pos + 1);
        let prefix = &text[line_start..start];
        let line_anchored = prefix.trim().is_empty()
            || marker_body
                .split_whitespace()
                .next()
                .is_some_and(|tag| component_heading_prefix_matches_tag(prefix, tag));
        out.push(StructuralMarkerOccurrence {
            start,
            line: text[..start].bytes().filter(|byte| *byte == b'\n').count() + 1,
            line_anchored,
        });
    }
    out
}

/// `#escapedpatchprosefalsepositive`: count the fully-formed component blocks
/// that reached `text` in escaped form: an `&lt;!-- agent:NAME --&gt;` line
/// matched by a later `&lt;!-- /agent:NAME --&gt;` line.
///
/// This is the escaped image of the raw-template form that
/// `raw_component_block_count` refuses, and it deliberately keeps that shape:
/// each marker must stand on its own line (an opener may also follow an ATX
/// heading, the one other place a live marker can sit) and must carry a valid
/// component name. Everything else is prose: an escaped marker mid-sentence,
/// in a list item or blockquote, inside code or a quoted span, a boundary
/// marker, or a lone marker with no partner.
pub fn escaped_component_block_count(text: &str) -> usize {
    const ESCAPED_OPEN: &str = "&lt;!--";
    const ESCAPED_CLOSE: &str = "--&gt;";
    if !text.contains(ESCAPED_OPEN) {
        return 0;
    }
    let masked = find_marker_prose_ranges(text);
    let mut open_tags: Vec<&str> = Vec::new();
    let mut blocks = 0usize;
    let mut offset = 0usize;
    for raw_line in text.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let line = raw_line.trim_end();
        let Some(marker_at) = line.find(ESCAPED_OPEN) else {
            continue;
        };
        let Some(inner) = line[marker_at + ESCAPED_OPEN.len()..].strip_suffix(ESCAPED_CLOSE) else {
            continue;
        };
        let comment = inner.trim();
        if comment.contains(ESCAPED_CLOSE)
            || !is_agent_marker(comment)
            || is_agent_boundary_marker(comment)
            || byte_in_ranges(line_start + marker_at, &masked)
        {
            continue;
        }
        let Some(tag) = comment.split_whitespace().next() else {
            continue;
        };
        let prefix = &line[..marker_at];
        if !(prefix.trim().is_empty() || component_heading_prefix_matches_tag(prefix, tag)) {
            continue;
        }
        match tag.strip_prefix('/') {
            Some(closed) => {
                if let Some(index) = open_tags.iter().rposition(|open| *open == closed) {
                    open_tags.truncate(index);
                    blocks += 1;
                }
            }
            None => open_tags.push(tag),
        }
    }
    blocks
}

/// `#trackedworkdropped`: one live agent-doc component marker found inside the
/// text of a tracked item (`--backlog-add`, `--todo-add`, an edit, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemTextComponentMarker {
    /// Byte offset of the marker's `<!--` within the item text.
    pub start: usize,
    /// Byte offset just past the marker: past its `-->`, or the end of its line
    /// when the marker is unterminated.
    pub end: usize,
    /// 1-based line of the marker within the item text.
    pub line: usize,
}

impl ItemTextComponentMarker {
    /// The marker exactly as written in the item text.
    pub fn text<'a>(&self, item_text: &'a str) -> &'a str {
        &item_text[self.start..self.end]
    }
}

/// `#trackedworkdropped`: every component marker (`<!-- agent:NAME -->`,
/// `<!-- /agent:NAME -->`, boundary markers included) in tracked-item text that
/// is NOT already quoted as prose by the shared masking rule
/// ([`find_marker_prose_ranges`]: code spans, fences, double-quoted spans).
///
/// Tracked-item text is inserted verbatim into a component body, so a live
/// marker in it — typically an agent quoting a document line such as
/// `<!-- /agent:run -->` — closes or opens a component in the middle of
/// `agent:backlog` / `agent:todo` and the whole tracked-work write is refused
/// as structurally invalid. Unterminated markers are reported too: a
/// `<!-- /agent:run` with no `-->` is still marker-shaped structure.
pub fn live_component_markers_in_item_text(text: &str) -> Vec<ItemTextComponentMarker> {
    if !text.contains("<!--") {
        return Vec::new();
    }
    let masked = find_marker_prose_ranges(text);
    let mut out = Vec::new();
    let mut search_from = 0usize;
    while let Some(relative) = text[search_from..].find("<!--") {
        let start = search_from + relative;
        search_from = start + "<!--".len();
        let inner = text[search_from..].trim_start_matches([' ', '\t']);
        if !(inner.starts_with("agent:") || inner.starts_with("/agent:")) {
            continue;
        }
        if byte_in_ranges(start, &masked) {
            continue;
        }
        let line_end = text[start..]
            .find('\n')
            .map_or(text.len(), |relative| start + relative);
        let end = text[start..line_end]
            .find("-->")
            .map_or(line_end, |relative| start + relative + "-->".len());
        out.push(ItemTextComponentMarker {
            start,
            end,
            line: text[..start].bytes().filter(|byte| *byte == b'\n').count() + 1,
        });
        search_from = end.max(search_from);
    }
    out
}

/// `#trackedworkdropped`: quote every live component marker in tracked-item
/// text as an inline code span, so the item keeps the text it was given while
/// the document keeps its component structure.
///
/// Returns `Ok(None)` when the text carries no live marker, `Ok(Some(quoted))`
/// when it quoted at least one, and `Err` naming the marker when quoting could
/// not neutralize it (the caller must refuse the item rather than insert it).
/// Each marker is wrapped in a backtick run one longer than any run already on
/// its line, so the new span pairs only with itself (CommonMark pairs runs of
/// equal length) and cannot capture or be captured by the line's other spans.
pub fn quote_live_component_markers_in_item_text(text: &str) -> Result<Option<String>> {
    let markers = live_component_markers_in_item_text(text);
    if markers.is_empty() {
        return Ok(None);
    }
    let mut quoted = text.to_string();
    for marker in markers.iter().rev() {
        let line_start = text[..marker.start].rfind('\n').map_or(0, |pos| pos + 1);
        let line_end = text[marker.end..]
            .find('\n')
            .map_or(text.len(), |relative| marker.end + relative);
        let longest_run = text[line_start..line_end]
            .split(|ch| ch != '`')
            .map(str::len)
            .max()
            .unwrap_or(0);
        let fence = "`".repeat(longest_run + 1);
        let body = marker.text(text);
        let pad = if body.starts_with('`') || body.ends_with('`') {
            " "
        } else {
            ""
        };
        quoted.replace_range(
            marker.start..marker.end,
            &format!("{fence}{pad}{body}{pad}{fence}"),
        );
    }
    if let Some(remaining) = live_component_markers_in_item_text(&quoted).first() {
        anyhow::bail!(
            "could not quote the literal component marker `{}` (line {} of the item)",
            remaining.text(&quoted),
            remaining.line
        );
    }
    Ok(Some(quoted))
}

/// `#trackedworkdropped`: refuse tracked-item text that carries a live
/// component marker, naming the item and the marker.
///
/// `surface` is the writer's own label (`pending add`, `--todo-add`, ...).
/// Every tracked-item writer runs this before inserting text, so a marker can
/// never reach a component body verbatim; closeout pre-quotes markers with
/// [`quote_live_component_markers_in_item_text`] and reports it, so only a
/// writer that bypassed that step reaches this refusal.
pub fn ensure_item_text_has_no_live_component_marker(surface: &str, text: &str) -> Result<()> {
    let Some(marker) = live_component_markers_in_item_text(text).into_iter().next() else {
        return Ok(());
    };
    anyhow::bail!(
        "{surface}: item {:?} contains the literal agent-doc component marker `{}` (line {} of the item). \
         Inserted verbatim it would open or close a document component inside the tracked-work list and \
         break the document's component structure, so the item was refused and nothing was written. \
         Quote the marker in backticks (`` `{}` ``) or rephrase it, then rerun (#trackedworkdropped)",
        item_text_preview(text),
        marker.text(text),
        marker.line,
        marker.text(text),
    )
}

/// A bounded single-line preview of tracked-item text for diagnostics.
pub fn item_text_preview(text: &str) -> String {
    const MAX_CHARS: usize = 120;
    let first_line = text.trim().lines().next().unwrap_or("");
    let mut preview: String = first_line.chars().take(MAX_CHARS).collect();
    if first_line.chars().count() > MAX_CHARS || text.trim().lines().nth(1).is_some() {
        preview.push('…');
    }
    preview
}

/// Find byte ranges of same-line double-quoted spans (`"..."`) — `#0kjc`/`#mdastquote`.
///
/// A `<!-- agent:* -->` marker (or other tag-looking token) embedded inside a
/// double-quoted prose span — for example a queue/backlog item that quotes a
/// marker by name like `"<!-- agent:queue -->"` — is content, not a real
/// document tag, and must not be parsed as one (same family as the code-span /
/// code-fence masking in [`find_code_ranges`], and as `#lintfence`).
///
/// Quotes are scoped to a single line, so an unterminated quote only masks the
/// rest of its own line (fail-safe: it can never swallow a real marker on a
/// later line). The opening `"` is included in the returned span. A real
/// marker's own attribute value (for example `preset="..."`) sits to the right
/// of the marker's `<!--`, so the marker's start byte is never inside one of
/// these spans and stays parseable. Mirrors the `\"`-escape handling of
/// `crate::gate_verify`'s `strip_quoted_spans` (`#gng8`).
pub fn find_quoted_ranges(doc: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut offset = 0usize;
    for raw_line in doc.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let bytes = raw_line.as_bytes();
        let line_content_len = raw_line.trim_end_matches(['\n', '\r']).len();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] != b'"' {
                i += 1;
                continue;
            }
            let span_start = line_start + i;
            let mut j = i + 1;
            let mut closed = false;
            while j < bytes.len() {
                match bytes[j] {
                    b'\\' => {
                        j += 2;
                        continue;
                    }
                    b'"' => {
                        closed = true;
                        break;
                    }
                    b'\n' | b'\r' => break,
                    _ => j += 1,
                }
            }
            if closed {
                ranges.push((span_start, line_start + j + 1));
                i = j + 1;
            } else {
                // Unterminated quote: mask to end of line (fail-safe), then stop
                // scanning this line.
                ranges.push((span_start, line_start + line_content_len));
                break;
            }
        }
    }
    ranges
}

/// True when `offset` is on a line explicitly introduced as a Markdown
/// blockquote. Component-looking HTML comments in quoted evidence are inert:
/// their source bytes stay visible, but they must not join the live component
/// stack. The completion-feedback cell relies on this boundary when it carries
/// a worker's response verbatim.
fn explicit_blockquote_contains(doc: &str, offset: usize) -> bool {
    let line_start = doc[..offset].rfind('\n').map_or(0, |pos| pos + 1);
    let prefix = &doc[line_start..offset];
    let leading_spaces = prefix.bytes().take_while(|byte| *byte == b' ').count();
    leading_spaces <= 3 && prefix[leading_spaces..].starts_with('>')
}

/// Find byte ranges for ordinary HTML comments, skipping code spans/blocks and
/// preserving `agent:` markers for the component parser.
///
/// If an ordinary comment is currently unterminated, treat the rest of the
/// document as comment body. Users can be editing a scratch comment while an
/// agent-doc cycle is running; prompt-like text in that transiently broken
/// comment must not be interpreted as escaped exchange content and moved or
/// stripped by repair.
pub fn find_non_agent_html_comment_ranges(doc: &str) -> Vec<(usize, usize)> {
    let code_ranges = find_code_ranges(doc);
    let quoted_ranges = find_quoted_ranges(doc);
    let in_code = |pos: usize| {
        code_ranges
            .iter()
            .chain(quoted_ranges.iter())
            .any(|&(start, end)| pos >= start && pos < end)
    };

    let bytes = doc.as_bytes();
    let len = bytes.len();
    let mut ranges = Vec::new();
    let mut pos = 0usize;
    while pos + 4 <= len {
        if &bytes[pos..pos + 4] != b"<!--" {
            pos += 1;
            continue;
        }
        if in_code(pos) {
            pos += 4;
            continue;
        }
        let Some(end) = find_comment_end(bytes, pos + 4) else {
            let inner = &doc[pos + 4..];
            if !is_agent_marker(inner) && !is_agent_boundary_marker(inner) {
                ranges.push((pos, len));
                break;
            }
            pos += 4;
            continue;
        };
        let inner = &doc[pos + 4..end - 3];
        if !is_agent_marker(inner) && !is_agent_boundary_marker(inner) {
            ranges.push((pos, end));
        }
        pos = end;
    }
    ranges
}

/// 1-based line number of byte `offset` (only computed on the error path).
fn line_number_at(bytes: &[u8], offset: usize) -> usize {
    bytes[..offset].iter().filter(|b| **b == b'\n').count() + 1
}

/// Documents at least this large are memoized by [`parse`] and counted by
/// [`large_parse_evaluations`].
pub const LARGE_DOCUMENT_BYTES: usize = 4 * 1024;

/// `#preflightqueuescale` / `#incrementalreconcile`: [`parse`] is pure, while
/// one controller interleaves live-document requests across many OS threads.
/// One process-wide bounded index lets those requests reuse exact and
/// incrementally rebased component structure. The mutex is never held while a
/// parser runs.
static PARSE_MEMO: std::sync::Mutex<crate::content_memo::ContentMemo<Vec<Component>>> =
    std::sync::Mutex::new(crate::content_memo::ContentMemo::new(
        LARGE_DOCUMENT_BYTES,
        16,
        16 * 1024 * 1024,
    ));

thread_local! {
    static LARGE_PARSE_EVALUATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// `#preflightqueuescale`: how many times this thread actually parsed a
/// document of at least [`LARGE_DOCUMENT_BYTES`] (memo hits are not parses).
/// Bounded-work regression tests read the delta across a pass to prove that
/// whole-document work does not grow with rows, todos, or queue blocks; it is
/// counted inside the parser, so it never depends on wall-clock time or on the
/// memo being in place.
pub fn large_parse_evaluations() -> u64 {
    LARGE_PARSE_EVALUATIONS.with(std::cell::Cell::get)
}

/// Parse all components from a document.
///
/// Uses a stack for nesting. Returns components sorted by `open_start`.
/// Errors on unmatched open/close markers or invalid names.
/// Skips markers inside fenced code blocks and inline code spans.
pub fn parse(doc: &str) -> Result<Vec<Component>> {
    crate::content_memo::memoized_shared_with_candidates(&PARSE_MEMO, doc, |doc, candidates| {
        candidates
            .iter()
            .filter(|(prior_doc, _)| same_incremental_document_lineage(prior_doc, doc))
            .find_map(|(prior_doc, prior)| parse_incremental(prior_doc, prior, doc))
            .map(Ok)
            .unwrap_or_else(|| parse_uncached(doc))
    })
}

/// Cheap document-lineage key for an interleaved controller parser cache.
/// Session frontmatter and the first managed heading are stable across ordinary
/// component-body edits and distinguish the controller's live documents. A
/// top-of-document edit simply misses this optimization and takes the full
/// parser; it cannot select a stale result.
fn same_incremental_document_lineage(prior_doc: &str, doc: &str) -> bool {
    const PREFIX_BYTES: usize = 256;
    let prefix = PREFIX_BYTES.min(prior_doc.len()).min(doc.len());
    prefix == PREFIX_BYTES && prior_doc.as_bytes()[..prefix] == doc.as_bytes()[..prefix]
}

/// Rebase a successful component index across one structurally inert text
/// edit (`#incrementalreconcile`).
///
/// The common-prefix/suffix delta must stay inside the body of one existing
/// top-level component. The complete old and new affected lines must contain
/// no syntax that can change component recognition (component comments,
/// Markdown fences/inline code, quoted-marker suppression, escapes, or
/// blockquotes). Under those constraints no marker can be added, removed, or
/// reclassified: only byte offsets at/after the edit move. Anything less
/// obvious falls back to [`parse_uncached`].
fn parse_incremental(prior_doc: &str, prior: &[Component], doc: &str) -> Option<Vec<Component>> {
    if prior_doc == doc {
        return Some(prior.to_vec());
    }

    let mut prefix = prior_doc
        .as_bytes()
        .iter()
        .zip(doc.as_bytes())
        .take_while(|(left, right)| left == right)
        .count();
    while prefix > 0 && (!prior_doc.is_char_boundary(prefix) || !doc.is_char_boundary(prefix)) {
        prefix -= 1;
    }
    let max_suffix = prior_doc.len().min(doc.len()).saturating_sub(prefix);
    let mut suffix = prior_doc
        .as_bytes()
        .iter()
        .rev()
        .zip(doc.as_bytes().iter().rev())
        .take(max_suffix)
        .take_while(|(left, right)| left == right)
        .count();
    while suffix > 0
        && (!prior_doc.is_char_boundary(prior_doc.len() - suffix)
            || !doc.is_char_boundary(doc.len() - suffix))
    {
        suffix -= 1;
    }
    let prior_end = prior_doc.len() - suffix;
    let new_end = doc.len() - suffix;

    let prior_line_start = prior_doc[..prefix]
        .rfind('\n')
        .map_or(0, |offset| offset + 1);
    let new_line_start = doc[..prefix].rfind('\n').map_or(0, |offset| offset + 1);
    let prior_line_end = prior_doc[prior_end..]
        .find('\n')
        .map_or(prior_doc.len(), |offset| prior_end + offset + 1);
    let new_line_end = doc[new_end..]
        .find('\n')
        .map_or(doc.len(), |offset| new_end + offset + 1);
    let prior_lines = &prior_doc[prior_line_start..prior_line_end];
    let new_lines = &doc[new_line_start..new_line_end];
    if !incremental_component_lines_are_inert(prior_lines)
        || !incremental_component_lines_are_inert(new_lines)
    {
        return None;
    }

    // The edit must remain inside one old top-level body. A body that begins
    // or ends in the affected lines is deliberately rejected above because
    // those lines contain its marker comment.
    let mut enclosing_end = 0usize;
    let containing = prior.iter().find(|component| {
        let top_level = component.open_start >= enclosing_end;
        if top_level {
            enclosing_end = component.close_end;
        }
        top_level
            && prior_line_start >= component.open_end
            && prior_line_end <= component.close_start
    })?;
    let delta = isize::try_from(doc.len()).ok()? - isize::try_from(prior_doc.len()).ok()?;
    let rebased_close = containing.close_start.checked_add_signed(delta)?;
    if new_line_start < containing.open_end || new_line_end > rebased_close {
        return None;
    }

    prior
        .iter()
        .map(|component| {
            Some(Component {
                name: component.name.clone(),
                attrs: component.attrs.clone(),
                open_start: rebase_incremental_offset(
                    component.open_start,
                    prior_line_start,
                    prior_line_end,
                    delta,
                )?,
                open_end: rebase_incremental_offset(
                    component.open_end,
                    prior_line_start,
                    prior_line_end,
                    delta,
                )?,
                close_start: rebase_incremental_offset(
                    component.close_start,
                    prior_line_start,
                    prior_line_end,
                    delta,
                )?,
                close_end: rebase_incremental_offset(
                    component.close_end,
                    prior_line_start,
                    prior_line_end,
                    delta,
                )?,
            })
        })
        .collect()
}

fn incremental_component_lines_are_inert(lines: &str) -> bool {
    let mut saw_line = false;
    for line in lines.lines() {
        saw_line = true;
        // Blank-line and indented-code transitions can change CommonMark's
        // interpretation of a later marker even when the changed bytes carry
        // no marker themselves. Keep those edits on the full parser.
        if line.trim().is_empty()
            || line.starts_with('\t')
            || line.bytes().take_while(|byte| *byte == b' ').count() >= 4
            || line
                .bytes()
                .any(|byte| matches!(byte, b'<' | b'>' | b'`' | b'~' | b'"' | b'\\'))
        {
            return false;
        }
    }
    saw_line
}

fn rebase_incremental_offset(
    offset: usize,
    changed_start: usize,
    changed_end: usize,
    delta: isize,
) -> Option<usize> {
    if offset <= changed_start {
        Some(offset)
    } else if offset >= changed_end {
        offset.checked_add_signed(delta)
    } else {
        None
    }
}

fn parse_uncached(doc: &str) -> Result<Vec<Component>> {
    if doc.len() >= LARGE_DOCUMENT_BYTES {
        LARGE_PARSE_EVALUATIONS.with(|count| count.set(count.get() + 1));
    }
    type OpenComponent = (String, String, HashMap<String, String>, usize, usize);

    let bytes = doc.as_bytes();
    let len = bytes.len();
    let code_ranges = find_code_ranges(doc);
    let quoted_ranges = find_quoted_ranges(doc);
    let mut templates: Vec<Component> = Vec::new();
    // Stack of (raw_name, canonical_name, attrs, open_start, open_end).
    // Keep the raw spelling so mixed alias pairs remain a structural error.
    let mut stack: Vec<OpenComponent> = Vec::new();
    let mut pos = 0;

    while pos + 4 <= len {
        // Look for `<!--`
        if &bytes[pos..pos + 4] != b"<!--" {
            pos += 1;
            continue;
        }

        // Skip markers inside code regions, double-quoted prose spans, or
        // explicit Markdown blockquotes. All three carry literal evidence,
        // not live document structure (`#0kjc`, `#completionfeedbackscope`).
        if explicit_blockquote_contains(doc, pos)
            || code_ranges
                .iter()
                .chain(quoted_ranges.iter())
                .any(|&(start, end)| pos >= start && pos < end)
        {
            pos += 4;
            continue;
        }

        // Quick peek: only consume `<!-- ... -->` if the text after `<!--`
        // starts with ` agent:` or ` /agent:` (with optional whitespace).
        // Non-agent `<!--` sequences (e.g., `<!-- )` in prose) must NOT be
        // consumed — their `-->` search would eat real component close markers.
        let peek_start = pos + 4;
        let peek = bounded_preview(doc, peek_start, 20);
        let peek_trimmed = peek.trim_start();
        if !peek_trimmed.starts_with("agent:") && !peek_trimmed.starts_with("/agent:") {
            pos += 1;
            continue;
        }

        let marker_start = pos;

        // Find closing `-->`
        let close = match find_comment_end(bytes, pos + 4) {
            Some(c) => c,
            None => {
                pos += 4;
                continue;
            }
        };

        // close points to the byte after `>`
        let inner = &doc[marker_start + 4..close - 3]; // between `<!--` and `-->`
        let trimmed = inner.trim();

        // Determine end offset — consume trailing newline if present
        let mut marker_end = close;
        if marker_end < len && bytes[marker_end] == b'\n' {
            marker_end += 1;
        }

        if is_agent_boundary_marker(trimmed) {
            pos = close;
            continue;
        }

        if let Some(name) = trimmed.strip_prefix("/agent:") {
            // Closing marker
            if !is_valid_name(name) {
                return Err(ComponentParseError::InvalidName {
                    name: name.to_string(),
                    closing: true,
                    line: line_number_at(bytes, marker_start),
                }
                .into());
            }
            match stack.pop() {
                Some((open_name, canonical_name, mut open_attrs, open_start, open_end)) => {
                    if open_name != name {
                        return Err(ComponentParseError::Mismatched {
                            open_name,
                            close_name: name.to_string(),
                            open_line: line_number_at(bytes, open_start),
                            close_line: line_number_at(bytes, marker_start),
                        }
                        .into());
                    }
                    apply_component_implied_attrs(name, &mut open_attrs);
                    templates.push(Component {
                        name: canonical_name,
                        attrs: open_attrs,
                        open_start,
                        open_end,
                        close_start: marker_start,
                        close_end: marker_end,
                    });
                }
                None => {
                    return Err(ComponentParseError::UnmatchedClose {
                        name: name.to_string(),
                        line: line_number_at(bytes, marker_start),
                    }
                    .into());
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("agent:") {
            // Skip boundary markers — these are not component markers
            if is_agent_boundary_marker(trimmed) {
                pos = close;
                continue;
            }
            // Opening marker — may have attributes: `agent:NAME key=value`
            let mut parts = rest.splitn(2, |c: char| c.is_whitespace());
            let name = parts.next().unwrap_or("");
            let attr_text = parts.next().unwrap_or("");
            if !is_valid_name(name) {
                return Err(ComponentParseError::InvalidName {
                    name: name.to_string(),
                    closing: false,
                    line: line_number_at(bytes, marker_start),
                }
                .into());
            }
            let attrs = parse_attrs(attr_text);
            stack.push((
                name.to_string(),
                canonical_component_name(name).to_string(),
                attrs,
                marker_start,
                marker_end,
            ));
        }

        pos = close;
    }

    if let Some((name, _, _, open_start, _)) = stack.last() {
        return Err(ComponentParseError::Unclosed {
            name: name.clone(),
            line: line_number_at(bytes, *open_start),
        }
        .into());
    }

    templates.sort_by_key(|t| t.open_start);
    Ok(templates)
}

/// Singleton components that must appear at most once in a structurally valid
/// document. Mirrors the singleton list compaction's item-count guard uses
/// (`#compactdropitem`). Components not listed here (e.g. `log`) may repeat.
const SINGLETON_COMPONENT_NAMES: &[&str] = &[
    EXCHANGE_COMPONENT,
    "status",
    ACTIVE_COMPONENT,
    WORK_COMPONENT,
    WORKTREES_COMPONENT,
    BACKLOG_COMPONENT,
    REVIEW_COMPONENT,
    ICEBOX_COMPONENT,
    BACKLOG_DONE_COMPONENT,
];

/// Map a component name to its canonical singleton key, collapsing the legacy
/// backlog alias (`pending` → `backlog`). Returns `None` for names that may
/// legitimately repeat.
fn canonical_singleton_name(name: &str) -> Option<&'static str> {
    if is_backlog_component(name) {
        return Some(BACKLOG_COMPONENT);
    }
    let name = canonical_component_name(name);
    SINGLETON_COMPONENT_NAMES
        .iter()
        .copied()
        .find(|&s| s == name)
}

/// True when `marker` contains an odd number of unescaped double-quotes — an
/// unterminated quoted attribute value (e.g. `<!-- agent:queue tasks=" -->`, a
/// CRDT merge-boundary split). Backslash escapes are honored to match
/// [`find_quoted_ranges`] semantics.
pub(crate) fn marker_has_unterminated_quote(marker: &str) -> bool {
    let mut open = false;
    let mut escaped = false;
    for ch in marker.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => open = !open,
            _ => {}
        }
    }
    open
}

fn byte_in_ranges(offset: usize, ranges: &[(usize, usize)]) -> bool {
    ranges
        .iter()
        .any(|&(start, end)| offset >= start && offset < end)
}

/// A raw line from `split_inclusive('\n')` decomposed into the three pieces the
/// marker scanners need.
///
/// Both the malformed-comment detector and its repair walked lines with the same
/// four-line `trim_end_matches` / `trim_start_matches` / re-slice dance, which is
/// easy to get subtly out of step (the detector needs `indent.len()` as a byte
/// offset; the repair needs `indent` and `newline` verbatim to rebuild the line).
/// Reassembling `indent + content + newline` always reproduces the input exactly.
struct RawLine<'a> {
    /// Leading spaces/tabs.
    indent: &'a str,
    /// The line with indentation and line ending removed.
    content: &'a str,
    /// The trailing `\n`, `\r\n`, or `""` on a final unterminated line.
    newline: &'a str,
}

fn split_raw_line(raw_line: &str) -> RawLine<'_> {
    let without_newline = raw_line.trim_end_matches(['\n', '\r']);
    let newline = &raw_line[without_newline.len()..];
    let content = without_newline.trim_start_matches([' ', '\t']);
    let indent = &without_newline[..without_newline.len() - content.len()];
    RawLine {
        indent,
        content,
        newline,
    }
}

/// Repair a boundary marker whose same-line `-->` terminator was lost, splicing
/// the trailing remainder back onto its own line (`#boundarysplice`).
///
/// A CRDT cell merge can drop the terminator and weld the following line onto the
/// marker, producing `<!-- agent:boundary:72eb14f4> **Queue prompt:**`. That trips
/// [`malformed_agent_comment_reason`], and because the integrity gate refuses the
/// canonical *before* any repair runs, the document wedges permanently: every
/// closeout is retained, and the guidance to "retry only `session-check`" can
/// never converge because nothing rewrites the text.
///
/// This is safe to repair automatically precisely because a boundary marker is
/// transient binary-owned scaffolding, not operator prose — `reposition_boundary_*`
/// and `collapse_adjacent_boundary_markers` already rewrite it at will. The repair
/// is also lossless: the terminator is restored and every trailing byte is
/// preserved on the following line rather than discarded.
///
/// Deliberately scoped to `agent:boundary` only. Component openers carry
/// attributes and still fail closed; the attribute-free closing exchange marker
/// has its own stricter [`repair_malformed_exchange_close_comment`] gate.
pub fn repair_malformed_boundary_comment(doc: &str) -> Option<String> {
    const PREFIX: &str = "<!-- agent:boundary:";
    let code_ranges = find_code_ranges(doc);
    let quoted_ranges = find_quoted_ranges(doc);

    let mut out = String::with_capacity(doc.len() + 16);
    let mut repaired = false;
    let mut offset = 0usize;

    for raw_line in doc.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();

        let RawLine {
            indent,
            content: trimmed,
            newline,
        } = split_raw_line(raw_line);

        let malformed = trimmed.starts_with(PREFIX)
            && !trimmed.contains("-->")
            && !byte_in_ranges(line_start + indent.len(), &code_ranges)
            && !byte_in_ranges(line_start + indent.len(), &quoted_ranges);

        if !malformed {
            out.push_str(raw_line);
            continue;
        }

        let rest = &trimmed[PREFIX.len()..];
        let id_len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':')))
            .unwrap_or(rest.len());
        let (id, remainder) = rest.split_at(id_len);
        if id.is_empty() {
            out.push_str(raw_line);
            continue;
        }

        repaired = true;
        out.push_str(indent);
        out.push_str(PREFIX);
        out.push_str(id);
        out.push_str(" -->");

        let remainder = remainder.strip_prefix(' ').unwrap_or(remainder);
        // Drop what is left of the eaten terminator. A merge that ate only part
        // of ` -->` leaves `--`, `->`, or `-` behind; that is scaffolding, and
        // "preserving" it would inject a stray `--` line into the document. Only
        // a `-`-leading remainder is debris — a `>`-leading one is a blockquote
        // from the welded line and is real content.
        let remainder = match remainder
            .strip_prefix("--")
            .or(remainder.strip_prefix("->"))
        {
            Some(rest) => rest.strip_prefix('>').unwrap_or(rest),
            None => remainder.strip_prefix('-').unwrap_or(remainder),
        };
        let remainder = remainder.strip_prefix(' ').unwrap_or(remainder);

        if remainder.is_empty() {
            out.push_str(newline);
        } else {
            out.push('\n');
            out.push_str(remainder);
            out.push_str(newline);
        }
    }

    repaired.then_some(out)
}

/// Repair the one unambiguous malformed component marker: the closing exchange
/// marker. Unlike an opener it has no attributes to infer, and it is
/// binary-owned scaffolding. The repair is allowed only when the document has
/// exactly one sound exchange opener, no sound close, and exactly one truncated
/// close outside code/quotes. Any welded remainder is preserved on its own line.
pub fn repair_malformed_exchange_close_comment(doc: &str) -> Option<String> {
    const OPEN_PREFIX: &str = "<!-- agent:exchange";
    const CLOSE_PREFIX: &str = "<!-- /agent:exchange";
    const CLOSE: &str = "<!-- /agent:exchange -->";

    let code_ranges = find_code_ranges(doc);
    let quoted_ranges = find_quoted_ranges(doc);
    let mut offset = 0usize;
    let mut open_count = 0usize;
    let mut sound_close_count = 0usize;
    let mut malformed_close_count = 0usize;

    for raw_line in doc.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let RawLine {
            indent,
            content: trimmed,
            ..
        } = split_raw_line(raw_line);
        let marker_offset = line_start + indent.len();
        if byte_in_ranges(marker_offset, &code_ranges)
            || byte_in_ranges(marker_offset, &quoted_ranges)
        {
            continue;
        }
        if trimmed.starts_with(OPEN_PREFIX) && trimmed.contains("-->") {
            open_count += 1;
        }
        if trimmed.trim() == CLOSE {
            sound_close_count += 1;
        } else if trimmed.starts_with(CLOSE_PREFIX) {
            malformed_close_count += 1;
        }
    }
    if open_count != 1 || sound_close_count != 0 || malformed_close_count != 1 {
        return None;
    }

    let mut out = String::with_capacity(doc.len() + 8);
    let mut repaired = false;
    offset = 0;
    for raw_line in doc.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let RawLine {
            indent,
            content: trimmed,
            newline,
        } = split_raw_line(raw_line);
        let marker_offset = line_start + indent.len();
        if repaired
            || byte_in_ranges(marker_offset, &code_ranges)
            || byte_in_ranges(marker_offset, &quoted_ranges)
            || !trimmed.starts_with(CLOSE_PREFIX)
            || trimmed.trim() == CLOSE
        {
            out.push_str(raw_line);
            continue;
        }

        let remainder = &trimmed[CLOSE_PREFIX.len()..];
        // Do not guess if the prefix is actually a longer component name.
        if remainder
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | ':'))
        {
            return None;
        }
        let remainder = remainder.strip_prefix(' ').unwrap_or(remainder);
        let remainder = match remainder
            .strip_prefix("--")
            .or(remainder.strip_prefix("->"))
        {
            Some(rest) => rest.strip_prefix('>').unwrap_or(rest),
            None => remainder.strip_prefix('-').unwrap_or(remainder),
        };
        let remainder = remainder.strip_prefix(' ').unwrap_or(remainder);

        repaired = true;
        out.push_str(indent);
        out.push_str(CLOSE);
        if remainder.is_empty() {
            out.push_str(newline);
        } else {
            out.push('\n');
            out.push_str(remainder);
            out.push_str(newline);
        }
    }
    repaired.then_some(out)
}

/// Detect agent-looking HTML comment markers that were truncated before their
/// same-line `-->` terminator. The normal parser only sees complete comments,
/// so a CRDT/editor split like `<!-- /agent:exchange --` can otherwise be
/// skipped or consume a later unrelated terminator.
pub fn malformed_agent_comment_reason(doc: &str) -> Option<String> {
    let code_ranges = find_code_ranges(doc);
    let quoted_ranges = find_quoted_ranges(doc);
    let mut offset = 0usize;
    for (line_idx, raw_line) in doc.split_inclusive('\n').enumerate() {
        let RawLine {
            indent,
            content: trimmed,
            ..
        } = split_raw_line(raw_line);
        let marker_start = offset + indent.len();
        offset += raw_line.len();

        if !trimmed.starts_with("<!--") {
            continue;
        }
        if byte_in_ranges(marker_start, &code_ranges)
            || byte_in_ranges(marker_start, &quoted_ranges)
        {
            continue;
        }
        let inner = trimmed["<!--".len()..].trim_start();
        if (inner.starts_with("agent:") || inner.starts_with("/agent:")) && !trimmed.contains("-->")
        {
            let preview = trimmed.chars().take(80).collect::<String>();
            return Some(format!(
                "malformed_agent_comment:line{}:{preview}",
                line_idx + 1
            ));
        }
    }
    standalone_orphan_comment_terminator_reason(doc, &code_ranges, &quoted_ranges)
}

fn standalone_orphan_comment_terminator_reason(
    doc: &str,
    code_ranges: &[(usize, usize)],
    quoted_ranges: &[(usize, usize)],
) -> Option<String> {
    let (line_start, _) =
        standalone_orphan_comment_terminator_ranges(doc, code_ranges, quoted_ranges)
            .into_iter()
            .next()?;
    let line = doc[..line_start]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
        + 1;
    Some(format!("orphan_html_comment_terminator:line{line}"))
}

/// Line ranges (including the trailing newline) of standalone orphan `-->`
/// terminator lines outside code and quoted prose — the lines
/// [`structural_corruption_reason`] reports as
/// `orphan_html_comment_terminator`. Exposed so a recovery can ESCAPE those
/// bytes in agent-authored text instead of deleting them (GH 90).
pub fn standalone_orphan_comment_terminator_lines(doc: &str) -> Vec<(usize, usize)> {
    let code_ranges = find_code_ranges(doc);
    let quoted_ranges = find_quoted_ranges(doc);
    standalone_orphan_comment_terminator_ranges(doc, &code_ranges, &quoted_ranges)
}

fn standalone_orphan_comment_terminator_ranges(
    doc: &str,
    code_ranges: &[(usize, usize)],
    quoted_ranges: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let mut cursor = 0usize;
    let mut comment_open = false;
    let mut ranges = Vec::new();
    while cursor < doc.len() {
        let opener = doc[cursor..].find("<!--").map(|offset| cursor + offset);
        let closer = doc[cursor..].find("-->").map(|offset| cursor + offset);
        let (marker_start, is_opener) = match (opener, closer) {
            (Some(open), Some(close)) if open <= close => (open, true),
            (Some(_), Some(close)) => (close, false),
            (Some(open), None) => (open, true),
            (None, Some(close)) => (close, false),
            (None, None) => break,
        };
        let marker_len = if is_opener { "<!--".len() } else { "-->".len() };
        cursor = marker_start + marker_len;
        if byte_in_ranges(marker_start, code_ranges) || byte_in_ranges(marker_start, quoted_ranges)
        {
            continue;
        }
        if is_opener {
            comment_open = true;
            continue;
        }
        if comment_open {
            comment_open = false;
            continue;
        }

        let line_start = doc[..marker_start].rfind('\n').map_or(0, |pos| pos + 1);
        let line_end = doc[marker_start..]
            .find('\n')
            .map_or(doc.len(), |relative| marker_start + relative);
        if doc[line_start..line_end].trim() == "-->" {
            let remove_end = if line_end < doc.len() {
                line_end + 1
            } else {
                line_end
            };
            ranges.push((line_start, remove_end));
        }
    }
    ranges
}

/// Remove only standalone orphan `-->` lines outside fenced code, blockquotes,
/// and balanced HTML comments. This is the narrow recovery counterpart to the
/// structural gate: malformed editor authority can be classified as
/// repair-required, registered, and then normalized without accepting the
/// orphan terminator as a valid steady state.
pub fn repair_standalone_orphan_comment_terminators(doc: &str) -> Option<String> {
    let code_ranges = find_code_ranges(doc);
    let quoted_ranges = find_quoted_ranges(doc);
    let ranges = standalone_orphan_comment_terminator_ranges(doc, &code_ranges, &quoted_ranges);
    if ranges.is_empty() {
        return None;
    }

    let mut repaired = String::with_capacity(doc.len());
    let mut cursor = 0usize;
    for (start, end) in ranges {
        repaired.push_str(&doc[cursor..start]);
        cursor = end;
    }
    repaired.push_str(&doc[cursor..]);
    Some(repaired)
}

/// Remove the one recoverable component-close duplication produced when a
/// response replay races editor convergence.
///
/// The repair is intentionally narrow: the unmatched close must be the only
/// mismatch, the same component must already have closed successfully, and
/// removing that one complete marker line must restore structural integrity.
/// Marker-looking text in code or blockquotes is ignored.
pub fn repair_single_unmatched_duplicate_component_close(doc: &str) -> Option<String> {
    let ignored = find_code_ranges(doc)
        .into_iter()
        .chain(find_quoted_ranges(doc))
        .collect::<Vec<_>>();
    let mut stack: Vec<String> = Vec::new();
    let mut balanced_closes = HashMap::<String, usize>::new();
    let mut unmatched: Option<(usize, usize)> = None;
    let mut offset = 0usize;

    for line in doc.split_inclusive('\n') {
        let line_start = offset;
        let line_end = line_start + line.len();
        offset = line_end;
        let leading = line.len() - line.trim_start_matches([' ', '\t']).len();
        let marker_start = line_start + leading;
        if ignored
            .iter()
            .any(|&(start, end)| marker_start >= start && marker_start < end)
        {
            continue;
        }

        let trimmed = line.trim();
        let Some(inner) = trimmed
            .strip_prefix("<!--")
            .and_then(|value| value.strip_suffix("-->"))
            .map(str::trim)
        else {
            continue;
        };
        if inner.starts_with("agent:boundary:") {
            continue;
        }
        if let Some(name) = inner.strip_prefix("/agent:") {
            if stack.last().is_some_and(|open| open == name) {
                stack.pop();
                *balanced_closes.entry(name.to_string()).or_default() += 1;
            } else if stack.is_empty()
                && balanced_closes.get(name).copied().unwrap_or_default() > 0
                && unmatched.is_none()
            {
                unmatched = Some((line_start, line_end));
            } else {
                return None;
            }
        } else if let Some(rest) = inner.strip_prefix("agent:") {
            let name = rest.split_whitespace().next().unwrap_or_default();
            if name.is_empty() {
                return None;
            }
            stack.push(name.to_string());
        }
    }
    if !stack.is_empty() {
        return None;
    }
    let (start, end) = unmatched?;
    let mut repaired = String::with_capacity(doc.len() - (end - start));
    repaired.push_str(&doc[..start]);
    repaired.push_str(&doc[end..]);
    structural_corruption_reason(&repaired)
        .is_none()
        .then_some(repaired)
}

/// Collapse one exact document suffix that a replica refresh appended after the
/// already-complete document.
///
/// The repair is deliberately narrower than generic deduplication: the retained
/// prefix must already be structurally sound, the appended bytes must be an
/// exact suffix of that prefix, and the duplicated suffix must carry agent-doc
/// structure. Those proofs distinguish binary-owned refresh scaffolding from
/// repeated operator prose.
pub fn repair_duplicated_document_suffix(doc: &str) -> Option<String> {
    structural_corruption_reason(doc)?;

    if let Some(prefix) = exact_duplicated_document_prefix(doc) {
        return Some(prefix);
    }

    // A torn editor replay can append an exact suffix and then progressively
    // publish only pieces of the final binary-owned comment terminator. Keep
    // this recovery deliberately narrow: the duplicated body still has to be
    // byte-for-byte exact, and the only additional bytes may be a short
    // `-->` fragment split by whitespace.
    for (debris_start, _) in doc.char_indices().rev() {
        let debris = &doc[debris_start..];
        if debris.len() > 16 {
            break;
        }
        if !is_comment_terminator_debris(debris) {
            continue;
        }
        if let Some(prefix) = exact_duplicated_document_prefix(&doc[..debris_start]) {
            return Some(prefix);
        }
    }
    None
}

fn exact_duplicated_document_prefix(doc: &str) -> Option<String> {
    for (split, _) in doc.char_indices().rev() {
        let prefix = &doc[..split];
        let suffix = &doc[split..];
        if prefix.len() < suffix.len()
            || (!suffix.contains("<!-- agent:") && !suffix.contains("<!-- /agent:"))
            || !prefix.ends_with(suffix)
            || structural_corruption_reason(prefix).is_some()
        {
            continue;
        }
        return Some(prefix.to_string());
    }
    None
}

fn is_comment_terminator_debris(value: &str) -> bool {
    value.starts_with('-')
        && value.contains('>')
        && value
            .chars()
            .all(|ch| matches!(ch, '-' | '>' | ' ' | '\t' | '\r' | '\n'))
}

/// Repair a closing `agent:queue` marker welded to the final queue-item line.
///
/// A historical progressive-editor merge could append both an obsolete typing
/// suffix and the binary-owned close marker to the complete queue prompt:
///
/// `... Directories should be created as needed.t should create a c<!-- /agent:queue -->`
///
/// The marker split is lossless. The suffix prune is deliberately narrower:
/// only the tail after the last sentence terminator is removed, and only when
/// that non-whitespace tail already occurs verbatim in the completed prefix.
/// This proves it is a repeated typing snapshot rather than novel operator text.
pub fn repair_welded_queue_close_marker(doc: &str) -> Option<String> {
    let components = parse(doc).ok()?;
    let mut repaired = doc.to_string();
    let mut changed = false;

    for component in components
        .iter()
        .rev()
        .filter(|component| component.name == "queue")
    {
        let marker_start = component.close_start;
        let marker_end = find_comment_end(repaired.as_bytes(), marker_start)?;
        let line_start = repaired[..marker_start]
            .rfind('\n')
            .map_or(0, |position| position + 1);
        let line_end = repaired[marker_end..]
            .find('\n')
            .map_or(repaired.len(), |relative| marker_end + relative);
        let prefix = &repaired[line_start..marker_start];
        let suffix = &repaired[marker_end..line_end];
        if prefix.trim().is_empty() {
            continue;
        }
        if !suffix.trim().is_empty() {
            return None;
        }

        let queue_line = prefix.trim_end();
        let mut completed_line = queue_line;
        if let Some((terminator_start, terminator)) =
            queue_line
                .char_indices()
                .rev()
                .find(|(position, character)| {
                    matches!(character, '.' | '!' | '?')
                        && *position + character.len_utf8() < queue_line.len()
                })
        {
            let completed_end = terminator_start + terminator.len_utf8();
            let repeated_tail = &queue_line[completed_end..];
            let completed_prefix = &queue_line[..completed_end];
            if repeated_tail.len() >= 12
                && repeated_tail.contains(char::is_whitespace)
                && !repeated_tail.starts_with(char::is_whitespace)
                && completed_prefix.contains(repeated_tail)
            {
                completed_line = completed_prefix;
            }
        }

        let marker = &repaired[marker_start..marker_end];
        let replacement = format!("{completed_line}\n{marker}");
        repaired.replace_range(line_start..marker_end, &replacement);
        changed = true;
    }

    (changed && structural_corruption_reason(&repaired).is_none()).then_some(repaired)
}

/// Restore a closing queue marker when a CRDT insertion landed inside its
/// binary-owned bytes, using the complete inserted text as causal evidence.
///
/// A stale editor offset can project an insertion into the middle of
/// `<!-- /agent:queue -->`. Concurrent tombstones may hide the beginning of
/// that insertion, leaving only a suffix visible inside the comment. The
/// document projection alone cannot recover those hidden bytes, so this repair
/// requires the full insertion carried by the incoming CRDT delta. It accepts
/// exactly one split of exactly one queue close marker, preserves the complete
/// insertion on the preceding line, and refuses every ambiguous shape.
pub fn repair_spliced_queue_close_marker(doc: &str, inserted_text: &str) -> Option<String> {
    const CLOSES: &[&str] = &["<!-- /agent:run -->", "<!-- /agent:queue -->"];

    let inserted_text = inserted_text
        .strip_suffix("\r\n")
        .or_else(|| inserted_text.strip_suffix('\n'))
        .unwrap_or(inserted_text);
    if inserted_text.trim().is_empty()
        || inserted_text.contains(['\r', '\n'])
        || inserted_text.contains("<!--")
        || inserted_text.contains("-->")
    {
        return None;
    }

    let mut matches = Vec::new();
    let mut offset = 0usize;
    for raw_line in doc.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let indent_len = line.len() - line.trim_start().len();
        let content = &line[indent_len..];
        for close in CLOSES {
            for split in 1..close.len() {
                let (prefix, suffix) = close.split_at(split);
                let Some(remainder) = content.strip_prefix(prefix) else {
                    continue;
                };
                let Some(fragment) = remainder.strip_suffix(suffix) else {
                    continue;
                };
                if fragment.is_empty() || !inserted_text.ends_with(fragment) {
                    continue;
                }
                matches.push((offset, offset + line.len(), indent_len, *close));
            }
        }
        offset += raw_line.len();
    }
    let [(line_start, line_end, indent_len, close)] = matches.as_slice() else {
        return None;
    };
    if doc[..*line_start].contains(inserted_text) || doc[*line_end..].contains(inserted_text) {
        return None;
    }

    let indent = &doc[*line_start..*line_start + *indent_len];
    let replacement = format!("{indent}{inserted_text}\n{indent}{close}");
    let mut repaired = doc.to_string();
    repaired.replace_range(*line_start..*line_end, &replacement);
    (structural_corruption_reason(&repaired).is_none()).then_some(repaired)
}

/// Prove that a sound projection is exactly the lossless queue-marker repair of
/// a corrupt canonical document.
///
/// This is the restart/recovery counterpart to
/// [`repair_spliced_queue_close_marker`]. The complete insertion may no longer
/// be available as a delta, but an editor's sound disk projection can supply it.
/// Every non-empty projection line is tried as evidence, and the projection is
/// accepted only when exactly one repair reproduces it byte-for-byte.
pub fn recover_spliced_queue_close_from_projection(
    corrupt: &str,
    projection: &str,
) -> Option<String> {
    if structural_corruption_reason(corrupt).is_none()
        || structural_corruption_reason(projection).is_some()
    {
        return None;
    }
    let repairs: Vec<String> = projection
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| repair_spliced_queue_close_marker(corrupt, line))
        .filter(|repaired| repaired == projection)
        .collect();
    let [repaired] = repairs.as_slice() else {
        return None;
    };
    Some(repaired.clone())
}

/// Separate trailing text from a line-leading marker or a valid heading-anchored
/// opener by inserting only a line ending. The text stays on its original side
/// of the component boundary. Other prefixes require separate recovery evidence
/// (see [`repair_welded_queue_close_marker`]).
///
/// Returns a replacement only when the entire repaired structure validates.
pub fn repair_trailing_text_after_component_marker(doc: &str) -> Option<String> {
    let components = parse(doc).ok()?;
    // Collect every marker, then apply strictly back-to-front so each earlier
    // offset stays valid against the growing string.
    let mut markers: Vec<usize> = components
        .iter()
        .flat_map(|component| [component.open_start, component.close_start])
        .collect();
    markers.sort_unstable();

    let mut repaired = doc.to_string();
    let mut changed = false;
    for marker_start in markers.into_iter().rev() {
        let marker_end = find_comment_end(repaired.as_bytes(), marker_start)?;
        let line_start = repaired[..marker_start]
            .rfind('\n')
            .map_or(0, |position| position + 1);
        let line_end = repaired[marker_end..]
            .find('\n')
            .map_or(repaired.len(), |relative| marker_end + relative);
        let prefix = &repaired[line_start..marker_start];
        let tag = component_marker_tag(&repaired, marker_start, marker_end)?;
        if !(prefix.trim().is_empty() || component_heading_prefix_matches_tag(prefix, tag)) {
            continue;
        }
        let trailing = &repaired[marker_end..line_end];
        if trailing.trim().is_empty() {
            continue;
        }
        let line_ending = if trailing.ends_with('\r') && line_end < repaired.len() {
            "\r\n"
        } else {
            "\n"
        };
        repaired.insert_str(marker_end, line_ending);
        changed = true;
    }

    (changed && structural_corruption_reason(&repaired).is_none()).then_some(repaired)
}

/// Detect structural corruption that must never be adopted as a snapshot base
/// (`#dupcontent`). Returns `Some(reason)` when the document is corrupt:
/// - a parse failure (mismatched / unclosed markers),
/// - more than one opening marker for a singleton component (duplicate block),
/// - an unterminated double-quoted attribute on a component opening marker.
///
/// Returns `None` when the document is structurally sound. Used to fail closed
/// before adopting a `content_ours` / visible-write IPC buffer whose
/// prior CRDT merge produced duplicate singleton blocks or a split attribute,
/// so the corrupt buffer never reaches disk.
pub fn structural_corruption_reason(doc: &str) -> Option<String> {
    // `#keystrokeproportional`: every live keystroke on a session document asks
    // this of the same text more than once — the document-op ingest checks the
    // canonical it is about to change (the previous keystroke's result) and the
    // candidate, the replica relay and the editor's marker check ask it of the
    // same before/after pair. Each answer is a CommonMark code-range parse plus
    // a line scan of the whole document (about 25 ms on 1 MB), so a one-character
    // edit cost several whole-document parses. The function is pure in its
    // text, so an exact content-keyed memo can never answer for other bytes.
    let memo: Result<Option<String>, std::convert::Infallible> =
        crate::content_memo::memoized_shared_with_candidates(
            &STRUCTURAL_CORRUPTION_MEMO,
            doc,
            |doc, _| Ok(structural_corruption_reason_uncached(doc)),
        );
    match memo {
        Ok(reason) => reason,
        Err(never) => match never {},
    }
}

/// Exact content-keyed memo for [`structural_corruption_reason`]. A document
/// under [`STRUCTURAL_CORRUPTION_MEMO_MIN_BYTES`] is checked in about a
/// millisecond, so only larger ones are retained; that also keeps the many
/// small documents a controller serves from evicting the live large one.
static STRUCTURAL_CORRUPTION_MEMO: std::sync::Mutex<
    crate::content_memo::ContentMemo<Option<String>>,
> = std::sync::Mutex::new(crate::content_memo::ContentMemo::new(
    STRUCTURAL_CORRUPTION_MEMO_MIN_BYTES,
    16,
    16 * 1024 * 1024,
));

/// Smallest document [`structural_corruption_reason`] memoizes.
pub const STRUCTURAL_CORRUPTION_MEMO_MIN_BYTES: usize = 64 * 1024;

thread_local! {
    static STRUCTURAL_CORRUPTION_EVALUATIONS: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

/// `#keystrokeproportional`: how many times this thread actually ran the
/// whole-document structural check (memo hits are not counted). Bounded-work
/// regression tests read the delta across one keystroke.
pub fn structural_corruption_evaluations_on_this_thread() -> u64 {
    STRUCTURAL_CORRUPTION_EVALUATIONS.with(std::cell::Cell::get)
}

/// Byte ranges of standalone protocol boundaries outside code and quotes.
pub fn structural_boundary_ranges(doc: &str) -> Vec<std::ops::Range<usize>> {
    let code_ranges = find_code_ranges(doc);
    let quote_ranges = find_quoted_ranges(doc);
    doc.match_indices("<!-- agent:boundary:")
        .filter(|(start, _)| {
            !byte_in_ranges(*start, &code_ranges) && !byte_in_ranges(*start, &quote_ranges)
        })
        .filter_map(|(start, _)| {
            let line_start = doc[..start].rfind('\n').map_or(0, |pos| pos + 1);
            let line_end = doc[start..]
                .find('\n')
                .map_or(doc.len(), |relative| start + relative);
            let trimmed = doc[line_start..line_end].trim();
            (trimmed.starts_with("<!-- agent:boundary:") && trimmed.ends_with("-->"))
                .then_some(line_start..line_end)
        })
        .collect()
}

fn structural_corruption_reason_uncached(doc: &str) -> Option<String> {
    STRUCTURAL_CORRUPTION_EVALUATIONS.with(|count| count.set(count.get().saturating_add(1)));
    if let Some(reason) = malformed_agent_comment_reason(doc) {
        return Some(reason);
    }

    let boundary_count = structural_boundary_ranges(doc).len();
    if boundary_count > 1 {
        return Some(format!("duplicate_exchange_boundary:{boundary_count}"));
    }

    let components = match parse(doc) {
        Ok(c) => c,
        Err(e) => return Some(format!("parse_error: {e}")),
    };

    // Duplicate singleton component blocks.
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for c in &components {
        if let Some(canonical) = canonical_singleton_name(&c.name) {
            *counts.entry(canonical).or_insert(0) += 1;
        }
    }
    let mut dupes: Vec<(&str, usize)> = counts
        .iter()
        .filter(|&(_, &n)| n > 1)
        .map(|(&k, &n)| (k, n))
        .collect();
    if !dupes.is_empty() {
        dupes.sort();
        let detail = dupes
            .iter()
            .map(|(k, n)| format!("{k}={n}"))
            .collect::<Vec<_>>()
            .join(",");
        return Some(format!("duplicate_singleton_component:{detail}"));
    }

    // Unterminated double-quoted attribute in a component opening marker.
    for c in &components {
        let marker = &doc[c.open_start..c.open_end];
        if marker_has_unterminated_quote(marker) {
            let marker_end = find_comment_end(doc.as_bytes(), c.open_start)?;
            let tag =
                component_marker_tag(doc, c.open_start, marker_end).unwrap_or("agent:unknown");
            let line = line_number_at(doc.as_bytes(), c.open_start);
            return Some(format!("malformed_attr:{tag}:line{line}"));
        }

        // Component markers are binary-owned scaffolding. They normally occupy
        // their own line; an opening tag may instead follow an ATX heading
        // (`## Queue: Main <!-- agent:run ... -->`). The parser intentionally
        // accepts a balanced marker wherever it occurs, but that made
        // `operator text<!-- /agent:queue -->` look structurally valid after a
        // stale component merge welded the closing marker onto a progressively
        // typed queue line.
        for (kind, marker_start) in [("open", c.open_start), ("close", c.close_start)] {
            let marker_end = find_comment_end(doc.as_bytes(), marker_start)?;
            let line_start = doc[..marker_start].rfind('\n').map_or(0, |pos| pos + 1);
            let line_end = doc[marker_end..]
                .find('\n')
                .map_or(doc.len(), |relative| marker_end + relative);
            let tag =
                component_marker_tag(doc, marker_start, marker_end).unwrap_or(if kind == "open" {
                    "agent:unknown"
                } else {
                    "/agent:unknown"
                });
            let prefix = &doc[line_start..marker_start];
            // `#strayclosemarker`: stray operator text before a CLOSING marker
            // is tolerated as component content (non-blocking lint:
            // [`stray_text_before_close_markers`]); one keystroke must never
            // make the whole document unwritable.
            let prefix_is_valid = prefix.trim().is_empty()
                || (kind == "open" && component_heading_prefix_matches_tag(prefix, tag))
                || (kind == "close" && stray_close_marker_prefix_is_tolerated(prefix));
            if !prefix_is_valid || !doc[marker_end..line_end].trim().is_empty() {
                let line = line_number_at(doc.as_bytes(), marker_start);
                return Some(format!(
                    "non_standalone_component_marker:{tag}:{kind}:line{line}"
                ));
            }
        }
    }

    None
}

/// Find the end of an HTML comment (`-->`), returning byte offset past `>`.
pub fn find_comment_end(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    let mut i = start;
    while i + 3 <= len {
        if &bytes[i..i + 3] == b"-->" {
            return Some(i + 3);
        }
        i += 1;
    }
    None
}

/// Strip comments from document content for diff comparison.
///
/// Removes:
/// - HTML comments `<!-- ... -->` (single and multiline) — EXCEPT agent range markers
/// - Link reference comments `[//]: # (...)`
///
/// Skips `<!--` sequences inside fenced code blocks and inline backtick spans
/// to prevent code examples containing `<!--` from being misinterpreted as
/// comment starts.
///
/// This function is the shared implementation used by both `diff::compute` (binary)
/// and external crates like `eval-runner`.
pub fn strip_comments(content: &str) -> String {
    let code_ranges = find_code_ranges(content);
    let in_code = |pos: usize| {
        code_ranges
            .iter()
            .any(|&(start, end)| pos >= start && pos < end)
    };

    let mut result = String::with_capacity(content.len());
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut pos = 0;

    while pos < len {
        // Check for link reference comment: `[//]: # (...)`
        if bytes[pos] == b'['
            && !in_code(pos)
            && is_line_start_at(bytes, pos)
            && let Some(end) = match_link_ref_comment_at(bytes, pos)
        {
            pos = end;
            continue;
        }

        // Check for HTML comment: `<!-- ... -->`
        if pos + 4 <= len
            && &bytes[pos..pos + 4] == b"<!--"
            && !in_code(pos)
            && let Some((end, inner)) = match_html_comment_at(content, pos)
        {
            if is_agent_marker(inner) {
                // Preserve agent markers — copy them through
                result.push_str(&content[pos..end]);
                pos = end;
            } else {
                // Strip the comment (and trailing newline if on its own line)
                let mut skip_to = end;
                if is_line_start_at(bytes, pos) && skip_to < len && bytes[skip_to] == b'\n' {
                    skip_to += 1;
                }
                pos = skip_to;
            }
            continue;
        }

        result.push(content[pos..].chars().next().unwrap());
        pos += content[pos..].chars().next().unwrap().len_utf8();
    }

    result
}

/// True if `pos` is at the start of a line (pos == 0 or bytes[pos-1] == '\n').
fn is_line_start_at(bytes: &[u8], pos: usize) -> bool {
    pos == 0 || bytes[pos - 1] == b'\n'
}

/// Match `[//]: # (...)` starting at `pos`. Returns byte offset past the line end.
fn match_link_ref_comment_at(bytes: &[u8], pos: usize) -> Option<usize> {
    let prefix = b"[//]: # (";
    let len = bytes.len();
    if pos + prefix.len() > len || &bytes[pos..pos + prefix.len()] != prefix {
        return None;
    }
    let mut i = pos + prefix.len();
    while i < len && bytes[i] != b')' && bytes[i] != b'\n' {
        i += 1;
    }
    if i < len && bytes[i] == b')' {
        i += 1;
        if i < len && bytes[i] == b'\n' {
            i += 1;
        }
        Some(i)
    } else {
        None
    }
}

/// Match `<!-- ... -->` starting at `pos`. Returns (end_offset, inner_text).
fn match_html_comment_at(content: &str, pos: usize) -> Option<(usize, &str)> {
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut i = pos + 4;
    while i + 3 <= len {
        if &bytes[i..i + 3] == b"-->" {
            let inner = &content[pos + 4..i];
            return Some((i + 3, inner));
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod code_range_fast_path_tests {
    use super::*;

    /// `#incrementalreconcile`: the no-code fast path and the small-text memo
    /// answer exactly what the Markdown parse does.
    #[test]
    fn fast_path_and_memo_equal_the_markdown_parse() {
        let samples = [
            "- plain row [#q-0123456789ab]",
            "- row with `code` [#q-0123456789ab]",
            "-     indented after a marker",
            ">     indented in a quote",
            "    indented line",
            "\tTabbed",
            "~~~\nfence\n~~~",
            "```\nfence",
            "text with ~~strike~~ and `a`",
            "two\n\n    code after a blank",
            "a  b   c",
            "",
        ];
        for text in samples {
            assert_eq!(
                find_code_ranges(text),
                find_code_ranges_uncached(text),
                "{text:?}"
            );
            assert_eq!(
                find_code_ranges(text),
                find_code_ranges_uncached(text),
                "{text:?}"
            );
            if !could_hold_code(text) {
                assert!(find_code_ranges_uncached(text).is_empty(), "{text:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bugs_sized_exchange_component_parse_stays_under_a_second() {
        let mut exchange = String::new();
        let paragraph = "Noted `inline code` in the tool result and left the run rows alone.\n\n";
        while exchange.len() < 1_100_000 {
            exchange.push_str("### Re: topic\n\n");
            exchange.push_str(paragraph);
        }
        let mut queue = String::new();
        for index in 0..90 {
            queue.push_str(&format!(
                "- followup shared prefix row {index:04} {}\n",
                "alpha ".repeat(40)
            ));
        }
        let doc = format!(
            "---\nagent_doc_steering_debounce_ms: 0\n---\n# Bugs\n\n\
             ## Run <!-- agent:run id=\"main\" subagents -->\n\
             {queue}<!-- /agent:run -->\n\n\
             ## Loop <!-- agent:loop interval=\"1h\" priority keep stop -->\n\
             <!-- /agent:loop -->\n\n\
             ## Exchange <!-- agent:exchange -->\n\
             {exchange}<!-- /agent:exchange -->\n"
        );
        let started = std::time::Instant::now();
        let components = parse(&doc).expect("parse");
        let elapsed = started.elapsed();
        eprintln!(
            "element parse bytes={} components={} elapsed={elapsed:?}",
            doc.len(),
            components.len()
        );
        assert!(
            elapsed.as_millis() < 1_000,
            "component parse of a bugs-sized exchange took {elapsed:?}"
        );
        assert!(components.iter().any(|component| component.name == "queue"));
        assert!(
            components
                .iter()
                .any(|component| component.name == "exchange")
        );
    }

    /// `#treestatusquery`: the queue pre-check accepts every public
    /// spelling the parser projects to `queue`, and each one does parse as one.
    #[test]
    fn may_contain_queue_component_accepts_every_run_spelling() {
        for name in ["run", "queue", "loop"] {
            let doc = format!(
                "## Run <!-- agent:{name} id=\"main\" go -->\n- do [#a]\n<!-- /agent:{name} -->\n"
            );
            assert!(may_contain_queue_component(&doc), "{name}");
            let parsed = parse(&doc).unwrap();
            assert_eq!(
                canonical_component_name(&parsed[0].name),
                QUEUE_COMPONENT,
                "{name}"
            );
        }
        assert!(!may_contain_queue_component(
            "# notes\n<!-- agent:exchange -->\n<!-- /agent:exchange -->\n"
        ));
    }

    /// `#keystrokeproportional`: a keystroke on the document-op plane checked
    /// the structure of the canonical before the delta and of the candidate
    /// after it, and the next keystroke checked that candidate again as its
    /// "before". The same 1 MB text must be checked once; a different text and
    /// any text under the memo floor are always evaluated.
    #[test]
    fn structural_corruption_reason_evaluates_each_large_text_once() {
        let mut doc = String::from("<!-- agent:exchange -->\n");
        while doc.len() < 1_000_000 {
            doc.push_str("### Re: row\n\nProse with `code` and **bold**.\n\n");
        }
        doc.push_str("<!-- /agent:exchange -->\n");
        let edited = doc.replacen("Prose with", "Prose wiith", 1);
        let broken = doc.replacen("<!-- /agent:exchange -->\n", "", 1);
        let small = "<!-- agent:exchange -->\nbody\n<!-- /agent:exchange -->\n";

        let start = structural_corruption_evaluations_on_this_thread();
        let first = structural_corruption_reason(&doc);
        assert_eq!(structural_corruption_reason(&doc), first);
        assert_eq!(
            structural_corruption_evaluations_on_this_thread() - start,
            1
        );
        assert_eq!(first, None);

        assert_eq!(structural_corruption_reason(&edited), None);
        assert_eq!(
            structural_corruption_evaluations_on_this_thread() - start,
            2
        );
        let broken_reason = structural_corruption_reason(&broken);
        assert!(
            broken_reason.is_some(),
            "an unclosed component is corruption"
        );
        assert_eq!(structural_corruption_reason(&broken), broken_reason);
        assert_eq!(
            structural_corruption_evaluations_on_this_thread() - start,
            3
        );

        structural_corruption_reason(small);
        structural_corruption_reason(small);
        assert_eq!(
            structural_corruption_evaluations_on_this_thread() - start,
            5
        );
    }

    /// `#trackedworkdropped`: the item text from the 2026-11-04 incident, an
    /// agent quoting an `fpe.md` line verbatim into a `--todo-add`.
    const QUOTED_FPE_LINE: &str =
        "Check the fpe.md run block ends with <!-- /agent:run --> before re-dispatch";

    fn todo_doc_with_item(item: &str) -> String {
        format!(
            "<!-- agent:run -->\nrun body\n<!-- /agent:run -->\n<!-- agent:todo -->\n- [ ] {item}\n<!-- /agent:todo -->\n"
        )
    }

    fn large_incremental_parse_doc(body_line: &str) -> String {
        format!(
            "<!-- agent:exchange -->\n{}\n{body_line}\n<!-- agent:salient-response -->\nanswer\n<!-- /agent:salient-response -->\n<!-- /agent:exchange -->\n\n<!-- agent:run -->\n- do [#incrementalparse]\n<!-- /agent:run -->\n",
            "unchanged history ".repeat(320),
        )
    }

    #[test]
    fn inert_component_body_edit_reuses_the_component_index() {
        let before = large_incremental_parse_doc("ordinary body line");
        let after = large_incremental_parse_doc("ordinary body line with more words");
        assert!(before.len() >= LARGE_DOCUMENT_BYTES);

        let before_components = parse_uncached(&before).unwrap();
        let after_components = parse_incremental(&before, &before_components, &after)
            .expect("structurally inert body edit");
        let full_after = parse_uncached(&after).unwrap();
        assert_eq!(after_components, full_after);
        assert_eq!(
            before_components
                .iter()
                .map(|component| component.name.as_str())
                .collect::<Vec<_>>(),
            after_components
                .iter()
                .map(|component| component.name.as_str())
                .collect::<Vec<_>>()
        );
        let delta = after.len() - before.len();
        let before_run = before_components
            .iter()
            .find(|component| component.name == "queue")
            .unwrap();
        let after_run = after_components
            .iter()
            .find(|component| component.name == "queue")
            .unwrap();
        assert_eq!(after_run.open_start, before_run.open_start + delta);
    }

    #[test]
    fn structural_component_body_edit_falls_back_to_a_full_scan() {
        let before = large_incremental_parse_doc("ordinary structural fallback line");
        let after = large_incremental_parse_doc("ordinary `structural` fallback line");
        let before_components = parse_uncached(&before).unwrap();
        assert!(
            parse_incremental(&before, &before_components, &after).is_none(),
            "syntax-bearing lines must not reuse component structure"
        );
    }

    #[test]
    fn interleaved_documents_reuse_their_own_incremental_component_index() {
        let before = large_incremental_parse_doc("interleaved document body");
        let after = large_incremental_parse_doc("interleaved document body extended");
        let other = format!(
            "different controller document prefix {}\n<!-- agent:exchange -->\nother\n<!-- /agent:exchange -->\n",
            "z".repeat(LARGE_DOCUMENT_BYTES)
        );
        let before_components = parse_uncached(&before).unwrap();
        let other_components = parse_uncached(&other).unwrap();
        let candidates = [
            (
                std::sync::Arc::<str>::from(other),
                std::sync::Arc::new(other_components),
            ),
            (
                std::sync::Arc::<str>::from(before.clone()),
                std::sync::Arc::new(before_components),
            ),
        ];
        let incremental = candidates
            .iter()
            .filter(|(prior_doc, _)| same_incremental_document_lineage(prior_doc, &after))
            .find_map(|(prior_doc, prior)| parse_incremental(prior_doc, prior, &after))
            .expect("select the matching older document lineage");
        assert_eq!(incremental, parse_uncached(&after).unwrap());
    }

    #[test]
    fn item_text_marker_breaks_components_when_inserted_verbatim() {
        // The defect itself: the verbatim insert is a structural failure.
        let doc = todo_doc_with_item(QUOTED_FPE_LINE);
        let failure = component_parse_failure(&doc).expect("verbatim marker breaks parsing");
        assert!(failure.contains("mismatched component tags"), "{failure}");
    }

    #[test]
    fn live_component_markers_in_item_text_finds_unquoted_markers_only() {
        let markers = live_component_markers_in_item_text(QUOTED_FPE_LINE);
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].text(QUOTED_FPE_LINE), "<!-- /agent:run -->");
        assert_eq!(markers[0].line, 1);

        for safe in [
            "plain text",
            "quoted `<!-- /agent:run -->` in a code span",
            "quoted \"<!-- agent:queue -->\" in a string",
            "an ordinary <!-- note --> comment",
        ] {
            assert!(
                live_component_markers_in_item_text(safe).is_empty(),
                "{safe:?} must not report a live marker"
            );
        }

        let multi = "first\n  second <!-- agent:boundary:abc --> and <!-- /agent:todo";
        let found = live_component_markers_in_item_text(multi);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].text(multi), "<!-- agent:boundary:abc -->");
        assert_eq!(found[0].line, 2);
        assert_eq!(found[1].text(multi), "<!-- /agent:todo");
    }

    #[test]
    fn quote_live_component_markers_keeps_text_and_document_structure() {
        assert_eq!(
            quote_live_component_markers_in_item_text("no markers").unwrap(),
            None
        );
        let quoted = quote_live_component_markers_in_item_text(QUOTED_FPE_LINE)
            .unwrap()
            .expect("marker quoted");
        assert_eq!(
            quoted,
            "Check the fpe.md run block ends with `<!-- /agent:run -->` before re-dispatch"
        );
        let doc = todo_doc_with_item(&quoted);
        assert_eq!(component_parse_failure(&doc), None, "{doc}");
        let components = parse(&doc).unwrap();
        assert_eq!(
            components
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec![canonical_component_name("run"), "todo"]
        );

        // A stray backtick earlier on the line must not pair with the quote.
        let stray = "see ` then <!-- /agent:run --> and <!-- agent:todo -->";
        let quoted = quote_live_component_markers_in_item_text(stray)
            .unwrap()
            .expect("markers quoted");
        assert!(
            live_component_markers_in_item_text(&quoted).is_empty(),
            "{quoted}"
        );
        assert_eq!(
            component_parse_failure(&todo_doc_with_item(&quoted)),
            None,
            "{quoted}"
        );

        // Idempotent: quoting already-quoted text is a no-op.
        assert_eq!(
            quote_live_component_markers_in_item_text(&quoted).unwrap(),
            None
        );
    }

    #[test]
    fn ensure_item_text_has_no_live_component_marker_names_item_and_marker() {
        ensure_item_text_has_no_live_component_marker("--todo-add", "fine").unwrap();
        ensure_item_text_has_no_live_component_marker(
            "--todo-add",
            "fine `<!-- /agent:run -->` quoted",
        )
        .unwrap();
        let error = ensure_item_text_has_no_live_component_marker("--todo-add", QUOTED_FPE_LINE)
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("--todo-add: item "), "{error}");
        assert!(error.contains("Check the fpe.md run block"), "{error}");
        assert!(error.contains("`<!-- /agent:run -->`"), "{error}");
        assert!(error.contains("nothing was written"), "{error}");
    }

    #[test]
    fn single_range() {
        let doc = "before\n<!-- agent:status -->\nHello\n<!-- /agent:status -->\nafter\n";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].name, "status");
        assert_eq!(ranges[0].content(doc), "Hello\n");
    }

    #[test]
    fn run_component_accepts_legacy_queue_alias_without_changing_semantic_name() {
        let canonical = "<!-- agent:run -->\ncanonical\n<!-- /agent:run -->\n";
        let legacy = "<!-- agent:queue -->\nlegacy\n<!-- /agent:queue -->\n";

        let canonical_component = parse(canonical).unwrap().remove(0);
        let legacy_component = parse(legacy).unwrap().remove(0);

        assert_eq!(canonical_component.name, "queue");
        assert_eq!(legacy_component.name, "queue");
        assert_eq!(canonical_component.content(canonical), "canonical\n");
        assert_eq!(legacy_component.content(legacy), "legacy\n");
    }

    #[test]
    fn canonical_managed_insertion_uses_predecessors_without_reordering_legacy_layouts() {
        assert_eq!(
            CANONICAL_MANAGED_COMPONENT_ORDER,
            [
                "status",
                "work",
                "worktrees",
                "recap",
                "active",
                "queue",
                "review",
                "todo",
                "backlog",
                "icebox",
                "notes",
                "done",
                "exchange",
            ]
        );
        let legacy = concat!(
            "<!-- agent:status -->\n<!-- /agent:status -->\n",
            "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n",
            "<!-- agent:run -->\n<!-- /agent:run -->\n",
            "<!-- agent:backlog -->\n<!-- /agent:backlog -->\n",
        );
        let components = parse(legacy).unwrap();
        let todo_offset = canonical_managed_component_insertion_offset(legacy, &components, "todo");
        assert_eq!(
            todo_offset,
            components
                .iter()
                .find(|component| component.name == "queue")
                .unwrap()
                .close_end
        );
        assert!(todo_offset > legacy.find("<!-- /agent:exchange -->").unwrap());
        assert_eq!(canonical_managed_component_rank("pending"), Some(8));
        assert_eq!(canonical_managed_component_rank("run"), Some(5));
        assert_eq!(canonical_managed_component_rank("work"), Some(1));
        assert_eq!(canonical_managed_component_rank("worktrees"), Some(2));
        assert_eq!(canonical_managed_component_rank("open-items"), Some(4));
        assert_eq!(canonical_managed_component_rank("active"), Some(4));
        assert_eq!(canonical_managed_component_rank("recap"), Some(3));
    }

    #[test]
    fn matching_heading_may_share_the_opening_tag_line() {
        let doc = concat!(
            "## Run <!-- agent:run priority subagents -->\n",
            "- ship it\n",
            "<!-- /agent:run -->\n\n",
            "## Backlog <!-- agent:backlog priority -->\n",
            "- [ ] [#next] next\n",
            "<!-- /agent:backlog -->\n",
        );

        let components = parse(doc).expect("heading-collocated opening tags must parse");
        assert_eq!(components.len(), 2);
        assert_eq!(components[0].name, QUEUE_COMPONENT);
        assert_eq!(components[0].content(doc), "- ship it\n");
        assert_eq!(structural_corruption_reason(doc), None);
        assert!(
            structural_marker_occurrences(doc)
                .iter()
                .all(|occurrence| occurrence.line_anchored),
            "matching heading anchors are structural markers"
        );
    }

    /// Any-heading prefix: the live 2026-10-26 line. Any ATX heading text may
    /// prefix an opening tag, for every component kind; the editor's
    /// template-structure guard refused this exact line 363 times as
    /// `non_standalone_component_marker:agent:run:open:line836`.
    #[test]
    fn any_heading_may_share_the_opening_tag_line() {
        let doc = concat!(
            "## Queue: Main <!-- agent:run id=\"main\" subagents preset=\"#spec-test-build-install-commit-push\" priority go -->\n",
            "- ship it\n",
            "<!-- /agent:run -->\n\n",
            "# Later <!-- agent:backlog priority -->\n",
            "- [ ] [#next] next\n",
            "<!-- /agent:backlog -->\n\n",
            "###### `notes` and \"quotes\" <!-- agent:notes -->\n",
            "scratch\n",
            "<!-- /agent:notes -->\n",
        );

        let components = parse(doc).expect("heading-prefixed opening tags must parse");
        assert_eq!(
            components
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec![QUEUE_COMPONENT, "backlog", "notes"]
        );
        assert_eq!(components[0].content(doc), "- ship it\n");
        assert_eq!(
            components[0].attrs.get("id").map(String::as_str),
            Some("main")
        );
        assert_eq!(
            &doc[..components[0].open_start],
            "## Queue: Main ",
            "the heading text is outside the component"
        );
        assert_eq!(structural_corruption_reason(doc), None);
        assert!(
            structural_marker_occurrences(doc)
                .iter()
                .all(|occurrence| occurrence.line_anchored),
            "any heading anchors an opening marker"
        );
    }

    #[test]
    fn heading_prefix_predicate_is_strict() {
        for (prefix, tag) in [
            ("## Queue: Main ", "agent:run"),
            ("## ", "agent:run"),
            ("   ###\tRun ", "agent:loop"),
            ("# a `code` span ", "agent:status"),
            ("# a \"closed\" quote ", "agent:status"),
            // A lone backtick opens no code span in a single-line heading, so
            // the element parser sees the marker too.
            ("## an `unpaired backtick ", "agent:run"),
        ] {
            assert!(
                component_heading_prefix_matches_tag(prefix, tag),
                "{prefix:?} {tag}"
            );
        }
        for (prefix, tag) in [
            ("## Queue: Main ", "/agent:run"),
            ("## Queue: Main ", "agent:/run"),
            ("## Queue: Main ", "agent:"),
            ("Queue: Main ", "agent:run"),
            ("- ## Queue ", "agent:run"),
            ("##Queue ", "agent:run"),
            ("####### Queue ", "agent:run"),
            ("    ## Queue ", "agent:run"),
            ("\t## Queue ", "agent:run"),
            ("## a <!-- note --> ", "agent:run"),
            ("## a --> ", "agent:run"),
            ("## an \"open quote ", "agent:run"),
        ] {
            assert!(
                !component_heading_prefix_matches_tag(prefix, tag),
                "{prefix:?} {tag}"
            );
        }
    }

    /// Strictness survives the wider rule: a closing tag after a heading, text
    /// before a marker that is not a heading, and text after a heading-prefixed
    /// opener all fail closed with the exact tag and line.
    #[test]
    fn non_heading_and_close_marker_refusals_name_the_exact_tag_and_line() {
        let mut doc = "filler\n".repeat(184);
        doc.push_str("Work <!-- agent:run priority subagents -->\n");
        doc.push_str("- ship it\n<!-- /agent:run -->\n");
        // Put another component heading at line 229: the diagnostic must not
        // borrow that later line or the internal canonical name `queue`.
        doc.push_str(&"filler\n".repeat(41));
        doc.push_str("## Backlog <!-- agent:backlog -->\n<!-- /agent:backlog -->\n");
        assert_eq!(
            structural_corruption_reason(&doc).as_deref(),
            Some("non_standalone_component_marker:agent:run:open:line185")
        );

        let close_after_heading = concat!(
            "<!-- agent:run id=\"main\" -->\n",
            "- ship it\n",
            "## Queue: Main <!-- /agent:run -->\n",
        );
        assert!(parse(close_after_heading).is_ok());
        assert_eq!(
            structural_corruption_reason(close_after_heading).as_deref(),
            Some("non_standalone_component_marker:/agent:run:close:line3")
        );

        let trailing = "## Queue: Main <!-- agent:run --> go\n- a\n<!-- /agent:run -->\n";
        assert_eq!(
            structural_corruption_reason(trailing).as_deref(),
            Some("non_standalone_component_marker:agent:run:open:line1")
        );
    }

    /// A fenced copy of a heading-prefixed opener is content: it neither opens
    /// a component nor trips the structural gate.
    #[test]
    fn fenced_heading_prefixed_opener_is_content() {
        let doc = concat!(
            "<!-- agent:notes -->\n",
            "```markdown\n",
            "## Queue: Main <!-- agent:run id=\"main\" -->\n",
            "## Queue: Main <!-- /agent:run -->\n",
            "```\n",
            "<!-- /agent:notes -->\n",
        );
        let components = parse(doc).expect("fenced markers are content");
        assert_eq!(
            components
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["notes"]
        );
        assert_eq!(structural_corruption_reason(doc), None);
        assert!(structural_marker_occurrences(doc).len() == 2);
    }

    #[test]
    fn run_component_alias_pair_must_use_one_spelling() {
        let mixed = "<!-- agent:run -->\nwork\n<!-- /agent:queue -->\n";
        let error = parse(mixed).unwrap_err().to_string();
        assert!(error.contains("mismatched component"), "{error}");
    }

    #[test]
    fn loop_component_projects_to_repeating_queue_semantics() {
        let doc = "<!-- agent:loop interval=5m -->\n- poll\n<!-- /agent:loop -->\n";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].name, QUEUE_COMPONENT);
        assert_eq!(ranges[0].attrs.get("loop"), Some(&String::new()));
        assert_eq!(ranges[0].attrs.get("keep"), Some(&String::new()));
        assert_eq!(
            ranges[0].attrs.get("interval").map(String::as_str),
            Some("5m")
        );
        assert_eq!(ranges[0].content(doc), "- poll\n");
        assert_eq!(
            &doc[ranges[0].open_start..ranges[0].open_end],
            "<!-- agent:loop interval=5m -->\n"
        );
    }

    #[test]
    fn loop_component_preserves_explicit_finite_pass_limit() {
        let doc = "<!-- agent:loop loop=3 -->\n- poll\n<!-- /agent:loop -->\n";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges[0].name, QUEUE_COMPONENT);
        assert_eq!(ranges[0].attrs.get("loop").map(String::as_str), Some("3"));
    }

    #[test]
    fn run_loop_compatibility_spelling_projects_to_repeating_queue_semantics() {
        let doc = "<!-- agent:run loop interval=5m -->\n- poll\n<!-- /agent:run -->\n";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges[0].name, QUEUE_COMPONENT);
        assert_eq!(ranges[0].attrs.get("loop"), Some(&String::new()));
        assert_eq!(ranges[0].content(doc), "- poll\n");
    }

    #[test]
    fn nested_ranges() {
        let doc = "\
<!-- agent:outer -->
<!-- agent:inner -->
content
<!-- /agent:inner -->
<!-- /agent:outer -->
";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 2);
        // Sorted by open_start — outer first
        assert_eq!(ranges[0].name, "outer");
        assert_eq!(ranges[1].name, "inner");
        assert_eq!(ranges[1].content(doc), "content\n");
    }

    #[test]
    fn siblings() {
        let doc = "\
<!-- agent:a -->
alpha
<!-- /agent:a -->
<!-- agent:b -->
beta
<!-- /agent:b -->
";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[0].name, "a");
        assert_eq!(ranges[0].content(doc), "alpha\n");
        assert_eq!(ranges[1].name, "b");
        assert_eq!(ranges[1].content(doc), "beta\n");
    }

    #[test]
    fn no_ranges() {
        let doc = "# Just a document\n\nWith no range templates.\n";
        let ranges = parse(doc).unwrap();
        assert!(ranges.is_empty());
    }

    #[test]
    fn unmatched_open_error() {
        let doc = "<!-- agent:orphan -->\nContent\n";
        let err = parse(doc).unwrap_err();
        assert_eq!(
            err.to_string(),
            "unclosed component: the component has no close `/agent:orphan` (opening marker at line 1)"
        );
    }

    #[test]
    fn unclosed_run_names_the_missing_close_and_not_a_bare_opener() {
        let open = "<!-- agent:run id=\"contracts-prs\" subagents priority go -->\n- row\n";
        let message = parse(open).unwrap_err().to_string();
        assert_eq!(
            message,
            "unclosed component: the component has no close `/agent:run` (opening marker at line 1)"
        );
        // A later `<!-- agent:run -->` is another opener. It is not the close
        // the section is missing, so the document stays unclosed.
        let slashless = format!("{open}<!-- agent:run -->\n");
        let slashless_message = parse(&slashless).unwrap_err().to_string();
        assert_eq!(
            slashless_message,
            "unclosed component: the component has no close `/agent:run` (opening marker at line 3)"
        );
        let closed = format!("{open}<!-- /agent:run -->\n");
        assert!(
            parse(&closed).is_ok(),
            "only the slashed close ends the run"
        );
    }

    #[test]
    fn unmatched_close_error() {
        let doc = "Content\n<!-- /agent:orphan -->\n";
        let err = parse(doc).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("tag '/agent:orphan'"), "{message}");
        assert!(message.contains("line 2"), "{message}");
        assert!(
            message.contains("without matching opening tag"),
            "{message}"
        );
        assert_eq!(unmatched_component_close_name(&err), Some("orphan"));
    }

    #[test]
    fn mismatched_names_error() {
        let doc = "<!-- agent:foo -->\n<!-- /agent:bar -->\n";
        let err = parse(doc).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("opened 'agent:foo'"), "{message}");
        assert!(message.contains("closed '/agent:bar'"), "{message}");
        assert!(message.contains("line 1") && message.contains("line 2"));
    }

    #[test]
    fn invalid_name() {
        let doc = "<!-- agent:-bad -->\n<!-- /agent:-bad -->\n";
        let err = parse(doc).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("tag 'agent:-bad'"), "{message}");
        assert!(message.contains("line 1"), "{message}");
    }

    #[test]
    fn name_validation() {
        assert!(is_valid_name("status"));
        assert!(is_valid_name("my-section"));
        assert!(is_valid_name("a1"));
        assert!(is_valid_name("A"));
        assert!(!is_valid_name(""));
        assert!(!is_valid_name("-bad"));
        assert!(!is_valid_name("has space"));
        assert!(!is_valid_name("has_underscore"));
    }

    #[test]
    fn content_extraction() {
        let doc = "<!-- agent:x -->\nfoo\nbar\n<!-- /agent:x -->\n";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges[0].content(doc), "foo\nbar\n");
    }

    #[test]
    fn replace_roundtrip() {
        let doc = "before\n<!-- agent:s -->\nold\n<!-- /agent:s -->\nafter\n";
        let ranges = parse(doc).unwrap();
        let new_doc = ranges[0].replace_content(doc, "new\n");
        assert_eq!(
            new_doc,
            "before\n<!-- agent:s -->\nnew\n<!-- /agent:s -->\nafter\n"
        );
        // Re-parse should work
        let ranges2 = parse(&new_doc).unwrap();
        assert_eq!(ranges2.len(), 1);
        assert_eq!(ranges2[0].content(&new_doc), "new\n");
    }

    #[test]
    fn is_agent_marker_yes() {
        assert!(is_agent_marker(" agent:status "));
        assert!(is_agent_marker("/agent:status"));
        assert!(is_agent_marker("agent:my-thing"));
        assert!(is_agent_marker(" /agent:A1 "));
    }

    #[test]
    fn is_agent_marker_no() {
        assert!(!is_agent_marker("just a comment"));
        assert!(!is_agent_marker("agent:"));
        assert!(!is_agent_marker("/agent:"));
        assert!(!is_agent_marker("agent:-bad"));
        assert!(!is_agent_marker("some agent:fake stuff"));
    }

    #[test]
    fn regular_comments_ignored() {
        let doc = "<!-- just a comment -->\n<!-- agent:x -->\ndata\n<!-- /agent:x -->\n";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].name, "x");
    }

    #[test]
    fn regular_comments_with_multibyte_preview_boundary_ignored() {
        let doc = "\
<!-- 123456789012345678❯ ordinary comment -->
<!-- agent:x -->
data
<!-- /agent:x -->
";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].name, "x");
    }

    #[test]
    fn multiline_comment_ignored() {
        let doc = "\
<!--
multi
line
comment
-->
<!-- agent:s -->
content
<!-- /agent:s -->
";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].name, "s");
    }

    #[test]
    fn empty_content() {
        let doc = "<!-- agent:empty --><!-- /agent:empty -->\n";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].content(doc), "");
    }

    #[test]
    fn markers_in_fenced_code_block_ignored() {
        let doc = "\
<!-- agent:real -->
content
<!-- /agent:real -->
```markdown
<!-- agent:fake -->
this is just an example
<!-- /agent:fake -->
```
";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].name, "real");
    }

    #[test]
    fn markers_in_inline_code_ignored() {
        let doc = "\
Use `<!-- agent:example -->` markers for components.
<!-- agent:real -->
content
<!-- /agent:real -->
";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].name, "real");
    }

    #[test]
    fn markers_in_tilde_fence_ignored() {
        let doc = "\
<!-- agent:x -->
data
<!-- /agent:x -->
~~~
<!-- agent:y -->
example
<!-- /agent:y -->
~~~
";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].name, "x");
    }

    #[test]
    fn markers_in_indented_fenced_code_block_ignored() {
        // CommonMark allows up to 3 spaces before fence opener
        let doc = "\
<!-- agent:exchange -->
Content here.
<!-- /agent:exchange -->

  ```markdown
  <!-- agent:fake -->
  demo without closing tag
  ```
";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].name, "exchange");
    }

    #[test]
    fn indented_fence_inside_component_ignored() {
        // Indented code block inside a component should not cause mismatched errors
        let doc = "\
<!-- agent:exchange -->
Here's how to set up:

   ```markdown
   <!-- agent:status -->
   Your status here
   ```

Done explaining.
<!-- /agent:exchange -->
";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].name, "exchange");
    }

    #[test]
    fn deeply_indented_fence_ignored() {
        // Tabs and many spaces should still be detected as a fence
        let doc = "\
<!-- agent:x -->
ok
<!-- /agent:x -->
      ```
      <!-- agent:y -->
      inside fence
      ```
";
        let ranges = parse(doc).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].name, "x");
    }

    #[test]
    fn indented_fence_code_ranges_detected() {
        let doc = "before\n  ```\n  code\n  ```\nafter\n";
        let ranges = find_code_ranges(doc);
        assert_eq!(ranges.len(), 1);
        assert!(doc[ranges[0].0..ranges[0].1].contains("code"));
    }

    #[test]
    fn code_ranges_detected() {
        let doc = "before\n```\ncode\n```\nafter `inline` end\n";
        let ranges = find_code_ranges(doc);
        assert_eq!(ranges.len(), 2);
        // Fenced block
        assert!(doc[ranges[0].0..ranges[0].1].contains("code"));
        // Inline span
        assert!(doc[ranges[1].0..ranges[1].1].contains("inline"));
    }

    #[test]
    fn markdown_literal_ranges_cover_code_and_raw_html_nodes() {
        let cases = [
            "```md\n- [ ] [#fenced] example\n```\n",
            "  ~~~md\n  - [ ] [#nested] example\n  ~~~\n",
            "    - [ ] [#indented] example\n",
            "<!--\n- [ ] [#commented] example\n-->\n",
            "<pre>\n- [ ] [#html] example\n</pre>\n",
        ];

        for doc in cases {
            let needle = doc.find("- [ ]").expect("fixture has checklist text");
            assert!(
                find_markdown_literal_ranges(doc)
                    .iter()
                    .any(|(start, end)| needle >= *start && needle < *end),
                "Markdown AST did not classify checklist example as literal: {doc:?}"
            );
        }
    }

    #[test]
    fn code_ranges_double_backtick() {
        // CommonMark: `` `<!--` `` is a code span containing `<!--`
        let doc = "text `` `<!--` `` more\n";
        let ranges = find_code_ranges(doc);
        assert_eq!(ranges.len(), 1);
        let span = &doc[ranges[0].0..ranges[0].1];
        assert!(
            span.contains("<!--"),
            "double-backtick span should contain <!--: {:?}",
            span
        );
    }

    #[test]
    fn code_ranges_double_backtick_does_not_match_single() {
        // `` should not match a single ` close
        let doc = "text `` foo ` bar `` end\n";
        let ranges = find_code_ranges(doc);
        assert_eq!(ranges.len(), 1);
        let span = &doc[ranges[0].0..ranges[0].1];
        assert_eq!(span, "`` foo ` bar ``");
    }

    #[test]
    fn double_backtick_comment_before_agent_marker() {
        // Regression: `` `<!--` `` followed by agent marker should not confuse the parser
        let doc = "\
<!-- agent:exchange -->\n\
text `` `<!--` `` description\n\
new content here\n\
<!-- /agent:exchange -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "exchange");
        assert!(components[0].content(doc).contains("new content here"));
    }

    #[test]
    fn quoted_agent_marker_in_prose_is_not_parsed() {
        // #0kjc: a marker quoted by name in prose is content, not a real marker.
        // Without quote-masking the dangling `<!-- agent:queue -->` inside the
        // quotes would open an unmatched component and error the whole parse.
        let doc = "\
<!-- agent:exchange -->\n\
Operator note: \"<!-- agent:queue -->\" attributes were dropped on compaction.\n\
new content here\n\
<!-- /agent:exchange -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "exchange");
        assert!(components[0].content(doc).contains("new content here"));
        assert!(
            components[0]
                .content(doc)
                .contains("attributes were dropped")
        );
    }

    #[test]
    fn quoted_id_token_in_prose_is_content() {
        // #0kjc: a `#id`-looking token in a quoted span is prose, never a tag.
        let doc = "\
<!-- agent:exchange -->\n\
The operator asked to clear \"#advance-review\" but no such line exists.\n\
<!-- /agent:exchange -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert!(components[0].content(doc).contains("#advance-review"));
    }

    #[test]
    fn fenced_agent_marker_in_prose_is_not_parsed() {
        // Regression guard: code-fence masking (pre-#0kjc) must keep working — a
        // marker inside a fenced block stays content.
        let doc = "\
<!-- agent:exchange -->\n\
```\n\
<!-- agent:queue -->\n\
```\n\
new content here\n\
<!-- /agent:exchange -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "exchange");
        assert!(components[0].content(doc).contains("new content here"));
    }

    #[test]
    fn real_marker_with_quoted_preset_attr_still_parses() {
        // #0kjc safety: a real marker carrying a double-quoted attribute value
        // must NOT be masked — its `<!--` precedes the quotes, so its start byte
        // is never inside a quoted span.
        let doc = "\
<!-- agent:queue preset=\"#spec-test-build-install-commit-push\" priority go -->\n\
- :pushpin: do [#thing]\n\
<!-- /agent:queue -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "queue");
        // The marker is NOT masked (proving the safety property); the attr
        // parser stores the raw quoted value, same as before this change.
        assert!(
            components[0]
                .attrs
                .get("preset")
                .is_some_and(|v| v.contains("#spec-test-build-install-commit-push")),
            "preset attr should survive quote-masking, got {:?}",
            components[0].attrs.get("preset")
        );
    }

    #[test]
    fn escaped_component_block_count_counts_the_escaped_raw_template_form() {
        let one =
            "### Re: x\n\n&lt;!-- agent:exchange --&gt;\nbody\n&lt;!-- /agent:exchange --&gt;\n";
        assert_eq!(escaped_component_block_count(one), 1);

        let two = concat!(
            "&lt;!-- agent:status --&gt;\nok\n&lt;!-- /agent:status --&gt;\n\n",
            "&lt;!-- agent:exchange --&gt;\nbody\n&lt;!-- /agent:exchange --&gt;\n",
        );
        assert_eq!(escaped_component_block_count(two), 2);

        let nested = concat!(
            "&lt;!-- agent:exchange --&gt;\n",
            "  &lt;!-- agent:queue --&gt;\n  &lt;!-- /agent:queue --&gt;\n",
            "&lt;!-- /agent:exchange --&gt;\n",
        );
        assert_eq!(escaped_component_block_count(nested), 2);

        let attributed_heading = concat!(
            "## Run &lt;!-- agent:run id=\"main\" subagents --&gt;\r\n",
            "- item\r\n",
            "&lt;!-- /agent:run --&gt;\r\n",
        );
        assert_eq!(escaped_component_block_count(attributed_heading), 1);
    }

    #[test]
    fn escaped_component_block_count_treats_quoted_prose_as_prose() {
        for prose in [
            // Mid-sentence, which is how the sanitizer leaves a bare mention.
            "Quoted &lt;!-- agent:exchange --&gt; opens and &lt;!-- /agent:exchange --&gt; closes.\n",
            // One marker pair per list item.
            "- &lt;!-- agent:exchange --&gt;\n- &lt;!-- /agent:exchange --&gt;\n",
            // Blockquoted evidence.
            "> &lt;!-- agent:exchange --&gt;\n> body\n> &lt;!-- /agent:exchange --&gt;\n",
            // Inline code and double-quoted spans.
            "`&lt;!-- agent:exchange --&gt;`\n`&lt;!-- /agent:exchange --&gt;`\n",
            "\"&lt;!-- agent:exchange --&gt;\"\n\"&lt;!-- /agent:exchange --&gt;\"\n",
            // Fenced code.
            "```\n&lt;!-- agent:exchange --&gt;\nbody\n&lt;!-- /agent:exchange --&gt;\n```\n",
            // Trailing prose on the marker line.
            "&lt;!-- agent:exchange --&gt; is the opener\n&lt;!-- /agent:exchange --&gt; closes\n",
            // Two markers sharing one line.
            "&lt;!-- agent:exchange --&gt; &lt;!-- /agent:exchange --&gt;\n",
            // A lone marker is an example, not a block.
            "&lt;!-- agent:exchange --&gt;\n",
            "&lt;!-- /agent:exchange --&gt;\n&lt;!-- agent:exchange --&gt;\n",
            // Mismatched names do not pair.
            "&lt;!-- agent:exchange --&gt;\n&lt;!-- /agent:queue --&gt;\n",
            // Not a component marker at all.
            "&lt;!-- agent: --&gt;\n&lt;!-- /agent: --&gt;\n",
            "&lt;!-- patch:exchange --&gt;\n&lt;!-- /patch:exchange --&gt;\n",
            "&lt;!-- agent:boundary:abc123 --&gt;\n&lt;!-- /agent:boundary:abc123 --&gt;\n",
            // An unescaped marker is structure, not the escaped form.
            "<!-- agent:exchange -->\n<!-- /agent:exchange -->\n",
        ] {
            assert_eq!(escaped_component_block_count(prose), 0, "{prose}");
        }
    }

    #[test]
    fn find_quoted_ranges_is_same_line_and_fail_safe() {
        // Balanced same-line span is masked; a span never crosses a newline.
        let doc = "a \"bc\" d\n\"ef\n";
        let ranges = find_quoted_ranges(doc);
        // First line: `"bc"` (bytes 2..6). Second line: unterminated `"ef`
        // masks to end-of-line only (not into the next line).
        assert_eq!(ranges.len(), 2);
        assert_eq!(&doc[ranges[0].0..ranges[0].1], "\"bc\"");
        assert_eq!(&doc[ranges[1].0..ranges[1].1], "\"ef");
    }

    // --- Inline attribute tests ---

    #[test]
    fn parse_component_with_mode_attr() {
        let doc = "<!-- agent:exchange mode=append -->\nContent\n<!-- /agent:exchange -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "exchange");
        assert_eq!(
            components[0].attrs.get("mode").map(|s| s.as_str()),
            Some("append")
        );
        assert_eq!(components[0].content(doc), "Content\n");
    }

    #[test]
    fn parse_component_with_multiple_attrs() {
        let doc = "<!-- agent:log mode=prepend timestamp=true -->\nData\n<!-- /agent:log -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "log");
        assert_eq!(
            components[0].attrs.get("mode").map(|s| s.as_str()),
            Some("prepend")
        );
        assert_eq!(
            components[0].attrs.get("timestamp").map(|s| s.as_str()),
            Some("true")
        );
    }

    #[test]
    fn parse_component_no_attrs_backward_compat() {
        let doc = "<!-- agent:status -->\nOK\n<!-- /agent:status -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "status");
        assert!(components[0].attrs.is_empty());
    }

    #[test]
    fn is_agent_marker_with_attrs() {
        assert!(is_agent_marker(" agent:exchange mode=append "));
        assert!(is_agent_marker("agent:status mode=replace"));
        assert!(is_agent_marker("agent:log mode=prepend timestamp=true"));
    }

    #[test]
    fn bounded_preview_clamps_to_char_boundary_inside_multibyte() {
        // Regression (`#utf8p`): the parser peeks up to 20 bytes past a `<!--`
        // to decide whether it is an agent marker. When that window ended inside
        // a multibyte glyph such as `❯` (3 bytes), the old raw
        // `&doc[peek_start..peek_start + 20]` slice panicked with
        // "byte index N is not a char boundary", which aborted the cdylib and
        // crashed the host editor (SIGABRT on the `agent-doc-crdt-*` thread).
        // `bounded_preview` must clamp the upper bound back to a char boundary.
        let doc = format!("<!--{}❯ trailing", "x".repeat(18));
        // peek_start = 4; peek_start + 20 = 24 lands on the 3rd byte of `❯`
        // (which occupies bytes 22..25), so a raw slice would panic here.
        let preview = bounded_preview(&doc, 4, 20);
        assert!(doc.is_char_boundary(4 + preview.len()));
        assert_eq!(preview, "x".repeat(18)); // stops just before `❯`
    }

    #[test]
    fn parse_does_not_panic_on_prompt_glyph_adjacent_to_agent_marker() {
        // Mirrors the live reitrades.md shape: `❯` prompt lines sitting directly
        // against agent component / boundary markers. Parsing must stay panic-free
        // and still recover the real `exchange` component.
        let doc = "<!-- agent:exchange -->\n❯ tighten this up — simpler — lower rates\n<!-- agent:boundary:0d861cfa -->\n❯ His platform is in Rust & Vue.\n<!-- /agent:exchange -->\n";
        let components = parse(doc).expect("prompt glyphs near markers must not panic");
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "exchange");
    }

    #[test]
    fn parse_ignores_component_markers_in_explicit_blockquotes() {
        let doc = concat!(
            "<!-- agent:exchange -->\n",
            "> worker found a malformed component:\n",
            "> <!-- agent:run -->\n",
            "> - queued work\n",
            "> <!-- agent:run -->\n",
            "> and expected this close:\n",
            "> <!-- /agent:run -->\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n",
            "- finish integration\n",
            "<!-- /agent:queue -->\n",
        );
        let components = parse(doc).expect("quoted component evidence must stay inert");
        assert_eq!(
            components
                .iter()
                .map(|component| component.name.as_str())
                .collect::<Vec<_>>(),
            vec!["exchange", "queue"]
        );
        assert!(components[0].content(doc).contains("> <!-- /agent:run -->"));
    }

    #[test]
    fn parse_skips_boundary_close_artifact_as_non_component() {
        let doc = "<!-- agent:exchange -->\nanswer\n<!-- /agent:boundary:a37c9696 -->\n<!-- /agent:exchange -->\n";
        let components = parse(doc).expect("boundary close artifact must not be a component");
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "exchange");
        assert!(
            components[0]
                .content(doc)
                .contains("<!-- /agent:boundary:a37c9696 -->")
        );
    }

    #[test]
    fn boundary_close_artifact_is_not_an_ordinary_comment_range() {
        let doc = concat!(
            "<!-- agent:exchange -->\n",
            "answer\n",
            "<!-- /agent:boundary:a37c9696 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        assert!(
            find_non_agent_html_comment_ranges(doc).is_empty(),
            "boundary close artifacts are transient agent comments, not ordinary comments"
        );
    }

    #[test]
    fn closing_tag_unchanged_with_attrs() {
        // Closing tags never have attributes
        let doc = "<!-- agent:status mode=replace -->\n- [x] Done\n<!-- /agent:status -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        let new_doc = components[0].replace_content(doc, "- [ ] Todo\n");
        assert!(new_doc.contains("<!-- agent:status mode=replace -->"));
        assert!(new_doc.contains("<!-- /agent:status -->"));
        assert!(new_doc.contains("- [ ] Todo"));
    }

    #[test]
    fn parse_component_with_patch_attr() {
        let doc = "<!-- agent:exchange patch=append -->\nContent\n<!-- /agent:exchange -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "exchange");
        assert_eq!(components[0].patch_mode(), Some("append"));
        assert_eq!(components[0].content(doc), "Content\n");
    }

    #[test]
    fn patch_attr_takes_precedence_over_mode() {
        let doc = "<!-- agent:exchange patch=replace mode=append -->\nContent\n<!-- /agent:exchange -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components[0].patch_mode(), Some("replace"));
    }

    #[test]
    fn mode_attr_backward_compat() {
        let doc = "<!-- agent:exchange mode=append -->\nContent\n<!-- /agent:exchange -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components[0].patch_mode(), Some("append"));
    }

    #[test]
    fn no_patch_or_mode_attr() {
        let doc = "<!-- agent:exchange -->\nContent\n<!-- /agent:exchange -->\n";
        let components = parse(doc).unwrap();
        assert_eq!(components[0].patch_mode(), None);
    }

    // --- Inline backtick code span exclusion tests ---

    #[test]
    fn single_backtick_component_tag_ignored() {
        // A component tag wrapped in single backticks should not be parsed
        let doc = "\
Use `<!-- agent:pending -->` to mark pending sections.
<!-- agent:real -->
content
<!-- /agent:real -->
";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "real");
    }

    #[test]
    fn double_backtick_component_tag_ignored() {
        // A component tag wrapped in double backticks should not be parsed
        let doc = "\
Use ``<!-- agent:pending -->`` to mark pending sections.
<!-- agent:real -->
content
<!-- /agent:real -->
";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "real");
    }

    #[test]
    fn component_tags_not_in_backticks_still_work() {
        // Tags outside of any backticks are parsed normally
        let doc = "\
<!-- agent:a -->
alpha
<!-- /agent:a -->
<!-- agent:b patch=append -->
beta
<!-- /agent:b -->
";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 2);
        assert_eq!(components[0].name, "a");
        assert_eq!(components[1].name, "b");
        assert_eq!(components[1].patch_mode(), Some("append"));
    }

    #[test]
    fn mixed_backtick_and_real_tags() {
        // Some tags in backticks (ignored), some not (parsed)
        let doc = "\
Here is an example: `<!-- agent:fake -->` and ``<!-- /agent:fake -->``.
<!-- agent:real -->
real content
<!-- /agent:real -->
Another example: `<!-- agent:also-fake patch=replace -->` is just documentation.
";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "real");
        assert_eq!(components[0].content(doc), "real content\n");
    }

    #[test]
    fn inline_code_mid_line_with_surrounding_text_ignored() {
        // Edge case: component tag inside inline code span on a line with other content
        // before and after — must not be parsed as a real component marker.
        let doc = "\
Wrap markers like `<!-- agent:status -->` in backticks to show them literally.
<!-- agent:real -->
actual content
<!-- /agent:real -->
";
        let components = parse(doc).unwrap();
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].name, "real");
        assert_eq!(components[0].content(doc), "actual content\n");
    }

    #[test]
    fn parse_attrs_unit() {
        let attrs = parse_attrs("mode=append");
        assert_eq!(attrs.get("mode").map(|s| s.as_str()), Some("append"));

        let attrs = parse_attrs("mode=replace timestamp=true");
        assert_eq!(attrs.len(), 2);

        let attrs = parse_attrs("");
        assert!(attrs.is_empty());

        // Bare tokens (no =) are parsed as boolean flags with empty string values
        let attrs = parse_attrs("mode=append broken novalue=");
        assert_eq!(attrs.len(), 2);
        assert_eq!(attrs.get("mode").map(|s| s.as_str()), Some("append"));
        assert_eq!(attrs.get("broken").map(|s| s.as_str()), Some(""));

        // auto flag (used by agent:queue)
        let attrs = parse_attrs("auto");
        assert_eq!(attrs.len(), 1);
        assert!(attrs.contains_key("auto"));
    }

    #[test]
    fn parse_attrs_strips_surrounding_quotes() {
        // The regression this exists for: a compact wrote
        // `agent:done archive="tasks/software/lazily.done.md"`, the value kept its
        // quotes, and the `.done.md` suffix check could never match — so every
        // preflight and session-check on that document hard-failed with
        // "must point to a .done.md file" until the quotes were hand-stripped.
        let attrs = parse_attrs(r#"archive="tasks/software/lazily.done.md""#);
        assert_eq!(
            attrs.get("archive").map(|s| s.as_str()),
            Some("tasks/software/lazily.done.md"),
            "a double-quoted value must parse without its quotes"
        );

        // Single quotes too.
        let attrs = parse_attrs("archive='tasks/x.done.md'");
        assert_eq!(
            attrs.get("archive").map(|s| s.as_str()),
            Some("tasks/x.done.md")
        );

        // The unquoted form every other session document uses keeps working.
        let attrs = parse_attrs("archive=tasks/x.done.md");
        assert_eq!(
            attrs.get("archive").map(|s| s.as_str()),
            Some("tasks/x.done.md")
        );

        // Both forms must agree — that they did not is the whole defect.
        assert_eq!(
            parse_attrs(r#"archive="tasks/x.done.md""#).get("archive"),
            parse_attrs("archive=tasks/x.done.md").get("archive"),
            "quoted and unquoted spellings must parse to the same value"
        );
    }

    #[test]
    fn parse_attrs_quoted_value_may_contain_spaces() {
        // Quoting exists so a value can hold spaces; whitespace splitting alone
        // would have truncated this to `two`.
        let attrs = parse_attrs(r#"preset="two words" mode=append"#);
        assert_eq!(attrs.get("preset").map(|s| s.as_str()), Some("two words"));
        assert_eq!(attrs.get("mode").map(|s| s.as_str()), Some("append"));
        assert_eq!(attrs.len(), 2);
    }

    #[test]
    fn parse_attrs_quotes_do_not_disturb_neighbours() {
        // A quoted value must not swallow the attributes after it. This is the
        // real marker from the document that broke.
        let attrs = parse_attrs(r##"preset="#spec-test-commit-push" priority go"##);
        assert_eq!(
            attrs.get("preset").map(|s| s.as_str()),
            Some("#spec-test-commit-push")
        );
        assert_eq!(attrs.get("priority").map(|s| s.as_str()), Some(""));
        assert_eq!(attrs.get("go").map(|s| s.as_str()), Some(""));
        assert_eq!(attrs.len(), 3);
    }

    #[test]
    fn parse_attrs_canonicalizes_hash_prefixed_id_references() {
        // `#hashidattr`: the fpe.md marker that hard-refused preflight. The
        // operator spells ids `#id` everywhere else, so `id="#fpe-prs"` names
        // the same id as `fpe-prs` for every reader of the parsed attrs.
        let attrs = parse_attrs(r##"id="#fpe-prs" subagents priority go"##);
        assert_eq!(attrs.get("id").map(String::as_str), Some("fpe-prs"));
        assert_eq!(
            parse_attrs(r##"id="#fpe-prs""##).get("id"),
            parse_attrs("id=fpe-prs").get("id")
        );
        assert_eq!(
            parse_attrs("id=#main").get("id").map(String::as_str),
            Some("main")
        );
        // Each `after` item and a backlog's `queue=` target are id references too.
        assert_eq!(
            parse_attrs("after=#build,test,#lint")
                .get("after")
                .map(String::as_str),
            Some("build,test,lint")
        );
        assert_eq!(
            parse_attrs("queue=#main").get("queue").map(String::as_str),
            Some("main")
        );
        // Exactly one `#` is dropped, and never the whole value: these stay
        // invalid so the queue graph still refuses them.
        assert_eq!(
            parse_attrs("id=##x").get("id").map(String::as_str),
            Some("#x")
        );
        assert_eq!(parse_attrs("id=#").get("id").map(String::as_str), Some("#"));
        // Non-id attributes keep their `#` (preset names are `#`-addressed).
        assert_eq!(
            parse_attrs(r##"preset="#pr""##)
                .get("preset")
                .map(String::as_str),
            Some("#pr")
        );
        assert!(has_hash_prefixed_id_reference("#fpe-prs"));
        assert!(has_hash_prefixed_id_reference("a,#b"));
        assert!(!has_hash_prefixed_id_reference("fpe-prs"));
        assert!(!has_hash_prefixed_id_reference("#"));
    }

    #[test]
    fn parse_attrs_unterminated_quote_is_tolerated() {
        // Failing closed on a stray quote would make one typo unparse an entire
        // marker — the same class of outage this fix removes. Take the rest of the
        // input as the value instead.
        let attrs = parse_attrs(r#"archive="tasks/x.done.md"#);
        assert_eq!(
            attrs.get("archive").map(|s| s.as_str()),
            Some("tasks/x.done.md")
        );
    }

    #[test]
    fn append_with_boundary_skips_code_block() {
        // Boundary marker inside a code block should be ignored;
        // the real marker outside should be used.
        let boundary_id = "real-uuid";
        let doc = format!(
            "<!-- agent:exchange patch=append -->\n\
             user prompt\n\
             ```\n\
             <!-- agent:boundary:{boundary_id} -->\n\
             ```\n\
             more user text\n\
             <!-- agent:boundary:{boundary_id} -->\n\
             <!-- /agent:exchange -->\n"
        );
        let components = parse(&doc).unwrap();
        let comp = &components[0];
        let result =
            comp.append_with_boundary(&doc, "### Re: Response\n\nContent here.", boundary_id);

        // Response should replace the REAL marker (outside code block),
        // not the one inside the code block.
        assert!(result.contains("### Re: Response"));
        assert!(result.contains("more user text"));
        // The code block example should be preserved
        assert!(result.contains(&format!("<!-- agent:boundary:{boundary_id} -->\n```")));
        // The real marker should be consumed (replaced by response)
        assert!(!result.contains(&format!(
            "more user text\n<!-- agent:boundary:{boundary_id} -->\n<!-- /agent:exchange -->"
        )));
    }

    #[test]
    fn append_with_boundary_no_code_block() {
        // Normal case: boundary marker not in a code block
        let boundary_id = "simple-uuid";
        let doc = format!(
            "<!-- agent:exchange patch=append -->\n\
             user prompt\n\
             <!-- agent:boundary:{boundary_id} -->\n\
             <!-- /agent:exchange -->\n"
        );
        let components = parse(&doc).unwrap();
        let comp = &components[0];
        let result = comp.append_with_boundary(&doc, "### Re: Answer\n\nDone.", boundary_id);

        assert!(result.contains("### Re: Answer"));
        assert!(result.contains("user prompt"));

        // `#boundarystableid`: the marker MOVES to the new end of the component,
        // it is not re-minted. The id is a stable position marker, not a
        // per-response event — re-minting made the live projection and the
        // committed blob disagree by exactly this line, permanently.
        assert_eq!(
            result.matches("<!-- agent:boundary:").count(),
            1,
            "exactly one boundary must survive an append:\n{result}"
        );
        assert!(
            result.contains(&format!("<!-- agent:boundary:{boundary_id} -->")),
            "the boundary id must be carried forward, not re-minted:\n{result}"
        );

        // ...and it must be carried forward to the END, after the appended
        // response — not left at its original position above it.
        let boundary_at = result
            .find(&format!("<!-- agent:boundary:{boundary_id} -->"))
            .expect("boundary present");
        let response_at = result.find("### Re: Answer").expect("response present");
        assert!(
            response_at < boundary_at,
            "the boundary must move to the end of the component:\n{result}"
        );
    }

    /// `#boundarystableid`: repeated appends must keep ONE stable id. The
    /// re-minting this replaced is what produced 162 distinct boundary ids across
    /// one document's snapshots, guaranteeing live/committed divergence.
    #[test]
    fn repeated_appends_keep_one_stable_boundary_id() {
        let boundary_id = "stable01";
        let mut doc = format!(
            "<!-- agent:exchange patch=append -->\n\
             user prompt\n\
             <!-- agent:boundary:{boundary_id} -->\n\
             <!-- /agent:exchange -->\n"
        );
        for turn in 0..3 {
            let components = parse(&doc).unwrap();
            let comp = components
                .iter()
                .find(|c| c.name == "exchange")
                .expect("exchange component");
            doc = comp.append_with_boundary(
                &doc,
                &format!("### Re: Turn {turn}\n\nBody {turn}."),
                boundary_id,
            );
        }
        assert_eq!(
            doc.matches("<!-- agent:boundary:").count(),
            1,
            "boundaries must never accumulate across turns:\n{doc}"
        );
        assert!(
            doc.contains(&format!("<!-- agent:boundary:{boundary_id} -->")),
            "the id must be identical after three appends:\n{doc}"
        );
        for turn in 0..3 {
            assert!(
                doc.contains(&format!("### Re: Turn {turn}")),
                "turn {turn} must survive:\n{doc}"
            );
        }
    }

    #[test]
    fn append_with_boundary_skips_already_present_content() {
        let boundary_id = "simple-uuid";
        let doc = format!(
            "<!-- agent:exchange patch=append -->\n\
             ### Re: Duplicate — gpt-5 (HEAD)\n\
             \n\
             Already applied.\n\
             <!-- agent:boundary:old-id -->\n\
             <!-- agent:boundary:{boundary_id} -->\n\
             <!-- /agent:exchange -->\n"
        );
        let components = parse(&doc).unwrap();
        let comp = &components[0];
        let result = comp.append_with_boundary(
            &doc,
            "### Re: Duplicate — gpt-5\n\nAlready applied.\n",
            boundary_id,
        );

        assert_eq!(result, doc);
    }

    #[test]
    fn append_with_caret_skips_already_present_content() {
        let doc = "<!-- agent:exchange patch=append -->\n\
                   User prompt.\n\
                   ### Re: Duplicate — gpt-5\n\
                   \n\
                   Already applied.\n\
                   <!-- /agent:exchange -->\n";
        let components = parse(doc).unwrap();
        let comp = &components[0];
        let result =
            comp.append_with_caret(doc, "### Re: Duplicate — gpt-5\n\nAlready applied.\n", None);

        assert_eq!(result, doc);
    }

    // --- strip_comments tests (moved from diff.rs) ---

    #[test]
    fn strip_comments_removes_html_comment() {
        let result = strip_comments("before\n<!-- a comment -->\nafter\n");
        assert_eq!(result, "before\nafter\n");
    }

    #[test]
    fn non_agent_html_comment_ranges_cover_multiline_body() {
        let doc = concat!(
            "before\n",
            "<!--\n",
            "do #hidden. spec-test-build-install-commit-push\n",
            "-->\n",
            "<!-- agent:exchange -->\n",
            "<!-- /agent:exchange -->\n"
        );

        let ranges = find_non_agent_html_comment_ranges(doc);
        assert_eq!(ranges.len(), 1);
        let hidden = doc.find("do #hidden").unwrap();
        assert!(
            ranges
                .iter()
                .any(|&(start, end)| hidden >= start && hidden < end),
            "ordinary comment body should be inside a non-agent comment range"
        );
        assert!(
            ranges
                .iter()
                .all(|&(start, end)| !doc[start..end].contains("agent:exchange")),
            "agent component markers must not be treated as ordinary comments"
        );
    }

    #[test]
    fn non_agent_html_comment_ranges_cover_unterminated_tail() {
        let doc = concat!(
            "before\n",
            "<!--\n",
            "do #hidden. spec-test-build-install-commit-push\n",
            "still typing\n"
        );

        let ranges = find_non_agent_html_comment_ranges(doc);
        assert_eq!(ranges.len(), 1);
        let (start, end) = ranges[0];
        assert_eq!(
            &doc[start..end],
            "<!--\ndo #hidden. spec-test-build-install-commit-push\nstill typing\n"
        );
        assert_eq!(end, doc.len());
    }

    #[test]
    fn strip_comments_preserves_agent_markers() {
        let input = "text\n<!-- agent:status -->\ncontent\n<!-- /agent:status -->\n";
        let result = strip_comments(input);
        assert!(result.contains("<!-- agent:status -->"));
        assert!(result.contains("<!-- /agent:status -->"));
    }

    #[test]
    fn strip_comments_removes_link_ref() {
        let result = strip_comments("[//]: # (hidden note)\nvisible\n");
        assert_eq!(result, "visible\n");
    }

    #[test]
    fn html_comment_in_content_does_not_eat_close_marker() {
        let doc = "\
<!-- agent:pending -->
- [ ] [#abc] Rule: first line (not starting with ### or ❯ or <!-- ) gets prefix
<!-- /agent:pending -->
";
        let comps = parse(doc).unwrap();
        assert_eq!(comps.len(), 1);
        assert_eq!(comps[0].name, "pending");
        assert!(comps[0].content(doc).contains("<!-- )"));
    }

    #[test]
    fn nested_html_comment_like_text_in_exchange() {
        let doc = "\
<!-- agent:exchange -->
User typed <!-- some note --> in the text.
<!-- /agent:exchange -->
";
        let comps = parse(doc).unwrap();
        assert_eq!(comps.len(), 1);
        assert_eq!(comps[0].name, "exchange");
    }

    #[test]
    fn pending_item_with_literal_html_comment_opener() {
        // Regression: a pending item containing `<!-- ` (literal HTML comment start)
        // must not consume the `<!-- /agent:pending -->` close marker.
        let doc = "\
<!-- agent:pending -->
- [ ] [#r7hw] Component parser: non-agent `<!-- ` in content ate close markers
- [ ] [#xyz] Another item
<!-- /agent:pending -->
";
        let comps = parse(doc).unwrap();
        assert_eq!(comps.len(), 1);
        assert_eq!(comps[0].name, "pending");
        let content = comps[0].content(doc);
        assert!(content.contains("#r7hw"));
        assert!(content.contains("#xyz"));
    }

    #[test]
    fn multiple_non_agent_html_comments_in_pending() {
        // Multiple `<!-- ... -->` fragments that are NOT agent markers.
        let doc = "\
<!-- agent:pending -->
- [ ] [#a] Fix rule: skip lines starting with <!-- or -->
- [ ] [#b] Handle <!-- partial comment
- [ ] [#c] Normal item
<!-- /agent:pending -->
";
        let comps = parse(doc).unwrap();
        assert_eq!(comps.len(), 1);
        assert_eq!(comps[0].name, "pending");
        let content = comps[0].content(doc);
        assert!(content.contains("#a"));
        assert!(content.contains("#b"));
        assert!(content.contains("#c"));
    }

    #[test]
    fn exchange_and_pending_both_with_html_comments_in_content() {
        // Both components contain non-agent HTML comments — parser must handle
        // siblings correctly without eating across component boundaries.
        let doc = "\
<!-- agent:exchange -->
The rule checks for <!-- prefix before deciding.
### Re: topic — opus
Fix applied to skip non-agent <!-- sequences.
<!-- /agent:exchange -->

<!-- agent:pending -->
- [ ] [#cfdy] Verify <!-- in pending items
<!-- /agent:pending -->
";
        let comps = parse(doc).unwrap();
        assert_eq!(comps.len(), 2);
        assert_eq!(comps[0].name, "exchange");
        assert_eq!(comps[1].name, "pending");
        assert!(comps[0].content(doc).contains("<!-- prefix"));
        assert!(comps[1].content(doc).contains("#cfdy"));
    }

    #[test]
    fn is_backlog_component_accepts_both_names() {
        assert!(is_backlog_component("backlog"));
        assert!(is_backlog_component("pending"));
        assert!(!is_backlog_component("exchange"));
        assert!(!is_backlog_component("status"));
        assert!(!is_backlog_component("pending-done"));
        assert!(!is_backlog_component("backlog-done"));
        assert!(!is_backlog_component("done"));
    }

    #[test]
    fn is_backlog_done_component_accepts_only_canonical_done() {
        assert!(is_backlog_done_component("done"));
        assert!(!is_backlog_done_component("backlog-done"));
        assert!(!is_backlog_done_component("pending-done"));
        assert!(!is_backlog_done_component("backlog"));
        assert!(!is_backlog_done_component("pending"));
        assert!(!is_backlog_done_component("icebox"));
    }

    #[test]
    fn is_review_component_accepts_name() {
        assert!(is_review_component("review"));
        assert!(!is_review_component("backlog"));
        assert!(!is_review_component("icebox"));
    }

    #[test]
    fn is_icebox_component_accepts_name() {
        assert!(is_icebox_component("icebox"));
        assert!(!is_icebox_component("backlog"));
        assert!(!is_icebox_component("exchange"));
        assert!(!is_icebox_component("icebox-archive"));
    }

    #[test]
    fn tracked_work_component_includes_review() {
        assert!(is_tracked_work_component("backlog"));
        assert!(is_tracked_work_component("pending"));
        assert!(is_tracked_work_component("review"));
        assert!(is_tracked_work_component("icebox"));
        assert!(!is_tracked_work_component("done"));
    }

    #[test]
    fn icebox_component_parsed() {
        let doc = "\
<!-- agent:icebox -->
- Parked idea
<!-- /agent:icebox -->
";
        let comps = parse(doc).unwrap();
        assert_eq!(comps.len(), 1);
        assert_eq!(comps[0].name, "icebox");
        assert!(is_icebox_component(&comps[0].name));
        assert!(comps[0].content(doc).contains("Parked idea"));
    }

    #[test]
    fn backlog_component_parsed_from_new_marker() {
        let doc = "\
<!-- agent:backlog -->
- [ ] [#abc] First item
<!-- /agent:backlog -->
";
        let comps = parse(doc).unwrap();
        assert_eq!(comps.len(), 1);
        assert_eq!(comps[0].name, "backlog");
        assert!(is_backlog_component(&comps[0].name));
        assert!(comps[0].content(doc).contains("#abc"));
    }

    #[test]
    fn legacy_pending_marker_still_parsed() {
        let doc = "\
<!-- agent:pending -->
- [ ] [#xyz] Legacy item
<!-- /agent:pending -->
";
        let comps = parse(doc).unwrap();
        assert_eq!(comps.len(), 1);
        assert_eq!(comps[0].name, "pending");
        assert!(is_backlog_component(&comps[0].name));
    }

    /// `#bkqattrcli`: the attribute the whole item is about.
    #[test]
    fn set_open_marker_attr_adds_a_bare_queue_flag() {
        assert_eq!(
            set_open_marker_attr("<!-- agent:backlog -->\n", "queue", None).unwrap(),
            "<!-- agent:backlog queue -->\n"
        );
    }

    #[test]
    fn set_open_marker_attr_preserves_existing_attrs_and_order() {
        assert_eq!(
            set_open_marker_attr("<!-- agent:queue priority go -->", "preset", Some("#spec"))
                .unwrap(),
            "<!-- agent:queue priority go preset=#spec -->"
        );
    }

    #[test]
    fn set_open_marker_attr_replaces_a_key_in_place() {
        // Replacing rather than appending keeps operator-visible attribute order
        // stable across repeated edits.
        assert_eq!(
            set_open_marker_attr(
                "<!-- agent:backlog queue=append priority -->",
                "queue",
                Some("sync")
            )
            .unwrap(),
            "<!-- agent:backlog queue=sync priority -->"
        );
    }

    #[test]
    fn set_open_marker_attr_round_trips_a_value_with_spaces() {
        let marker =
            set_open_marker_attr("<!-- agent:done -->", "archive", Some("tasks/a b.done.md"))
                .unwrap();
        assert_eq!(marker, "<!-- agent:done archive=\"tasks/a b.done.md\" -->");
        let attrs = parse_attrs("archive=\"tasks/a b.done.md\"");
        assert_eq!(
            attrs.get("archive").map(String::as_str),
            Some("tasks/a b.done.md"),
            "a rendered value must parse back to itself"
        );
    }

    #[test]
    fn unset_open_marker_attr_drops_only_the_named_key() {
        assert_eq!(
            unset_open_marker_attr("<!-- agent:backlog queue priority -->\n", "queue").unwrap(),
            "<!-- agent:backlog priority -->\n"
        );
        assert_eq!(
            unset_open_marker_attr("<!-- agent:backlog queue -->", "queue").unwrap(),
            "<!-- agent:backlog -->"
        );
    }

    #[test]
    fn unset_open_marker_attr_is_a_no_op_for_an_absent_key() {
        assert_eq!(
            unset_open_marker_attr("<!-- agent:backlog priority -->", "queue").unwrap(),
            "<!-- agent:backlog priority -->"
        );
    }

    #[test]
    fn marker_attr_edits_refuse_input_they_cannot_round_trip() {
        // A closing marker has no attribute span, and a key or value carrying `=`,
        // whitespace, a quote, or a comment terminator would not parse back.
        assert_eq!(
            set_open_marker_attr("<!-- /agent:backlog -->", "queue", None),
            Err(MarkerAttrError::NotAnOpeningMarker)
        );
        assert_eq!(
            set_open_marker_attr("- [ ] not a marker", "queue", None),
            Err(MarkerAttrError::NotAnOpeningMarker)
        );
        assert!(matches!(
            set_open_marker_attr("<!-- agent:backlog -->", "que ue", None),
            Err(MarkerAttrError::InvalidAttrKey { .. })
        ));
        assert!(matches!(
            set_open_marker_attr("<!-- agent:backlog -->", "queue=x", None),
            Err(MarkerAttrError::InvalidAttrKey { .. })
        ));
        assert!(matches!(
            set_open_marker_attr("<!-- agent:backlog -->", "queue", Some("a\"b")),
            Err(MarkerAttrError::InvalidAttrValue { .. })
        ));
        assert!(matches!(
            set_open_marker_attr("<!-- agent:backlog -->", "queue", Some("a-->b")),
            Err(MarkerAttrError::InvalidAttrValue { .. })
        ));
    }

    #[test]
    fn a_set_attr_marker_parses_back_through_the_document_parser() {
        // The end-to-end contract: the rewritten marker has to make the component
        // parser report the attribute, not just look right.
        let doc = "<!-- agent:backlog -->\n- [ ] [#a1] item\n<!-- /agent:backlog -->\n";
        let comp = parse(doc)
            .unwrap()
            .into_iter()
            .find(|c| is_backlog_component(&c.name))
            .unwrap();
        let marker =
            set_open_marker_attr(&doc[comp.open_start..comp.open_end], "queue", None).unwrap();
        let updated = format!("{}{}", marker, &doc[comp.open_end..]);
        let reparsed = parse(&updated)
            .unwrap()
            .into_iter()
            .find(|c| is_backlog_component(&c.name))
            .unwrap();
        assert!(
            reparsed.attrs.contains_key("queue"),
            "the parser must see the attribute the edit added: {updated}"
        );
        assert_eq!(
            &updated[reparsed.open_end..reparsed.close_start],
            "- [ ] [#a1] item\n",
            "a marker-span edit must not disturb the body"
        );
    }

    #[test]
    fn strip_backlog_patch_attr_removes_patch_replace() {
        let doc = "<!-- agent:backlog patch=replace -->\n- item\n<!-- /agent:backlog -->\n";
        let result = strip_backlog_patch_attr(doc);
        assert_eq!(
            result,
            "<!-- agent:backlog -->\n- item\n<!-- /agent:backlog -->\n"
        );
    }

    #[test]
    fn strip_backlog_patch_attr_removes_pending_patch_replace() {
        let doc = "<!-- agent:pending patch=replace -->\n- item\n<!-- /agent:pending -->\n";
        let result = strip_backlog_patch_attr(doc);
        assert_eq!(
            result,
            "<!-- agent:pending -->\n- item\n<!-- /agent:pending -->\n"
        );
    }

    #[test]
    fn strip_backlog_patch_attr_removes_mode_replace() {
        let doc = "<!-- agent:backlog mode=replace -->\n- item\n<!-- /agent:backlog -->\n";
        let result = strip_backlog_patch_attr(doc);
        assert_eq!(
            result,
            "<!-- agent:backlog -->\n- item\n<!-- /agent:backlog -->\n"
        );
    }

    #[test]
    fn strip_backlog_patch_attr_preserves_other_attrs() {
        let doc =
            "<!-- agent:backlog patch=replace max_lines=50 -->\n- item\n<!-- /agent:backlog -->\n";
        let result = strip_backlog_patch_attr(doc);
        assert_eq!(
            result,
            "<!-- agent:backlog max_lines=50 -->\n- item\n<!-- /agent:backlog -->\n"
        );
    }

    #[test]
    fn strip_backlog_patch_attr_noop_for_exchange() {
        let doc = "<!-- agent:exchange patch=append -->\ncontent\n<!-- /agent:exchange -->\n";
        let result = strip_backlog_patch_attr(doc);
        assert_eq!(result, doc);
    }

    #[test]
    fn strip_backlog_patch_attr_noop_when_no_attr() {
        let doc = "<!-- agent:backlog -->\n- item\n<!-- /agent:backlog -->\n";
        let result = strip_backlog_patch_attr(doc);
        assert_eq!(result, doc);
    }

    #[test]
    fn converge_queue_auto_strips_auto() {
        let doc = "<!-- agent:queue auto -->\n- do [#x]\n<!-- /agent:queue -->\n";
        let result = converge_queue_auto(doc, false).expect("tag changed");
        assert_eq!(
            result,
            "<!-- agent:queue -->\n- do [#x]\n<!-- /agent:queue -->\n"
        );
    }

    #[test]
    fn converge_queue_auto_adds_auto() {
        let doc = "<!-- agent:queue -->\n- do [#x]\n<!-- /agent:queue -->\n";
        let result = converge_queue_auto(doc, true).expect("tag changed");
        assert_eq!(
            result,
            "<!-- agent:queue auto -->\n- do [#x]\n<!-- /agent:queue -->\n"
        );
    }

    #[test]
    fn converge_queue_auto_preserves_other_attrs() {
        let doc = "<!-- agent:queue auto patch=append -->\n- do [#x]\n<!-- /agent:queue -->\n";
        let result = converge_queue_auto(doc, false).expect("tag changed");
        assert_eq!(
            result,
            "<!-- agent:queue patch=append -->\n- do [#x]\n<!-- /agent:queue -->\n"
        );
    }

    #[test]
    fn converge_queue_auto_normalizes_boolean_attrs_without_corrupting_preset() {
        let doc = concat!(
            "<!-- agent:queue auto=true priority=true keep=true pause=true preset=\"#spec-test-build-install-commit-push\"=true go=true -->\n",
            "- do [#x]\n",
            "<!-- /agent:queue -->\n",
        );
        let result = converge_queue_auto(doc, false).expect("tag normalized");
        assert_eq!(
            result,
            concat!(
                "<!-- agent:queue priority keep pause preset=\"#spec-test-build-install-commit-push\" go -->\n",
                "- do [#x]\n",
                "<!-- /agent:queue -->\n",
            )
        );
    }

    /// `presets=` is the same attribute as `preset=`, including the malformed
    /// `=true` suffix a queue-tag rewrite strips off boolean flags.
    #[test]
    fn converge_queue_auto_normalizes_presets_alias_true_suffix() {
        let doc = concat!(
            "<!-- agent:run presets=\"#spec\"=true go=true -->\n",
            "- do [#x]\n",
            "<!-- /agent:run -->\n",
        );
        let result = converge_queue_auto(doc, false).expect("tag normalized");
        assert_eq!(
            result,
            concat!(
                "<!-- agent:run presets=\"#spec\" go -->\n",
                "- do [#x]\n",
                "<!-- /agent:run -->\n",
            )
        );
    }

    /// GH #227: toggling `auto` rewrites the queue tag; the operator's explicit
    /// `preset=""` ("no preset") survives unchanged, and the parser reads it as
    /// no preset.
    #[test]
    fn converge_queue_auto_preserves_explicit_empty_preset() {
        let doc =
            "<!-- agent:queue subagents preset=\"\" priority -->\n- a\n<!-- /agent:queue -->\n";
        let converged = converge_queue_auto(doc, true).unwrap();
        assert_eq!(
            converged,
            "<!-- agent:queue auto subagents preset=\"\" priority -->\n- a\n<!-- /agent:queue -->\n"
        );
        assert_eq!(converge_queue_auto(&converged, false).unwrap(), doc);
        let components = parse(doc).unwrap();
        assert_eq!(components[0].attrs.get("preset"), None);
    }

    #[test]
    fn converge_queue_auto_noop_when_already_matching() {
        let active = "<!-- agent:queue auto -->\n- do [#x]\n<!-- /agent:queue -->\n";
        assert_eq!(converge_queue_auto(active, true), None);
        let inactive = "<!-- agent:queue -->\n- do [#x]\n<!-- /agent:queue -->\n";
        assert_eq!(converge_queue_auto(inactive, false), None);
    }

    #[test]
    fn converge_queue_auto_none_without_queue_component() {
        let doc = "<!-- agent:exchange -->\nhi\n<!-- /agent:exchange -->\n";
        assert_eq!(converge_queue_auto(doc, false), None);
    }

    // #prompt-duplicated-while-typing: dedup must be agnostic to the `❯ ` user-prompt
    // prefix, since a synthesized exchange patch and the live buffer can differ only
    // by it. Otherwise the prompt re-appends and duplicates while typing.
    #[test]
    fn append_patch_already_present_ignores_user_prompt_prefix() {
        assert!(
            append_patch_already_present("expand the section", "❯ expand the section"),
            "bare buffer vs prefixed patch must dedup"
        );
        assert!(
            append_patch_already_present("❯ expand the section", "expand the section"),
            "prefixed buffer vs bare patch must dedup"
        );
        assert!(
            append_patch_already_present("❯ expand the section", "❯ expand the section"),
            "both prefixed must dedup"
        );
    }

    #[test]
    fn append_patch_distinct_prompts_not_deduped() {
        assert!(
            !append_patch_already_present("❯ expand the section", "❯ summarize the section"),
            "genuinely distinct prompts must not be treated as duplicates"
        );
    }

    // #prompt-duplicated-while-typing (L1 structural buffer-snapshot race),
    // captured live in tasks/resume.md 2026-05-29: the synthesized patch held a
    // half-typed snapshot ("- [#s93y]: Add to") while the live buffer had been
    // typed further ("- [#s93y]: Add to resume"). The two regions are identical
    // except that one line; the old `contains` check broke at the divergence and
    // re-appended the entire tail. Dedup must recognize the snapshot relationship.
    #[test]
    fn append_patch_dedupes_midblock_typing_snapshot() {
        let live = concat!(
            "- [#yfg1]: I dropped the real-time asset-generation. Kept the investor demos.\n",
            "- [#bndq]: confirmed\n",
            "- do [#s75b]\n",
            "- do [#vapk]\n",
            "- [#s93y]: Add to resume\n",
            "- [#ca8w]\n",
            "Add SampleOrders and sample portal to the resume if not already added.",
        );
        let snapshot = concat!(
            "- [#yfg1]: I dropped the real-time asset-generation. Kept the investor demos.\n",
            "- [#bndq]: confirmed\n",
            "- do [#s75b]\n",
            "- do [#vapk]\n",
            "- [#s93y]: Add to\n",
            "- [#ca8w]\n",
            "Add SampleOrders and sample portal to the resume if not already added.",
        );
        assert!(
            append_patch_already_present(live, snapshot),
            "earlier keystroke snapshot must dedup against the live, further-typed region"
        );
    }

    #[test]
    fn append_patch_typing_snapshot_does_not_collapse_distinct_lines() {
        // A genuinely distinct prompt block (not a prefix snapshot) must still
        // append — the divergent line is not a prefix of the live line.
        let live = "- do task one\n- and the second thing\n- finally";
        let distinct = "- do task one\n- and a different thing\n- finally";
        assert!(
            !append_patch_already_present(live, distinct),
            "a mid-line replacement (not a prefix) is a distinct edit, not a snapshot"
        );
    }

    #[test]
    fn append_with_boundary_does_not_duplicate_typing_snapshot() {
        // The boundary stays high in the exchange; the live region below it has
        // been typed past the synthesized patch's snapshot. Appending the stale
        // snapshot must be a full no-op (document unchanged), not a duplication.
        let doc = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — opus-4-8\n\n",
            "Answer.\n",
            "<!-- agent:boundary:70bccf9b -->\n",
            "- [#yfg1]: ok\n",
            "- [#s93y]: Add to resume\n",
            "- [#ca8w]\n",
            "Add SampleOrders and sample portal to the resume if not already added.\n",
            "<!-- /agent:exchange -->\n",
        );
        let components = parse(doc).unwrap();
        let exchange = components.iter().find(|c| c.name == "exchange").unwrap();
        let snapshot = concat!(
            "- [#yfg1]: ok\n",
            "- [#s93y]: Add to\n",
            "- [#ca8w]\n",
            "Add SampleOrders and sample portal to the resume if not already added.",
        );
        let result = exchange.append_with_boundary(doc, snapshot, "70bccf9b");
        assert_eq!(
            result, doc,
            "stale typing-snapshot append must be a no-op:\n{result}"
        );
        assert_eq!(
            result.matches("<!-- /agent:exchange -->").count(),
            1,
            "exchange close marker must not duplicate:\n{result}"
        );
    }

    #[test]
    fn append_with_caret_does_not_duplicate_prefixed_prompt() {
        // The live buffer already holds the bare typed prompt after the boundary; a
        // synthesized exchange patch carries the same prompt with the `❯ ` prefix.
        // Appending must be a no-op (single copy), not a duplicate.
        let doc = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — opus-4-8\n\n",
            "Answer.\n",
            "<!-- agent:boundary:abc12345 -->\n",
            "expand the Confidential AI Startup section\n",
            "<!-- /agent:exchange -->\n",
        );
        let components = parse(doc).unwrap();
        let exchange = components.iter().find(|c| c.name == "exchange").unwrap();
        let result =
            exchange.append_with_caret(doc, "❯ expand the Confidential AI Startup section", None);
        assert_eq!(
            result
                .matches("expand the Confidential AI Startup section")
                .count(),
            1,
            "prefixed synthesized patch must not duplicate the already-typed prompt:\n{result}"
        );
    }

    // --- GH 90: marker prose inside backticks is not structure ---

    /// Contexts in which pulldown-cmark does NOT parse inline code, so the
    /// AST alone left a backtick-quoted marker exposed to the marker parser.
    const GH90_EXPOSING_CONTEXTS: &[&str] = &[
        "<details>\n",
        "<div>\n",
        "<br>\n",
        "<!-- note\nstill open\n",
        "see `unclosed\n",
    ];
    const GH90_PROSE_LINE: &str =
        "`i<!-- /agent:queue -->`. Fixed: marker restored, zero stray characters left.\n";

    #[test]
    fn gh90_backticked_marker_is_prose_in_every_block_context() {
        for context in GH90_EXPOSING_CONTEXTS {
            for doc in [
                format!(
                    "<!-- agent:exchange -->\n### Re: fix\n\n{context}{GH90_PROSE_LINE}<!-- /agent:exchange -->\n<!-- agent:queue -->\n- next\n<!-- /agent:queue -->\n"
                ),
                format!(
                    "<!-- agent:queue -->\n- next\n{context}{GH90_PROSE_LINE}<!-- /agent:queue -->\n"
                ),
            ] {
                assert_eq!(
                    structural_corruption_reason(&doc),
                    None,
                    "a marker inside same-line backticks is prose, context {context:?}:\n{doc}"
                );
                let components = parse(&doc).expect("prose marker must not unbalance the parse");
                assert!(
                    components
                        .iter()
                        .all(|c| doc[c.close_start..].starts_with("<!-- /agent:")
                            && doc[..c.close_start].ends_with('\n')),
                    "only the real, standalone close markers may be parsed: {doc}"
                );
                assert!(
                    structural_marker_occurrences(&doc)
                        .iter()
                        .all(|occurrence| occurrence.line_anchored),
                    "the quoted marker must not be reported as structure: {doc}"
                );
            }
        }
    }

    #[test]
    fn gh90_unquoted_welded_marker_is_still_structure() {
        // The backtick exemption must NOT turn a real marker into prose: an
        // errant keystroke welded onto a real close marker, no code span
        // anywhere. Since `#strayclosemarker` the stray text before a CLOSER is
        // tolerated as content (a non-blocking lint), but the marker is still
        // the component's structural close, never prose.
        let doc = "<!-- agent:queue -->\n- next\ni<!-- /agent:queue -->\n";
        assert_eq!(structural_corruption_reason(doc), None);
        let components = parse(doc).expect("welded closer still closes the component");
        assert_eq!(components[0].content(doc), "- next\ni");
        assert_eq!(
            stray_text_before_close_markers(doc),
            vec![StrayCloseMarkerText {
                line: 3,
                tag: "/agent:queue".to_string(),
                text: "i".to_string(),
            }]
        );
        // A backtick pair on an EARLIER line does not reach across the newline.
        let doc = "<!-- agent:queue -->\n- `a` and `b`\ni<!-- /agent:queue -->\n";
        assert_eq!(structural_corruption_reason(doc), None);
        assert_eq!(
            stray_text_before_close_markers(doc).len(),
            1,
            "a backtick span never masks a marker on another line"
        );
        // A welded OPENER still fails closed.
        let doc = "<!-- agent:notes -->\nx\n<!-- /agent:notes -->\ni<!-- agent:queue -->\n- next\n<!-- /agent:queue -->\n";
        assert!(
            structural_corruption_reason(doc).is_some_and(
                |reason| reason.starts_with("non_standalone_component_marker:agent:queue:open")
            ),
            "a welded opener is still refused"
        );
    }

    #[test]
    fn gh90_line_local_code_spans_pair_equal_runs_on_one_line() {
        let doc = "a `x` b ``y ` z`` c `open\nnext` d\n";
        let spans: Vec<&str> = find_line_local_code_spans(doc)
            .into_iter()
            .map(|(start, end)| &doc[start..end])
            .collect();
        assert_eq!(spans, vec!["`x`", "``y ` z``"]);
    }

    #[test]
    fn gh90_structural_marker_occurrences_classify_anchoring() {
        let text = "<!-- agent:queue -->\nsee `<!-- /agent:queue -->` and \"<!-- agent:x -->\"\ntext <!-- /agent:queue -->\n<!-- agent:boundary:abc -->\n```\n<!-- agent:y -->\n```\n";
        let found = structural_marker_occurrences(text);
        assert_eq!(
            found
                .iter()
                .map(|occurrence| (occurrence.line, occurrence.line_anchored))
                .collect::<Vec<_>>(),
            vec![(1, true), (3, false)],
        );
    }

    // --- #inlinecodemarker: marker-shaped prose quoted in a response ---

    /// The exact line a coordinator response wrote into the operator's
    /// session document (2026-10-12): an opening `agent:queue` marker quoted
    /// inside an inline code span inside bold text, in the exchange ABOVE the
    /// document's real `agent:queue`.
    const INLINE_CODE_QUEUE_PROSE_LINE: &str = "- **`<!-- agent:queue disable-auto-clear ... -->`** turns it off, and preflight reports the setting.\n";

    fn inline_code_marker_session_doc(prose: &str) -> String {
        format!(
            "<!-- agent:status -->\nok\n<!-- /agent:status -->\n\
<!-- agent:exchange -->\n### Re: auto-clear default\n\n\
> **Chat prompt (#chatprompt):** auto-clear should on by default and disabled with a queue element attribute. disable-auto-clear perhaps?\n\n\
Agreed:\n- **On by default for an active queue.**\n{prose}\
- **The instructions get corrected to match.**\n\
<!-- /agent:exchange -->\n\
<!-- agent:queue subagents preset=\"#spec-test-build-install-commit-push\" priority go -->\n\
- do [#bgclearpolicy]\n\
<!-- /agent:queue -->\n"
        )
    }

    fn assert_only_real_queue(doc: &str) {
        assert_eq!(structural_corruption_reason(doc), None, "{doc}");
        let components = parse(doc).expect("quoted marker prose must not unbalance the parse");
        let queues: Vec<&Component> = components.iter().filter(|c| c.name == "queue").collect();
        assert_eq!(queues.len(), 1, "exactly the real queue parses: {doc}");
        assert_eq!(
            queues[0].attrs.get("preset").map(String::as_str),
            Some("#spec-test-build-install-commit-push"),
            "the parsed queue is the real one, not the quoted `disable-auto-clear` prose"
        );
        assert!(!queues[0].attrs.contains_key("disable-auto-clear"));
        assert_eq!(queues[0].content(doc), "- do [#bgclearpolicy]\n");
        assert!(
            structural_marker_occurrences(doc)
                .iter()
                .all(|occurrence| occurrence.line_anchored),
            "the quoted marker is prose, not structure: {doc}"
        );
    }

    #[test]
    fn inlinecodemarker_session_doc_inline_code_marker_is_prose() {
        assert_only_real_queue(&inline_code_marker_session_doc(
            INLINE_CODE_QUEUE_PROSE_LINE,
        ));
    }

    #[test]
    fn inlinecodemarker_every_backtick_run_length_masks_the_marker() {
        for prose in [
            "- `<!-- agent:queue disable-auto-clear -->` off.\n",
            "- ``<!-- agent:queue disable-auto-clear -->`` off.\n",
            "- ``` <!-- agent:queue disable-auto-clear --> ``` off.\n",
            "- `` `<!-- agent:queue disable-auto-clear -->` `` off.\n",
            "> - **`<!-- agent:queue disable-auto-clear ... -->`** quoted.\n",
            "<details>\n- **`<!-- agent:queue disable-auto-clear ... -->`** html block.\n</details>\n\n",
            "- a `x` b **`<!-- agent:queue disable-auto-clear -->`** two spans.\n",
            // A CommonMark code span may cross a soft line break.
            "- `<!-- agent:queue\n  disable-auto-clear -->` wrapped span.\n",
        ] {
            assert_only_real_queue(&inline_code_marker_session_doc(prose));
        }
    }

    #[test]
    fn inlinecodemarker_fenced_marker_is_prose() {
        for fence in ["```", "~~~", "````"] {
            let prose = format!(
                "{fence}markdown\n<!-- agent:queue disable-auto-clear ... -->\n{INLINE_CODE_QUEUE_PROSE_LINE}{fence}\n"
            );
            assert_only_real_queue(&inline_code_marker_session_doc(&prose));
        }
    }

    #[test]
    fn inlinecodemarker_unquoted_marker_fails_closed_naming_its_line() {
        // The closing backtick lost (or never written): the marker is live
        // structure, the document is unparseable, and the refusal must name
        // the line that has to change rather than only the component name.
        let prose = "- **`<!-- agent:queue disable-auto-clear ... -->** turns it off.\n";
        let doc = inline_code_marker_session_doc(prose);
        let line = doc
            .lines()
            .position(|l| l.contains("disable-auto-clear ... -->"))
            .unwrap()
            + 1;
        let err = parse(&doc).expect_err("an unquoted opener must not parse");
        let message = err.to_string();
        assert!(
            message.contains("opened 'agent:queue' but closed '/agent:exchange'"),
            "{message}"
        );
        assert!(
            message.contains(&format!("opening marker at line {line}")),
            "the refusal names the offending line {line}: {message}"
        );
        // The same stray opener with nothing after it to mis-close it is
        // reported as unclosed, again naming its line.
        let tail = format!("{}{prose}", inline_code_marker_session_doc(""));
        let tail_line = tail.lines().count();
        let message = parse(&tail).expect_err("trailing opener").to_string();
        assert!(
            message.contains("the component has no close `/agent:queue`")
                && message.contains(&format!("opening marker at line {tail_line}")),
            "{message}"
        );
        assert!(
            structural_corruption_reason(&doc).is_some(),
            "the commit/write gate refuses the same document"
        );
    }

    // --- #dupcontent: structural_corruption_reason ---

    const CLEAN_DOC: &str = "<!-- agent:status -->\nok\n<!-- /agent:status -->\n\
<!-- agent:exchange -->\nq\n<!-- /agent:exchange -->\n\
<!-- agent:queue preset=\"#spec-test-commit-push\" priority go -->\n- do [#x]\n<!-- /agent:queue -->\n\
<!-- agent:backlog -->\n- [ ] [#y] thing\n<!-- /agent:backlog -->\n";

    #[test]
    fn structural_corruption_clean_doc_is_sound() {
        assert_eq!(structural_corruption_reason(CLEAN_DOC), None);
    }

    #[test]
    fn structural_corruption_allows_multiple_queue_components_for_id_normalization() {
        // Queue topology owns queue multiplicity. The structural gate must admit
        // even the pre-normalized form so preflight can persist surrogate ids;
        // invalid/duplicate explicit ids fail closed in QueueGraph instead.
        let doc = "<!-- agent:queue -->\n- a\n<!-- /agent:queue -->\n\
<!-- agent:exchange -->\nq\n<!-- /agent:exchange -->\n\
<!-- agent:queue id=release preset=\"#spec-test-commit-push\" priority go -->\n- b\n<!-- /agent:queue -->\n";
        assert_eq!(structural_corruption_reason(doc), None);
    }

    #[test]
    fn structural_corruption_flags_duplicate_exchange_boundary() {
        let doc = "<!-- agent:exchange -->\nq\n<!-- agent:boundary:first -->\n\
                   response\n<!-- agent:boundary:second -->\n<!-- /agent:exchange -->\n";
        assert_eq!(
            structural_corruption_reason(doc).as_deref(),
            Some("duplicate_exchange_boundary:2")
        );
    }

    #[test]
    fn structural_corruption_ignores_boundary_examples_inside_code_fences() {
        let doc = concat!(
            "<!-- agent:exchange -->\n",
            "```md\n",
            "<!-- agent:boundary:example -->\n",
            "```\n",
            "<!-- agent:boundary:real -->\n",
            "<!-- /agent:exchange -->\n",
        );

        assert_eq!(structural_corruption_reason(doc), None);
    }

    #[test]
    fn structural_corruption_flags_backlog_alias_duplicate() {
        // Legacy `pending` alias + canonical `backlog` collapse to one singleton.
        let doc = "<!-- agent:backlog -->\n- [ ] [#a] x\n<!-- /agent:backlog -->\n\
<!-- agent:pending -->\n- [ ] [#b] y\n<!-- /agent:pending -->\n";
        let reason = structural_corruption_reason(doc).expect("backlog+pending must be flagged");
        assert!(reason.contains("backlog=2"), "reason was: {reason}");
    }

    #[test]
    fn structural_corruption_flags_unterminated_quote_attr() {
        // The truncated merge-boundary marker `<!-- agent:queue tasks=" -->`.
        let doc = "<!-- agent:exchange -->\nq\n<!-- /agent:exchange -->\n\
<!-- agent:queue tasks=\" -->\n- a\n<!-- /agent:queue -->\n";
        let reason =
            structural_corruption_reason(doc).expect("unterminated quote attr must be flagged");
        assert!(
            reason.starts_with("malformed_attr:agent:queue:line4"),
            "reason was: {reason}"
        );
    }

    #[test]
    fn structural_corruption_flags_component_markers_welded_to_text() {
        // `#strayclosemarker`: text welded BEFORE a closer is tolerated content.
        let welded_close = "<!-- agent:queue -->\n- do [#x] complete prompt<!-- /agent:queue -->\n";
        assert_eq!(structural_corruption_reason(welded_close), None);
        assert_eq!(stray_text_before_close_markers(welded_close).len(), 1);

        let welded_open =
            "operator text<!-- agent:queue -->\n- do [#x] complete prompt\n<!-- /agent:queue -->\n";
        assert_eq!(
            structural_corruption_reason(welded_open).as_deref(),
            Some("non_standalone_component_marker:agent:queue:open:line1")
        );
    }

    /// `#strayclosemarker` — the 2026-11-04 fpe.md wedge: a lone `t` typed in
    /// front of the `fpe-prs` run's closing marker made every turn and the
    /// parent-pointer commit refuse the document.
    #[test]
    fn stray_text_before_a_close_marker_is_tolerated_and_linted() {
        let doc = concat!(
            "## fpe-prs <!-- agent:run id=\"fpe-prs\" subagents priority go -->\n",
            "- https://github.com/haiven-dev/fpe/pull/217\n",
            "  - \u{1f4e5} #adversarial-pr\n",
            "t<!-- /agent:run -->\n",
            "\n",
            "## main <!-- agent:run id=\"main\" subagents priority go -->\n",
            "- ship it\n",
            "<!-- /agent:run -->\n",
        );
        assert_eq!(structural_corruption_reason(doc), None);
        let components = parse(doc).expect("the document parses");
        assert_eq!(components.len(), 2);
        assert!(
            components[0].content(doc).ends_with("#adversarial-pr\nt"),
            "the stray text is the component's last content: {:?}",
            components[0].content(doc)
        );
        assert_eq!(components[1].content(doc), "- ship it\n");
        assert_eq!(
            stray_text_before_close_markers(doc),
            vec![StrayCloseMarkerText {
                line: 4,
                tag: "/agent:run".to_string(),
                text: "t".to_string(),
            }]
        );
        // A sound document reports nothing.
        let sound = doc.replace("t<!-- /agent:run -->", "<!-- /agent:run -->");
        assert!(stray_text_before_close_markers(&sound).is_empty());
    }

    /// The tolerance is narrow: everything else that was refused still is.
    #[test]
    fn stray_close_marker_tolerance_keeps_every_other_refusal() {
        for (doc, reason) in [
            (
                "<!-- agent:run -->\n- a\n## Done <!-- /agent:run -->\n",
                "non_standalone_component_marker:/agent:run:close:line3",
            ),
            (
                "<!-- agent:run -->\n- a\n<!-- /agent:run -->t\n",
                "non_standalone_component_marker:/agent:run:close:line3",
            ),
            (
                "<!-- agent:run -->\n- a\nt<!-- /agent:run --> u\n",
                "non_standalone_component_marker:/agent:run:close:line3",
            ),
            (
                "<!-- agent:notes -->\nx\n<!-- /agent:notes -->\nt<!-- agent:run -->\n- a\n<!-- /agent:run -->\n",
                "non_standalone_component_marker:agent:run:open:line4",
            ),
        ] {
            assert_eq!(
                structural_corruption_reason(doc).as_deref(),
                Some(reason),
                "{doc:?}"
            );
            assert!(stray_text_before_close_markers(doc).is_empty(), "{doc:?}");
        }
    }

    #[test]
    fn split_tolerated_close_marker_line_matches_the_structural_gate() {
        for (line, expected) in [
            ("t<!-- /agent:run -->", Some(1)),
            ("- item<!-- /agent:queue -->  ", Some(6)),
            ("#t<!-- /agent:run -->", Some(2)),
            ("  ab <!-- agent:/run -->\r", Some(5)),
            ("<!-- /agent:run -->", None),
            ("   <!-- /agent:run -->", None),
            ("## Done <!-- /agent:run -->", None),
            ("#<!-- /agent:run -->", None),
            ("t<!-- agent:run -->", None),
            ("t<!-- /agent:run --> u", None),
            ("a <!-- x --> b<!-- /agent:run -->", None),
            ("a --> b<!-- /agent:run -->", None),
            ("say \"hi<!-- /agent:run -->", None),
            ("a `<!-- /agent:run -->`", None),
            ("> t<!-- /agent:run -->", None),
            ("t<!-- /agent:run extra -->", None),
            ("t<!-- not:a marker -->", None),
        ] {
            assert_eq!(
                split_tolerated_close_marker_line(line),
                expected,
                "{line:?}"
            );
        }
    }

    /// `#straytextqueueitem`: the stray text of a welded closer is exactly the
    /// body's unterminated final segment, and the lint names the same bytes.
    #[test]
    fn stray_close_text_start_in_body_matches_the_lint() {
        for (doc, stray) in [
            (
                "<!-- agent:run go -->\n- do [#a]\nt<!-- /agent:run -->\n",
                "t",
            ),
            (
                "<!-- agent:run go -->\n- do [#a]\n- t<!-- /agent:run -->\n",
                "- t",
            ),
            ("<!-- agent:queue -->\n  t <!-- /agent:queue -->\n", "  t "),
        ] {
            let component = &parse(doc).unwrap()[0];
            let body = component.content(doc);
            let start = stray_close_text_start_in_body(body).expect(doc);
            assert_eq!(&body[start..], stray, "{doc:?}");
            let linted = stray_text_before_close_markers(doc);
            assert_eq!(linted.len(), 1, "{doc:?}");
            assert_eq!(linted[0].text, stray, "{doc:?}");
        }
        for doc in [
            // Text on its own line above a standalone closer is content.
            "<!-- agent:run go -->\n- do [#a]\nt\n<!-- /agent:run -->\n",
            "<!-- agent:run go -->\n<!-- /agent:run -->\n",
            "<!-- agent:run go -->\n\n<!-- /agent:run -->\n",
        ] {
            let component = &parse(doc).unwrap()[0];
            assert_eq!(
                stray_close_text_start_in_body(component.content(doc)),
                None,
                "{doc:?}"
            );
            assert!(stray_text_before_close_markers(doc).is_empty(), "{doc:?}");
        }
        // Shapes the structural gate refuses are never reported as tolerated.
        assert_eq!(stray_close_text_start_in_body("- do [#a]\n## Done"), None);
        assert_eq!(stray_close_text_start_in_body("- do [#a]\n   "), None);
        assert_eq!(stray_close_text_start_in_body(""), None);
    }

    /// `#markertrailingtypo` — the 2026-08-23 `tsift.md` wedge.
    ///
    /// The operator meant to press their tmux prefix and hit `Ctrl+B` in the IDE,
    /// where it is toggle-bold. Four characters on the close-marker line made
    /// every write path refuse the document.
    #[test]
    fn a_stray_keystroke_after_a_close_marker_is_split_off_not_refused() {
        let typo = concat!(
            "<!-- agent:queue priority go -->\n",
            "- release + publish + install\n",
            "<!-- /agent:queue -->****\n",
        );
        assert_eq!(
            structural_corruption_reason(typo).as_deref(),
            Some("non_standalone_component_marker:/agent:queue:close:line3"),
            "precondition: this is the shape that wedged the session"
        );

        let repaired =
            repair_trailing_text_after_component_marker(typo).expect("trailing typo must repair");
        assert_eq!(
            repaired,
            concat!(
                "<!-- agent:queue priority go -->\n",
                "- release + publish + install\n",
                "<!-- /agent:queue -->\n",
                "****\n",
            )
        );
        assert_eq!(structural_corruption_reason(&repaired), None);
        // Lossless: the operator's bytes survive, they just move off the marker.
        assert!(repaired.contains("****"));
    }

    /// The open marker has the same failure and the same unambiguous fix — the
    /// trailing text is already inside the component, so it becomes a body line.
    #[test]
    fn a_stray_keystroke_after_an_open_marker_is_split_off_too() {
        let typo = "<!-- agent:queue -->**\n- do [#x] a prompt\n<!-- /agent:queue -->\n";
        assert!(structural_corruption_reason(typo).is_some());

        let repaired =
            repair_trailing_text_after_component_marker(typo).expect("trailing typo must repair");
        assert_eq!(
            repaired,
            "<!-- agent:queue -->\n**\n- do [#x] a prompt\n<!-- /agent:queue -->\n"
        );
        assert_eq!(structural_corruption_reason(&repaired), None);
    }

    #[test]
    fn a_heading_anchored_run_with_welded_suffixes_preserves_every_byte() {
        let welded = concat!(
            "## Scratch <!-- agent:run id=\"scratch\" priority go -->  - review the change \r\n",
            "<!-- /agent:run -->4\r\n",
        );
        let repaired = repair_trailing_text_after_component_marker(welded).unwrap();
        assert_eq!(
            repaired,
            concat!(
                "## Scratch <!-- agent:run id=\"scratch\" priority go -->\r\n",
                "  - review the change \r\n",
                "<!-- /agent:run -->\r\n",
                "4\r\n",
            ),
        );
        assert_eq!(repair_trailing_text_after_component_marker(&repaired), None);
    }

    /// Text BEFORE a marker stays fail-closed: which bytes are the operator's and
    /// which are scaffolding is a guess, and guessing there loses operator text.
    ///
    /// The second case is the one that matters — leading AND trailing text on one
    /// line, exactly what `repair_welded_queue_close_marker` declines. A careless
    /// implementation repairs the trailing half and leaves an ambiguous line
    /// half-rewritten; this must decline outright.
    #[test]
    fn text_welded_before_a_marker_is_not_touched_by_the_trailing_repair() {
        let welded = "<!-- agent:queue -->\n- do [#x] complete prompt<!-- /agent:queue -->\n";
        assert_eq!(repair_trailing_text_after_component_marker(welded), None);

        let welded_both_sides =
            "<!-- agent:queue -->\n- do [#x] complete prompt<!-- /agent:queue -->****\n";
        assert_eq!(
            repair_trailing_text_after_component_marker(welded_both_sides),
            None,
            "an ambiguous line must not be half-repaired into a different wedge"
        );
    }

    /// A sound document must never be rewritten — this repair runs on every
    /// durable-intent seam.
    #[test]
    fn a_sound_document_is_left_byte_identical() {
        let sound = "<!-- agent:queue -->\n- do [#x] a prompt\n<!-- /agent:queue -->\n\n**bold**\n";
        assert_eq!(repair_trailing_text_after_component_marker(sound), None);
    }

    #[test]
    fn welded_queue_close_repair_prunes_only_a_proven_progressive_suffix() {
        let corrupted = concat!(
            "<!-- agent:queue -->\n",
            "- do [#fresh-project-supervisor-log]: agent-doc start should create a configurable path to the supervisor log file. Directories should be created as needed.t should create a c",
            "<!-- /agent:queue -->\n",
        );
        let expected = concat!(
            "<!-- agent:queue -->\n",
            "- do [#fresh-project-supervisor-log]: agent-doc start should create a configurable path to the supervisor log file. Directories should be created as needed.\n",
            "<!-- /agent:queue -->\n",
        );

        assert_eq!(
            repair_welded_queue_close_marker(corrupted).as_deref(),
            Some(expected),
        );
        assert_eq!(structural_corruption_reason(expected), None);
    }

    #[test]
    fn welded_queue_close_repair_preserves_novel_queue_text() {
        let corrupted =
            "<!-- agent:queue -->\n- do [#x] novel operator text<!-- /agent:queue -->\n";
        let expected =
            "<!-- agent:queue -->\n- do [#x] novel operator text\n<!-- /agent:queue -->\n";
        assert_eq!(
            repair_welded_queue_close_marker(corrupted).as_deref(),
            Some(expected),
        );
    }

    #[test]
    fn spliced_queue_close_repair_uses_complete_delta_insertion() {
        let corrupt = concat!(
            "<!-- agent:queue -->\n",
            "<!-- /agged into the sample system.ent:queue -->\n",
        );
        let inserted = "- I logged into the sample system.";

        assert_eq!(
            repair_spliced_queue_close_marker(corrupt, inserted).as_deref(),
            Some(concat!(
                "<!-- agent:queue -->\n",
                "- I logged into the sample system.\n",
                "<!-- /agent:queue -->\n",
            ))
        );
    }

    #[test]
    fn spliced_queue_close_repair_refuses_ambiguous_or_unproven_text() {
        let ambiguous = concat!(
            "<!-- agent:queue -->\n",
            "<!-- /agrequest.ent:queue -->\n",
            "<!-- /agrequest.ent:queue -->\n",
        );
        assert!(repair_spliced_queue_close_marker(ambiguous, "- full request.").is_none());

        let corrupt = concat!("<!-- agent:queue -->\n", "<!-- /agrequest.ent:queue -->\n",);
        assert!(repair_spliced_queue_close_marker(corrupt, "- unrelated text.").is_none());
    }

    #[test]
    fn sound_projection_recovers_only_the_exact_spliced_queue_repair() {
        let corrupt = concat!(
            "# Session\n",
            "<!-- agent:queue -->\n",
            "<!-- /agged into the sample system.ent:queue -->\n",
        );
        let sound = concat!(
            "# Session\n",
            "<!-- agent:queue -->\n",
            "- I logged into the sample system.\n",
            "<!-- /agent:queue -->\n",
        );
        assert_eq!(
            recover_spliced_queue_close_from_projection(corrupt, sound).as_deref(),
            Some(sound)
        );

        let unrelated = sound.replace("# Session", "# Rewritten session");
        assert!(recover_spliced_queue_close_from_projection(corrupt, &unrelated).is_none());
    }

    #[test]
    fn structural_corruption_flags_truncated_agent_comment() {
        let doc = "<!-- agent:queue -->\n- a\n<!-- /agent:queue ->\n\
<!-- /agent:exchange --\n";
        let reason =
            structural_corruption_reason(doc).expect("truncated agent marker must be flagged");
        assert!(
            reason.starts_with("malformed_agent_comment:"),
            "reason was: {reason}"
        );
    }

    #[test]
    fn structural_corruption_flags_standalone_orphan_comment_terminator() {
        let doc = concat!(
            "<!-- agent:exchange -->\n",
            "> 📌 do [#dbj7]\n\n",
            "### Re: #dbj7 — gpt-5\n\n",
            "Response body.\n\n",
            "-->\n",
            "<!-- /agent:exchange -->\n",
        );
        assert_eq!(
            structural_corruption_reason(doc).as_deref(),
            Some("orphan_html_comment_terminator:line8")
        );
    }

    #[test]
    fn structural_corruption_allows_balanced_and_quoted_comment_terminators() {
        let doc = concat!(
            "<!--\nordinary multiline comment\n-->\n",
            "> -->\n",
            "```md\n-->\n```\n",
        );
        assert_eq!(structural_corruption_reason(doc), None);
    }

    #[test]
    fn orphan_comment_terminator_repair_is_narrow_and_clears_the_gate() {
        let doc = concat!(
            "<!-- agent:exchange -->\n",
            "> 📌 do [#dbj7]\n\n",
            "### Re: #dbj7 — gpt-5\n\n",
            "Response body.\n\n",
            " -->\n",
            "<!-- balanced\n-->\n",
            "> -->\n",
            "```md\n-->\n```\n",
            "<!-- /agent:exchange -->\n",
        );
        let repaired = repair_standalone_orphan_comment_terminators(doc)
            .expect("the standalone orphan must be repairable");

        assert!(!repaired.contains("\n -->\n"));
        assert!(repaired.contains("<!-- balanced\n-->\n"));
        assert!(repaired.contains("> -->\n"));
        assert!(repaired.contains("```md\n-->\n```\n"));
        assert_eq!(structural_corruption_reason(&repaired), None);
    }

    #[test]
    fn structural_corruption_ignores_truncated_agent_comment_inside_code_fence() {
        let doc = "```md\n<!-- /agent:queue ->\n<!-- /agent:exchange --\n```\n";
        assert_eq!(structural_corruption_reason(doc), None);
    }

    /// `#boundarysplice`: the exact live corruption — a CRDT cell merge dropped
    /// the boundary terminator and welded the next line onto the marker, wedging
    /// every closeout behind the integrity gate with no self-heal.
    #[test]
    fn repair_malformed_boundary_comment_splits_welded_remainder_losslessly() {
        let doc = "<!-- agent:exchange patch=append -->\n### Re: topic\n\nBody.\n<!-- agent:boundary:72eb14f4> **Queue prompt:**\n<!-- /agent:exchange -->\n";
        let repaired =
            repair_malformed_boundary_comment(doc).expect("welded boundary must be repaired");

        assert!(
            repaired.contains("<!-- agent:boundary:72eb14f4 -->\n> **Queue prompt:**\n"),
            "terminator restored and remainder preserved on its own line: {repaired}"
        );
        assert_eq!(
            structural_corruption_reason(&repaired),
            None,
            "repaired document must clear the integrity gate: {repaired}"
        );
        // Lossless: every non-marker character survives.
        assert!(repaired.contains("**Queue prompt:**"));
        assert!(repaired.contains("Body."));
        assert!(repaired.contains("<!-- /agent:exchange -->"));
    }

    #[test]
    fn repair_malformed_boundary_comment_handles_bare_truncation_and_summary_ids() {
        let bare = "<!-- agent:boundary:abc123\n";
        let repaired = repair_malformed_boundary_comment(bare).expect("bare truncation repaired");
        assert_eq!(repaired, "<!-- agent:boundary:abc123 -->\n");

        let summary = "<!-- agent:boundary:deadbeef:before-compact> tail\n";
        let repaired =
            repair_malformed_boundary_comment(summary).expect("summary-suffix id repaired");
        assert_eq!(
            repaired,
            "<!-- agent:boundary:deadbeef:before-compact -->\n> tail\n"
        );
    }

    /// A partially-eaten terminator leaves debris (`--`, `->`, `-`) that is
    /// scaffolding, not content. Preserving it "losslessly" would inject a stray
    /// `--` line into the operator's document.
    #[test]
    fn repair_malformed_boundary_comment_drops_partial_terminator_debris() {
        for (input, want) in [
            (
                "<!-- agent:boundary:abc123 --\n",
                "<!-- agent:boundary:abc123 -->\n",
            ),
            (
                "<!-- agent:boundary:abc123 ->\n",
                "<!-- agent:boundary:abc123 -->\n",
            ),
            (
                "<!-- agent:boundary:abc123 -\n",
                "<!-- agent:boundary:abc123 -->\n",
            ),
        ] {
            assert_eq!(
                repair_malformed_boundary_comment(input).as_deref(),
                Some(want),
                "terminator debris must not survive as document content: {input:?}"
            );
        }

        // Real content after the debris still survives, on its own line.
        assert_eq!(
            repair_malformed_boundary_comment("<!-- agent:boundary:abc123 -- trailing text\n")
                .as_deref(),
            Some("<!-- agent:boundary:abc123 -->\ntrailing text\n")
        );
        // A blockquote remainder starts with `>` and is content, never debris.
        assert_eq!(
            repair_malformed_boundary_comment("<!-- agent:boundary:abc123> **Queue prompt:**\n")
                .as_deref(),
            Some("<!-- agent:boundary:abc123 -->\n> **Queue prompt:**\n")
        );
    }

    #[test]
    fn repair_malformed_boundary_comment_leaves_sound_and_out_of_scope_documents_alone() {
        // Already well-formed.
        assert_eq!(
            repair_malformed_boundary_comment("<!-- agent:boundary:abc123 -->\n"),
            None
        );
        // Component markers carry attributes and structure — still fail closed.
        assert_eq!(
            repair_malformed_boundary_comment("<!-- agent:exchange patch=append\n"),
            None
        );
        assert_eq!(
            repair_malformed_boundary_comment("<!-- /agent:exchange --\n"),
            None
        );
        // Inside a fence it is documentation, not scaffolding.
        assert_eq!(
            repair_malformed_boundary_comment("```md\n<!-- agent:boundary:abc123> x\n```\n"),
            None
        );
    }

    #[test]
    fn repair_malformed_exchange_close_preserves_concurrent_queue_edits() {
        let doc = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ Prompt.\n",
            "### Re: Prompt. — gpt-5\n\nAnswered.\n",
            "<!-- /agent:exchange -- <!-- agent:queue -->\n",
            "- do [#added-during-closeout]\n",
            "<!-- /agent:queue -->\n",
        );
        let repaired = repair_malformed_exchange_close_comment(doc)
            .expect("the attribute-free closing marker is unambiguous");

        assert!(repaired.contains("<!-- /agent:exchange -->\n<!-- agent:queue -->\n"));
        assert!(repaired.contains("- do [#added-during-closeout]\n"));
        assert_eq!(structural_corruption_reason(&repaired), None);
    }

    #[test]
    fn repair_malformed_exchange_close_fails_closed_when_ambiguous() {
        assert_eq!(
            repair_malformed_exchange_close_comment("<!-- /agent:exchange --\n"),
            None,
            "a close without its matching opener has no repair authority"
        );
        assert_eq!(
            repair_malformed_exchange_close_comment(concat!(
                "<!-- agent:exchange -->\n",
                "<!-- /agent:exchange -->\n",
                "<!-- /agent:exchange --\n",
            )),
            None,
            "a sound close plus malformed close is duplicate structure, not truncation"
        );
        assert_eq!(
            repair_malformed_exchange_close_comment(concat!(
                "<!-- agent:exchange -->\n",
                "```md\n<!-- /agent:exchange --\n```\n",
            )),
            None,
            "documentation inside a code fence is not binary scaffolding"
        );
    }

    #[test]
    fn repair_duplicated_document_suffix_collapses_partial_component_tail() {
        let sound = concat!(
            "---\nagent_doc_session: suffix-repair\n---\n\n",
            "<!-- agent:review -->\n",
            "- [/] Long #agent-doc-feature diagnosis, even though the live editor owns the cut.\n",
            "- [/] Keep this operator-authored row.\n",
            "<!-- /agent:review -->\n\n",
            "<!-- agent:icebox -->\n",
            "- [ ] Future item.\n",
            "<!-- /agent:icebox -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- completed work archived -->\n",
            "<!-- /agent:done -->",
        );
        let duplicated_tail = sound
            .find("oc-feature")
            .map(|start| &sound[start..])
            .expect("fixture contains the mid-token suffix");
        assert!(!sound.ends_with('\n'));
        assert!(duplicated_tail.starts_with("oc-feature"));
        let corrupted = format!("{sound}{duplicated_tail}");

        assert!(structural_corruption_reason(&corrupted).is_some());
        assert_eq!(
            repair_duplicated_document_suffix(&corrupted).as_deref(),
            Some(sound)
        );
    }

    #[test]
    fn repair_duplicated_document_suffix_requires_exact_structural_evidence() {
        let sound = concat!(
            "<!-- agent:review -->\n",
            "- [/] Repeated operator prose.\n",
            "<!-- /agent:review -->\n",
        );
        assert_eq!(
            repair_duplicated_document_suffix(&format!("{sound}Repeated operator prose.\n")),
            None,
            "plain repeated prose is never binary-owned repair authority"
        );
        assert_eq!(
            repair_duplicated_document_suffix(&format!(
                "{sound}<!-- /agent:review -->\nchanged tail\n"
            )),
            None,
            "a non-exact structural tail must fail closed"
        );
        assert_eq!(
            repair_duplicated_document_suffix(&format!(
                "{sound}peated changed operator prose.\n<!-- /agent:review -->\n"
            )),
            None,
            "a non-exact mid-token structural tail must fail closed"
        );
    }

    #[test]
    fn repair_duplicated_document_suffix_drops_only_trailing_terminator_debris() {
        let sound = concat!(
            "<!-- agent:review -->\n",
            "- [/] Keep the operator-authored diagnosis audited.\n",
            "<!-- /agent:review -->\n\n",
            "<!-- agent:icebox -->\n",
            "- [ ] Future item.\n",
            "<!-- /agent:icebox -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- completed work archived -->\n",
            "<!-- /agent:done -->",
        );
        let duplicated_tail = sound
            .find(" audited.")
            .map(|start| &sound[start..])
            .expect("fixture contains the mid-line duplicated suffix");

        assert_eq!(
            repair_duplicated_document_suffix(&format!("{sound}{duplicated_tail}--\n>")).as_deref(),
            Some(sound),
        );
        assert_eq!(
            repair_duplicated_document_suffix(&format!(
                "{sound}{duplicated_tail}--\n>operator text\n"
            )),
            None,
            "novel trailing operator text must remain outside repair authority"
        );
    }

    #[test]
    fn structural_corruption_ignores_truncated_agent_comment_inside_quotes() {
        let doc = "\"<!-- /agent:queue ->\"\n";
        assert_eq!(structural_corruption_reason(doc), None);
    }

    #[test]
    fn structural_corruption_allows_balanced_quoted_attr() {
        // A real queue marker carrying a balanced quoted attribute is sound.
        let doc = "<!-- agent:queue preset=\"#a\" go -->\n- a\n<!-- /agent:queue -->\n";
        assert_eq!(structural_corruption_reason(doc), None);
    }

    #[test]
    fn structural_corruption_allows_repeated_non_singleton() {
        // `log` is not a singleton; repeats must NOT be flagged.
        let doc = "<!-- agent:log -->\na\n<!-- /agent:log -->\n\
<!-- agent:log -->\nb\n<!-- /agent:log -->\n";
        assert_eq!(structural_corruption_reason(doc), None);
    }

    #[test]
    fn structural_corruption_flags_parse_failure() {
        // Unclosed marker → parse error → corrupt.
        let doc = "<!-- agent:queue -->\n- a\n";
        let reason = structural_corruption_reason(doc).expect("unclosed marker must be flagged");
        assert!(reason.starts_with("parse_error"), "reason was: {reason}");
    }

    /// `#componentownclose`: a component span ends only at its OWN close tag.
    /// Across the incident's edit sequence (loop followed by todo; delete loop
    /// rows, then the loop close, then through the todo body) and both opener
    /// spellings, the strict parser either keeps the todo span byte-for-byte or
    /// refuses the document. It never returns a loop span that reaches into or
    /// past the todo.
    #[test]
    fn componentownclose_loop_never_ends_at_a_sibling_close() {
        use crate::sibling_span_fixture::{self as fx, LoopEdit};
        for style in fx::ALL_STYLES {
            for edit in fx::ALL_EDITS {
                let doc = fx::document(style, edit);
                let parsed = parse(&doc);
                if fx::edit_is_structurally_valid(edit) {
                    let comps = parsed.unwrap_or_else(|e| panic!("{style:?}/{edit:?}: {e:#}"));
                    let todo = comps.iter().find(|c| c.name == "todo").expect("todo");
                    let looped = comps
                        .iter()
                        .find(|c| c.attrs.get("id").map(String::as_str) == Some("issues"))
                        .expect("loop");
                    assert!(looped.close_end <= todo.open_start, "{style:?}/{edit:?}");
                    let region = fx::todo_region(style);
                    let start = doc.find(&region).expect("todo region present");
                    assert!(start <= todo.open_start && todo.close_end <= start + region.len());
                    assert!(component_parse_failure(&doc).is_none());
                } else {
                    let error = parsed.expect_err("a missing or mismatched close must fail closed");
                    let reason = component_parse_failure(&doc).expect("failure reason");
                    assert_eq!(reason, format!("{error:#}"));
                    match edit {
                        LoopEdit::DeleteThroughTodoBody => assert!(
                            reason.contains("opened 'agent:loop' but closed '/agent:todo'"),
                            "{reason}"
                        ),
                        LoopEdit::DeleteRowsAndLoopClose => assert!(
                            reason.contains("agent:loop") && reason.contains("line"),
                            "{reason}"
                        ),
                        _ => unreachable!(),
                    }
                }
            }
        }
    }

    #[test]
    fn componentownclose_repair_guidance_names_markers_and_last_commit() {
        let doc = crate::sibling_span_fixture::document(
            crate::sibling_span_fixture::OpenerStyle::HeadingPrefixed,
            crate::sibling_span_fixture::LoopEdit::DeleteThroughTodoBody,
        );
        let reason = component_parse_failure(&doc).unwrap();
        let guidance =
            component_structure_repair_guidance("/root/tasks/agent-doc/bugs.md", &reason);
        assert!(guidance.contains("opened 'agent:loop' but closed '/agent:todo'"));
        assert!(guidance.contains("opening marker at line"));
        assert!(guidance.contains("git -C /root/tasks/agent-doc show HEAD:./bugs.md"));
    }
}
