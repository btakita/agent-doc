use crate::worktree_repair::{WorktreeRepair, WorktreeRepairEffects};
use agent_doc_document::commit_normalization::canonicalize_answered_prompt_prefixes;
use anyhow::Result;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryRepositionDelivery {
    Delivered,
    RetainedForRetry,
    Unavailable,
}

impl BoundaryRepositionDelivery {
    const fn marks_visible_delivery(self) -> bool {
        matches!(self, Self::Delivered)
    }
}

pub trait BoundaryRepositionEffects: WorktreeRepairEffects {
    fn active_run(&self, file: &Path) -> bool;
    fn load_snapshot(&self, file: &Path) -> Result<Option<String>>;
    fn save_snapshot(&self, file: &Path, content: &str) -> Result<()>;
    fn ipc_listener_active(&self, file: &Path) -> bool;
    fn read_to_string(&self, file: &Path) -> Result<String>;
    fn request_editor_boundary_reposition(
        &self,
        file: &Path,
        committed_boundary_id: Option<&str>,
        normalize_prefix_lines: &[String],
    ) -> Result<BoundaryRepositionDelivery>;

    /// Snapshot collapse still runs. The live editor keeps unresolved text
    /// after the exchange boundary. Authoritative compaction uses this so a
    /// half-written prompt is not folded into history.
    fn preserve_live_post_boundary_prompt(&self, _file: &Path, _working: &str) -> bool {
        false
    }
}

fn reposition_snapshot_boundary(snap_content: &str) -> String {
    let prompt_canonicalized = canonicalize_answered_prompt_prefixes(snap_content);
    let boundary_id =
        agent_doc_element_boundary::boundary::find_boundary_id(&prompt_canonicalized, "exchange");
    agent_doc_template::reposition_boundary_to_end_clean_with_id(
        &prompt_canonicalized,
        boundary_id.as_deref(),
    )
}

fn reposition_working_boundary(working: &str, committed_boundary_id: Option<&str>) -> String {
    agent_doc_template::reposition_boundary_to_end_preserve_head_with_id(
        working,
        committed_boundary_id,
    )
}

/// The working tree with its answered prompts normalized and its boundary at
/// the end of the exchange, and the prompt lines normalized to match `snapshot`.
fn repositioned_working_tree(working: &str, snapshot: Option<&str>) -> (String, Vec<String>) {
    let committed_boundary_id = snapshot.and_then(|snapshot| {
        agent_doc_element_boundary::boundary::find_boundary_id(snapshot, "exchange")
    });
    let prompt_canonicalized = canonicalize_answered_prompt_prefixes(working);
    let normalize_prefix_lines = snapshot
        .map(|snapshot| {
            agent_doc_element_exchange::extract_post_commit_normalization_targets(
                snapshot,
                &prompt_canonicalized,
            )
        })
        .unwrap_or_default();
    let prefix_repaired = if normalize_prefix_lines.is_empty() {
        prompt_canonicalized
    } else {
        agent_doc_element_exchange::normalize_exchange_prefixes_for_targets(
            &prompt_canonicalized,
            &normalize_prefix_lines,
        )
    };
    (
        reposition_working_boundary(&prefix_repaired, committed_boundary_id.as_deref()),
        normalize_prefix_lines,
    )
}

