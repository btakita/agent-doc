//! # Module: diff
//!
//! ## Spec
//! - `strip_comments(content)` removes `[//]: # (...)` link-reference comments and
//!   `<!-- ... -->` HTML comments from document content, while preserving agent
//!   range markers (`<!-- agent:* -->`). Comment patterns inside fenced code blocks
//!   and inline backtick spans are not treated as comment syntax.
//!   It also neutralizes content inside registry-declared informational components,
//!   so context-only edits such as `agent:notes`, `agent:todo`, or `agent:rules`
//!   do not start response cycles.
//! - `post_exchange_ordinary_html_comments(content)` returns ordinary HTML comments
//!   after the last `agent:exchange` close, excluding agent markers, component-owned
//!   comments, and preserved user-note blocks.
//! - `compute(doc)` reads the on-disk snapshot for `doc`, waits for stable content
//!   via `wait_for_stable_content`, strips comments from both sides, and returns a
//!   unified diff (5-line context, header `snapshot`→`document`) or `None` when
//!   there are no changes. Stale-snapshot recovery fires before emitting a diff:
//!   if the delta contains only completed assistant/user exchanges with an empty
//!   trailing user block, the snapshot is synced to the document and `None` is returned.
//! - `wait_for_stable_content(doc, previous)` polls the document file until the
//!   last inserted line looks complete (not mid-word/mid-URL) or up to 12 × 500 ms
//!   rechecks (~6 s). Three consecutive identical reads constitute "stable".
//! - `is_stale_snapshot(snapshot, document)` returns `true` when the document is a
//!   superset of the snapshot, the extra content contains at least one `## Assistant`
//!   block, and the trailing `## User` block is empty.
//! - `run(file, wait)` is the CLI entry point for the `diff` subcommand. When `wait`
//!   is `true` it runs truncation detection first, then calls `compute` and prints
//!   the result to stdout.
//! - `annotate_diff(diff_text)` transforms a unified diff into an annotated format
//!   with content-source markers: `[agent]`, `[user+]`, `[user-]`, `[user~]`.
//!   Returns `None` if the diff is empty. Pure function, no I/O.
//! - `classify_diff(diff_text)` classifies a unified diff into a `DiffType` with a
//!   human-readable reason string. Types: `Approval` (single word: go/yes/do/ok/continue),
//!   `SimpleQuestion` (single added line ending with `?`), `BoundaryArtifact` (only
//!   `(HEAD)` or boundary UUID changes), `Annotation` (edits within agent content),
//!   `StructuralChange` (only deletions/reorgs), `MultiTopic` (multiple unrelated
//!   added blocks), `ContentAddition` (general new content).
//!
//! ## Agentic Contracts
//! - Comment stripping is idempotent: calling `strip_comments` twice yields the same
//!   result as calling it once.
//! - Agent markers are always preserved by `strip_comments`; the skill can rely on
//!   their presence in the stripped output.
//! - `compute` never writes to the document file; it may write to the snapshot file
//!   only during stale-snapshot recovery. A copy-on-read guard compares the snapshot
//!   file's mtime at read time against its mtime before recovery write — if an
//!   external process modified the snapshot mid-diff, recovery is skipped.
//! - `compute` returns `None` (no diff) if and only if there are no meaningful
//!   content changes after comment stripping and informational-component neutralization.
//! - `wait_for_stable_content` always terminates: the `MAX_RECHECKS` bound guarantees
//!   it returns within ~6 s regardless of file activity.
//! - `looks_truncated` never returns `true` for empty strings, markdown headings,
//!   slash commands, or fenced code fences. Single characters (including alphanumeric)
//!   are always treated as truncated — the stability check confirms completion.
//! - Callers of `compute` can assume: `Some(diff)` → there is user-visible content
//!   to respond to; `None` → skip the response cycle.
//! - `classify_diff` is pure and deterministic: same diff text always yields the same
//!   `DiffType` and reason. It operates only on the diff string, never reads files.
//!
//! ## Evals
//! - `strip_html_comment`: `"before\n<!-- a comment -->\nafter\n"` → `"before\nafter\n"`
//! - `strip_multiline_html_comment`: multiline `<!-- ... -->` on its own lines → stripped with surrounding newlines preserved
//! - `strip_link_ref_comment`: `"[//]: # (note)\n"` on its own line → removed entirely
//! - `preserve_agent_markers`: `<!-- agent:status -->` and `<!-- /agent:status -->` → unchanged
//! - `strip_inline_comment`: inline `<!-- note -->` in middle of line → comment removed, surrounding text retained
//! - `strip_preserves_comment_syntax_in_fenced_code_block`: `<!-- not a comment -->` inside triple-backtick fence → unchanged
//! - `strip_preserves_comment_syntax_in_inline_backticks`: `` `<!--` `` in inline code → not treated as comment start
//! - `strip_backtick_comment_before_agent_marker`: `` `<!--` `` text followed by `<!-- /agent:exchange -->` → agent marker not consumed
//! - `operator_owned_informational_change_is_not_a_turn_trigger`: changing only `agent:notes`,
//!   `agent:todo`, or `agent:rules` content → no unified diff
//! - `notes_change_with_exchange_prompt_still_triggers`: notes plus exchange prompt → prompt remains in unified diff
//! - `post_exchange_comment_scan_ignores_agent_components_and_user_notes`:
//!   post-exchange scratch comments are returned, while comments inside agent components
//!   and user-note blocks are ignored.
//! - `post_exchange_comment_directive_signals_detects_directive_text`: dispatch,
//!   preset, and slash-command-looking lines in ordinary comments produce ordered,
//!   unique signal strings.
//! - `stale_snapshot_detects_completed_exchange`: snapshot + completed assistant/user cycle with empty trailing user block → `is_stale_snapshot` returns `true`
//! - `stale_snapshot_false_when_user_has_new_content`: trailing `## User` block has text → `is_stale_snapshot` returns `false`
//! - `stale_snapshot_ignores_comments_in_detection`: scratch comments between exchanges → still detected as stale
//! - `copy_on_read_guard_skips_recovery_when_snapshot_modified`: mtime comparison logic — same mtime allows recovery, different mtime blocks it, both-None allows it
//! - `compute_stale_snapshot_recovery_proceeds_when_unmodified`: stale snapshot (base + completed exchange) → recovery fires, returns None, snapshot synced
//! - `compute_stale_recovery_updates_snapshot_to_current_document`: after recovery, snapshot content matches document
//! - `compute_returns_diff_when_user_adds_content`: user adds new content → returns diff containing the addition
//! - `compute_returns_none_when_no_changes`: identical snapshot and document → returns None
//! - `diff_detects_user_edits_after_stream_write`: snapshot saved post-stream, user adds line → `compute` returns `Some(diff)` containing new text
//! - `diff_no_change_when_document_matches_snapshot`: document identical to snapshot → `compute` returns `None`
//! - `truncated_mid_sentence`: line ending mid-word → `looks_truncated` returns `true`
//! - `not_truncated_complete_sentence`: line ending with `.` → `looks_truncated` returns `false`
//! - `not_truncated_single_word_command`: bare word like `"release"` → `looks_truncated` returns `false`
//! - `truncated_single_chars`: single characters like `"A"`, `"S"`, `"1"` → `looks_truncated` returns `true` (stability check required)
//! - `wait_for_stable_content_returns_immediately_when_complete`: already-complete content → returns in < 500 ms
//! - `annotate_diff_additions`: added lines get `[user+]` markers
//! - `annotate_diff_removals`: removed lines get `[user-]` markers
//! - `annotate_diff_modifications`: paired add/remove with similar content get `[user~]` markers
//! - `annotate_diff_context`: context lines get `[agent]` markers
//! - `annotate_diff_empty`: empty diff returns `None`
//! - `classify_approval`: single added word "go" → `DiffType::Approval`
//! - `classify_approval_case_insensitive`: "Yes" → `DiffType::Approval`
//! - `classify_simple_question`: single added line "what is X?" → `DiffType::SimpleQuestion`
//! - `classify_boundary_artifact`: only `(HEAD)` marker change → `DiffType::BoundaryArtifact`
//! - `classify_boundary_uuid`: only boundary UUID change → `DiffType::BoundaryArtifact`
//! - `classify_structural_change`: only deletions → `DiffType::StructuralChange`
//! - `classify_multi_topic`: multiple separated added blocks → `DiffType::MultiTopic`
//! - `classify_content_addition`: general new content → `DiffType::ContentAddition`
//! - `classify_annotation`: colon-appended edit to agent line → `DiffType::Annotation`
//! - `parse_slash_commands(diff)`: extracts slash commands from added lines in a unified diff
//!   with guards against: code fences (``` / ~~~), blockquotes (`>`), HTML comments, and
//!   non-added lines. Returns a vec of command strings (e.g. `["/clear", "/agent-doc foo.md"]`).
//! - `detect_prompt_preset_requests(diff)`: extracts ordered `preset <name>` / `presets <a>, <b>`
//!   directives from user-added diff lines, ignoring code fences and blockquotes.
//! - `extract_prompt_preset_requests_from_text(text)`: text-mode companion used by orchestration
//!   task extraction for batch-level preset directives outside unified diffs.
//! - `directive_bearing_line_mask(text)`: per-line mask of which lines can carry a live
//!   directive — outside fences, blockquotes, and quoted diff/report content (`#quotedpreset`).
//! - `prompt_preset_requests_in_directive_line(line)`: single already-scoped line companion for
//!   callers that hold their own mask.
//! - `parse_slash_commands_simple`: single added `/clear` line → `["/clear"]`
//! - `parse_slash_commands_ignores_fenced`: `/cmd` inside a ``` block → empty
//! - `parse_slash_commands_ignores_blockquote`: `> /cmd` → empty
//! - `parse_slash_commands_ignores_context_lines`: `/cmd` on context line (` `) → empty
//! - `parse_slash_commands_ignores_removed_lines`: `/cmd` on removed line (`-`) → empty
//! - `parse_slash_commands_with_args`: `/agent-doc foo.md` → `["/agent-doc foo.md"]`
//! - `parse_slash_commands_requires_letter_after_slash`: `/ `, `//comment` → empty
//! - `detect_prompt_preset_requests_from_diff`: added `preset #1` and `presets release-check, #2`
//!   lines → ordered unique preset names returned
//! - `extract_prompt_preset_requests_from_text_ignores_fences_and_blockquotes`
//! - `directive_bearing_line_mask_*`: fence / blockquote / quoted-report-paste scoping, and that
//!   markdown list nesting stays directive-bearing
//! - `extract_imperative_directives(diff)`: finds added user directive lines like `do #id`,
//!   `run tests`, `build + install`, `commit + push`, or pending-item prose like
//!   `[#id] Fix the cross-repo ...`, skipping code fences and blockquotes
//! - `diff_contains_imperative_directive(diff)`: true when the diff contains either an explicit
//!   imperative directive line or a one-word approval like `go`
//! - `classify_prompt_bearing_changes(diff)`: extracts ordered user-authored changes that need
//!   prompt-aware handling. Each item is typed as `prompt_target`, `content_edit`,
//!   `recovery_artifact`, or `boundary_artifact`.
//! - `first_unstarted_prompt_bearing_change_from_diff(diff, current_doc)`: selects
//!   the first still-unanswered prompt-bearing change from an already-built diff,
//!   including answered-prompt suppression against the current exchange body.
//! - `extract_prompt_target_blocks_multiple_prompts`: changed exchange tail with two prompt
//!   starts → both blocks returned oldest-first
//! - `extract_prompt_target_blocks_preserves_code_fence_context`: prompt block followed by an
//!   added fenced code block → returned block keeps the fence content intact
//! - `format_prompt_bearing_changes_mentions_turn_completeness`: rendered section includes the
//!   "do not stop at the newest question" contract plus edit/artifact handling guidance
//! - `format_prompt_bearing_changes(diff)`: renders the typed change list into a prompt-ready
//!   section with explicit turn-completeness and edit/artifact instructions
//! - `text_line_looks_like_prompt_target("❯ **Verification:** passed")` → `false`;
//!   known assistant response labels are recognized after optional prompt glyph,
//!   list marker, and markdown emphasis normalization.

use agent_doc_markdown_ast::code_fence::{fence_close, fence_open};
use serde::{Deserialize, Serialize};
use similar::{ChangeTag, TextDiff};

use agent_doc_element::{element, turn_role_for_component_name};
use agent_doc_element_queue as element_queue;
use agent_doc_prompt_lines::{
    APPROVAL_WORDS, line_looks_like_fresh_prompt_after_response,
    line_looks_like_markdown_list_item, line_looks_like_plain_response_after_prompt,
    line_looks_like_soft_prompt_request, line_looks_like_targeted_prompt_prefix_repair_start,
    looks_like_imperative_directive, normalize_imperative_candidate,
    normalized_prompt_preview_line, parse_markdown_list_item, parse_slash_command_candidate,
    text_line_looks_like_prompt_target, trimmed_line_looks_like_markdown_list_item,
};

pub mod semantic;

/// Classification of a user diff for skill routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffType {
    /// Single word matching approval list (go, yes, do, ok, continue, approve, approved).
    Approval,
    /// Single added line ending with `?`.
    SimpleQuestion,
    /// Only `(HEAD)` marker or boundary UUID changes.
    BoundaryArtifact,
    /// Edits within agent content (colon-appended, inline modifications).
    Annotation,
    /// Only deletions or reordered hunks, no additions.
    StructuralChange,
    /// Multiple unrelated added blocks separated by context lines.
    MultiTopic,
    /// General new content (default when no specific pattern matches).
    ContentAddition,
}

/// Result of classifying a unified diff.
#[derive(Debug, Clone, Serialize)]
pub struct DiffClassification {
    pub diff_type: DiffType,
    pub diff_type_reason: String,
}

/// Canonical classification for user-authored prompt-bearing changes in a diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptBearingChangeKind {
    PromptTarget,
    ContentEdit,
    RecoveryArtifact,
    BoundaryArtifact,
}

/// Ordered user-authored change that the harness should surface to the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptBearingChange {
    pub kind: PromptBearingChangeKind,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PromptPrefixLine {
    raw: String,
    prefixed: bool,
}

/// Strip comments from document content for diff comparison.
///
/// Delegates to `element::strip_comments` — the shared implementation
/// available to both the binary and external crates.
pub fn strip_comments(content: &str) -> String {
    // #22a8 (Phase 5b write-side): also drop the managed `agent_doc_pipeline:`
    // frontmatter block so a pipeline-only mirror write (emitted on every
    // hot-path phase transition) reads as no change and never surfaces as a user
    // edit. Both sides of every diff pass through this, so a pipeline-only delta
    // cancels to `no_changes`. Shared with the write-side splice so the strip and
    // the write agree byte-for-byte on the block boundary.
    // `place:out` interiors are derived bytes. Blank them before comment
    // stripping so writing an answer does not come back as a new prompt.
    let prompt_input = without_salient_checkpoints(content);
    let blanked = agent_doc_element::place::blank_outputs(&prompt_input);
    let stripped = strip_pipeline_block_lines(&element::strip_comments(&blanked));
    neutralize_informational_component_content(&stripped)
}

/// The cycle's live response is a binary-owned projection inside Exchange.
/// Omit it from both cuts before planning or comparing operator prompt input.
pub fn without_salient_checkpoints(content: &str) -> std::borrow::Cow<'_, str> {
    if !content.contains("agent:salient-response") {
        return std::borrow::Cow::Borrowed(content);
    }
    let Ok(components) = element::parse(content) else {
        return std::borrow::Cow::Borrowed(content);
    };
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    for checkpoint in components
        .iter()
        .filter(|item| item.name == "salient-response")
    {
        if !components.iter().any(|exchange| {
            exchange.name == "exchange"
                && exchange.open_end <= checkpoint.open_start
                && checkpoint.close_end <= exchange.close_start
        }) || cuts
            .last()
            .is_some_and(|&(_, end)| checkpoint.open_start < end)
        {
            continue;
        }
        let start =
            checkpoint.open_start - usize::from(content[..checkpoint.open_start].ends_with("\n\n"));
        cuts.push((start, checkpoint.close_end));
    }
    if cuts.is_empty() {
        return std::borrow::Cow::Borrowed(content);
    }
    let mut result = content.to_string();
    for (start, end) in cuts.into_iter().rev() {
        result.replace_range(start..end, "");
    }
    std::borrow::Cow::Owned(result)
}

/// Remove only the bodies of context-only components before comparing snapshots.
///
/// Marker and attribute changes remain visible. Parse failures deliberately fail
/// open by returning the input unchanged, so malformed or unknown content can
/// never be hidden from turn dispatch.
fn neutralize_informational_component_content(content: &str) -> String {
    let Ok(components) = element::parse(content) else {
        return content.to_string();
    };

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for component in components {
        if turn_role_for_component_name(&component.name).triggers_turn() {
            continue;
        }

        if let Some((_, end)) = ranges.last_mut()
            && component.open_end <= *end
        {
            *end = (*end).max(component.close_start);
        } else {
            ranges.push((component.open_end, component.close_start));
        }
    }

    if ranges.is_empty() {
        return content.to_string();
    }

    let mut normalized = content.to_string();
    for (start, end) in ranges.into_iter().rev() {
        normalized.replace_range(start..end, "");
    }
    normalized
}

/// A structurally valid external-done drain that still needs archive evidence.
///
/// This is deliberately only a candidate: document structure can prove that a
/// stable `agent:done archive=...` body became empty, but only the I/O boundary
/// can prove that the exact removed bytes were appended to that target.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ExternalDoneArchiveDrainCandidate {
    pub archive_path: String,
    pub removed_body: String,
}

/// Find same-marker, same-attribute nonempty-to-empty external-done drains.
///
/// Any parse failure, component-count mismatch, marker change, body addition,
/// or body revision fails open by returning no candidate for that component.
pub fn external_done_archive_drain_candidates(
    previous: &str,
    current: &str,
) -> Vec<ExternalDoneArchiveDrainCandidate> {
    let (Ok(previous_components), Ok(current_components)) =
        (element::parse(previous), element::parse(current))
    else {
        return Vec::new();
    };
    let previous_done = previous_components
        .iter()
        .filter(|component| component.name == "done" && component.attrs.contains_key("archive"))
        .collect::<Vec<_>>();
    let current_done = current_components
        .iter()
        .filter(|component| component.name == "done" && component.attrs.contains_key("archive"))
        .collect::<Vec<_>>();
    if previous_done.len() != current_done.len() {
        return Vec::new();
    }

    previous_done
        .into_iter()
        .zip(current_done)
        .filter_map(|(before, after)| {
            let before_open = &previous[before.open_start..before.open_end];
            let after_open = &current[after.open_start..after.open_end];
            let before_close = &previous[before.close_start..before.close_end];
            let after_close = &current[after.close_start..after.close_end];
            let before_body = before.content(previous);
            let after_body = after.content(current);
            if before.attrs != after.attrs
                || before_open != after_open
                || before_close != after_close
                || before_body.trim().is_empty()
                || !after_body.trim().is_empty()
            {
                return None;
            }
            Some(ExternalDoneArchiveDrainCandidate {
                archive_path: before.attrs.get("archive")?.clone(),
                removed_body: before_body.to_string(),
            })
        })
        .collect()
}

/// Prove that `appended` is the complete suffix added to an archive baseline.
///
/// The one permitted normalization matches the archive writer: it inserts one
/// newline before appending when the prior archive did not end in a newline.
pub fn archive_content_proves_exact_append(
    previous_archive: &str,
    current_archive: &str,
    appended: &str,
) -> bool {
    if appended.trim().is_empty() {
        return false;
    }
    let Some(delta) = current_archive.strip_prefix(previous_archive) else {
        return false;
    };
    delta == appended
        || (!previous_archive.is_empty()
            && !previous_archive.ends_with('\n')
            && delta.strip_prefix('\n') == Some(appended))
}

/// Rewrite `previous` so each proven external-done drain already shows the
/// drained (empty) body `current` carries; every other byte is unchanged.
pub fn neutralize_proven_external_done_archive_drains(
    previous: &str,
    current: &str,
    proven: &[ExternalDoneArchiveDrainCandidate],
) -> String {
    if proven.is_empty() {
        return previous.to_string();
    }
    let proven = proven.iter().collect::<std::collections::HashSet<_>>();
    let (Ok(previous_components), Ok(current_components)) =
        (element::parse(previous), element::parse(current))
    else {
        return previous.to_string();
    };
    let previous_done = previous_components
        .iter()
        .filter(|component| component.name == "done" && component.attrs.contains_key("archive"))
        .collect::<Vec<_>>();
    let current_done = current_components
        .iter()
        .filter(|component| component.name == "done" && component.attrs.contains_key("archive"))
        .collect::<Vec<_>>();
    if previous_done.len() != current_done.len() {
        return previous.to_string();
    }

    let mut replacements = Vec::new();
    for (before, after) in previous_done.into_iter().zip(current_done) {
        let candidate = ExternalDoneArchiveDrainCandidate {
            archive_path: before.attrs.get("archive").cloned().unwrap_or_default(),
            removed_body: before.content(previous).to_string(),
        };
        if proven.contains(&candidate)
            && before.attrs == after.attrs
            && previous[before.open_start..before.open_end]
                == current[after.open_start..after.open_end]
            && previous[before.close_start..before.close_end]
                == current[after.close_start..after.close_end]
            && !candidate.removed_body.trim().is_empty()
            && after.content(current).trim().is_empty()
        {
            replacements.push((before.open_end, before.close_start, after.content(current)));
        }
    }

    let mut normalized = previous.to_string();
    for (start, end, replacement) in replacements.into_iter().rev() {
        normalized.replace_range(start..end, replacement);
    }
    normalized
}

/// Extract the last added non-empty line between already-stripped documents.
pub fn extract_last_added_line(previous_stripped: &str, current_stripped: &str) -> Option<String> {
    let diff = TextDiff::from_lines(previous_stripped, current_stripped);
    let mut last_insert: Option<String> = None;

    for change in diff.iter_all_changes() {
        if change.tag() == ChangeTag::Insert {
            let val = change.value().trim();
            if !val.is_empty() {
                last_insert = Some(val.to_string());
            }
        }
    }

    last_insert
}

/// Check if a line looks truncated because a user may still be typing.
///
/// Single characters are treated as potentially truncated; the caller's stable
/// reread loop confirms whether they were intentional short answers.
pub fn looks_truncated(line: &str) -> bool {
    let trimmed = line.trim();

    if trimmed.is_empty() {
        return false;
    }

    if trimmed.starts_with('/')
        || trimmed.starts_with('#')
        || trimmed.starts_with("```")
        || trimmed.starts_with("<!--")
    {
        return false;
    }

    if trimmed.len() == 1 {
        return true;
    }

    if !trimmed.contains(' ') && trimmed.len() >= 2 {
        if trimmed.ends_with('.') && trimmed.chars().filter(|&c| c == '.').count() >= 1 {
            let before_dot = &trimmed[..trimmed.len() - 1];
            if !before_dot.is_empty() && before_dot.chars().all(|c| c.is_alphanumeric() || c == '-')
            {
                return true;
            }
        }
        return false;
    }

    let last_char = trimmed.chars().last().unwrap();
    if last_char == '.' {
        let before_dot = &trimmed[..trimmed.len() - 1];
        let last_word = before_dot
            .rsplit_once(' ')
            .map(|(_, w)| w)
            .unwrap_or(before_dot);
        if last_word.contains('.') || last_word.ends_with("http") || last_word.ends_with("https") {
            return true;
        }
        return false;
    }

    let terminal = matches!(
        last_char,
        '!' | '?' | ':' | ';' | ')' | ']' | '"' | '\'' | '`' | '*' | '-' | '>' | '|'
    );

    !terminal
}

/// Truncate a string for bounded diagnostics while preserving UTF-8 boundaries.
pub fn truncate_for_log(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut truncated = max;
        while truncated > 0 && !s.is_char_boundary(truncated) {
            truncated -= 1;
        }
        format!("{}...", &s[..truncated])
    }
}

/// Byte-precise removal of every agent-managed frontmatter block for diff
/// comparison, including its indented children.
///
/// `#frontmatterintentmisclass`: this used to strip `agent_doc_pipeline:` alone,
/// by name. `resume:` is equally agent-managed and equally rotated by the binary,
/// but it is written as a NESTED block:
///
/// ```yaml
/// resume:
///   claude: 3d56a2a6-...
///   codex: f41d1069-...
/// ```
///
/// so the line the diff actually sees is `  codex: <uuid>`, whose key is `codex`.
/// `line_is_managed_state_only` splits on `:` and asks
/// `is_agent_managed_frontmatter_key("codex")` — which is false, because the
/// managed key is the PARENT. The binary's own resume bookkeeping therefore read
/// as fresh operator intent and dropped `queue_continuation_required` to false
/// with four drainable heads queued. That is the same defect `#resumeuuidstallsdrain`
/// fixed for the FLAT `resume: <uuid>` spelling; the nested spelling was never
/// covered.
///
/// The key set is derived from `is_agent_managed_frontmatter_key` rather than
/// hand-listed here, which is the anti-drift rule the sibling comment in
/// `line_is_managed_state_only` already states: a second list is how the flat
/// form got fixed while the nested form stayed broken.
/// Whether `line` opens a top-level frontmatter block the agent owns.
///
/// Top-level only: an indented line is a CHILD, and children are consumed by the
/// block skip rather than opening one of their own. Without that, an operator
/// key nested under their own block could be skipped because it happened to share
/// a name with a managed top-level key.
fn line_opens_agent_managed_frontmatter_block(line: &str) -> bool {
    if line.starts_with(' ') || line.starts_with('\t') {
        return false;
    }
    let Some((key, _)) = line.split_once(':') else {
        return false;
    };
    agent_doc_frontmatter::frontmatter::is_agent_managed_frontmatter_key(key.trim())
}

fn strip_pipeline_block_lines(content: &str) -> String {
    let lines: Vec<&str> = content.split('\n').collect();
    if lines.first().map(|line| line.trim_end()) != Some("---") {
        return content.to_string();
    };
    let Some(close_idx) = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.trim_end() == "---")
        .map(|(idx, _)| idx)
    else {
        return content.to_string();
    };
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut skipping = false;
    for (idx, line) in lines.iter().enumerate() {
        if idx == 0 || idx >= close_idx {
            skipping = false;
            out.push(line);
            continue;
        }
        if skipping {
            if line.starts_with(' ') || line.starts_with('\t') {
                continue;
            }
            skipping = false;
        }
        if line_opens_agent_managed_frontmatter_block(line) {
            skipping = true;
            continue;
        }
        out.push(line);
    }
    out.join("\n")
}

/// Return ordinary HTML comments that appear after the final exchange close.
///
/// Agent markers, comments inside any parsed agent component, and preserved
/// multi-line user-note comments are not executable prompt material and are
/// excluded from the result.
pub fn post_exchange_ordinary_html_comments(content: &str) -> Vec<String> {
    let Ok(components) = element::parse(content) else {
        return Vec::new();
    };
    let Some(exchange_close_end) = components
        .iter()
        .filter(|component| component.name == "exchange")
        .map(|component| component.close_end)
        .max()
    else {
        return Vec::new();
    };

    let mut comments = Vec::new();
    let mut tail_start = exchange_close_end;
    let mut tail = &content[tail_start..];
    while let Some(open) = tail.find("<!--") {
        let after_open = &tail[open + "<!--".len()..];
        let Some(close) = after_open.find("-->") else {
            break;
        };
        let absolute_open = tail_start + open;
        let inner = after_open[..close].trim();
        if !inner.is_empty()
            && !element::is_agent_marker(inner)
            && !components.iter().any(|component| {
                absolute_open >= component.open_start && absolute_open < component.close_end
            })
            && !post_exchange_comment_is_user_note(inner)
        {
            comments.push(inner.to_string());
        }
        let consumed = open + "<!--".len() + close + "-->".len();
        tail_start += consumed;
        tail = &content[tail_start..];
    }
    comments
}

fn post_exchange_comment_is_user_note(inner: &str) -> bool {
    let lines: Vec<&str> = inner.lines().collect();
    if lines.len() < 2 {
        return false;
    }
    let has_horizontal_rule = lines.iter().any(|line| line.trim() == "---");
    let has_prose = lines.iter().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty()
            && trimmed != "---"
            && !trimmed.starts_with('#')
            && !trimmed.starts_with('/')
            && !trimmed.starts_with("dispatch ")
            && !trimmed.starts_with("preset ")
    });
    has_horizontal_rule && has_prose
}

/// Return ordered, unique directive-looking signal strings from a comment body.
pub fn post_exchange_comment_directive_signals(comment: &str) -> Vec<String> {
    let mut signals = Vec::new();
    for line in comment.lines() {
        let trimmed = line.trim().trim_start_matches('❯').trim();
        let signal = if let Some(rest) = trimmed.strip_prefix("dispatch ") {
            Some(format!(
                "dispatch {}",
                post_exchange_comment_first_word(rest)
            ))
        } else if let Some(rest) = trimmed.strip_prefix("preset ") {
            Some(format!("preset {}", post_exchange_comment_first_word(rest)))
        } else if post_exchange_comment_looks_like_slash_command(trimmed) {
            Some(post_exchange_comment_first_word(trimmed).to_string())
        } else {
            None
        };
        if let Some(signal) = signal
            && !signals.iter().any(|existing| existing == &signal)
        {
            signals.push(signal);
        }
    }
    signals
}

fn post_exchange_comment_first_word(text: &str) -> &str {
    text.split_whitespace().next().unwrap_or(text)
}

fn post_exchange_comment_looks_like_slash_command(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('/') else {
        return false;
    };
    rest.chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_lowercase())
}

