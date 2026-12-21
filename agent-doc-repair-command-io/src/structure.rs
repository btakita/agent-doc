//! `agent-doc repair <FILE> --restore-structure`.
//!
//! Repairs a session document whose component structure is damaged in the
//! live editor buffer, so the operator no longer has to. The plan is the pure
//! [`agent_doc_element::structure_repair::plan_structure_repair`] over the
//! editor/CRDT authority text and the last committed revision (`HEAD`). The
//! repaired text is applied through
//! [`agent_doc_document_realtime_io::atomic_repair_write_if_current_through_authority`],
//! the same editor-authoritative path ordinary repairs use: never a disk write
//! behind an attached editor. Damage that is not local and unambiguous fails
//! closed with the exact span, and nothing is written.

use agent_doc_element::structure_repair::{
    StructureRepair, StructureRepairPlan, StructureSpan, plan_structure_repair,
};
use anyhow::{Context, Result};
use std::path::Path;

/// Ops-log and authority source label of this repair.
pub const STRUCTURE_REPAIR_SOURCE: &str = "repair_restore_structure";

/// The command doctor/autofix and the structural refusal name for `file`.
pub fn restore_structure_command(file: &Path) -> String {
    format!("agent-doc repair {} --restore-structure", file.display())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StructureRestoreOutcome {
    /// Nothing to repair: the shared structural validator accepts the
    /// authority text and no doubled generated text was found.
    Sound,
    /// `--dry-run`: the repairs that would be applied. Nothing was written.
    Planned { repairs: Vec<StructureRepair> },
    /// The repairs were applied through editor authority.
    Applied {
        repairs: Vec<StructureRepair>,
        before_hash: String,
        after_hash: String,
    },
}

/// The damage is not local and unambiguous; nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructureRepairRefused {
    pub file: String,
    pub reason: String,
    pub span: Option<StructureSpan>,
}

impl std::fmt::Display for StructureRepairRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "refusing to repair the structure of {}: {}",
            self.file, self.reason
        )?;
        if let Some(span) = &self.span {
            write!(f, " at {}", span.describe())?;
        }
        write!(
            f,
            "; nothing was written. Fix that span in the editor, then rerun `agent-doc repair {} --restore-structure`.",
            self.file
        )
    }
}

impl std::error::Error for StructureRepairRefused {}

/// Plan the repair of `file` from its authority text and committed `HEAD`,
/// without writing.
pub fn plan_document_structure_repair(file: &Path) -> Result<StructureRepairPlan> {
    let current = agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        STRUCTURE_REPAIR_SOURCE,
    )?;
    Ok(plan_structure_repair(
        &current,
        committed_text(file).as_deref(),
    ))
}

/// The last committed text of `file`, or `None` when it is not tracked (a
/// marker restoration then fails closed). A committed blob that is not UTF-8
/// is treated the same way.
fn committed_text(file: &Path) -> Option<String> {
    agent_doc_git_io::revision::show_head(file).ok().flatten()
}

fn refused(file: &Path, reason: String, span: Option<StructureSpan>) -> anyhow::Error {
    StructureRepairRefused {
        file: file.display().to_string(),
        reason,
        span,
    }
    .into()
}

/// `agent-doc repair <FILE> --restore-structure [--dry-run]`.
pub fn restore_document_structure(file: &Path, apply: bool) -> Result<StructureRestoreOutcome> {
    restore_document_structure_waiting_for_owner(
        file,
        apply,
        agent_doc_queue_io::queue_edit_owner::OPERATOR_REPAIR_OWNER_WAIT,
    )
}

/// [`restore_document_structure`] with an explicit bound on how long it waits
/// for a live queue apply owner before deferring.
pub fn restore_document_structure_waiting_for_owner(
    file: &Path,
    apply: bool,
    owner_wait: std::time::Duration,
) -> Result<StructureRestoreOutcome> {
    match plan_document_structure_repair(file)? {
        StructureRepairPlan::Sound => return Ok(StructureRestoreOutcome::Sound),
        StructureRepairPlan::Refused { reason, span } => return Err(refused(file, reason, span)),
        StructureRepairPlan::Repairable { repairs, .. } if !apply => {
            return Ok(StructureRestoreOutcome::Planned { repairs });
        }
        StructureRepairPlan::Repairable { .. } => {}
    }

    // Plan again under the apply guard, so no queue/response writer changes
    // the text between the plan and the write.
    let _apply_guard =
        agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire_for_operator_repair(
            file, owner_wait,
        )?;
    let current = agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        STRUCTURE_REPAIR_SOURCE,
    )?;
    let (content, repairs) = match plan_structure_repair(&current, committed_text(file).as_deref())
    {
        StructureRepairPlan::Sound => return Ok(StructureRestoreOutcome::Sound),
        StructureRepairPlan::Refused { reason, span } => return Err(refused(file, reason, span)),
        StructureRepairPlan::Repairable { content, repairs } => (content, repairs),
    };
    let written = agent_doc_document_realtime_io::atomic_repair_write_if_current_through_authority(
        file,
        &content,
        &current,
        STRUCTURE_REPAIR_SOURCE,
    )
    .with_context(|| {
        format!(
            "{STRUCTURE_REPAIR_SOURCE}: applying the structure repair to {} through editor authority",
            file.display()
        )
    })?;
    if let Some(reason) = agent_doc_element::element::structural_corruption_reason(&written) {
        anyhow::bail!(
            "{STRUCTURE_REPAIR_SOURCE}: the authority text of {} is still structurally invalid after the repair ({reason})",
            file.display()
        );
    }
    let before_hash = agent_doc_hash::content_hash(&current);
    let after_hash = agent_doc_hash::content_hash(&written);
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "structure_repair_applied file={} repairs={} kinds={} before_hash={before_hash} after_hash={after_hash}",
            file.display(),
            repairs.len(),
            repairs
                .iter()
                .map(|repair| repair.kind.as_str())
                .collect::<Vec<_>>()
                .join(","),
        ),
    );
    Ok(StructureRestoreOutcome::Applied {
        repairs,
        before_hash,
        after_hash,
    })
}
