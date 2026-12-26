//! Compact archive file I/O adapters.
//!
//! The sibling exchange archive and response index are the durable project
//! database for compacted response cells. SQLite remains a rebuildable search
//! projection. A retained response is eligible for collection only after
//! [`record_exchange_archive_receipt`] proves the document, archive, and index
//! as exact blobs in one Git commit.

use agent_doc_markdown_ast::exchange_tree::{
    ExchangeNode, ExchangeNodeKind, ResponseTurnCellPolicy, is_compact_response_id,
    parse_exchange_nodes, response_id_from_heading, response_id_from_lookup_marker,
    response_lookup_id,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const EXCHANGE_ARCHIVE_SHARD_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_RESPONSE_ARCHIVE_SHARDS: usize = 32;
const ARCHIVE_HEADER: &str = "<!-- agent-doc-exchange-archive-v1 -->";
const INDEX_HEADER: &str = "<!-- agent-doc-response-index-v1 -->";
const ENTRY_PREFIX: &str = "<!-- agent-doc-response ";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseIndexEntry {
    /// Bracketed public id, for example `[#r-0123456789ab]`.
    pub response_id: String,
    /// Project-relative ordinary Markdown archive path.
    pub archive_path: String,
    /// Stable, unbracketed HTML anchor (`r-…`).
    pub anchor: String,
    /// Hash of the exact response node bytes, excluding the archive anchor.
    pub content_sha256: String,
    /// The action which last changed this locator (`moved`, `restored`,
    /// `reindexed`, or `indexed` for a present queue response projection). This action map is authoritative; commit trailers only
    /// accelerate candidate lookup.
    pub action: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeArchiveWrite {
    pub archive_path: PathBuf,
    pub index_path: PathBuf,
    pub entries: Vec<ResponseIndexEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeArchiveReceipt {
    pub commit: String,
    pub document_path: String,
    pub document_sha256: String,
    pub archive_path: String,
    pub archive_sha256: String,
    pub index_path: String,
    pub index_sha256: String,
    pub response_actions: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverySource {
    RetainedState,
    ResponseIndex,
    SqliteCache,
    GitTrailerCandidate,
    /// Compatibility recovery for response ids created before affected-id
    /// trailers and per-section index entries were available.
    GitHistoryCompatibility,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredResponse {
    pub source: RecoverySource,
    pub response_id: String,
    pub content: String,
    pub commit: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryChoice {
    Restore,
    DetachReference,
    ReplaceEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponseRecovery {
    Found(RecoveredResponse),
    NeedsEditorDecision {
        response_id: String,
        reason: String,
        choices: Vec<RecoveryChoice>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseLookupMetrics {
    pub route: &'static str,
    pub elapsed_micros: u128,
    pub git_candidates_checked: usize,
}

/// Stable sibling paths. The first archive is intentionally unsharded. The
/// shard helper specifies the deterministic dated policy for a later bounded
/// rollout; the v1 writer deliberately keeps one sibling archive.
pub fn response_index_path(doc: &Path) -> PathBuf {
    sibling_path(doc, "response-index")
}

pub fn exchange_archive_path(doc: &Path) -> PathBuf {
    sibling_path(doc, "exchange-archive")
}

pub fn exchange_archive_shard_path(doc: &Path, utc_timestamp: &str, current_len: u64) -> PathBuf {
    if current_len < EXCHANGE_ARCHIVE_SHARD_THRESHOLD_BYTES {
        return exchange_archive_path(doc);
    }
    let month = utc_timestamp.get(..7).unwrap_or("unknown");
    let stem = doc
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("session");
    doc.with_file_name(format!("{stem}.exchange-archive-{month}.md"))
}

fn sibling_path(doc: &Path, suffix: &str) -> PathBuf {
    // Commit and lookup operate in the document's real repository. Resolve an
    // existing document before deriving a sibling so a path reached through a
    // workspace symlink cannot place the archive/index outside its submodule.
    let doc = doc.canonicalize().unwrap_or_else(|_| doc.to_path_buf());
    let stem = doc
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("session");
    doc.with_file_name(format!("{stem}.{suffix}.md"))
}

fn anchor_for(response_id: &str) -> Result<String> {
    ensure!(
        is_compact_response_id(response_id),
        "invalid response id `{response_id}`"
    );
    Ok(response_id
        .trim_start_matches("[#")
        .trim_end_matches(']')
        .to_string())
}

fn document_response_nodes(content: &str) -> Vec<ExchangeNode> {
    let patch_exchange_bodies = archived_patch_exchange_bodies(content);
    let exchange_bodies = if patch_exchange_bodies.is_empty() {
        agent_doc_element::element::parse(content)
            .ok()
            .map(|components| {
                components
                    .into_iter()
                    .filter(|component| component.name == "exchange")
                    .map(|component| component.content(content))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        patch_exchange_bodies
    };
    let scopes = if exchange_bodies.is_empty() {
        vec![content]
    } else {
        exchange_bodies
    };
    scopes
        .into_iter()
        .flat_map(parse_exchange_nodes)
        .filter(|node| matches!(node.kind, ExchangeNodeKind::Response { .. }))
        .collect()
}

fn response_nodes(content: &str) -> Vec<(String, String)> {
    response_nodes_with_fallback(content, None)
}

fn archived_patch_exchange_bodies(content: &str) -> Vec<&str> {
    const OPEN: &str = "<!-- patch:exchange";
    const CLOSE: &str = "<!-- /patch:exchange -->";
    let mut bodies = Vec::new();
    let mut cursor = 0usize;
    while let Some(relative_open) = content[cursor..].find(OPEN) {
        let open = cursor + relative_open;
        if open != 0 && content.as_bytes().get(open - 1) != Some(&b'\n') {
            cursor = open + OPEN.len();
            continue;
        }
        let Some(relative_open_end) = content[open..].find("-->") else {
            break;
        };
        let mut body_start = open + relative_open_end + 3;
        if content[body_start..].starts_with("\r\n") {
            body_start += 2;
        } else if content.as_bytes().get(body_start) == Some(&b'\n') {
            body_start += 1;
        }
        let Some(relative_close) = content[body_start..].find(CLOSE) else {
            break;
        };
        let close = body_start + relative_close;
        if close == 0 || content.as_bytes().get(close - 1) == Some(&b'\n') {
            bodies.push(&content[body_start..close]);
        }
        cursor = close + CLOSE.len();
    }
    bodies
}

fn response_nodes_with_fallback(
    content: &str,
    fallback_response_id: Option<&str>,
) -> Vec<(String, String)> {
    // A committed-response restore archives the retained patch envelope. Its
    // recap and closeout directives are not part of the response checksum.
    // When a locator owns the frame, prefer the exact bounded patch payload;
    // ordinary live-document parsing continues to use agent elements below.
    let patch_exchange_bodies = if fallback_response_id.is_some() {
        archived_patch_exchange_bodies(content)
    } else {
        Vec::new()
    };
    let exchange_bodies = if patch_exchange_bodies.is_empty() {
        agent_doc_element::element::parse(content)
            .ok()
            .map(|components| {
                components
                    .into_iter()
                    .filter(|component| component.name == "exchange")
                    .map(|component| component.content(content))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        patch_exchange_bodies
    };
    let scopes = if exchange_bodies.is_empty() {
        vec![content]
    } else {
        exchange_bodies
    };
    let fallback_response_id = fallback_response_id.unwrap_or_default().to_string();
    scopes
        .into_iter()
        .flat_map(|inner| {
            let fallback_response_id = fallback_response_id.clone();
            parse_exchange_nodes(inner)
                .into_iter()
                .filter(|node| matches!(node.kind, ExchangeNodeKind::Response { .. }))
                .map(move |node| {
                    let policy =
                        ResponseTurnCellPolicy::from_response_nodes(std::slice::from_ref(&node));
                    let explicit_response_id = node.lines.iter().find_map(|line| {
                        response_id_from_lookup_marker(line.trim())
                            .or_else(|| response_id_from_heading(line.trim()))
                    });
                    (
                        if let Some(response_id) = explicit_response_id {
                            response_id.to_string()
                        } else if !fallback_response_id.is_empty() {
                            fallback_response_id.clone()
                        } else {
                            response_lookup_id(inner, &policy)
                        },
                        node.render(),
                    )
                })
        })
        .filter(|(response_id, body)| !response_id.is_empty() && !body.trim().is_empty())
        .collect()
}

/// Response ids owned by response sections in `content`.
///
/// Unlike [`extract_response_reference_ids`], this derives ids from the
/// response cells themselves. It is used when a durable retained closeout must
/// prove that a projected backlink belongs to the exact response still waiting
/// to materialize.
pub fn response_ids_in_content(content: &str) -> BTreeSet<String> {
    response_nodes(content)
        .into_iter()
        .map(|(response_id, _)| response_id)
        .collect()
}

/// Every response identity that a retained response body can durably own.
///
/// Current responses own one id per response section. Responses captured by
/// older projections can also have a single aggregate turn id, so retained
/// closeout recovery accepts that compatibility identity without teaching the
/// response index to create new aggregate entries.
pub fn retained_response_ids_in_content(content: &str) -> BTreeSet<String> {
    let mut response_ids = response_ids_in_content(content);
    let aggregate = ResponseTurnCellPolicy::from_response(Some(content));
    if !aggregate.response_id().is_empty() {
        response_ids.insert(aggregate.response_id().to_string());
    }
    response_ids
}

fn terminal_response_cells(content: &str) -> Vec<(String, String, String)> {
    let patch_exchange_bodies = archived_patch_exchange_bodies(content);
    let legacy_patch_response_ids = if patch_exchange_bodies.is_empty() {
        Vec::new()
    } else {
        response_nodes(content)
            .into_iter()
            .map(|(response_id, _)| response_id)
            .collect::<Vec<_>>()
    };
    let scopes = if patch_exchange_bodies.is_empty() {
        vec![content]
    } else {
        patch_exchange_bodies
    };
    let mut cells = Vec::new();
    let mut response_ordinal = 0usize;
    for inner in scopes {
        let nodes = parse_exchange_nodes(inner);
        for (index, node) in nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| matches!(node.kind, ExchangeNodeKind::Response { .. }))
        {
            let policy = ResponseTurnCellPolicy::from_response_nodes(std::slice::from_ref(node));
            // Retained patch envelopes historically derived their public id
            // from the whole envelope. Preserve that durable id while hashing
            // only the bounded exchange payload.
            let response_id = legacy_patch_response_ids
                .get(response_ordinal)
                .cloned()
                .unwrap_or_else(|| response_lookup_id(inner, &policy));
            response_ordinal += 1;
            let response = node.render();
            let prompt = index
                .checked_sub(1)
                .and_then(|previous| nodes.get(previous))
                .filter(|node| matches!(node.kind, ExchangeNodeKind::Prompt))
                .map(|node| node.render())
                .unwrap_or_default();
            let cell = format!("{prompt}{response}");
            if !response_id.is_empty() && !response.trim().is_empty() {
                cells.push((response_id, response, cell));
            }
        }
    }
    cells
}

/// Append complete terminal prompt/response cells to the one ordinary Markdown
/// sibling archive and atomically replace its compact response-id index. Cell
/// bytes are copied verbatim; anchors are archive framing and never inserted
/// into a prompt or response.
pub fn write_exchange_archive(doc: &Path, archived_exchange: &str) -> Result<ExchangeArchiveWrite> {
    let nodes = terminal_response_cells(archived_exchange);
    ensure!(
        !nodes.is_empty(),
        "exchange compact selected no complete terminal response cells"
    );
    let root = project_root(doc)?;
    let archive_path = exchange_archive_path(doc);
    let index_path = response_index_path(doc);
    let archive_rel = relative_slash(&root, &archive_path)?;

    let mut archive = match std::fs::read_to_string(&archive_path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => format!(
            "# Exchange archive for `{}`\n\n{}\n\n",
            doc.file_name()
                .and_then(|v| v.to_str())
                .unwrap_or("session.md"),
            ARCHIVE_HEADER,
        ),
        Err(error) => {
            return Err(error).with_context(|| format!("read {}", archive_path.display()));
        }
    };
    let mut entries = parse_response_index_file(&index_path)?;
    // `#archivedupid`: the checksums each response id already proves in this
    // archive. Several terminal cells can claim one id (repeated `**Response
    // [#id]**` projections, a revised re-materialization). Every claimant's
    // bytes must land in the archive, because compaction removes them from the
    // live document, and the index must only name bytes the archive holds.
    // The 2026-11-03 `agent-doc-bugs.md` wedge skipped every claimant after the
    // first (its anchor already existed) yet re-pointed the index at the LAST
    // claimant's checksum: the bytes vanished and session-check failed
    // `archive checksum proof failed` forever.
    let mut archived = archive_response_checksums(&archive);
    let mut changed = false;
    for (response_id, response, cell) in nodes {
        let anchor = anchor_for(&response_id)?;
        let anchor_marker = format!("<a id=\"{anchor}\"></a>");
        let checksum = agent_doc_hash::content_hash(&response);
        let already_archived = archived
            .get(&response_id)
            .is_some_and(|checksums| checksums.contains(&checksum));
        if !already_archived {
            append_archived_cell(&mut archive, &response_id, &anchor_marker, &cell);
            archived
                .entry(response_id.clone())
                .or_default()
                .insert(checksum.clone());
            changed = true;
        }
        // An existing locator whose bytes the archive still proves keeps its
        // checksum when a different claimant of the same id arrives: the first
        // proven body stays canonical and the later claimant is preserved
        // (unanchored) beside it. Re-archiving identical bytes refreshes the
        // locator exactly as before.
        let keep_existing = entries.get(&response_id).is_some_and(|existing| {
            existing.content_sha256 != checksum
                && existing.archive_path == archive_rel
                && archived
                    .get(&response_id)
                    .is_some_and(|checksums| checksums.contains(&existing.content_sha256))
        });
        if keep_existing {
            continue;
        }
        entries.insert(
            response_id.clone(),
            ResponseIndexEntry {
                response_id,
                archive_path: archive_rel.clone(),
                anchor,
                content_sha256: checksum,
                action: "moved".to_string(),
            },
        );
    }
    if changed || !archive_path.exists() {
        atomic_write(&archive_path, archive.as_bytes())?;
    }
    let rendered_index = render_response_index(doc, entries.values());
    if std::fs::read_to_string(&index_path).ok().as_deref() != Some(rendered_index.as_str()) {
        atomic_write(&index_path, rendered_index.as_bytes())?;
    }
    Ok(ExchangeArchiveWrite {
        archive_path,
        index_path,
        entries: entries.into_values().collect(),
    })
}

/// Append one terminal cell to the archive. A prompt-shaped delimiter makes
/// the preceding H3 response terminate according to the exchange parser before
/// archive framing begins, so reparsing the archive yields the byte-identical
/// response node whose checksum was indexed, even after many cells have been
/// appended. The HTML anchor is written once per id; a later claimant of the
/// same id is framed by its locator line only.
fn append_archived_cell(archive: &mut String, response_id: &str, anchor_marker: &str, cell: &str) {
    if !archive.ends_with('\n') {
        archive.push('\n');
    }
    archive.push_str(&format!("❯ Archived response locator {response_id}\n\n"));
    if !archive.contains(anchor_marker) {
        archive.push_str(anchor_marker);
        archive.push('\n');
    }
    archive.push_str(cell);
    if !archive.ends_with('\n') {
        archive.push('\n');
    }
}

/// Visit the exact response bodies an archive can prove. A historical locator
/// may bind an index entry to a cell carrying a different visible response
/// stamp. Keep both identities when the locator has its own matching anchor
/// and bounds one response. Callers must still match the expected checksum.
fn visit_archive_responses<B>(
    archive: &str,
    mut visit: impl FnMut(&str, String) -> ControlFlow<B>,
) -> ControlFlow<B> {
    const LOCATOR: &str = "❯ Archived response locator ";
    let starts = archive
        .match_indices(LOCATOR)
        .filter_map(|(start, _)| {
            (start == 0 || archive.as_bytes().get(start - 1) == Some(&b'\n')).then_some(start)
        })
        .collect::<Vec<_>>();
    let prefix_end = starts.first().copied().unwrap_or(archive.len());
    for (response_id, body) in response_nodes(&archive[..prefix_end]) {
        visit(&response_id, body)?;
    }
    // The archive is append-only and each response cell is framed by a
    // prompt-shaped locator. Parse one frame at a time instead of feeding the
    // exchange parser thousands of nodes in one growing scope; this preserves
    // full-index checksum validation while making the scan streaming/linear
    // (`#archiveframedstreamverify`).
    let locator_id = |start: usize| {
        let value = &archive[start + LOCATOR.len()..];
        value.lines().next().unwrap_or_default()
    };
    let mut index = 0usize;
    while index < starts.len() {
        let start = starts[index];
        // Historical recovery could append several prompt/response revisions
        // behind the same locator before the terminal response-id marker. The
        // exchange parser resolves that marker across the whole same-locator
        // run, so keep such a run together while still streaming independent
        // archive cells (`#archiveframedstreamverify`).
        let id = locator_id(start);
        let mut next = index + 1;
        while next < starts.len() && locator_id(starts[next]) == id {
            next += 1;
        }
        let end = starts.get(next).copied().unwrap_or(archive.len());
        let responses = response_nodes_with_fallback(&archive[start..end], Some(id));
        if let Ok(anchor) = anchor_for(id) {
            let anchor_marker = format!("<a id=\"{anchor}\"></a>");
            for frame_index in index..next {
                let frame_start = starts[frame_index];
                let frame_end = starts
                    .get(frame_index + 1)
                    .copied()
                    .unwrap_or(archive.len());
                let frame = &archive[frame_start..frame_end];
                let first_content = frame.lines().skip(1).find(|line| !line.trim().is_empty());
                if first_content != Some(anchor_marker.as_str()) {
                    continue;
                }
                let framed_responses;
                let frame_cells = if next == index + 1 {
                    responses.as_slice()
                } else {
                    framed_responses = response_nodes_with_fallback(frame, Some(id));
                    framed_responses.as_slice()
                };
                if let [(cell_id, body)] = frame_cells
                    && cell_id != id
                {
                    visit(id, body.clone())?;
                }
            }
        }
        for (response_id, body) in responses {
            visit(&response_id, body)?;
        }
        index = next;
    }
    ControlFlow::Continue(())
}

type ArchiveResponseChecksums = BTreeMap<String, BTreeSet<String>>;

/// Every checksum each response id proves in `archive`. An id may own several
/// archived bodies (see `#archivedupid`).
fn archive_response_checksums(archive: &str) -> ArchiveResponseChecksums {
    let mut checksums = ArchiveResponseChecksums::new();
    let _: ControlFlow<()> = visit_archive_responses(archive, |id, body| {
        checksums
            .entry(id.to_owned())
            .or_default()
            .insert(agent_doc_hash::content_hash(&body));
        ControlFlow::Continue(())
    });
    checksums
}

fn render_response_index<'a>(
    doc: &Path,
    entries: impl IntoIterator<Item = &'a ResponseIndexEntry>,
) -> String {
    let mut out = format!(
        "# Response index for `{}`\n\n{}\n\n",
        doc.file_name()
            .and_then(|v| v.to_str())
            .unwrap_or("session.md"),
        INDEX_HEADER,
    );
    for entry in entries {
        out.push_str(&format!(
            "{}id=\"{}\" path=\"{}\" anchor=\"{}\" sha256=\"{}\" action=\"{}\" -->\n",
            ENTRY_PREFIX,
            entry.response_id,
            entry.archive_path,
            entry.anchor,
            entry.content_sha256,
            entry.action,
        ));
        out.push_str(&format!(
            "- {} → [`{}#{}`]({}#{})\n",
            entry.response_id, entry.archive_path, entry.anchor, entry.archive_path, entry.anchor,
        ));
    }
    out
}

pub fn parse_response_index_file(path: &Path) -> Result<BTreeMap<String, ResponseIndexEntry>> {
    let content = match std::fs::read_to_string(path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    parse_response_index(&content)
}

pub fn parse_response_index(content: &str) -> Result<BTreeMap<String, ResponseIndexEntry>> {
    let mut entries = BTreeMap::new();
    for line in content
        .lines()
        .filter(|line| line.starts_with(ENTRY_PREFIX))
    {
        let attrs = parse_attrs(
            line.trim_start_matches(ENTRY_PREFIX)
                .trim_end_matches("-->")
                .trim(),
        );
        let response_id = required_attr(&attrs, "id")?;
        let entry = ResponseIndexEntry {
            response_id: response_id.clone(),
            archive_path: required_attr(&attrs, "path")?,
            anchor: required_attr(&attrs, "anchor")?,
            content_sha256: required_attr(&attrs, "sha256")?,
            action: required_attr(&attrs, "action")?,
        };
        ensure!(
            is_compact_response_id(&response_id),
            "invalid indexed response id `{response_id}`"
        );
        entries.insert(response_id, entry);
    }
    Ok(entries)
}

fn parse_attrs(value: &str) -> BTreeMap<String, String> {
    value
        .split_whitespace()
        .filter_map(|field| field.split_once('='))
        .map(|(key, value)| (key.to_string(), value.trim_matches('"').to_string()))
        .collect()
}

fn required_attr(attrs: &BTreeMap<String, String>, key: &str) -> Result<String> {
    attrs
        .get(key)
        .cloned()
        .with_context(|| format!("response index entry missing `{key}`"))
}

/// Paths that must be staged with the live document. The returned set is
/// deterministic and contains only existing sibling archive/index files.
pub fn response_archive_commit_paths(doc: &Path) -> Result<Vec<PathBuf>> {
    let index_path = response_index_path(doc);
    if !index_path.exists() {
        return Ok(Vec::new());
    }
    let root = project_root(doc)?;
    let entries = parse_response_index_file(&index_path)?;
    let mut paths = BTreeSet::from([index_path]);
    for entry in entries.values() {
        let path = root.join(&entry.archive_path);
        ensure!(
            path.exists(),
            "response index points to missing archive {}",
            path.display()
        );
        paths.insert(path);
    }
    Ok(paths.into_iter().collect())
}

/// Verify that every response-id reference resolves either to a live response
/// cell or to the durable sibling index. This is the shared compaction and
/// session-check orphan guard.
pub fn dangling_response_references(doc: &Path, content: &str) -> Result<Vec<String>> {
    dangling_response_references_with_pins(doc, content, std::iter::empty())
}

pub fn dangling_response_references_with_pins(
    doc: &Path,
    content: &str,
    pinned: impl IntoIterator<Item = String>,
) -> Result<Vec<String>> {
    // A present structured queue projection is its own response evidence
    // (`#respindexorphan`); only a reference whose projection is gone needs
    // the tracked index.
    let mut live = response_nodes(content)
        .into_iter()
        .map(|(id, _)| id)
        .collect::<BTreeSet<_>>();
    live.extend(present_inline_response_ids(content));
    let mut refs = extract_response_reference_ids(content);
    refs.extend(pinned);
    let indexed_candidates = indexed_response_ids(doc)?;
    let candidate_resolved = live
        .union(&indexed_candidates)
        .cloned()
        .collect::<BTreeSet<_>>();
    let raw_dangling = refs
        .difference(&candidate_resolved)
        .cloned()
        .collect::<Vec<_>>();
    // The tracked index cannot possibly prove these ids. Several simultaneous
    // misses are already a terminal corruption result, so return it before
    // parsing and hashing a multi-megabyte archive whose unrelated entries
    // cannot change the answer.
    if raw_dangling.len() > 1 {
        return Ok(raw_dangling);
    }
    let indexed = verified_indexed_response_ids(doc)?;
    let resolved = live.union(&indexed).cloned().collect::<BTreeSet<_>>();
    let mut dangling = refs.difference(&resolved).cloned().collect::<Vec<_>>();
    // Compatibility history is a narrow single-id bridge for documents from
    // before the response index existed. Multiple simultaneous orphans are a
    // corruption signal, not five independent legacy migrations: fail closed
    // immediately instead of serializing several expensive whole-history
    // pickaxe scans on the session-check/hook path.
    if dangling.len() > 1 {
        return Ok(dangling);
    }
    dangling.retain(|response_id| {
        let Some(compatibility) = compatibility_git_history_response(doc, response_id)
            .ok()
            .flatten()
        else {
            return true;
        };
        let Some(historical_summary) = compatibility.inline_summary.as_deref() else {
            return false;
        };
        let current_summaries = inline_response_summaries(content, response_id);
        !current_summaries.is_empty() && current_summaries.as_slice() != [historical_summary]
    });
    Ok(dangling)
}

fn verified_indexed_response_ids(doc: &Path) -> Result<BTreeSet<String>> {
    let index = parse_response_index_file(&response_index_path(doc))?;
    let root = project_root(doc)?;
    let mut indexed = BTreeSet::new();
    let mut archive_proofs = BTreeMap::<String, ArchiveResponseChecksums>::new();
    for entry in index.values() {
        if !archive_proofs.contains_key(&entry.archive_path) {
            let archive =
                std::fs::read_to_string(root.join(&entry.archive_path)).with_context(|| {
                    format!(
                        "response index points to unreadable archive {}",
                        entry.archive_path
                    )
                })?;
            archive_proofs.insert(
                entry.archive_path.clone(),
                archive_response_checksums(&archive),
            );
        }
        verify_archive_entry(doc, entry, &archive_proofs[&entry.archive_path])?;
        indexed.insert(entry.response_id.clone());
    }
    Ok(indexed)
}

fn verify_archive_entry(
    doc: &Path,
    entry: &ResponseIndexEntry,
    checksums: &ArchiveResponseChecksums,
) -> Result<()> {
    ensure!(
        checksums
            .get(&entry.response_id)
            .is_some_and(|checksums| checksums.contains(&entry.content_sha256)),
        "{}",
        unproven_archive_entry_message(doc, entry),
    );
    Ok(())
}

/// The refusal for an index entry whose checksum names bytes its archive does
/// not hold. It names the self-heal that restores those bytes from Git history
/// (`#archivedupid`) instead of leaving the document wedged with no exit.
fn unproven_archive_entry_message(doc: &Path, entry: &ResponseIndexEntry) -> String {
    format!(
        "archive checksum proof failed for {id}: {index} names sha256 {sha} but {archive} holds no {id} response with those bytes. \
`agent-doc session-check` is read-only. Use `agent-doc repair {doc} --session-check-heal` to restore exact bytes when bounded document history proves the checksum. \
When history cannot prove it, this index entry needs an explicit restore, detach, or replace decision",
        id = entry.response_id,
        index = response_index_path(doc).display(),
        sha = entry.content_sha256,
        archive = entry.archive_path,
        doc = doc.display(),
    )
}

/// Bound for [`restore_unproven_response_index_entries_from_git`]: commits of
/// the document scanned for the bytes an unproven index entry names.
pub const MAX_UNPROVEN_ENTRY_HISTORY_COMMITS: usize = 256;
const MAX_UNPROVEN_INDEX_ENTRIES: usize = 64;

/// `#archivedupid` self-heal: append to the archive the exact response bytes
/// an index entry names but its archive does not hold, recovered from the
/// document's own Git history.
///
/// A candidate is accepted only when a terminal response cell for that id in a
/// committed version of the document hashes to the indexed checksum, so the
/// repair can only restore bytes the index already committed to; it never
/// re-points a checksum. The session document is not touched. Returns the ids
/// whose proof was restored; entries without a checksum-matching candidate are
/// left for [`verified_indexed_response_ids`] to refuse with the recovery path.
pub fn restore_unproven_response_index_entries_from_git(doc: &Path) -> Result<Vec<String>> {
    let Some(plan) = plan_unproven_response_index_restoration(doc)? else {
        return Ok(Vec::new());
    };
    let root = project_root(doc)?;
    let touched = plan
        .restored
        .iter()
        .map(|(path, _)| path.clone())
        .collect::<BTreeSet<_>>();
    for path in touched {
        atomic_write(&root.join(&path), plan.archives[&path].as_bytes())?;
        if let Err(error) = agent_doc_sqlite::archive_index::index_archive(doc, &root.join(&path)) {
            eprintln!(
                "[archive] warning: rebuildable SQLite archive index update failed for {path}: {error}"
            );
        }
    }
    Ok(plan.restored.into_iter().map(|(_, id)| id).collect())
}

/// Read-only half of [`restore_unproven_response_index_entries_from_git`]: the
/// response ids whose archive proof that self-heal WOULD restore from Git
/// history, without writing any archive (`#sessioncheckread`). A status check
/// reports these and names the explicit repair instead of applying it.
pub fn unproven_response_index_entries_restorable_from_git(doc: &Path) -> Result<Vec<String>> {
    Ok(plan_unproven_response_index_restoration(doc)?
        .map(|plan| plan.restored.into_iter().map(|(_, id)| id).collect())
        .unwrap_or_default())
}

/// The archive bytes an unproven-entry restoration would write, keyed by
/// archive path, plus the `(archive_path, response_id)` pairs it restores.
struct UnprovenIndexRestorationPlan {
    archives: BTreeMap<String, String>,
    restored: Vec<(String, String)>,
}

fn plan_unproven_response_index_restoration(
    doc: &Path,
) -> Result<Option<UnprovenIndexRestorationPlan>> {
    let index_path = response_index_path(doc);
    if !index_path.exists() {
        return Ok(None);
    }
    let root = project_root(doc)?;
    let index = parse_response_index_file(&index_path)?;
    let mut archives = BTreeMap::<String, String>::new();
    for entry in index.values() {
        if !archives.contains_key(&entry.archive_path) {
            let Ok(archive) = std::fs::read_to_string(root.join(&entry.archive_path)) else {
                continue;
            };
            archives.insert(entry.archive_path.clone(), archive);
        }
    }
    let mut proofs = archives
        .iter()
        .map(|(path, archive)| (path.clone(), archive_response_checksums(archive)))
        .collect::<BTreeMap<_, _>>();
    let unproven = index
        .values()
        .filter(|entry| {
            proofs.get(&entry.archive_path).is_some_and(|proof| {
                !proof
                    .get(&entry.response_id)
                    .is_some_and(|checksums| checksums.contains(&entry.content_sha256))
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    if unproven.is_empty() {
        return Ok(None);
    }
    ensure!(
        unproven.len() <= MAX_UNPROVEN_INDEX_ENTRIES,
        "response index has {} unproven entries; bounded history recovery limit is {}",
        unproven.len(),
        MAX_UNPROVEN_INDEX_ENTRIES,
    );
    let document_rel = relative_slash(&root, &doc.canonicalize().unwrap_or(doc.to_path_buf()))?;
    let commits = git_stdout(
        &root,
        &[
            "log",
            "--format=%H",
            &format!("-n{MAX_UNPROVEN_ENTRY_HISTORY_COMMITS}"),
            "--",
            &document_rel,
        ],
    )
    .unwrap_or_default();
    let mut wanted = unproven
        .iter()
        .map(|entry| {
            (
                (entry.response_id.clone(), entry.content_sha256.clone()),
                entry,
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut restored = Vec::new();
    for commit in commits.lines().filter(|line| !line.trim().is_empty()) {
        if wanted.is_empty() {
            break;
        }
        let Ok(content) = head_blob(&root, commit, &document_rel) else {
            continue;
        };
        for (response_id, response, cell) in terminal_response_cells(&content) {
            let key = (response_id.clone(), agent_doc_hash::content_hash(&response));
            let Some(entry) = wanted.remove(&key) else {
                continue;
            };
            let archive = archives
                .get_mut(&entry.archive_path)
                .expect("unproven entries only come from readable archives");
            let anchor_marker = format!("<a id=\"{}\"></a>", entry.anchor);
            append_archived_cell(archive, &response_id, &anchor_marker, &cell);
            proofs
                .get_mut(&entry.archive_path)
                .expect("proofs mirror archives")
                .entry(response_id.clone())
                .or_default()
                .insert(key.1);
            restored.push((entry.archive_path.clone(), response_id));
        }
    }
    if restored.is_empty() {
        return Ok(None);
    }
    Ok(Some(UnprovenIndexRestorationPlan { archives, restored }))
}

/// Render only response bodies not pinned by authoritative decision evidence.
/// Archive bytes are never rewritten; this view is solely a retained-state GC
/// input after the Git durability receipt verifies.
pub fn unpinned_response_content(archive: &str, pinned: &BTreeSet<String>) -> String {
    response_nodes(archive)
        .into_iter()
        .filter(|(response_id, _)| !pinned.contains(response_id))
        .map(|(_, body)| body)
        .collect()
}

pub fn ensure_no_dangling_response_references(doc: &Path, content: &str) -> Result<()> {
    let dangling = dangling_response_references(doc, content)?;
    ensure!(
        dangling.is_empty(),
        "response index would orphan referenced response id(s): {}",
        dangling.into_iter().collect::<Vec<_>>().join(", ")
    );
    Ok(())
}

pub fn extract_response_ids(content: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = content;
    while let Some(start) = rest.find("[#r-") {
        rest = &rest[start..];
        let Some(end) = rest.find(']') else { break };
        let candidate = &rest[..=end];
        if is_compact_response_id(candidate) {
            out.insert(candidate.to_string());
        }
        rest = &rest[end + 1..];
    }
    out
}

/// Response ids that carry durable evidence semantics in a session document.
///
/// Canonical ids shown in prose, fenced examples, or inline code are ordinary
/// documentation and must not become archive obligations. Evidence references
/// use one of the binary-owned projection shapes (response annotation, visible
/// response row/details, or the legacy `%% response … %%` child), and only
/// the id in that shape's own slot ([`structural_response_reference_ids`]).
/// A `> ` quoted line and other ids on a reference line are prose: a
/// hand-back that quotes ids of trees deleted as safe to delete never pins
/// them. Decision pins are supplied separately by the decision registry.
pub fn extract_response_reference_ids(content: &str) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    let mut fence: Option<String> = None;
    for raw_line in content.lines() {
        let trimmed = raw_line.trim_start();
        let fence_marker = trimmed
            .strip_prefix("```")
            .map(|_| "```")
            .or_else(|| trimmed.strip_prefix("~~~").map(|_| "~~~"));
        if let Some(marker) = fence_marker {
            if fence.as_deref() == Some(marker) {
                fence = None;
            } else if fence.is_none() {
                fence = Some(marker.to_string());
            }
            continue;
        }
        if fence.is_some() {
            continue;
        }

        let visible = strip_inline_code(raw_line);
        // A `> ` line quotes text (a worker hand-back, a queue prompt, a
        // report) in `agent:exchange`; ids it mentions are prose, never a
        // binary-written backlink that pins a response.
        if visible.trim_start().starts_with('>') {
            continue;
        }
        refs.extend(structural_response_reference_ids(&visible));
        let mut attributes = visible.as_str();
        const RESPONSE_ATTRIBUTE: &str = "data-agent-doc-response-id=\"";
        while let Some(start) = attributes.find(RESPONSE_ATTRIBUTE) {
            let value = &attributes[start + RESPONSE_ATTRIBUTE.len()..];
            let Some(end) = value.find('"') else { break };
            let candidate = format!("[#{}]", &value[..end]);
            if is_compact_response_id(&candidate) {
                refs.insert(candidate);
            }
            attributes = &value[end + 1..];
        }
    }
    refs
}

/// The response ids `line` names in one of the binary-written reference
/// shapes, and only the id in that shape's own slot:
///
/// - the response item `**Response [#r-…]**` or legacy `**Response [#r-…]:** …`
///   as the line's own content (optionally a list item);
/// - a struck row's `response: [#r-…]` annotation;
/// - the legacy `%% response [#r-…] %%` child;
/// - the id an exchange `### Re:` response heading carries at its end
///   (`annotate_response_heading` appends it there, before a strike or
///   ` (HEAD)`).
///
/// Any other id on the same line is prose: a heading or prompt that quotes a
/// queue item mentioning `**Response [#r-…]**` blocks and three ids pins none
/// of them.
fn structural_response_reference_ids(line: &str) -> BTreeSet<String> {
    fn compact_id_at(text: &str) -> Option<&str> {
        let end = text.strip_prefix("[#r-")?.find(']')? + "[#r-".len();
        let candidate = &text[..=end];
        is_compact_response_id(candidate).then_some(candidate)
    }

    let mut ids = BTreeSet::new();
    let trimmed = line.trim();
    let content = trimmed.strip_prefix("- ").unwrap_or(trimmed).trim_start();
    if let Some(rest) = content.strip_prefix("**Response ")
        && let Some(id) = compact_id_at(rest)
        && (rest[id.len()..].starts_with("**") || rest[id.len()..].starts_with(":**"))
    {
        ids.insert(id.to_string());
    }
    for prefix in ["response: ", "%% response "] {
        let mut rest = line;
        while let Some(start) = rest.find(prefix) {
            rest = &rest[start + prefix.len()..];
            if let Some(id) = compact_id_at(rest) {
                ids.insert(id.to_string());
            }
        }
    }
    if let Some(heading) = trimmed.strip_prefix("### ")
        && heading
            .strip_prefix("~~")
            .unwrap_or(heading)
            .starts_with("Re:")
    {
        let mut tail = trimmed;
        if let Some(head) = tail.strip_suffix("(HEAD)") {
            tail = head.trim_end();
        }
        if let Some(unstruck) = tail.strip_suffix("~~") {
            tail = unstruck.trim_end();
        }
        if let Some(start) = tail.rfind("[#r-")
            && let Some(id) = compact_id_at(&tail[start..])
            && id.len() == tail.len() - start
        {
            ids.insert(id.to_string());
        }
    }
    ids
}

fn strip_inline_code(line: &str) -> String {
    let mut visible = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut delimiter_width = 0usize;
    while let Some(character) = chars.next() {
        if character != '`' {
            if delimiter_width == 0 {
                visible.push(character);
            }
            continue;
        }
        let mut width = 1usize;
        while chars.peek() == Some(&'`') {
            chars.next();
            width += 1;
        }
        if delimiter_width == 0 {
            delimiter_width = width;
        } else if delimiter_width == width {
            delimiter_width = 0;
        }
    }
    visible
}

/// Generic trailer API. Decision ids are supplied by the decision-registry
/// owner; this archive layer deliberately does not invent that parser.
pub fn append_affected_id_trailers(
    message: &str,
    document_path: &str,
    response_ids: impl IntoIterator<Item = String>,
    decision_ids: impl IntoIterator<Item = String>,
) -> String {
    let responses = response_ids.into_iter().collect::<BTreeSet<_>>();
    let decisions = decision_ids.into_iter().collect::<BTreeSet<_>>();
    let mut out = message.trim_end().to_string();
    out.push_str("\n\n");
    out.push_str(&format!("Agent-Doc-Document: {document_path}\n"));
    for response_id in responses {
        out.push_str(&format!(
            "Agent-Doc-Response: {}\n",
            response_id.trim_start_matches("[#").trim_end_matches(']')
        ));
    }
    for decision_id in decisions {
        out.push_str(&format!("Agent-Doc-Decision: {decision_id}\n"));
    }
    out
}

pub fn indexed_response_ids(doc: &Path) -> Result<BTreeSet<String>> {
    Ok(parse_response_index_file(&response_index_path(doc))?
        .into_keys()
        .collect())
}

/// Rebuild the SQLite response-location acceleration cache from the tracked
/// index after verifying every referenced shard and response checksum. The
/// bound prevents a corrupted index from turning recovery into an unbounded
/// filesystem scan.
pub fn rebuild_response_location_cache(doc: &Path) -> Result<usize> {
    let root = project_root(doc)?;
    let entries = parse_response_index_file(&response_index_path(doc))?;
    let shards = entries
        .values()
        .map(|entry| entry.archive_path.as_str())
        .collect::<BTreeSet<_>>();
    ensure!(
        shards.len() <= MAX_RESPONSE_ARCHIVE_SHARDS,
        "response index references {} shards; bounded rebuild limit is {}",
        shards.len(),
        MAX_RESPONSE_ARCHIVE_SHARDS,
    );
    let mut archives = BTreeMap::new();
    for shard in shards {
        let archive = std::fs::read_to_string(root.join(shard))?;
        archives.insert(shard, archive_response_checksums(&archive));
    }
    for entry in entries.values() {
        verify_archive_entry(doc, entry, &archives[entry.archive_path.as_str()])?;
    }
    let cache_entries = entries
        .values()
        .map(
            |entry| agent_doc_sqlite::archive_index::ResponseLocationCacheEntry {
                response_id: entry.response_id.clone(),
                archive_path: entry.archive_path.clone(),
                anchor: entry.anchor.clone(),
                content_sha256: entry.content_sha256.clone(),
            },
        )
        .collect::<Vec<_>>();
    agent_doc_sqlite::archive_index::replace_response_location_cache(doc, &cache_entries)
}

/// Response IDs affected by this prospective commit. This includes response
/// references added/removed in the document and entries moved/restored/reindexed
/// in the authoritative tracked index. Historical unchanged entries are omitted.
pub fn affected_response_ids_for_commit(
    doc: &Path,
    before_document: Option<&str>,
    after_document: &str,
) -> Result<BTreeSet<String>> {
    let root = project_root(doc)?;
    let index_path = response_index_path(doc);
    let index_rel = relative_slash(&root, &index_path)?;
    let before_index = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["show", &format!("HEAD:{index_rel}")])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|content| parse_response_index(&content))
        .transpose()?
        .unwrap_or_default();
    let after_index = parse_response_index_file(&index_path)?;
    let mut affected = BTreeSet::new();
    for response_id in before_index.keys().chain(after_index.keys()) {
        if before_index.get(response_id) != after_index.get(response_id) {
            affected.insert(response_id.clone());
        }
    }
    let before_refs = before_document.map(response_id_counts).unwrap_or_default();
    let after_refs = response_id_counts(after_document);
    for response_id in before_refs.keys().chain(after_refs.keys()) {
        if before_refs.get(response_id) != after_refs.get(response_id) {
            affected.insert(response_id.clone());
        }
    }
    let before_responses = before_document.map(response_checksums).unwrap_or_default();
    let after_responses = response_checksums(after_document);
    for response_id in before_responses.keys().chain(after_responses.keys()) {
        if before_responses.get(response_id) != after_responses.get(response_id) {
            affected.insert(response_id.clone());
        }
    }
    Ok(affected)
}

/// Cross the GC eligibility boundary. This succeeds only when the current HEAD
/// contains exact document, archive, and response-index blobs and every indexed
/// response checksum is present in its archive. The receipt itself is an
/// operational projection; Git remains the durable database.
pub fn record_exchange_archive_receipt(doc: &Path) -> Result<Option<ExchangeArchiveReceipt>> {
    let index_path = response_index_path(doc);
    if !index_path.exists() {
        return Ok(None);
    }
    let root = project_root(doc)?;
    let commit = git_stdout(&root, &["rev-parse", "HEAD"])?;
    let document_path = relative_slash(&root, doc)?;
    let index_rel = relative_slash(&root, &index_path)?;
    let document = head_blob(&root, &commit, &document_path)?;
    let index = head_blob(&root, &commit, &index_rel)?;
    let entries = parse_response_index(&index)?;
    ensure!(
        !entries.is_empty(),
        "committed response index has no entries"
    );
    let archive_rel = entries
        .values()
        .next()
        .context("missing response index entry")?
        .archive_path
        .clone();
    ensure!(
        entries
            .values()
            .all(|entry| entry.archive_path == archive_rel),
        "one receipt cannot cover multiple archive shards"
    );
    let archive = head_blob(&root, &commit, &archive_rel)?;
    let checksums = archive_response_checksums(&archive);
    for entry in entries.values() {
        verify_archive_entry(doc, entry, &checksums)?;
    }
    let receipt = ExchangeArchiveReceipt {
        commit,
        document_path,
        document_sha256: agent_doc_hash::content_hash(&document),
        archive_path: archive_rel,
        archive_sha256: agent_doc_hash::content_hash(&archive),
        index_path: index_rel,
        index_sha256: agent_doc_hash::content_hash(&index),
        response_actions: entries
            .into_iter()
            .map(|(id, entry)| (id, entry.action))
            .collect(),
    };
    let receipt_path = receipt_path(doc)?;
    let bytes = serde_json::to_vec_pretty(&receipt)?;
    atomic_write(&receipt_path, &bytes)?;
    Ok(Some(receipt))
}

pub fn exchange_archive_receipt_proves_durability(doc: &Path) -> Result<bool> {
    let path = receipt_path(doc)?;
    let receipt: ExchangeArchiveReceipt = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("parse exchange archive receipt")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let root = project_root(doc)?;
    if git_stdout(&root, &["rev-parse", "HEAD"])? != receipt.commit {
        return Ok(false);
    }
    let document = head_blob(&root, &receipt.commit, &receipt.document_path)?;
    let archive = head_blob(&root, &receipt.commit, &receipt.archive_path)?;
    let index = head_blob(&root, &receipt.commit, &receipt.index_path)?;
    Ok(
        agent_doc_hash::content_hash(&document) == receipt.document_sha256
            && agent_doc_hash::content_hash(&archive) == receipt.archive_sha256
            && agent_doc_hash::content_hash(&index) == receipt.index_sha256,
    )
}

pub fn read_current_exchange_archive(doc: &Path) -> Result<Option<String>> {
    let index = parse_response_index_file(&response_index_path(doc))?;
    let Some(entry) = index.values().next() else {
        return Ok(None);
    };
    let root = project_root(doc)?;
    Ok(Some(std::fs::read_to_string(
        root.join(&entry.archive_path),
    )?))
}

fn compatibility_git_history_response(
    doc: &Path,
    response_id: &str,
) -> Result<Option<CompatibilityGitHistoryResponse>> {
    let root = project_root(doc)?;
    let doc_rel = relative_slash(&root, doc)?;
    let candidates = git_stdout(
        &root,
        &[
            "log",
            "--all",
            "--format=%H",
            "-n",
            "64",
            &format!("-S{response_id}"),
            "--",
            &doc_rel,
        ],
    )?;
    for (offset, commit) in candidates
        .lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
    {
        let checked = offset + 1;
        let Ok(current) = head_blob(&root, commit, &doc_rel) else {
            continue;
        };
        if let Some(content) = response_content_by_id(&current, response_id) {
            return Ok(Some(CompatibilityGitHistoryResponse {
                content,
                commit: commit.to_string(),
                candidates_checked: checked,
                inline_summary: None,
            }));
        }

        let parent = head_blob(&root, &format!("{commit}^"), &doc_rel).unwrap_or_default();
        let mut parent_counts = BTreeMap::<String, usize>::new();
        for node in document_response_nodes(&parent) {
            *parent_counts.entry(node.node_id()).or_default() += 1;
        }
        let added = document_response_nodes(&current)
            .into_iter()
            .filter(|node| {
                let count = parent_counts.entry(node.node_id()).or_default();
                if *count == 0 {
                    true
                } else {
                    *count -= 1;
                    false
                }
            })
            .collect::<Vec<_>>();
        if let Some(content) = historical_response_window(&added, response_id) {
            return Ok(Some(CompatibilityGitHistoryResponse {
                content,
                commit: commit.to_string(),
                candidates_checked: checked,
                inline_summary: None,
            }));
        }

        let inline_added = added_inline_response_summaries(&parent, &current, response_id);
        if let [summary] = inline_added.as_slice() {
            return Ok(Some(CompatibilityGitHistoryResponse {
                content: inline_summary_response_cell(response_id, summary),
                commit: commit.to_string(),
                candidates_checked: checked,
                inline_summary: Some(summary.clone()),
            }));
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompatibilityGitHistoryResponse {
    content: String,
    commit: String,
    candidates_checked: usize,
    inline_summary: Option<String>,
}

fn inline_response_summaries(content: &str, response_id: &str) -> Vec<String> {
    let prefix = format!("**Response {response_id}:**");
    let mut summaries = Vec::new();
    let mut fence: Option<String> = None;
    for raw_line in content.lines() {
        let trimmed = raw_line.trim_start();
        let fence_marker = trimmed
            .strip_prefix("```")
            .map(|_| "```")
            .or_else(|| trimmed.strip_prefix("~~~").map(|_| "~~~"));
        if let Some(marker) = fence_marker {
            if fence.as_deref() == Some(marker) {
                fence = None;
            } else if fence.is_none() {
                fence = Some(marker.to_string());
            }
            continue;
        }
        if fence.is_some() {
            continue;
        }
        let Some(item) = trimmed.strip_prefix("- ") else {
            continue;
        };
        let Some(summary) = item.strip_prefix(&prefix) else {
            continue;
        };
        let summary = summary.trim();
        if !summary.is_empty() {
            summaries.push(summary.to_string());
        }
    }
    summaries.extend(structured_inline_response_summaries(content, response_id));
    summaries
}

#[derive(Debug)]
struct StructuredInlineResponse {
    response_id: String,
    indent: usize,
    timestamp_seen: bool,
    summary: Option<String>,
    /// The `Summary` child carries only the response-detail marker and its
    /// text is the nested block beneath it (a multi-paragraph worker summary
    /// rendered by `render_handback_section`). Nested lines append to
    /// `summary` until the next direct child.
    summary_block: bool,
    nested_metadata_allowed: bool,
    invalid: bool,
}

impl StructuredInlineResponse {
    /// Append one nested line of a block `Summary` (`#respindexorphan`):
    /// relative indentation and blank lines are kept, the generated
    /// response-detail markers are not part of the text.
    fn push_summary_block_line(&mut self, raw_line: &str) {
        use agent_doc_markdown_ast::overlay::RESPONSE_DETAIL_MARKER;

        let Some(summary) = self.summary.as_mut() else {
            return;
        };
        let body_indent = self.indent + 4;
        let leading = raw_line.len() - raw_line.trim_start_matches(' ').len();
        let line = &raw_line[leading.min(body_indent)..];
        let line = line.trim_end();
        let line = line
            .strip_suffix(RESPONSE_DETAIL_MARKER)
            .map_or(line, str::trim_end);
        if !summary.is_empty() {
            summary.push('\n');
        }
        summary.push_str(line);
    }
}

fn finish_structured_inline_response(
    candidate: StructuredInlineResponse,
    projections: &mut BTreeMap<String, BTreeSet<String>>,
) {
    if candidate.timestamp_seen
        && !candidate.invalid
        && let Some(summary) = candidate.summary
        && let summary = summary.trim().to_string()
        && !summary.is_empty()
    {
        projections
            .entry(candidate.response_id)
            .or_default()
            .insert(summary);
    }
}

/// Recover the current binary-owned response projection shape:
///
/// ```text
/// - **Response [#r-…]**
///   - **Blocker:** …
///   - **Timestamp:** …
///   - **Summary:** …
/// ```
///
/// The timestamp is deliberately not response identity. Only one non-empty,
/// direct `Summary` child proves content. A `Blocker` child may lead the
/// structure (`#blockerfront`); it is the reason the row stopped, not a second
/// summary and not a reason to reject the projection. The binary's later
/// structured metadata may follow that summary without changing its identity.
/// This includes generated worker hand-back fields and their nested content.
/// A `Summary` whose value is only the response-detail marker is a block
/// summary: its nested text is the evidence (`#respindexorphan`). The first
/// direct child after the summary that is not response metadata ends the
/// projection, so a queue row an operator nested beneath the tree, and any
/// response tree under that row, are scanned on their own (`#respindexorphan`).
/// Identical copies in several prompt trees collapse to one
/// value;
/// conflicting summaries remain multiple values and are rejected by the
/// caller's exact-one compatibility gate.
fn structured_inline_response_summaries(content: &str, response_id: &str) -> BTreeSet<String> {
    structured_inline_response_projections(content)
        .remove(response_id)
        .unwrap_or_default()
}

/// The response id named by a structured projection's own list item
/// (`- **Response [#r-…]**`), or `None` for any other item.
fn structured_inline_response_item_id(item: &str) -> Option<&str> {
    let response_id = item.strip_prefix("**Response ")?.strip_suffix("**")?;
    is_compact_response_id(response_id).then_some(response_id)
}

/// Every structured response projection in `content`, keyed by response id,
/// with the distinct summaries its well-formed copies carry. One pass over the
/// document serves every id; see [`structured_inline_response_summaries`] for
/// the exact shape a projection must have to count.
fn structured_inline_response_projections(content: &str) -> BTreeMap<String, BTreeSet<String>> {
    let lines = content.lines().collect::<Vec<_>>();
    // 2026-11-22: one fence-aware pass finds every
    // `- **Response [#r-…]**` item, at any depth, and each is scanned on its
    // own. A single running candidate used to own every deeper line of the
    // tree it was scanning, so a response nested under a struck row inside an
    // `Action items` detail, or under a `Guidance` line, was swallowed (or
    // invalidated its ancestor) and never started a projection of its own,
    // while [`extract_response_reference_ids`] still counted its id. Here the
    // set of projection starts is exactly the set of response items the
    // reference extractor sees.
    let mut in_fence = vec![false; lines.len()];
    let mut starts = Vec::new();
    let mut fence: Option<&str> = None;
    for (index, raw_line) in lines.iter().enumerate() {
        let trimmed = raw_line.trim_start();
        let fence_marker = trimmed
            .strip_prefix("```")
            .map(|_| "```")
            .or_else(|| trimmed.strip_prefix("~~~").map(|_| "~~~"));
        if let Some(marker) = fence_marker {
            in_fence[index] = true;
            if fence == Some(marker) {
                fence = None;
            } else if fence.is_none() {
                fence = Some(marker);
            }
            continue;
        }
        if fence.is_some() {
            in_fence[index] = true;
            continue;
        }
        // Binary projections use space indentation. Tabs and non-list
        // continuations never prove a structured response child.
        let space_trimmed = raw_line.trim_start_matches(' ');
        if let Some(response_id) = space_trimmed
            .strip_prefix("- ")
            .and_then(structured_inline_response_item_id)
        {
            starts.push((index, raw_line.len() - space_trimmed.len(), response_id));
        }
    }

    let mut projections = BTreeMap::<String, BTreeSet<String>>::new();
    for (start, indent, response_id) in starts {
        let candidate =
            scan_structured_inline_response(&lines, &in_fence, start, indent, response_id);
        finish_structured_inline_response(candidate, &mut projections);
    }
    projections
}

/// Scan the projection whose `- **Response [#r-…]**` item is `lines[start]`
/// at `indent`, up to the first line that leaves its subtree or ends it.
fn scan_structured_inline_response(
    lines: &[&str],
    in_fence: &[bool],
    start: usize,
    indent: usize,
    response_id: &str,
) -> StructuredInlineResponse {
    use agent_doc_document::worker_handback::SectionKind;
    use agent_doc_markdown_ast::overlay::{
        GENERATED_RESPONSE_STRUCTURE_CONTAINER_LABELS, RESPONSE_DETAIL_MARKER,
    };

    let mut active = StructuredInlineResponse {
        response_id: response_id.to_string(),
        indent,
        timestamp_seen: false,
        summary: None,
        summary_block: false,
        nested_metadata_allowed: false,
        invalid: false,
    };
    // The indent of a nested response item met below a direct
    // child (under a `Guidance` line, say). That response is its own
    // projection; its subtree is opaque here and neither adds to nor
    // invalidates this one.
    let mut nested_response_indent: Option<usize> = None;
    // Whether the last direct child is a prose value row a renderer may have
    // split into its first sentence plus one marked child bullet per later
    // sentence (`agent_doc_queue::prose_split`), and whether those sentences
    // are summary evidence (`Some(true)` for `**Summary:**`). Joining the
    // pieces with one space gives back the unsplit value, so a split summary
    // keeps the identity of its single-line form.
    let mut split_prose: Option<bool> = None;

    for (offset, raw_line) in lines[start + 1..].iter().enumerate() {
        let index = start + 1 + offset;
        let space_trimmed = raw_line.trim_start_matches(' ');
        let line_indent = raw_line.len() - space_trimmed.len();
        let blank = raw_line.trim().is_empty();
        if let Some(nested) = nested_response_indent {
            if blank || line_indent > nested {
                continue;
            }
            nested_response_indent = None;
        }
        if active.nested_metadata_allowed && (line_indent > active.indent + 2 || blank) {
            // A recognized metadata container owns this subtree. Ordered list
            // items and prose in a worker detail do not supply summary evidence;
            // only a block `Summary` is its own nested text. A response nested
            // in it is scanned from its own item.
            if active.summary_block {
                active.push_summary_block_line(raw_line);
            }
            continue;
        }
        if let Some(summary_sentences) = split_prose
            && line_indent == active.indent + 4
            && let Some(piece) = space_trimmed
                .strip_prefix("- ")
                .and_then(|item| item.trim_end().strip_suffix(RESPONSE_DETAIL_MARKER))
                .map(str::trim)
            && !piece.is_empty()
            && !in_fence[index]
        {
            if summary_sentences && let Some(summary) = active.summary.as_mut() {
                summary.push(' ');
                summary.push_str(piece);
            }
            continue;
        }
        if in_fence[index] {
            if line_indent > active.indent {
                active.invalid = true;
            }
            break;
        }
        if !blank && line_indent <= active.indent {
            break;
        }
        let Some(item) = space_trimmed.strip_prefix("- ") else {
            if !blank {
                active.invalid = true;
            }
            continue;
        };
        if line_indent != active.indent + 2 {
            if structured_inline_response_item_id(item).is_some() {
                nested_response_indent = Some(line_indent);
            } else {
                active.invalid = true;
            }
            continue;
        }
        active.nested_metadata_allowed = false;
        active.summary_block = false;
        split_prose = None;
        if let Some(blocker) = item.strip_prefix("**Blocker:**") {
            if blocker.trim().is_empty() {
                active.invalid = true;
            }
        } else if let Some(summary) = item.strip_prefix("**Summary:**") {
            let summary = summary.trim();
            if !active.timestamp_seen || summary.is_empty() || active.summary.is_some() {
                active.invalid = true;
            } else if summary == RESPONSE_DETAIL_MARKER {
                // `#respindexorphan`: a multi-paragraph worker summary is
                // rendered as the marker with its text nested beneath; that
                // text is the evidence.
                active.summary = Some(String::new());
                active.summary_block = true;
                active.nested_metadata_allowed = true;
            } else {
                active.summary = Some(summary.to_string());
                split_prose = Some(true);
            }
        } else if let Some(timestamp) = item.strip_prefix("**Timestamp:**") {
            if active.timestamp_seen || active.summary.is_some() || timestamp.trim().is_empty() {
                active.invalid = true;
            } else {
                active.timestamp_seen = true;
            }
        } else if active.timestamp_seen && active.summary.is_some() {
            let metadata = item.trim();
            let handback_section = metadata
                .strip_prefix("**")
                .and_then(|bold| bold.split_once(":** "))
                .is_some_and(|(heading, value)| {
                    !value.trim().is_empty()
                        && SectionKind::ALL
                            .iter()
                            .any(|kind| kind.heading() == heading)
                });
            let has_value = [
                "**State:**",
                "**Guidance:**",
                "**Worktree:**",
                "**Branch:**",
                "**Integration:**",
                "**Details:**",
                "**Work:**",
                "**Context:**",
                "**Question:**",
                "**Selected:**",
                "**Recommendation:**",
            ]
            .into_iter()
            .any(|prefix| {
                metadata
                    .strip_prefix(prefix)
                    .is_some_and(|value| !value.trim().is_empty())
            });
            // The container labels (`Choices`, `Next actions`,
            // `Remaining`) are the overlay's reserved response structure.
            let container = GENERATED_RESPONSE_STRUCTURE_CONTAINER_LABELS.contains(&metadata);
            active.nested_metadata_allowed =
                container || (handback_section && metadata.ends_with(RESPONSE_DETAIL_MARKER));
            let known = handback_section || has_value || container;
            if (handback_section || has_value) && !metadata.ends_with(RESPONSE_DETAIL_MARKER) {
                split_prose = Some(false);
            }
            // An unknown `**Label:**` field still fails closed.
            let metadata_shaped = metadata
                .strip_prefix("**")
                .and_then(|bold| bold.split_once("**"))
                .is_some_and(|(label, _)| label.ends_with(':'));
            active.invalid |= !known && metadata_shaped;
            // `#respindexorphan`: any other direct child after the summary is
            // not response metadata. It is a queue row nested beneath the tree
            // (operator children indented past the binary's response item) or
            // another response tree; the projection's evidence is already
            // complete, so it ends here. A response under that row is scanned
            // from its own item.
            if !known && !metadata_shaped {
                break;
            }
        } else {
            active.invalid = true;
        }
    }
    active
}

fn added_inline_response_summaries(parent: &str, current: &str, response_id: &str) -> Vec<String> {
    let mut parent_counts = BTreeMap::<String, usize>::new();
    for summary in inline_response_summaries(parent, response_id) {
        *parent_counts.entry(summary).or_default() += 1;
    }
    inline_response_summaries(current, response_id)
        .into_iter()
        .filter(|summary| {
            let count = parent_counts.entry(summary.clone()).or_default();
            if *count == 0 {
                true
            } else {
                *count -= 1;
                false
            }
        })
        .collect()
}

fn inline_summary_response_cell(response_id: &str, summary: &str) -> String {
    format!("### Re: recovered inline queue response\n\n{summary}\n\n**Response {response_id}**\n")
}

fn indexed_inline_projection_response_cell(response_id: &str, summary: &str) -> String {
    format!("### Re: indexed inline queue response\n\n{summary}\n\n**Response {response_id}**\n")
}

/// Response ids whose structured queue projection (`- **Response [#r-…]**`
/// with exact `Timestamp` and `Summary` children) is present in `content`
/// with exactly one summary.
///
/// A queue strike mints such a projection for a worker hand-back or a stopped
/// row (`handback_response_id` / `stopped_response_id`): the projection is the
/// response, not a backlink to an exchange cell, so its id is never a live
/// exchange node. While the projection is present its own summary is the
/// response evidence (`#respindexorphan`). Conflicting copies (several
/// summaries for one id) prove nothing and stay subject to the index.
pub fn present_inline_response_ids(content: &str) -> BTreeSet<String> {
    present_inline_response_summaries(content)
        .into_keys()
        .collect()
}

fn present_inline_response_summaries(content: &str) -> BTreeMap<String, String> {
    structured_inline_response_projections(content)
        .into_iter()
        .filter_map(|(response_id, summaries)| {
            let mut summaries = summaries.into_iter();
            let summary = summaries.next()?;
            summaries.next().is_none().then_some((response_id, summary))
        })
        .collect()
}

/// Read-only plan for [`index_inline_response_projections`]: the present
/// structured queue projections in `content` that neither a live exchange cell
/// nor the tracked response index resolves, as `(response_id, archive_cell)`.
fn plan_inline_response_projection_index(
    doc: &Path,
    content: &str,
    eligible: Option<&BTreeSet<String>>,
) -> Result<Vec<(String, String)>> {
    let present = present_inline_response_summaries(content);
    if present.is_empty() {
        return Ok(Vec::new());
    }
    let mut resolved = indexed_response_ids(doc)?;
    resolved.extend(response_nodes(content).into_iter().map(|(id, _)| id));
    Ok(present
        .into_iter()
        .filter(|(response_id, _)| {
            !resolved.contains(response_id)
                && eligible.is_none_or(|eligible| eligible.contains(response_id))
        })
        .map(|(response_id, summary)| {
            let cell = indexed_inline_projection_response_cell(&response_id, &summary);
            (response_id, cell)
        })
        .collect())
}

/// Response ids [`index_inline_response_projections`] would add to the tracked
/// archive/index for `content`, without writing either.
pub fn unindexed_inline_response_projection_ids(
    doc: &Path,
    content: &str,
) -> Result<BTreeSet<String>> {
    Ok(plan_inline_response_projection_index(doc, content, None)?
        .into_iter()
        .map(|(response_id, _)| response_id)
        .collect())
}

/// Index every present structured queue response projection in `content` that
/// the tracked archive/index does not resolve yet (`#respindexorphan`).
///
/// The queue strike that writes a hand-back or stopped-row projection mints its
/// response id but has no exchange cell to archive, so nothing else gives that
/// id a durable locator. Without one, removing the projection (the operator
/// deleting a finished tree, or compaction) orphans every backlink that cites
/// it, and two such ids pending at once fail the orphan guard closed. The
/// commit that first records a projection calls this with the committed
/// document so the reference and its locator land in one commit; the
/// `--session-check-heal` repair calls it with `HEAD` for documents written
/// before this boundary existed. `eligible`, when given, limits the ids.
/// Idempotent: an indexed id is never rewritten.
pub fn index_inline_response_projections(
    doc: &Path,
    content: &str,
    eligible: Option<&BTreeSet<String>>,
) -> Result<Vec<String>> {
    let planned = plan_inline_response_projection_index(doc, content, eligible)?;
    if planned.is_empty() {
        return Ok(Vec::new());
    }
    write_inline_response_archive_entries(doc, planned, "indexed")
}

/// Present structured queue projections in committed `HEAD` that current
/// authority still carries unchanged, or no longer carries at all (an operator
/// deleted the tree after the commit). An authority copy whose summary changed
/// is a newer edit and is never indexed from stale committed bytes.
pub fn committed_inline_response_projection_ids(
    authority: &str,
    committed: &str,
) -> BTreeSet<String> {
    let authority_projections = structured_inline_response_projections(authority);
    present_inline_response_summaries(committed)
        .into_iter()
        .filter(|(response_id, summary)| {
            authority_projections
                .get(response_id)
                .is_none_or(|summaries| summaries.len() == 1 && summaries.contains(summary))
        })
        .map(|(response_id, _)| response_id)
        .collect()
}

/// Restore canonical inline response summaries that were committed before the
/// sibling response index existed. Recovery is deliberately narrow: only a
/// single newly introduced legacy `**Response [#r-…]:**` row or current
/// `**Response [#r-…]**` projection with exact `Timestamp` and `Summary` children
/// in one of the bounded Git candidates is eligible. Aggregate exchange
/// reconstruction remains lookup compatibility only because splitting it into
/// indexed per-section evidence would invent ownership.
pub fn restore_inline_response_references_from_git(
    doc: &Path,
    content: &str,
) -> Result<Vec<String>> {
    let refs = extract_response_reference_ids(content);
    restore_inline_response_references_from_git_for_ids(doc, content, &refs)
}

/// Restore only response evidence that is both committed and still referenced
/// by current document authority.
///
/// This is the live-editor-safe migration path. Unrelated operator edits may
/// make the current document differ from `HEAD`, but they do not prevent the
/// binary from indexing an older response whose exact evidence is already in
/// Git. A current structured response projection may be removed (leaving only
/// backlinks), or remain byte-equivalent in its summary. If current authority
/// changes that summary, recovery fails closed and leaves the reference for an
/// explicit decision instead of indexing stale evidence.
pub fn restore_committed_inline_response_references_from_git(
    doc: &Path,
    authority: &str,
    committed: &str,
) -> Result<Vec<String>> {
    let safe_refs = committed_inline_safe_response_refs(authority, committed);
    restore_inline_response_references_from_git_for_ids(doc, committed, &safe_refs)
}

/// Read-only half of [`restore_committed_inline_response_references_from_git`]:
/// the response ids that self-heal WOULD restore into the tracked archive and
/// index, without writing either (`#sessioncheckread`).
pub fn committed_inline_response_references_restorable_from_git(
    doc: &Path,
    authority: &str,
    committed: &str,
) -> Result<Vec<String>> {
    let safe_refs = committed_inline_safe_response_refs(authority, committed);
    Ok(
        plan_inline_response_reference_restoration(doc, committed, &safe_refs)?
            .into_iter()
            .map(|(response_id, _)| response_id)
            .collect(),
    )
}

fn committed_inline_safe_response_refs(authority: &str, committed: &str) -> BTreeSet<String> {
    let authority_refs = extract_response_reference_ids(authority);
    let committed_refs = extract_response_reference_ids(committed);
    authority_refs
        .intersection(&committed_refs)
        .filter(|response_id| {
            let authority_summaries = inline_response_summaries(authority, response_id);
            let committed_summaries = inline_response_summaries(committed, response_id);
            authority_summaries.is_empty() || authority_summaries == committed_summaries
        })
        .cloned()
        .collect()
}

fn restore_inline_response_references_from_git_for_ids(
    doc: &Path,
    content: &str,
    eligible: &BTreeSet<String>,
) -> Result<Vec<String>> {
    let recovered = plan_inline_response_reference_restoration(doc, content, eligible)?;
    if recovered.is_empty() {
        return Ok(Vec::new());
    }
    write_inline_response_archive_entries(doc, recovered, "restored")
}

/// Most unresolved inline response references one restoration pass looks up in
/// bounded Git history (`#archiverefcap`).
const INLINE_RESPONSE_RECOVERY_LOOKUP_LIMIT: usize = 64;

/// The `(response_id, recovered_cell)` pairs an inline-reference restoration
/// would archive. Reads the index, archive, and bounded Git history only.
fn plan_inline_response_reference_restoration(
    doc: &Path,
    content: &str,
    eligible: &BTreeSet<String>,
) -> Result<Vec<(String, String)>> {
    let refs = extract_response_reference_ids(content)
        .intersection(eligible)
        .cloned()
        .collect::<BTreeSet<_>>();
    let live = response_nodes(content)
        .into_iter()
        .map(|(response_id, _)| response_id)
        .collect::<BTreeSet<_>>();
    let indexed = verified_indexed_response_ids(doc)?;
    let mut unresolved = refs
        .difference(&live.union(&indexed).cloned().collect())
        .cloned()
        .collect::<Vec<_>>();
    // `#archiverefcap`: the bound limits Git-history lookups, so it applies
    // only to references that need one. Ids live in `agent:exchange` or
    // already resolved by the verified index cost nothing, and a long-running
    // session easily references more than the bound. When the unresolved set
    // itself exceeds the bound, recover a bounded batch this pass and report
    // the rest; each pass indexes what it restores, so later passes advance.
    if unresolved.len() > INLINE_RESPONSE_RECOVERY_LOOKUP_LIMIT {
        let deferred = unresolved.split_off(INLINE_RESPONSE_RECOVERY_LOOKUP_LIMIT);
        eprintln!(
            "[archive] warning: {} unresolved response reference(s) need Git-history recovery; \
             looking up the first {INLINE_RESPONSE_RECOVERY_LOOKUP_LIMIT} this pass and deferring {}: {}",
            unresolved.len() + deferred.len(),
            deferred.len(),
            deferred.join(", ")
        );
    }

    let mut recovered = Vec::<(String, String)>::new();
    for response_id in unresolved {
        let Some(compatibility) = compatibility_git_history_response(doc, &response_id)? else {
            continue;
        };
        if compatibility.inline_summary.is_some() {
            recovered.push((response_id, compatibility.content));
        }
    }
    Ok(recovered)
}

fn write_inline_response_archive_entries(
    doc: &Path,
    recovered: Vec<(String, String)>,
    action: &str,
) -> Result<Vec<String>> {
    let recovered_cells = recovered
        .iter()
        .map(|(_, content)| content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let write = write_exchange_archive(doc, &recovered_cells)?;
    let restored_ids = recovered
        .into_iter()
        .map(|(response_id, _)| response_id)
        .collect::<BTreeSet<_>>();
    let mut entries = parse_response_index_file(&write.index_path)?;
    for response_id in &restored_ids {
        let entry = entries.get_mut(response_id).with_context(|| {
            format!("restored response archive omitted indexed id {response_id}")
        })?;
        entry.action = action.to_string();
    }
    atomic_write(
        &write.index_path,
        render_response_index(doc, entries.values()).as_bytes(),
    )?;

    let cache_entries = entries
        .values()
        .map(
            |entry| agent_doc_sqlite::archive_index::ResponseLocationCacheEntry {
                response_id: entry.response_id.clone(),
                archive_path: entry.archive_path.clone(),
                anchor: entry.anchor.clone(),
                content_sha256: entry.content_sha256.clone(),
            },
        )
        .collect::<Vec<_>>();
    agent_doc_sqlite::archive_index::replace_response_location_cache(doc, &cache_entries)?;
    agent_doc_sqlite::archive_index::index_archive(doc, &write.archive_path)?;
    Ok(restored_ids.into_iter().collect())
}

fn historical_response_window(nodes: &[ExchangeNode], response_id: &str) -> Option<String> {
    // Compatibility lookup is reached only for an unresolved durable evidence
    // reference. Bound the quadratic legacy-cell search so corrupted history
    // cannot turn session-check into an unbounded repository scan.
    let nodes = nodes
        .get(nodes.len().saturating_sub(128)..)
        .unwrap_or(nodes);
    for width in (1..=nodes.len()).rev() {
        for window in nodes.windows(width) {
            let policy = ResponseTurnCellPolicy::from_response_nodes(window);
            let legacy_transport_policy = {
                let mut legacy = window.to_vec();
                if let Some(last) = legacy.last_mut() {
                    last.lines.push("<!-- /patch:exchange -->\n".to_string());
                }
                ResponseTurnCellPolicy::from_response_nodes(&legacy)
            };
            if policy.response_id() == response_id
                || legacy_transport_policy.response_id() == response_id
            {
                return Some(window.iter().map(ExchangeNode::render).collect());
            }
        }
    }
    None
}

/// The recovery steps that read no git history: retained state, the tracked
/// response index and its archive, then the checksum-verified SQLite cache.
fn recover_response_locally(
    doc: &Path,
    response_id: &str,
    retained_state: Option<&str>,
) -> Result<Option<(RecoveredResponse, &'static str)>> {
    let found = |source, content| RecoveredResponse {
        source,
        response_id: response_id.to_string(),
        content,
        commit: None,
    };
    if let Some(retained) = retained_state
        && let Some(content) = response_content_by_id(retained, response_id)
    {
        return Ok(Some((
            found(RecoverySource::RetainedState, content),
            "retained",
        )));
    }
    let root = project_root(doc)?;
    if let Some(entry) = parse_response_index_file(&response_index_path(doc))?
        .get(response_id)
        .cloned()
        && let Ok(archive) = std::fs::read_to_string(root.join(&entry.archive_path))
        && let Some(content) =
            archived_response_by_checksum(&archive, response_id, &entry.content_sha256)
    {
        return Ok(Some((
            found(RecoverySource::ResponseIndex, content),
            "tracked-index",
        )));
    }
    // The tracked index is authoritative and always checked first. SQLite is a
    // rebuildable acceleration layer; its candidate is accepted only after the
    // archive content matches the cached checksum.
    if let Ok(Some(entry)) =
        agent_doc_sqlite::archive_index::lookup_response_location_cache(doc, response_id)
        && let Ok(archive) = std::fs::read_to_string(root.join(&entry.archive_path))
        && let Some(content) =
            archived_response_by_checksum(&archive, response_id, &entry.content_sha256)
    {
        return Ok(Some((
            found(RecoverySource::SqliteCache, content),
            "sqlite-cache",
        )));
    }
    Ok(None)
}

/// A response's text from retained state (the document), the response index
/// and archive, or the SQLite cache, never a git history scan: the bounded
/// lookup a per-cycle reader can afford (`#decisionstaleevidence`). `None`
/// when no local source proves it, or `response_id` is not a compact id.
pub fn read_response_locally(
    doc: &Path,
    response_id: &str,
    retained_state: Option<&str>,
) -> Option<String> {
    if !is_compact_response_id(response_id) {
        return None;
    }
    recover_response_locally(doc, response_id, retained_state)
        .ok()
        .flatten()
        .map(|(found, _)| found.content)
}

/// Recovery order is retained state, response index/archive, Git trailer
/// candidates with mandatory checksum verification, then bounded compatibility
/// reconstruction for legacy composite ids. Ambiguous or checksum-bad evidence
/// returns choices and never writes over editor authority.
pub fn recover_response(
    doc: &Path,
    response_id: &str,
    retained_state: Option<&str>,
) -> Result<ResponseRecovery> {
    recover_response_with_metrics(doc, response_id, retained_state).map(|(outcome, _)| outcome)
}

pub fn recover_response_with_metrics(
    doc: &Path,
    response_id: &str,
    retained_state: Option<&str>,
) -> Result<(ResponseRecovery, ResponseLookupMetrics)> {
    let started = std::time::Instant::now();
    ensure!(
        is_compact_response_id(response_id),
        "invalid response id `{response_id}`"
    );
    if let Some((found, route)) = recover_response_locally(doc, response_id, retained_state)? {
        return Ok((
            ResponseRecovery::Found(found),
            lookup_metrics(route, started, 0),
        ));
    }
    let root = project_root(doc)?;
    let trailer = format!(
        "Agent-Doc-Response: {}",
        response_id.trim_start_matches("[#").trim_end_matches(']')
    );
    let candidates = git_stdout(
        &root,
        &["log", "--all", "--format=%H", &format!("--grep={trailer}")],
    )?;
    let mut checked = 0;
    for commit in candidates.lines().filter(|line| !line.trim().is_empty()) {
        checked += 1;
        let index_rel = relative_slash(&root, &response_index_path(doc))?;
        let Ok(index) = head_blob(&root, commit, &index_rel) else {
            continue;
        };
        let Ok(entries) = parse_response_index(&index) else {
            continue;
        };
        let Some(entry) = entries.get(response_id) else {
            continue;
        };
        let Ok(archive) = head_blob(&root, commit, &entry.archive_path) else {
            continue;
        };
        if let Some(content) =
            archived_response_by_checksum(&archive, response_id, &entry.content_sha256)
        {
            return Ok((
                ResponseRecovery::Found(RecoveredResponse {
                    source: RecoverySource::GitTrailerCandidate,
                    response_id: response_id.to_string(),
                    content,
                    commit: Some(commit.to_string()),
                }),
                lookup_metrics("git-trailer", started, checked),
            ));
        }
    }
    if let Some(compatibility) = compatibility_git_history_response(doc, response_id)? {
        checked += compatibility.candidates_checked;
        return Ok((
            ResponseRecovery::Found(RecoveredResponse {
                source: RecoverySource::GitHistoryCompatibility,
                response_id: response_id.to_string(),
                content: compatibility.content,
                commit: Some(compatibility.commit),
            }),
            lookup_metrics("git-history-compatibility", started, checked),
        ));
    }
    Ok((ResponseRecovery::NeedsEditorDecision {
        response_id: response_id.to_string(),
        reason: "retained state, the response index/archive, checksum-verified Git trailer candidates, and the bounded legacy-history compatibility scan did not prove one authoritative response".to_string(),
        choices: vec![RecoveryChoice::Restore, RecoveryChoice::DetachReference, RecoveryChoice::ReplaceEvidence],
    }, lookup_metrics("missing", started, checked)))
}

fn lookup_metrics(
    route: &'static str,
    started: std::time::Instant,
    git_candidates_checked: usize,
) -> ResponseLookupMetrics {
    ResponseLookupMetrics {
        route,
        elapsed_micros: started.elapsed().as_micros(),
        git_candidates_checked,
    }
}

fn response_content_by_id(content: &str, response_id: &str) -> Option<String> {
    response_nodes(content)
        .into_iter()
        .find_map(|(id, body)| (id == response_id).then_some(body))
}

fn archived_response_by_checksum(archive: &str, response_id: &str, sha: &str) -> Option<String> {
    visit_archive_responses(archive, |id, body| {
        if id == response_id && agent_doc_hash::content_hash(&body) == sha {
            ControlFlow::Break(body)
        } else {
            ControlFlow::Continue(())
        }
    })
    .break_value()
}

fn project_root(doc: &Path) -> Result<PathBuf> {
    let parent = doc.parent().unwrap_or_else(|| Path::new("."));
    match git_stdout(parent, &["rev-parse", "--show-toplevel"]) {
        Ok(root) => Ok(PathBuf::from(root)),
        Err(_) => agent_doc_project_root_io::project_root_or_file_parent(doc),
    }
}

fn response_id_counts(content: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let mut rest = content;
    while let Some(start) = rest.find("[#r-") {
        rest = &rest[start..];
        let Some(end) = rest.find(']') else { break };
        let candidate = &rest[..=end];
        if is_compact_response_id(candidate) {
            *counts.entry(candidate.to_string()).or_default() += 1;
        }
        rest = &rest[end + 1..];
    }
    counts
}

fn response_checksums(content: &str) -> BTreeMap<String, String> {
    response_nodes(content)
        .into_iter()
        .map(|(response_id, body)| (response_id, agent_doc_hash::content_hash(&body)))
        .collect()
}

fn relative_slash(root: &Path, path: &Path) -> Result<String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(absolute
        .strip_prefix(root)
        .with_context(|| format!("{} is outside {}", absolute.display(), root.display()))?
        .to_string_lossy()
        .replace('\\', "/"))
}

fn git_stdout(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn head_blob(root: &Path, commit: &str, relative: &str) -> Result<String> {
    let object = format!("{commit}:{relative}");
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["show", &object])
        .output()?;
    ensure!(
        output.status.success(),
        "Git commit `{commit}` does not contain `{relative}`"
    );
    String::from_utf8(output.stdout).context("committed archive blob is not UTF-8")
}

fn receipt_path(doc: &Path) -> Result<PathBuf> {
    let root = project_root(doc)?;
    let dir = root.join(".agent-doc/receipts");
    std::fs::create_dir_all(&dir)?;
    let stem = doc
        .file_stem()
        .and_then(|v| v.to_str())
        .unwrap_or("session");
    Ok(dir.join(format!("{stem}-exchange-archive.json")))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    agent_doc_fs::write_atomic(path, bytes)
}

/// Read every compact archive referenced by `head`, preserving pointer order and
/// ignoring missing or out-of-scope archive pointers.
pub fn read_head_compact_archives(file: &Path, head: &str) -> Vec<String> {
    agent_doc_document::compact_archive::compact_archive_pointers(head)
        .into_iter()
        .filter_map(|pointer| read_head_compact_archive(file, pointer))
        .collect()
}

/// Read a HEAD-referenced compact archive when the pointer resolves under the
/// owning project's `.agent-doc/archives` directory.
pub fn read_head_compact_archive(file: &Path, pointer: &str) -> Option<String> {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let project_root = agent_doc_project_root_io::project_root_containing(&canonical)?;
    let archive_root = project_root
        .join(".agent-doc/archives")
        .canonicalize()
        .ok()?;
    let pointer_path = Path::new(pointer);
    let archive_path = if pointer_path.is_absolute() {
        pointer_path.to_path_buf()
    } else {
        project_root.join(pointer_path)
    };
    let archive_path = archive_path.canonicalize().ok()?;
    let indexed_sibling = parse_response_index_file(&response_index_path(file))
        .ok()
        .is_some_and(|entries| {
            entries.values().any(|entry| {
                project_root
                    .join(&entry.archive_path)
                    .canonicalize()
                    .ok()
                    .as_ref()
                    == Some(&archive_path)
            })
        });
    if !archive_path.starts_with(&archive_root) && !indexed_sibling {
        return None;
    }
    std::fs::read_to_string(archive_path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(root: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Agent Doc Test")
            .env("GIT_AUTHOR_EMAIL", "agent-doc@example.invalid")
            .env("GIT_COMMITTER_NAME", "Agent Doc Test")
            .env("GIT_COMMITTER_EMAIL", "agent-doc@example.invalid")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn init_repo(root: &Path) {
        git(root, &["init", "-q"]);
        git(root, &["config", "user.name", "Agent Doc Test"]);
        git(root, &["config", "user.email", "agent-doc@example.invalid"]);
    }

    fn response(topic: &str, prose: &str) -> String {
        format!("### Re: {topic}\n\n{prose}\n")
    }

    #[test]
    fn read_head_compact_archives_resolves_relative_pointers_under_archive_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let archive_dir = root.join(".agent-doc/archives");
        std::fs::create_dir_all(&archive_dir).unwrap();
        let doc = root.join("session.md");
        std::fs::write(&doc, "visible").unwrap();
        std::fs::write(archive_dir.join("a.md"), "archived response").unwrap();

        let head = "*Compacted. Content archived to `.agent-doc/archives/a.md`*\n";

        assert_eq!(
            read_head_compact_archives(&doc, head),
            vec!["archived response".to_string()]
        );
    }

    #[test]
    fn read_head_compact_archive_rejects_pointers_outside_archive_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc/archives")).unwrap();
        let doc = root.join("session.md");
        let outside = root.join("outside.md");
        std::fs::write(&doc, "visible").unwrap();
        std::fs::write(&outside, "outside").unwrap();

        assert_eq!(read_head_compact_archive(&doc, "outside.md"), None);
    }

    #[test]
    fn sibling_archive_is_idempotent_and_preserves_exact_response_bytes() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live\n").unwrap();
        let cell = response(
            "first",
            "Exact body and prompt echo.\n\n> **Queue prompt:** do it",
        );

        let first = write_exchange_archive(&doc, &cell).unwrap();
        let archive_once = std::fs::read_to_string(&first.archive_path).unwrap();
        let second = write_exchange_archive(&doc, &cell).unwrap();
        let archive_twice = std::fs::read_to_string(&second.archive_path).unwrap();

        assert_eq!(archive_once, archive_twice);
        assert!(archive_once.contains(&cell));
        assert_eq!(first.entries.len(), 1);
        assert_eq!(first.entries, second.entries);
        let index = parse_response_index_file(&first.index_path).unwrap();
        assert_eq!(index.len(), 1);
        assert!(archive_once.contains(&format!("<a id=\"{}\"></a>", first.entries[0].anchor)));
    }

    #[test]
    fn sibling_archive_moves_prompt_and_response_as_one_terminal_cell() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live\n").unwrap();
        let cell = "❯ preserve this exact prompt\n\n### Re: exact\n\nExact response.\n";

        let write = write_exchange_archive(&doc, cell).unwrap();
        let archive = std::fs::read_to_string(write.archive_path).unwrap();
        assert!(
            archive.contains(cell),
            "terminal cell was split:\n{archive}"
        );
    }

    #[test]
    fn archive_sharding_threshold_is_deterministic_and_starts_with_one_sibling() {
        let doc = Path::new("notes/session.md");
        assert_eq!(
            exchange_archive_shard_path(doc, "2026-11-01T12:00:00Z", 1),
            Path::new("notes/session.exchange-archive.md")
        );
        assert_eq!(
            exchange_archive_shard_path(
                doc,
                "2026-11-01T12:00:00Z",
                EXCHANGE_ARCHIVE_SHARD_THRESHOLD_BYTES,
            ),
            Path::new("notes/session.exchange-archive-2026-11.md")
        );
    }

    #[test]
    fn commit_failure_keeps_receipt_absent_and_gc_ineligible() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live\n").unwrap();
        write_exchange_archive(&doc, &response("first", "body")).unwrap();

        assert!(record_exchange_archive_receipt(&doc).is_err());
        assert!(!exchange_archive_receipt_proves_durability(&doc).unwrap());
    }

    #[test]
    fn atomic_git_receipt_covers_document_archive_and_index() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live compacted\n").unwrap();
        let write = write_exchange_archive(&doc, &response("first", "body")).unwrap();
        git(
            dir.path(),
            &[
                "add",
                "session.md",
                "session.exchange-archive.md",
                "session.response-index.md",
            ],
        );
        git(dir.path(), &["commit", "-q", "-m", "compact"]);

        let receipt = record_exchange_archive_receipt(&doc).unwrap().unwrap();
        assert!(
            receipt
                .response_actions
                .values()
                .all(|action| action == "moved")
        );
        assert!(exchange_archive_receipt_proves_durability(&doc).unwrap());
        assert_eq!(write.entries.len(), 1);
    }

    #[test]
    fn moved_archive_and_dangling_reference_are_resolved_from_index() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live\n").unwrap();
        let write = write_exchange_archive(&doc, &response("first", "body")).unwrap();
        let response_id = write.entries[0].response_id.clone();
        let moved = dir.path().join("history.md");
        std::fs::rename(&write.archive_path, &moved).unwrap();
        let mut entries = parse_response_index_file(&write.index_path).unwrap();
        let entry = entries.get_mut(&response_id).unwrap();
        entry.archive_path = "history.md".to_string();
        entry.action = "reindexed".to_string();
        atomic_write(
            &write.index_path,
            render_response_index(&doc, entries.values()).as_bytes(),
        )
        .unwrap();
        let live = format!("- decision evidence {response_id}\n");

        assert!(
            dangling_response_references(&doc, &live)
                .unwrap()
                .is_empty()
        );
        match recover_response(&doc, &response_id, None).unwrap() {
            ResponseRecovery::Found(found) => {
                assert_eq!(found.source, RecoverySource::ResponseIndex);
                assert!(found.content.contains("body"));
            }
            other => panic!("unexpected recovery: {other:?}"),
        }
    }

    /// `#q-841d04c716aa`.
    #[cfg(unix)]
    #[test]
    fn replacing_an_archive_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.md");
        for mode in [0o600, 0o664] {
            std::fs::write(&path, "old").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            atomic_write(&path, b"new").unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
    }

    #[test]
    fn live_per_section_response_ids_keep_queue_backlinks_resolvable() {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live\n").unwrap();
        let raw = concat!(
            "### Re: alpha\n\nAlpha result.\n\n",
            "### Re: beta\n\nBeta result.\n",
        );
        let nodes = parse_exchange_nodes(raw)
            .into_iter()
            .filter(|node| matches!(node.kind, ExchangeNodeKind::Response { .. }))
            .collect::<Vec<_>>();
        let mut live = raw.to_string();
        let mut ids = Vec::new();
        for node in &nodes {
            let policy = ResponseTurnCellPolicy::from_response_nodes(std::slice::from_ref(node));
            let response_id = response_lookup_id(&live, &policy);
            live = agent_doc_markdown_ast::exchange_tree::annotate_response_with_lookup_id(
                &live,
                &policy,
                &response_id,
            );
            ids.push(response_id);
        }
        live.push_str(&format!(
            "\n- ~~alpha~~ — auto-struck: response: {}\n- ~~beta~~ — auto-struck: response: {}\n",
            ids[0], ids[1]
        ));

        assert_ne!(ids[0], ids[1]);
        assert!(
            dangling_response_references(&doc, &live)
                .unwrap()
                .is_empty(),
            "every queue backlink must resolve to its own live response section:\n{live}"
        );
    }

    #[test]
    fn response_reference_scan_ignores_examples_but_keeps_legacy_and_visible_evidence() {
        let exact_mix = concat!(
            "```md\n",
            "- **Response [#r-0123456789ab]:** example only\n",
            "```\n",
            "- Durable response IDs such as `[#r-0123456789ab]`.\n",
            "- We don't need `; response: [#r-07f614245f75]` in this example.\n",
            "- ~~historical item~~\n",
            "  - %% response [#r-0f15203ed8b8] %%\n",
            "- ~~old aggregate item~~ — auto-struck: response: [#r-3bb63500aa30]\n",
            "  - **Response [#r-3bb63500aa30]:** Historical summary.\n",
        );

        assert_eq!(
            extract_response_reference_ids(exact_mix),
            BTreeSet::from([
                "[#r-0f15203ed8b8]".to_string(),
                "[#r-3bb63500aa30]".to_string(),
            ])
        );
        assert_eq!(
            extract_response_ids(exact_mix),
            BTreeSet::from([
                "[#r-0123456789ab]".to_string(),
                "[#r-07f614245f75]".to_string(),
                "[#r-0f15203ed8b8]".to_string(),
                "[#r-3bb63500aa30]".to_string(),
            ]),
            "the raw lookup helper remains lossless for diagnostics"
        );
        assert_eq!(
            extract_response_reference_ids(
                "<details data-agent-doc-response-id=\"r-0f15203ed8b8\">\n"
            ),
            BTreeSet::from(["[#r-0f15203ed8b8]".to_string()])
        );
    }

    #[test]
    fn old_composite_response_id_recovers_from_the_commit_that_introduced_it() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        let initial = concat!(
            "<!-- agent:exchange -->\n",
            "### Re: older\n\nOlder response.\n",
            "<!-- /agent:exchange -->\n",
            "<!-- agent:queue -->\n- older item\n<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, initial).unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(dir.path(), &["commit", "-q", "-m", "initial"]);

        let captured = concat!(
            "### Re: alpha\n\nAlpha result.\n\n",
            "### Re: beta\n\nBeta result.\n",
        );
        let legacy_transport =
            format!("<!-- patch:exchange -->\n{captured}<!-- /patch:exchange -->\n");
        let response_id = ResponseTurnCellPolicy::from_response(Some(&legacy_transport))
            .response_id()
            .to_string();
        let historical = format!(
            concat!(
                "<!-- agent:exchange -->\n",
                "### Re: older\n\nOlder response.\n",
                "{}",
                "<!-- /agent:exchange -->\n",
                "<!-- agent:queue -->\n",
                "- ~~alpha~~ — auto-struck: response: {}\n",
                "  - **Response {}:** Alpha result.\n",
                "<!-- /agent:queue -->\n",
            ),
            captured, response_id, response_id
        );
        std::fs::write(&doc, &historical).unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(
            dir.path(),
            &["commit", "-q", "-m", "legacy aggregate response"],
        );

        let recovered = recover_response(&doc, &response_id, None).unwrap();
        let ResponseRecovery::Found(recovered) = recovered else {
            panic!("legacy composite response should be recoverable")
        };
        assert_eq!(recovered.source, RecoverySource::GitHistoryCompatibility);
        assert_eq!(recovered.content, captured);
        assert!(
            dangling_response_references(&doc, &historical)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn structured_inline_response_summary_parsing_is_exact_and_fail_closed() {
        const RESPONSE_ID: &str = "[#r-f656df4698e6]";
        const SUMMARY: &str = "Recovered nested response evidence.";
        let mirrored = format!(
            concat!(
                "- first prompt\n",
                "  - **Response {id}**\n",
                "    - **Timestamp:** 2026-11-01T20:01:15.000Z\n",
                "    - **Summary:** {summary}\n",
                "    - **State:** Integrated\n",
                "    - **Guidance:** No operator action remains.\n",
                "    - **Worktree:** `/tmp/response-worktree`\n",
                "    - **Branch:** `fix/response-index`\n",
                "    - **Integration:** `main`\n",
                "    - **Context:** Preserved response evidence.\n",
                "    - **Question:** Keep the repaired projection?\n",
                "    - **Selected:** keep\n",
                "    - **Choices:**\n",
                "      - **keep**: Keep the repaired projection.\n",
                "        - Operator-authored choice context.\n",
                "    - **Next actions:**\n",
                "      - Run the next admission.\n",
                "- second prompt\n",
                "  - **Response {id}**\n",
                "    - **Timestamp:** 2026-11-01T20:02:30.000Z\n",
                "    - **Summary:** {summary}\n",
                "```md\n",
                "- **Response {id}**\n",
                "  - **Summary:** fenced example only\n",
                "```\n",
            ),
            id = RESPONSE_ID,
            summary = SUMMARY,
        );
        assert_eq!(
            inline_response_summaries(&mirrored, RESPONSE_ID),
            [SUMMARY.to_string()],
            "timestamps do not split identical cross-tree evidence"
        );

        let conflicting = format!(
            concat!(
                "- **Response {id}**\n",
                "  - **Timestamp:** 2026-11-01T20:01:15.000Z\n",
                "  - **Summary:** alpha\n",
                "- **Response {id}**\n",
                "  - **Timestamp:** 2026-11-01T20:01:15.000Z\n",
                "  - **Summary:** beta\n",
            ),
            id = RESPONSE_ID,
        );
        assert_eq!(
            inline_response_summaries(&conflicting, RESPONSE_ID).len(),
            2,
            "different summaries must remain ambiguous"
        );

        let malformed = [
            format!(
                "- **Response {RESPONSE_ID}**\n  - **Timestamp:** now\n- **Summary:** sibling\n"
            ),
            format!(
                "- **Response {RESPONSE_ID}**\n  - **Timestamp:** now\n    - **Summary:** too deep\n"
            ),
            format!("- **Response {RESPONSE_ID}**\n  - **Summary:** missing timestamp\n"),
            format!("- **Response {RESPONSE_ID}**\n  - **Timestamp:** now\n  - **Summary:**\n"),
            format!(
                "- **Response {RESPONSE_ID}**\n  - **Timestamp:** now\n\t- **Summary:** tabbed\n"
            ),
            format!(
                "- **Response {RESPONSE_ID}**\n  - **Timestamp:** now\n  - **Summary:** first\n  - **Summary:** second\n"
            ),
            format!(
                "- **Response {RESPONSE_ID}**\n  - **Timestamp:** now\n  - **Timestamp:** later\n  - **Summary:** duplicate timestamp\n"
            ),
            format!(
                "- **Response {RESPONSE_ID}**\n  - **Summary:** wrong order\n  - **Timestamp:** now\n"
            ),
            format!(
                "- **Response {RESPONSE_ID}**\n  - **Timestamp:** now\n  - **Summary:** valid\n  - **Unknown:** must fail closed\n"
            ),
            concat!(
                "- **Response [#r-deadbeefcafe]**\n",
                "  - **Timestamp:** now\n",
                "  - **Summary:** wrong id\n",
            )
            .to_string(),
        ];
        for content in malformed {
            assert!(
                inline_response_summaries(&content, RESPONSE_ID).is_empty(),
                "malformed projection was accepted:\n{content}"
            );
        }

        let leading_blocker = format!(
            "- **Response {RESPONSE_ID}**\n  - **Blocker:** session limit stopped the worker\n  - **Timestamp:** now\n  - **Summary:** kept\n"
        );
        assert_eq!(
            inline_response_summaries(&leading_blocker, RESPONSE_ID),
            ["kept".to_string()],
            "a leading blocker must not invalidate the summary"
        );

        let legacy = format!("- **Response {RESPONSE_ID}:** legacy summary\n");
        assert_eq!(
            inline_response_summaries(&legacy, RESPONSE_ID),
            ["legacy summary".to_string()],
            "legacy one-line evidence remains readable"
        );
        let legacy_ambiguous =
            format!("- **Response {RESPONSE_ID}:** same\n- **Response {RESPONSE_ID}:** same\n");
        assert_eq!(
            inline_response_summaries(&legacy_ambiguous, RESPONSE_ID).len(),
            2,
            "legacy duplicate evidence keeps its existing ambiguity semantics"
        );
    }

    #[test]
    fn committed_structured_response_summary_is_restored_to_the_tracked_index() {
        const RESPONSE_ID: &str = "[#r-a1b9cb2aef83]";
        const SUMMARY: &str = "Use semantic child roles, not a blanket parent exception.";
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let initial = concat!(
            "<!-- agent:queue -->\n",
            "- first prompt\n",
            "- second prompt\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, initial).unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(dir.path(), &["commit", "-q", "-m", "initial"]);

        let historical = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ~~first prompt~~ — auto-struck: response: {id}\n",
                "  - **Response {id}**\n",
                "    - **Timestamp:** 2026-11-01T20:01:15.000Z\n",
                "    - **Summary:** {summary}\n",
                "    - **What changed:** {detail}\n",
                "      1. Updated the fixture. {detail}\n",
                "         - Retained nested evidence. {detail}\n",
                "    - **State:** Integrated\n",
                "    - **Guidance:** No operator action remains.\n",
                "- ~~second prompt~~ — auto-struck: response: {id}\n",
                "  - **Response {id}**\n",
                "    - **Timestamp:** 2026-11-01T20:01:15.000Z\n",
                "    - **Summary:** {summary}\n",
                "    - **What changed:** Updated the fixture.\n",
                "    - **Verification:** The review passed.\n",
                "    - **Action items:** None.\n",
                "    - **State:** Integrated\n",
                "    - **Guidance:** No operator action remains.\n",
                "<!-- /agent:queue -->\n",
                "~~~md\n",
                "- **Response {id}**\n",
                "  - **Summary:** conflicting fenced example\n",
                "~~~\n",
            ),
            id = RESPONSE_ID,
            summary = SUMMARY,
            detail = agent_doc_markdown_ast::overlay::RESPONSE_DETAIL_MARKER,
        );
        std::fs::write(&doc, &historical).unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(
            dir.path(),
            &["commit", "-q", "-m", "committed structured response"],
        );

        let recovered = recover_response(&doc, RESPONSE_ID, None).unwrap();
        let ResponseRecovery::Found(recovered) = recovered else {
            panic!("committed structured response should be recoverable")
        };
        assert_eq!(recovered.source, RecoverySource::GitHistoryCompatibility);
        assert!(recovered.content.contains(SUMMARY), "{}", recovered.content);

        assert_eq!(
            restore_inline_response_references_from_git(&doc, &historical).unwrap(),
            [RESPONSE_ID.to_string()]
        );
        let index = parse_response_index_file(&response_index_path(&doc)).unwrap();
        assert_eq!(index[RESPONSE_ID].action, "restored");
        let archive = std::fs::read_to_string(exchange_archive_path(&doc)).unwrap();
        assert!(archive.contains(SUMMARY), "{archive}");
        assert!(archive.contains(&format!("**Response {RESPONSE_ID}**")));
        assert!(
            dangling_response_references(&doc, &historical)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn committed_inline_response_summary_is_restored_to_the_tracked_index() {
        const RESPONSE_ID: &str = "[#r-f656df4698e6]";
        const UNRELATED_ID: &str = "[#r-deadbeefcafe]";
        const SUMMARY: &str = "Implemented and installed. Every open agent:todo now emits a selector-preserving todo_sync_required preflight obligation.";
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let initial = concat!(
            "<!-- agent:queue -->\n",
            "- agent-doc issues in sdk-dev.md\n",
            "  - The same response was duplicated for several queue items.\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, initial).unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(dir.path(), &["commit", "-q", "-m", "initial"]);

        let historical = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- agent-doc issues in sdk-dev.md\n",
                "  - ~~The same response was duplicated for several queue items.~~ — auto-struck: response: {id}\n",
                "    - **Response {id}:** {summary}\n",
                "  - ~~unrelated unresolved item~~ — auto-struck: response: {unrelated}\n",
                "<!-- /agent:queue -->\n",
                "```md\n",
                "- **Response {id}:** example only\n",
                "```\n",
            ),
            id = RESPONSE_ID,
            summary = SUMMARY,
            unrelated = UNRELATED_ID,
        );
        std::fs::write(&doc, &historical).unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(
            dir.path(),
            &["commit", "-q", "-m", "committed inline response"],
        );

        let recovered = recover_response(&doc, RESPONSE_ID, None).unwrap();
        let ResponseRecovery::Found(recovered) = recovered else {
            panic!("committed inline response should be recoverable")
        };
        assert_eq!(recovered.source, RecoverySource::GitHistoryCompatibility);
        assert!(recovered.content.contains(SUMMARY), "{}", recovered.content);
        assert!(
            recovered
                .content
                .contains(&format!("**Response {RESPONSE_ID}**"))
        );

        assert_eq!(
            restore_inline_response_references_from_git(&doc, &historical).unwrap(),
            [RESPONSE_ID.to_string()]
        );
        let index = parse_response_index_file(&response_index_path(&doc)).unwrap();
        assert_eq!(index[RESPONSE_ID].action, "restored");
        let archive = std::fs::read_to_string(exchange_archive_path(&doc)).unwrap();
        assert!(archive.contains(SUMMARY), "{archive}");
        assert!(archive.contains(&format!("**Response {RESPONSE_ID}**")));
        assert_eq!(
            dangling_response_references(&doc, &historical).unwrap(),
            [UNRELATED_ID.to_string()],
            "bounded recovery must not cover an unrelated true orphan"
        );
        assert_eq!(
            restore_inline_response_references_from_git(&doc, &historical).unwrap(),
            Vec::<String>::new(),
            "restoration is idempotent once the tracked index resolves the id"
        );
    }

    /// `#archiverefcap` (2026-12-06, agent-doc-bugs.md): session-check failed
    /// with "document references 67 response ids; bounded compatibility
    /// recovery limit is 64" although every reference was live in
    /// `agent:exchange`. The bound now applies only to ids that need a
    /// Git-history lookup.
    #[test]
    fn many_live_response_references_do_not_trip_the_recovery_bound() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        let ids = (0..70)
            .map(|n| format!("[#r-{:012x}]", 0xa00000000000u64 + n))
            .collect::<Vec<_>>();
        let mut content = String::from("<!-- agent:exchange -->\n");
        for (n, id) in ids.iter().enumerate() {
            content.push_str(&format!("### Re: item {n} {id}\n\nResult {n}.\n\n"));
        }
        content.push_str("<!-- /agent:exchange -->\n<!-- agent:queue -->\n");
        for (n, id) in ids.iter().enumerate() {
            content.push_str(&format!("- ~~item {n}~~ — auto-struck: response: {id}\n"));
        }
        content.push_str("<!-- /agent:queue -->\n");
        std::fs::write(&doc, &content).unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(dir.path(), &["commit", "-q", "-m", "many live responses"]);

        assert_eq!(extract_response_reference_ids(&content).len(), 70);
        assert_eq!(response_ids_in_content(&content).len(), 70);
        assert_eq!(
            committed_inline_response_references_restorable_from_git(&doc, &content, &content)
                .unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            restore_committed_inline_response_references_from_git(&doc, &content, &content)
                .unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            restore_inline_response_references_from_git(&doc, &content).unwrap(),
            Vec::<String>::new()
        );
    }

    /// `#archiverefcap`: more unresolved references than the bound recover a
    /// bounded batch per pass instead of failing the whole check.
    #[test]
    fn unresolved_response_references_over_the_bound_recover_in_batches() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "<!-- agent:queue -->\n<!-- /agent:queue -->\n").unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(dir.path(), &["commit", "-q", "-m", "initial"]);

        let ids = (0..INLINE_RESPONSE_RECOVERY_LOOKUP_LIMIT + 3)
            .map(|n| format!("[#r-{:012x}]", 0xb00000000000u64 + n as u64))
            .collect::<Vec<_>>();
        let mut historical = String::from("<!-- agent:queue -->\n");
        for (n, id) in ids.iter().enumerate() {
            historical.push_str(&format!(
                "- ~~item {n}~~ — auto-struck: response: {id}\n  - **Response {id}:** completed item {n}\n"
            ));
        }
        historical.push_str("<!-- /agent:queue -->\n");
        std::fs::write(&doc, &historical).unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(dir.path(), &["commit", "-q", "-m", "many inline responses"]);

        let restorable = committed_inline_response_references_restorable_from_git(
            &doc,
            &historical,
            &historical,
        )
        .unwrap();
        assert_eq!(
            restorable,
            ids[..INLINE_RESPONSE_RECOVERY_LOOKUP_LIMIT].to_vec()
        );

        let first = restore_inline_response_references_from_git(&doc, &historical).unwrap();
        assert_eq!(first, ids[..INLINE_RESPONSE_RECOVERY_LOOKUP_LIMIT].to_vec());
        let second = restore_inline_response_references_from_git(&doc, &historical).unwrap();
        assert_eq!(
            second,
            ids[INLINE_RESPONSE_RECOVERY_LOOKUP_LIMIT..].to_vec()
        );
        assert!(
            dangling_response_references(&doc, &historical)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn orphan_guard_fails_closed_without_history_walk_for_many_ids() {
        const FIRST: &str = "[#r-52dbef4205aa]";
        const SECOND: &str = "[#r-6506a8f157a8]";
        const ABSENT_A: &str = "[#r-a88c13011b60]";
        const ABSENT_B: &str = "[#r-dc3f2ef88a68]";
        const ABSENT_C: &str = "[#r-e87f1e24d1ee]";
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "<!-- agent:queue -->\n<!-- /agent:queue -->\n").unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(dir.path(), &["commit", "-q", "-m", "initial"]);
        let historical = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ~~first~~ — auto-struck: response: {first}\n",
                "  - **Response {first}:** first completed response\n",
                "- ~~second~~ — auto-struck: response: {second}\n",
                "  - **Response {second}:** second completed response\n",
                "<!-- /agent:queue -->\n",
            ),
            first = FIRST,
            second = SECOND,
        );
        std::fs::write(&doc, &historical).unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(
            dir.path(),
            &["commit", "-q", "-m", "two historical responses"],
        );

        let requested = BTreeSet::from([
            FIRST.to_string(),
            SECOND.to_string(),
            ABSENT_A.to_string(),
            ABSENT_B.to_string(),
            ABSENT_C.to_string(),
        ]);
        let dangling =
            dangling_response_references_with_pins(&doc, "live\n", requested.iter().cloned())
                .unwrap();
        assert_eq!(
            dangling,
            vec![
                FIRST.to_string(),
                SECOND.to_string(),
                ABSENT_A.to_string(),
                ABSENT_B.to_string(),
                ABSENT_C.to_string(),
            ]
        );
    }

    /// `#respindexorphan` (2026-11-21, agent-doc-bugs.md and sdk-dev.md): a
    /// queue strike nests a worker hand-back under its row as
    /// `**Response [#r-…]**` with a freshly minted id that no exchange cell
    /// and no index entry owns. Several such projections at once failed the
    /// orphan guard closed ("response index would orphan referenced response
    /// id(s)") although every one was still in the document and HEAD.
    fn handback_projection(row: &str, response_id: &str, summary: &str) -> String {
        let detail = agent_doc_markdown_ast::overlay::RESPONSE_DETAIL_MARKER;
        format!(
            concat!(
                "- ~~{row}~~\n",
                "  - **Response {id}**\n",
                "    - **Timestamp:** 2026-11-21T08:15:26.000Z\n",
                "    - **Summary:** {summary}\n",
                "    - **What changed:** {detail}\n",
                "      - Commit `35983d8` on `main`. {detail}\n",
                "    - **Verification:** {detail}\n",
                "      - `cargo test` passed. {detail}\n",
                "    - **State:** Complete.\n",
                "    - **Guidance:** Delete this tree when you no longer need it.\n",
            ),
            row = row,
            id = response_id,
            summary = summary,
            detail = detail,
        )
    }

    #[test]
    fn respindexorphan_present_queue_projections_are_evidence_and_index_together() {
        const FIRST: &str = "[#r-1a76051712fb]";
        const SECOND: &str = "[#r-2964a3bfb7af]";
        const THIRD: &str = "[#r-6103e5c0afe4]";
        const CONFLICTING: &str = "[#r-92b7ccc53170]";
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let conflicting = format!(
            "{}{}",
            handback_projection("amend core-v1", CONFLICTING, "First summary."),
            handback_projection("amend core-v1 again", CONFLICTING, "A different summary."),
        );
        let content = format!(
            "<!-- agent:queue -->\n{}{}{}{}- open prompt\n<!-- /agent:queue -->\n",
            handback_projection("check the CI run", FIRST, "CI passed for `35983d8`."),
            handback_projection("land the README", SECOND, "The README PR is open."),
            handback_projection("integrate it", THIRD, "Recommendation: integrate."),
            conflicting,
        );
        std::fs::write(&doc, &content).unwrap();

        assert_eq!(
            present_inline_response_ids(&content),
            BTreeSet::from([FIRST.to_string(), SECOND.to_string(), THIRD.to_string()]),
            "conflicting copies of one id prove nothing"
        );
        assert_eq!(
            dangling_response_references(&doc, &content).unwrap(),
            [CONFLICTING.to_string()],
            "present projections are their own evidence; only the conflicting id stays dangling"
        );

        assert_eq!(
            unindexed_inline_response_projection_ids(&doc, &content).unwrap(),
            BTreeSet::from([FIRST.to_string(), SECOND.to_string(), THIRD.to_string()])
        );
        assert_eq!(
            index_inline_response_projections(&doc, &content, None).unwrap(),
            [FIRST.to_string(), SECOND.to_string(), THIRD.to_string()],
            "several projections index together, without the single-id history bridge"
        );
        let index = parse_response_index_file(&response_index_path(&doc)).unwrap();
        for response_id in [FIRST, SECOND, THIRD] {
            assert_eq!(index[response_id].action, "indexed");
        }
        assert!(!index.contains_key(CONFLICTING));
        let archive = std::fs::read_to_string(exchange_archive_path(&doc)).unwrap();
        assert!(archive.contains("CI passed for `35983d8`."), "{archive}");
        assert!(
            index_inline_response_projections(&doc, &content, None)
                .unwrap()
                .is_empty(),
            "indexing is idempotent"
        );

        // The operator deletes the finished trees; the backlinks that cite
        // them keep resolving through the index.
        let trees_deleted = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ~~check the CI run~~ — auto-struck: response: {first}\n",
                "- ~~land the README~~ — auto-struck: response: {second}\n",
                "- ~~integrate it~~ — auto-struck: response: {third}\n",
                "- open prompt\n",
                "<!-- /agent:queue -->\n",
            ),
            first = FIRST,
            second = SECOND,
            third = THIRD,
        );
        assert!(
            dangling_response_references(&doc, &trees_deleted)
                .unwrap()
                .is_empty()
        );
    }

    /// `#handbackrowstructure`: the slim hand-back tree (Summary, Details,
    /// State, Guidance) is the same evidence as the full copy, and its summary
    /// is unchanged when the copied sections leave the row.
    #[test]
    fn slim_handback_tree_with_a_details_row_is_evidence() {
        const ID: &str = "[#r-829e6ed2ad19]";
        let slim = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ### https://example.test/pull/368\n",
                "  - ~~do [#plan]~~\n",
                "    - **Response {id}**\n",
                "      - **Timestamp:** 2026-11-21T23:57:03.000Z\n",
                "      - **Summary:** No agent work is left before the pull request is accepted.\n",
                "      - **State:** Complete.\n",
                "      - **Guidance:** This row is done, but its root item `https://example.test/pull/368` is still open: [#merge] is open.\n",
                "      - **Details:** What changed, Verification and Notes are in the `subagent:plan` hand-back in agent:exchange.\n",
                "  - do [#merge]\n",
                "<!-- /agent:queue -->\n",
            ),
            id = ID,
        );
        assert_eq!(
            present_inline_response_ids(&slim),
            BTreeSet::from([ID.to_string()])
        );
        let full = slim.replace(
            "      - **Details:** What changed, Verification and Notes are in the `subagent:plan` hand-back in agent:exchange.\n",
            "      - **What changed:** Updated the plan.\n      - **Verification:** Read it back.\n",
        );
        assert_eq!(
            committed_inline_response_projection_ids(&slim, &full),
            BTreeSet::from([ID.to_string()]),
            "slimming keeps the committed projection's identity"
        );
    }

    /// `#respindexorphan` follow-up (2026-11-21,
    /// tasks/agent-doc/agent-doc-bugs.md): after `667bff2350` the orphan guard
    /// still named six present hand-back trees (`[#r-0a9ca5faea72]`,
    /// `[#r-0cccf5fc92b3]`, `[#r-6568315e32b4]`, `[#r-7500d4a99269]`,
    /// `[#r-8eb6516470b1]`, `[#r-aa40bd385a0b]`), one more per report-complete,
    /// and blocked every closeout. Two binary-written shapes were rejected:
    /// the operator nests follow-up rows four spaces under a heading row whose
    /// own response tree sits at two, so those rows (and the trees
    /// report-complete strikes onto them) are list children of that response
    /// and the scan swallowed them; and a multi-paragraph worker summary is
    /// rendered as `**Summary:** <marker>` with its text nested beneath.
    #[test]
    fn respindexorphan_trees_under_operator_rows_nested_in_a_response_are_evidence() {
        const OUTER: &str = "[#r-ed4566860530]";
        const STRUCK: &str = "[#r-6568315e32b4]";
        const BLOCK: &str = "[#r-8eb6516470b1]";
        const SIBLING: &str = "[#r-aa57754937ca]";
        let detail = agent_doc_markdown_ast::overlay::RESPONSE_DETAIL_MARKER;
        let content = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ### agent-doc duplicated my prompt above this prompt.\n",
                "  - **Response {outer}**\n",
                "    - **Timestamp:** 2026-11-21T08:31:41.000Z\n",
                "    - **Summary:** Fixed and pushed to agent-doc `main`.\n",
                "    - **What changed:** {d}\n",
                "      - Commit `56a3d3d687`. {d}\n",
                "    - **State:** Follow-up work remains.\n",
                "    - **Guidance:** More work remains. Keep this tree and follow the action items in this response.\n",
                "    - ~~complete the work for this tree ⟦published⟧~~\n",
                "      - **Response {struck}**\n",
                "        - **Timestamp:** 2026-11-21T20:20:16.000Z\n",
                "        - **Summary:** Both earlier fixes are on agent-doc `origin/main`.\n",
                "        - **Verification:** {d}\n",
                "          - `cargo test` passed. {d}\n",
                "        \n",
                "          **Document edit list** for the session document:\n",
                "          1. Replace the struck title. {d}\n",
                "        - **State:** Follow-up work remains.\n",
                "        - **Guidance:** More work remains. Keep this tree and follow the action items in this response.\n",
                "    - 🙋 follow up on an action item: operator: decide. [operator-verify]\n",
                "    - ~~Complete the work. ⟦published⟧~~\n",
                "      - **Response {block}**\n",
                "        - **Timestamp:** 2026-11-21T20:20:16.000Z\n",
                "        - **Summary:** {d}\n",
                "          Both gh commands now return in under a second.\n",
                "        \n",
                "          Why no prompt ever appeared:\n",
                "          - The daemon never contacts the prompter. {d}\n",
                "        - **What changed:** {d}\n",
                "          - New file `~/.local/bin/gh`. {d}\n",
                "        - **State:** Follow-up work remains.\n",
                "        - **Guidance:** More work remains. Keep this tree and follow the action items in this response.\n",
                "        - **Response {sibling}**\n",
                "          - **Timestamp:** 2026-11-21T08:31:41.000Z\n",
                "          - **Summary:** The change is on `main` in all six repositories.\n",
                "          - **State:** Complete.\n",
                "- open prompt\n",
                "<!-- /agent:queue -->\n",
            ),
            outer = OUTER,
            struck = STRUCK,
            block = BLOCK,
            sibling = SIBLING,
            d = detail,
        );
        let all = BTreeSet::from([
            OUTER.to_string(),
            STRUCK.to_string(),
            BLOCK.to_string(),
            SIBLING.to_string(),
        ]);
        assert_eq!(extract_response_reference_ids(&content), all);
        assert_eq!(present_inline_response_ids(&content), all);
        assert_eq!(
            structured_inline_response_summaries(&content, BLOCK),
            BTreeSet::from([concat!(
                "Both gh commands now return in under a second.\n",
                "\n",
                "Why no prompt ever appeared:\n",
                "- The daemon never contacts the prompter.",
            )
            .to_string()]),
            "a block summary's nested text is its evidence, without generated markers"
        );

        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, &content).unwrap();
        assert!(
            dangling_response_references(&doc, &content)
                .unwrap()
                .is_empty(),
            "present nested trees never orphan"
        );
        assert_eq!(
            index_inline_response_projections(&doc, &content, None).unwrap(),
            all.iter().cloned().collect::<Vec<_>>(),
            "the commit boundary indexes every nested tree"
        );

        // An empty block summary proves nothing.
        let empty_block = format!(
            concat!(
                "- ~~row~~\n",
                "  - **Response {block}**\n",
                "    - **Timestamp:** 2026-11-21T20:20:16.000Z\n",
                "    - **Summary:** {d}\n",
                "    - **State:** Complete.\n",
            ),
            block = BLOCK,
            d = detail,
        );
        assert!(present_inline_response_ids(&empty_block).is_empty());
        // A stray child before the summary still rejects the projection.
        let stray_before_summary = format!(
            concat!(
                "  - **Response {block}**\n",
                "    - **Timestamp:** 2026-11-21T20:20:16.000Z\n",
                "    - an operator reply\n",
                "    - **Summary:** Late summary.\n",
            ),
            block = BLOCK,
        );
        assert!(present_inline_response_ids(&stray_before_summary).is_empty());
    }

    /// 2026-11-22, tasks/agent-doc/agent-doc-bugs.md: every
    /// session-check and `repair --session-check-heal` refused with "response
    /// index would orphan referenced response id(s): [#r-37bf1620fdbd],
    /// [#r-4648c2dbc549], [#r-4fd1a32bc2c5]" while all three trees were in
    /// the document. They sat under a response that is itself nested under
    /// the `Guidance` line of another response: one under a struck answer row
    /// inside an `Action items` detail, two under struck rows that are direct
    /// children of that response. The single running projection candidate
    /// owned every deeper line, so the outer tree swallowed them (the
    /// `Guidance` child invalidated it, an `Action items` detail skipped its
    /// subtree) and none started a projection of its own, while the reference
    /// extractor still counted every `**Response [#r-…]**` item. Responses
    /// also gained a `**Remaining:**` container that the scan rejected as an
    /// unknown label. Cut down from the live tree, anonymized.
    #[test]
    fn every_nested_response_item_is_its_own_projection() {
        const OUTER: &str = "[#r-1c0a7e5d2b90]";
        const GUIDANCE_CHILD: &str = "[#r-2d1b8f6e3ca1]";
        const ANSWER: &str = "[#r-3e2c9a7f4db2]";
        const SHORT_LIST: &str = "[#r-4f3dab805ec3]";
        const INSTALL: &str = "[#r-5a4ebc916fd4]";
        let d = agent_doc_markdown_ast::overlay::RESPONSE_DETAIL_MARKER;
        let content = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ~~stop the ack-text strike from copying a sibling tree~~\n",
                "  - **Response {outer}**\n",
                "    - **Timestamp:** 2026-11-21T19:00:00.000Z\n",
                "    - **Summary:** Fixed and pushed to `main`.\n",
                "    - **What changed:** {d}\n",
                "      - Commit `d9190e1d6a` on `main`. {d}\n",
                "    - **Action items:** {d}\n",
                "      - agent: check the CI run for `d9190e1d6a`. {d}\n",
                "    - **Next actions:** {d}\n",
                "      - Coordinator installs and closes the item. {d}\n",
                "        - ~~Do the next actions.~~\n",
                "          - ~~What is the status of the parent row?~~\n",
                "    - **Remaining:**\n",
                "      - operator: unlock the keyring once {d}\n",
                "    - **State:** Follow-up work remains.\n",
                "    - **Guidance:** More work remains. Keep this tree and follow the action items in this response.\n",
                "      - **Response {guidance_child}**\n",
                "        - **Timestamp:** 2026-11-21T20:20:16.000Z\n",
                "        - **Summary:** {d}\n",
                "          Both commands now return in under a second.\n",
                "          Why no prompt ever appeared:\n",
                "          - The daemon never contacts the prompter. {d}\n",
                "        - **What changed:** {d}\n",
                "          - **New wrapper:** {d}\n",
                "            - It reads the token from the unlocked keyring. {d}\n",
                "        - **Action items:** {d}\n",
                "          - operator: unlock the keyring once, which needs your password. [operator-verify] {d}\n",
                "            - ~~Present the password prompt and complete.~~\n",
                "              - **Response {answer}**\n",
                "                - **Timestamp:** 2026-11-22T19:09:18.000Z\n",
                "                - **Summary:** The keyring was already unlocked, so no prompt was shown.\n",
                "                - **Details:** What changed and Verification are in the hand-back in agent:exchange.\n",
                "                - **State:** Complete.\n",
                "                - **Guidance:** This row is done. Safe to delete this completed row.\n",
                "        - **Notes:** {d}\n",
                "          - The keyring daemon's stuck queue remains. {d}\n",
                "        - **Next actions:** {d}\n",
                "          - None for agents. {d}\n",
                "        - **State:** Follow-up work remains.\n",
                "        - **Guidance:** More work remains. Keep this tree and follow the action items in this response.\n",
                "        - ~~Complete the rest of the work as a short list. [#q-789433648fa7] ⟦published⟧~~\n",
                "          - **Response {short_list}**\n",
                "            - **Timestamp:** 2026-11-22T19:29:26.000Z\n",
                "            - **Summary:** Every response tree with work left now shows a short Remaining list.\n",
                "            - **Details:** The full hand-back is in agent:exchange.\n",
                "            - **State:** Complete.\n",
                "            - **Guidance:** Its action items moved to their own follow-up rows.\n",
                "        - ~~follow up on an action item: agent: run the single install.~~\n",
                "          - **Response {install}**\n",
                "            - **Timestamp:** 2026-11-22T19:29:26.000Z\n",
                "            - **Summary:** {d}\n",
                "              - The fix is now installed. {d}\n",
                "            - **State:** Complete.\n",
                "- open prompt\n",
                "<!-- /agent:queue -->\n",
            ),
            outer = OUTER,
            guidance_child = GUIDANCE_CHILD,
            answer = ANSWER,
            short_list = SHORT_LIST,
            install = INSTALL,
            d = d,
        );
        let all = BTreeSet::from([
            OUTER.to_string(),
            GUIDANCE_CHILD.to_string(),
            ANSWER.to_string(),
            SHORT_LIST.to_string(),
            INSTALL.to_string(),
        ]);
        assert_eq!(extract_response_reference_ids(&content), all);
        assert_eq!(
            present_inline_response_ids(&content),
            all,
            "every response item the reference extractor counts is its own projection"
        );

        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, &content).unwrap();
        assert!(
            dangling_response_references(&doc, &content)
                .unwrap()
                .is_empty(),
            "present nested trees never orphan"
        );

        // The guard keeps its protection: a backlink to a response that is
        // in neither the document nor the index is still refused, however
        // deep the present trees around it are.
        const MISSING: &str = "[#r-6b5fcd027ae5]";
        let with_missing = content.replace(
            "- open prompt\n",
            &format!("- ~~gone row~~ — auto-struck: response: {MISSING}\n- open prompt\n"),
        );
        std::fs::write(&doc, &with_missing).unwrap();
        assert_eq!(
            dangling_response_references(&doc, &with_missing).unwrap(),
            [MISSING.to_string()]
        );
        // A response item with no summary evidence is still not a projection,
        // even when it is nested.
        let no_summary = content.replace(
            "                - **Summary:** The keyring was already unlocked, so no prompt was shown.\n",
            "",
        );
        assert!(!present_inline_response_ids(&no_summary).contains(ANSWER));
        // An unknown label still fails closed for its own projection only.
        let unknown_label = content.replace(
            "            - **Details:** The full hand-back is in agent:exchange.\n",
            "            - **Invented:** not response metadata.\n",
        );
        let present = present_inline_response_ids(&unknown_label);
        assert!(!present.contains(SHORT_LIST));
        assert!(present.contains(INSTALL) && present.contains(GUIDANCE_CHILD));
        // A response item inside a fence is documentation, never a projection.
        let fenced = format!(
            "```\n- **Response {MISSING}**\n  - **Timestamp:** 2026-11-22T19:29:26.000Z\n  - **Summary:** Example.\n```\n{content}"
        );
        assert_eq!(present_inline_response_ids(&fenced), all);
    }

    /// 2026-11-22, tasks/agent-doc/agent-doc-bugs.md: after the nested-tree
    /// fix, every closeout refused again with "response index would orphan
    /// referenced response id(s): [#r-4648c2dbc549], [#r-4fd1a32bc2c5],
    /// [#r-5222e742146c]". Two causes, both here.
    ///
    /// A present tree whose `**Summary:**` the renderer split into its first
    /// sentence plus one marked child bullet per later sentence
    /// (`agent_doc_queue::prose_split`) was rejected: the children read as
    /// stray nested content. The split pieces are summary evidence, joined
    /// with one space back into the single-line value.
    #[test]
    fn split_prose_summary_and_sections_are_evidence() {
        const ID: &str = "[#r-5a2be742146c]";
        let d = agent_doc_markdown_ast::overlay::RESPONSE_DETAIL_MARKER;
        let split = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- ### 🙋 follow up on an action item: operator: decide the package layout.\n",
                "  - ~~I authorize the combined package. ⟦published⟧~~\n",
                "    - **Response {id}**\n",
                "      - **Timestamp:** 2026-11-22T23:06:45.000Z\n",
                "      - **Summary:** The tool now ships one combined package for every supported build.\n",
                "        - It replaces the two separate packages. {d}\n",
                "        - It is pushed to `main` as `3b3561a1b1`. {d}\n",
                "      - **Notes:** The first note is long enough to have been split by the renderer.\n",
                "        - The second note follows as its own sentence. {d}\n",
                "      - **Details:** The full hand-back is in agent:exchange.\n",
                "      - **State:** Complete.\n",
                "      - **Guidance:** ✅ Done. Its action items moved to follow-up rows.\n",
                "  - 🙋 follow up on an action item: operator: restart the IDE.\n",
                "<!-- /agent:queue -->\n",
            ),
            id = ID,
            d = d,
        );
        assert_eq!(
            present_inline_response_ids(&split),
            BTreeSet::from([ID.to_string()])
        );
        assert_eq!(
            structured_inline_response_summaries(&split, ID),
            BTreeSet::from([concat!(
                "The tool now ships one combined package for every supported build. ",
                "It replaces the two separate packages. ",
                "It is pushed to `main` as `3b3561a1b1`.",
            )
            .to_string()]),
            "a split summary keeps the identity of its single-line form"
        );
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, &split).unwrap();
        assert!(
            dangling_response_references(&doc, &split)
                .unwrap()
                .is_empty()
        );
        // Only marked sentence children are split prose: an unmarked child
        // under the summary still rejects the projection.
        let unmarked = split.replace(&format!("separate packages. {d}"), "separate packages.");
        assert!(present_inline_response_ids(&unmarked).is_empty());
    }

    /// The other cause: two finished trees were deleted after agent-doc said
    /// they were safe to delete, and their ids stayed pinned by a hand-back
    /// cell in `agent:exchange` whose heading and `> ` quoted prompt quoted a
    /// queue item that mentioned `**Response [#r-…]**` blocks and listed the
    /// ids. Only an id in a binary-written reference slot pins a response.
    #[test]
    fn quoted_and_prose_ids_in_exchange_never_pin_a_response() {
        const DELETED_A: &str = "[#r-46a8c2dbc549]";
        const DELETED_B: &str = "[#r-4fd1a32bc2c5]";
        const MISSING: &str = "[#r-6b5fcd027ae5]";
        const HEADING_OWN: &str = "[#r-7c6ade138bf6]";
        let item = format!(
            "fix: the orphan guard misses deeply nested **Response [#r-…]** blocks ({DELETED_A}, {DELETED_B}) and treats them as dangling"
        );
        let content = format!(
            concat!(
                "<!-- agent:exchange -->\n",
                "### Re: Subagent completed: `subagent:sample` returned work for queue item “{item}” — agent-doc\n",
                "\n",
                "> {item} ⟦published⟧\n",
                "\n",
                "> The old code gave the 2-id refusal ({a}, {b}).\n",
                "> - ~~row~~ — auto-struck: response: {a}\n",
                "> **Response {b}**\n",
                "\n",
                "Prose that names {a} outside any reference slot.\n",
                "<!-- /agent:exchange -->\n",
                "<!-- agent:queue -->\n",
                "- open prompt\n",
                "<!-- /agent:queue -->\n",
            ),
            item = item,
            a = DELETED_A,
            b = DELETED_B,
        );
        assert!(
            extract_response_reference_ids(&content).is_empty(),
            "{:?}",
            extract_response_reference_ids(&content)
        );
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, &content).unwrap();
        assert!(
            dangling_response_references(&doc, &content)
                .unwrap()
                .is_empty(),
            "a deleted tree quoted only in exchange prose never blocks closeout"
        );

        // Structural slots still pin, and a missing response is still refused.
        let structural = format!(
            concat!(
                "### Re: a response heading {own}\n",
                "### ~~Re: a struck response heading {own2}~~ (HEAD)\n",
                "- ~~row~~ — auto-struck: addressed this cycle; response: {missing}\n",
                "  - %% response {a} %%\n",
                "  - **Response {b}:** Historical summary.\n",
            ),
            own = HEADING_OWN,
            own2 = "[#r-8d7befa49c07]",
            missing = MISSING,
            a = DELETED_A,
            b = DELETED_B,
        );
        assert_eq!(
            extract_response_reference_ids(&structural),
            BTreeSet::from([
                HEADING_OWN.to_string(),
                "[#r-8d7befa49c07]".to_string(),
                MISSING.to_string(),
                DELETED_A.to_string(),
                DELETED_B.to_string(),
            ])
        );
        let with_missing = content.replace(
            "- open prompt\n",
            &format!("- ~~gone row~~ — auto-struck: response: {MISSING}\n- open prompt\n"),
        );
        std::fs::write(&doc, &with_missing).unwrap();
        assert_eq!(
            dangling_response_references(&doc, &with_missing).unwrap(),
            [MISSING.to_string()]
        );
    }

    #[test]
    fn decision_pins_are_dangling_without_verified_live_or_archive_evidence() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live\n").unwrap();
        let pinned = "[#r-0123456789ab]".to_string();

        assert_eq!(
            dangling_response_references_with_pins(&doc, "live\n", [pinned.clone()]).unwrap(),
            [pinned]
        );
    }

    #[test]
    fn decision_pins_are_excluded_from_retained_state_gc_input() {
        let first = response("first", "keep pinned");
        let second = response("second", "collect durable");
        let archive = format!("{first}{second}");
        let first_id = response_nodes(&first)[0].0.clone();
        let gc = unpinned_response_content(&archive, &BTreeSet::from([first_id]));
        assert!(!gc.contains("keep pinned"));
        assert!(gc.contains("collect durable"));
    }

    #[test]
    fn git_trailer_candidate_is_checksum_verified_before_recovery() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live\n").unwrap();
        let write = write_exchange_archive(&doc, &response("first", "body from git")).unwrap();
        let response_id = write.entries[0].response_id.clone();
        let message = append_affected_id_trailers(
            "compact",
            "session.md",
            [response_id.clone()],
            std::iter::empty(),
        );
        git(
            dir.path(),
            &[
                "add",
                "session.md",
                "session.exchange-archive.md",
                "session.response-index.md",
            ],
        );
        git(dir.path(), &["commit", "-q", "-m", &message]);
        std::fs::remove_file(&write.archive_path).unwrap();
        std::fs::remove_file(&write.index_path).unwrap();

        let (outcome, metrics) = recover_response_with_metrics(&doc, &response_id, None).unwrap();
        assert_eq!(metrics.route, "git-trailer");
        assert_eq!(metrics.git_candidates_checked, 1);
        match outcome {
            ResponseRecovery::Found(found) => {
                assert_eq!(found.source, RecoverySource::GitTrailerCandidate);
                assert!(found.content.contains("body from git"));
                assert!(found.commit.is_some());
            }
            other => panic!("unexpected recovery: {other:?}"),
        }
    }

    #[test]
    fn response_lookup_routes_are_bounded_and_measured_at_scale() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live\n").unwrap();
        const SCALE: usize = 100;
        let cells = (0..SCALE)
            .map(|n| response(&format!("topic {n}"), &format!("body {n}")))
            .collect::<String>();
        let write = write_exchange_archive(&doc, &cells).unwrap();
        let response_id = write.entries[61].response_id.clone();

        let (_, cold) = recover_response_with_metrics(&doc, &response_id, None).unwrap();
        assert_eq!(cold.route, "tracked-index");
        assert_eq!(cold.git_candidates_checked, 0);

        let rebuild_started = std::time::Instant::now();
        assert_eq!(rebuild_response_location_cache(&doc).unwrap(), SCALE);
        let rebuild_micros = rebuild_started.elapsed().as_micros();
        std::fs::remove_file(&write.index_path).unwrap();
        let (_, cached) = recover_response_with_metrics(&doc, &response_id, None).unwrap();
        assert_eq!(cached.route, "sqlite-cache");
        assert_eq!(cached.git_candidates_checked, 0);

        eprintln!(
            "[perf] response-index entries={} cold_us={} cached_us={} rebuild_us={} shard_bound={}",
            SCALE,
            cold.elapsed_micros,
            cached.elapsed_micros,
            rebuild_micros,
            MAX_RESPONSE_ARCHIVE_SHARDS,
        );
        // The timings above are a perf log, not assertions: wall-clock bounds
        // failed on loaded CI runners without any code change. The regression
        // properties are asserted structurally: neither route consults Git
        // history (`git_candidates_checked == 0`), each route is the indexed
        // one, and rebuild covers exactly the indexed entries.
    }

    #[test]
    fn ambiguous_deletion_offers_structured_choices_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "operator authority\n").unwrap();
        let before = std::fs::read_to_string(&doc).unwrap();
        let missing = "[#r-0123456789ab]";

        let outcome = recover_response(&doc, missing, None).unwrap();
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), before);
        assert_eq!(
            outcome,
            ResponseRecovery::NeedsEditorDecision {
                response_id: missing.to_string(),
                reason: "retained state, the response index/archive, checksum-verified Git trailer candidates, and the bounded legacy-history compatibility scan did not prove one authoritative response".to_string(),
                choices: vec![RecoveryChoice::Restore, RecoveryChoice::DetachReference, RecoveryChoice::ReplaceEvidence],
            }
        );
    }

    #[test]
    fn affected_id_trailers_are_sorted_deduplicated_and_support_decisions() {
        let message = append_affected_id_trailers(
            "agent-doc(session): now",
            "notes/session.md",
            [
                "[#r-bbbbbbbbbbbb]".to_string(),
                "[#r-aaaaaaaaaaaa]".to_string(),
                "[#r-bbbbbbbbbbbb]".to_string(),
            ],
            ["d-z".to_string(), "d-a".to_string(), "d-a".to_string()],
        );
        assert_eq!(
            message
                .matches("Agent-Doc-Response: r-bbbbbbbbbbbb")
                .count(),
            1
        );
        assert!(message.find("r-aaaaaaaaaaaa").unwrap() < message.find("r-bbbbbbbbbbbb").unwrap());
        assert!(
            message.find("Agent-Doc-Decision: d-a").unwrap()
                < message.find("Agent-Doc-Decision: d-z").unwrap()
        );
        assert!(message.contains("Agent-Doc-Document: notes/session.md"));
    }

    #[test]
    fn changed_response_body_is_affected_even_when_lookup_marker_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live\n").unwrap();
        let response_id = "[#r-0123456789ab]";
        let before = format!("### Re: stable\n\n**Response {response_id}**\n\nold body\n");
        let after = before.replace("old body", "new body");

        assert_eq!(
            affected_response_ids_for_commit(&doc, Some(&before), &after).unwrap(),
            BTreeSet::from([response_id.to_string()]),
        );
    }

    const DUP_ID: &str = "[#r-0a0b0c0d0e0f]";

    fn dup_claimants() -> (String, String, String) {
        let first = format!("### Re: first claimant {DUP_ID}\n\nFirst claimant body.\n");
        let second = format!(
            "❯ restate the locator\n\n### Re: second claimant {DUP_ID}\n\nSecond claimant body.\n"
        );
        let both = format!("{first}\n{second}");
        (first, second, both)
    }

    fn claimant_checksums(content: &str) -> Vec<String> {
        terminal_response_cells(content)
            .into_iter()
            .filter(|(id, _, _)| id == DUP_ID)
            .map(|(_, response, _)| agent_doc_hash::content_hash(&response))
            .collect()
    }

    #[test]
    fn duplicate_id_claimants_are_all_archived_and_the_index_stays_proven() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live\n").unwrap();
        let (_, _, both) = dup_claimants();
        let checksums = claimant_checksums(&both);
        assert_eq!(
            checksums.len(),
            2,
            "fixture must hold two claimants of one id"
        );
        assert_ne!(checksums[0], checksums[1]);

        let write = write_exchange_archive(&doc, &both).unwrap();
        let archive = std::fs::read_to_string(&write.archive_path).unwrap();
        assert!(archive.contains("First claimant body."), "{archive}");
        assert!(
            archive.contains("Second claimant body."),
            "a later claimant's bytes were dropped:\n{archive}"
        );
        assert_eq!(archive.matches("<a id=\"r-0a0b0c0d0e0f\"></a>").count(), 1);
        let index = parse_response_index_file(&write.index_path).unwrap();
        assert_eq!(index[DUP_ID].content_sha256, checksums[0]);
        assert!(
            verified_indexed_response_ids(&doc)
                .unwrap()
                .contains(DUP_ID)
        );

        let again = write_exchange_archive(&doc, &both).unwrap();
        assert_eq!(
            std::fs::read_to_string(&again.archive_path).unwrap(),
            archive
        );
        assert_eq!(again.entries, write.entries);
    }

    #[test]
    fn framed_archive_scan_preserves_repeated_locator_response_boundaries() {
        let anchored = "### Re: recovered inline queue response\n\nfirst revision\n\n**Response [#r-111111111111]**\n\n";
        let archive = format!(
            "❯ Archived response locator {DUP_ID}\n\n<a id=\"r-0a0b0c0d0e0f\"></a>\n{anchored}\
❯ Archived response locator {DUP_ID}\n\n### Re: recovered inline queue response\n\nterminal revision\n\n**Response {DUP_ID}**\n"
        );
        let mut expected = response_nodes(&archive).into_iter().fold(
            BTreeMap::<String, BTreeSet<String>>::new(),
            |mut checksums, (response_id, body)| {
                checksums
                    .entry(response_id)
                    .or_default()
                    .insert(agent_doc_hash::content_hash(&body));
                checksums
            },
        );
        expected
            .get_mut(DUP_ID)
            .unwrap()
            .insert(agent_doc_hash::content_hash(anchored));
        assert_eq!(archive_response_checksums(&archive), expected);
        assert!(
            response_content_by_id(&archive, DUP_ID)
                .unwrap()
                .contains("terminal revision")
        );
    }

    #[test]
    fn checksum_bound_historical_locator_proves_index_lookup_and_archive_receipt() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        std::fs::create_dir(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("session.md");
        let archive_path = exchange_archive_path(&doc);
        let anchor = anchor_for(DUP_ID).unwrap();
        let marker = format!("<a id=\"{anchor}\"></a>");
        let anchored =
            "### Re: first revision\n\nFirst response.\n\n**Response [#r-111111111111]**\n\n";
        let archive = format!(
            "❯ Archived response locator {DUP_ID}\n\n{marker}\n{anchored}\
❯ Archived response locator {DUP_ID}\n\n### Re: later revision\n\nLater response.\n\n**Response {DUP_ID}**\n"
        );
        let entry = ResponseIndexEntry {
            response_id: DUP_ID.to_string(),
            archive_path: relative_slash(dir.path(), &archive_path).unwrap(),
            anchor,
            content_sha256: agent_doc_hash::content_hash(anchored),
            action: "moved".to_string(),
        };
        std::fs::write(&doc, "live\n").unwrap();
        std::fs::write(&archive_path, &archive).unwrap();
        std::fs::write(
            response_index_path(&doc),
            render_response_index(&doc, [&entry]),
        )
        .unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-q", "-m", "compacted archive"]);

        assert_eq!(
            verified_indexed_response_ids(&doc).unwrap(),
            BTreeSet::from([DUP_ID.to_string()])
        );
        assert_eq!(
            read_response_locally(&doc, DUP_ID, None).as_deref(),
            Some(anchored)
        );
        assert_eq!(rebuild_response_location_cache(&doc).unwrap(), 1);
        assert!(record_exchange_archive_receipt(&doc).unwrap().is_some());
        assert!(
            unproven_response_index_entries_restorable_from_git(&doc)
                .unwrap()
                .is_empty()
        );

        for invalid in [
            archive.replace(&marker, "<a id=\"r-222222222222\"></a>"),
            archive.replace("First response.", "Edited response."),
        ] {
            std::fs::write(&archive_path, &invalid).unwrap();
            assert!(verified_indexed_response_ids(&doc).is_err());
            assert!(read_response_locally(&doc, DUP_ID, None).is_none());
            assert!(rebuild_response_location_cache(&doc).is_err());
        }
    }

    #[test]
    fn framed_archive_uses_locator_for_wrapped_response_without_inner_id() {
        let response = "### Re: wrapped retained response\n\nwrapped body\n";
        let archive = format!(
            "❯ Archived response locator {DUP_ID}\n\n\
<a id=\"r-0a0b0c0d0e0f\"></a>\n\
<!-- patch:exchange mode=\"append\" -->\n\
{response}\
<!-- /patch:exchange -->\n\
<!-- patch:recap -->\nrecap text\n<!-- /patch:recap -->\n"
        );
        let checksums = archive_response_checksums(&archive);
        let bounded_response = parse_exchange_nodes(response)
            .into_iter()
            .find(|node| matches!(node.kind, ExchangeNodeKind::Response { .. }))
            .unwrap()
            .render();
        let legacy_response_id = response_nodes(&archive)[0].0.clone();
        let terminal = terminal_response_cells(&archive);

        assert_eq!(checksums.keys().collect::<Vec<_>>(), vec![DUP_ID]);
        assert_eq!(checksums[DUP_ID].len(), 1);
        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0].0, legacy_response_id);
        assert_eq!(terminal[0].1, bounded_response);
        assert_eq!(
            checksums[DUP_ID],
            BTreeSet::from([agent_doc_hash::content_hash(&terminal[0].1)])
        );
    }

    #[test]
    fn retained_patch_rewrites_partial_index_to_bounded_response_checksum() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live\n").unwrap();
        let response = "### Re: wrapped retained response\n\nwrapped body\n";
        let retained = format!(
            "<!-- patch:exchange mode=\"append\" -->\n{response}\
<!-- /patch:exchange -->\n\
<!-- patch:recap -->\nrecap text\n<!-- /patch:recap -->\n"
        );
        let legacy = response_nodes(&retained);
        assert_eq!(legacy.len(), 1);
        let legacy_id = legacy[0].0.clone();
        let legacy_checksum = agent_doc_hash::content_hash(&legacy[0].1);

        let first = write_exchange_archive(&doc, &retained).unwrap();
        let corrected = parse_response_index_file(&first.index_path).unwrap();
        let corrected_checksum = corrected[&legacy_id].content_sha256.clone();
        assert_ne!(corrected_checksum, legacy_checksum);

        let stale_entry = ResponseIndexEntry {
            content_sha256: legacy_checksum,
            ..corrected[&legacy_id].clone()
        };
        std::fs::write(
            &first.index_path,
            render_response_index(&doc, [&stale_entry]),
        )
        .unwrap();

        write_exchange_archive(&doc, &retained).unwrap();
        let repaired = parse_response_index_file(&first.index_path).unwrap();
        assert_eq!(repaired[&legacy_id].content_sha256, corrected_checksum);
        assert!(
            verified_indexed_response_ids(&doc)
                .unwrap()
                .contains(&legacy_id)
        );
    }

    #[test]
    fn revised_claimant_of_an_archived_id_keeps_the_proven_locator() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "live\n").unwrap();
        let (first, second, _) = dup_claimants();
        let first_checksum = claimant_checksums(&first).remove(0);

        write_exchange_archive(&doc, &first).unwrap();
        let write = write_exchange_archive(&doc, &second).unwrap();

        let archive = std::fs::read_to_string(&write.archive_path).unwrap();
        assert!(archive.contains("First claimant body."));
        assert!(archive.contains("Second claimant body."));
        let index = parse_response_index_file(&write.index_path).unwrap();
        assert_eq!(index[DUP_ID].content_sha256, first_checksum);
        assert!(
            verified_indexed_response_ids(&doc)
                .unwrap()
                .contains(DUP_ID)
        );
    }

    /// Reproduce the archive the pre-fix writer left behind: the first
    /// claimant's bytes, an index naming the LAST claimant's checksum.
    fn wedged_archive(doc: &Path) -> String {
        let (first, _, both) = dup_claimants();
        let write = write_exchange_archive(doc, &first).unwrap();
        let mut entries = parse_response_index_file(&write.index_path).unwrap();
        let last = claimant_checksums(&both).pop().unwrap();
        entries.get_mut(DUP_ID).unwrap().content_sha256 = last.clone();
        atomic_write(
            &write.index_path,
            render_response_index(doc, entries.values()).as_bytes(),
        )
        .unwrap();
        last
    }

    #[test]
    fn unproven_index_entry_is_restored_from_document_history() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        let (_, _, both) = dup_claimants();
        std::fs::write(&doc, format!("# Session\n\n{both}")).unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(dir.path(), &["commit", "-q", "-m", "claimants"]);
        let last = wedged_archive(&doc);
        std::fs::write(&doc, "# Session\n\ncompacted\n").unwrap();

        let error = verified_indexed_response_ids(&doc).unwrap_err().to_string();
        assert!(error.contains("archive checksum proof failed for [#r-0a0b0c0d0e0f]"));
        assert!(
            error.contains("`agent-doc session-check` is read-only")
                && error.contains(&format!(
                    "`agent-doc repair {} --session-check-heal`",
                    doc.display()
                )),
            "the refusal must name its recovery path: {error}"
        );

        assert_eq!(
            restore_unproven_response_index_entries_from_git(&doc).unwrap(),
            vec![DUP_ID.to_string()]
        );
        let archive = std::fs::read_to_string(exchange_archive_path(&doc)).unwrap();
        assert!(archive.contains("Second claimant body."), "{archive}");
        assert_eq!(archive.matches("<a id=\"r-0a0b0c0d0e0f\"></a>").count(), 1);
        let index = parse_response_index_file(&response_index_path(&doc)).unwrap();
        assert_eq!(
            index[DUP_ID].content_sha256, last,
            "repair never re-points a checksum"
        );
        assert!(
            verified_indexed_response_ids(&doc)
                .unwrap()
                .contains(DUP_ID)
        );
        assert!(
            restore_unproven_response_index_entries_from_git(&doc)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn unproven_index_entry_without_matching_history_stays_refused() {
        let dir = tempfile::tempdir().unwrap();
        init_repo(dir.path());
        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "# Session\n\ncompacted\n").unwrap();
        git(dir.path(), &["add", "session.md"]);
        git(dir.path(), &["commit", "-q", "-m", "no claimant bytes"]);
        wedged_archive(&doc);

        assert!(
            restore_unproven_response_index_entries_from_git(&doc)
                .unwrap()
                .is_empty()
        );
        let error = verified_indexed_response_ids(&doc).unwrap_err().to_string();
        assert!(error.contains("archive checksum proof failed for [#r-0a0b0c0d0e0f]"));
    }
}
