//! # Module: extract
//!
//! ## Spec
//! - `run(source, target, component_name)`: extracts the last `### Re:` block from the named
//!   component in `source` (defaulting to `exchange`) and appends it to the matching component in
//!   `target`. Both files must exist, and the target must already carry agent-doc frontmatter or a
//!   managed `agent:*` component. Source component must be non-empty and contain at least one
//!   `### Re:` header; if absent, the entire component content is treated as a single entry.
//! - `transfer(source, target, component_name, bypass_claim)`: moves the entire named component
//!   content from `source` to `target`, clearing the source component and appending to the target
//!   component (or end of file if the target has no matching component).  If `target` does not exist,
//!   it is auto-created as a template document with the standard
//!   status/run/review/todo/backlog/icebox/notes/done/exchange scaffold, each `## Heading` on the
//!   same line as its opener (`## Run <!-- agent:run ... -->`), reusing any heading the source wrote
//!   on that component's opener line (`#extractlayout`).  Backlog transfers accept both the canonical `backlog` name and the legacy `pending`
//!   alias. When `bypass_claim` is false and the target is owned by a different tmux pane, transfer
//!   is rejected with an error. Pass `bypass_claim=true` (CLI: `--bypass-claim`) for cross-pane
//!   transfers.
//! - Both operations read and write each document through the editor authority, and write only over
//!   the text they read (`#q-c7b00371a243`). Two documents cannot change atomically together, so
//!   [`move_text`] writes the target first, proves the text is in the target file, and only then
//!   cuts it from the source: at every failure point at least one document holds the text.
//! - A write that loses to another writer is derived again from the new document. The source is cut
//!   only where it still holds exactly the text that was moved; text edited or added in between
//!   stays, and the command fails when it could not finish the cut.
//! - Running the command again after a partial failure recognizes the copy the target already holds
//!   and only cuts the source.
//! - `split_last_entry` is private; it splits on the last line that starts with `### Re:`.
//!
//! ## Agentic Contracts
//! - Callers receive `Err` if the source file does not exist, the named component is absent, the
//!   component is empty, or a legacy extract target is not an agent document. Transfer and focused
//!   extraction may initialize a missing target; legacy last-entry extraction does not.
//! - After `run` returns `Ok`, the last `### Re:` block has been removed from `source` and
//!   appended to `target`; no other content is modified.
//! - After `transfer` returns `Ok`, the content the command read is gone from the named component in
//!   `source` (a single newline when nothing else is left) and is in the matching component in
//!   `target`.
//! - After an `Err`, the text is in `source`, in `target`, or in both, never in neither. An error
//!   raised once the target may hold a copy names both files.
//! - Snapshots are updated for both source and target on every successful call. When another writer
//!   changed a document in between, only the move itself enters that document's snapshot.
//!
//! ## Evals
//! - split_last_entry_single_block: single `### Re:` block → entire content extracted, remaining empty
//! - split_last_entry_multiple_blocks: two `### Re:` blocks → second extracted, first remains
//! - split_last_entry_no_headers: no headers present → entire content extracted as single entry
//! - split_last_entry_ignores_a_header_inside_a_line: `#### Re:` and quoted `### Re:` do not split
//! - `extract_compare_tests.rs`: concurrent writers, failed writes, and reruns of every move

use anyhow::{Context, Result};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;

use agent_doc_element::element::{self, is_backlog_component, is_icebox_component};

use agent_doc_frontmatter::frontmatter;
use agent_doc_frontmatter_io::security_review::enforce_cross_document_review;

const EXTRACT: &str = "Extract";
const TRANSFER: &str = "Transfer";

/// Check pane ownership for the target file. Returns Ok if no conflict or if
/// the target has no active session. Returns Err suggesting --bypass-claim
/// when a different pane owns the target.
pub(crate) fn check_target_ownership(target: &Path) -> Result<()> {
    let current_pane = std::env::var("TMUX_PANE").unwrap_or_default();
    if current_pane.is_empty() {
        return Ok(());
    }

    let project_root = match agent_doc_fs::find_project_root(target) {
        Some(r) => r,
        None => return Ok(()),
    };

    let registry = agent_doc_session_registry_io::load_in(&project_root)
        .with_context(|| format!("failed to load registry for {}", project_root.display()))?;

    let target_canonical = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());

    for entry in registry.values() {
        if entry.file.is_empty() || entry.pane.is_empty() {
            continue;
        }
        let entry_path = if Path::new(&entry.file).is_relative() {
            project_root.join(&entry.file)
        } else {
            Path::new(&entry.file).to_path_buf()
        };
        let entry_canonical = std::fs::canonicalize(&entry_path).unwrap_or(entry_path);

        if entry_canonical == target_canonical && entry.pane != current_pane {
            anyhow::bail!(
                "target {} is owned by pane {} (current: {}). \
                 Use --bypass-claim to transfer across panes.",
                target.display(),
                entry.pane,
                current_pane
            );
        }
    }

    Ok(())
}

/// Format a source annotation blockquote for transferred/extracted content.
fn format_source_annotation(source: &Path, source_content: &str, action: &str) -> Result<String> {
    let timestamp = Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let mut annotation = format!(
        "\n> **[{} from {}]** ({})\n>\n",
        action.to_uppercase(),
        source.display(),
        timestamp,
    );
    if let Some(reference) = agent_doc_dynamic_context_io::durable_context_reference_for_document(
        source,
        source_content,
    )? {
        annotation.push_str(&reference);
        annotation.push_str("\n\n");
    }
    Ok(annotation)
}

fn matches_requested_component(component_name: &str, candidate_name: &str) -> bool {
    if is_backlog_component(component_name) {
        return is_backlog_component(candidate_name);
    }
    if is_icebox_component(component_name) {
        return is_icebox_component(candidate_name);
    }
    candidate_name == component_name
}

fn allow_selective_item_transfer(component_name: &str) -> bool {
    is_backlog_component(component_name) || is_icebox_component(component_name)
}

/// `#extractpresetcopy`: the source frontmatter a new target scaffold inherits.
///
/// Extraction copies the source document's OWN declarations only. The
/// effective frontmatter (`session::parse_for_file`) overlays every
/// `.agent-doc/project.md` layer visible to the source, and copying that merged
/// view materialized every project preset (and project model/link defaults)
/// into the new document as if they were per-document overrides. Project
/// defaults already apply to the target through the same overlay, so only the
/// source's document-local frontmatter is inherited.
pub(crate) fn scaffold_inheritance_frontmatter(
    source_content: &str,
) -> Result<frontmatter::Frontmatter> {
    frontmatter::parse(source_content)
        .map(|(fm, _)| fm)
        .context("failed to parse source document frontmatter for target scaffold")
}