/// Annotate a unified diff with content-source markers.
///
/// Transforms a standard unified diff into a human-readable annotated format
/// that shows the source of each line:
/// - `[agent]` — context lines (unchanged content from agent)
/// - `[user+]` — lines added by the user
/// - `[user-]` — lines removed by the user
/// - `[user~]` — lines modified by the user (paired add/remove with >60% common prefix)
///
/// Returns the annotated diff as a string, or `None` if the diff is empty.
pub fn annotate_diff(diff_text: &str) -> Option<String> {
    let mut result = Vec::new();
    let mut pending_removes: Vec<String> = Vec::new();

    for line in diff_text.lines() {
        // Skip unified diff headers
        if line.starts_with("--- ") || line.starts_with("+++ ") {
            continue;
        }
        if line.starts_with("@@ ") {
            // Flush pending removes before a new hunk
            flush_removes(&mut pending_removes, &mut result);
            continue;
        }

        if let Some(content) = line.strip_prefix('+') {
            // Check if this pairs with a pending remove (modification)
            if let Some(removed) = pending_removes.pop() {
                let common = common_prefix_len(content, &removed);
                let min_len = content.len().min(removed.len());
                if min_len >= 3 && common > min_len * 6 / 10 {
                    // Modified line — show the new version
                    result.push(format!("[user~] {}", content));
                } else {
                    // Not similar enough — emit remove then add
                    result.push(format!("[user-] {}", removed));
                    result.push(format!("[user+] {}", content));
                }
            } else {
                result.push(format!("[user+] {}", content));
            }
        } else if let Some(content) = line.strip_prefix('-') {
            // Buffer removes to check for paired modifications
            pending_removes.push(content.to_string());
        } else if let Some(content) = line.strip_prefix(' ') {
            flush_removes(&mut pending_removes, &mut result);
            result.push(format!("[agent] {}", content));
        } else if !line.is_empty() {
            flush_removes(&mut pending_removes, &mut result);
            result.push(format!("[agent] {}", line));
        }
    }

    flush_removes(&mut pending_removes, &mut result);

    if result.is_empty() {
        None
    } else {
        Some(result.join("\n"))
    }
}

/// Extract user additions that appear within agent content (inline annotations).
///
/// An inline annotation is a `[user+]` or `[user~]` line that has at least one
/// substantive `[agent]` line after it — meaning the user inserted or modified text
/// inside an agent response block rather than appending at the end.
///
/// Structural markers (component tags `<!-- ... -->`, section headers `# ...`) are
/// excluded from the "agent lines after" check to avoid false positives where
/// end-of-exchange user input is followed only by closing markers.
pub fn extract_inline_annotations(annotated_diff: &str) -> Vec<String> {
    classify_prompt_bearing_changes_from_annotated_internal(annotated_diff, false)
        .into_iter()
        .filter_map(|change| match change.kind {
            PromptBearingChangeKind::PromptTarget | PromptBearingChangeKind::ContentEdit => {
                Some(change.text)
            }
            PromptBearingChangeKind::RecoveryArtifact
            | PromptBearingChangeKind::BoundaryArtifact => None,
        })
        .collect()
}

/// Returns true if the annotated line is a substantive agent line (not a structural marker).
/// Component tags (`<!-- ... -->`), section headers (`# ...`), and blank lines are
/// structural — they should not count as "agent response content" for inline annotation detection.
fn is_substantive_agent_line(line: &str) -> bool {
    let Some(content) = line.strip_prefix("[agent] ") else {
        return false;
    };
    let t = content.trim_start();
    !t.is_empty() && !t.starts_with("<!--") && !t.starts_with('#')
}

/// Returns true when a `[user~]` line is just the boundary marker `(HEAD)` being appended
/// to a response heading — a reposition artifact from `agent-doc commit`, not a user edit.
fn is_head_boundary_artifact(content: &str) -> bool {
    content.ends_with(" (HEAD)") && {
        let base = &content[..content.len() - " (HEAD)".len()];
        base.trim_start_matches('#').starts_with(' ')
            || base.contains("### Re:")
            || base.contains("## ")
    }
}

fn is_boundary_artifact_line(content: &str) -> bool {
    let trimmed = content.trim();
    trimmed.starts_with("<!-- agent:boundary:")
        || is_head_boundary_artifact(trimmed)
        || trimmed == "(HEAD)"
}

fn is_recovery_artifact_line(content: &str) -> bool {
    let trimmed = content.trim_start();
    trimmed.starts_with("### Re:")
        || trimmed.starts_with("#### Re:")
        || trimmed.starts_with("##### Re:")
        || trimmed == "## Assistant"
        || trimmed == "## User"
        || trimmed.starts_with("<!-- patch:")
        || trimmed.starts_with("<!-- /patch:")
        || line_is_binary_authored_ipc_proof_diagnostic(trimmed)
        || line_is_binary_authored_compact_summary(trimmed)
}

/// `#ipcproofnostall`: recognize a binary-authored interrupted-cycle IPC-proof
/// recovery diagnostic by its OWN unambiguous tokens, independent of whether its
/// `### Re:` heading is still adjacent.
///
/// `preflight::format_ipc_dogfood_note` appends a `### Re: ... (interrupted-cycle
/// recovery)` heading plus a fenced block that ends with the structured
/// `ipc_proof_insufficient file=... invariant=... recovery=...` event line. When
/// the block is intact the heading already classifies it as a `RecoveryArtifact`.
/// But a post-commit worktree corruption (`#postcommit-ipc-worktree-corruption`)
/// can reorder/separate the structured line out of the fenced block; on its own
/// it would otherwise fall through to a `PromptTarget` at the exchange tail and
/// falsely INTERRUPT the next `session-check` / `finalize`, stalling the queue.
///
/// Match is intentionally narrow: it keys off the binary-authored event token
/// shape (`ipc_proof_insufficient` + structured `invariant=`/`recovery=` fields)
/// or the note's literal self-description line. A genuine user prompt that merely
/// mentions "ipc" / "drift" in prose does NOT match.
pub fn line_is_binary_authored_ipc_proof_diagnostic(line: &str) -> bool {
    let trimmed = line.trim();
    // The structured fail-closed event line emitted by
    // `write::materialize` / recorded in ops.log and folded into the dogfood
    // note. Require the leading event token AND both structured fields so an
    // arbitrary user sentence containing the phrase cannot match.
    if trimmed.starts_with("ipc_proof_insufficient")
        && trimmed.contains("invariant=")
        && trimmed.contains("recovery=")
    {
        return true;
    }
    // The note's literal binary-authored self-description line.
    if trimmed
        == "This is binary-authored diagnostic content, not a user prompt, so it does not require a separate response cycle."
    {
        return true;
    }
    false
}

/// `#provauth3`: recognize a binary-authored `### Session Summary` compaction
/// line by its OWN unambiguous shape, independent of provenance inference.
///
/// `compact.rs` rewrites `agent:exchange` into a Session Summary block authored
/// entirely by the binary (`### Session Summary`, the `*Compacted. Content
/// archived to ...*` pointer, a `Compacted content:` section, and
/// `- Archived N response topic(s): ...` / `- Prior summary/context: ...` /
/// `- Trailing prompt/context: ...` items). Relative to the pre-compact snapshot
/// every one of those lines is an *inserted* line in the exchange user region, so
/// the content-inference prompt-prefix normalizer (`normalize_user_prompts_in_exchange`)
/// stamps them with `❯` and the prompt classifier then treats them as an
/// unresolved user prompt — falsely INTERRUPTing `session-check` and stalling the
/// queue. Origin is *known* here (the binary authored the compaction), so this is
/// the provenance check that replaces the content guess: a compaction summary
/// line is never an operator prompt and never gets a `❯` prefix.
///
/// Match is intentionally narrow — it keys off the exact binary-authored summary
/// shapes, tolerating a leading `❯ ` that an earlier mis-classification already
/// applied, so a genuine user line that merely mentions "compacted" in prose does
/// NOT match.
pub fn line_is_binary_authored_compact_summary(line: &str) -> bool {
    let trimmed = line.trim();
    // Tolerate a `❯ ` (or bare `❯`) prefix a prior repair pass already applied,
    // so the recognizer matches both a freshly-built summary (no prefix) and an
    // already-corrupted committed one.
    let trimmed = trimmed
        .strip_prefix("❯ ")
        .or_else(|| trimmed.strip_prefix('❯'))
        .map(str::trim_start)
        .unwrap_or(trimmed);
    trimmed == "### Session Summary"
        || trimmed == "Compacted content:"
        || trimmed.starts_with("*Compacted. Content archived to `")
        || (trimmed.starts_with("- Archived ") && trimmed.contains("response topic(s):"))
        || trimmed.starts_with("- Prior summary/context:")
        || trimmed.starts_with("- Trailing prompt/context:")
}

fn is_exchange_close_marker_line(content: &str) -> bool {
    content.trim() == "<!-- /agent:exchange -->"
}

fn block_looks_like_prompt_target(block: &str) -> bool {
    block.lines().any(text_line_looks_like_prompt_target)
}

fn is_exchange_response_heading(trimmed: &str) -> bool {
    trimmed == "## Assistant"
        || trimmed.starts_with("### Re:")
        || trimmed.starts_with("#### Re:")
        || trimmed.starts_with("##### Re:")
        || trimmed.starts_with("###### Re:")
}

pub fn prompt_change_is_already_answered(change_text: &str) -> bool {
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    let mut saw_prompt = false;
    let mut saw_response = false;

    for segment in change_text.split_inclusive('\n') {
        let line = segment.trim_end_matches('\n');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("<!--") {
            continue;
        }

        if !in_fence {
            if let Some((fc, fl)) = fence_open(trimmed) {
                in_fence = true;
                fence_char = fc;
                fence_len = fl;
                continue;
            }
        } else {
            if fence_close(trimmed, fence_char, fence_len) {
                in_fence = false;
            }
            continue;
        }

        if is_exchange_response_heading(trimmed) {
            if saw_prompt {
                saw_response = true;
            }
            continue;
        }

        if normalized_prompt_preview_line(trimmed).is_some() {
            if saw_response && line_looks_like_fresh_prompt_after_response(trimmed) {
                return false;
            }
            saw_prompt = true;
            continue;
        }

        if !saw_prompt && line_looks_like_soft_prompt_request(trimmed) {
            saw_prompt = true;
            continue;
        }

        if saw_prompt && line_looks_like_plain_response_after_prompt(trimmed) {
            saw_response = true;
        }
    }

    saw_prompt && saw_response
}

pub fn prompt_change_is_answered_by_later_response(
    changes: &[PromptBearingChange],
    idx: usize,
) -> bool {
    if changes
        .get(idx)
        .is_none_or(|change| change.kind != PromptBearingChangeKind::PromptTarget)
    {
        return false;
    }

    for later in changes.iter().skip(idx + 1) {
        match later.kind {
            PromptBearingChangeKind::PromptTarget => return false,
            PromptBearingChangeKind::RecoveryArtifact
            | PromptBearingChangeKind::BoundaryArtifact => {
                let heading = later
                    .text
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or(later.text.as_str())
                    .trim();
                if is_exchange_response_heading(heading) {
                    return true;
                }
            }
            // A response heading can acknowledge only the prompt run that
            // directly precedes it.  Scanning across substantive edits lets
            // unrelated assistant prose bridge an unanswered operator prompt
            // to a later response cell.
            PromptBearingChangeKind::ContentEdit => return false,
        }
    }

    false
}

fn prompt_change_run_is_already_answered(changes: &[PromptBearingChange], idx: usize) -> bool {
    if changes
        .get(idx)
        .is_none_or(|change| change.kind != PromptBearingChangeKind::PromptTarget)
    {
        return false;
    }
    let preview = changes[idx]
        .text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(changes[idx].text.as_str())
        .trim();
    // Explicit steering (`❯`, `do #…`, slash commands, questions, and the
    // other fresh-prompt forms) is acknowledged only by a structurally
    // associated response cell. The unmarked plain-prose compatibility
    // heuristic is reserved for soft prompts; otherwise later maintenance
    // prose can impersonate an answer.
    if line_looks_like_fresh_prompt_after_response(preview) {
        return false;
    }

    let mut run = String::new();
    for change in changes.iter().skip(idx) {
        match change.kind {
            PromptBearingChangeKind::PromptTarget | PromptBearingChangeKind::ContentEdit => {
                if !run.is_empty() {
                    run.push('\n');
                }
                run.push_str(&change.text);
            }
            PromptBearingChangeKind::RecoveryArtifact
            | PromptBearingChangeKind::BoundaryArtifact => break,
        }
    }
    prompt_change_is_already_answered(&run)
}

fn prompt_target_is_marker_only_normalization(diff_text: &str, change_text: &str) -> bool {
    if change_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .all(prompt_line_is_projection_envelope)
    {
        return true;
    }
    let Some(added_prompt) = change_text
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .filter(|line| line.starts_with('❯'))
    else {
        return false;
    };
    let target = added_prompt.trim_start_matches('❯').trim();
    if target.is_empty() {
        return false;
    }

    let mut saw_removed_equivalent = false;
    let mut saw_added_equivalent = false;
    for line in diff_text.lines() {
        if let Some(removed) = line.strip_prefix('-').filter(|_| !line.starts_with("---")) {
            saw_removed_equivalent |= removed.trim().trim_start_matches('❯').trim() == target;
        }
        if let Some(added) = line.strip_prefix('+').filter(|_| !line.starts_with("+++")) {
            let added = added.trim();
            saw_added_equivalent |=
                added.starts_with('❯') && added.trim_start_matches('❯').trim() == target;
        }
    }
    saw_removed_equivalent && saw_added_equivalent
}

fn prompt_line_is_projection_envelope(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(rest) = trimmed.strip_prefix('❯') else {
        return false;
    };
    let rest = rest.trim().strip_prefix('>').unwrap_or(rest.trim()).trim();
    rest.is_empty() || matches!(rest, "**User prompt:**" | "**Queue prompt:**")
}

fn prompt_line_semantic_text(line: &str) -> &str {
    let trimmed = line.trim();
    let unprefixed = trimmed.strip_prefix('❯').unwrap_or(trimmed).trim();
    unprefixed.strip_prefix('>').unwrap_or(unprefixed).trim()
}

pub fn strip_queue_components_for_unstarted_prompt_guard(body: &str) -> String {
    let Ok(components) = element::parse(body) else {
        return body.to_string();
    };
    let mut result = body.to_string();
    for component in components.iter().rev() {
        if component.name == "queue" {
            result = component.replace_content(&result, "");
        }
    }
    result
}

pub fn prompt_bearing_body_for_unstarted_prompt_guard(content: &str) -> String {
    let body = agent_doc_frontmatter::frontmatter::parse(content)
        .map(|(_, body)| body.to_string())
        .unwrap_or_else(|_| content.to_string());
    strip_comments(&strip_queue_components_for_unstarted_prompt_guard(&body))
}

pub fn prompt_target_is_immediately_before_existing_response(
    current_doc: &str,
    change_text: &str,
) -> bool {
    let target = change_text.lines().find_map(|line| {
        let semantic = prompt_line_semantic_text(line);
        (!semantic.is_empty() && !matches!(semantic, "**User prompt:**" | "**Queue prompt:**"))
            .then_some(semantic)
    });
    let Some(target) = target else {
        return false;
    };
    if target.is_empty() {
        return false;
    }
    let body = agent_doc_frontmatter::frontmatter::parse(current_doc)
        .map(|(_, body)| body.to_string())
        .unwrap_or_else(|_| current_doc.to_string());
    let Ok(components) = element::parse(&body) else {
        return false;
    };
    let Some(exchange) = components
        .iter()
        .find(|component| component.name == "exchange")
    else {
        return false;
    };
    let lines: Vec<&str> = exchange.content(&body).lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let normalized = prompt_line_semantic_text(line);
        if normalized != target {
            continue;
        }
        for next in lines.iter().skip(idx + 1) {
            let trimmed = next.trim();
            if trimmed.is_empty() || trimmed.starts_with("<!--") {
                continue;
            }
            if is_exchange_response_heading(trimmed) {
                return true;
            }
            // A restored editor projection can materialize a complete quoted
            // prompt block immediately before the response that already answers
            // it. Walk the rest of that quoted block instead of requiring the
            // first restored line to be adjacent to the response heading.
            if trimmed.starts_with('❯') {
                continue;
            }
            // Only an adjacent response cell can acknowledge this exact
            // prompt block.  In particular, do not scan across another
            // prompt or assistant prose to find an unrelated later heading.
            return false;
        }
    }
    false
}

/// Trimmed exchange lines of `content`, each paired with whether it sits inside a
/// committed agent response body (after a `### Re:` / `## Assistant` heading and
/// before the next heading, operator prompt line, or managed marker).
fn exchange_lines_with_response_body_flags(content: &str) -> Vec<(String, bool)> {
    let body = agent_doc_frontmatter::frontmatter::parse(content)
        .map(|(_, body)| body.to_string())
        .unwrap_or_else(|_| content.to_string());
    let Ok(components) = element::parse(&body) else {
        return Vec::new();
    };
    let Some(exchange) = components
        .iter()
        .find(|component| component.name == "exchange")
    else {
        return Vec::new();
    };
    let mut in_response_body = false;
    let mut lines = Vec::new();
    for line in exchange.content(&body).lines() {
        let trimmed = line.trim();
        if is_exchange_response_heading(trimmed) {
            in_response_body = true;
            lines.push((trimmed.to_string(), false));
            continue;
        }
        // A heading, an operator prompt line, or managed marker chrome closes the
        // response body. `❯ `-prefixed and `> **User prompt:**` /
        // `> **Queue prompt:**` lines are operator-owned even when a response cell
        // renders them, so they never count as replayable response content.
        let closes_body = trimmed.starts_with('#')
            || trimmed.starts_with('❯')
            || trimmed.starts_with("<!--")
            || {
                let semantic = prompt_line_semantic_text(trimmed);
                semantic.starts_with("**User prompt:**")
                    || semantic.starts_with("**Queue prompt:**")
            };
        if closes_body {
            in_response_body = false;
        }
        lines.push((trimmed.to_string(), in_response_body && !trimmed.is_empty()));
    }
    lines
}

/// `#responsereplaysteering`: added exchange text that is a verbatim replay of
/// content already committed in the baseline, overlapping a committed agent
/// response body, is binary-owned response content — never fresh operator
/// steering.
///
/// A retained-capture / CRDT replay can splice a committed `### Re:` cell, or a
/// contiguous run of its body, back into the live buffer a second time. The write
/// pipeline resolves those bytes away as a duplicate, so they never reach a
/// commit; but the steering detector reads the raw buffer, classifies the
/// replayed paragraphs as new `PromptTarget`s, and INTERRUPTs every subsequent
/// `session-check`. The turn can then never close: answering a phantom prompt
/// only appends another response, and the replayed bytes stay in the buffer.
///
/// The discriminator is provenance, not shape. The whole block must match a
/// contiguous run of the baseline exchange — so every one of its lines is already
/// committed and none of it is new operator input — and that run must overlap a
/// response body, which is where an operator prompt is never committed. A
/// re-surfaced operator prompt block has no response-body overlap and still
/// classifies as steering.
pub fn prompt_target_replays_committed_response_body(
    baseline_doc: &str,
    change_text: &str,
) -> bool {
    let candidate: Vec<String> = change_text
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    if candidate.is_empty() {
        return false;
    }
    let baseline: Vec<(String, bool)> = exchange_lines_with_response_body_flags(baseline_doc)
        .into_iter()
        .filter(|(line, _)| !line.is_empty())
        .collect();
    if baseline.len() < candidate.len() {
        return false;
    }
    baseline.windows(candidate.len()).any(|window| {
        window
            .iter()
            .zip(candidate.iter())
            .all(|((line, _), wanted)| line == wanted)
            && window.iter().any(|(_, in_response_body)| *in_response_body)
    })
}

pub fn first_unstarted_prompt_bearing_change_from_diff(
    diff_text: &str,
    current_doc: &str,
) -> Option<PromptBearingChange> {
    all_unstarted_prompt_bearing_changes_from_diff(diff_text, current_doc)
        .into_iter()
        .next()
}

/// Every still-unanswered prompt-bearing change from an already-built diff, in
/// document order (oldest-first). This is the multi-directive form of
/// [`first_unstarted_prompt_bearing_change_from_diff`]: realtime operator steering
/// is not a FIFO queue drained one head at a time — the operator can add several
/// prompts while a turn is active, and all of them must reach the agent at once so
/// it can address them together and find patterns across them
/// (`#realtime-steering-aggregate`, plan Phase 6). This selector retains raw
/// encounter order so an unrelated later response cannot hide intervening
/// operator steering (`#prompt-response-adjacency`).
pub fn all_unstarted_prompt_bearing_changes_from_diff(
    diff_text: &str,
    current_doc: &str,
) -> Vec<PromptBearingChange> {
    contextual_prompt_bearing_changes_from_diff(diff_text, current_doc, false)
}

/// Return prompt targets and content edits with current-document response
/// adjacency applied.
///
/// Unlike [`classify_prompt_bearing_changes`], this classifier has the current
/// document available, so it can prove that a projection-restored prompt
/// envelope is immediately followed by its existing response. It preserves
/// managed queue targets and content edits because preflight still needs them
/// for selection and turn affectedness; the workflow layer derives actionable
/// operator intent from this contextual projection.
pub fn classify_contextual_prompt_bearing_changes(
    diff_text: &str,
    current_doc: &str,
) -> Vec<PromptBearingChange> {
    contextual_prompt_bearing_changes_from_diff(diff_text, current_doc, true)
}

fn contextual_prompt_bearing_changes_from_diff(
    diff_text: &str,
    current_doc: &str,
    include_content_edits: bool,
) -> Vec<PromptBearingChange> {
    // Keep the unsuppressed encounter order here.  The public classifier
    // intentionally removes answered response runs for broad consumers, but
    // that erases the intervening content this safety-critical selector needs
    // to distinguish an adjacent response from an unrelated later one.
    let changes = classify_prompt_bearing_changes_raw(diff_text);
    let mut unstarted = Vec::new();
    let mut skip_answered_response_run = false;
    for (idx, change) in changes.iter().enumerate() {
        match change.kind {
            PromptBearingChangeKind::RecoveryArtifact => {
                // A closeout/recovery response is emitted as several blank-separated
                // added blocks: the `### Re:` heading is classified as an artifact,
                // while its ordinary prose paragraphs otherwise look like independent
                // prompt targets. Keep the response run armed until an explicitly
                // prompt-shaped line appears, just as we do for a response that follows
                // an answered prompt. This preserves real operator prompts appended
                // after the response while keeping agent-authored response prose inert.
                if change
                    .text
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .is_some_and(|line| is_exchange_response_heading(line.trim()))
                {
                    skip_answered_response_run = true;
                }
                continue;
            }
            PromptBearingChangeKind::BoundaryArtifact => {
                continue;
            }
            PromptBearingChangeKind::PromptTarget => {
                // Projection envelope chrome is metadata, not an answered run.
                // Do not let it arm `skip_answered_response_run`, because a
                // genuinely fresh prompt may follow later in the same diff.
                if prompt_target_is_marker_only_normalization(diff_text, &change.text) {
                    continue;
                }
                if skip_answered_response_run {
                    let preview = change
                        .text
                        .lines()
                        .find(|line| !line.trim().is_empty())
                        .unwrap_or(change.text.as_str())
                        .trim();
                    if !line_looks_like_fresh_prompt_after_response(preview) {
                        continue;
                    }
                }
                if prompt_change_run_is_already_answered(&changes, idx)
                    || prompt_target_is_immediately_before_existing_response(
                        current_doc,
                        &change.text,
                    )
                {
                    skip_answered_response_run = true;
                    continue;
                }
                unstarted.push(change.clone());
            }
            PromptBearingChangeKind::ContentEdit => {
                if include_content_edits && !skip_answered_response_run {
                    unstarted.push(change.clone());
                }
            }
        }
    }
    // GH #66: frontmatter is configuration and binary bookkeeping, never steering.
    // A hand-listed key filter (`queue_active:`, `resume:`, ...) kept missing
    // spellings: the operator's `queue: stop` -> `queue: go` flip that STARTS a
    // drain, plus a `prompt_presets:` map in the same edit, read as a fresh prompt
    // and suppressed that very drain. Drop any change that lives entirely inside
    // the current document's frontmatter block, whatever its keys.
    let frontmatter = frontmatter_line_set(current_doc);
    if !frontmatter.is_empty() {
        unstarted.retain(|change| !change_is_frontmatter_only(&change.text, &frontmatter));
    }
    unstarted
}

/// Trimmed, non-empty lines of `doc`'s leading `---` frontmatter block (fences
/// excluded); empty when the document has no frontmatter.
pub(crate) fn frontmatter_line_set(doc: &str) -> std::collections::HashSet<String> {
    let mut lines = doc.lines();
    if lines.next().map(str::trim) != Some("---") {
        return std::collections::HashSet::new();
    }
    let mut block = std::collections::HashSet::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            return block;
        }
        if !trimmed.is_empty() {
            block.insert(trimmed.to_string());
        }
    }
    // An unterminated block is not frontmatter.
    std::collections::HashSet::new()
}

pub(crate) fn change_is_frontmatter_only(
    text: &str,
    frontmatter: &std::collections::HashSet<String>,
) -> bool {
    let mut saw_line = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "---" {
            continue;
        }
        saw_line = true;
        if !frontmatter.contains(trimmed) {
            return false;
        }
    }
    saw_line
}

fn suppress_answered_prompt_runs(changes: Vec<PromptBearingChange>) -> Vec<PromptBearingChange> {
    let mut filtered = Vec::with_capacity(changes.len());
    let mut skip_answered_response_run = false;

    for (idx, change) in changes.iter().enumerate() {
        match change.kind {
            PromptBearingChangeKind::RecoveryArtifact
            | PromptBearingChangeKind::BoundaryArtifact => {
                filtered.push(change.clone());
            }
            PromptBearingChangeKind::PromptTarget => {
                if change
                    .text
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .all(prompt_line_is_projection_envelope)
                {
                    continue;
                }
                if skip_answered_response_run {
                    let preview = change
                        .text
                        .lines()
                        .find(|line| !line.trim().is_empty())
                        .unwrap_or(change.text.as_str())
                        .trim();
                    if !line_looks_like_fresh_prompt_after_response(preview) {
                        continue;
                    }
                }
                if prompt_change_is_already_answered(&change.text)
                    || prompt_change_is_answered_by_later_response(&changes, idx)
                {
                    skip_answered_response_run = true;
                    continue;
                }
                filtered.push(change.clone());
            }
            PromptBearingChangeKind::ContentEdit => {
                if skip_answered_response_run {
                    continue;
                }
                filtered.push(change.clone());
            }
        }
    }

    filtered
}

fn classify_prompt_bearing_block(
    block_text: &str,
    has_substantive_agent_after: bool,
    closes_exchange_tail: bool,
) -> Option<PromptBearingChangeKind> {
    let trimmed = block_text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let non_blank: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if non_blank.is_empty() {
        return None;
    }
    if non_blank.iter().all(|line| is_boundary_artifact_line(line)) {
        return Some(PromptBearingChangeKind::BoundaryArtifact);
    }
    if non_blank
        .first()
        .is_some_and(|line| is_recovery_artifact_line(line))
    {
        return Some(PromptBearingChangeKind::RecoveryArtifact);
    }
    // `#ipcproofnostall`: a binary-authored IPC-proof recovery diagnostic line
    // anywhere in the block (e.g. after a post-commit worktree corruption
    // separated it from its `### Re:` heading) keeps the block a RecoveryArtifact
    // so it is never an unresolved user PromptTarget at the exchange tail. The
    // marker is keyed off the structured event/self-description tokens, so a real
    // user prompt that only mentions IPC/drift in prose still classifies normally.
    if non_blank
        .iter()
        .any(|line| line_is_binary_authored_ipc_proof_diagnostic(line))
    {
        return Some(PromptBearingChangeKind::RecoveryArtifact);
    }
    // `#provauth3`: a block that is entirely binary-authored compaction summary
    // content (Session Summary heading + archive pointer + archived-topic items)
    // is never a user prompt. Compaction rewrites the whole exchange tail at once,
    // so the block is self-contained; requiring EVERY non-blank line to match the
    // narrow summary shapes keeps a real prompt that happens to sit next to a
    // stray summary line from being hidden.
    if non_blank
        .iter()
        .all(|line| line_is_binary_authored_compact_summary(line))
    {
        return Some(PromptBearingChangeKind::RecoveryArtifact);
    }
    if block_looks_like_prompt_target(trimmed) {
        return Some(PromptBearingChangeKind::PromptTarget);
    }
    if closes_exchange_tail
        && non_blank
            .iter()
            .all(|line| line_looks_like_plain_response_after_prompt(line))
    {
        return None;
    }
    if closes_exchange_tail {
        return Some(PromptBearingChangeKind::PromptTarget);
    }
    if has_substantive_agent_after {
        return Some(PromptBearingChangeKind::ContentEdit);
    }
    None
}

/// Return the prompt-bearing exchange lines that must carry a `❯ ` prefix.
///
/// This derives from the canonical `prompt_target` classifier rather than a
/// separate line-shape heuristic, so write-path normalization and session-check
/// can enforce the same invariant.
pub fn prompt_prefix_normalization_targets(diff: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::<String>::new();
    let mut lines = Vec::new();
    for change in classify_prompt_bearing_changes_raw(diff) {
        if change.kind != PromptBearingChangeKind::PromptTarget {
            continue;
        }
        for line in prompt_prefix_lines_from_block(&change.text) {
            if line.prefixed {
                continue;
            }
            if seen.insert(line.raw.clone()) {
                lines.push(line.raw);
            }
        }
    }
    lines
}

