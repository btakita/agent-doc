use crate::worktree_repair::{WorktreeRepair, WorktreeRepairEffects};
use agent_doc_document::transient_markers::{
    exchange_prompt_prefix_equivalent, strip_head_markers,
};
use anyhow::{Context, Result};
use std::path::Path;

pub trait CommitPreStageRepairEffects: WorktreeRepairEffects {
    fn save_snapshot(&self, file: &Path, content: &str) -> Result<()>;
    fn log_op(&self, file: &Path, message: &str);
}

/// Drop duplicate answers and prompts from the baseline and the document.
///
/// Only the baseline is staged, so a document repair that keeps losing to
/// another writer is skipped. `file_content` then stays as it was; otherwise
/// it becomes the document the repair saw last, including text that arrived
/// since the caller read it.
pub fn dedupe_snapshot_and_worktree_before_commit(
    effects: &impl CommitPreStageRepairEffects,
    file: &Path,
    snapshot_content: &mut Option<String>,
    file_content: &mut String,
) -> Result<()> {
    let Some(snapshot) = snapshot_content.as_deref() else {
        return Ok(());
    };
    let deduped_snapshot = agent_doc_turn::response_replay::dedupe_responses(snapshot);
    if deduped_snapshot != snapshot {
        eprintln!(
            "[commit] deduped consecutive duplicate response block(s) before staging {}",
            file.display()
        );
        effects.log_op(
            file,
            &format!(
                "commit_pre_stage_dedupe file={} before_commit=true",
                file.display()
            ),
        );
        effects.save_snapshot(file, &deduped_snapshot)?;
        *snapshot_content = Some(deduped_snapshot);
    }

    let dedupe = |current: &str| {
        let deduped = agent_doc_turn::response_replay::dedupe_responses(current);
        (deduped != current).then_some(deduped)
    };
    if dedupe(file_content).is_some() {
        let repair = effects
            .repair_worktree(file, "commit_pre_stage_dedupe", &mut |current| {
                Ok(dedupe(current))
            })
            .with_context(|| {
                format!(
                    "failed to repair duplicate response blocks in {}",
                    file.display()
                )
            })?;
        match repair {
            WorktreeRepair::Applied(repaired) => {
                effects.log_op(
                    file,
                    &format!(
                        "commit_pre_stage_dedupe_repaired_worktree file={} before_commit=true",
                        file.display()
                    ),
                );
                *file_content = repaired;
            }
            WorktreeRepair::Unneeded(current) => *file_content = current,
            WorktreeRepair::Skipped => {}
        }
    }

    let repair_prompts = |snapshot: &str, current: &str| {
        agent_doc_element_exchange_io::repair_commit_prompt_artifacts_against_snapshot_with_log(
            file,
            snapshot,
            current,
            |file, message| effects.log_op(file, message),
        )
    };
    if let Some(snapshot) = snapshot_content.as_deref()
        && let Some(repaired_file) = repair_prompts(snapshot, file_content)
    {
        let repair = if repaired_file == *file_content {
            WorktreeRepair::Applied(repaired_file)
        } else {
            effects
                .repair_worktree(file, "commit_pre_stage_prompt_duplicate", &mut |current| {
                    Ok(repair_prompts(snapshot, current).filter(|repaired| repaired != current))
                })
                .with_context(|| {
                    format!(
                        "failed to repair duplicate prompt artifacts in {}",
                        file.display()
                    )
                })?
        };
        let repaired_file = match repair {
            WorktreeRepair::Applied(repaired) => repaired,
            WorktreeRepair::Unneeded(current) => {
                *file_content = current;
                return Ok(());
            }
            WorktreeRepair::Skipped => return Ok(()),
        };
        // The baseline follows the document, so it never describes a repair
        // that lost. Text that arrived meanwhile makes the two differ by more
        // than prompt prefixes, and then stays out of the baseline.
        let mut snapshot_updated = false;
        if exchange_prompt_prefix_equivalent(snapshot, &repaired_file) {
            let clean_snapshot = strip_head_markers(&repaired_file);
            effects.save_snapshot(file, &clean_snapshot)?;
            *snapshot_content = Some(clean_snapshot);
            snapshot_updated = true;
        }
        *file_content = repaired_file;
        effects.log_op(
            file,
            &format!(
                "commit_pre_stage_prompt_duplicate_repaired file={} snapshot_updated={} before_commit=true",
                file.display(),
                snapshot_updated
            ),
        );
    }

    Ok(())
}