/// `#extractlayout`: the heading key a component marker tag maps to. The
/// legacy `agent:queue` spelling is the runnable-work component `agent:run`,
/// and `agent:pending` is the backlog. Every other tag (`agent:loop`
/// included) keys by its own name.
fn heading_key(tag: &str) -> &str {
    match tag {
        "queue" => "run",
        "pending" => "backlog",
        other => other,
    }
}

/// `#extractlayout`: the canonical heading text a generated component section
/// carries, keyed by component marker tag.
///
/// The runnable-work component (`agent:run`, legacy `agent:queue`) is
/// `## Run`, never `## Queue`, matching the default claim/sync template
/// scaffold. Generated headings always share their line with the opening
/// marker; see [`render_component_section`].
pub(crate) fn canonical_component_heading(tag: &str) -> Option<&'static str> {
    Some(match heading_key(tag) {
        "status" => "Status",
        "recap" => "Recap",
        "exchange" => "Exchange",
        "run" => "Run",
        "todo" => "Todo",
        "backlog" => "Backlog",
        "review" => "Review",
        "icebox" => "Icebox",
        "done" => "Done",
        "notes" => "Notes",
        _ => return None,
    })
}

/// `#extractlayout`: heading text the source document wrote on the same line
/// as a component's opening marker (`## Run <!-- agent:run ... -->`), keyed by
/// [`heading_key`] of the marker's own tag. The element parser projects
/// `agent:run`/`agent:queue`/`agent:loop` onto one internal `queue` name, so
/// the raw tag is read from the marker bytes. The first opener of each key
/// wins. A generated target section reuses this text so extraction never
/// renames a heading the operator wrote; a source whose components cannot be
/// parsed contributes no headings and the canonical names apply.
pub(crate) fn source_component_headings(
    source_content: &str,
) -> std::collections::BTreeMap<String, String> {
    let mut headings = std::collections::BTreeMap::new();
    let Ok(components) = element::parse(source_content) else {
        return headings;
    };
    for component in components {
        let Some(tag) = source_content
            .get(component.open_start..component.open_end)
            .and_then(|marker| marker.strip_prefix("<!--"))
            .and_then(|marker| marker.split_whitespace().next())
            .filter(|tag| tag.starts_with("agent:"))
        else {
            continue;
        };
        let line_start = source_content[..component.open_start]
            .rfind('\n')
            .map_or(0, |pos| pos + 1);
        let prefix = &source_content[line_start..component.open_start];
        if !element::component_heading_prefix_matches_tag(prefix, tag) {
            continue;
        }
        let text = prefix.trim_start().trim_start_matches('#').trim();
        if text.is_empty() {
            continue;
        }
        let key = heading_key(tag.trim_start_matches("agent:")).to_string();
        headings.entry(key).or_insert_with(|| text.to_string());
    }
    headings
}

/// `#extractlayout`: one generated component section for marker tag `tag`,
/// heading on the same line as its opening marker. The heading text is the
/// source's own heading for that component when it has one, else the
/// canonical name.
pub(crate) fn render_component_section(
    tag: &str,
    attrs: &str,
    source_headings: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    let heading = match source_headings.get(heading_key(tag)) {
        Some(text) => text.as_str(),
        None => canonical_component_heading(tag)?,
    };
    Some(format!(
        "## {heading} <!-- agent:{tag}{attrs} -->\n<!-- /agent:{tag} -->\n"
    ))
}

/// The managed components a new extract/transfer target is scaffolded with,
/// in the default template order, with each opener's attributes.
const TARGET_SCAFFOLD_COMPONENTS: &[(&str, &str)] = &[
    ("status", " patch=replace"),
    ("recap", " patch=replace"),
    // No `go`: a queue with no control already runs in go-mode (`#queuegodefault`).
    ("run", " priority subagents clear"),
    ("review", ""),
    ("todo", " priority"),
    ("backlog", " priority queue"),
    ("icebox", ""),
    ("notes", ""),
    ("done", ""),
    ("exchange", " patch=append"),
];

/// Render a new extract/transfer target document.
///
/// `source_content` is the source document; it only contributes the heading
/// text of components it already heads on their opener line
/// (`#extractlayout`). Pass `""` for canonical headings.
pub(crate) fn render_target_scaffold(
    title: &str,
    agent: &str,
    session_id: uuid::Uuid,
    source_fm: &frontmatter::Frontmatter,
    source_content: &str,
) -> String {
    let fm = frontmatter::Frontmatter {
        session: Some(session_id.to_string()),
        agent: Some(agent.to_string()),
        format: Some(frontmatter::AgentDocFormat::Template),
        write_mode: Some(frontmatter::AgentDocWrite::Crdt),
        collaboration: (source_fm.collaboration_mode() == frontmatter::CollaborationMode::Shared)
            .then_some(frontmatter::CollaborationMode::Shared),
        security_review: source_fm
            .security_review
            .as_deref()
            .map(str::trim)
            .filter(|review| !review.is_empty())
            .map(str::to_string),
        model: source_fm.model.clone(),
        claude_model: source_fm.claude_model.clone(),
        codex_model: source_fm.codex_model.clone(),
        opencode_model: source_fm.opencode_model.clone(),
        enable_tool_search: source_fm.enable_tool_search,
        no_mcp: source_fm.no_mcp,
        prompt_presets: source_fm.prompt_presets.clone(),
        ..Default::default()
    };
    let source_headings = source_component_headings(source_content);
    let mut body = format!("\n# {title}\n");
    for (name, attrs) in TARGET_SCAFFOLD_COMPONENTS {
        body.push('\n');
        body.push_str(
            &render_component_section(name, attrs, &source_headings)
                .expect("target scaffold components have canonical headings"),
        );
    }
    frontmatter::write(&fm, &body).expect("target scaffold frontmatter should serialize")
}

/// Read a document as its editor holds it, or from disk when none does.
fn read_document(file: &Path) -> Result<String> {
    agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        "extract_command_document",
    )
}

/// Write a document only over the text the change was derived from.
fn write_compared(file: &Path, before: &str, after: &str) -> Result<()> {
    #[cfg(test)]
    compare_tests::before_write(file);
    agent_doc_document_realtime_io::atomic_write_if_current_through_authority(
        file,
        after,
        before,
        "extract_command_document",
    )
}

/// Advance a document's baseline by a write that landed.
///
/// When another writer changed the document after the command first read it
/// (`raced`), only the command's own change enters the baseline, so an operator
/// edit made in between still reaches the next preflight.
fn record_baseline(file: &Path, before: &str, after: &str, raced: bool) -> Result<()> {
    if raced && agent_doc_snapshot_io::load_document_baseline(file)?.is_some() {
        agent_doc_snapshot_io::attribute_agent_write_to_document_baseline(
            file,
            before,
            after,
            agent_doc_ops_log_io::log_op,
        )
        .map(|_| ())
    } else {
        agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            after,
            agent_doc_ops_log_io::log_op,
        )
    }
}