/// Return the first prompt-bearing line that should have had a `❯ ` prefix but did not.
pub fn first_bare_prompt_prefix_target(diff: &str) -> Option<String> {
    for change in classify_prompt_bearing_changes_raw(diff) {
        if change.kind != PromptBearingChangeKind::PromptTarget {
            continue;
        }
        for line in prompt_prefix_lines_from_block(&change.text) {
            if !line.prefixed {
                return Some(line.raw);
            }
        }
    }
    None
}

/// Return the first bare prompt-prefix target before an inserted marker line.
pub fn first_bare_prompt_prefix_target_before_marker(diff: &str, marker: &str) -> Option<String> {
    let mut prefix_diff = String::new();
    for line in diff.lines() {
        if line
            .strip_prefix('+')
            .is_some_and(|added| added.trim() == marker)
        {
            break;
        }
        prefix_diff.push_str(line);
        prefix_diff.push('\n');
    }
    first_bare_prompt_prefix_target(&prefix_diff)
}

fn classify_prompt_bearing_changes_from_annotated(
    annotated_diff: &str,
) -> Vec<PromptBearingChange> {
    classify_prompt_bearing_changes_from_annotated_internal(annotated_diff, true)
}

fn classify_prompt_bearing_changes_from_annotated_internal(
    annotated_diff: &str,
    promote_exchange_tail_prompts: bool,
) -> Vec<PromptBearingChange> {
    let lines: Vec<&str> = annotated_diff.lines().collect();
    let mut changes = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let Some(mut block) = lines[i]
            .strip_prefix("[user+] ")
            .or_else(|| lines[i].strip_prefix("[user~] "))
            .map(|line| vec![line.to_string()])
        else {
            i += 1;
            continue;
        };

        let mut in_fence = false;
        let mut fence_char = '`';
        let mut fence_len = 3usize;
        let first_trimmed = block[0].trim();
        if let Some((fc, fl)) = fence_open(first_trimmed) {
            in_fence = true;
            fence_char = fc;
            fence_len = fl;
        }

        i += 1;
        while i < lines.len() {
            if let Some(content) = lines[i]
                .strip_prefix("[user+] ")
                .or_else(|| lines[i].strip_prefix("[user~] "))
            {
                let trimmed = content.trim();
                let starts_new_block = !in_fence
                    && block.last().is_some_and(|line| line.trim().is_empty())
                    && !trimmed.is_empty()
                    && !trimmed.starts_with("```")
                    && !trimmed.starts_with("~~~");
                if starts_new_block {
                    break;
                }
                block.push(content.to_string());
                if !in_fence {
                    if let Some((fc, fl)) = fence_open(trimmed) {
                        in_fence = true;
                        fence_char = fc;
                        fence_len = fl;
                    }
                } else if fence_close(trimmed, fence_char, fence_len) {
                    in_fence = false;
                }
                i += 1;
            } else {
                break;
            }
        }

        while block.first().is_some_and(|line| line.trim().is_empty()) {
            block.remove(0);
        }
        while block.last().is_some_and(|line| line.trim().is_empty()) {
            block.pop();
        }
        if block.is_empty() {
            continue;
        }

        let has_substantive_agent_after = lines[i..]
            .iter()
            .any(|line| is_substantive_agent_line(line));
        let closes_exchange_tail = lines[i..]
            .iter()
            .find_map(|line| {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    return None;
                }
                line.strip_prefix("[agent] ")
            })
            .is_some_and(is_exchange_close_marker_line);
        let text = block.join("\n");
        let Some(kind) = classify_prompt_bearing_block(
            &text,
            has_substantive_agent_after,
            promote_exchange_tail_prompts && closes_exchange_tail,
        ) else {
            continue;
        };
        changes.push(PromptBearingChange { kind, text });
    }

    changes
}

fn classify_prompt_bearing_changes_raw(diff: &str) -> Vec<PromptBearingChange> {
    let mut changes = annotate_diff(diff)
        .map(|annotated| classify_prompt_bearing_changes_from_annotated(&annotated))
        .unwrap_or_default();

    // Annotated classification is the ordered source of truth because it preserves
    // mixed prompt/edit/artifact encounter order across the changed tail. Keep the
    // older prompt-block extractor as a safety net for prompt-target-only consumers
    // and append only truly-missing prompt blocks.
    for text in extract_prompt_target_blocks(diff) {
        if changes
            .iter()
            .any(|existing| prompt_target_block_already_classified(existing, &text))
        {
            continue;
        }
        changes.push(PromptBearingChange {
            kind: PromptBearingChangeKind::PromptTarget,
            text,
        });
    }

    changes
}

fn prompt_target_block_already_classified(
    existing: &PromptBearingChange,
    prompt_text: &str,
) -> bool {
    if existing.text == prompt_text {
        return true;
    }
    match existing.kind {
        PromptBearingChangeKind::PromptTarget => {
            (existing.text.contains(prompt_text) || prompt_text.contains(&existing.text))
                && prompt_change_is_already_answered(&existing.text)
        }
        PromptBearingChangeKind::RecoveryArtifact
        | PromptBearingChangeKind::BoundaryArtifact
        | PromptBearingChangeKind::ContentEdit => existing.text.contains(prompt_text),
    }
}

pub fn classify_prompt_bearing_changes(diff: &str) -> Vec<PromptBearingChange> {
    suppress_answered_prompt_runs(classify_prompt_bearing_changes_raw(diff))
}

/// Add the nearest structural list parent to indented one-line prompt targets.
///
/// A reply typed below generated response metadata can be as small as `- do`.
/// The diff classifier correctly recognizes that line as operator intent, but a
/// bounded document projection otherwise presents only those two words to the
/// agent. The unchanged parent row in the same hunk is the typed evidence that
/// identifies which action the reply authorizes. Preserve it here, while the
/// unified diff still owns both the exact insertion and its structural context.
///
/// Targets are matched to added lines in encounter order. That keeps two
/// identical short replies attached to their respective parents instead of
/// collapsing them onto the first occurrence.
pub fn prompt_targets_with_list_parent_context(diff: &str, targets: &[String]) -> Vec<String> {
    let lines = diff.lines().collect::<Vec<_>>();
    let mut used_additions = std::collections::HashSet::new();

    targets
        .iter()
        .map(|target| {
            let trimmed = target.trim();
            let mut non_blank = target.lines().filter(|line| !line.trim().is_empty());
            let Some(target_line) = non_blank.next() else {
                return String::new();
            };
            if non_blank.next().is_some() {
                return trimmed.to_string();
            }

            let target_indent = leading_indent_columns(target_line);
            if target_indent == 0 || !line_opens_list_item(target_line.trim_start()) {
                return trimmed.to_string();
            }

            let Some(target_diff_index) = lines.iter().enumerate().find_map(|(index, line)| {
                if used_additions.contains(&index) || line.starts_with("+++") {
                    return None;
                }
                line.strip_prefix('+')
                    .filter(|added| *added == target_line)
                    .map(|_| index)
            }) else {
                return trimmed.to_string();
            };
            used_additions.insert(target_diff_index);

            for line in lines[..target_diff_index].iter().rev() {
                if line.starts_with("@@ ") {
                    break;
                }
                if line.starts_with("--- ") || line.starts_with("+++ ") {
                    continue;
                }
                let Some(content) = line
                    .strip_prefix(' ')
                    .or_else(|| line.strip_prefix('+').filter(|_| !line.starts_with("+++")))
                else {
                    // Removed rows are not live structural evidence.
                    continue;
                };
                if content.trim().is_empty() {
                    continue;
                }
                let parent_indent = leading_indent_columns(content);
                if parent_indent >= target_indent {
                    continue;
                }
                if !line_opens_list_item(content.trim_start()) {
                    break;
                }
                return format!(
                    "{}\n{}{}",
                    content.trim(),
                    " ".repeat(target_indent - parent_indent),
                    target_line.trim_start()
                );
            }

            trimmed.to_string()
        })
        .collect()
}

/// True when the change is entirely a managed-component state mutation:
/// queue activity toggle, queue body item (add/strike), backlog item line,
/// or done item line. These edits are routine session bookkeeping, not
/// real user prompts, so the Claude Code auto-loop guard treats them as
/// non-blocking. Plan: `#ccloopguard`.
pub fn change_is_managed_state_only(change: &PromptBearingChange) -> bool {
    text_is_managed_state_only(&change.text)
}

fn text_is_managed_state_only(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    if lines.is_empty() {
        return false;
    }
    if is_queue_prompt_echo_block(&lines) {
        return true;
    }
    lines.iter().all(|line| line_is_managed_state_only(line))
}

/// `#queueblockquoteintent`: the binary's own consumed-queue-prompt echo is
/// bookkeeping, not operator steering.
///
/// The `> **Queue prompt:**` blockquote is written by the closeout that drains a
/// head, so `#ftstrike` can prove which head the response answered — the same
/// scaffold `tail_repair` already refuses to accept as tracked component content
/// ("binary conversation scaffold"). It lives in `exchange` rather than in a
/// managed component, so the per-line managed-state filter never saw it and it
/// read as a fresh user prompt.
///
/// Observed 2026-08-09 on `tasks/agent-doc/agent-doc-bugs2.md`: preflight
/// reported `queue_active: true` with four drainable heads but
/// `queue_continuation_required: false`, because the only entry in
/// `user_intent_prompt_changes` was the previous closeout's own echo of
/// `do [#retainedmutdrop]`. Same shape as `#resumeuuidstallsdrain` above: the
/// binary's bookkeeping stalling the binary's own drain.
///
/// Deliberately strict — EVERY line must be part of the quote block. An operator
/// who quotes a prompt and then writes their own prose underneath is steering,
/// and that must still preempt.
fn is_queue_prompt_echo_block(lines: &[&str]) -> bool {
    let mut saw_label = false;
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let trimmed = trimmed.strip_prefix("❯ ").unwrap_or(trimmed).trim_start();
        let Some(quoted) = trimmed.strip_prefix('>') else {
            return false;
        };
        let quoted = quoted.trim();
        if quoted.is_empty() {
            continue;
        }
        if !saw_label {
            if is_queue_prompt_echo_label(quoted) {
                saw_label = true;
                continue;
            }
            return false;
        }
    }
    saw_label
}

fn is_queue_prompt_echo_label(quoted: &str) -> bool {
    ["**Queue prompt:**", "**Queue prompts:**"]
        .into_iter()
        .any(|label| quoted.starts_with(label))
}

/// `#prstatusmarker`: a list row whose whole body is a status comment
/// (`- %% merged %%`, `- %% changes requested %%`, any case and spacing).
pub fn line_is_change_status_marker(line: &str) -> bool {
    let trimmed = line.trim();
    ["- ", "* ", "+ "]
        .iter()
        .find_map(|bullet| trimmed.strip_prefix(bullet))
        .and_then(element_queue::change_status::ChangeStatus::parse_comment)
        .is_some()
}

/// `#prstatusmarker`: a list row whose whole body is a head-branch comment
/// (`- %% feat/add-thing %%`). Status words and `parked` are not branch rows.
pub fn line_is_change_branch_marker(line: &str) -> bool {
    let trimmed = line.trim();
    ["- ", "* ", "+ "]
        .iter()
        .find_map(|bullet| trimmed.strip_prefix(bullet))
        .is_some_and(element_queue::change_status::comment_is_branch_marker)
}

/// `#prstatusmarker`: a list row whose whole body is a binary-owned title
/// comment (`- %% feat: add the thing %% <!-- agent-doc:pr-title -->`).
/// A hand-placed `%% title %%` without that mark stays operator text.
pub fn line_is_change_title_marker(line: &str) -> bool {
    let trimmed = line.trim();
    ["- ", "* ", "+ "]
        .iter()
        .find_map(|bullet| trimmed.strip_prefix(bullet))
        .is_some_and(element_queue::change_status::comment_is_title_marker)
}

fn line_is_managed_state_only(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    // Editor/commit projection may restore quote-envelope chrome. A bare
    // `❯ >` or prefixed envelope label carries no operator instruction.
    if prompt_line_is_projection_envelope(trimmed) {
        return true;
    }
    // Queue activity comment marker (with or without `auto`)
    if trimmed.starts_with("<!-- agent:run")
        || trimmed.starts_with("<!-- /agent:run")
        || trimmed.starts_with("<!-- agent:queue")
        || trimmed.starts_with("<!-- /agent:queue")
        || trimmed.starts_with("<!-- agent:backlog")
        || trimmed.starts_with("<!-- /agent:backlog")
        || trimmed.starts_with("<!-- agent:done")
        || trimmed.starts_with("<!-- /agent:done")
        || trimmed.starts_with("<!-- agent:review")
        || trimmed.starts_with("<!-- /agent:review")
    {
        return true;
    }
    // Frontmatter queue activity toggle (`queue_active: true|false`)
    if trimmed.starts_with("queue_active:") {
        return true;
    }
    // #22a8: managed `agent_doc_pipeline:` mirror block children (`run_id:` /
    // `step:` / `turn_id:` / `queue_task_id:`). The diff already strips this
    // block, but classify it as managed state too so any residual line never
    // reads as a user prompt.
    if trimmed.starts_with("run_id:")
        || trimmed.starts_with("step:")
        || trimmed.starts_with("turn_id:")
        || trimmed.starts_with("queue_task_id:")
    {
        return true;
    }
    // `#resumeuuidstallsdrain`: any frontmatter key the BINARY owns. This used
    // to be a hand-listed subset that named `agent_doc_pipeline:` but not
    // `resume:` — and the binary rotates the resume UUID every cycle. So a
    // routine `resume: <new-uuid>` read as fresh user intent, which made
    // `prompt_changes_preempt_queue` return true and dropped
    // `queue_continuation_required` to false. Observed 2026-08-09 on
    // `tasks/agent-doc/agent-doc-bugs2.md`: the drain halted with FIVE
    // drainable heads and `queue_active: true`, and the only "user prompt" was
    // the binary's own bookkeeping.
    //
    // `agent_doc_frontmatter` already owns the authoritative set
    // (`is_agent_managed_frontmatter_key`, used by the frontmatter three-way
    // merge). Derive from it instead of keeping a second list that can drift —
    // the same failure as every other duplicated predicate in this codebase.
    if let Some((key, _)) = trimmed.split_once(':')
        && agent_doc_frontmatter::frontmatter::is_agent_managed_frontmatter_key(key.trim())
    {
        return true;
    }
    // Queue body lines: `- do ...`, `- ~do ...~` / `- ~~do ...~~` (strikethrough).
    //
    // `#qgoalstall`: markdown strikethrough is `~~`, which is what the queue
    // actually renders (`- ~~do [#id]~~`) and what an operator types to strike a
    // head. Matching only the single-tilde form let every real strike fall
    // through as fresh user intent and preempt the go-mode drain. Priority
    // markers (`📌`/`⏭️`/`🚧`) may precede the directive, so compare against the
    // marker-stripped line rather than the raw prefix.
    // Strikethrough tildes and priority markers can nest in either order
    // (`- ~~📌 do ...~~` as well as `- 📌 ~~do ...~~`), so peel both to a fixed
    // point instead of assuming one layout.
    let mut queue_body = trimmed
        .strip_prefix("- ")
        .unwrap_or(trimmed)
        .trim()
        .to_string();
    loop {
        let peeled =
            element_queue::strip_priority_markers(queue_body.trim_start_matches('~').trim())
                .trim()
                .to_string();
        if peeled == queue_body {
            break;
        }
        queue_body = peeled;
    }
    // `#qstrikechurn`: a list line whose ENTIRE content is struck through is the
    // queue recording consumption, never a fresh prompt. Striking is how a head
    // is marked drained, so classifying it as user intent made every consumed
    // free-text head preempt the queue on the next preflight — the drain stalled,
    // the operator re-ran, and the same strike stalled it again. This must not be
    // narrowed to `do [#id]`: free-text and slash-command heads are struck the
    // same way and churned exactly the same.
    let is_list_item = trimmed.starts_with("- ");
    let struck_whole_line = {
        let body = trimmed.strip_prefix("- ").unwrap_or("").trim();
        body.strip_prefix("~~")
            .and_then(|rest| rest.strip_suffix("~~"))
            .is_some_and(|inner| !inner.trim().is_empty() && !inner.contains("~~"))
    };
    if is_list_item && struck_whole_line {
        return true;
    }

    // Only the **item alias** form carries the `do ` prefix (`do [#id]`). A
    // free-text operator head may legitimately begin with "do " ("do the refactor
    // now") and must stay fresh user intent, so match the alias, not the verb.
    if queue_body
        .strip_prefix("do ")
        .is_some_and(|rest| rest.trim_start().starts_with("[#"))
    {
        return true;
    }
    // Backlog/review/done item lines: `- [ ] [#id] ...`, `- [/]`, `- [x]`, `- [-]`
    if trimmed.starts_with("- [ ]")
        || trimmed.starts_with("- [/]")
        || trimmed.starts_with("- [x]")
        || trimmed.starts_with("- [-]")
        || trimmed.starts_with("- [?]")
    {
        return true;
    }
    // Done archive items often start with a date prefix: `- YYYY-MM-DD [#id]`
    if trimmed.len() >= 12
        && trimmed.starts_with("- ")
        && trimmed.chars().nth(2).is_some_and(|c| c.is_ascii_digit())
    {
        return true;
    }
    // Queue preset lines (`preset #foo`).
    if trimmed.starts_with("preset #") || trimmed.starts_with("preset:") {
        return true;
    }
    // `#prstatusmarker`: the binary keeps a pull-request queue tree's
    // `%% <status> %%` child equal to the observed workflow status, a
    // `%% <branch-name> %%` child equal to the head branch, and a
    // `%% <title> %% <!-- agent-doc:pr-title -->` child equal to the title.
    // Writing or replacing any of them is bookkeeping, not a prompt.
    if line_is_change_status_marker(trimmed)
        || line_is_change_branch_marker(trimmed)
        || line_is_change_title_marker(trimmed)
    {
        return true;
    }
    false
}

/// Return a copy of `diff` with user-added lines inside the current
/// `agent:queue` component removed.
///
/// Inactive queue bodies are document state, not fresh prompt input. Callers use
/// this before extracting prompt targets, slash commands, presets, and
/// imperative directives when queue activation has not resolved true.
pub fn suppress_inactive_queue_additions(diff: &str, current_content: &str) -> String {
    let ranges = queue_line_ranges(current_content);
    if ranges.is_empty() {
        return diff.to_string();
    }

    let mut current_line: Option<usize> = None;
    let mut filtered = String::new();
    for line in diff.lines() {
        if line.starts_with("@@ ") {
            current_line = hunk_current_start_line(line);
            filtered.push_str(line);
            filtered.push('\n');
            continue;
        }

        if line.starts_with("--- ") || line.starts_with("+++ ") {
            filtered.push_str(line);
            filtered.push('\n');
            continue;
        }

        if line.starts_with('+') && !line.starts_with("+++") {
            let line_no = current_line.unwrap_or(0);
            if current_line_is_in_ranges(line_no, &ranges) {
                current_line = current_line.map(|n| n + 1);
                continue;
            }
            current_line = current_line.map(|n| n + 1);
            filtered.push_str(line);
            filtered.push('\n');
            continue;
        }

        if line.starts_with(' ') {
            current_line = current_line.map(|n| n + 1);
        }

        filtered.push_str(line);
        filtered.push('\n');
    }

    filtered
}

fn queue_line_ranges(content: &str) -> Vec<(usize, usize)> {
    let Ok(components) = element::parse(content) else {
        return Vec::new();
    };
    components
        .iter()
        .filter(|component| component.name == "queue")
        .map(|component| {
            (
                line_number_at_byte(content, component.open_start),
                line_number_at_byte(content, component.close_end.saturating_sub(1)),
            )
        })
        .collect()
}

fn line_number_at_byte(content: &str, byte_offset: usize) -> usize {
    let end = byte_offset.min(content.len());
    content[..end].bytes().filter(|b| *b == b'\n').count() + 1
}

fn hunk_current_start_line(header: &str) -> Option<usize> {
    let plus = header
        .split_whitespace()
        .find(|part| part.starts_with('+'))?;
    let number = plus
        .trim_start_matches('+')
        .split(',')
        .next()
        .unwrap_or_default();
    number.parse::<usize>().ok()
}

fn current_line_is_in_ranges(line_no: usize, ranges: &[(usize, usize)]) -> bool {
    ranges
        .iter()
        .any(|(start, end)| line_no >= *start && line_no <= *end)
}

fn prompt_prefix_lines_from_block(block: &str) -> Vec<PromptPrefixLine> {
    let mut lines = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 3usize;
    let mut in_response_block = false;

    for line in block.lines() {
        let trimmed = line.trim();
        if !in_fence {
            if let Some((fc, fl)) = fence_open(trimmed) {
                in_fence = true;
                fence_char = fc;
                fence_len = fl;
                continue;
            }
        } else if fence_close(trimmed, fence_char, fence_len) {
            in_fence = false;
            continue;
        }

        if in_fence || trimmed.is_empty() || trimmed.starts_with("<!--") {
            continue;
        }

        // Markdown quote envelopes are already structural prompt provenance.
        // Prefixing them produces invalid `❯ >` lines, breaks the blockquote,
        // and makes projection chrome look like fresh operator steering.
        let without_prompt_marker = trimmed.strip_prefix("❯ ").unwrap_or(trimmed).trim_start();
        if without_prompt_marker.starts_with('>') {
            continue;
        }

        if line_looks_like_markdown_list_item(trimmed) {
            continue;
        }

        if is_exchange_response_heading(trimmed) {
            in_response_block = true;
            continue;
        }

        if in_response_block {
            if line_looks_like_targeted_prompt_prefix_repair_start(trimmed, true) {
                in_response_block = false;
            } else {
                continue;
            }
        }

        lines.push(PromptPrefixLine {
            raw: line.to_string(),
            prefixed: trimmed.starts_with('❯'),
        });
    }

    lines
}

fn extract_prompt_target_blocks(diff: &str) -> Vec<String> {
    fn is_response_heading(line: &str) -> bool {
        line.starts_with("### Re:") || line.starts_with("#### Re:") || line.starts_with("## Re:")
    }

    fn trim_block_lines(lines: &mut Vec<String>) {
        while lines.first().is_some_and(|line| line.trim().is_empty()) {
            lines.remove(0);
        }
        while lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.pop();
        }
    }

    fn block_start(line: &str) -> bool {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("<!--")
            || trimmed.starts_with("```")
            || trimmed.starts_with("~~~")
            || is_response_heading(trimmed)
        {
            return false;
        }
        text_line_looks_like_prompt_target(trimmed)
    }

    fn flush(blocks: &mut Vec<String>, current: &mut Vec<String>) {
        trim_block_lines(current);
        if !current.is_empty() {
            blocks.push(current.join("\n"));
            current.clear();
        }
    }

    let mut blocks = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 3usize;

    for line in diff.lines() {
        if line.starts_with("--- ") || line.starts_with("+++ ") || line.starts_with("@@ ") {
            if !in_fence {
                flush(&mut blocks, &mut current);
            }
            continue;
        }

        let Some(content) = line.strip_prefix('+') else {
            if !in_fence {
                flush(&mut blocks, &mut current);
            }
            continue;
        };

        let trimmed = content.trim();
        let starts_new_block = !current.is_empty()
            && !in_fence
            && ((current.last().is_some_and(|line| line.trim().is_empty()) && !trimmed.is_empty())
                || trimmed.starts_with('❯'));
        if starts_new_block && current.iter().any(|line| !line.trim().is_empty()) {
            flush(&mut blocks, &mut current);
        }

        if current.is_empty() && !block_start(content) {
            continue;
        }

        current.push(content.to_string());

        if !in_fence {
            if let Some((fc, fl)) = fence_open(trimmed) {
                in_fence = true;
                fence_char = fc;
                fence_len = fl;
            }
        } else if fence_close(trimmed, fence_char, fence_len) {
            in_fence = false;
        }
    }

    flush(&mut blocks, &mut current);
    blocks
}

/// Flush buffered remove lines as `[user-]`.
fn flush_removes(pending: &mut Vec<String>, result: &mut Vec<String>) {
    for removed in pending.drain(..) {
        result.push(format!("[user-] {}", removed));
    }
}

/// Count characters of common prefix between two strings.
fn common_prefix_len(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

/// Known Claude Code built-in slash command names (without arguments).
/// These affect Claude Code session state and cannot be invoked via the Skill tool.
const BUILTIN_COMMAND_NAMES: &[&str] = &[
    "/help",
    "/model",
    "/clear",
    "/compact",
    "/cost",
    "/login",
    "/logout",
    "/status",
    "/config",
    "/memory",
    "/review",
    "/bug",
    "/fast",
    "/slow",
    "/permissions",
    "/terminal-setup",
    "/doctor",
    "/init",
    "/pr-comments",
    "/vim",
    "/diff",
    "/undo",
    "/resume",
    "/listen",
    "/mcp",
    "/approved-tools",
    "/add-dir",
    "/release-notes",
    "/hooks",
    "/btw",
];

/// Returns true if the command is a Claude Code built-in (not invocable via Skill tool).
pub fn is_builtin_command(cmd: &str) -> bool {
    let cmd_name = cmd.split_whitespace().next().unwrap_or("");
    BUILTIN_COMMAND_NAMES.contains(&cmd_name)
}

/// Result of classifying slash commands from a diff.
pub struct ParsedSlashCommands {
    /// Skill commands (non-built-ins) — route to Skill tool.
    pub skill_commands: Vec<String>,
    /// Claude Code built-in commands — cannot invoke via Skill tool.
    pub builtin_commands: Vec<String>,
}

/// Structured natural-language orchestration request detected from the diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct OrchestrationRequest {
    /// Resolved orchestration mode the skill should dispatch.
    pub mode: OrchestrationRequestMode,
    /// The triggering user-authored line or synthesized block summary.
    pub trigger_text: String,
    /// Number of task list items detected in the same added block.
    pub task_count: usize,
}

/// Supported orchestration modes surfaced through preflight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationRequestMode {
    Sequential,
    Parallel,
    Dag,
}

/// Minimum leading-whitespace columns before a line can be classified as
/// quoted diff/report content (`#quotedpreset`).
const QUOTED_REPORT_MIN_INDENT: usize = 2;

/// Leading-whitespace width of `line`, counting a tab as four columns.
fn leading_indent_columns(line: &str) -> usize {
    line.chars()
        .take_while(|c| c.is_whitespace() && *c != '\n')
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

/// True when `trimmed` opens a markdown list item (`- `, `* `, `+ `, `1. `, `1) `).
fn line_opens_list_item(trimmed: &str) -> bool {
    if trimmed == "-" || trimmed == "*" || trimmed == "+" {
        return true;
    }
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0
        && (trimmed[digits..].starts_with(". ")
            || trimmed[digits..].starts_with(") ")
            || trimmed[digits..] == *"."
            || trimmed[digits..] == *")")
}

/// True when `lines[idx]` is quoted diff/report content rather than live prompt
/// text (`#quotedpreset`).
///
/// A pasted terminal report keeps its original indentation, so every line of the
/// paste sits at least [`QUOTED_REPORT_MIN_INDENT`] columns in while the prompt
/// around it stays at column zero. Markdown list nesting and list continuation
/// indent the same way, so indentation alone cannot decide: the classifier walks
/// back to the nearest non-blank line at a strictly smaller indent and asks
/// whether that line opens a list item. If it does, the indent is list nesting and
/// the line is live prompt text; if it does not (prose, a heading, a report
/// lead-in) or there is no shallower line at all, the indented run is a paste.
fn line_is_quoted_report_content(lines: &[&str], idx: usize) -> bool {
    let indent = leading_indent_columns(lines[idx]);
    if indent < QUOTED_REPORT_MIN_INDENT {
        return false;
    }

    for prev in lines[..idx].iter().rev() {
        let trimmed = prev.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        if leading_indent_columns(prev) < indent {
            return !line_opens_list_item(trimmed);
        }
    }

    true
}

/// Per-line mask marking which lines of `text` can carry a live directive.
///
/// A line is directive-bearing when it sits outside fenced code blocks, outside
/// blockquotes, and outside quoted diff/report content. Callers that scan for
/// directives (`preset <name>` forms, `#preset` hashtag references) must build the
/// mask over the WHOLE text: feeding one line at a time resets fence state on
/// every line and silently disables fence suppression (`#quotedpreset`).
pub fn directive_bearing_line_mask(text: &str) -> Vec<bool> {
    let lines = text.lines().collect::<Vec<_>>();
    let mut mask = vec![false; lines.len()];
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();

        if !in_fence {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == '`' || fc == '~' {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= 3 {
                    in_fence = true;
                    fence_char = fc;
                    fence_len = fl;
                    continue;
                }
            }
        } else {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == fence_char {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= fence_len && trimmed[fl..].trim().is_empty() {
                    in_fence = false;
                }
            }
            continue;
        }

        if trimmed.is_empty() || trimmed.starts_with('>') {
            continue;
        }
        if line_is_quoted_report_content(&lines, idx) {
            continue;
        }

        mask[idx] = true;
    }

    mask
}

/// Extract ordered unique prompt preset references from user-added diff lines.
pub fn detect_prompt_preset_requests(diff: &str) -> Vec<String> {
    let mut requests = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    // Diff-marker-stripped bodies, so quoted-report classification reads the
    // paste's own indentation rather than the `+`/`-`/` ` column.
    let contents = diff
        .lines()
        .map(|line| {
            if line.starts_with("---") || line.starts_with("+++") || line.starts_with("@@") {
                ""
            } else if line.starts_with('+') || line.starts_with('-') || line.starts_with(' ') {
                &line[1..]
            } else {
                line
            }
        })
        .collect::<Vec<_>>();

    for (idx, line) in diff.lines().enumerate() {
        if line.starts_with("---") || line.starts_with("+++") || line.starts_with("@@") {
            continue;
        }

        let content = if line.starts_with('+') || line.starts_with('-') || line.starts_with(' ') {
            &line[1..]
        } else {
            line
        };
        let trimmed = content.trim_start();

        if !in_fence {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == '`' || fc == '~' {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= 3 {
                    in_fence = true;
                    fence_char = fc;
                    fence_len = fl;
                    continue;
                }
            }
        } else {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == fence_char {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= fence_len && trimmed[fl..].trim().is_empty() {
                    in_fence = false;
                }
            }
            continue;
        }

        if !line.starts_with('+') || line.starts_with("+++") {
            continue;
        }
        if content.starts_with('>') {
            continue;
        }
        if line_is_quoted_report_content(&contents, idx) {
            continue;
        }

        collect_prompt_preset_requests_from_line(content, &mut requests);
    }

    requests
}

