//! Document-wide runtime lifecycle projection across every queue
//! (`#queuemirrormarkers`).
//!
//! A queue claim, report receipt, and completion cell are keyed by work
//! identity, never by queue id: a claimed identity is held out of every queue's
//! drain, not only the queue it was dispatched from. The visible lifecycle
//! marker and `[#owner#generation]` annotation are a projection of that same
//! durable state, so every queue that displays the identity must show it. A
//! projection that rewrites only the scheduler-selected queue leaves a mirrored
//! or sibling copy frozen at whatever the last pass that selected its queue
//! painted (an expired generation, a released report, a `🚧` whose turn ended).
//!
//! This module owns only the traversal. Callers own the evidence and build the
//! per-queue targets, so the claim command path, preflight maintenance, and the
//! relay reconciler keep one row rule while all of them reach every queue.

use agent_doc_element::element;
use anyhow::Result;
use std::collections::HashSet;

use crate::document_queue::{self, QueueEntry, QueueRowProjection};
use crate::queue_graph::QueueGraph;

/// Binary lifecycle projection is a decoration-only operation on queue rows.
/// This fingerprint deliberately excludes every binary-owned attempt token,
/// owner/report annotation, and legacy child projection, while retaining the
/// row's authored structure and work text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PromptLineageFingerprint {
    multiline: bool,
    indent: usize,
    ordered_marker: Option<String>,
    work: String,
}

fn prompt_lineage_fingerprints(entries: &[QueueEntry]) -> Vec<PromptLineageFingerprint> {
    entries
        .iter()
        .filter_map(|entry| {
            let prompt = match entry {
                QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => prompt,
                _ => return None,
            };
            // Use the document projection grammar here as well as in the
            // projector itself. It has positive-evidence recovery for a torn
            // duplicated owner/lifecycle prefix, so canonical repair of that
            // binary-owned corruption does not look like an authored edit.
            let work = agent_doc_document::queue_projection::strip_priority_markers(&prompt.text);
            let work = strip_finished_hand_off_glyph(work);
            let work = agent_doc_element_queue::subprompts::strip_subprompt_projections(&work)
                .unwrap_or(work);
            Some(PromptLineageFingerprint {
                multiline: prompt.multiline,
                indent: prompt.indent,
                ordered_marker: prompt.ordered_marker.clone(),
                work,
            })
        })
        .collect()
}

/// `#pipeprompt` ` |>`: the `✅` a hand-off row carries once its stage 1
/// finished is binary-owned bookkeeping, exactly as in claim identity
/// ([`agent_doc_element_queue::struck_work_text`],
/// [`document_queue::lineage_claim_text`]). The projector writes it when a
/// `keep` queue reopens a struck top-level ` |>` container
/// (`- ### ~~row |>~~` becomes `- ### ✅ row |>`), so it is never authored
/// work. Only the head line can carry it, and only on a ` |>` row.
fn strip_finished_hand_off_glyph(work: String) -> String {
    let (head, tail) = work
        .split_once('\n')
        .map_or((work.as_str(), None), |(head, tail)| (head, Some(tail)));
    match agent_doc_element_queue::pipe::strip_hand_off_done_glyph(head) {
        Some(rest) => match tail {
            Some(tail) => format!("{rest}\n{tail}"),
            None => rest.to_string(),
        },
        None => work,
    }
}

/// Prove the local conservation law for one runtime-projection rewrite:
///
/// `erase_binary_projection(after) = erase_binary_projection(before)`.
///
/// The equality is ordered and occurrence-sensitive. Consequently a projection
/// cannot duplicate a sibling, weld one row into another, resurrect an older
/// edit lineage, or drop an intentionally repeated prompt. The caller may
/// change lifecycle/owner/report decorations only. Operator edits happen in a
/// different authority transition and become the `before` side of the next
/// projection (`#multieditlineage`). Strike state is intentionally excluded:
/// it is a lifecycle decoration, and a live nested leaf may legitimately
/// reopen its struck structural parent during this same projection.
fn ensure_prompt_lineage_conserved(
    before: &[QueueEntry],
    after: &[QueueEntry],
    queue_id: &str,
) -> Result<()> {
    let before = prompt_lineage_fingerprints(before);
    let after = prompt_lineage_fingerprints(after);
    if before == after {
        return Ok(());
    }
    let index = before
        .iter()
        .zip(&after)
        .position(|(before, after)| before != after)
        .unwrap_or(before.len().min(after.len()));
    anyhow::bail!(
        "runtime queue projection changed authored prompt lineage in queue {queue_id:?}: before_count={} after_count={} first_difference_index={index} before={:?} after={:?} (#multieditlineage)",
        before.len(),
        after.len(),
        before.get(index),
        after.get(index),
    )
}

/// One queue block offered to a target builder.
#[derive(Debug, Clone, Copy)]
pub struct QueueProjectionBlock<'a> {
    /// Canonical queue id (`default` for a lone unkeyed queue).
    pub queue_id: &'a str,
    /// True for the queue the scheduler selects (or the only queue). Executable
    /// leaf strikes remain terminal in every queue. Structural parent strikes
    /// may be lazily derived away inside their own tree when a live child is
    /// present; that is context projection, never claim-driven resurrection.
    pub scheduler_selected: bool,
    /// Parsed body entries of this queue.
    pub entries: &'a [QueueEntry],
}