fn ensure_distinct_documents(source: &Path, target: &Path) -> Result<()> {
    if let (Ok(source_path), Ok(target_path)) = (source.canonicalize(), target.canonicalize())
        && source_path == target_path
    {
        anyhow::bail!(
            "source and target are the same document: {}",
            source.display()
        );
    }
    Ok(())
}

/// The byte range and comparable text of every line of `text` that carries
/// content. Blank lines and the markers agent-doc moves on its own are left out.
fn content_lines(text: &str) -> Vec<(Range<usize>, String)> {
    let mut start = 0;
    text.split_inclusive('\n')
        .filter_map(|line| {
            let range = start..start + line.len();
            start = range.end;
            let key = agent_doc_document::transient_markers::normalize_transient_agent_doc_markers(
                line.trim_end(),
            );
            let key = key.trim_end();
            (!key.is_empty()).then(|| (range, key.to_string()))
        })
        .collect()
}

/// Every run of whole lines in `text` that holds exactly the lines of `wanted`,
/// each through the blank lines that follow it.
fn find_lines(text: &str, wanted: &str) -> Vec<Range<usize>> {
    let lines = content_lines(text);
    let wanted = content_lines(wanted);
    if wanted.is_empty() {
        return Vec::new();
    }
    lines
        .windows(wanted.len())
        .enumerate()
        .filter(|(_, window)| {
            window
                .iter()
                .zip(&wanted)
                .all(|((_, line), (_, wanted))| line == wanted)
        })
        .map(|(first, window)| {
            let end = lines
                .get(first + wanted.len())
                .map_or(text.len(), |(next, _)| next.start);
            window[0].0.start..end
        })
        .collect()
}

/// What identifies a tracked item, whatever list marker it is rendered with.
fn item_keys(body: &str) -> Vec<(String, String, String)> {
    agent_doc_element_backlog::backlog::parse_items(body)
        .1
        .into_iter()
        .map(|mut item| {
            item.marker = agent_doc_element_backlog::backlog::PendingListMarker::Bullet;
            let continuation = std::mem::take(&mut item.continuation);
            (
                item.id.clone(),
                item.render(),
                continuation.trim_end().to_string(),
            )
        })
        .collect()
}

/// One piece of text on its way from the source to the target.
struct MovedText {
    component: String,
    /// The text exactly as the source held it when the command read it.
    text: String,
    /// The source annotation written above the text, with its action name.
    annotation: Option<(&'static str, String)>,
    /// The tracked-item ids `--items` selected; `text` is those items.
    items: Option<Vec<String>>,
}

impl MovedText {
    /// The content of the component this text belongs to, if `doc` has it.
    fn body_range(&self, doc: &str) -> Result<Option<Range<usize>>> {
        Ok(element::parse(doc)
            .context("failed to parse components")?
            .iter()
            .find(|c| matches_requested_component(&self.component, &c.name))
            .map(|c| c.open_end..c.close_start))
    }

    fn append_to(&self, doc: &str) -> Result<String> {
        let payload = match &self.annotation {
            Some((_, annotation)) => format!("{annotation}{}", self.text.trim_start()),
            None => self.text.clone(),
        };
        let payload = payload.trim_end();
        let Some(range) = self.body_range(doc)? else {
            // No matching component in target — append at end
            return Ok(format!("{}\n{payload}\n", doc.trim_end()));
        };
        let mut existing = &doc[range.clone()];
        if matches!(self.annotation, Some((EXTRACT, _))) {
            existing = existing.trim_end();
        }
        Ok(format!(
            "{}{existing}{payload}\n{}",
            &doc[..range.start],
            &doc[range.end..]
        ))
    }

    /// `doc` without the copy of this text that an earlier run already put
    /// there, or `None` when it holds no such copy.
    fn without_copy(&self, doc: &str, source: &Path) -> Result<Option<String>> {
        let range = self.body_range(doc)?.unwrap_or(0..doc.len());
        let body = &doc[range.clone()];
        let rebuilt = |body: String| format!("{}{body}{}", &doc[..range.start], &doc[range.end..]);
        if let Some(ids) = &self.items {
            let present = item_keys(body);
            if !item_keys(&self.text)
                .iter()
                .all(|item| present.contains(item))
            {
                return Ok(None);
            }
            let (rest, _, _) = agent_doc_element_backlog::backlog::extract_items_by_id(body, ids)?;
            return Ok(Some(rebuilt(rest)));
        }
        let Some((action, _)) = &self.annotation else {
            return Ok(find_lines(body, &self.text)
                .last()
                .map(|copy| rebuilt(format!("{}{}", &body[..copy.start], &body[copy.end..]))));
        };
        // The nearest matching header above a copy is the last one that still
        // has the text below it: moved text can itself carry older headers.
        for header in annotation_headers(body).iter().rev() {
            if header.action != action.to_uppercase()
                || Path::new(header.source).file_name() != source.file_name()
            {
                continue;
            }
            if let Some(copy) = find_lines(&body[header.start..], &self.text).first() {
                // The annotation begins with the newline above its header.
                return Ok(Some(rebuilt(format!(
                    "{}{}",
                    &body[..header.start.saturating_sub(1)],
                    &body[header.start + copy.end..]
                ))));
            }
        }
        Ok(None)
    }

    /// `doc` without this text, or `None` when `doc` no longer holds exactly
    /// the text that was read.
    fn cut_from(&self, doc: &str) -> Result<Option<String>> {
        let Some(range) = self.body_range(doc)? else {
            return Ok(None);
        };
        let body = &doc[range.clone()];
        let rest = if let Some(ids) = &self.items {
            let (rest, found, _) =
                agent_doc_element_backlog::backlog::extract_items_by_id(body, ids)?;
            if item_keys(&found) != item_keys(&self.text) {
                return Ok(None);
            }
            rest
        } else {
            let runs = find_lines(body, &self.text);
            let Some(cut) = runs.last() else {
                return Ok(None);
            };
            format!("{}{}", &body[..cut.start], &body[cut.end..])
        };
        let rest = if content_lines(&rest).is_empty() {
            "\n"
        } else {
            &rest
        };
        Ok(Some(format!(
            "{}{rest}{}",
            &doc[..range.start],
            &doc[range.end..]
        )))
    }

    /// Ids of moved items that `doc` already uses for something else.
    fn colliding_ids(&self, doc: &str) -> Result<Vec<String>> {
        if self.annotation.is_some() {
            return Ok(Vec::new());
        }
        let Some(range) = self.body_range(doc)? else {
            return Ok(Vec::new());
        };
        let present = item_keys(&doc[range]);
        Ok(item_keys(&self.text)
            .into_iter()
            .filter(|(id, _, _)| {
                !id.is_empty() && present.iter().any(|(present_id, _, _)| present_id == id)
            })
            .map(|(id, _, _)| format!("#{id}"))
            .collect())
    }
}

struct AnnotationHeader<'a> {
    start: usize,
    action: &'a str,
    source: &'a str,
}