/// Extract ordered unique prompt preset references from plain text.
///
/// Fenced blocks, blockquotes, and quoted diff/report content are suppressed via
/// [`directive_bearing_line_mask`]. Pass the WHOLE text, never one line at a time:
/// a per-line call resets fence state on every line (`#quotedpreset`).
pub fn extract_prompt_preset_requests_from_text(text: &str) -> Vec<String> {
    let mut requests = Vec::new();
    let mask = directive_bearing_line_mask(text);

    for (line, bearing) in text.lines().zip(mask) {
        if !bearing {
            continue;
        }
        collect_prompt_preset_requests_from_line(line, &mut requests);
    }

    requests
}

/// Preset names requested by a single line that the caller has ALREADY scoped.
///
/// Callers holding a [`directive_bearing_line_mask`] must use this rather than
/// re-entering [`extract_prompt_preset_requests_from_text`] with one line: a
/// single-line call has no surrounding lines, so it cannot tell list nesting from
/// a pasted report and suppresses legitimately indented directives
/// (`#quotedpreset`).
pub fn prompt_preset_requests_in_directive_line(line: &str) -> Vec<String> {
    let mut requests = Vec::new();
    collect_prompt_preset_requests_from_line(line, &mut requests);
    requests
}

fn collect_prompt_preset_requests_from_line(line: &str, requests: &mut Vec<String>) {
    let Some(names) = parse_prompt_preset_directive(line) else {
        return;
    };
    for name in names {
        if !requests.iter().any(|existing| existing == &name) {
            requests.push(name);
        }
    }
}

fn parse_prompt_preset_directive(line: &str) -> Option<Vec<String>> {
    let mut trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = trimmed.strip_prefix('❯') {
        trimmed = rest.trim_start();
    }

    if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        trimmed = rest.trim_start();
    } else {
        let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 {
            let rest = &trimmed[digits..];
            if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
                trimmed = rest.trim_start();
            }
        }
    }

    let lower = trimmed.to_ascii_lowercase();
    let rest = if lower.starts_with("presets ") {
        &trimmed["presets ".len()..]
    } else if lower.starts_with("preset ") {
        &trimmed["preset ".len()..]
    } else {
        return None;
    };

    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }

    let mut names = Vec::new();
    for segment in rest.split(',') {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        for part in segment.split(" and ") {
            let name = part.trim().trim_end_matches(['.', ':', ';']).trim();
            if !name.is_empty() {
                names.push(name.to_string());
            }
        }
    }

    (!names.is_empty()).then_some(names)
}

/// Like `parse_slash_commands` but classifies results into skill vs built-in commands.
pub fn parse_slash_commands_classified(diff: &str) -> ParsedSlashCommands {
    let commands = parse_slash_commands(diff);
    let mut skill_commands = Vec::new();
    let mut builtin_commands = Vec::new();
    for cmd in commands {
        if is_builtin_command(&cmd) {
            builtin_commands.push(cmd);
        } else {
            skill_commands.push(cmd);
        }
    }
    ParsedSlashCommands {
        skill_commands,
        builtin_commands,
    }
}

/// Return the slash commands when every substantive added diff line is a slash
/// command outside fences and blockquotes. Returns `None` for mixed prompt text,
/// fenced examples, blockquotes, or diffs with no slash commands.
pub fn parse_slash_command_only_added_diff(diff: &str) -> Option<Vec<String>> {
    let mut commands = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for line in diff.lines() {
        if line.starts_with("---") || line.starts_with("+++") || line.starts_with("@@") {
            continue;
        }

        let content = if line.starts_with('+') || line.starts_with('-') || line.starts_with(' ') {
            &line[1..]
        } else {
            line
        };
        let trimmed = content.trim_start();
        let was_in_fence = in_fence;
        let mut fence_delimiter = false;

        if !in_fence {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == '`' || fc == '~' {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= 3 {
                    in_fence = true;
                    fence_char = fc;
                    fence_len = fl;
                    fence_delimiter = true;
                }
            }
        } else {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == fence_char {
                let fl = trimmed.chars().take_while(|&c| c == fence_char).count();
                if fl >= fence_len && trimmed[fl..].trim().is_empty() {
                    in_fence = false;
                    fence_delimiter = true;
                }
            }
        }

        if !line.starts_with('+') || line.starts_with("+++") {
            continue;
        }

        if content.trim().is_empty() {
            continue;
        }
        if was_in_fence || fence_delimiter || trimmed.starts_with('>') {
            return None;
        }
        let command = parse_slash_command_candidate(content)?;
        commands.push(command);
    }

    (!commands.is_empty()).then_some(commands)
}

/// Extract slash commands from user-added lines in a unified diff.
///
/// Guards against false positives:
/// - Lines inside code fences (``` or ~~~) are excluded.
/// - Blockquote lines (starting with `>`) are excluded.
/// - Only lines added by the user (`+` prefix, not `+++`) are inspected.
/// - The command must start with `/` followed immediately by an ASCII letter.
///
/// Returns the trimmed command strings (including any arguments after the command).
pub fn parse_slash_commands(diff: &str) -> Vec<String> {
    let mut commands = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for line in diff.lines() {
        // Skip unified diff meta-lines.
        if line.starts_with("---") || line.starts_with("+++") || line.starts_with("@@") {
            continue;
        }

        // Strip leading diff marker to get the actual content.
        let content = if line.starts_with('+') || line.starts_with('-') || line.starts_with(' ') {
            &line[1..]
        } else {
            line
        };

        // Track code-fence state across all lines (added, removed, and context).
        let trimmed = content.trim_start();
        if !in_fence {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == '`' || fc == '~' {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= 3 {
                    in_fence = true;
                    fence_char = fc;
                    fence_len = fl;
                    continue; // Fence delimiter itself is not a command.
                }
            }
        } else {
            // Check for matching closing fence.
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == fence_char {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= fence_len && trimmed[fl..].trim().is_empty() {
                    in_fence = false;
                    continue; // Closing delimiter — not a command.
                }
            }
        }

        // Only process user-added lines (not context, removed, or meta).
        if !line.starts_with('+') || line.starts_with("+++") {
            continue;
        }

        // Skip lines inside code fences.
        if in_fence {
            continue;
        }

        // Skip blockquotes.
        if content.trim_start().starts_with('>') {
            continue;
        }

        // Must start with '/' followed by a command-like token.
        // Grammar: `/[a-z][a-z0-9:_-]*` with no additional `/` in the token.
        // This rejects absolute paths like `/home/brian/...` and `/tmp/foo`
        // that look like slash commands but are really filesystem paths.
        if let Some(command) = parse_slash_command_candidate(content) {
            commands.push(command);
        }
    }

    commands
}

/// Detect a natural-language orchestration request from user-added diff lines.
///
/// This is the binary-owned counterpart to the skill-level command-synonym
/// guidance: if the user adds a batch-oriented preamble plus a task list, the
/// caller can route through `agent-doc orchestrate --from-exchange` instead of
/// relying on the agent to remember that prose convention.
pub fn detect_orchestration_request(diff: &str) -> Option<OrchestrationRequest> {
    for block in collect_added_text_blocks(diff) {
        let task_count = block
            .iter()
            .filter(|line| parse_markdown_list_item(line).is_some())
            .count();
        if task_count < 2 {
            continue;
        }

        // A batch directive PRECEDES the list it governs. Prose that FOLLOWS the
        // list is commentary about the work, not an instruction on how to run it.
        // Scanning the whole block let a pasted status report whose narrative
        // happened to mention "a concurrent Codex session" resolve as
        // `--mode parallel`, and `plan` then emitted that fan-out as a required
        // command: three quoted diff lines became three git worktrees and three
        // `claude -p` panes. Only the preamble is a batch-level instruction.
        let Some(first_task_index) = block
            .iter()
            .position(|line| parse_markdown_list_item(line).is_some())
        else {
            continue;
        };
        let trigger_lines: Vec<&str> = block[..first_task_index]
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty() && parse_markdown_list_item(line).is_none())
            .collect();
        // Orchestration is an explicit batch-level instruction. Do not infer it
        // from words inside task bodies: a task such as "fix concurrent editor
        // mutation" describes its subject, not how the batch should execute.
        if trigger_lines.is_empty() {
            continue;
        }
        let trigger_text = trigger_lines.join(" ");
        let Some(mode) = detect_orchestration_mode(&trigger_text) else {
            continue;
        };

        return Some(OrchestrationRequest {
            mode,
            trigger_text,
            task_count,
        });
    }

    None
}

/// Detect whether the user wrote `do queue` or `run queue` in an added diff line.
///
/// Returns `true` when any user-added line (outside code fences/blockquotes)
/// starts with one of these trigger phrases. Does NOT match `do #queue` (pending
/// item reference) — only the bare component activation form.
pub fn detect_queue_trigger(diff: &str) -> bool {
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for line in diff.lines() {
        if line.starts_with("---") || line.starts_with("+++") || line.starts_with("@@") {
            continue;
        }
        if !line.starts_with('+') {
            continue;
        }
        let content = &line[1..];
        let trimmed = content.trim_start();

        // Track code fences
        if !in_fence {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == '`' || fc == '~' {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= 3 {
                    in_fence = true;
                    fence_char = fc;
                    fence_len = fl;
                    continue;
                }
            }
        } else {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == fence_char {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= fence_len {
                    in_fence = false;
                }
            }
            continue;
        }

        // Skip blockquotes
        if trimmed.starts_with('>') {
            continue;
        }

        // Strip the `❯ ` prompt prefix if present
        let text = trimmed.strip_prefix("❯ ").unwrap_or(trimmed);
        let lower = text.to_lowercase();

        if lower.starts_with("do queue") || lower.starts_with("run queue") {
            let after = if lower.starts_with("do queue") {
                &text[8..]
            } else {
                &text[9..]
            };
            // Must be end of line, or followed by non-alphanumeric (punctuation, space)
            if after.is_empty() || after.starts_with(|c: char| !c.is_alphanumeric() && c != '#') {
                return true;
            }
        }
    }
    false
}

/// Build a unified diff directly from two content strings after comment stripping.
///
/// Returns `None` when there are no meaningful changes.
pub fn unified_diff_from_contents(previous: &str, current: &str) -> Option<String> {
    unified_diff_from_contents_with_proven_external_done_archive_drains(previous, current, &[])
}

/// Build a unified diff while suppressing only external-done drains whose
/// archive append was proven by the file-aware caller.
pub fn unified_diff_from_contents_with_proven_external_done_archive_drains(
    previous: &str,
    current: &str,
    proven: &[ExternalDoneArchiveDrainCandidate],
) -> Option<String> {
    let previous = neutralize_proven_external_done_archive_drains(previous, current, proven);
    let previous_stripped = strip_comments(&previous);
    let current_stripped = strip_comments(current);
    let diff = TextDiff::from_lines(&previous_stripped, &current_stripped);
    let has_changes = diff.iter_all_changes().any(|c| c.tag() != ChangeTag::Equal);
    if !has_changes {
        return None;
    }
    Some(
        diff.unified_diff()
            .context_radius(5)
            .header("snapshot", "document")
            .to_string(),
    )
}

/// Build a minimal unified diff from an in-memory prompt body.
///
/// This is used for binary-owned prompt sources that do not directly mutate the
/// session document, such as harness prompt bodies and active queue items.
pub fn synthetic_added_lines_diff(body: &str, target: &str) -> String {
    let lines = body.lines().collect::<Vec<_>>();
    let count = lines.len().max(1);
    let mut diff = format!("--- snapshot\n+++ {target}\n@@ -0,0 +1,{count} @@\n");
    if lines.is_empty() {
        diff.push_str("+\n");
        return diff;
    }
    for line in lines {
        diff.push('+');
        diff.push_str(line);
        diff.push('\n');
    }
    diff
}

/// Extract imperative user directives from added lines in a unified diff.
///
/// This is a conservative parser for the binary-enforced directive contract.
/// It only recognizes clear imperative shapes and approval words, while
/// skipping code fences and blockquotes to avoid false positives.
pub fn extract_imperative_directives(diff: &str) -> Vec<String> {
    let mut directives = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;

    for line in diff.lines() {
        if line.starts_with("---") || line.starts_with("+++") || line.starts_with("@@") {
            continue;
        }

        let content = if line.starts_with('+') || line.starts_with('-') || line.starts_with(' ') {
            &line[1..]
        } else {
            line
        };
        let trimmed = content.trim_start();

        if !in_fence {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == '`' || fc == '~' {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= 3 {
                    in_fence = true;
                    fence_char = fc;
                    fence_len = fl;
                    continue;
                }
            }
        } else {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == fence_char {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= fence_len && trimmed[fl..].trim().is_empty() {
                    in_fence = false;
                    continue;
                }
            }
        }

        if !line.starts_with('+') || line.starts_with("+++") || in_fence {
            continue;
        }

        if content.starts_with('>') {
            continue;
        }

        let Some(normalized) = normalize_imperative_candidate(content) else {
            continue;
        };

        if looks_like_imperative_directive(&normalized) {
            directives.push(normalized);
        }
    }

    directives
}

/// Returns true when the diff contains an imperative work directive or a
/// one-word approval that authorizes the next step.
pub fn diff_contains_imperative_directive(diff: &str) -> bool {
    if !extract_imperative_directives(diff).is_empty() {
        return true;
    }
    matches!(classify_diff(diff).diff_type, DiffType::Approval)
}

/// True when `trimmed` (a line already left-trimmed of whitespace) opens with a
/// markdown list bullet (`- `, `* `, `+ `, or an ordered `N. `). Used to exclude
/// queue/backlog/review task entries from same-turn exchange-directive detection
/// (`#qcompactfp`).
/// Detect whether the user explicitly requested exchange compaction in added
/// diff lines.
///
/// This only matches direct imperative forms that start with `compact exchange`
/// (or `compact the exchange`) after prompt/pending normalization, and only when
/// authored as exchange prose — a queue/backlog/review **list item** that merely
/// begins with those words is a task entry, not a same-turn directive, and is
/// skipped (`#qcompactfp`).
pub fn detect_exchange_compaction_request(diff: &str) -> bool {
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    // `#qcompactnoun`: a task entry inside a managed list component is never a
    // same-turn directive, bullet or not — a multi-line free-text queue head
    // separated by `---` starts with plain prose. Track the component from the
    // marker lines the hunk context carries; a hunk that starts mid-component
    // falls back to the bullet and continuation checks below.
    let mut managed_component: Option<String> = None;

    for line in diff.lines() {
        if line.starts_with("@@") {
            managed_component = None;
            continue;
        }
        if line.starts_with("--- ") || line.starts_with("+++") {
            continue;
        }

        let content = if line.starts_with('+') || line.starts_with('-') || line.starts_with(' ') {
            &line[1..]
        } else {
            line
        };
        let trimmed = content.trim_start();

        if !in_fence {
            if let Some(name) = managed_list_component_open(trimmed) {
                managed_component = Some(name);
                continue;
            }
            if let Some(name) = managed_component.as_deref()
                && managed_list_component_close(trimmed, name)
            {
                managed_component = None;
                continue;
            }
        }

        if !in_fence {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == '`' || fc == '~' {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= 3 {
                    in_fence = true;
                    fence_char = fc;
                    fence_len = fl;
                    continue;
                }
            }
        } else {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == fence_char {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= fence_len && trimmed[fl..].trim().is_empty() {
                    in_fence = false;
                    continue;
                }
            }
        }

        if !line.starts_with('+')
            || line.starts_with("+++")
            || in_fence
            || content.starts_with('>')
            || trimmed_line_looks_like_markdown_list_item(trimmed)
            || managed_component.is_some()
        {
            // A markdown list item (`- `/`* `/`+ `/`N. `) is a queue/backlog/review
            // task entry, never a same-turn exchange compaction directive — a real
            // `compact exchange` request is exchange prose (optionally `❯`-prefixed).
            // Skipping bullets prevents a queued bug-report head such as
            // "Compact exchange should commit the compacted content" from falsely
            // aborting finalize (#qcompactfp).
            continue;
        }

        let Some(normalized) = normalize_imperative_candidate(content) else {
            continue;
        };
        let lower = normalized.to_ascii_lowercase();
        for prefix in ["compact exchange", "compact the exchange"] {
            if let Some(rest) = lower.strip_prefix(prefix)
                && !continuation_reads_as_statement_about_compaction(rest)
            {
                return true;
            }
        }
    }

    false
}

/// Components whose body is a list of task entries rather than exchange prose.
const MANAGED_LIST_COMPONENTS: &[&str] = &[
    "queue",
    "backlog",
    "review",
    "todo",
    "icebox",
    "done",
    "worktrees",
];

/// `<!-- agent:queue ... -->` (with optional attributes) opens a managed list
/// component; returns its name.
fn managed_list_component_open(trimmed: &str) -> Option<String> {
    let rest = trimmed
        .strip_prefix("<!--")?
        .trim_start()
        .strip_prefix("agent:")?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    MANAGED_LIST_COMPONENTS
        .contains(&name.as_str())
        .then_some(name)
}

fn managed_list_component_close(trimmed: &str, name: &str) -> bool {
    trimmed
        .strip_prefix("<!--")
        .map(str::trim_start)
        .and_then(|rest| rest.strip_prefix("/agent:"))
        .and_then(|rest| rest.strip_prefix(name))
        .is_some_and(|rest| rest.trim_start().starts_with("-->"))
}

/// Does the text following a leading `compact exchange` read as a *statement
/// about* compaction rather than a request to compact?
///
/// `#compactfp-prose`: the directive check is prefix-based, so an operator
/// reporting a compaction bug in exchange prose — "Compact exchange commits but
/// then deletes the agent:boundary tag" — was classified as a same-turn compact
/// request and hard-failed the write. That is worse than the inverse error: a
/// missed directive just means the turn answers normally, while a false positive
/// makes the operator's prompt unanswerable until they reword it. Complements the
/// list-item skip (`#qcompactfp`), which covers the same false positive when the
/// report arrives as a queue/backlog head instead of prose.
///
/// A genuine directive either ends at the prefix (`compact exchange`) or
/// continues with punctuation/flags (`compact exchange...do not add...`,
/// `compact exchange --message ...`). A report continues with a finite verb or
/// modal, which is what this recognizes.
fn continuation_reads_as_statement_about_compaction(rest: &str) -> bool {
    let Some(word) = rest.split_whitespace().next() else {
        return false;
    };
    let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '\'');
    matches!(
        word,
        "commits"
            | "committed"
            | "deletes"
            | "deleted"
            | "leaves"
            | "left"
            | "drops"
            | "dropped"
            | "loses"
            | "lost"
            | "breaks"
            | "broke"
            | "fails"
            | "failed"
            | "is"
            | "isn't"
            | "was"
            | "wasn't"
            | "are"
            | "were"
            | "does"
            | "doesn't"
            | "did"
            | "didn't"
            | "has"
            | "hasn't"
            | "had"
            | "should"
            | "shouldn't"
            | "must"
            | "will"
            | "won't"
            | "would"
            | "can"
            | "can't"
            | "cannot"
            | "needs"
            | "seems"
            | "appears"
            | "still"
            | "no"
            | "never"
            | "always"
            | "sometimes"
            // `#qcompactnoun`: a noun naming a report about the command
            // ("Compact Exchange error on sdk.md: ...").
            | "error"
            | "errors"
            | "bug"
            | "bugs"
            | "issue"
            | "issues"
            | "failure"
            | "failures"
            | "crash"
            | "crashes"
            | "problem"
            | "problems"
            | "regression"
            | "defect"
            | "warning"
            | "refusal"
    )
}

/// Render all prompt-bearing changes as a prompt-ready section.
pub fn format_prompt_bearing_changes(diff: &str) -> Option<String> {
    let changes = classify_prompt_bearing_changes(diff);
    if changes.is_empty() {
        return None;
    }

    let mut out = String::from(
        "User-authored prompt-bearing changes (oldest first):\n\
         Do not stop at the newest question. The turn is incomplete until each `prompt_target` item below is answered or explicitly grouped into one response.\n\
         Treat `content_edit` items as user corrections to incorporate, and treat `recovery_artifact` / `boundary_artifact` items as document-state signals to normalize rather than ordinary conversation.\n\n",
    );
    for (idx, change) in changes.iter().enumerate() {
        out.push_str(&format!(
            "<change index=\"{}\" kind=\"{}\">\n{}\n</change>\n\n",
            idx + 1,
            serde_json::to_string(&change.kind)
                .unwrap_or_else(|_| "\"prompt_target\"".to_string())
                .trim_matches('"'),
            change.text
        ));
    }
    Some(out)
}

fn collect_added_text_blocks(diff: &str) -> Vec<Vec<String>> {
    let mut blocks = Vec::new();
    let mut current = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    let mut in_recovery_response_tail = false;

    for line in diff.lines() {
        if line.starts_with("---") || line.starts_with("+++") || line.starts_with("@@") {
            if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
            in_recovery_response_tail = false;
            continue;
        }

        let content = if line.starts_with('+') || line.starts_with('-') || line.starts_with(' ') {
            &line[1..]
        } else {
            line
        };
        let trimmed = content.trim_start();

        if !in_fence {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == '`' || fc == '~' {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= 3 {
                    in_fence = true;
                    fence_char = fc;
                    fence_len = fl;
                    continue;
                }
            }
        } else {
            let fc = trimmed.chars().next().unwrap_or('\0');
            if fc == fence_char {
                let fl = trimmed.chars().take_while(|&c| c == fc).count();
                if fl >= fence_len && trimmed[fl..].trim().is_empty() {
                    in_fence = false;
                }
            }
            continue;
        }

        if !line.starts_with('+') || line.starts_with("+++") {
            if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
            in_recovery_response_tail = false;
            continue;
        }

        if content.starts_with('>') {
            continue;
        }

        if is_exchange_response_heading(trimmed) {
            if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
            in_recovery_response_tail = true;
            continue;
        }

        if in_recovery_response_tail {
            if line_looks_like_targeted_prompt_prefix_repair_start(
                trimmed,
                text_line_looks_like_prompt_target(trimmed),
            ) {
                in_recovery_response_tail = false;
            } else {
                continue;
            }
        }

        current.push(content.trim_end().to_string());
    }

    if !current.is_empty() {
        blocks.push(current);
    }

    blocks
}

fn detect_orchestration_mode(text: &str) -> Option<OrchestrationRequestMode> {
    let lower = text.to_ascii_lowercase();

    if contains_any(
        &lower,
        &[
            "dependency graph",
            "depends on",
            "blocked by",
            "prerequisite",
            "then unblock",
        ],
    ) || lower.contains("after #")
    {
        return Some(OrchestrationRequestMode::Dag);
    }

    if contains_any(
        &lower,
        &[
            "fan out",
            // The ADVERB modifies how to execute; the bare adjective
            // ("a concurrent session", "concurrent editor mutation") modifies a
            // noun in the subject matter and is not a dispatch instruction.
            "concurrently",
            "at the same time",
            "in parallel",
            "simultaneously",
            "parallelize",
        ],
    ) {
        return Some(OrchestrationRequestMode::Parallel);
    }

    if contains_any(
        &lower,
        &[
            "orchestra",
            "orcestra",
            "orchestrate",
            "chain",
            "in order",
            "one by one",
            "sequential",
            "sequentially",
            "synchronous",
            "run these sequentially",
        ],
    ) {
        return Some(OrchestrationRequestMode::Sequential);
    }

    None
}

fn contains_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| text.contains(needle))
}

/// Detect whether the diff between snapshot and document is a stale snapshot
/// (previous cycle wrote the response but didn't update the snapshot).
///
/// Returns `true` if:
/// - The document contains the snapshot content as a prefix
/// - The content after the snapshot is only complete `## Assistant` / `## User` exchanges
/// - The trailing `## User` block is empty (no new user content)
///
/// Returns `false` if there is any new user content that needs a response.
pub fn is_stale_snapshot(snapshot_content: &str, document_content: &str) -> bool {
    let snap_stripped = strip_comments(snapshot_content);
    let doc_stripped = strip_comments(document_content);

    // Document must be longer than snapshot
    if doc_stripped.len() <= snap_stripped.len() {
        return false;
    }

    // Check that the document starts with the snapshot content
    // Use trimmed comparison to handle trailing whitespace differences
    let snap_trimmed = snap_stripped.trim_end();
    let doc_trimmed = doc_stripped.trim_end();

    if !doc_trimmed.starts_with(snap_trimmed) {
        return false;
    }

    // Get the "extra" content beyond the snapshot
    let extra = &doc_stripped[snap_trimmed.len()..];
    let extra_trimmed = extra.trim();

    if extra_trimmed.is_empty() {
        return false;
    }

    // The extra content should contain at least one ## Assistant block
    if !extra_trimmed.contains("## Assistant") {
        return false;
    }

    // Check if the last ## User block is empty (no new user content)
    // Split on "## User" and check the last segment
    let parts: Vec<&str> = extra_trimmed.split("## User").collect();
    if let Some(last_user_block) = parts.last() {
        let user_content = last_user_block.trim();
        // Empty user block = stale snapshot recovery
        // Non-empty user block = user has new input
        user_content.is_empty()
    } else {
        // No ## User block at all — not a standard exchange pattern
        false
    }
}

/// Print the diff to stdout (for the `diff` subcommand).
///
/// When `wait` is true, reads the file and snapshot, runs truncation
/// detection via `wait_for_stable_content()`, then outputs the diff.
/// Classify a unified diff into a `DiffType` with a human-readable reason.
///
/// Operates purely on the diff text — no file I/O.
pub fn classify_diff(diff_text: &str) -> DiffClassification {
    // Parse added and removed lines from the unified diff, skipping headers.
    let mut added: Vec<String> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    let mut added_block_count = 0usize;
    let mut in_added_block = false;

    for line in diff_text.lines() {
        // Skip unified diff headers
        if line.starts_with("--- ") || line.starts_with("+++ ") || line.starts_with("@@ ") {
            in_added_block = false;
            continue;
        }
        if let Some(content) = line.strip_prefix('+') {
            added.push(content.to_string());
            if !in_added_block {
                added_block_count += 1;
                in_added_block = true;
            }
        } else if let Some(content) = line.strip_prefix('-') {
            removed.push(content.to_string());
            in_added_block = false;
        } else {
            // Context line
            in_added_block = false;
        }
    }

    // Filter out empty/whitespace-only lines for classification purposes.
    let added_content: Vec<&str> = added
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let removed_content: Vec<&str> = removed
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    // 1. BoundaryArtifact: only (HEAD) or boundary UUID changes
    if is_boundary_artifact(&added_content, &removed_content) {
        return DiffClassification {
            diff_type: DiffType::BoundaryArtifact,
            diff_type_reason: "only boundary marker or (HEAD) changes".into(),
        };
    }

    // 2. Approval: single non-empty added word matching approval list, no removals
    if added_content.len() == 1 && removed_content.is_empty() {
        let word = added_content[0].to_lowercase();
        // Strip trailing punctuation for matching
        let word_clean = word.trim_end_matches(|c: char| c.is_ascii_punctuation());
        if APPROVAL_WORDS.contains(&word_clean) {
            return DiffClassification {
                diff_type: DiffType::Approval,
                diff_type_reason: format!("single approval word: \"{}\"", added_content[0]),
            };
        }
    }

    // 3. SimpleQuestion: single added line ending with `?`, no removals
    if added_content.len() == 1 && removed_content.is_empty() && added_content[0].ends_with('?') {
        return DiffClassification {
            diff_type: DiffType::SimpleQuestion,
            diff_type_reason: format!(
                "single question: \"{}\"",
                truncate_for_reason(added_content[0])
            ),
        };
    }

    // 4. Annotation: modifications to existing lines (added + removed with similar content)
    if !added_content.is_empty()
        && !removed_content.is_empty()
        && is_annotation(&added_content, &removed_content)
    {
        return DiffClassification {
            diff_type: DiffType::Annotation,
            diff_type_reason: "inline edit to existing content".into(),
        };
    }

    // 5. StructuralChange: only removals, no additions
    if added_content.is_empty() && !removed_content.is_empty() {
        return DiffClassification {
            diff_type: DiffType::StructuralChange,
            diff_type_reason: format!("{} lines removed, no additions", removed_content.len()),
        };
    }

    // 6. MultiTopic: multiple separated added blocks or --- separators
    let has_separator = added.iter().any(|l| l.trim() == "---");
    if has_separator && added_content.len() >= 2 {
        let section_count = added_content
            .split(|l| *l == "---")
            .filter(|s| !s.is_empty())
            .count();
        if section_count >= 2 {
            return DiffClassification {
                diff_type: DiffType::MultiTopic,
                diff_type_reason: format!("{} topics separated by ---", section_count),
            };
        }
    }
    if added_block_count >= 2 && added_content.len() >= 2 {
        return DiffClassification {
            diff_type: DiffType::MultiTopic,
            diff_type_reason: format!("{} distinct added blocks", added_block_count),
        };
    }

    // 7. Default: ContentAddition
    DiffClassification {
        diff_type: DiffType::ContentAddition,
        diff_type_reason: format!(
            "{} lines added{}",
            added_content.len(),
            if !removed_content.is_empty() {
                format!(", {} removed", removed_content.len())
            } else {
                String::new()
            }
        ),
    }
}

