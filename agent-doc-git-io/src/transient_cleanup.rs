use anyhow::Result;
use std::path::Path;

use crate::worktree_repair::{WorktreeRepair, WorktreeRepairEffects};
use agent_doc_document::transient_markers::{
    normalize_post_commit_re_heading_drift, normalize_transient_agent_doc_markers,
    repair_stale_agent_response_collapse_doc,
};

pub trait TransientCleanupEffects: WorktreeRepairEffects {
    fn save_snapshot(&self, file: &Path, content: &str) -> Result<()>;
    fn log_op(&self, file: &Path, message: &str);
    fn send_vcs_refresh(&self, file: &Path) -> Result<bool>;
}

pub fn signal_vcs_refresh(effects: &impl TransientCleanupEffects, file: &Path) -> Option<bool> {
    match effects.send_vcs_refresh(file) {
        Ok(sent) => {
            eprintln!("[commit] VCS refresh delivered through editor endpoints");
            Some(sent)
        }
        Err(e) => {
            eprintln!("[commit] VCS refresh signal failed: {} (non-fatal)", e);
            Some(false)
        }
    }
}

pub fn signal_live_closeout_refresh(
    effects: &impl TransientCleanupEffects,
    file: &Path,
    signal_editor_refresh: bool,
) -> Result<Option<bool>> {
    if !signal_editor_refresh {
        return Ok(None);
    }

    effects.send_vcs_refresh(file).map(Some)
}

/// Why a document that differs from HEAD can be brought back to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadDrift {
    StaleResponseCollapse,
    CommittedExchange,
    ActiveProjection,
    TransientMarkers,
}

/// Classify the drift of `current` from HEAD and derive the text without it.
/// `None` when they are equal or the drift may be the operator's.
fn repair_drift_from_head(
    file: &Path,
    head_doc: &str,
    current: &str,
) -> Result<Option<(HeadDrift, String)>> {
    if current == head_doc {
        return Ok(None);
    }
    if let Some(repaired) = repair_stale_agent_response_collapse_doc(head_doc, current) {
        return Ok(Some((HeadDrift::StaleResponseCollapse, repaired)));
    }
    if let Some(repaired) =
        agent_doc_document::write_normalization::reconcile_postcommit_exchange_to_head(
            current,
            head_doc,
            |test| was_committed(file, test),
        )
    {
        return Ok(Some((HeadDrift::CommittedExchange, repaired)));
    }
    // `agent:active` is a binary-derived index. A late editor flush can retain
    // its pre-commit lifecycle metadata even though the authoritative queue
    // row in the same document has already reached HEAD (for example,
    // `running` beside a `reported` row). Re-derive from the worktree and only
    // restore HEAD when that exact projection proves the active component is
    // the sole drift. Operator descendants prevent equality and are preserved.
    if agent_doc_work_projection::reconcile_managed_active_items_for(file, current)?.as_deref()
        == Some(head_doc)
    {
        return Ok(Some((HeadDrift::ActiveProjection, head_doc.to_string())));
    }
    if normalize_transient_agent_doc_markers(current)
        != normalize_transient_agent_doc_markers(head_doc)
        && normalize_post_commit_re_heading_drift(current)
            != normalize_post_commit_re_heading_drift(head_doc)
    {
        return Ok(None);
    }
    Ok(Some((HeadDrift::TransientMarkers, head_doc.to_string())))
}

/// Record a cleanup that landed: `repaired` is in the document.
fn settle_head_drift_repair(
    effects: &impl TransientCleanupEffects,
    file: &Path,
    head_doc: &str,
    drift: HeadDrift,
    repaired: &str,
) -> Result<()> {
    if repaired == head_doc && drift != HeadDrift::ActiveProjection {
        effects.save_snapshot(file, head_doc)?;
    }
    signal_live_closeout_refresh(effects, file, true)?;
    let file_display = file.display();
    let kept_drift = repaired != head_doc;
    effects.log_op(
        file,
        &match drift {
            HeadDrift::StaleResponseCollapse => format!(
                "stale_agent_response_collapse_cleanup file={file_display} basis=head preserved_local_drift={kept_drift}"
            ),
            HeadDrift::CommittedExchange => format!(
                "postcommit_exchange_reconcile_to_head file={file_display} basis=head preserved_non_exchange_drift={kept_drift}"
            ),
            HeadDrift::ActiveProjection => format!(
                "postcommit_active_projection_reconcile_to_head file={file_display} basis=exact_rederive"
            ),
            HeadDrift::TransientMarkers => {
                format!("transient_cleanup file={file_display} basis=head")
            }
        },
    );
    Ok(())
}

pub fn repair_stale_agent_response_collapse_worktree(
    effects: &impl TransientCleanupEffects,
    file: &Path,
    head_doc: &str,
    file_content: &str,
) -> Result<Option<String>> {
    if repair_stale_agent_response_collapse_doc(head_doc, file_content).is_none() {
        return Ok(None);
    }
    let repair =
        effects.repair_worktree(file, "commit_stale_response_collapse", &mut |current| {
            Ok(repair_stale_agent_response_collapse_doc(head_doc, current))
        })?;
    let WorktreeRepair::Applied(repaired) = repair else {
        return Ok(None);
    };
    settle_head_drift_repair(
        effects,
        file,
        head_doc,
        HeadDrift::StaleResponseCollapse,
        &repaired,
    )?;
    Ok(Some(repaired))
}

/// How many committed versions can prove that a queue prompt block is stale. One
/// that an editor kept longer stays visible.
const STALE_BLOCK_HISTORY_LIMIT: usize = 50;

/// Whether a recent committed version of `file` passes `test`. Unreadable
/// history proves nothing.
fn was_committed(file: &Path, test: &dyn Fn(&str) -> bool) -> bool {
    let mut found = false;
    let walk = crate::revision::walk_file_revisions(file, STALE_BLOCK_HISTORY_LIMIT, |content| {
        found = content.is_some_and(test);
        !found
    });
    walk.is_ok() && found
}

/// Bring the document back to HEAD when only drift the binary owns separates
/// them. Returns HEAD and the repaired document, or `None` when nothing was
/// written.
///
/// The drift is judged again, against the HEAD of that moment, whenever
/// another writer changed the document first (`#q-e6af1a5b0ab5`). Text the
/// operator typed meanwhile ends the cleanup instead of being replaced.
pub fn repair_clean_head_if_only_transient_worktree_drift(
    effects: &impl TransientCleanupEffects,
    file: &Path,
    file_content: &str,
) -> Result<Option<(Option<String>, String)>> {
    let Some(head_doc) = crate::revision::show_head(file)? else {
        return Ok(None);
    };
    if repair_drift_from_head(file, &head_doc, file_content)?.is_none() {
        return Ok(None);
    }
    let mut derived = None;
    let repair = effects.repair_worktree(file, "commit_transient_cleanup", &mut |current| {
        derived = None;
        let Some(head_doc) = crate::revision::show_head(file)? else {
            return Ok(None);
        };
        let Some((drift, repaired)) = repair_drift_from_head(file, &head_doc, current)? else {
            return Ok(None);
        };
        derived = Some((head_doc, drift));
        Ok(Some(repaired))
    })?;
    let (WorktreeRepair::Applied(repaired), Some((head_doc, drift))) = (repair, derived) else {
        return Ok(None);
    };
    settle_head_drift_repair(effects, file, &head_doc, drift, &repaired)?;
    Ok(Some((Some(head_doc), repaired)))
}