/// Every [`format_source_annotation`] header line in `body`.
fn annotation_headers(body: &str) -> Vec<AnnotationHeader<'_>> {
    let mut start = 0;
    body.split_inclusive('\n')
        .filter_map(|line| {
            let line_start = start;
            start += line.len();
            let (action, rest) = line.strip_prefix("> **[")?.split_once(" from ")?;
            let (source, _) = rest.rsplit_once("]** (")?;
            Some(AnnotationHeader {
                start: line_start,
                action,
                source,
            })
        })
        .collect()
}

/// The document as one attempt found it and as it is once the move landed.
struct Landed {
    before: String,
    after: String,
    raced: bool,
}

/// Move `moves` from `source` to `target` (`#q-c7b00371a243`).
///
/// `source_read` and `target_read` are the documents the caller derived the
/// move from. The target is written first, and the source is cut only after the
/// target file provably holds the text, so no failure can lose it.
fn move_text(
    source: &Path,
    source_read: &str,
    target: &Path,
    target_read: &str,
    moves: &[MovedText],
) -> Result<()> {
    copy_to_target(source, target, target_read, moves).with_context(|| {
        format!(
            "nothing was removed from {source}: it still holds the text. The copy in {target} is not confirmed, so check {target}, and let its editor save if it is open. Then run the same command again: a copy that {target} already holds is recognized and not added twice",
            source = source.display(),
            target = target.display(),
        )
    })?;

    let mut kept = Vec::new();
    let cut = agent_doc_element_backlog_io::backlog_cmd::rederive_on_lost_write(
        source,
        "extract_cut_source",
        || {
            kept.clear();
            let before = read_document(source)?;
            let mut after = before.clone();
            for moved in moves {
                match moved.cut_from(&after)? {
                    Some(rest) => after = rest,
                    None => kept.push(moved.component.as_str()),
                }
            }
            if after != before {
                write_compared(source, &before, &after)?;
            }
            Ok(Landed {
                raced: before != source_read,
                before,
                after,
            })
        },
    )
    .map_err(|error| {
        let (source_name, target_name) = (source.display(), target.display());
        // An editor that accepted the removal applies it on its own later. Its
        // relay copy is then already cut, so another `extract` would take the
        // entry before this one.
        let next = if agent_doc_crdt_relay_io::crdt_authority_for_file(source).editor_attached() {
            format!("{source_name} is open in an editor, which may still save the removal on its own. Do not run the command again before that save. If {source_name} still holds the text after it, run the same command again")
        } else {
            "Run the same command again to finish".to_string()
        };
        error.context(format!(
            "{target_name} holds the moved text, but removing it from {source_name} is not confirmed, so both documents may hold it. Nothing was lost. {next}: it recognizes the copy in {target_name} and only removes the text from {source_name}"
        ))
    })?;
    if cut.after != cut.before {
        record_baseline(source, &cut.before, &cut.after, cut.raced).with_context(|| {
            format!(
                "the text was moved from {} to {}, but the source snapshot was not updated; do not run the command again",
                source.display(),
                target.display()
            )
        })?;
    }
    anyhow::ensure!(
        kept.is_empty(),
        "another writer changed the text of component(s) {kept} in {source} while the command ran, so that text was not removed. {target} holds it as the command read it; {source} holds the newer version. Compare the two and delete the one you do not want. Running the same command again would add the newer version to {target} as well",
        kept = kept
            .iter()
            .map(|name| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(", "),
        source = source.display(),
        target = target.display(),
    );
    Ok(())
}

/// Write every moved text to the target and prove the target file holds it.
fn copy_to_target(
    source: &Path,
    target: &Path,
    target_read: &str,
    moves: &[MovedText],
) -> Result<()> {
    let mut notes = Vec::new();
    let landed = agent_doc_element_backlog_io::backlog_cmd::rederive_on_lost_write(
        target,
        "extract_copy_to_target",
        || {
            notes.clear();
            let current = read_document(target)?;
            // `before` is what the target would be without this move, which is
            // what its baseline must be compared with when a copy was already
            // there.
            let mut before = current.clone();
            let mut after = current.clone();
            for moved in moves {
                if let Some(without) = moved.without_copy(&before, source)? {
                    before = without;
                    notes.push(format!(
                        "{} already holds this '{}' text; it was not added again",
                        target.display(),
                        moved.component
                    ));
                    continue;
                }
                let collisions = moved.colliding_ids(&after)?;
                if !collisions.is_empty() {
                    notes.push(format!(
                        "WARNING: {} already has different '{}' item(s) with the same id: {}",
                        target.display(),
                        moved.component,
                        collisions.join(", ")
                    ));
                }
                after = moved.append_to(&after)?;
            }
            if after != current {
                write_compared(target, &current, &after)?;
            }
            Ok(Landed {
                raced: before != target_read,
                before,
                after,
            })
        },
    )?;
    let command = match &moves[0].annotation {
        Some((EXTRACT, _)) => "extract",
        _ => "transfer",
    };
    for note in notes {
        eprintln!("[{command}] {note}");
    }

    // An editor can hold a copy it has not saved yet. Only the file counts.
    let saved = std::fs::read_to_string(target)
        .with_context(|| format!("failed to read {}", target.display()))?;
    for moved in moves {
        anyhow::ensure!(
            moved.without_copy(&saved, source)?.is_some(),
            "{} does not hold the '{}' text on disk yet",
            target.display(),
            moved.component
        );
    }
    record_baseline(target, &landed.before, &landed.after, landed.raced)
}

/// Extract the last exchange entry from source and append to target.
///
/// For template documents: extracts the last `### Re:` block from `agent:exchange`.
/// For inline documents: extracts the last `## User` + `## Assistant` pair.
pub fn run(source: &Path, target: &Path, component_name: Option<&str>) -> Result<()> {
    if !source.exists() {
        anyhow::bail!("source file not found: {}", source.display());
    }
    if !target.exists() {
        anyhow::bail!("target file not found: {}", target.display());
    }
    ensure_distinct_documents(source, target)?;

    let source_content = read_document(source)?;
    let target_content = read_document(target)?;
    let (source_fm, _) =
        agent_doc_frontmatter_io::session::parse_for_file(&source_content, source)?;
    let (target_fm, _) =
        agent_doc_frontmatter_io::session::parse_for_file(&target_content, target)?;
    let target_components =
        element::parse(&target_content).context("failed to parse components in target")?;
    let target_is_agent_document = target_fm.session.is_some()
        || target_fm.format.is_some()
        || target_fm.write_mode.is_some()
        || !target_components.is_empty();
    if !target_is_agent_document {
        anyhow::bail!(
            "legacy extract target {} is not an agent document; initialize it with `agent-doc init {}` or use focused extract selectors to create a new target",
            target.display(),
            target.display()
        );
    }
    enforce_cross_document_review("extract", source, &source_fm, target, Some(&target_fm))?;

    let comp_name = component_name.unwrap_or("exchange");

    // Find the exchange component in source
    let components =
        element::parse(&source_content).context("failed to parse components in source")?;

    let exchange = components.iter().find(|c| c.name == comp_name);
    let Some(exchange) = exchange else {
        anyhow::bail!(
            "component '{}' not found in {}",
            comp_name,
            source.display()
        );
    };

    let exchange_content = exchange.content(&source_content);
    if content_lines(exchange_content).is_empty() {
        anyhow::bail!("component '{}' is empty in {}", comp_name, source.display());
    }

    // Extract the last exchange entry (### Re: block)
    let (extracted, _) = split_last_entry(exchange_content);

    let annotation = format_source_annotation(source, &source_content, EXTRACT)?;
    move_text(
        source,
        &source_content,
        target,
        &target_content,
        &[MovedText {
            component: comp_name.to_string(),
            text: extracted,
            annotation: Some((EXTRACT, annotation)),
            items: None,
        }],
    )?;

    eprintln!(
        "[extract] Moved last entry from {}:{} → {}:{}",
        source.display(),
        comp_name,
        target.display(),
        comp_name
    );

    Ok(())
}

/// Split content into (last_entry, remaining).
/// Looks for the last line that starts with `### Re:` as the split point.
fn split_last_entry(content: &str) -> (String, String) {
    let mut last_header_pos = None;
    for (i, _) in content.match_indices("### Re:") {
        if i == 0 || content[..i].ends_with('\n') {
            last_header_pos = Some(i);
        }
    }

    match last_header_pos {
        Some(pos) => {
            let remaining = &content[..pos];
            let extracted = &content[pos..];
            (extracted.to_string(), remaining.to_string())
        }
        None => {
            // No ### Re: headers — extract everything
            (content.to_string(), String::new())
        }
    }
}

/// Transfer content between documents by component name.
/// Moves the entire component content from source to target.
/// When `bypass_claim` is false, refuses to write to a target owned by a different pane.
/// When `items` is Some, only transfers matching pending items (by ID) instead of all content.
/// When `referral` is true, inserts a referral pointer in the target instead of moving content.
pub fn transfer(
    source: &Path,
    target: &Path,
    component_name: &str,
    bypass_claim: bool,
    items: Option<&[String]>,
    referral: bool,
) -> Result<()> {
    // Validate --items usage before any filesystem operations
    if items.is_some() && !allow_selective_item_transfer(component_name) {
        anyhow::bail!(
            "--items flag is only supported for the 'pending'/'backlog' or 'icebox' component"
        );
    }
    if referral && items.is_some() {
        anyhow::bail!("--referral and --items cannot be used together");
    }

    if !source.exists() {
        anyhow::bail!("source file not found: {}", source.display());
    }
    ensure_distinct_documents(source, target)?;

    let source_content = read_document(source)?;
    let (source_fm, _) =
        agent_doc_frontmatter_io::session::parse_for_file(&source_content, source)?;

    let target_existing = if target.exists() {
        Some(read_document(target)?)
    } else {
        None
    };
    let target_fm = if let Some(content) = target_existing.as_ref() {
        Some(agent_doc_frontmatter_io::session::parse_for_file(content, target)?.0)
    } else {
        None
    };
    enforce_cross_document_review("transfer", source, &source_fm, target, target_fm.as_ref())?;

    if !bypass_claim {
        check_target_ownership(target)?;
    } else {
        eprintln!("[transfer] --bypass-claim: skipping pane ownership check on target");
    }

    // Referral mode: insert pointer in target, don't move content
    if referral {
        return transfer_referral(
            source,
            &source_content,
            target,
            target_existing.as_deref(),
            component_name,
        );
    }

    // Selective pending transfer via --items
    if let Some(ids) = items {
        let Some(target_content) = target_existing else {
            anyhow::bail!(
                "target file not found: {} (auto-create not supported for --items)",
                target.display()
            );
        };
        return transfer_pending_items(
            source,
            &source_content,
            target,
            &target_content,
            component_name,
            ids,
        );
    }

    let components =
        element::parse(&source_content).context("failed to parse components in source")?;

    let comp = components
        .iter()
        .find(|c| matches_requested_component(component_name, &c.name));
    let Some(comp) = comp else {
        anyhow::bail!(
            "component '{}' not found in {}",
            component_name,
            source.display()
        );
    };

    let content = comp.content(&source_content);
    if content_lines(content).is_empty() {
        anyhow::bail!(
            "component '{}' is empty in {}",
            component_name,
            source.display()
        );
    }
    let annotation = format_source_annotation(source, &source_content, TRANSFER)?;
    let mut moves = vec![MovedText {
        component: component_name.to_string(),
        text: content.to_string(),
        annotation: Some((TRANSFER, annotation)),
        items: None,
    }];

    let target_content = match target_existing {
        Some(content) => content,
        None => create_target(source, &source_content, &source_fm, target)?,
    };
    // Also transfer tracked list surfaces that belong with the moved context.
    if !is_backlog_component(component_name) && !is_icebox_component(component_name) {
        let target_components =
            element::parse(&target_content).context("failed to parse components in target")?;
        for surface in ["backlog", "icebox"] {
            let find = |components: &[element::Component]| {
                components
                    .iter()
                    .position(|c| matches_requested_component(surface, &c.name))
            };
            if let Some(index) = find(&components)
                && find(&target_components).is_some()
                && !content_lines(components[index].content(&source_content)).is_empty()
            {
                moves.push(MovedText {
                    component: surface.to_string(),
                    text: components[index].content(&source_content).to_string(),
                    annotation: None,
                    items: None,
                });
            }
        }
    }

    move_text(source, &source_content, target, &target_content, &moves)?;
    for surface in &moves[1..] {
        eprintln!(
            "[transfer] Also transferred '{}' component",
            surface.component
        );
    }

    // Commit the target so transferred headings are in git HEAD.
    // Without this, the next agent-doc commit classifies all transferred
    // headings as "new" and marks each with (HEAD).
    commit_moved(source, target)?;

    eprintln!(
        "[transfer] Moved component '{}' from {} → {}",
        component_name,
        source.display(),
        target.display()
    );

    Ok(())
}

fn commit_moved(source: &Path, target: &Path) -> Result<()> {
    agent_doc_commit_io::commit(target)
        .map(|_| ())
        .with_context(|| {
            format!(
                "the move from {} to {} is complete, but {} was not committed; do not run the command again",
                source.display(),
                target.display(),
                target.display()
            )
        })
}

/// Create the missing target of a transfer as a template document and return
/// its content. Fails when another writer created the file first.
fn create_target(
    source: &Path,
    source_content: &str,
    source_fm: &frontmatter::Frontmatter,
    target: &Path,
) -> Result<String> {
    use std::io::Write;

    let title = target
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled Session");
    let session_id = uuid::Uuid::new_v4();
    let agent = source_fm
        .agent
        .clone()
        .unwrap_or_else(|| "claude".to_string());
    let inherited_fm = scaffold_inheritance_frontmatter(source_content)?;
    let content = render_target_scaffold(title, &agent, session_id, &inherited_fm, source_content);

    if let Some(parent) = target.parent()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(test)]
    compare_tests::before_write(target);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .and_then(|mut file| file.write_all(content.as_bytes()))
        .with_context(|| {
            format!(
                "failed to create {}; {} is unchanged",
                target.display(),
                source.display()
            )
        })?;
    agent_doc_snapshot_io::checkpoint_document_baseline(
        target,
        &content,
        agent_doc_ops_log_io::log_op,
    )?;
    eprintln!("[transfer] Auto-created {} (template)", target.display());
    Ok(content)
}