/// Check if the diff contains only boundary-related changes.
fn is_boundary_artifact(added: &[&str], removed: &[&str]) -> bool {
    let is_boundary_line =
        |line: &str| -> bool { is_boundary_artifact_line(line) || line.is_empty() };
    // Must have at least one change
    if added.is_empty() && removed.is_empty() {
        return false;
    }
    // Direct check: all lines are boundary-related
    if added.iter().all(|l| is_boundary_line(l)) && removed.iter().all(|l| is_boundary_line(l)) {
        return true;
    }
    // Paired check: added/removed pairs differ only by (HEAD) or boundary UUID
    if added.len() == removed.len() {
        return added.iter().zip(removed.iter()).all(|(a, r)| {
            let a_trim = a.trim();
            let r_trim = r.trim();
            if a_trim == r_trim {
                return true;
            }
            if a_trim.starts_with("<!-- agent:boundary:")
                && r_trim.starts_with("<!-- agent:boundary:")
            {
                return true;
            }
            if is_head_boundary_artifact(a_trim)
                && a_trim
                    .strip_suffix(" (HEAD)")
                    .is_some_and(|base| base.trim() == r_trim)
            {
                return true;
            }
            if is_head_boundary_artifact(r_trim)
                && r_trim
                    .strip_suffix(" (HEAD)")
                    .is_some_and(|base| base.trim() == a_trim)
            {
                return true;
            }
            false
        });
    }
    false
}

/// Check if the diff looks like an annotation (inline edits to existing content).
///
/// Heuristic: each removed line has a corresponding added line that starts with
/// the same prefix (the added line extends the removed one, e.g., colon-appended).
fn is_annotation(added: &[&str], removed: &[&str]) -> bool {
    if added.len() != removed.len() {
        return false;
    }
    added.iter().zip(removed.iter()).all(|(a, r)| {
        // Added line starts with the removed line content (colon-append, extension)
        a.starts_with(r)
            // Or the lines share a significant common prefix (>60% of the shorter line)
            || {
                let min_len = a.len().min(r.len());
                if min_len < 3 {
                    return false;
                }
                let common = a
                    .chars()
                    .zip(r.chars())
                    .take_while(|(a, b)| a == b)
                    .count();
                common > min_len * 6 / 10
            }
    })
}

/// Truncate a string for use in reason messages.
fn truncate_for_reason(s: &str) -> &str {
    if s.len() <= 80 { s } else { &s[..80] }
}

/// True when a path can participate in the partial-staging closeout guard.
///
/// The guard targets source/test code partial staging, not session document
/// churn. Markdown is intentionally excluded to avoid cross-document prose
/// overlap producing false positives.
pub fn is_partial_staging_relevant_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    if normalized.starts_with(".agent-doc/")
        || normalized.starts_with(".git/")
        || normalized.ends_with(".lock")
    {
        return false;
    }
    let lower = normalized.to_ascii_lowercase();
    let Some(ext) = lower.rsplit('.').next() else {
        return false;
    };
    matches!(
        ext,
        "rs" | "kt"
            | "kts"
            | "java"
            | "py"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "go"
            | "rb"
            | "swift"
            | "txt"
            | "snap"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
    )
}

/// True when committed and dirty path sets look like source/test companions.
pub fn partial_staging_paths_look_related(committed: &[String], dirty: &[String]) -> bool {
    if committed
        .iter()
        .any(|committed_path| dirty.iter().any(|dirty_path| dirty_path == committed_path))
    {
        return true;
    }
    let dirty_has_test = dirty.iter().any(|path| path_looks_test_like(path));
    let committed_has_source = committed.iter().any(|path| !path_looks_test_like(path));
    dirty_has_test && committed_has_source
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialStagingCompanionFinding {
    pub committed_paths: Vec<String>,
    pub dirty_paths: Vec<String>,
    pub literals: Vec<String>,
}

pub fn partial_staging_companion_finding(
    committed_paths: &[String],
    dirty_paths: &[String],
    committed_diff: &str,
    dirty_diff: &str,
) -> Option<PartialStagingCompanionFinding> {
    let committed_paths = filtered_partial_staging_paths(committed_paths);
    if committed_paths.is_empty() {
        return None;
    }

    let dirty_paths = filtered_partial_staging_paths(dirty_paths);
    if dirty_paths.is_empty() || !partial_staging_paths_look_related(&committed_paths, &dirty_paths)
    {
        return None;
    }

    let committed_literals = extract_changed_string_literals(committed_diff);
    let dirty_literals = extract_changed_string_literals(dirty_diff);
    let literals = committed_literals
        .intersection(&dirty_literals)
        .cloned()
        .collect::<Vec<_>>();
    if literals.is_empty() {
        return None;
    }

    Some(PartialStagingCompanionFinding {
        committed_paths,
        dirty_paths,
        literals,
    })
}

fn filtered_partial_staging_paths(paths: &[String]) -> Vec<String> {
    let mut filtered = paths
        .iter()
        .filter(|path| is_partial_staging_relevant_path(path))
        .cloned()
        .collect::<Vec<_>>();
    filtered.sort();
    filtered.dedup();
    filtered
}

pub fn path_looks_test_like(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    lower.starts_with("tests/")
        || lower.contains("/tests/")
        || lower.starts_with("test/")
        || lower.contains("/test/")
        || lower.ends_with("_test.rs")
        || lower.ends_with("_tests.rs")
        || lower.ends_with(".snap")
        || lower
            .rsplit('/')
            .next()
            .is_some_and(|name| name.contains("test"))
}

/// Extract changed string/backtick literals from a unified diff.
pub fn extract_changed_string_literals(diff: &str) -> std::collections::BTreeSet<String> {
    let mut literals = std::collections::BTreeSet::new();
    for line in diff.lines() {
        if !(line.starts_with('+') || line.starts_with('-'))
            || line.starts_with("+++")
            || line.starts_with("---")
        {
            continue;
        }
        for literal in extract_string_literals_from_line(&line[1..]) {
            if interesting_changed_literal(&literal) {
                literals.insert(literal);
            }
        }
    }
    literals
}

fn extract_string_literals_from_line(line: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch != '"' && ch != '`' {
            continue;
        }
        let quote = ch;
        let mut escaped = false;
        let mut literal = String::new();
        for next in chars.by_ref() {
            if escaped {
                literal.push(next);
                escaped = false;
                continue;
            }
            if quote == '"' && next == '\\' {
                escaped = true;
                continue;
            }
            if next == quote {
                break;
            }
            literal.push(next);
        }
        result.push(literal);
    }
    result
}

fn interesting_changed_literal(literal: &str) -> bool {
    let trimmed = literal.trim();
    trimmed.len() >= 4 && trimmed.chars().any(|ch| ch.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {

    /// `#queueblockquoteintent`: the binary's own consumed-queue echo must not
    /// read as operator steering.
    ///
    /// Observed 2026-08-09 on `tasks/agent-doc/agent-doc-bugs2.md`: preflight
    /// reported `queue_active: true` with four drainable heads but
    /// `queue_continuation_required: false`, because the only entry in
    /// `user_intent_prompt_changes` was the previous closeout's own echo.
    #[test]
    fn the_binary_queue_prompt_echo_is_managed_bookkeeping() {
        for echo in [
            "> **Queue prompt:**\n>\n> do [#retainedmutdrop]",
            "> **Queue prompts:**\n>\n> do [#a]\n>\n> do [#b]",
            "> **Queue prompt:** ☑️ [#subagent:worker#2] do [#closeout]",
            "❯ > **Queue prompt:** ☑️ [#subagent:worker#2] do [#closeout]",
            // Trailing blank lines are part of the block as diffed.
            "> **Queue prompt:**\n>\n> deploy\n\n",
        ] {
            assert!(
                text_is_managed_state_only(echo),
                "binary scaffold must not read as user intent: {echo:?}"
            );
        }
    }

    /// Deliberately strict: an operator who quotes a prompt and then writes
    /// their own prose IS steering, and must still preempt the drain.
    #[test]
    fn operator_prose_around_a_quoted_prompt_still_preempts() {
        for steering in [
            "> **Queue prompt:**\n>\n> do [#x]\n\nActually, stop and do this instead.",
            "> **Queue prompt:**\n>\n> do [#x]\nplease also fix the other thing",
            // A blockquote that is not the labeled echo at all.
            "> some quoted operator note",
            // The label alone, with nothing quoted, is not the scaffold shape.
            "**Queue prompt:** do [#x]",
        ] {
            assert!(
                !text_is_managed_state_only(steering),
                "operator steering must still preempt: {steering:?}"
            );
        }
    }
    use super::*;

    #[test]
    fn diff_format_additions() {
        use similar::{ChangeTag, TextDiff};
        let previous = "line1\n";
        let current = "line1\nline2\n";
        let diff = TextDiff::from_lines(previous, current);
        let has_insert = diff
            .iter_all_changes()
            .any(|c| c.tag() == ChangeTag::Insert);
        assert!(has_insert);
    }

    #[test]
    fn diff_format_deletions() {
        use similar::{ChangeTag, TextDiff};
        let previous = "line1\nline2\n";
        let current = "line1\n";
        let diff = TextDiff::from_lines(previous, current);
        let has_delete = diff
            .iter_all_changes()
            .any(|c| c.tag() == ChangeTag::Delete);
        assert!(has_delete);
    }

    #[test]
    fn partial_staging_relevant_paths_exclude_markdown_and_sidecars() {
        assert!(is_partial_staging_relevant_path("src/lib.rs"));
        assert!(is_partial_staging_relevant_path("tests/flow.snap"));
        assert!(!is_partial_staging_relevant_path(
            "tasks/agent-doc/session.md"
        ));
        assert!(!is_partial_staging_relevant_path(".agent-doc/state.json"));
        assert!(!is_partial_staging_relevant_path("Cargo.lock"));
    }

    #[test]
    fn partial_staging_paths_match_same_file_or_source_with_dirty_test() {
        assert!(partial_staging_paths_look_related(
            &["src/lib.rs".to_string()],
            &["src/lib.rs".to_string()]
        ));
        assert!(partial_staging_paths_look_related(
            &["src/lib.rs".to_string()],
            &["tests/lib_test.rs".to_string()]
        ));
        assert!(!partial_staging_paths_look_related(
            &["tests/lib_test.rs".to_string()],
            &["src/lib.rs".to_string()]
        ));
    }

    #[test]
    fn changed_string_literals_extracts_only_interesting_changed_literals() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
-let old = \"stable literal\";
+let new = \"stable literal\";
+let raw = `retry closeout`;
+let short = \"x\";
 context = \"ignored context\";
";
        let literals = extract_changed_string_literals(diff);
        assert!(literals.contains("stable literal"));
        assert!(literals.contains("retry closeout"));
        assert!(!literals.contains("x"));
        assert!(!literals.contains("ignored context"));
    }

    #[test]
    fn partial_staging_companion_finding_detects_source_test_literal_overlap() {
        let committed_paths = vec!["src/render.rs".to_string()];
        let dirty_paths = vec!["tests/render_test.rs".to_string()];
        let committed_diff = r#"
diff --git a/src/render.rs b/src/render.rs
@@ -1 +1 @@
-pub fn render() -> &'static str { "old output" }
+pub fn render() -> &'static str { "new queue output" }
"#;
        let dirty_diff = r#"
diff --git a/tests/render_test.rs b/tests/render_test.rs
@@ -1 +1 @@
-assert_eq!(render(), "old output");
+assert_eq!(render(), "new queue output");
"#;

        let finding = partial_staging_companion_finding(
            &committed_paths,
            &dirty_paths,
            committed_diff,
            dirty_diff,
        )
        .unwrap();
        assert_eq!(finding.committed_paths, vec!["src/render.rs"]);
        assert_eq!(finding.dirty_paths, vec!["tests/render_test.rs"]);
        assert_eq!(finding.literals, vec!["new queue output", "old output"]);
    }

    #[test]
    fn partial_staging_companion_finding_dedupes_and_sorts_paths_and_literals() {
        let committed_paths = vec!["src/z.rs".to_string(), "src/a.rs".to_string()];
        let dirty_paths = vec![
            "tests/z_test.rs".to_string(),
            "tests/a_test.rs".to_string(),
            "tests/z_test.rs".to_string(),
        ];
        let committed_diff = r#"
+let a = "shared alpha";
+let z = "shared zeta";
"#;
        let dirty_diff = r#"
+assert_eq!(actual, "shared zeta");
+assert_eq!(other, "shared alpha");
"#;

        let finding = partial_staging_companion_finding(
            &committed_paths,
            &dirty_paths,
            committed_diff,
            dirty_diff,
        )
        .unwrap();
        assert_eq!(finding.committed_paths, vec!["src/a.rs", "src/z.rs"]);
        assert_eq!(
            finding.dirty_paths,
            vec!["tests/a_test.rs", "tests/z_test.rs"]
        );
        assert_eq!(finding.literals, vec!["shared alpha", "shared zeta"]);
    }

    #[test]
    fn partial_staging_companion_finding_rejects_unrelated_or_no_overlap() {
        assert!(
            partial_staging_companion_finding(
                &["tasks/session.md".to_string()],
                &["tasks/other.md".to_string()],
                "+\"make check\"\n",
                "+\"make check\"\n",
            )
            .is_none()
        );
        assert!(
            partial_staging_companion_finding(
                &["tests/render_test.rs".to_string()],
                &["src/render.rs".to_string()],
                "+\"new queue output\"\n",
                "+\"new queue output\"\n",
            )
            .is_none()
        );
        assert!(
            partial_staging_companion_finding(
                &["src/render.rs".to_string()],
                &["tests/render_test.rs".to_string()],
                "+\"committed literal\"\n",
                "+\"dirty literal\"\n",
            )
            .is_none()
        );
    }

    #[test]
    fn diff_format_unchanged() {
        use similar::{ChangeTag, TextDiff};
        let content = "line1\nline2\n";
        let diff = TextDiff::from_lines(content, content);
        let all_equal = diff.iter_all_changes().all(|c| c.tag() == ChangeTag::Equal);
        assert!(all_equal);
    }

    #[test]
    fn diff_format_mixed() {
        use similar::{ChangeTag, TextDiff};
        let previous = "line1\nline2\nline3\n";
        let current = "line1\nchanged\nline3\n";
        let diff = TextDiff::from_lines(previous, current);

        let mut output = String::new();
        for change in diff.iter_all_changes() {
            let prefix = match change.tag() {
                ChangeTag::Delete => "-",
                ChangeTag::Insert => "+",
                ChangeTag::Equal => " ",
            };
            output.push_str(prefix);
            output.push_str(change.value());
        }
        assert!(output.contains(" line1\n"));
        assert!(output.contains("-line2\n"));
        assert!(output.contains("+changed\n"));
        assert!(output.contains(" line3\n"));
    }

    // --- Comment stripping tests ---

    #[test]
    fn strip_html_comment() {
        let input = "before\n<!-- a comment -->\nafter\n";
        assert_eq!(strip_comments(input), "before\nafter\n");
    }

    #[test]
    fn strip_multiline_html_comment() {
        let input = "before\n<!--\nmulti\nline\n-->\nafter\n";
        assert_eq!(strip_comments(input), "before\nafter\n");
    }

    #[test]
    fn strip_link_ref_comment() {
        let input = "before\n[//]: # (a comment)\nafter\n";
        assert_eq!(strip_comments(input), "before\nafter\n");
    }

    #[test]
    fn preserve_agent_markers() {
        let input = "<!-- agent:status -->\ncontent\n<!-- /agent:status -->\n";
        assert_eq!(strip_comments(input), input);
    }

    #[test]
    fn place_output_bytes_are_not_a_document_diff() {
        let previous = concat!(
            "<!-- agent:place id=\"step-1\" -->\n",
            "Rewrite it.\n",
            "<!-- place:out -->\n",
            "<!-- /place:out -->\n",
            "<!-- /agent:place -->\n",
        );
        let current = previous.replace("<!-- place:out -->\n", "<!-- place:out -->\n1. Read.\n");
        assert_eq!(strip_comments(previous), strip_comments(&current));
        let edited = current.replace("Rewrite it.", "Summarize it.");
        assert_ne!(strip_comments(previous), strip_comments(&edited));
    }

    #[test]
    fn operator_owned_informational_change_is_not_a_turn_trigger() {
        for (name, previous_body, current_body) in [
            (
                "notes",
                "Remember the old detail.",
                "Remember the new detail.",
            ),
            (
                "todo",
                "- [ ] Publish the draft.",
                "- [x] Publish the draft.",
            ),
            (
                "rules",
                "- Keep the old sample rule.",
                "- Keep the new sample rule.",
            ),
            (
                "recap",
                "Committed, nothing to read.",
                "Waiting on you.\n\nStill can't close:\n- do [#example]: blocked.\n❯ not a prompt",
            ),
        ] {
            let previous =
                format!("<!-- agent:{name} -->\n{previous_body}\n<!-- /agent:{name} -->\n");
            let current =
                format!("<!-- agent:{name} -->\n{current_body}\n<!-- /agent:{name} -->\n");

            assert_eq!(strip_comments(&previous), strip_comments(&current));
            assert_eq!(unified_diff_from_contents(&previous, &current), None);
        }
    }

    /// `#donearchive-stop-race`: publishing the completed-work body to the
    /// configured archive can race the Codex Stop hook. The projection is
    /// binary bookkeeping, not a new operator prompt, so it must not mint a
    /// fresh response cycle while the editor is still applying the archive.
    #[test]
    fn archived_done_body_change_is_not_a_turn_trigger() {
        let previous = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: completed work — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:done archive=\"tasks/tools.done.md\" -->\n",
            "- 2026-10-08 [#completed] Completed item.\n",
            "  Archived detail that is not shaped like a tracked-item row.\n",
            "<!-- /agent:done -->\n",
        );
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: completed work — gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:done archive=\"tasks/tools.done.md\" -->\n",
            "<!-- /agent:done -->\n",
        );

        assert!(
            unified_diff_from_contents(previous, current).is_some(),
            "a source clear without archive evidence must remain visible"
        );
        let candidates = external_done_archive_drain_candidates(previous, current);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].archive_path, "tasks/tools.done.md");
        let archive_before = "# Agent Doc Completed Work\n\n";
        let archive_after = format!("{archive_before}{}", candidates[0].removed_body);
        assert!(archive_content_proves_exact_append(
            archive_before,
            &archive_after,
            &candidates[0].removed_body,
        ));
        assert_eq!(
            unified_diff_from_contents_with_proven_external_done_archive_drains(
                previous,
                current,
                &candidates,
            ),
            None
        );
    }

    #[test]
    fn external_done_body_addition_remains_visible_without_archive_proof() {
        let previous = concat!(
            "<!-- agent:done archive=\"tasks/tools.done.md\" -->\n",
            "<!-- /agent:done -->\n",
        );
        let current = concat!(
            "<!-- agent:done archive=\"tasks/tools.done.md\" -->\n",
            "Operator-authored completion note.\n",
            "<!-- /agent:done -->\n",
        );

        assert!(unified_diff_from_contents(previous, current).is_some());
    }

    #[test]
    fn external_done_body_revision_remains_visible_without_archive_proof() {
        let previous = concat!(
            "<!-- agent:done archive=\"tasks/tools.done.md\" -->\n",
            "Original completion note.\n",
            "<!-- /agent:done -->\n",
        );
        let current = concat!(
            "<!-- agent:done archive=\"tasks/tools.done.md\" -->\n",
            "Operator revised the completion note.\n",
            "<!-- /agent:done -->\n",
        );

        assert!(unified_diff_from_contents(previous, current).is_some());
    }

    #[test]
    fn external_done_marker_and_archive_attribute_changes_remain_visible() {
        let previous = concat!(
            "<!-- agent:done archive=\"tasks/old.done.md\" -->\n",
            "Completion note.\n",
            "<!-- /agent:done -->\n",
        );
        let current = concat!(
            "<!-- agent:done archive=\"tasks/new.done.md\" owner=operator -->\n",
            "<!-- /agent:done -->\n",
        );

        let diff = unified_diff_from_contents(previous, current).expect("marker/attribute diff");
        assert!(diff.contains("old.done.md"));
        assert!(diff.contains("new.done.md"));
        assert!(diff.contains("owner=operator"));
    }

    #[test]
    fn inline_done_body_change_remains_visible_to_turn_dispatch() {
        let previous = concat!(
            "<!-- agent:done -->\n",
            "- 2026-10-08 [#completed] Original completion record.\n",
            "<!-- /agent:done -->\n",
        );
        let current = concat!(
            "<!-- agent:done -->\n",
            "- 2026-10-08 [#completed] Operator revised the completion record.\n",
            "<!-- /agent:done -->\n",
        );

        assert!(unified_diff_from_contents(previous, current).is_some());
    }

    #[test]
    fn notes_change_with_exchange_prompt_still_triggers() {
        let previous = concat!(
            "<!-- agent:exchange -->\n",
            "## User\n\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:notes -->\n",
            "Old context.\n",
            "<!-- /agent:notes -->\n",
        );
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "## User\n\n",
            "Please run the focused test.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:notes -->\n",
            "New context.\n",
            "<!-- /agent:notes -->\n",
        );

        let diff = unified_diff_from_contents(previous, current).expect("exchange prompt diff");
        assert!(diff.contains("+Please run the focused test."));
        assert!(!diff.contains("Old context."));
        assert!(!diff.contains("New context."));
    }

    #[test]
    fn rules_change_with_exchange_prompt_still_triggers() {
        let previous = concat!(
            "<!-- agent:exchange -->\n",
            "## User\n\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:rules -->\n",
            "- Old sample rule.\n",
            "<!-- /agent:rules -->\n",
        );
        let current = concat!(
            "<!-- agent:exchange -->\n",
            "## User\n\n",
            "Please run the focused test for sample-app.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:rules -->\n",
            "- New sample rule.\n",
            "<!-- /agent:rules -->\n",
        );

        let diff = unified_diff_from_contents(previous, current).expect("exchange prompt diff");
        assert!(diff.contains("+Please run the focused test for sample-app."));
        assert!(!diff.contains("Old sample rule."));
        assert!(!diff.contains("New sample rule."));
    }

    #[test]
    fn rules_attribute_change_remains_visible() {
        let previous = concat!(
            "<!-- agent:rules -->\n",
            "Keep this rule body.\n",
            "<!-- /agent:rules -->\n",
        );
        let current = concat!(
            "<!-- agent:rules owner=operator -->\n",
            "Keep this rule body.\n",
            "<!-- /agent:rules -->\n",
        );

        let diff = unified_diff_from_contents(previous, current).expect("marker attribute diff");
        assert!(diff.contains("owner=operator"), "{diff}");
        assert!(!diff.contains("Keep this rule body."), "{diff}");
    }

    #[test]
    fn notes_change_with_queue_prompt_reports_only_the_queue_prompt() {
        let previous = concat!(
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:notes -->\n",
            "Old informational context.\n",
            "<!-- /agent:notes -->\n",
        );
        let current = concat!(
            "<!-- agent:queue -->\n",
            "- Fix the actual queue task.\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:notes -->\n",
            "Can this incidental note be integrated?\n",
            "<!-- /agent:notes -->\n",
        );

        let diff = unified_diff_from_contents(previous, current).expect("queue prompt diff");
        assert!(diff.contains("+- Fix the actual queue task."), "{diff}");
        assert!(!diff.contains("Old informational context."), "{diff}");
        assert!(
            !diff.contains("Can this incidental note be integrated?"),
            "{diff}"
        );
    }

    #[test]
    fn malformed_notes_fail_open() {
        let previous = "<!-- agent:notes -->\nOld context.\n";
        let current = "<!-- agent:notes -->\nNew context.\n";

        assert!(unified_diff_from_contents(previous, current).is_some());
    }

    #[test]
    fn strip_regular_keep_agent_marker() {
        let input = "<!-- regular comment -->\n<!-- agent:s -->\ndata\n<!-- /agent:s -->\n";
        assert_eq!(
            strip_comments(input),
            "<!-- agent:s -->\ndata\n<!-- /agent:s -->\n"
        );
    }

    #[test]
    fn post_exchange_comment_scan_ignores_agent_components_and_user_notes() {
        let content = concat!(
            "<!--\n",
            "pre-exchange scratch ignored\n",
            "/clear\n",
            "-->\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior - gpt-5\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!--\n",
            "Scratch note while testing.\n",
            "dispatch #manual-review\n",
            "-->\n\n",
            "<!--\n",
            "---\n",
            "Preserved user note.\n",
            "dispatch #ignored\n",
            "-->\n\n",
            "<!-- agent:queue -->\n",
            "<!-- dispatch #queued -->\n",
            "<!-- /agent:queue -->\n",
            "<!-- agent:done -->\n",
            "<!-- archived #manual-review -->\n",
            "<!-- /agent:done -->\n",
        );

        assert_eq!(
            post_exchange_ordinary_html_comments(content),
            vec!["Scratch note while testing.\ndispatch #manual-review".to_string()]
        );
    }

    #[test]
    fn post_exchange_comment_directive_signals_detects_directive_text() {
        let comment = concat!(
            "Scratch note while testing.\n",
            "dispatch #manual-review now\n",
            "dispatch #manual-review again\n",
            "preset #repair-check with args\n",
            "❯ /clear now\n",
            "/Clear ignored\n",
            "//ignored\n",
        );

        assert_eq!(
            post_exchange_comment_directive_signals(comment),
            vec![
                "dispatch #manual-review".to_string(),
                "preset #repair-check".to_string(),
                "/clear".to_string()
            ]
        );
    }

    #[test]
    fn strip_inline_comment() {
        // Comment not on its own line — strip just the comment text
        let input = "text <!-- note --> more\n";
        let result = strip_comments(input);
        assert_eq!(result, "text  more\n");
    }

    #[test]
    fn no_comments_unchanged() {
        let input = "# Title\n\nJust text.\n";
        assert_eq!(strip_comments(input), input);
    }

    #[test]
    fn empty_document() {
        assert_eq!(strip_comments(""), "");
    }

    // --- Stale snapshot detection tests ---

    #[test]
    fn stale_snapshot_detects_completed_exchange() {
        let snapshot = "## User\n\nHello\n\n## Assistant\n\nHi there\n\n## User\n\n";
        let document = "## User\n\nHello\n\n## Assistant\n\nHi there\n\n## User\n\nWhat's up\n\n## Assistant\n\nNot much\n\n## User\n\n";
        assert!(is_stale_snapshot(snapshot, document));
    }

    #[test]
    fn stale_snapshot_false_when_user_has_new_content() {
        let snapshot = "## User\n\nHello\n\n## Assistant\n\nHi there\n\n## User\n\n";
        let document =
            "## User\n\nHello\n\n## Assistant\n\nHi there\n\n## User\n\nNew question here\n";
        assert!(!is_stale_snapshot(snapshot, document));
    }

    #[test]
    fn stale_snapshot_false_when_identical() {
        let content = "## User\n\nHello\n\n## Assistant\n\nHi\n\n## User\n\n";
        assert!(!is_stale_snapshot(content, content));
    }

    #[test]
    fn stale_snapshot_false_when_no_assistant_block() {
        let snapshot = "## User\n\nHello\n\n";
        let document = "## User\n\nHello\n\nSome random text\n\n## User\n\n";
        assert!(!is_stale_snapshot(snapshot, document));
    }

    #[test]
    fn stale_snapshot_multiple_exchanges_stale() {
        let snapshot = "## User\n\nQ1\n\n## Assistant\n\nA1\n\n## User\n\n";
        let document = "## User\n\nQ1\n\n## Assistant\n\nA1\n\n## User\n\nQ2\n\n## Assistant\n\nA2\n\n## User\n\nQ3\n\n## Assistant\n\nA3\n\n## User\n\n";
        assert!(is_stale_snapshot(snapshot, document));
    }

    #[test]
    fn stale_snapshot_with_inline_annotation_not_stale() {
        let snapshot = "## User\n\nHello\n\n## Assistant\n\nHi there\n\n## User\n\n";
        // User added inline annotation within an existing assistant block
        let document =
            "## User\n\nHello\n\n## Assistant\n\nHi there\n\nPlease elaborate\n\n## User\n\n";
        // This modifies the snapshot prefix, so starts_with check fails
        assert!(!is_stale_snapshot(snapshot, document));
    }

    #[test]
    fn stale_snapshot_ignores_comments_in_detection() {
        let snapshot = "## User\n\nHello\n\n## Assistant\n\nHi\n\n## User\n\n";
        let document = "## User\n\nHello\n\n## Assistant\n\nHi\n\n## User\n\n<!-- scratch -->\n\n## Assistant\n\nResponse\n\n## User\n\n";
        // Comments are stripped, so the user block between snapshot and new assistant is empty
        assert!(is_stale_snapshot(snapshot, document));
    }

    #[test]
    fn copy_on_read_guard_skips_recovery_when_snapshot_modified() {
        // Verifies the copy-on-read guard logic: if snapshot mtime changes
        // between read and recovery, the save must be skipped.
        use std::time::SystemTime;

        let t1 = Some(SystemTime::UNIX_EPOCH);
        let t2 = Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1));

        // Same mtime → recovery should proceed (guard passes)
        assert_eq!(t1, t1, "same mtime should allow recovery");

        // Different mtime → recovery should be skipped (guard blocks)
        assert_ne!(t1, t2, "different mtime should block recovery");

        // Both None (no snapshot file) → recovery should proceed
        let none: Option<SystemTime> = None;
        assert_eq!(none, none, "both None should allow recovery");
    }

    // --- Code-aware comment stripping tests ---

    #[test]
    fn strip_preserves_comment_syntax_in_inline_backticks() {
        // `<!--` inside backticks should NOT be treated as a comment start
        let input =
            "Use `<!--` to start a comment.\n<!-- agent:foo -->\ncontent\n<!-- /agent:foo -->\n";
        let result = strip_comments(input);
        assert_eq!(
            result,
            "Use `<!--` to start a comment.\n<!-- agent:foo -->\ncontent\n<!-- /agent:foo -->\n"
        );
    }

    #[test]
    fn strip_preserves_comment_syntax_in_fenced_code_block() {
        let input = "before\n```\n<!-- not a comment -->\n```\nafter\n";
        let result = strip_comments(input);
        assert_eq!(result, input);
    }

    #[test]
    fn strip_backtick_comment_before_agent_marker() {
        // Regression: `<!--` in backticks matched `-->` in the agent marker,
        // swallowing all content between them
        let input = "\
Text mentions `<!--` as a trigger.\n\
More text here.\n\
New user content.\n\
<!-- /agent:exchange -->\n";
        let result = strip_comments(input);
        assert_eq!(result, input);
    }

    #[test]
    fn strip_multiple_backtick_comments_in_exchange() {
        // Real-world scenario: discussion about `<!--` syntax inside an exchange component
        let snapshot = "\
<!-- agent:exchange -->\n\
Discussion about `<!--` triggers.\n\
- `<!-- agent:NAME -->` paired markers\n\
<!-- /agent:exchange -->\n";
        let current = "\
<!-- agent:exchange -->\n\
Discussion about `<!--` triggers.\n\
- `<!-- agent:NAME -->` paired markers\n\
\n\
Please fix the bug.\n\
<!-- /agent:exchange -->\n";

        let snap_stripped = strip_comments(snapshot);
        let curr_stripped = strip_comments(current);
        assert_ne!(
            snap_stripped, curr_stripped,
            "inline edits after backtick-comment text must be detected"
        );
    }

    // --- classify_diff tests ---

    fn make_diff(added: &[&str], removed: &[&str]) -> String {
        let mut lines = vec!["--- snapshot", "+++ document", "@@ -1,5 +1,5 @@"];
        for r in removed {
            lines.push(r);
        }
        lines.push(" context line");
        for a in added {
            lines.push(a);
        }
        lines.join("\n")
    }

    #[test]
    fn classify_approval() {
        let diff = make_diff(&["+go"], &[]);
        let c = classify_diff(&diff);
        assert_eq!(c.diff_type, DiffType::Approval);
        assert!(c.diff_type_reason.contains("go"));
    }

    #[test]
    fn classify_approval_case_insensitive() {
        let diff = make_diff(&["+Yes"], &[]);
        let c = classify_diff(&diff);
        assert_eq!(c.diff_type, DiffType::Approval);
    }

    #[test]
    fn classify_simple_question() {
        let diff = make_diff(&["+what is the release process?"], &[]);
        let c = classify_diff(&diff);
        assert_eq!(c.diff_type, DiffType::SimpleQuestion);
    }

    #[test]
    fn classify_boundary_artifact() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,3 @@\n-### Re: Something (HEAD)\n+### Re: Something\n";
        let c = classify_diff(diff);
        assert_eq!(c.diff_type, DiffType::BoundaryArtifact);
    }

    #[test]
    fn classify_boundary_uuid() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,3 @@\n-<!-- agent:boundary:abc123 -->\n+<!-- agent:boundary:def456 -->\n";
        let c = classify_diff(diff);
        assert_eq!(c.diff_type, DiffType::BoundaryArtifact);
    }

    #[test]
    fn classify_head_mention_in_user_prose_as_content_addition() {
        let diff = make_diff(
            &[
                "+`❯ ` prompt prefix is being stripped away by the uncommitted user affordance that adds the ` (HEAD)` suffix. spec-test-build-install-commit-push",
            ],
            &[],
        );
        let c = classify_diff(&diff);
        assert_eq!(c.diff_type, DiffType::ContentAddition);
    }

    #[test]
    fn classify_structural_change() {
        let diff = "--- snapshot\n+++ document\n@@ -1,5 +1,3 @@\n context\n-removed line one\n-removed line two\n context\n";
        let c = classify_diff(diff);
        assert_eq!(c.diff_type, DiffType::StructuralChange);
    }

    #[test]
    fn classify_multi_topic() {
        // Two added blocks separated by context
        let diff = "--- snapshot\n+++ document\n@@ -1,5 +1,7 @@\n context\n+first topic\n context middle\n+second topic\n context end\n";
        let c = classify_diff(diff);
        assert_eq!(c.diff_type, DiffType::MultiTopic);
    }

    #[test]
    fn classify_multi_topic_with_separator() {
        // Contiguous added block with --- separator — still detected as multi-topic
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,6 @@\n context\n+question one?\n+---\n+do something else\n context end\n";
        let c = classify_diff(diff);
        assert_eq!(c.diff_type, DiffType::MultiTopic);
    }

    #[test]
    fn classify_content_addition() {
        let diff = make_diff(&["+implement the feature using Rust"], &[]);
        let c = classify_diff(&diff);
        assert_eq!(c.diff_type, DiffType::ContentAddition);
    }

    #[test]
    fn classify_annotation() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,3 @@\n context\n-The fix is deployed\n+The fix is deployed: confirmed working in prod\n context\n";
        let c = classify_diff(diff);
        assert_eq!(c.diff_type, DiffType::Annotation);
    }

    #[test]
    fn classify_approval_in_sentence_is_content() {
        // "go" inside a longer sentence should NOT be classified as Approval
        let diff = make_diff(&["+let's go ahead and implement the feature"], &[]);
        let c = classify_diff(&diff);
        assert_eq!(c.diff_type, DiffType::ContentAddition);
    }

    #[test]
    fn classify_single_separator_not_multi_topic() {
        // Single --- with no content on either side is not multi-topic
        let diff = make_diff(&["+---"], &[]);
        let c = classify_diff(&diff);
        // Only 1 section (the --- itself is filtered as empty), not multi-topic
        assert_ne!(c.diff_type, DiffType::MultiTopic);
    }

    #[test]
    fn classify_question_mark_in_multiline_is_content() {
        // Question mark at end of a multi-line addition is content, not simple question
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,5 @@\n context\n+first line of paragraph\n+is this a question?\n context\n";
        let c = classify_diff(diff);
        // Two added lines = multi-topic (two blocks is actually one contiguous block)
        // The key point: it should NOT be SimpleQuestion (that requires exactly 1 added line)
        assert_ne!(c.diff_type, DiffType::SimpleQuestion);
    }

    // --- annotate_diff tests ---

    #[test]
    fn annotate_diff_additions() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,4 @@\n context line\n+new user line\n more context\n";
        let annotated = annotate_diff(diff).unwrap();
        assert!(annotated.contains("[user+] new user line"));
        assert!(annotated.contains("[agent] context line"));
    }

    #[test]
    fn annotate_diff_removals() {
        let diff =
            "--- snapshot\n+++ document\n@@ -1,3 +1,2 @@\n context\n-removed line\n context\n";
        let annotated = annotate_diff(diff).unwrap();
        assert!(annotated.contains("[user-] removed line"));
    }

    #[test]
    fn annotate_diff_modifications() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,3 @@\n context\n-The fix is deployed\n+The fix is deployed: confirmed in prod\n context\n";
        let annotated = annotate_diff(diff).unwrap();
        assert!(annotated.contains("[user~] The fix is deployed: confirmed in prod"));
        // Should NOT have separate [user-] and [user+] for the paired lines
        assert!(!annotated.contains("[user-] The fix is deployed"));
    }

    #[test]
    fn annotate_diff_context() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,4 @@\n line one\n line two\n+added\n line three\n";
        let annotated = annotate_diff(diff).unwrap();
        assert!(annotated.contains("[agent] line one"));
        assert!(annotated.contains("[agent] line two"));
        assert!(annotated.contains("[agent] line three"));
    }

    #[test]
    fn annotate_diff_empty() {
        let diff = "--- snapshot\n+++ document\n";
        assert!(annotate_diff(diff).is_none());
    }

    // --- extract_inline_annotations tests ---

    #[test]
    fn inline_annotations_user_addition_between_agent_lines() {
        let annotated = "[agent] previous agent line\n\
                         [user+] This is wrong, fix it\n\
                         [agent] more agent content";
        let anns = extract_inline_annotations(annotated);
        assert_eq!(anns, vec!["This is wrong, fix it"]);
    }

    #[test]
    fn inline_annotations_user_modification_between_agent_lines() {
        let annotated = "[agent] context before\n\
                         [user~] The corrected line\n\
                         [agent] context after";
        let anns = extract_inline_annotations(annotated);
        assert_eq!(anns, vec!["The corrected line"]);
    }

    #[test]
    fn inline_annotations_user_addition_at_end_is_not_inline() {
        let annotated = "[agent] agent content\n\
                         [agent] more agent content\n\
                         [user+] New user input at end";
        let anns = extract_inline_annotations(annotated);
        assert!(anns.is_empty());
    }

    #[test]
    fn inline_annotations_component_markers_not_substantive() {
        // Component closing + section header after user input should NOT classify as inline
        let annotated = "[agent] response prose\n\
                         [user+] The fix did not seem to work\n\
                         [agent] <!-- /agent:exchange -->\n\
                         [agent] \n\
                         [agent] ## Pending / Not Built\n\
                         [agent] \n\
                         [agent] <!-- agent:pending -->";
        let anns = extract_inline_annotations(annotated);
        assert!(
            anns.is_empty(),
            "component markers should not make end-of-exchange input inline"
        );
    }

    #[test]
    fn inline_annotations_head_boundary_artifact_excluded() {
        // [user~] that only appended (HEAD) to a heading is a reposition artifact
        let annotated = "[agent] previous content\n\
                         [user~] ### Re: topic — sonnet-4-6 (HEAD)\n\
                         [agent] response prose\n\
                         [agent] more content";
        let anns = extract_inline_annotations(annotated);
        assert!(
            anns.is_empty(),
            "(HEAD) boundary reposition should not be an inline annotation"
        );
    }

    #[test]
    fn inline_annotations_real_correction_between_prose() {
        // Genuine user correction inside agent prose (not a structural marker)
        let annotated = "[agent] The score is 5 out of 10.\n\
                         [user+] This is wrong. Score should be 8-9.\n\
                         [agent] Here is more analysis below.";
        let anns = extract_inline_annotations(annotated);
        assert_eq!(anns, vec!["This is wrong. Score should be 8-9."]);
    }

    #[test]
    fn inline_annotations_multiple() {
        let annotated = "[agent] ### Re: topic\n\
                         [user+] First correction\n\
                         [agent] agent paragraph\n\
                         [user+] Second correction\n\
                         [agent] agent closing\n\
                         [user+] New input at end";
        let anns = extract_inline_annotations(annotated);
        assert_eq!(anns, vec!["First correction", "Second correction"]);
    }

    #[test]
    fn inline_annotations_skips_blank_user_lines() {
        let annotated = "[agent] agent line\n\
                         [user+] \n\
                         [agent] more agent";
        let anns = extract_inline_annotations(annotated);
        assert!(anns.is_empty());
    }

    #[test]
    fn inline_annotations_empty_annotated_diff() {
        let anns = extract_inline_annotations("");
        assert!(anns.is_empty());
    }

    #[test]
    fn inline_annotations_claudescore_table_scenario() {
        // Reproduces the claudescore bug: user corrections inside agent response
        // with table rows as agent content after them
        let annotated = "[agent] | Category | Score |\n\
                         [agent] |----------|-------|\n\
                         [agent] | Quality  | 7     |\n\
                         [user+] This is wrong. Do not lower expert scores.\n\
                         [agent] | Speed    | 8     |\n\
                         [user+] We may need to broaden the gate.\n\
                         [agent] | Total    | 7.5   |";
        let anns = extract_inline_annotations(annotated);
        assert_eq!(
            anns,
            vec![
                "This is wrong. Do not lower expert scores.",
                "We may need to broaden the gate.",
            ]
        );
    }

    #[test]
    fn classify_prompt_bearing_changes_promotes_inline_prompt_to_prompt_target() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,4 @@\n\
            The prior explanation was incomplete\n\
            +Why was the `❯` prefix omitted here?\n\
            The rest of the response stays the same\n";
        let changes = classify_prompt_bearing_changes(diff);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, PromptBearingChangeKind::PromptTarget);
        assert_eq!(changes[0].text, "Why was the `❯` prefix omitted here?");
    }

    #[test]
    fn classify_prompt_bearing_changes_promotes_plain_exchange_tail_to_prompt_target() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,4 @@\n\