/// A queue whose runtime projection the lineage guard refused
/// (`#multieditlineage`). Its bytes were left exactly as they were.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedQueueProjection {
    /// Canonical queue id of the refused component.
    pub queue_id: String,
    /// The guard's diagnostic, naming the first differing row.
    pub error: String,
}

/// The result of one document-wide runtime projection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CrossQueueRuntimeProjection {
    /// The projected document when any queue changed.
    pub content: Option<String>,
    /// Queues left unprojected because their rewrite would have changed
    /// authored prompt lineage. Each one is independent of every other queue.
    pub refused: Vec<RefusedQueueProjection>,
}

/// Apply runtime row projections to every queue component of `content`,
/// skipping `skip_queue_id` when the caller already projected that queue with
/// pass-local evidence. The result carries the projected document when any
/// queue changed.
///
/// Queues are rewritten last-to-first so each component's byte range, taken
/// from the one parse of `content`, stays valid while later queues are
/// replaced. A document without a queue is returned unchanged.
///
/// The lineage guard is per queue. A queue whose rewrite would change authored
/// work is left byte-identical and reported in
/// [`CrossQueueRuntimeProjection::refused`]; the other queues still project,
/// because a decoration repaint of one queue's rows owes nothing to another
/// queue's text. A queue for which `required` holds is the one the caller's
/// transition actually writes (the claimed or cleared row's queue): its
/// refusal fails the whole call closed.
pub fn project_runtime_projections_across_queues(
    content: &str,
    skip_queue_id: Option<&str>,
    required: impl Fn(QueueProjectionBlock<'_>) -> bool,
    targets_for: impl FnMut(QueueProjectionBlock<'_>) -> Vec<QueueRowProjection>,
) -> Result<CrossQueueRuntimeProjection> {
    project_across_queues_with(
        content,
        skip_queue_id,
        required,
        targets_for,
        document_queue::project_prompt_runtime_projections_with,
    )
}

fn project_across_queues_with(
    content: &str,
    skip_queue_id: Option<&str>,
    required: impl Fn(QueueProjectionBlock<'_>) -> bool,
    mut targets_for: impl FnMut(QueueProjectionBlock<'_>) -> Vec<QueueRowProjection>,
    project_body: impl Fn(
        &str,
        &[QueueRowProjection],
        document_queue::RuntimeProjectionPolicy,
    ) -> Result<Option<(String, Vec<QueueEntry>)>>,
) -> Result<CrossQueueRuntimeProjection> {
    let components = element::parse(content)?;
    let graph = QueueGraph::parse(content, &components)?;
    let blocks = graph.blocks();
    let selected_occurrence = graph.selected().map(|block| block.occurrence).or_else(|| {
        // Legacy single-queue fallback: the only queue is the selected one even
        // when the scheduler reports it idle or blocked.
        (blocks.len() == 1).then(|| blocks[0].occurrence)
    });
    let mut projected = content.to_string();
    let mut changed = false;
    let mut refused = Vec::new();
    for block in blocks.iter().rev() {
        if skip_queue_id.is_some_and(|skip| skip == block.id) {
            continue;
        }
        let view = QueueProjectionBlock {
            queue_id: &block.id,
            scheduler_selected: selected_occurrence == Some(block.occurrence),
            entries: &block.entries,
        };
        let targets = targets_for(view);
        if targets.is_empty() {
            let body = block.component.content(content);
            let stripped = document_queue::strip_unspanned_empty_list_placeholders(body)?;
            if stripped != body {
                projected = block.component.replace_content(&projected, &stripped);
                changed = true;
            }
            continue;
        }
        let body = block.component.content(content);
        let policy = document_queue::RuntimeProjectionPolicy {
            keep_top_level_unstruck: crate::queue_schedule::queue_keeps_top_level_unstruck(
                &block.component.attrs,
            ),
        };
        if let Some((new_body, _)) = project_body(body, &targets, policy)? {
            let new_entries = document_queue::parse(&new_body)?;
            if let Err(error) =
                ensure_prompt_lineage_conserved(&block.entries, &new_entries, &block.id)
            {
                if required(view) {
                    return Err(error);
                }
                refused.push(RefusedQueueProjection {
                    queue_id: block.id.clone(),
                    error: format!("{error:#}"),
                });
                continue;
            }
            projected = block.component.replace_content(&projected, &new_body);
            changed = true;
        }
    }
    refused.reverse();
    Ok(CrossQueueRuntimeProjection {
        content: changed.then_some(projected),
        refused,
    })
}

#[cfg(test)]
mod projection_lineage_tests {
    use super::*;
    use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};

    fn row(text: &str, marker: QueueLifecycleMarker, owner: &str) -> QueueRowProjection {
        QueueRowProjection {
            identity: None,
            text: text.to_string(),
            marker,
            owner: Some(QueueOwnerProjection {
                owner: owner.to_string(),
                generation: 1,
            }),
            blockers: Vec::new(),
        }
    }

    #[test]
    fn repeated_sibling_projection_around_an_operator_edit_conserves_each_row_once() {
        let base = concat!(
            "<!-- agent:queue -->\n",
            "- first independent worker\n",
            "- second independent worker\n",
            "- my last\n",
            "<!-- /agent:queue -->\n",
        );
        let first = project_runtime_projections_across_queues(
            base,
            None,
            |_| false,
            |_| {
                vec![
                    row(
                        "first independent worker",
                        QueueLifecycleMarker::Claimed,
                        "subagent:first",
                    ),
                    row(
                        "second independent worker",
                        QueueLifecycleMarker::Claimed,
                        "subagent:second",
                    ),
                ]
            },
        )
        .unwrap()
        .content
        .expect("first lifecycle projection");

        // This is a separate operator-authority transition: the third row is
        // edited in place while both sibling attempts remain projected.
        let edited = first.replacen(
            "- my last\n",
            "- my last prompt now contains the complete multi-edit report\n",
            1,
        );
        let second = project_runtime_projections_across_queues(
            &edited,
            None,
            |_| false,
            |_| {
                vec![
                    row(
                        "first independent worker",
                        QueueLifecycleMarker::Running,
                        "subagent:first",
                    ),
                    row(
                        "second independent worker",
                        QueueLifecycleMarker::Running,
                        "subagent:second",
                    ),
                ]
            },
        )
        .unwrap()
        .content
        .expect("second lifecycle projection");

        let components = element::parse(&second).unwrap();
        let queue = components
            .iter()
            .find(|component| component.name == "queue")
            .unwrap();
        let entries = document_queue::parse(queue.content(&second)).unwrap();
        let work = prompt_lineage_fingerprints(&entries);
        assert_eq!(work.len(), 3);
        assert_eq!(work[0].work, "first independent worker");
        assert_eq!(work[1].work, "second independent worker");
        assert_eq!(
            work[2].work,
            "my last prompt now contains the complete multi-edit report"
        );
    }

    #[test]
    fn lineage_conservation_rejects_a_welded_or_duplicated_fork() {
        let before = document_queue::parse(concat!(
            "- first independent worker\n",
            "- second independent worker\n",
            "- my last prompt\n",
        ))
        .unwrap();
        let welded = document_queue::parse(concat!(
            "- first independent worker\n",
            "- second independent worker\n",
            "- my last prompt + first independent worker + second independent worker\n",
        ))
        .unwrap();
        assert!(ensure_prompt_lineage_conserved(&before, &welded, "main").is_err());

        let duplicated = document_queue::parse(concat!(
            "- first independent worker\n",
            "- first independent worker\n",
            "- second independent worker\n",
            "- my last prompt\n",
        ))
        .unwrap();
        assert!(ensure_prompt_lineage_conserved(&before, &duplicated, "main").is_err());
    }

    #[test]
    fn lineage_conservation_allows_lifecycle_strike_changes() {
        let before = document_queue::parse(concat!(
            "- ~~structural parent~~\n",
            "  - live nested leaf\n",
        ))
        .unwrap();
        let after = document_queue::parse(concat!(
            "- structural parent\n",
            "  - ~~live nested leaf~~\n",
        ))
        .unwrap();

        ensure_prompt_lineage_conserved(&before, &after, "main").unwrap();
    }

    #[test]
    fn lineage_conservation_allows_proven_torn_owner_repair() {
        let work = "Several queue items have the wrong state";
        let before = document_queue::parse(&format!(
            "- 🟡 [#subagent:queue-state-fix#3] [#subagent:queue-state-fix#3📥 {work}\n"
        ))
        .unwrap();
        let after =
            document_queue::parse(&format!("- 🟡 [#subagent:queue-state-fix#3] {work}\n")).unwrap();

        ensure_prompt_lineage_conserved(&before, &after, "main").unwrap();
    }

    /// Minimized from a live `keep priority` PR queue (`#multieditlineage`):
    /// a struck top-level ` |>` heading row whose every stage is struck. The
    /// `keep` policy reopens that container and writes the binary-owned
    /// stage-1 `✅` (`- ### ✅ row |>`). Before the fix the guard read that
    /// glyph as authored text and refused every claim, report, and sync of
    /// the whole document.
    const KEEP_QUEUE_WITH_FINISHED_HAND_OFF_CONTAINER: &str = concat!(
        "<!-- agent:run id=\"prs\" subagents keep priority -->\n",
        "- ### https://example.test/org/repo/pull/7\n",
        "  - %% chore: release 0.1.0 %%\n",
        "  - [#q-aaaaaaaaaaaa] follow-up: human: approve the release. [operator-verify] [#q-bbbbbbbbbbbb]\n",
        "- ### ~~#address https://chat.example.test/thread/1 |>~~\n",
        "  - ~~#adversarial | #pr-ready [#q-cccccccccccc]~~\n",
        "    - **Response [#r-dddddddddddd]**\n",
        "      - **Summary:** REVIEW-CLEAN\n",
        "      - **State:** Complete.\n",
        "- follow up on an action item from queue item “#address https://chat.example.test/thread/1 |>”: agent: re-point the anchor. [#q-eeeeeeeeeeee]\n",
        "<!-- /agent:run -->\n",
    );

    fn pending_for_every_live_prompt(block: QueueProjectionBlock<'_>) -> Vec<QueueRowProjection> {
        block
            .entries
            .iter()
            .filter_map(|entry| match entry {
                QueueEntry::Prompt(prompt) => Some(QueueRowProjection {
                    identity: None,
                    text: prompt.text.clone(),
                    marker: QueueLifecycleMarker::Pending,
                    owner: None,
                    blockers: Vec::new(),
                }),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn keep_queue_reopening_a_finished_hand_off_container_conserves_lineage() {
        let projected = project_runtime_projections_across_queues(
            KEEP_QUEUE_WITH_FINISHED_HAND_OFF_CONTAINER,
            None,
            |_| true,
            pending_for_every_live_prompt,
        )
        .expect("the stage-1 glyph is a decoration, not an authored edit");
        assert!(projected.refused.is_empty(), "{:?}", projected.refused);
        let content = projected.content.expect("the container is reopened");
        assert!(
            content.contains("- ### ✅ #address https://chat.example.test/thread/1 |>\n"),
            "{content}"
        );
        assert!(
            content.contains("  - ~~#adversarial | #pr-ready [#q-cccccccccccc]~~\n"),
            "{content}"
        );
    }

    #[test]
    fn the_stage_one_glyph_is_bookkeeping_only_on_a_hand_off_row() {
        let struck =
            document_queue::parse("- ~~#address https://chat.example.test/thread/1 |>~~\n")
                .unwrap();
        let reopened =
            document_queue::parse("- ✅ #address https://chat.example.test/thread/1 |>\n").unwrap();
        ensure_prompt_lineage_conserved(&struck, &reopened, "prs").unwrap();

        // Anywhere else a check mark is authored text.
        let plain = document_queue::parse("- ship the release\n").unwrap();
        let checked = document_queue::parse("- ✅ ship the release\n").unwrap();
        assert!(ensure_prompt_lineage_conserved(&plain, &checked, "prs").is_err());
    }

    #[test]
    fn a_lineage_failure_names_the_first_differing_row() {
        let before = document_queue::parse("- first\n- second\n- third\n").unwrap();
        let after = document_queue::parse("- first\n- second + third\n- third\n").unwrap();
        let error = ensure_prompt_lineage_conserved(&before, &after, "prs")
            .unwrap_err()
            .to_string();
        assert!(error.contains("first_difference_index=1"), "{error}");
        assert!(error.contains(r#"work: "second""#), "{error}");
        assert!(error.contains(r#"work: "second + third""#), "{error}");
        assert!(error.contains("#multieditlineage"), "{error}");
    }

    fn two_queues() -> String {
        concat!(
            "<!-- agent:queue id=\"main\" -->\n",
            "- independent work\n",
            "<!-- /agent:queue -->\n",
            "\n",
            "<!-- agent:queue id=\"broken\" -->\n",
            "- sibling work\n",
            "<!-- /agent:queue -->\n",
        )
        .to_string()
    }

    /// The real projector with one injected fault: in the `broken` queue it
    /// also rewrites the authored work text, which the guard must refuse.
    fn projector_welding_the_broken_queue(
        body: &str,
        targets: &[QueueRowProjection],
        policy: document_queue::RuntimeProjectionPolicy,
    ) -> Result<Option<(String, Vec<QueueEntry>)>> {
        let projected =
            document_queue::project_prompt_runtime_projections_with(body, targets, policy)?;
        Ok(projected.map(|(body, entries)| {
            (
                body.replace("sibling work", "sibling work + independent work"),
                entries,
            )
        }))
    }

    #[test]
    fn a_refused_sibling_queue_stays_byte_identical_while_the_others_project() {
        let content = two_queues();
        let projected = project_across_queues_with(
            &content,
            None,
            |block| block.queue_id == "main",
            pending_for_every_live_prompt,
            projector_welding_the_broken_queue,
        )
        .expect("a sibling refusal does not abort the document");
        let out = projected.content.expect("the main queue still projects");
        assert!(out.contains("- 📥 independent work\n"), "{out}");
        assert!(out.contains("- sibling work\n"), "{out}");
        assert!(!out.contains("sibling work + independent work"), "{out}");
        assert_eq!(projected.refused.len(), 1);
        assert_eq!(projected.refused[0].queue_id, "broken");
        assert!(
            projected.refused[0]
                .error
                .contains("first_difference_index=0"),
            "{}",
            projected.refused[0].error
        );
    }

    #[test]
    fn a_refused_required_queue_fails_the_whole_projection_closed() {
        let content = two_queues();
        let error = project_across_queues_with(
            &content,
            None,
            |block| block.queue_id == "broken",
            pending_for_every_live_prompt,
            projector_welding_the_broken_queue,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(r#"in queue "broken""#), "{error}");
        assert!(error.contains("#multieditlineage"), "{error}");
    }
}

/// Restore nested executable rows that an older lifecycle projection removed
/// even though their durable claims still carry the exact authored row
/// (`#adnestedidenticalchildprojection`).
///
/// Modern claims are queue-anchored, so a repair never lands in a mirrored
/// sibling queue. A legacy unanchored claim is repaired only in a single-queue
/// document; ambiguity is left untouched for an explicit operator repair.
pub fn restore_missing_nested_claim_rows_across_queues(
    content: &str,
    claims: &[crate::queue_claim::QueueClaim],
) -> Result<Option<String>> {
    let components = element::parse(content)?;
    let graph = QueueGraph::parse(content, &components)?;
    let blocks = graph.blocks();
    if blocks.is_empty() {
        return Ok(None);
    }

    let mut present = blocks
        .iter()
        .flat_map(|block| {
            block
                .entries
                .iter()
                .enumerate()
                .filter_map(|(index, entry)| {
                    matches!(entry, QueueEntry::Prompt(_) | QueueEntry::Completed(_))
                        .then(|| crate::queue_claim::claim_identity_at(&block.entries, index))
                        .flatten()
                        .map(|identity| (block.id.clone(), identity))
                })
        })
        .collect::<HashSet<_>>();
    let mut projected = content.to_string();
    let mut changed = false;

    for block in blocks.iter().rev() {
        let mut body = block.component.content(content).to_string();
        let mut block_changed = false;
        for claim in claims {
            let present_key = (block.id.clone(), claim.identity.clone());
            if present.contains(&present_key) || claim.claim_time_row.is_none() {
                continue;
            }
            match claim
                .anchor
                .as_ref()
                .and_then(|anchor| anchor.queue_id.as_deref())
            {
                Some(queue_id) if queue_id != block.id => continue,
                Some(_) => {}
                None if blocks.len() == 1 => {}
                None => continue,
            }
            let Some(repaired) = document_queue::restore_missing_nested_claim_row(&body, claim)?
            else {
                continue;
            };
            body = repaired;
            present.insert(present_key);
            block_changed = true;
        }
        if block_changed {
            projected = block.component.replace_content(&projected, &body);
            changed = true;
        }
    }
    Ok(changed.then_some(projected))
}

/// Refuse removing or swapping a block's edge operator while its head holds a
/// live claim (`#pipeprompt`, `#foldprompt`).
///
/// The operator is not part of the row's work identity, so the claim still
/// finds its row after an edit drops ` |` or ` >`. Without the operator the
/// row would turn back into a context label and its nested rows into separate
/// leaves while the claimed task is still running on the whole block. The
/// claimed head is found by its exact `[#owner#generation]` annotation; its
/// claim-time operator comes from the claim text. A head without children, a
/// lost attempt, or a claim taken without an operator is left alone.
/// `Ok(None)` when nothing changed.
pub fn restore_claimed_edge_markers(
    content: &str,
    claims: &[crate::queue_claim::QueueClaim],
) -> Result<Option<String>> {
    use agent_doc_element_queue::pipe::{EdgeOp, with_edge_marker};
    use agent_doc_element_queue::subprompts::{line_indent_width, list_item_content};

    let live = claims
        .iter()
        .filter(|claim| claim.state != crate::queue_claim::QueueClaimState::Lost)
        .filter_map(|claim| {
            let claimed = [
                claim.claim_time_row.as_deref(),
                Some(claim.item_text.as_str()),
            ]
            .into_iter()
            .flatten()
            .map(|text| EdgeOp::of_row(text.lines().next().unwrap_or("")))
            .find(|op| *op != EdgeOp::Context)?;
            Some((claim.owner.as_str(), claim.generation, claimed))
        })
        .collect::<Vec<_>>();
    if live.is_empty() {
        return Ok(None);
    }
    let Ok(components) = element::parse(content) else {
        return Ok(None);
    };
    let runnable = components
        .iter()
        .filter(|component| matches!(component.name.as_str(), "queue" | "run" | "loop"))
        .map(|component| component.open_end..component.close_start)
        .collect::<Vec<_>>();
    let mut out = String::with_capacity(content.len() + 4);
    let lines = content.split_inclusive('\n').collect::<Vec<_>>();
    let mut offset = 0usize;
    let mut changed = false;
    for (index, raw) in lines.iter().enumerate() {
        let line_start = offset;
        offset += raw.len();
        let line = raw.trim_end_matches(['\n', '\r']);
        let restored = runnable
            .iter()
            .any(|range| range.contains(&line_start))
            .then(|| list_item_content(line))
            .flatten()
            .and_then(|row| {
                // A top-level row may carry its `### ` navigation heading.
                let work = row
                    .strip_prefix("### ")
                    .or_else(|| row.strip_prefix("## "))
                    .unwrap_or(row);
                let owner = agent_doc_document::queue_projection::owner_projection(work)?;
                let (_, _, claimed) = live.iter().find(|(name, generation, _)| {
                    *name == owner.owner && *generation == owner.generation
                })?;
                let indent = line_indent_width(line);
                let has_children = lines[index + 1..]
                    .iter()
                    .map(|next| next.trim_end_matches(['\n', '\r']))
                    .find(|next| !next.trim().is_empty())
                    .is_some_and(|next| {
                        line_indent_width(next) > indent && list_item_content(next).is_some()
                    });
                (has_children && EdgeOp::of_row(row) != *claimed).then(|| {
                    let marker_len = line.len() - row.len();
                    format!("{}{}", &line[..marker_len], with_edge_marker(row, *claimed))
                })
            });
        match restored {
            Some(restored) => {
                out.push_str(&restored);
                out.push_str(&raw[line.len()..]);
                changed = true;
            }
            None => out.push_str(raw),
        }
    }
    Ok(changed.then_some(out))
}

/// Repaint the stage glyphs of every ` |` statement (`#pipeprompt` stage
/// indicator).
///
/// A statement whose head holds a live claim (found by its exact
/// `[#owner#generation]` annotation) shows `▶️` on the stage its worker last
/// reported (`queue claim --refresh --stage N`, stage 1 by default) and `✅`
/// on earlier rows; every other statement shows none, so the glyphs leave
/// when the claim does. The head row is never painted. Glyphs are binary
/// bookkeeping: identity, steering and stale-copy repair strip them.
/// `Ok(None)` when nothing changed.
pub fn project_statement_stages(
    content: &str,
    claims: &[crate::queue_claim::QueueClaim],
) -> Result<Option<String>> {
    use agent_doc_element_queue::pipe::{
        EdgeOp, STAGE_DONE_GLYPH, STAGE_RUNNING_GLYPH, project_stage_glyphs, unpiped_parent_rows,
    };
    use agent_doc_element_queue::subprompts::{line_indent_width, list_item_content};

    if !content.contains(" |") {
        return Ok(None);
    }
    let Ok(components) = element::parse(content) else {
        return Ok(None);
    };
    let runnable = components
        .iter()
        .filter(|component| matches!(component.name.as_str(), "queue" | "run" | "loop"))
        .map(|component| component.open_end..component.close_start)
        .collect::<Vec<_>>();
    let lines = content.split_inclusive('\n').collect::<Vec<_>>();
    let mut starts = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for line in &lines {
        starts.push(offset);
        offset += line.len();
    }
    let body = |index: usize| lines[index].trim_end_matches(['\n', '\r']);
    let mut out = String::with_capacity(content.len() + 16);
    let mut changed = false;
    let mut index = 0usize;
    while index < lines.len() {
        let in_queue = runnable.iter().any(|range| range.contains(&starts[index]));
        let head = in_queue
            .then(|| list_item_content(body(index)))
            .flatten()
            .filter(|row| EdgeOp::of_row(row).pipes());
        let Some(head) = head else {
            out.push_str(lines[index]);
            index += 1;
            continue;
        };
        let indent = line_indent_width(body(index));
        let mut end = index + 1;
        let mut last = index;
        while end < lines.len() {
            let line = body(end);
            if !line.trim().is_empty() {
                if line_indent_width(line) <= indent {
                    break;
                }
                last = end;
            }
            end += 1;
        }
        let block_end = last + 1;
        let mut statement = head.to_string();
        for line in &lines[index + 1..block_end] {
            statement.push('\n');
            statement.push_str(line.trim_end_matches(['\n', '\r']));
        }
        let work = head
            .strip_prefix("### ")
            .or_else(|| head.strip_prefix("## "))
            .unwrap_or(head);
        let stage = agent_doc_document::queue_projection::owner_projection(work)
            .and_then(|owner| {
                claims.iter().find(|claim| {
                    claim.state != crate::queue_claim::QueueClaimState::Lost
                        && claim.owner == owner.owner
                        && claim.generation == owner.generation
                })
            })
            .filter(|_| block_end > index + 1 && unpiped_parent_rows(&statement).is_empty())
            .map(|claim| claim.stage.unwrap_or(1) as usize);
        let has_glyphs =
            statement.contains(STAGE_RUNNING_GLYPH) || statement.contains(STAGE_DONE_GLYPH);
        out.push_str(lines[index]);
        if stage.is_none() && !has_glyphs {
            for line in &lines[index + 1..block_end] {
                out.push_str(line);
            }
        } else {
            let projected = project_stage_glyphs(&statement, stage);
            let mut projected_lines = projected.split('\n').skip(1);
            for line in &lines[index + 1..block_end] {
                let original = line.trim_end_matches(['\n', '\r']);
                let repainted = projected_lines.next().unwrap_or(original);
                changed |= repainted != original;
                out.push_str(repainted);
                out.push_str(&line[original.len()..]);
            }
        }
        index = block_end;
    }
    Ok(changed.then_some(out))
}

/// Remove top-level empty list placeholders from every queue body.
///
/// A retained rebase can copy an editor gap such as `- ` back into the agent
/// target. Those lines are not operator text. An indented blank subitem is a
/// comment leaf and stays (`#blanksubitem`). `Ok(None)` when nothing changed
/// or the document cannot be segmented.
pub fn strip_empty_list_placeholders_across_queues(content: &str) -> Result<Option<String>> {
    let Ok(components) = element::parse(content) else {
        return Ok(None);
    };
    let mut projected = content.to_string();
    let mut changed = false;
    let queues: Vec<_> = components
        .iter()
        .filter(|component| component.name == "queue")
        .collect();
    for component in queues.into_iter().rev() {
        let body = component.content(content);
        let Ok(stripped) = document_queue::strip_unspanned_empty_list_placeholders(body) else {
            continue;
        };
        if stripped != body {
            projected = component.replace_content(&projected, &stripped);
            changed = true;
        }
    }
    Ok(changed.then_some(projected))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_doc_document::queue_projection::{QueueLifecycleMarker, QueueOwnerProjection};

    fn doc(main: &str, issues: &str) -> String {
        format!(
            "## Queue: Main\n<!-- agent:run id=\"main\" subagents -->\n{main}<!-- /agent:run -->\n\n\
## Run: Issues\n<!-- agent:loop id=issues interval=1h priority -->\n{issues}<!-- /agent:loop -->\n"
        )
    }

    fn owner(name: &str, generation: u64) -> Option<QueueOwnerProjection> {
        Some(QueueOwnerProjection {
            owner: name.to_string(),
            generation,
        })
    }

    /// Case 1 of the 2026-10-26 drift: the identity is claimed by generation 2
    /// and the loop still shows the expired generation 1. One traversal paints
    /// the authoritative attempt on both queues.
    #[test]
    fn every_queue_displaying_an_identity_receives_its_authoritative_attempt() {
        let content = doc(
            "- 🚧 [#subagent:layout_liveverify#2] do [#layoutunprovenliveverify]\n",
            "- 🚧 [#subagent:layout_liveverify#1] do [#layoutunprovenliveverify]\n",
        );
        let projected = project_runtime_projections_across_queues(
            &content,
            None,
            |_| false,
            |block| {
                block
                    .entries
                    .iter()
                    .filter_map(|entry| match entry {
                        QueueEntry::Prompt(prompt) => Some(QueueRowProjection {
                            identity: None,
                            text: prompt.text.clone(),
                            marker: QueueLifecycleMarker::Running,
                            owner: owner("subagent:layout_liveverify", 2),
                            blockers: Vec::new(),
                        }),
                        _ => None,
                    })
                    .collect()
            },
        )
        .unwrap()
        .content
        .expect("the stale loop copy is repainted");
        assert_eq!(
            projected,
            doc(
                "- 🚧 [#subagent:layout_liveverify#2] do [#layoutunprovenliveverify]\n",
                "- 🚧 [#subagent:layout_liveverify#2] do [#layoutunprovenliveverify]\n",
            )
        );
        assert_eq!(
            project_runtime_projections_across_queues(
                &projected,
                None,
                |_| false,
                |block| {
                    block
                        .entries
                        .iter()
                        .filter_map(|entry| match entry {
                            QueueEntry::Prompt(prompt) => Some(QueueRowProjection {
                                identity: None,
                                text: prompt.text.clone(),
                                marker: QueueLifecycleMarker::Running,
                                owner: owner("subagent:layout_liveverify", 2),
                                blockers: Vec::new(),
                            }),
                            _ => None,
                        })
                        .collect()
                }
            )
            .unwrap()
            .content,
            None,
            "the traversal is idempotent"
        );
    }

    #[test]
    fn a_skipped_queue_is_left_byte_identical_and_selection_is_reported() {
        let content = doc("- 🚧 do [#a]\n", "- 🚧 do [#a]\n");
        let mut seen = Vec::new();
        let projected = project_runtime_projections_across_queues(
            &content,
            Some("main"),
            |_| false,
            |block| {
                seen.push((block.queue_id.to_string(), block.scheduler_selected));
                block
                    .entries
                    .iter()
                    .filter_map(|entry| match entry {
                        QueueEntry::Prompt(prompt) => Some(QueueRowProjection {
                            identity: None,
                            text: prompt.text.clone(),
                            marker: QueueLifecycleMarker::Pending,
                            owner: None,
                            blockers: Vec::new(),
                        }),
                        _ => None,
                    })
                    .collect()
            },
        )
        .unwrap()
        .content
        .unwrap();
        assert_eq!(seen, vec![("issues".to_string(), false)]);
        assert_eq!(projected, doc("- 🚧 do [#a]\n", "- 📥 do [#a]\n"));
    }

    #[test]
    fn a_document_without_queues_is_unchanged() {
        assert_eq!(
            project_runtime_projections_across_queues(
                "# no queue\n",
                None,
                |_| false,
                |_| Vec::new()
            )
            .unwrap()
            .content,
            None
        );
    }

    /// `#fencedmarkerscan`: the live 2026-10-26 `agent-doc-bugs.md` shape. A
    /// pasted report's fence holds a bare `<!-- agent:run priority subagents -->`
    /// line, a heading-anchored copy, and a bare `<!-- /agent:run -->` line.
    /// The element parser, the Markdown-AST overlay (and through it the
    /// document-cell merge scan), and the queue graph all see one `main`
    /// queue holding the rows on both sides of the fence, and the
    /// document-wide projection reaches both rows.
    #[test]
    fn fenced_run_markers_are_content_for_every_queue_scanner() {
        let fenced = concat!(
            "```\n",
            "## Run\n",
            "<!-- agent:run priority subagents -->\n",
            "<!-- /agent:run -->\n",
            "## Run <!-- agent:run priority subagents -->\n",
            "```\n",
        );
        let content = doc(
            &format!("- before the fence\n---\nPasted report:\n{fenced}---\n- after the fence\n"),
            "- onboarding\n",
        );
        let components = element::parse(&content).unwrap();
        assert_eq!(
            components.iter().filter(|c| c.name == "queue").count(),
            2,
            "element parser: main + issues"
        );
        let overlay = agent_doc_markdown_ast::overlay::components(&content);
        let overlay_queues = overlay
            .iter()
            .filter(|c| c.name == "queue")
            .collect::<Vec<_>>();
        assert_eq!(overlay_queues.len(), 2, "overlay: main + issues");
        let main_texts = overlay_queues[0]
            .items
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>();
        assert!(main_texts.contains(&"before the fence"), "{main_texts:?}");
        assert!(main_texts.contains(&"after the fence"), "{main_texts:?}");
        let scan = agent_doc_markdown_ast::overlay::ComponentMarkerScan::new(&content);
        let mut offset = 0usize;
        let mut openers = 0usize;
        let mut closers = 0usize;
        for line in content.split_inclusive('\n') {
            let text = line.trim_end_matches('\n');
            openers += usize::from(scan.open_at(offset, text).is_some());
            closers += usize::from(scan.close_at(offset, text).is_some());
            offset += line.len();
        }
        assert_eq!(
            (openers, closers),
            (2, 2),
            "shared marker scan: fenced markers are content"
        );

        let graph = QueueGraph::parse(&content, &components).unwrap();
        let main = graph
            .blocks()
            .iter()
            .find(|block| block.id == "main")
            .expect("main block");
        let prompts = main
            .entries
            .iter()
            .filter_map(|entry| match entry {
                QueueEntry::Prompt(prompt) => Some(prompt.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(prompts.contains(&"before the fence"), "{prompts:?}");
        assert!(prompts.contains(&"after the fence"), "{prompts:?}");

        let projected = project_runtime_projections_across_queues(
            &content,
            None,
            |_| false,
            |block| {
                block
                    .entries
                    .iter()
                    .filter_map(|entry| match entry {
                        QueueEntry::Prompt(prompt) if prompt.text.ends_with("the fence") => {
                            Some(QueueRowProjection {
                                identity: None,
                                text: prompt.text.clone(),
                                marker: QueueLifecycleMarker::Pending,
                                owner: None,
                                blockers: Vec::new(),
                            })
                        }
                        _ => None,
                    })
                    .collect()
            },
        )
        .unwrap()
        .content
        .expect("both rows gain a pending marker");
        assert!(projected.contains("- 📥 before the fence\n"), "{projected}");
        assert!(projected.contains("- 📥 after the fence\n"), "{projected}");
        assert!(projected.contains(fenced), "{projected}");
    }

    /// `#waitingheadingpending`: the runtime projection never paints the
    /// Waiting-on-you heading, even when a target builder enumerates it as a
    /// pending row and no executable leaf sits under it (its only item holds
    /// packet metadata, as in agent-doc-bugs.md on 2026-11-14). A `📥` an older
    /// pass left there is cleared, and the
    /// claimed row below it still receives its attempt.
    #[test]
    fn runtime_projection_never_marks_the_waiting_on_you_heading() {
        let main = |heading_marker: &str, claimed: &str| {
            format!(
                "- ### {heading_marker}Waiting on you \u{2014} answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n\
\x20\x20- \u{27e6}you: 1 \u{b7} agent: 0 \u{b7} done: 0\u{27e7} [#vscodecodersmoke] Run the smoke. <!-- agent-doc:waiting-item -->\n\
\x20\x20\x20\x20- **Next:** you \u{2014} reply under this item with the decision or result it asks for (evidence: no answer or attempt in its packet yet) \u{25ab}\u{fe0f}\n\
\x20\x20\x20\x20- **Response:** Run the smoke. \u{25ab}\u{fe0f}\n\
\x20\x20\x20\x20\x20\x20- **Timestamp:** 2026-11-13T21:01-05:00 \u{25ab}\u{fe0f}\n\
\x20\x20\x20\x20\x20\x20- **Question:** What decision or completion result should be recorded? \u{25ab}\u{fe0f}\n\
\x20\x20\x20\x20\x20\x20- **Next actions:** \u{25ab}\u{fe0f}\n\
\x20\x20\x20\x20\x20\x20\x20\x20- **Action:** Run the smoke. \u{25ab}\u{fe0f}\n\
- ### ~~do [#heldloopstophook] \u{27e6}published\u{27e7}~~\n\
- {claimed}do [#waitingheadingpending]\n"
            )
        };
        let every_prompt = |block: QueueProjectionBlock<'_>| {
            block
                .entries
                .iter()
                .filter_map(|entry| match entry {
                    QueueEntry::Prompt(prompt) => {
                        Some(if prompt.text.contains("waitingheadingpending") {
                            QueueRowProjection {
                                identity: None,
                                text: prompt.text.clone(),
                                marker: QueueLifecycleMarker::Running,
                                owner: owner("subagent:waithead", 1),
                                blockers: Vec::new(),
                            }
                        } else {
                            QueueRowProjection {
                                identity: None,
                                text: prompt.text.clone(),
                                marker: QueueLifecycleMarker::Pending,
                                owner: None,
                                blockers: Vec::new(),
                            }
                        })
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let expected = doc(&main("", "🚧 [#subagent:waithead#1] "), "");
        for start in [
            main("", ""),
            main("📥 ", ""),
            main("📥 ", "🚧 [#subagent:waithead#1] "),
        ] {
            let content = doc(&start, "");
            let projected =
                project_runtime_projections_across_queues(&content, None, |_| false, every_prompt)
                    .unwrap()
                    .content
                    .unwrap_or(content);
            assert_eq!(projected, expected, "from:\n{start}");
        }
        let entries = document_queue::parse(&main("📥 ", "")).unwrap();
        let heads = document_queue::executable_prompt_indexes(&entries);
        assert_eq!(heads, vec![entries.len() - 1], "{entries:?}");
        let childless = document_queue::parse(
            "- ### 📥 Waiting on you \u{2014} answer by adding a child line under an item <!-- agent-doc:waiting-on-you -->\n",
        )
        .unwrap();
        assert!(document_queue::executable_prompt_indexes(&childless).is_empty());
    }
}