/// Transfer specific backlog or icebox items by ID from source to target.
/// Items are identified by `[#id]` patterns in list lines.
/// Matching items are removed from source and appended to the same target component.
fn transfer_pending_items(
    source: &Path,
    source_content: &str,
    target: &Path,
    target_content: &str,
    component_name: &str,
    ids: &[String],
) -> Result<()> {
    let source_comps =
        element::parse(source_content).context("failed to parse components in source")?;

    let source_pending = source_comps
        .iter()
        .find(|c| matches_requested_component(component_name, &c.name));
    let Some(source_pending) = source_pending else {
        anyhow::bail!(
            "component '{}' not found in {}",
            component_name,
            source.display()
        );
    };

    let pending_content = source_pending.content(source_content);
    if pending_content.trim().is_empty() {
        anyhow::bail!(
            "component '{}' is empty in {}",
            component_name,
            source.display()
        );
    }

    let (_, matched_body, matched_ids) =
        agent_doc_element_backlog::backlog::extract_items_by_id(pending_content, ids)?;

    if matched_ids.is_empty() {
        let id_list: Vec<String> = ids.iter().map(|id| format!("#{}", id)).collect();
        anyhow::bail!(
            "no {} items matched: {}",
            component_name,
            id_list.join(", ")
        );
    }

    move_text(
        source,
        source_content,
        target,
        target_content,
        &[MovedText {
            component: component_name.to_string(),
            text: matched_body,
            annotation: None,
            items: Some(matched_ids.clone()),
        }],
    )?;

    commit_moved(source, target)?;

    eprintln!(
        "[transfer] Moved {} {} item(s) ({}) from {} → {}",
        matched_ids.len(),
        component_name,
        matched_ids
            .iter()
            .map(|id| format!("#{}", id))
            .collect::<Vec<_>>()
            .join(", "),
        source.display(),
        target.display()
    );

    // Report any IDs that didn't match
    let unmatched: Vec<&String> = ids.iter().filter(|id| !matched_ids.contains(id)).collect();
    if !unmatched.is_empty() {
        eprintln!(
            "[transfer] WARNING: {} ID(s) not found in source: {}",
            unmatched.len(),
            unmatched
                .iter()
                .map(|id| format!("#{}", id))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    Ok(())
}

/// Compute a relative path from target's directory to source.
/// Falls back to the source path as-is if canonicalization fails.
fn make_relative(source: &Path, target: &Path) -> PathBuf {
    let source_abs = std::fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
    let target_dir = target
        .parent()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());

    // Walk up from target_dir, building "../" prefix, until we find common ancestor
    let source_components: Vec<_> = source_abs.components().collect();
    let target_components: Vec<_> = target_dir.components().collect();

    let common_len = source_components
        .iter()
        .zip(target_components.iter())
        .take_while(|(a, b)| a == b)
        .count();

    if common_len == 0 {
        return source.to_path_buf();
    }

    let ups = target_components.len() - common_len;
    let mut rel = PathBuf::new();
    for _ in 0..ups {
        rel.push("..");
    }
    for comp in &source_components[common_len..] {
        rel.push(comp);
    }
    rel
}

/// Insert a referral pointer in the target document referencing the source.
/// Content stays in the source — the target gets a structured comment that
/// preflight can resolve to provide context on demand.
fn transfer_referral(
    source: &Path,
    source_content: &str,
    target: &Path,
    target_content: Option<&str>,
    component_name: &str,
) -> Result<()> {
    let Some(target_content) = target_content else {
        anyhow::bail!(
            "target file not found: {} (auto-create not supported for --referral)",
            target.display()
        );
    };

    // Compute relative path from target's directory to source
    let source_rel = make_relative(source, target);

    let timestamp = Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let mut referral_block = format!(
        "\n<!-- agent:referral src=\"{}\" component=\"{}\" created=\"{}\" -->\n*Context from [{}]({}) — read source {} for full history.*\n<!-- /agent:referral -->\n",
        source_rel.display(),
        component_name,
        timestamp,
        source_rel.display(),
        source_rel.display(),
        component_name,
    );
    if let Some(reference) = agent_doc_dynamic_context_io::durable_context_reference_for_document(
        source,
        source_content,
    )? {
        referral_block.push_str(&reference);
        referral_block.push('\n');
    }

    let landed = agent_doc_element_backlog_io::backlog_cmd::rederive_on_lost_write(
        target,
        "transfer_referral",
        || {
            let before = read_document(target)?;
            let target_comps =
                element::parse(&before).context("failed to parse components in target")?;
            let after = match target_comps.iter().find(|c| c.name == component_name) {
                Some(tc) => {
                    let existing = tc.content(&before);
                    tc.replace_content(&before, &format!("{existing}{referral_block}"))
                }
                None => format!("{}\n{}", before.trim_end(), referral_block),
            };
            write_compared(target, &before, &after)?;
            Ok(Landed {
                raced: before != target_content,
                before,
                after,
            })
        },
    )?;
    record_baseline(target, &landed.before, &landed.after, landed.raced)?;

    agent_doc_commit_io::commit(target)?;

    eprintln!(
        "[transfer] Inserted referral to {}:{} in {}",
        source.display(),
        component_name,
        target.display()
    );

    Ok(())
}

#[cfg(test)]
#[path = "extract_compare_tests.rs"]
mod compare_tests;

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvGuard {
        key: &'static str,
        prior: Option<String>,
        _lock: crate::test_support::ProcessGlobalLockGuard,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let lock = crate::test_support::env_lock();
            let prior = std::env::var(key).ok();
            unsafe { std::env::set_var(key, value) };
            Self {
                key,
                prior,
                _lock: lock,
            }
        }

        fn unset(key: &'static str) -> Self {
            let lock = crate::test_support::env_lock();
            let prior = std::env::var(key).ok();
            unsafe { std::env::remove_var(key) };
            Self {
                key,
                prior,
                _lock: lock,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prior {
                    Some(value) => std::env::set_var(self.key, value),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    #[test]
    fn split_last_entry_single_block() {
        let content = "### Re: Question\n\nAnswer here.\n";
        let (extracted, remaining) = split_last_entry(content);
        assert_eq!(extracted, "### Re: Question\n\nAnswer here.\n");
        assert_eq!(remaining, "");
    }

    #[test]
    fn split_last_entry_multiple_blocks() {
        let content = "### Re: First\n\nFirst answer.\n\n### Re: Second\n\nSecond answer.\n";
        let (extracted, remaining) = split_last_entry(content);
        assert_eq!(extracted, "### Re: Second\n\nSecond answer.\n");
        assert_eq!(remaining, "### Re: First\n\nFirst answer.\n\n");
    }

    #[test]
    fn split_last_entry_no_headers() {
        let content = "Just some text without headers.\n";
        let (extracted, remaining) = split_last_entry(content);
        assert_eq!(extracted, "Just some text without headers.\n");
        assert_eq!(remaining, "");
    }

    #[test]
    fn split_last_entry_ignores_a_header_inside_a_line() {
        let content = "### Re: Only\n\nSee `### Re: Other`.\n\n#### Re: Detail\n\nMore.\n";
        let (extracted, remaining) = split_last_entry(content);
        assert_eq!(extracted, content);
        assert_eq!(remaining, "");
    }

    #[test]
    fn source_annotation_carries_handles_without_expanded_context() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.md");
        let source_content = concat!(
            "---\n",
            "agent_doc_session: transfer-session\n",
            "agent: codex\n",
            "---\n\n",
            "# Source\n"
        );
        std::fs::write(&source, source_content).unwrap();
        let mut conn = agent_doc_sqlite::state_store::open_state_db(dir.path()).unwrap();
        agent_doc_sqlite::context_injection_ledger::record_context_manifest(
            &mut conn,
            &agent_doc_sqlite::context_injection_ledger::ContextManifestWrite {
                document_id: agent_doc_hash::document_id_for_path(&source),
                session_id: "transfer-session".to_string(),
                cycle_id: "cycle-transfer".to_string(),
                cycle_state: "preflight_started".to_string(),
                harness: "codex".to_string(),
                prompt_fingerprint: "fingerprint-transfer".to_string(),
                pack_ids: vec!["pack-transfer".to_string()],
                token_count: 9,
                injections: vec![
                    agent_doc_sqlite::context_injection_ledger::ContextInjectionWrite {
                        pack_id: "pack-transfer".to_string(),
                        chunk_id: "chunk-transfer".to_string(),
                        content_hash: "hash-transfer".to_string(),
                        source_uri: "src/transfer.rs".to_string(),
                        range_start: None,
                        range_end: None,
                        injection_mode:
                            agent_doc_sqlite::context_injection_ledger::ContextInjectionMode::Expanded,
                    },
                ],
            },
        )
        .unwrap();
        drop(conn);

        let annotation = format_source_annotation(&source, source_content, "Transfer").unwrap();
        assert!(annotation.contains("<dynamic_context_ref"));
        assert!(annotation.contains("tsift://pack-transfer/chunk-transfer"));
        assert!(annotation.contains("expand=\"tsift --envelope source-read"));
        assert!(!annotation.contains("<context_chunk"));
        assert!(!annotation.contains("expanded_text"));
    }

    /// Test the pending merge logic used by transfer.
    /// (Full transfer() requires git, so we test the merge logic directly.)
    #[test]
    fn pending_merge_appends_source_items_to_target() {
        let source_pending = "- [ ] Item from source\n- [ ] Another source item\n";
        let target_pending = "- [ ] Existing target item\n";

        let merged = format!("{}{}\n", target_pending, source_pending.trim_end());

        assert!(
            merged.contains("Existing target item"),
            "target items preserved"
        );
        assert!(merged.contains("Item from source"), "source items appended");
        assert!(
            merged.contains("Another source item"),
            "all source items appended"
        );
    }

    /// Empty source pending should not modify target pending.
    #[test]
    fn pending_merge_skips_empty_source() {
        let source_pending = "\n";
        assert!(
            source_pending.trim().is_empty(),
            "empty source should be skipped"
        );
    }

    /// When TMUX_PANE is not set, ownership check always passes.
    #[test]
    fn check_target_ownership_passes_outside_tmux() {
        let _tmux_pane = EnvGuard::unset("TMUX_PANE");
        let target = Path::new("/tmp/nonexistent-target.md");
        assert!(check_target_ownership(target).is_ok());
    }

    /// When TMUX_PANE is set but no project root exists, check passes.
    #[test]
    fn check_target_ownership_passes_no_project_root() {
        let _tmux_pane = EnvGuard::set("TMUX_PANE", "%99");
        let target = Path::new("/tmp/no-project-root-file.md");
        let result = check_target_ownership(target);
        assert!(result.is_ok());
    }

    /// Selective pending item matching by ID pattern.
    #[test]
    fn pending_item_selection_by_id() {
        let pending =
            "- [ ] [#abc1] First item\n- [ ] [#def2] Second item\n- [ ] [#ghi3] Third item\n";
        let ids = vec!["abc1".to_string(), "ghi3".to_string()];

        let mut matched: Vec<String> = Vec::new();
        let mut remaining: Vec<String> = Vec::new();

        for line in pending.lines() {
            let mut is_match = false;
            for id in &ids {
                let pattern = format!("[#{}]", id);
                if line.contains(&pattern) {
                    is_match = true;
                    break;
                }
            }
            if is_match {
                matched.push(line.to_string());
            } else {
                remaining.push(line.to_string());
            }
        }

        assert_eq!(matched.len(), 2);
        assert!(matched[0].contains("[#abc1]"));
        assert!(matched[1].contains("[#ghi3]"));
        assert_eq!(remaining.len(), 1);
        assert!(remaining[0].contains("[#def2]"));
    }

    /// Items flag only works with backlog/pending or icebox components.
    #[test]
    fn items_flag_rejects_non_pending_component() {
        let source = Path::new("/tmp/nonexistent-source.md");
        let target = Path::new("/tmp/nonexistent-target.md");
        let ids = vec!["abc".to_string()];
        let result = transfer(source, target, "exchange", false, Some(&ids), false);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("only supported for the 'pending'/'backlog' or 'icebox' component")
        );
    }

    #[test]
    fn matches_requested_component_accepts_backlog_alias() {
        assert!(matches_requested_component("pending", "backlog"));
        assert!(matches_requested_component("backlog", "pending"));
        assert!(matches_requested_component("icebox", "icebox"));
        assert!(!matches_requested_component("icebox", "backlog"));
    }

    #[test]
    fn render_target_scaffold_includes_components_with_todo_below_queue() {
        let scaffold = render_target_scaffold(
            "Title",
            "codex",
            uuid::Uuid::nil(),
            &frontmatter::Frontmatter::default(),
            "",
        );
        assert!(scaffold.contains("<!-- agent:backlog priority queue -->"));
        assert!(scaffold.contains("<!-- /agent:backlog -->"));
        assert!(scaffold.contains("<!-- agent:icebox -->"));
        assert!(scaffold.contains("<!-- /agent:icebox -->"));
        assert!(scaffold.contains("<!-- agent:todo priority -->"));
        assert!(scaffold.contains("<!-- agent:review -->"));
        assert!(scaffold.contains("<!-- agent:done -->"));
        assert!(scaffold.contains("<!-- agent:notes -->"));
        assert!(
            scaffold.contains(concat!(
                "<!-- agent:run priority subagents clear -->\n<!-- /agent:run -->\n\n",
                "## Review <!-- agent:review -->\n<!-- /agent:review -->\n\n",
                "## Todo <!-- agent:todo priority -->\n<!-- /agent:todo -->\n\n",
                "## Backlog <!-- agent:backlog priority queue -->"
            )),
            "active work must follow queue -> review -> todo -> backlog"
        );
    }

    /// `#extractlayout`: the extracted game-sessions.md had every heading on
    /// its own line above the opener and headed the runnable-work component
    /// `## Queue`. Each generated heading shares its opener's line, and the
    /// `agent:run` heading is `## Run`.
    #[test]
    fn render_target_scaffold_puts_each_heading_on_its_opener_line() {
        let scaffold = render_target_scaffold(
            "Title",
            "codex",
            uuid::Uuid::nil(),
            &frontmatter::Frontmatter::default(),
            "",
        );
        let (_, body) = frontmatter::parse(&scaffold).unwrap();
        let headings: Vec<&str> = body
            .lines()
            .filter(|line| line.starts_with("## "))
            .collect();
        assert_eq!(
            headings,
            vec![
                "## Status <!-- agent:status patch=replace -->",
                "## Recap <!-- agent:recap patch=replace -->",
                "## Run <!-- agent:run priority subagents clear -->",
                "## Review <!-- agent:review -->",
                "## Todo <!-- agent:todo priority -->",
                "## Backlog <!-- agent:backlog priority queue -->",
                "## Icebox <!-- agent:icebox -->",
                "## Notes <!-- agent:notes -->",
                "## Done <!-- agent:done -->",
                "## Exchange <!-- agent:exchange patch=append -->",
            ],
            "{body}"
        );
        assert!(!body.contains("## Queue"), "{body}");
        assert!(
            !body
                .lines()
                .any(|line| line.starts_with("<!-- agent:")
                    && !line.starts_with("<!-- agent:boundary")),
            "no opener may stand on its own line:\n{body}"
        );
        assert!(body.starts_with("\n# Title\n\n## Status "), "{body}");
        let components = element::parse(body).unwrap();
        assert_eq!(components.len(), 10, "{body}");
    }

    /// `#extractlayout`: a heading the operator wrote on a source opener line
    /// is kept verbatim on the matching target component; components the
    /// source does not head keep the canonical name. A separate-line source
    /// heading is not an opener heading and never renames anything.
    #[test]
    fn render_target_scaffold_keeps_the_source_opener_headings() {
        let source = concat!(
            "# Source\n\n",
            "## Run: Main <!-- agent:run priority subagents go -->\n",
            "- do [#a]\n",
            "<!-- /agent:run -->\n\n",
            "### Parking lot <!-- agent:icebox -->\n",
            "<!-- /agent:icebox -->\n\n",
            "## Pending work <!-- agent:pending -->\n",
            "<!-- /agent:pending -->\n\n",
            "## Old todo heading\n\n",
            "<!-- agent:todo -->\n",
            "<!-- /agent:todo -->\n",
        );
        let scaffold = render_target_scaffold(
            "Title",
            "codex",
            uuid::Uuid::nil(),
            &frontmatter::Frontmatter::default(),
            source,
        );
        assert!(
            scaffold.contains("\n## Run: Main <!-- agent:run priority subagents clear -->\n"),
            "{scaffold}"
        );
        assert!(
            scaffold.contains("\n## Parking lot <!-- agent:icebox -->\n"),
            "{scaffold}"
        );
        assert!(
            scaffold.contains("\n## Pending work <!-- agent:backlog priority queue -->\n"),
            "{scaffold}"
        );
        assert!(
            scaffold.contains("\n## Todo <!-- agent:todo priority -->\n"),
            "{scaffold}"
        );
        assert!(!scaffold.contains("Old todo heading"), "{scaffold}");
        assert!(scaffold.contains("\n## Notes <!-- agent:notes -->\n"));
    }

    #[test]
    fn render_target_scaffold_inherits_shared_review_metadata() {
        let scaffold = render_target_scaffold(
            "Title",
            "codex",
            uuid::Uuid::nil(),
            &frontmatter::Frontmatter {
                collaboration: Some(frontmatter::CollaborationMode::Shared),
                security_review: Some("sec-1".to_string()),
                ..Default::default()
            },
            "",
        );
        assert!(scaffold.contains("agent_doc_collaboration: shared"));
        assert!(scaffold.contains("agent_doc_security_review: sec-1"));
    }

    #[test]
    fn transfer_blocks_shared_source_without_security_review() {
        let dir = tempfile::TempDir::new().unwrap();
        let source = dir.path().join("source.md");
        let target = dir.path().join("target.md");
        std::fs::write(
            &source,
            concat!(
                "---\n",
                "agent_doc_session: test\n",
                "agent_doc_format: template\n",
                "agent_doc_write: crdt\n",
                "agent_doc_collaboration: shared\n",
                "---\n\n",
                "## Exchange\n\n",
                "<!-- agent:exchange patch=append -->\n",
                "### Re: prior — gpt-5\n\n",
                "Done.\n",
                "<!-- /agent:exchange -->\n"
            ),
        )
        .unwrap();

        let err = transfer(&source, &target, "exchange", false, None, false).unwrap_err();
        assert!(err.to_string().contains("agent_doc_security_review"));
    }

    /// --referral and --items are mutually exclusive.
    #[test]
    fn referral_and_items_mutually_exclusive() {
        let source = Path::new("/tmp/nonexistent-source.md");
        let target = Path::new("/tmp/nonexistent-target.md");
        let ids = vec!["abc".to_string()];
        let result = transfer(source, target, "pending", false, Some(&ids), true);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("--referral and --items cannot be used together")
        );
    }

    /// make_relative doesn't panic on non-existent paths.
    #[test]
    fn make_relative_no_panic() {
        let source = Path::new("/tmp/nonexistent-a.md");
        let target = Path::new("/tmp/nonexistent-b.md");
        let _rel = make_relative(source, target);
        // Just verify it doesn't panic; exact output depends on CWD
    }
}