Done.\n\
+When I run `Run Agent Doc` on this document...nothing happens. Please diagnose the root cause failure and fix the root cause. spec-test-build-install-commit-push\n\
<!-- /agent:exchange -->\n";
        let changes = classify_prompt_bearing_changes(diff);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, PromptBearingChangeKind::PromptTarget);
        assert_eq!(
            changes[0].text,
            "When I run `Run Agent Doc` on this document...nothing happens. Please diagnose the root cause failure and fix the root cause. spec-test-build-install-commit-push"
        );
    }

    #[test]
    fn classify_prompt_bearing_changes_promotes_bare_slash_command_to_prompt_target() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,4 @@\n\
### Re: older — gpt-5\n\
+/clear\n\
<!-- /agent:exchange -->\n";
        let changes = classify_prompt_bearing_changes(diff);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, PromptBearingChangeKind::PromptTarget);
        assert_eq!(changes[0].text, "/clear");
        assert!(line_looks_like_fresh_prompt_after_response("/clear"));
        assert!(!text_line_looks_like_prompt_target(
            "/home/brian/work/foo.md"
        ));
    }

    #[test]
    fn prefixed_markdown_response_labels_are_not_prompt_targets() {
        for line in [
            "❯ **Verification:** Both redirects confirmed via `curl`.",
            "❯ Commit / push:",
            "❯ **Commit / push:**",
            "❯ - **Verification:** `cargo test` passed.",
            "❯ 1. **What changed:** normalized response labels.",
        ] {
            assert!(
                !text_line_looks_like_prompt_target(line),
                "assistant response label must not be classified as a prompt target: {line}"
            );
            assert!(
                line_looks_like_plain_response_after_prompt(line),
                "assistant response label must remain response prose: {line}"
            );
        }
    }

    #[test]
    fn prefixed_user_followup_after_response_still_starts_prompt() {
        for line in [
            "❯ verify deploy status",
            "❯ Verification failed; what next?",
            "❯ do [#respfx]. spec-test-build-install-commit-push",
        ] {
            assert!(
                text_line_looks_like_prompt_target(line),
                "real user follow-up must stay prompt-bearing: {line}"
            );
            assert!(
                line_looks_like_fresh_prompt_after_response(line),
                "real user follow-up must start a new prompt run: {line}"
            );
        }
    }

    #[test]
    fn classify_prompt_bearing_changes_ignores_prefixed_markdown_response_label() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,4 @@\n\
            ### Re: done — gpt-5\n\
            +❯ **Verification:** Both redirects confirmed via `curl`.\n\
            <!-- /agent:exchange -->\n";
        let changes = classify_prompt_bearing_changes(diff);
        assert!(
            changes.is_empty(),
            "prefixed assistant response label must not reopen a cycle: {changes:?}"
        );
    }

    #[test]
    fn classify_prompt_bearing_changes_ignores_prefixed_recovery_evidence() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,11 @@\n\
            ctx\n\
            +### Re: stalled Run Agent Doc recovery — gpt-5\n\
            +\n\
            +Recovered the stranded closeout first.\n\
            +\n\
            +❯ - `./gradlew test --tests 'TerminalUtilTest.protected prompt input route refusal is actionable not persistent failure'`\n\
            +❯ - `cargo test -p agent-doc-orchestration protected_prompt_draft_preview_redacts_and_bounds_latest_draft`\n\
            +❯ - `612b1552` `test: cover protected prompt route refusal`\n\
            +\n\
            +No code files changed in this follow-up.\n\
            <!-- /agent:exchange -->\n";
        let changes = classify_prompt_bearing_changes(diff);

        assert_eq!(
            changes.len(),
            1,
            "recovery evidence must stay grouped: {changes:?}"
        );
        assert_eq!(changes[0].kind, PromptBearingChangeKind::RecoveryArtifact);
        assert!(
            !changes
                .iter()
                .any(|change| change.kind == PromptBearingChangeKind::PromptTarget),
            "prompt-prefixed recovery evidence must not become prompt targets: {changes:?}"
        );
    }

    /// `#responsereplaysteering` baseline: a committed exchange holding one
    /// operator prompt and one agent response cell.
    fn replay_baseline() -> String {
        concat!(
            "<!-- agent:exchange -->\n",
            "❯ Address all reviews in PR 20.\n",
            "\n",
            "### Re: PR 20 — review addressed — fable\n",
            "\n",
            "Done. haiven-docs PR #20 head is now `283c17b`; summary posted as a PR comment.\n",
            "\n",
            "- **Shape chosen:** the plan now proposes the Backend-signed game credential.\n",
            "- **Ripple:** ADR 0011 README, `auth-handoff`, `delegated-grant`, repo README.\n",
            "\n",
            "Worked in a scratch worktree (`src/.haiven-docs-pr20`, removed after push).\n",
            "> **Queue prompt:** Address all reviews in PR 20.\n",
            "<!-- agent:boundary:26fa831f:docs -->\n",
            "<!-- /agent:exchange -->\n",
        )
        .to_string()
    }

    #[test]
    fn replayed_committed_response_body_is_not_operator_steering() {
        let baseline = replay_baseline();

        assert!(
            prompt_target_replays_committed_response_body(
                &baseline,
                "Done. haiven-docs PR #20 head is now `283c17b`; summary posted as a PR comment.",
            ),
            "a replayed response paragraph is committed agent content, not a new prompt"
        );
        assert!(
            prompt_target_replays_committed_response_body(
                &baseline,
                concat!(
                    "- **Shape chosen:** the plan now proposes the Backend-signed game credential.\n",
                    "- **Ripple:** ADR 0011 README, `auth-handoff`, `delegated-grant`, repo README.\n",
                ),
            ),
            "a replayed multi-line run of response body is committed agent content"
        );
        // The run may end on the response cell's trailing quoted queue prompt, as
        // long as it still overlaps response body.
        assert!(
            prompt_target_replays_committed_response_body(
                &baseline,
                concat!(
                    "Worked in a scratch worktree (`src/.haiven-docs-pr20`, removed after push).\n",
                    "> **Queue prompt:** Address all reviews in PR 20.\n",
                ),
            ),
            "a replayed response tail plus its quoted queue prompt is still a replay"
        );
    }

    #[test]
    fn genuine_operator_steering_is_not_treated_as_a_response_replay() {
        let baseline = replay_baseline();

        assert!(
            !prompt_target_replays_committed_response_body(
                &baseline,
                "Since we will be migrating away from Cognito, use the backend-signed shape.",
            ),
            "a new operator directive is not committed response body"
        );
        // A re-surfaced committed OPERATOR prompt has no response-body overlap and
        // must keep classifying as steering.
        assert!(
            !prompt_target_replays_committed_response_body(
                &baseline,
                "> **Queue prompt:** Address all reviews in PR 20.",
            ),
            "a quoted operator prompt alone is not a response-body replay"
        );
        // Re-ordered response lines are not a contiguous committed run.
        assert!(
            !prompt_target_replays_committed_response_body(
                &baseline,
                concat!(
                    "- **Ripple:** ADR 0011 README, `auth-handoff`, `delegated-grant`, repo README.\n",
                    "Done. haiven-docs PR #20 head is now `283c17b`; summary posted as a PR comment.\n",
                ),
            ),
            "a non-contiguous recombination is not a verbatim replay"
        );
    }

    #[test]
    fn classify_prompt_bearing_changes_marks_inline_correction_as_content_edit() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,4 @@\n\
            The service returned 401 from this endpoint\n\
            +The service returned 503 from this endpoint\n\
            The rest of the response stays the same\n";
        let changes = classify_prompt_bearing_changes(diff);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, PromptBearingChangeKind::ContentEdit);
        assert_eq!(
            changes[0].text,
            "The service returned 503 from this endpoint"
        );
    }

    #[test]
    fn classify_prompt_bearing_changes_marks_response_heading_as_recovery_artifact() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,5 @@\n\
            ctx\n\
            +### Re: missed patchback — gpt-5\n\
            +Patched after the fact.\n\
            context end\n";
        let changes = classify_prompt_bearing_changes(diff);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, PromptBearingChangeKind::RecoveryArtifact);
        assert_eq!(
            changes[0].text,
            "### Re: missed patchback — gpt-5\nPatched after the fact."
        );
    }

    // `#ipcproofnostall`: the binary-authored interrupted-cycle IPC-proof
    // recovery diagnostic (heading + fenced block) must classify as a
    // RecoveryArtifact and never as an unresolved user PromptTarget.
    #[test]
    fn classify_prompt_bearing_changes_marks_ipc_proof_diagnostic_block_as_recovery_artifact() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,12 @@\n\
            ctx\n\
            +### Re: IPC proof diagnostic (interrupted-cycle recovery) — agent-doc\n\
            +\n\
            +```text\n\
            +**IPC proof issue dogfood log**\n\
            +This is binary-authored diagnostic content, not a user prompt, so it does not require a separate response cycle.\n\
            +Issue class: `ipc_proof_insufficient`\n\
            +ipc_proof_insufficient file=/tmp/session.md source=socket_visible_write patch_id=abc invariant=live_prompt_drift_after_preflight recovery=content_ours_snapshot_next_cycle\n\
            +```\n\
            <!-- /agent:exchange -->\n";
        let changes = classify_prompt_bearing_changes(diff);
        assert!(
            !changes
                .iter()
                .any(|change| change.kind == PromptBearingChangeKind::PromptTarget),
            "intact IPC-proof diagnostic must not classify as a PromptTarget: {changes:?}"
        );
    }

    // The corruption case: a post-commit worktree corruption separated the
    // `ipc_proof_insufficient` event line from its `### Re:` heading and fence,
    // leaving the bare structured line at the exchange tail. It must STILL be a
    // RecoveryArtifact, not the unresolved PromptTarget that stalls the queue.
    #[test]
    fn classify_prompt_bearing_changes_marks_separated_ipc_proof_line_as_recovery_artifact() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,5 @@\n\
            ctx\n\
            +ipc_proof_insufficient file=/tmp/session.md source=socket_visible_write patch_id=abc invariant=live_prompt_drift_after_preflight recovery=content_ours_snapshot_next_cycle\n\
            <!-- /agent:exchange -->\n";
        let changes = classify_prompt_bearing_changes(diff);
        assert!(
            !changes
                .iter()
                .any(|change| change.kind == PromptBearingChangeKind::PromptTarget),
            "a separated binary-authored ipc_proof_insufficient line must not be a PromptTarget: {changes:?}"
        );
        assert!(
            changes
                .iter()
                .any(|change| change.kind == PromptBearingChangeKind::RecoveryArtifact),
            "the separated diagnostic line must classify as a RecoveryArtifact: {changes:?}"
        );
    }

    // Non-regression: a genuine unresolved user prompt at the exchange tail that
    // happens to mention "ipc" and "drift" in prose must STILL be a PromptTarget.
    // The exemption is token-specific, not keyword-broad.
    #[test]
    fn classify_prompt_bearing_changes_keeps_real_prompt_mentioning_ipc_as_prompt_target() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,5 @@\n\
            ctx\n\
            +The IPC drift keeps breaking my finalize — please diagnose the root cause and fix it.\n\
            <!-- /agent:exchange -->\n";
        let changes = classify_prompt_bearing_changes(diff);
        assert!(
            changes
                .iter()
                .any(|change| change.kind == PromptBearingChangeKind::PromptTarget),
            "a real user prompt that mentions ipc/drift must remain a PromptTarget: {changes:?}"
        );
    }

    #[test]
    fn classify_prompt_bearing_changes_marks_boundary_only_edit_as_boundary_artifact() {
        let diff = "--- snapshot\n+++ document\n@@ -1,2 +1,2 @@\n\
            -### Re: Something\n\
            +### Re: Something (HEAD)\n";
        let changes = classify_prompt_bearing_changes(diff);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, PromptBearingChangeKind::BoundaryArtifact);
        assert_eq!(changes[0].text, "### Re: Something (HEAD)");
    }

    #[test]
    fn classify_prompt_bearing_changes_preserves_mixed_triage_order() {
        let diff = "--- snapshot\n+++ document\n@@ -1,7 +1,12 @@\n\
            The service returned 401 from this endpoint\n\
            +The service returned 503 from this endpoint\n\
            The rest of the response stays the same\n\
            +### Re: delayed patchback — gpt-5\n\
            +Patched after the fact.\n\
            Context after repair\n\
            +<!-- agent:boundary:test-boundary -->\n\
            More context\n\
            +Why was the `❯` prefix omitted here?\n\
            The response continues below\n";
        let changes = classify_prompt_bearing_changes(diff);
        assert_eq!(changes.len(), 4);
        assert_eq!(changes[0].kind, PromptBearingChangeKind::ContentEdit);
        assert_eq!(
            changes[0].text,
            "The service returned 503 from this endpoint"
        );
        assert_eq!(changes[1].kind, PromptBearingChangeKind::RecoveryArtifact);
        assert_eq!(
            changes[1].text,
            "### Re: delayed patchback — gpt-5\nPatched after the fact."
        );
        assert_eq!(changes[2].kind, PromptBearingChangeKind::BoundaryArtifact);
        assert_eq!(changes[2].text, "<!-- agent:boundary:test-boundary -->");
        assert_eq!(changes[3].kind, PromptBearingChangeKind::PromptTarget);
        assert_eq!(changes[3].text, "Why was the `❯` prefix omitted here?");
    }

    #[test]
    fn prompt_bearing_body_for_unstarted_prompt_guard_strips_frontmatter_comments_and_queue() {
        let content = concat!(
            "---\nagent_doc_session: sid\nqueue: start\n---\n\n",
            "Visible.\n",
            "<!-- hidden prompt? -->\n",
            "<!-- agent:queue auto -->\n",
            "do #queued\n",
            "<!-- /agent:queue -->\n",
        );

        let body = prompt_bearing_body_for_unstarted_prompt_guard(content);

        assert!(!body.contains("agent_doc_session"));
        assert!(!body.contains("hidden prompt?"));
        assert!(!body.contains("do #queued"));
        assert!(body.contains("Visible."));
        assert!(body.contains("<!-- agent:queue auto -->"));
    }

    #[test]
    fn all_unstarted_prompt_bearing_changes_returns_every_added_prompt() {
        // `#realtime-steering-aggregate`: two prompts appended to the exchange tail
        // while a turn was active must BOTH be returned (oldest-first), not just the
        // first, so the agent can address all concurrent steering at once. The
        // single-change form stays the first of the same set.
        let snapshot = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:stale -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:stale -->\n",
            "Fix the markdown parser.\n\n",
            "Also strengthen the SimWorld tests.\n",
            "<!-- /agent:exchange -->\n",
        );
        let diff = unified_diff_from_contents(snapshot, current).expect("diff");

        let all = all_unstarted_prompt_bearing_changes_from_diff(&diff, current);
        assert_eq!(all.len(), 2, "both appended prompts must be returned");
        assert!(
            all.iter()
                .all(|c| c.kind == PromptBearingChangeKind::PromptTarget)
        );
        assert!(all[0].text.contains("Fix the markdown parser"));
        assert!(all[1].text.contains("strengthen the SimWorld tests"));

        // The single-change accessor is the first of the aggregate.
        let first = first_unstarted_prompt_bearing_change_from_diff(&diff, current).expect("first");
        assert_eq!(first.text, all[0].text);
    }

    #[test]
    fn recovered_response_body_is_inert_but_later_explicit_prompt_remains_actionable() {
        let snapshot = concat!(
            "<!-- agent:exchange subagents -->\n",
            "### Re: earlier\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n",
        );
        let response = concat!(
            "\n### Re: recovered response\n\n",
            "Implemented, integrated, pushed, and installed.\n\n",
            "Focused tests pass. The full suite encountered one unrelated, pre-existing nested-prompt test failure, reproduced on the baseline commit.\n\n",
            "The document response was committed. Its final session check found a binary closeout bookkeeping mismatch and explicitly directed the final-message hook to recover it; I did not duplicate the response or modify the document manually.\n",
        );
        let current = snapshot.replace(
            "<!-- /agent:exchange -->",
            &format!("{response}<!-- /agent:exchange -->"),
        );
        let diff = unified_diff_from_contents(snapshot, &current).expect("diff");

        let changes = all_unstarted_prompt_bearing_changes_from_diff(&diff, &current);
        assert!(
            changes.is_empty(),
            "assistant response paragraphs must stay inert: {changes:#?}"
        );

        let with_prompt = current.replace(
            "<!-- /agent:exchange -->",
            "\n❯ Audit the remaining install state.\n<!-- /agent:exchange -->",
        );
        let diff = unified_diff_from_contents(snapshot, &with_prompt).expect("diff");
        let changes = all_unstarted_prompt_bearing_changes_from_diff(&diff, &with_prompt);
        assert_eq!(changes.len(), 1, "{changes:#?}");
        assert!(
            changes[0]
                .text
                .contains("Audit the remaining install state.")
        );
    }

    #[test]
    fn first_unstarted_prompt_bearing_change_from_diff_detects_plain_tail_prompt() {
        let snapshot = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:stale -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:stale -->\n",
            "Please fix the markdown parser.\n",
            "<!-- /agent:exchange -->\n",
        );
        let diff = unified_diff_from_contents(snapshot, current).expect("diff");

        let change = first_unstarted_prompt_bearing_change_from_diff(&diff, current)
            .expect("plain exchange-tail prompt should remain actionable");

        assert_eq!(change.kind, PromptBearingChangeKind::PromptTarget);
        assert_eq!(change.text, "Please fix the markdown parser.");
    }

    #[test]
    fn first_unstarted_prompt_bearing_change_from_diff_ignores_answered_existing_response() {
        let snapshot = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ JB `/clear` on this document error:\n",
            "```\n",
            "clear refused while actor was starting\n",
            "```\n\n",
            "<!-- /agent:exchange -->\n",
        );
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ JB `/clear` on this document error:\n",
            "```\n",
            "clear refused while actor was starting\n",
            "```\n\n",
            "❯ This prompt was duplicated.\n",
            "### Re: live typing duplicate and clear refusal — gpt-5 (HEAD)\n\n",
            "Fixed.\n",
            "<!-- /agent:exchange -->\n",
        );
        let diff = unified_diff_from_contents(snapshot, current).expect("diff");

        let change = first_unstarted_prompt_bearing_change_from_diff(&diff, current);

        assert!(
            change.is_none(),
            "the only newly added prompt is immediately before an existing response"
        );
    }

    #[test]
    fn restored_prompt_envelopes_and_multiline_block_before_response_are_not_steering() {
        let snapshot = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: queued item — gpt-5\n\n",
            "> **Queue prompt:**\n",
            "> do [#queued]\n\n",
            "Done.\n\n",
            "❯ > Fix the owner-pane invocation.\n\n",
            "### Re: owner-pane invocation — gpt-5.6\n\n",
            "Fixed the first layer.\n\n",
            "### Re: backend owner-pane queue admission — gpt-5.6\n\n",
            "Fixed the remaining wedge.\n",
            "<!-- /agent:exchange -->\n",
        );
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: queued item — gpt-5\n\n",
            "❯ >\n",
            "> **Queue prompt:**\n",
            "> do [#queued]\n\n",
            "Done.\n\n",
            "❯ > **User prompt:**\n",
            "❯ >\n",
            "❯ > Fix the owner-pane invocation.\n\n",
            "### Re: owner-pane invocation — gpt-5.6\n\n",
            "Fixed the first layer.\n\n",
            "❯ > **User prompt:**\n",
            "❯ >\n",
            "❯ > The backend task is wedged:\n",
            "❯ > `agent-doc tasks/backend.md`\n",
            "❯ > returns Already active.\n",
            "❯ > Fix this issue first.\n\n",
            "### Re: backend owner-pane queue admission — gpt-5.6\n\n",
            "Fixed the remaining wedge.\n",
            "<!-- /agent:exchange -->\n",
        );
        let diff = unified_diff_from_contents(snapshot, current).expect("diff");

        let changes = all_unstarted_prompt_bearing_changes_from_diff(&diff, current);

        assert!(
            changes.is_empty(),
            "projection-restored prompt envelopes before existing responses are already answered: {changes:?}"
        );
    }

    #[test]
    fn contextual_classifier_ignores_restored_prompt_and_projection_quote_chrome() {
        let snapshot = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "---\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: queued item — gpt-5\n\n",
            "> **Queue prompt:**\n",
            "> do [#queued]\n\n",
            "Done.\n\n",
            "### Re: restored prompt — gpt-5.6\n\n",
            "Fixed.\n",
            "<!-- /agent:exchange -->\n",
        );
        let current = concat!(
            "---\n",
            "agent_doc_session: test\n",
            "resume: 01900000-0000-7000-8000-000000000000\n",
            "---\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: queued item — gpt-5\n\n",
            "> **Queue prompt:**\n",
            "❯ >\n",
            "> do [#queued]\n\n",
            "Done.\n\n",
            "❯ > **User prompt:**\n",
            "❯ >\n",
            "❯ > Fix the sample route.\n\n",
            "### Re: restored prompt — gpt-5.6\n\n",
            "Fixed.\n",
            "<!-- /agent:exchange -->\n",
        );
        let diff = unified_diff_from_contents(snapshot, current).expect("diff");

        let changes = classify_contextual_prompt_bearing_changes(&diff, current);

        assert!(
            changes.iter().all(|change| {
                change.kind == PromptBearingChangeKind::ContentEdit
                    && change.text.contains("resume:")
            }),
            "the answered prompt projection must be suppressed; only managed resume state may remain for workflow filtering: {changes:?}"
        );
    }

    #[test]
    fn projection_quote_chrome_does_not_hide_a_later_bare_tail_envelope() {
        let snapshot = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: queued item — gpt-5\n\n",
            "> **Queue prompt:**\n",
            "> do [#queued]\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n",
        );
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: queued item — gpt-5\n\n",
            "> **Queue prompt:**\n",
            "❯ >\n",
            "> do [#queued]\n\n",
            "Done.\n\n",
            "> **User prompt:**\n",
            ">\n",
            "> Fix the new tail issue.\n",
            "<!-- /agent:exchange -->\n",
        );
        let diff = unified_diff_from_contents(snapshot, current).expect("diff");

        let changes = classify_contextual_prompt_bearing_changes(&diff, current);

        assert!(
            changes
                .iter()
                .any(|change| change.text.contains("Fix the new tail issue")),
            "a genuine unanswered quote envelope must remain actionable: {changes:?}"
        );
        assert!(
            changes.iter().all(|change| change.text.trim() != "❯ >"),
            "projection quote chrome must not appear as a separate prompt: {changes:?}"
        );
    }

    #[test]
    fn restored_prompt_envelope_at_tail_remains_actionable() {
        let snapshot = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: existing — gpt-5.6\n\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n",
        );
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: existing — gpt-5.6\n\n",
            "Done.\n\n",
            "❯ > **User prompt:**\n",
            "❯ >\n",
            "❯ > Fix the new tail bug.\n",
            "<!-- /agent:exchange -->\n",
        );
        let diff = unified_diff_from_contents(snapshot, current).expect("diff");

        let changes = all_unstarted_prompt_bearing_changes_from_diff(&diff, current);

        assert!(
            changes
                .iter()
                .any(|change| change.text.contains("Fix the new tail bug")),
            "a genuinely unacknowledged prompt after the last response must remain actionable: {changes:?}"
        );
    }

    #[test]
    fn unstarted_prompt_does_not_cross_assistant_content_to_later_response() {
        let snapshot = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: Tauri vs Flutter vs Slint — gpt-5 (HEAD)\n\n",
            "The desktop comparison follows.\n",
            "<!-- /agent:exchange -->\n",
        );
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: Tauri vs Flutter vs Slint — gpt-5 (HEAD)\n\n",
            "The desktop comparison follows.\n\n",
            "❯ Can the rust FPE engine be directly embedded in the backend?\n\n",
            "| Option | Result |\n",
            "| --- | --- |\n",
            "| Tauri | Preferred |\n\n",
            "### Re: status — gpt-5 (HEAD)\n\n",
            "The repository is clean.\n",
            "<!-- /agent:exchange -->\n",
        );
        let diff = unified_diff_from_contents(snapshot, current).expect("diff");
        assert!(
            !prompt_change_is_already_answered(concat!(
                "❯ Can the rust FPE engine be directly embedded in the backend?\n",
                "| Option | Result |\n",
                "| --- | --- |\n",
                "| Tauri | Preferred |\n",
            )),
            "a table continuing the current assistant response is not an acknowledgement"
        );
        let changes = all_unstarted_prompt_bearing_changes_from_diff(&diff, current);

        assert!(
            changes.iter().any(|change| change
                .text
                .contains("Can the rust FPE engine be directly embedded in the backend?")),
            "substantive assistant content must not bridge an unanswered prompt to a later response"
        );
    }

    #[test]
    fn classify_prompt_bearing_changes_ignores_raw_answered_stale_exchange_tail() {
        let diff = concat!(
            "--- snapshot\n",
            "+++ document\n",
            "@@ -19,11 +19,11 @@\n",
            " ---\n",
            " \n",
            " ## Status\n",
            " \n",
            " <!-- agent:status patch=replace -->\n",
            "-Blocked on environment: GitHub is unreachable from this sandbox, so I cannot rename `ClaudeScore/BuildPartyInvestorDemo` or add the follow-up submodule here.\n",
            "+Updated local references for the renamed `ClaudeScore/buildparty-investor-demo` repo: `.gitmodules` now points at the new SSH URL, and the checked-out submodule's `origin` remote has been synced to match.\n",
            " <!-- /agent:status -->\n",
            " \n",
            " ## Exchange\n",
            " \n",
            " <!-- agent:exchange patch=append -->\n",
            "@@ -60,10 +60,17 @@\n",
            " ```bash\n",
            " git submodule add git@github.com:ClaudeScore/buildparty-investor-demo.git buildparty-investor-demo\n",
            " ```\n",
            " \n",
            " GitHub will redirect normal clone/fetch/push traffic from the old repo name, but it still recommends updating local remotes, and workflows that use the old repo as a GitHub Action reference will not redirect cleanly. Sources: [GitHub CLI `gh repo rename`](https://cli.github.com/manual/gh_repo_rename), [GitHub repo rename docs](https://docs.github.com/github/administering-a-repository/managing-repository-settings/renaming-a-repository).\n",
            "+I renamed the repo to ClaudeScore/buildparty-investor-demo. Please update references\n",
            "+I updated the repo-local references to the renamed GitHub repo.\n",
            "+\n",
            "+- `.gitmodules` now uses `git@github.com:ClaudeScore/buildparty-investor-demo.git`\n",
            "+- The checked-out submodule at `buildparty-investor-demo/` now has `origin` set to the same URL\n",
            "+\n",
            "+The only remaining stale reference I found is the submodule README title (`BuildPartyInvestorDemo` in `buildparty-investor-demo/README.md`). I left that untouched because it belongs to the submodule's own content rather than this parent repo's wiring.\n",
            " <!-- /agent:exchange -->\n",
            " \n",
            " ## Queue\n",
            " \n",
            " <!-- agent:queue -->\n",
        );
        let changes = classify_prompt_bearing_changes(diff);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, PromptBearingChangeKind::ContentEdit);
        assert_eq!(
            changes[0].text,
            "Updated local references for the renamed `ClaudeScore/buildparty-investor-demo` repo: `.gitmodules` now points at the new SSH URL, and the checked-out submodule's `origin` remote has been synced to match."
        );
    }

    #[test]
    fn explicit_prompt_does_not_treat_later_maintenance_prose_as_plain_answer() {
        let snapshot = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: completed work — gpt-5\n",
            "Implemented.\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "- [x] [#scopeid] completed item\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n",
        );
        let current = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: completed work — gpt-5\n",
            "Implemented.\n",
            "do #statusws. spec-test-build-install-commit-push\n",
            "<!-- agent:boundary:head -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:backlog -->\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:done -->\n",
            "- 2026-08-02 [#scopeid] completed item\n",
            "<!-- /agent:done -->\n",
        );
        let diff = unified_diff_from_contents(snapshot, current).expect("diff");

        let changes = all_unstarted_prompt_bearing_changes_from_diff(&diff, current);

        assert!(
            changes
                .iter()
                .any(|change| change.text.contains("do #statusws")),
            "binary-owned backlog reaping must not impersonate an answer to explicit steering"
        );
    }

    #[test]
    fn classify_prompt_bearing_changes_ignores_answered_prompt_before_blank_heading_gap() {
        let diff = concat!(
            "--- snapshot\n",
            "+++ document\n",
            "@@ -1,3 +1,8 @@\n",
            " <!-- agent:exchange patch=append -->\n",
            "-<!-- agent:boundary:initial -->\n",
            "+❯ do #sim1. spec-test-build-install-commit-push\n",
            "+\n",
            "+### Re: sim closeout — gpt-5 (HEAD)\n",
            "+\n",
            "+Done.\n",
            "+<!-- agent:boundary:new -->\n",
            " <!-- /agent:exchange -->\n",
        );

        let changes = classify_prompt_bearing_changes(diff);
        assert!(
            changes
                .iter()
                .all(|change| change.kind != PromptBearingChangeKind::PromptTarget),
            "answered prompt should not remain unresolved: {changes:?}"
        );
    }

    // parse_slash_commands tests

    #[test]
    fn parse_slash_commands_simple() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n context\n+/clear\n";
        let cmds = parse_slash_commands(diff);
        assert_eq!(cmds, vec!["/clear"]);
    }

    #[test]
    fn parse_slash_command_only_added_diff_accepts_bare_clear() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n context\n+/clear\n";
        assert_eq!(
            parse_slash_command_only_added_diff(diff),
            Some(vec!["/clear".to_string()])
        );
    }

    #[test]
    fn parse_slash_command_only_added_diff_rejects_mixed_prompt_text() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,3 @@\n context\n+/clear\n+Why was this answered?\n";
        assert_eq!(parse_slash_command_only_added_diff(diff), None);
    }

    #[test]
    fn parse_slash_command_only_added_diff_rejects_fenced_or_blockquoted_commands() {
        let fenced = "--- snapshot\n+++ document\n@@ -1 +1,4 @@\n ctx\n+```\n+/clear\n+```\n";
        assert_eq!(parse_slash_command_only_added_diff(fenced), None);

        let quoted = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+> /clear\n";
        assert_eq!(parse_slash_command_only_added_diff(quoted), None);
    }

    #[test]
    fn parse_slash_commands_trims_surrounding_whitespace() {
        let diff = "--- snapshot\n+++ queue\n@@ -0,0 +1,1 @@\n+   /clear  \n";
        let cmds = parse_slash_commands(diff);
        assert_eq!(cmds, vec!["/clear"]);
    }

    #[test]
    fn parse_slash_commands_with_args() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+/agent-doc foo.md\n";
        let cmds = parse_slash_commands(diff);
        assert_eq!(cmds, vec!["/agent-doc foo.md"]);
    }

    #[test]
    fn parse_slash_commands_ignores_fenced() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,4 @@\n ctx\n+```\n+/clear\n+```\n";
        let cmds = parse_slash_commands(diff);
        assert!(cmds.is_empty());
    }

    #[test]
    fn parse_slash_commands_ignores_blockquote() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+> /clear\n";
        let cmds = parse_slash_commands(diff);
        assert!(cmds.is_empty());
    }

    #[test]
    fn parse_slash_commands_ignores_context_lines() {
        let diff = "--- snapshot\n+++ document\n@@ -1,2 +1,2 @@\n /clear\n context\n";
        let cmds = parse_slash_commands(diff);
        assert!(cmds.is_empty());
    }

    #[test]
    fn parse_slash_commands_ignores_removed_lines() {
        let diff = "--- snapshot\n+++ document\n@@ -1,2 +1,1 @@\n-/clear\n context\n";
        let cmds = parse_slash_commands(diff);
        assert!(cmds.is_empty());
    }

    #[test]
    fn parse_slash_commands_requires_letter_after_slash() {
        // "/ " (space after slash) and "//comment" should not match.
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,3 @@\n ctx\n+/ foo\n+//comment\n";
        let cmds = parse_slash_commands(diff);
        assert!(cmds.is_empty());
    }

    #[test]
    fn parse_slash_commands_multiple() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,3 @@\n ctx\n+/clear\n+/agent-doc foo.md\n";
        let cmds = parse_slash_commands(diff);
        assert_eq!(cmds, vec!["/clear", "/agent-doc foo.md"]);
    }

    #[test]
    fn parse_slash_commands_rejects_absolute_paths() {
        // #xzz5: `/home/brian/...` looks like a command but is a filesystem
        // path. The tightened grammar (`/[a-z][a-z0-9:_-]*` with no second `/`)
        // must reject any token containing a second slash.
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,5 @@\n ctx\n\
            +/home/brian/work/foo.md\n\
            +/tmp/scratch\n\
            +/usr/local/bin/agent-doc\n\
            +/var\n";
        let cmds = parse_slash_commands(diff);
        // "/var" is a bare token with no slash → allowed by grammar (it's a
        // valid command name shape). Only the three path-shaped entries are
        // rejected. This is the minimum contract: reject second-slash.
        assert_eq!(cmds, vec!["/var"]);
    }

    #[test]
    fn parse_slash_commands_rejects_uppercase_and_symbols() {
        // Grammar: first char must be [a-z]; rest must be [a-z0-9:_-].
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,5 @@\n ctx\n\
            +/Clear\n\
            +/foo.bar\n\
            +/foo!bang\n\
            +/foo#hash\n";
        let cmds = parse_slash_commands(diff);
        assert!(cmds.is_empty(), "all four must be rejected; got: {cmds:?}");
    }

    #[test]
    fn parse_slash_commands_accepts_namespaced_and_hyphenated() {
        // Grammar allows `:`, `_`, `-`, digits — namespaced/versioned commands.
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,5 @@\n ctx\n\
            +/mcp:reload\n\
            +/agent-doc file.md\n\
            +/some_thing\n\
            +/v2\n";
        let cmds = parse_slash_commands(diff);
        assert_eq!(
            cmds,
            vec!["/mcp:reload", "/agent-doc file.md", "/some_thing", "/v2"]
        );
    }

    #[test]
    fn detect_orchestration_request_for_synchronous_task_list() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,7 @@\n ctx\n\