/// Reposition boundary in snapshot AND working tree deterministically.
///
/// After commit, moves the boundary to the end of exchange in both the
/// snapshot and the working-tree file. The active-run guard prevents racing a
/// concurrent `agent-doc write`: in-flight runs skip only the working-tree
/// rewrite because the snapshot is binary-owned and is what git stages.
/// Authoritative compaction does the same when the live exchange still has
/// text after the boundary: that prompt stays live and out of the archive.
/// A write that loses to another writer is derived again from the new text,
/// with the same checks, and is finally skipped (`#q-e6af1a5b0ab5`).
///
/// Returns true if the snapshot OR working tree content changed.
pub fn reposition_boundary_in_snapshot(
    effects: &impl BoundaryRepositionEffects,
    file: &Path,
) -> bool {
    let active_run = effects.active_run(file);
    let mut changed = false;

    if let Ok(Some(snap_content)) = effects.load_snapshot(file) {
        let new_snap = reposition_snapshot_boundary(&snap_content);
        if new_snap != snap_content {
            match effects.save_snapshot(file, &new_snap) {
                Ok(()) => {
                    eprintln!("[commit] repositioned boundary in snapshot");
                    changed = true;
                }
                Err(e) => {
                    eprintln!(
                        "[commit] failed to update snapshot after boundary reposition: {}",
                        e
                    );
                }
            }
        }
    }

    if active_run {
        eprintln!("[commit] skipping working-tree boundary reposition — active run detected");
        return changed;
    }

    if let Ok(working) = effects.read_to_string(file) {
        if effects.preserve_live_post_boundary_prompt(file, &working) {
            eprintln!(
                "[commit] skipping working-tree boundary reposition — unresolved text stays after the exchange boundary"
            );
            return changed;
        }
        let snapshot_after_reposition = effects.load_snapshot(file).ok().flatten();
        let (repositioned, normalize_prefix_lines) =
            repositioned_working_tree(&working, snapshot_after_reposition.as_deref());
        if repositioned != working {
            if effects.ipc_listener_active(file) {
                let committed_boundary_id =
                    snapshot_after_reposition.as_deref().and_then(|snapshot| {
                        agent_doc_element_boundary::boundary::find_boundary_id(snapshot, "exchange")
                    });
                let delivery = effects.request_editor_boundary_reposition(
                    file,
                    committed_boundary_id.as_deref(),
                    &normalize_prefix_lines,
                );
                match delivery {
                    Ok(BoundaryRepositionDelivery::Delivered) => {
                        eprintln!(
                            "[commit] delivered boundary reposition to the Lazily editor head"
                        );
                        changed |= BoundaryRepositionDelivery::Delivered.marks_visible_delivery();
                    }
                    Ok(BoundaryRepositionDelivery::RetainedForRetry) => {
                        eprintln!(
                            "[commit] editor boundary reposition retained for retry; visible delivery remains pending"
                        );
                    }
                    Ok(BoundaryRepositionDelivery::Unavailable) => {
                        eprintln!("[commit] editor boundary reposition retained for retry");
                    }
                    Err(e) => {
                        eprintln!(
                            "[commit] failed to deliver editor boundary reposition: {}",
                            e
                        );
                    }
                }
            } else {
                changed |= reposition_worktree(effects, file, snapshot_after_reposition.as_deref());
            }
        }
    }

    changed
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::{
        BoundaryRepositionDelivery, reposition_snapshot_boundary, reposition_working_boundary,
    };

    #[test]
    fn retained_boundary_target_is_not_visible_delivery_proof() {
        assert!(BoundaryRepositionDelivery::Delivered.marks_visible_delivery());
        assert!(!BoundaryRepositionDelivery::RetainedForRetry.marks_visible_delivery());
        assert!(!BoundaryRepositionDelivery::Unavailable.marks_visible_delivery());
    }

    #[test]
    fn commit_retry_preserves_boundary_identity_and_reaches_a_fixed_point() {
        let snapshot = "\
## Exchange

<!-- agent:exchange patch=append -->
response
<!-- agent:boundary:stable123 -->
new prompt
<!-- /agent:exchange -->
";

        let first = reposition_snapshot_boundary(snapshot);
        let second = reposition_snapshot_boundary(&first);

        assert_eq!(first, second);
        assert_eq!(
            first.matches("<!-- agent:boundary:stable123 -->").count(),
            1
        );
        assert!(
            first.contains(
                "new prompt\n<!-- agent:boundary:stable123 -->\n<!-- /agent:exchange -->"
            )
        );
    }

    #[test]
    fn working_projection_reuses_committed_boundary_identity() {
        let working = "\
## Exchange

<!-- agent:exchange patch=append -->
response
<!-- agent:boundary:stable123 -->
<!-- /agent:exchange -->
";

        assert_eq!(
            reposition_working_boundary(working, Some("stable123")),
            working
        );
    }
}

fn reposition_worktree(
    effects: &impl BoundaryRepositionEffects,
    file: &Path,
    snapshot: Option<&str>,
) -> bool {
    let mut repaired_prefix_lines = 0;
    let repair = effects.repair_worktree(file, "commit_boundary_reposition", &mut |working| {
        if effects.preserve_live_post_boundary_prompt(file, working) {
            return Ok(None);
        }
        let (repositioned, normalized) = repositioned_working_tree(working, snapshot);
        repaired_prefix_lines = normalized.len();
        Ok((repositioned != working).then_some(repositioned))
    });
    match repair {
        Ok(WorktreeRepair::Applied(_)) => {
            if repaired_prefix_lines == 0 {
                eprintln!("[commit] repositioned boundary in working tree");
            } else {
                eprintln!(
                    "[commit] repaired {} prefix lines and repositioned boundary in working tree",
                    repaired_prefix_lines
                );
            }
            true
        }
        Ok(WorktreeRepair::Unneeded(_) | WorktreeRepair::Skipped) => false,
        Err(e) => {
            eprintln!(
                "[commit] failed to reposition boundary in working tree: {}",
                e
            );
            false
        }
    }
}