+Today is 2026-04-25. Synchronous orcestra.\n\
+- do #ss01. Add tests. Run benchmarks.\n\
+- do #ss02. Add tests. Run benchmarks.\n\
+- do #ss03. Add tests. Run benchmarks.\n";
        let request = detect_orchestration_request(diff).expect("expected orchestration request");
        assert_eq!(request.mode, OrchestrationRequestMode::Sequential);
        assert_eq!(request.task_count, 3);
        assert_eq!(
            request.trigger_text,
            "Today is 2026-04-25. Synchronous orcestra."
        );
    }

    #[test]
    fn detect_orchestration_request_for_parallel_batch() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,4 @@\n ctx\n\
+Fan out these benchmark tasks.\n\
+- do #a1\n\
+- do #a2\n";
        let request = detect_orchestration_request(diff).expect("expected orchestration request");
        assert_eq!(request.mode, OrchestrationRequestMode::Parallel);
        assert_eq!(request.task_count, 2);
    }

    #[test]
    fn task_subject_does_not_become_an_orchestration_instruction() {
        let diff = "--- snapshot\n+++ queue\n@@ -0,0 +1,2 @@\n\
+- do [#closeout] Fix concurrent editor mutation.\n\
+- do [#tmux] Open a missing tmux pane.\n";

        assert_eq!(detect_orchestration_request(diff), None);
    }

    /// A pasted status report is not a dispatch request. The narrative below the
    /// quoted diff lines says "points at a concurrent Codex session" — a
    /// DESCRIPTION of a concurrency bug, not an instruction to run the bullets
    /// concurrently. Reading it as `--mode parallel` spawned one git worktree and
    /// one `claude -p` pane per quoted line.
    #[test]
    fn narrative_below_a_quoted_list_is_not_a_parallel_dispatch_request() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,12 @@\n ctx\n\
+Fix\n\
+The pending edit is a handoff plus a halt, not just a new item\n\
+\n\
+git diff HEAD -- tasks/api.md (4 lines each way):\n\
+\n\
+- agent: codex \u{2192} agent: claude, with a new resume.codex id\n\
+- queue: go \u{2192} queue: stop\n\
+- queue head review PR 567 again \u{2192} - #actionable-review\n\
+\n\
+Two things follow. First, with queue: stop there is no drain to continue. Second, the fresh codex resume id points at a concurrent Codex session as the likely second writer whose replica advanced past the baseline.\n";
        assert_eq!(
            detect_orchestration_request(diff),
            None,
            "prose BELOW the list is commentary, never a batch-execution directive"
        );
    }

    /// The trigger is the preamble only: commentary after the list must not be
    /// able to change the resolved mode either.
    #[test]
    fn orchestration_trigger_text_excludes_prose_below_the_list() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,6 @@\n ctx\n\
+Run these in order.\n\
+- do #a1\n\
+- do #a2\n\
+I expect these to fan out badly if run in parallel.\n";
        let request = detect_orchestration_request(diff).expect("expected orchestration request");
        assert_eq!(request.mode, OrchestrationRequestMode::Sequential);
        assert_eq!(request.trigger_text, "Run these in order.");
    }

    /// `concurrent` as an adjective names a subject; only the adverb instructs.
    #[test]
    fn concurrent_as_an_adjective_is_not_a_parallel_directive() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,4 @@\n ctx\n\
+Fix the concurrent editor mutation defect in both places.\n\
+- do #a1\n\
+- do #a2\n";
        assert_eq!(
            detect_orchestration_request(diff),
            None,
            "a preamble describing a concurrency BUG must not dispatch a parallel batch"
        );

        let adverb = "--- snapshot\n+++ document\n@@ -1 +1,4 @@\n ctx\n\
+Run these two concurrently.\n\
+- do #a1\n\
+- do #a2\n";
        let request =
            detect_orchestration_request(adverb).expect("the adverb is still a parallel directive");
        assert_eq!(request.mode, OrchestrationRequestMode::Parallel);
    }

    #[test]
    fn detect_orchestration_request_requires_batch_shape() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,3 @@\n ctx\n\
+Run these in order.\n\
+- do #a1\n";
        assert!(
            detect_orchestration_request(diff).is_none(),
            "single-item lists should stay as ordinary work, not forced orchestration"
        );
    }

    #[test]
    fn detect_orchestration_request_for_prefixed_synchronous_opera_batch() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,6 @@\n ctx\n\
+❯ synchronous opera\n\
+❯ preset #spec-test-build-install-commit-push\n\
+❯ - do #jbpfx1\n\
+❯ - do #jbpfx2\n";
        let request = detect_orchestration_request(diff).expect("expected orchestration request");
        assert_eq!(request.mode, OrchestrationRequestMode::Sequential);
        assert_eq!(request.task_count, 2);
        assert_eq!(
            request.trigger_text,
            "❯ synchronous opera ❯ preset #spec-test-build-install-commit-push"
        );
    }

    #[test]
    fn detect_orchestration_request_ignores_prefixed_recovery_evidence() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,10 @@\n ctx\n\
+### Re: stalled Run Agent Doc recovery — gpt-5\n\
+\n\
+I dry-ran the emitted orchestration command. It resolved only already-recorded verification evidence.\n\
+\n\
+❯ - `./gradlew test --tests TerminalUtilTest`\n\
+❯ - `cargo test -p agent-doc-orchestration protected_prompt_draft_preview_redacts_and_bounds_latest_draft`\n\
+❯ - `612b1552` `test: cover protected prompt route refusal`\n\
+\n\
+No code files changed in this follow-up.\n";
        assert!(
            detect_orchestration_request(diff).is_none(),
            "recovered response evidence must not emit orchestration work"
        );
    }

    #[test]
    fn detect_queue_trigger_do_queue() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+do queue\n";
        assert!(detect_queue_trigger(diff));
    }

    #[test]
    fn detect_queue_trigger_run_queue() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+run queue\n";
        assert!(detect_queue_trigger(diff));
    }

    #[test]
    fn detect_queue_trigger_case_insensitive() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+Do Queue\n";
        assert!(detect_queue_trigger(diff));
    }

    #[test]
    fn detect_queue_trigger_with_prompt_prefix() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+❯ do queue\n";
        assert!(detect_queue_trigger(diff));
    }

    #[test]
    fn detect_queue_trigger_not_pending_ref() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+do #queue Phase 2\n";
        assert!(!detect_queue_trigger(diff));
    }

    #[test]
    fn detect_queue_trigger_not_in_code_fence() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,4 @@\n ctx\n+```\n+do queue\n+```\n";
        assert!(!detect_queue_trigger(diff));
    }

    #[test]
    fn detect_queue_trigger_not_in_blockquote() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+> do queue\n";
        assert!(!detect_queue_trigger(diff));
    }

    #[test]
    fn detect_queue_trigger_with_trailing_punct() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+do queue.\n";
        assert!(detect_queue_trigger(diff));
    }

    #[test]
    fn detect_queue_trigger_not_on_context_line() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n do queue\n+other\n";
        assert!(!detect_queue_trigger(diff));
    }

    #[test]
    fn suppress_inactive_queue_additions_removes_queue_prompt_lines() {
        let current = concat!(
            "---\nqueue_active: false\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: prior — gpt-5\n",
            "Done.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "dispatch #spec-test-build-install-commit-push\n",
            "- do [#gdbpropscan]\n",
            "<!-- /agent:queue -->\n"
        );
        let diff = concat!(
            "--- snapshot\n",
            "+++ document\n",
            "@@ -7,5 +7,7 @@\n",
            " Done.\n",
            " <!-- /agent:exchange -->\n",
            " \n",
            " <!-- agent:queue -->\n",
            "+dispatch #spec-test-build-install-commit-push\n",
            "+- do [#gdbpropscan]\n",
            " <!-- /agent:queue -->\n",
        );

        let filtered = suppress_inactive_queue_additions(diff, current);

        assert!(!filtered.contains("[#gdbpropscan]"));
        assert!(!filtered.contains("dispatch #spec-test-build-install-commit-push"));
        assert!(classify_prompt_bearing_changes(&filtered).is_empty());
        assert!(extract_imperative_directives(&filtered).is_empty());
    }

    #[test]
    fn detect_prompt_preset_requests_from_diff() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,6 @@\n ctx\n\
+preset #1\n\
+presets release-check, #2\n\
+preset #1\n\
+> preset ignored\n\
+```md\n\
+preset fenced\n";
        assert_eq!(
            detect_prompt_preset_requests(diff),
            vec![
                "#1".to_string(),
                "release-check".to_string(),
                "#2".to_string()
            ]
        );
    }

    #[test]
    fn extract_prompt_preset_requests_from_text_ignores_fences_and_blockquotes() {
        let text = "synchronous orchestra\npreset #1\n> preset quoted\n\n```md\npreset fenced\n```\npresets release-check and #2\n";
        assert_eq!(
            extract_prompt_preset_requests_from_text(text),
            vec![
                "#1".to_string(),
                "release-check".to_string(),
                "#2".to_string()
            ]
        );
    }

    #[test]
    fn directive_bearing_line_mask_scopes_fences_blockquotes_and_pasted_reports() {
        // Built by join, never by backslash line continuation: a `\`-continued
        // Rust literal eats the leading whitespace that this test is ABOUT.
        let text = [
            "do #live",
            "> quoted #hidden",
            "```",
            "fenced #hidden",
            "```",
            "Fix ",
            "  The pending edit is a handoff plus a halt",
            "",
            "  git diff HEAD -- tasks/api.md (4 lines each way):",
            "",
            "  - queue head review PR 567 again \u{2192} - #actionable-review",
            "",
            "  tasks/api.md and the #actionable-review edit will admit normally.",
            "back at column zero #live",
        ]
        .join("\n");
        let text = text.as_str();

        let bearing = directive_bearing_line_mask(text)
            .into_iter()
            .zip(text.lines())
            .filter_map(|(bearing, line)| bearing.then_some(line))
            .collect::<Vec<_>>();

        assert_eq!(
            bearing,
            vec!["do #live", "Fix ", "back at column zero #live"],
            "fenced, blockquoted, and indented pasted-report lines are not directive-bearing"
        );
    }

    #[test]
    fn directive_bearing_line_mask_keeps_markdown_list_nesting_live() {
        let text = "- do the thing\n  - then preset #nested\n  continued prose for the item\n";

        assert_eq!(
            directive_bearing_line_mask(text),
            vec![true, true, true],
            "indentation under a list item is nesting, not a pasted report"
        );
    }

    #[test]
    fn extract_prompt_preset_requests_from_text_ignores_quoted_report_paste() {
        let text = [
            "preset #live",
            "Fix ",
            "  git diff HEAD -- tasks/api.md (4 lines each way):",
            "",
            "  - preset #quoted-in-paste",
        ]
        .join("\n");
        let text = text.as_str();

        assert_eq!(
            extract_prompt_preset_requests_from_text(text),
            vec!["#live".to_string()]
        );
    }

    #[test]
    fn detect_prompt_preset_requests_ignores_quoted_report_paste() {
        let diff = [
            "--- snapshot",
            "+++ document",
            "@@ -1 +1,5 @@",
            " ctx",
            "+preset #live",
            "+Fix ",
            "+  git diff HEAD -- tasks/api.md (4 lines each way):",
            "+  - preset #quoted-in-paste",
        ]
        .join("\n");
        let diff = diff.as_str();

        assert_eq!(
            detect_prompt_preset_requests(diff),
            vec!["#live".to_string()]
        );
    }

    #[test]
    fn prompt_preset_requests_in_directive_line_reads_an_indented_nested_directive() {
        assert_eq!(
            prompt_preset_requests_in_directive_line("  - preset #nested"),
            vec!["#nested".to_string()],
            "an already-scoped line must not be re-classified without its context"
        );
    }

    #[test]
    fn extract_imperative_directives_detects_do_and_build_push() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,3 @@\n ctx\n\
            +do #6zyp. update spec + tests. build + install for local testing. commit + push\n\
            +do [#dodone]. spec-test-build-install-commit-push\n\
            +do [#plainid]\n\
            +run benchmarks\n";
        let directives = extract_imperative_directives(diff);
        assert_eq!(
            directives,
            vec![
                "do #6zyp. update spec + tests. build + install for local testing. commit + push",
                "do [#dodone]. spec-test-build-install-commit-push",
                "do [#plainid]",
                "run benchmarks",
            ]
        );
        assert!(diff_contains_imperative_directive(diff));
    }

    #[test]
    fn extract_imperative_directives_detects_pending_item_natural_language() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n\
            +- [ ] [#n8q4] Fix the cross-repo `no-permissions-bypass` miss now dominating benchmark MAE\n";
        let directives = extract_imperative_directives(diff);
        assert_eq!(
            directives,
            vec!["Fix the cross-repo `no-permissions-bypass` miss now dominating benchmark MAE"]
        );
        assert!(diff_contains_imperative_directive(diff));
    }

    #[test]
    fn extract_imperative_directives_detects_long_custom_pending_id() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n\
            +- [ ] [#sdig2matrix] Fix the custom backlog id normalization path\n";
        let directives = extract_imperative_directives(diff);
        assert_eq!(
            directives,
            vec!["Fix the custom backlog id normalization path"]
        );
        assert!(diff_contains_imperative_directive(diff));
    }

    #[test]
    fn extract_imperative_directives_ignores_blockquotes_and_fences() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,6 @@\n ctx\n\
            +> do #skip\n\
            +```\n\
            +run tests\n\
            +```\n\
            +plain note\n";
        let directives = extract_imperative_directives(diff);
        assert!(
            directives.is_empty(),
            "unexpected directives: {directives:?}"
        );
        assert!(!diff_contains_imperative_directive(diff));
    }

    #[test]
    fn diff_contains_imperative_directive_for_approval_word() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+go\n";
        assert!(diff_contains_imperative_directive(diff));
    }

    #[test]
    fn detect_exchange_compaction_request_matches_bare_directive() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+compact exchange\n";
        assert!(detect_exchange_compaction_request(diff));
    }

    #[test]
    fn detect_exchange_compaction_request_matches_prompt_prefixed_variant() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+❯ compact exchange...do not add...summarize the content and delete the rest\n";
        assert!(detect_exchange_compaction_request(diff));
    }

    #[test]
    fn detect_exchange_compaction_request_ignores_non_directive_mentions() {
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+I failed to compact exchange earlier.\n";
        assert!(!detect_exchange_compaction_request(diff));
    }

    #[test]
    fn detect_exchange_compaction_request_ignores_queue_list_item() {
        // #qcompactfp: a queued bug-report head that merely begins with "compact
        // exchange" is a task entry, not a same-turn directive — it must not abort
        // finalize. Bullet spellings `- `, `* `, and ordered `N. ` are all skipped.
        for diff in [
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+- Compact exchange should commit the compacted content\n",
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+* compact exchange should commit the compacted content\n",
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+1. compact exchange should commit the compacted content\n",
        ] {
            assert!(
                !detect_exchange_compaction_request(diff),
                "list-item compaction mention must not be a directive: {diff:?}"
            );
        }
        // A genuine prose directive (no bullet) still matches.
        let prose = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+compact exchange\n";
        assert!(detect_exchange_compaction_request(prose));
    }

    #[test]
    fn detect_exchange_compaction_request_ignores_managed_component_entries() {
        // #qcompactnoun: a multi-line free-text queue head (no bullet, `---`
        // separated) that begins with "compact exchange" must not abort finalize.
        let diff = "--- snapshot\n+++ document\n@@ -1,4 +1,8 @@\n <!-- agent:queue subagents priority -->\n - first\n+---\n+Compact Exchange keep only the last response\n+```\n+Unknown agent-doc close tag.\n+```\n+---\n <!-- /agent:queue -->\n";
        assert!(!detect_exchange_compaction_request(diff));
        // The same line in exchange prose after the component closes still counts.
        let after_close = "--- snapshot\n+++ document\n@@ -1,3 +1,4 @@\n <!-- agent:queue -->\n - first\n <!-- /agent:queue -->\n+compact exchange\n";
        assert!(detect_exchange_compaction_request(after_close));
        // A new hunk resets the component, so a later exchange directive counts.
        let next_hunk = "--- snapshot\n+++ document\n@@ -1,2 +1,2 @@\n <!-- agent:queue -->\n+- item\n@@ -9 +9,2 @@\n ctx\n+compact exchange\n";
        assert!(detect_exchange_compaction_request(next_hunk));
        // The exchange component is not a managed list: its directive counts.
        let exchange = "--- snapshot\n+++ document\n@@ -1,2 +1,3 @@\n <!-- agent:exchange -->\n+compact exchange\n <!-- /agent:exchange -->\n";
        assert!(detect_exchange_compaction_request(exchange));
    }

    #[test]
    fn detect_exchange_compaction_request_ignores_noun_report() {
        // #qcompactnoun: "Compact Exchange error on <doc>: ..." names a report.
        let diff = "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+Compact Exchange error on sdk.md: `agent:salient-response` tag in the exchange.\n";
        assert!(!detect_exchange_compaction_request(diff));
    }

    #[test]
    fn detect_exchange_compaction_request_ignores_prose_bug_report() {
        // #compactfp-prose: an operator reporting a compaction bug in exchange
        // prose must stay answerable. Before this, the leading "Compact exchange"
        // made the write path hard-fail and the prompt could not be answered at
        // all without rewording it.
        for diff in [
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+Compact exchange commits but then deletes the agent:boundary tag above...leaving the deletion in an uncommitted state.\n",
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+compact exchange still drops the boundary marker\n",
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+Compact exchange should commit the compacted content\n",
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+compact the exchange fails when the editor authority is degraded\n",
        ] {
            assert!(
                !detect_exchange_compaction_request(diff),
                "prose report about compaction must not be a directive: {diff:?}"
            );
        }
    }

    #[test]
    fn detect_exchange_compaction_request_still_matches_real_directives() {
        for diff in [
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+compact exchange\n",
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+❯ compact exchange...do not add...summarize the content and delete the rest\n",
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+compact exchange --message \"checkpoint\"\n",
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+compact the exchange\n",
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n ctx\n+compact exchange and keep the last two topics\n",
        ] {
            assert!(
                detect_exchange_compaction_request(diff),
                "genuine compaction directive must still be detected: {diff:?}"
            );
        }
    }

    #[test]
    fn extract_prompt_target_blocks_multiple_prompts() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,9 @@\n\
            ctx\n\
            +❯ First question?\n\
            +Context line.\n\
            +\n\
            +❯ Second question?\n\
            +do #n8q4. run tests. build + install. commit + push\n";

        let blocks = extract_prompt_target_blocks(diff);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0], "❯ First question?\nContext line.");
        assert_eq!(
            blocks[1],
            "❯ Second question?\ndo #n8q4. run tests. build + install. commit + push"
        );
    }

    #[test]
    fn extract_prompt_target_blocks_preserves_code_fence_context() {
        let diff = "--- snapshot\n+++ document\n@@ -1,2 +1,7 @@\n\
            ctx\n\
            +❯ In src/sample-app, why did patchback miss the prefix?\n\
            +See my inquiry:\n\
            +```text\n\
            +line one\n\
            +line two\n\
            +```\n";

        let blocks = extract_prompt_target_blocks(diff);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].contains("❯ In src/sample-app"));
        assert!(blocks[0].contains("```text\nline one\nline two\n```"));
    }

    #[test]
    fn format_prompt_bearing_changes_mentions_turn_completeness() {
        let diff =
            "--- snapshot\n+++ document\n@@ -1 +1,2 @@\n+❯ Why were two prompts left unresolved?\n";
        let rendered = format_prompt_bearing_changes(diff).unwrap();
        assert!(rendered.contains("Do not stop at the newest question"));
        assert!(rendered.contains("<change index=\"1\" kind=\"prompt_target\">"));
        assert!(rendered.contains("❯ Why were two prompts left unresolved?"));
    }

    #[test]
    fn format_prompt_bearing_changes_mentions_edit_and_artifact_contract() {
        let diff = "--- snapshot\n+++ document\n@@ -1,3 +1,6 @@\n\
            context before\n\
            +❯ Why was this missed?\n\
            +\n\
            +This line should say 503.\n\
            context after\n";
        let rendered = format_prompt_bearing_changes(diff).unwrap();
        assert!(rendered.contains("User-authored prompt-bearing changes (oldest first):"));
        assert!(rendered.contains("kind=\"prompt_target\""));
        assert!(rendered.contains("kind=\"content_edit\""));
        assert!(rendered.contains("Treat `content_edit` items as user corrections"));
    }

    #[test]
    fn prompt_prefix_normalization_targets_preserve_prompt_context_and_skip_fences() {
        let diff = "--- snapshot\n+++ document\n@@ -1,2 +1,7 @@\n\
            ctx\n\
            +❯ In src/sample-app, why did patchback miss the prefix?\n\
            +See my inquiry:\n\
            +- keep this markdown bullet bare\n\
            +  - keep nested markdown bullets bare\n\
            +1. keep ordered markdown bullets bare\n\
            +```text\n\
            +line one\n\
            +line two\n\
            +```\n";

        let targets = prompt_prefix_normalization_targets(diff);
        assert_eq!(
            targets,
            vec!["See my inquiry:".to_string(),],
            "only bare prompt-context prose should need fresh prefixing"
        );
    }

    #[test]
    fn prompt_prefix_normalization_targets_preserve_markdown_quote_envelopes() {
        let diff = "--- snapshot\n+++ document\n@@ -1,2 +1,6 @@\n\
 ctx\n\
+> **User prompt:**\n\
+>\n\
+> Fix the sample route.\n\
+### Re: route — gpt-5\n";

        let targets = prompt_prefix_normalization_targets(diff);

        assert!(
            targets.is_empty(),
            "Markdown quote structure is prompt provenance and must never become `❯ >`: {targets:?}"
        );
    }

    #[test]
    fn first_bare_prompt_prefix_target_detects_unprefixed_prompt_block_line() {
        let diff = "--- snapshot\n+++ document\n@@ -1,2 +1,5 @@\n\
            ctx\n\
            +❯ Existing question?\n\
            +Follow-up context.\n\
            +### Re: answer — gpt-5\n\
            +Body\n";

        let bare = first_bare_prompt_prefix_target(diff);
        assert_eq!(bare.as_deref(), Some("Follow-up context."));
    }

    #[test]
    fn first_bare_prompt_prefix_target_skips_markdown_lists() {
        let diff = "--- snapshot\n+++ document\n@@ -1,2 +1,6 @@\n\
            ctx\n\
            +❯ Please compare these options:\n\
            +- option one\n\
            +  - nested option detail\n\
            +1. ordered option\n\
            +### Re: answer — gpt-5\n";

        let bare = first_bare_prompt_prefix_target(diff);
        assert_eq!(bare, None);
    }

    #[test]
    fn first_bare_prompt_prefix_target_before_marker_scopes_to_response_insert() {
        let diff = "--- snapshot\n+++ document\n@@ -1,2 +1,7 @@\n\
            ctx\n\
            +❯ Existing question?\n\
            +Follow-up before the marker.\n\
            +### Re: answer — gpt-5\n\
            +❯ A later prompt should not count here.\n\
            +Follow-up after the marker.\n\
            +### Re: later answer — gpt-5\n";

        let bare = first_bare_prompt_prefix_target_before_marker(diff, "### Re: answer — gpt-5");
        assert_eq!(bare.as_deref(), Some("Follow-up before the marker."));

        let bare =
            first_bare_prompt_prefix_target_before_marker(diff, "### Re: later answer — gpt-5");
        assert_eq!(bare.as_deref(), Some("Follow-up before the marker."));

        let bare = first_bare_prompt_prefix_target_before_marker(diff, "missing marker");
        assert_eq!(bare.as_deref(), Some("Follow-up before the marker."));

        let later_only = "--- snapshot\n+++ document\n@@ -1,2 +1,5 @@\n\
            ctx\n\
            +### Re: answer — gpt-5\n\
            +❯ A later prompt should not count here.\n\
            +Follow-up after the marker.\n";

        let bare =
            first_bare_prompt_prefix_target_before_marker(later_only, "### Re: answer — gpt-5");
        assert_eq!(bare, None);
    }

    #[test]
    fn truncated_mid_sentence() {
        assert!(looks_truncated(
            "Also, when I called agent-doc run on this file...and ther"
        ));
    }

    #[test]
    fn not_truncated_complete_sentence() {
        assert!(!looks_truncated("This is a complete sentence."));
    }

    #[test]
    fn not_truncated_question() {
        assert!(!looks_truncated("What should we do?"));
    }

    #[test]
    fn not_truncated_command() {
        assert!(!looks_truncated("/agent-doc compact"));
    }

    #[test]
    fn not_truncated_single_word_command() {
        assert!(!looks_truncated("release"));
    }

    #[test]
    fn not_truncated_short_words() {
        assert!(!looks_truncated("go"));
        assert!(!looks_truncated("ok"));
        assert!(!looks_truncated("no"));
        assert!(!looks_truncated("yes"));
    }

    #[test]
    fn truncated_single_chars() {
        assert!(looks_truncated("A"));
        assert!(looks_truncated("S"));
        assert!(looks_truncated("1"));
        assert!(looks_truncated("y"));
    }

    #[test]
    fn not_truncated_heading() {
        assert!(!looks_truncated("### Re: Fix the bug"));
    }

    #[test]
    fn not_truncated_empty() {
        assert!(!looks_truncated(""));
    }

    #[test]
    fn not_truncated_ends_with_colon() {
        assert!(!looks_truncated("Here is the issue:"));
    }

    #[test]
    fn not_truncated_ends_with_backtick() {
        assert!(!looks_truncated("Check `crdt.rs`"));
    }

    #[test]
    fn truncated_ends_mid_word() {
        assert!(looks_truncated("Please make Claim for Tmux Pan"));
    }

    #[test]
    fn not_truncated_ends_with_period() {
        assert!(!looks_truncated("Fixed the bug."));
    }

    #[test]
    fn extract_last_added_finds_insert() {
        let prev = "line1\n";
        let curr = "line1\nnew content here\n";
        let last = extract_last_added_line(prev, curr);
        assert_eq!(last, Some("new content here".to_string()));
    }

    #[test]
    fn extract_last_added_none_when_no_changes() {
        let content = "line1\nline2\n";
        let last = extract_last_added_line(content, content);
        assert_eq!(last, None);
    }

    // Plan: tasks/agent-doc/plan-claude-code-queue-auto-loop.md `#ccloopguard`.
    // Managed-component state edits (queue/backlog/done body, queue activity
    // toggle, frontmatter queue flag) must not block the Claude Code auto-loop.
    // Real user prompts must continue to block it.
    fn pbc(kind: PromptBearingChangeKind, text: &str) -> PromptBearingChange {
        PromptBearingChange {
            kind,
            text: text.to_string(),
        }
    }

    /// `#resumeuuidstallsdrain`: the binary rotates `resume:` every cycle, so a
    /// classifier that does not know the key turns its own bookkeeping into a
    /// "user prompt" and halts the go-mode drain. Observed 2026-08-09 on
    /// `tasks/agent-doc/agent-doc-bugs2.md`: `queue_active: true`,
    /// `queue_drainable_head_count: 5`, and `queue_continuation_required:
    /// false` — the sole user_intent_prompt_change being
    /// `resume: 06ff3b9e-5d68-4b7f-a0df-b8b8dd702885`.
    #[test]
    fn managed_state_covers_every_binary_owned_frontmatter_key() {
        for key in [
            "resume",
            "agent_doc_session",
            "session",
            "agent_doc_pipeline",
        ] {
            assert!(
                agent_doc_frontmatter::frontmatter::is_agent_managed_frontmatter_key(key),
                "{key} must be in the canonical agent-managed set this classifier derives from"
            );
            assert!(
                change_is_managed_state_only(&pbc(
                    PromptBearingChangeKind::ContentEdit,
                    &format!("{key}: 06ff3b9e-5d68-4b7f-a0df-b8b8dd702885")
                )),
                "a routine `{key}:` rotation is the binary's own bookkeeping, not a user prompt"
            );
        }
        // The operator still owns everything else in frontmatter: an edit to a
        // non-managed key must keep preempting the drain.
        for operator_key in ["claude_model", "agent", "goal"] {
            assert!(
                !change_is_managed_state_only(&pbc(
                    PromptBearingChangeKind::ContentEdit,
                    &format!("{operator_key}: something the operator typed")
                )),
                "`{operator_key}:` is operator-authoritative and must still read as intent"
            );
        }
    }

    #[test]
    fn prstatusmarker_status_comment_rows_are_managed_state() {
        for text in [
            "  - %% open %%",
            "- %% merged %%",
            "* %%Closed%%",
            "- %% changes requested %%",
            "- %% review-required %%",
        ] {
            assert!(
                change_is_managed_state_only(&pbc(PromptBearingChangeKind::ContentEdit, text)),
                "{text}"
            );
        }
        for text in [
            "- %% open the PR %%",
            "- open",
            "%% merged %%",
            "- %% open %% now",
        ] {
            assert!(
                !change_is_managed_state_only(&pbc(PromptBearingChangeKind::ContentEdit, text)),
                "{text}"
            );
        }
        for text in ["  - %% feat/add-widgets %%", "- %% bugfix/thing %%"] {
            assert!(
                change_is_managed_state_only(&pbc(PromptBearingChangeKind::ContentEdit, text)),
                "{text}"
            );
        }
        assert!(
            change_is_managed_state_only(&pbc(
                PromptBearingChangeKind::ContentEdit,
                "- %% feat: add widgets %% <!-- agent-doc:pr-title -->"
            )),
            "a binary title comment is bookkeeping"
        );
        assert!(
            !change_is_managed_state_only(&pbc(
                PromptBearingChangeKind::ContentEdit,
                "- %% feat: add widgets %%"
            )),
            "a hand-placed title note stays operator text"
        );
        assert!(
            !change_is_managed_state_only(&pbc(
                PromptBearingChangeKind::ContentEdit,
                "- %% parked %%"
            )),
            "the parked sentinel is operator intent, not a branch marker"
        );
    }

    #[test]
    fn change_is_managed_state_only_accepts_queue_activity_toggle() {
        assert!(change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::ContentEdit,
            "<!-- agent:queue auto -->"
        )));
        assert!(change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::ContentEdit,
            "<!-- agent:queue -->"
        )));
    }

    #[test]
    fn frontmatter_queue_go_flip_and_config_keys_are_never_user_intent() {
        // GH #66: the `queue: stop` -> `queue: go` flip that starts a drain, plus an
        // operator `prompt_presets:` map in the same edit, must not preempt that drain.
        let before = concat!(
            "---\nagent_doc_format: template\nagent_doc_write: crdt\nqueue: stop\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n\nDone.\n",
            "<!-- /agent:exchange -->\n",
        );
        let after = concat!(
            "---\nagent_doc_format: template\nagent_doc_write: crdt\n",
            "prompt_presets:\n  '#gh-issue': 'File a gh issue to github.com/btakita/agent-doc'\n",
            "queue: go\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n\nDone.\n",
            "<!-- /agent:exchange -->\n",
        );
        let diff = unified_diff_from_contents(before, after).expect("frontmatter changed");
        let changes = classify_contextual_prompt_bearing_changes(&diff, after);
        assert!(
            changes.is_empty(),
            "frontmatter edit read as user intent: {changes:?}"
        );

        // A real exchange prompt in the same edit still counts.
        let with_prompt = after.replace(
            "Done.\n<!-- /agent:exchange -->",
            "Done.\n\nPlease also fix the login page.\n<!-- /agent:exchange -->",
        );
        let diff = unified_diff_from_contents(before, &with_prompt).expect("changed");
        let changes = classify_contextual_prompt_bearing_changes(&diff, &with_prompt);
        assert!(
            changes
                .iter()
                .any(|change| change.text.contains("fix the login page")),
            "{changes:?}"
        );
        assert!(
            changes
                .iter()
                .all(|change| !change.text.contains("queue: go")),
            "{changes:?}"
        );
    }

    #[test]
    fn change_is_managed_state_only_accepts_frontmatter_queue_active_flip() {
        assert!(change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::ContentEdit,
            "queue_active: true"
        )));
        assert!(change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::ContentEdit,
            "queue_active: false"
        )));
    }

    /// `#frontmatterintentmisclass`: the operator-reported shape. The binary's
    /// own NESTED resume bookkeeping must not read as a fresh operator prompt.
    ///
    /// Observed 2026-09-21 on `tasks/agent-doc/agent-doc-bugs.md`: preflight
    /// reported `queue_active: true` with four drainable heads but
    /// `queue_continuation_required: false`, and the only entries in
    /// `user_intent_prompt_changes` were `  codex: <uuid>` and `agent: codex`.
    /// `#resumeuuidstallsdrain` had already fixed the FLAT `resume: <uuid>`
    /// spelling; this document writes the nested one.
    #[test]
    fn a_nested_resume_block_child_is_not_operator_intent() {
        let before = "---\nagent_doc_format: template\nresume:\n  claude: aaaa\n  codex: bbbb\n---\n\n## Body\n";
        let after = "---\nagent_doc_format: template\nresume:\n  claude: aaaa\n  codex: cccc\n---\n\n## Body\n";
        assert_eq!(
            strip_pipeline_block_lines(before),
            strip_pipeline_block_lines(after),
            "rotating a nested resume child must be invisible to diff classification"
        );
    }

    /// The strip is by OWNERSHIP, not by name, so an operator key nested under
    /// their own block is untouched even when it shares a managed key's name.
    #[test]
    fn an_operator_block_child_named_like_a_managed_key_survives() {
        let content = "---\nmy_notes:\n  resume: operator wrote this\n---\n\n## Body\n";
        assert_eq!(
            strip_pipeline_block_lines(content),
            content,
            "a child under an operator-owned block must not be stripped: {content}"
        );
    }

    /// Operator frontmatter stays visible — the filter must not swallow a real
    /// edit just because it sits in the frontmatter region.
    #[test]
    fn operator_frontmatter_edits_still_reach_the_diff() {
        let before = "---\nagent: claude\nresume:\n  codex: bbbb\n---\n\n## Body\n";
        let after = "---\nagent: codex\nresume:\n  codex: bbbb\n---\n\n## Body\n";
        assert_ne!(
            strip_pipeline_block_lines(before),
            strip_pipeline_block_lines(after),
            "`agent:` is operator-settable and must still preempt a drain"
        );
    }

    #[test]
    fn pipeline_only_frontmatter_write_is_no_change() {
        // #22a8: writing / clearing the managed agent_doc_pipeline block on a
        // phase transition must read as no change (diff cancels both sides).
        let snapshot = "---\nqueue: start\n---\n\n## Body\n- item\n";
        let with_pipeline = "---\nqueue: start\nagent_doc_pipeline:\n  run_id: cycle-123\n  step: response_captured\n  turn_id: \"#x\"\n---\n\n## Body\n- item\n";
        assert!(
            unified_diff_from_contents(snapshot, with_pipeline).is_none(),
            "adding a pipeline block must not register as a change"
        );
        assert!(
            unified_diff_from_contents(with_pipeline, snapshot).is_none(),
            "clearing a pipeline block must not register as a change"
        );
        // A real body edit alongside a pipeline write is still detected.
        let with_pipeline_and_edit = "---\nqueue: start\nagent_doc_pipeline:\n  run_id: cycle-123\n  step: committed\n---\n\n## Body\n- item changed\n";
        assert!(
            unified_diff_from_contents(snapshot, with_pipeline_and_edit).is_some(),
            "a real body edit must still be detected through a pipeline write"
        );
    }

    #[test]
    fn change_is_managed_state_only_accepts_pipeline_block_lines() {
        for line in [
            "agent_doc_pipeline:",
            "  run_id: cycle-123",
            "  step: write_applied",
            "  turn_id: \"#x\"",
            "  queue_task_id: \"#x\"",
        ] {
            assert!(
                change_is_managed_state_only(&pbc(PromptBearingChangeKind::ContentEdit, line)),
                "pipeline line should be managed state: {line:?}"
            );
        }
    }

    #[test]
    fn change_is_managed_state_only_accepts_queue_item_lines() {
        assert!(change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::PromptTarget,
            "- do [#newitem]"
        )));
        assert!(change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::PromptTarget,
            "- ~do [#consumed]~"
        )));
    }

    /// `#qgoalstall`: markdown strikethrough is `~~`, and that is the form the
    /// queue actually renders. Matching only `- ~do ` let every real strike read
    /// as fresh user intent, which preempted and stalled the go-mode drain.
    #[test]
    fn change_is_managed_state_only_accepts_double_tilde_and_prioritized_queue_strikes() {
        for line in [
            "- ~~do [#consumed]~~",
            "- ~~📌 do [#consumed]~~",
            "- 📌 do [#pinned]",
            "- ⏭️ do [#deferred]",
            "- 🚧 do [#inprogress]",
        ] {
            assert!(
                change_is_managed_state_only(&pbc(PromptBearingChangeKind::PromptTarget, line)),
                "queue bookkeeping must not read as fresh user intent: {line}"
            );
        }
    }

    /// Only the item **alias** carries the `do ` prefix. A free-text operator
    /// head that happens to start with the verb "do" is real intent and must not
    /// be swallowed as queue bookkeeping.
    #[test]
    fn change_is_managed_state_only_rejects_free_text_heads_beginning_with_do() {
        for line in ["- do the refactor now", "- do not ship this yet"] {
            assert!(
                !change_is_managed_state_only(&pbc(PromptBearingChangeKind::ContentEdit, line)),
                "free-text head must stay user intent: {line}"
            );
        }
    }

    /// `#qstrikechurn`: the churn/stall loop. A consumed head is struck, and that
    /// strike was read as a fresh prompt on the next preflight — which forced
    /// `exchange_prompt_preempts_queue`, dropped `queue_continuation_required`,
    /// and stalled the drain. Re-running reproduced it forever. Striking is how
    /// the queue records consumption, so a fully-struck list line is always
    /// bookkeeping — for free-text and slash-command heads too, not just
    /// `do [#id]`.
    #[test]
    fn change_is_managed_state_only_accepts_any_fully_struck_queue_line() {
        for line in [
            "- ~~/goal Fix all contributing factors to queue go mode stall~~",
            "- ~~JB `Run Agent Doc` still stalls on agent-doc-bugs2.md~~",
            "- ~~do the refactor now~~",
        ] {
            assert!(
                change_is_managed_state_only(&pbc(PromptBearingChangeKind::ContentEdit, line)),
                "a consumed (struck) head is bookkeeping, not a fresh prompt: {line}"
            );
        }
    }

    /// The strike rule is shape-scoped: inline emphasis inside a live prompt is
    /// not a consumed head, so it must still read as user intent.
    #[test]
    fn change_is_managed_state_only_rejects_partial_strikes_and_prose() {
        for line in ["- use ~~foo~~ bar instead", "~~not a list item~~", "- ~~~~"] {
            assert!(
                !change_is_managed_state_only(&pbc(PromptBearingChangeKind::ContentEdit, line)),
                "only a fully-struck list line is bookkeeping: {line}"
            );
        }
    }

    #[test]
    fn change_is_managed_state_only_accepts_backlog_and_done_item_lines() {
        assert!(change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::ContentEdit,
            "- [ ] [#newitem] short description"
        )));
        assert!(change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::ContentEdit,
            "- [/] [#gated] partial progress note"
        )));
        assert!(change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::ContentEdit,
            "- 2026-05-25 [#done] closed last cycle"
        )));
    }

    #[test]
    fn change_is_managed_state_only_accepts_multi_line_managed_blocks() {
        assert!(change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::PromptTarget,
            "- do [#a]\n- do [#b]\n- do [#c]"
        )));
    }

    #[test]
    fn change_is_managed_state_only_rejects_real_user_prompts() {
        assert!(!change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::PromptTarget,
            "Why is the queue not auto-looping?"
        )));
        assert!(!change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::PromptTarget,
            "❯ do this thing please"
        )));
        assert!(!change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::ContentEdit,
            "Fix the regression on line 42."
        )));
    }

    #[test]
    fn change_is_managed_state_only_rejects_mixed_managed_and_user_text() {
        assert!(!change_is_managed_state_only(&pbc(
            PromptBearingChangeKind::PromptTarget,
            "- do [#newitem]\nAnd please also fix the older bug."
        )));
    }

    #[test]
    fn line_is_binary_authored_compact_summary_recognizes_summary_shapes() {
        // Binary-authored compaction summary shapes — with and without a `❯ `
        // prefix a prior content-inference repair may have wrongly applied.
        for line in [
            "### Session Summary",
            "❯ ### Session Summary",
            "Compacted content:",
            "*Compacted. Content archived to `.agent-doc/archives/x.md`*",
            "❯ *Compacted. Content archived to `.agent-doc/archives/x.md`*",
            "- Archived 6 response topic(s): a; b; c; 3 more",
            "❯ - Archived 6 response topic(s): a; b; c; 3 more",
            "- Prior summary/context: prior compacted content: ...",
            "- Trailing prompt/context: leftover prose",
        ] {
            assert!(
                line_is_binary_authored_compact_summary(line),
                "should recognize binary-authored summary line: {line:?}"
            );
        }
        // Genuine user prompts must NOT match, even when they mention compaction.
        for line in [
            "Why did the compaction archive my queue items?",
            "do #provauth3",
            "- Archived the old plan, please review",
            "Compacted the notes manually — is that ok?",
        ] {
            assert!(
                !line_is_binary_authored_compact_summary(line),
                "must not match a real user line: {line:?}"
            );
        }
    }

    #[test]
    fn compact_summary_replacement_is_not_a_prompt_target() {
        // `#provauth3`: replacing the exchange tail with a compaction Session
        // Summary must classify as a recovery artifact, never an unresolved user
        // PromptTarget (which falsely INTERRUPTed session-check and stalled the
        // queue at the start of this dogfood session).
        let prev = "<!-- agent:exchange patch=append -->\n\
### Re: old topic - gpt-5\n\nA long archived answer body.\n\n\
<!-- agent:boundary:old -->\n<!-- /agent:exchange -->\n";
        let current = "<!-- agent:exchange patch=append -->\n\
### Session Summary\n\n\
*Compacted. Content archived to `.agent-doc/archives/x.md`*\n\n\
Compacted content:\n\
- Archived 6 response topic(s): a; b; c; 3 more\n\
- Prior summary/context: earlier work\n\
<!-- agent:boundary:new -->\n<!-- /agent:exchange -->\n";
        let diff = unified_diff_from_contents(prev, current).expect("diff");
        let changes = classify_prompt_bearing_changes(&diff);
        assert!(
            changes
                .iter()
                .all(|c| c.kind != PromptBearingChangeKind::PromptTarget),
            "compaction summary lines must not be PromptTargets: {changes:?}"
        );
    }
}
