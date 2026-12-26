//! # Module: compared_rewrite
//!
//! ## Spec
//! - `rewrite` is the one document write of the single-document commands
//!   `convert`, `dogfood set`, `exchange`, `history --restore`, `mode --set`,
//!   `notify` and `patch` (`#q-05743df60840`), and of the prompt `orchestrate`
//!   adds before each worker (`#q-bac3b852093b`).
//! - It reads the document through its authority (the live editor when one is
//!   attached), derives the new text, and writes it only over the text it read.
//! - A write that loses to a change made in between has written nothing. The
//!   change is then derived again from the new document, within the budget of
//!   `rederive_on_lost_write`. Every other write error is returned at once,
//!   because its outcome is unknown.
//! - `Landed::checkpoint` is the one baseline checkpoint of these commands
//!   (`mode --set` and `dogfood set` record none). A prompt folded into a
//!   baseline is never answered, and text taken out of one is new again, so:
//!   - No other command recorded a baseline since the first read: the baseline is
//!     the change over the text the command first read. Text that arrived later
//!     is in the document but not in the baseline, so it stays a diff.
//!   - Another command did (`#q-e6af1a5b0ab5`): the change is added to that newer
//!     baseline. The newer baseline stays as it is when it already holds the
//!     change, when the change is no longer in the document, when `derive`
//!     refuses it, or when the baseline was cleared. A change that is left out
//!     stays a diff.
//!   - The ledger accepts the result only over the baseline it was derived from.
//!     When it lost to another checkpoint, the decision is made again.
//!
//! ## Agentic Contracts
//! - `derive` can run more than once, also on a baseline after the write landed.
//!   It must have no side effects, and it must refuse to discard text that the
//!   first run did not read. What a command reports about its write belongs in
//!   the receipt, which is the one of the derivation that landed.
//! - Baselines, receipts and hooks belong after `rewrite` returns, so none of
//!   them can describe a write that was refused.
//!
//! ## Evals
//! - see `single_document_race_tests`, `tests/patch_race_cli.rs` and
//!   `tests/notify_race_cli.rs`

use agent_doc_document::transient_markers::normalize_transient_agent_doc_markers;
use agent_doc_effect_cas::{EpochDrive, EpochStep, Pace, drive_effect_epochs};
use agent_doc_snapshot_io::DocumentBaselineBasis;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// How many times one checkpoint is decided before it gives up because another
/// command recorded a baseline during every one of them.
const CHECKPOINT_MAX_ATTEMPTS: u32 = 8;

/// A document write that landed, and what its baseline is made of.
pub(crate) struct Landed<R, F> {
    /// What the derivation that landed reported.
    pub(crate) receipt: R,
    file: PathBuf,
    operation: String,
    derive: F,
    /// The baseline before the command first read the document.
    basis: Result<DocumentBaselineBasis>,
    /// The change over the text the command first read.
    first: String,
    changed: ChangedLines,
}

/// The baseline after [`Landed::checkpoint`].
pub(crate) struct Checkpoint {
    /// `None` when another command cleared it.
    pub(crate) baseline: Option<String>,
    /// The change is in the document and could not be added to the baseline.
    pub(crate) left_out: bool,
}

/// Rewrite `file` with what `derive` makes of its current text. `Ok(None)`
/// from `derive` leaves the document alone. Returns the landed write, whose
/// baseline the caller checkpoints.
pub(crate) fn rewrite<R, F>(
    file: &Path,
    operation: &str,
    source: &str,
    mut derive: F,
) -> Result<Option<Landed<R, F>>>
where
    F: FnMut(&str) -> Result<Option<(String, R)>>,
{
    // Read before the document: a baseline recorded after this can hold text the
    // document read below did not have yet.
    let basis = agent_doc_snapshot_io::document_baseline_basis(file);
    let mut first = None;
    let landed =
        agent_doc_element_backlog_io::backlog_cmd::rederive_on_lost_write(file, operation, || {
            let current =
                agent_doc_document_realtime_io::try_resolve_current_document_content(file, source)
                    .with_context(|| format!("failed to resolve {}", file.display()))?;
            let Some((target, receipt)) = derive(&current)? else {
                return Ok(None);
            };
            first.get_or_insert_with(|| target.clone());
            #[cfg(test)]
            crate::single_document_race_tests::run_concurrent_writer(file);
            agent_doc_document_realtime_io::atomic_write_if_current_through_authority(
                file, &target, &current, source,
            )
            .with_context(|| format!("failed to write {}", file.display()))?;
            Ok(Some((receipt, ChangedLines::between(&current, &target))))
        })?;
    Ok(landed.zip(first).map(|((receipt, changed), first)| Landed {
        receipt,
        file: file.to_path_buf(),
        operation: operation.to_string(),
        derive,
        basis,
        first,
        changed,
    }))
}

impl<R, F> Landed<R, F>
where
    F: FnMut(&str) -> Result<Option<(String, R)>>,
{
    /// Record the baseline of this write. See the module spec.
    pub(crate) fn checkpoint(mut self) -> Result<Checkpoint> {
        let file = self.file.clone();
        self.try_checkpoint().with_context(|| {
            format!(
                "{} was written, but its baseline was not checkpointed",
                file.display()
            )
        })
    }

    fn try_checkpoint(&mut self) -> Result<Checkpoint> {
        let basis = std::mem::replace(&mut self.basis, Err(anyhow::anyhow!("already used")))?;
        let file = self.file.clone();
        let drive = drive_effect_epochs(
            &format!("rewrite-baseline:{}:{}", self.operation, file.display()),
            basis.identity(),
            CHECKPOINT_MAX_ATTEMPTS,
            &mut |_| {
                let newest = agent_doc_snapshot_io::document_baseline_basis(&file)?;
                let authority = newest.identity();
                let decided = self.decide(&basis, &newest);
                #[cfg(test)]
                crate::single_document_race_tests::newer_baseline::run_checkpoint_writer(&file);
                let checkpoint = match decided {
                    Decision::Keep { left_out } => Checkpoint {
                        baseline: newest.content().map(str::to_string),
                        left_out,
                    },
                    Decision::Record(baseline) => {
                        if !agent_doc_snapshot_io::advance_document_baseline(
                            &file,
                            newest,
                            &baseline,
                            agent_doc_ops_log_io::log_op,
                        )? {
                            return Ok(EpochStep::Superseded {
                                observed: agent_doc_snapshot_io::document_baseline_basis(&file)?
                                    .identity(),
                                reason: anyhow::anyhow!(
                                    "another command recorded a baseline at the same time"
                                ),
                            });
                        }
                        Checkpoint {
                            baseline: Some(baseline),
                            left_out: false,
                        }
                    }
                };
                Ok(EpochStep::Applied {
                    receipt: checkpoint,
                    authority,
                })
            },
            &mut |_, _: &anyhow::Error| Ok(Pace::Continue),
        )?;
        match drive {
            EpochDrive::Applied(checkpoint) => Ok(checkpoint),
            EpochDrive::Exhausted { reason, .. } | EpochDrive::Stopped { reason, .. } => {
                Err(reason.context(format!(
                    "gave up after {CHECKPOINT_MAX_ATTEMPTS} attempts; the change stays a diff"
                )))
            }
        }
    }

    fn decide(
        &mut self,
        basis: &DocumentBaselineBasis,
        newest: &DocumentBaselineBasis,
    ) -> Decision {
        let visible = agent_doc_document_realtime_io::try_resolve_current_document_content(
            &self.file,
            "compared_rewrite_checkpoint",
        );
        if let Err(error) = &visible {
            self.log(&format!("document_unreadable error={error:#}"));
        }
        let visible = visible.ok();

        let baseline = if newest.identity() == basis.identity() {
            self.first.clone()
        } else {
            let Some(newer) = newest.content() else {
                self.log("left_out reason=baseline_cleared");
                return Decision::Keep { left_out: true };
            };
            if self.changed.held_by(newer) == Some(true) {
                return Decision::Keep { left_out: false };
            }
            let in_document = visible
                .as_deref()
                .and_then(|text| self.changed.held_by(text));
            if in_document == Some(false) {
                self.log("left_out reason=no_longer_in_document");
                return Decision::Keep { left_out: false };
            }
            match (self.derive)(newer) {
                Ok(Some((baseline, _))) => baseline,
                Ok(None) => return Decision::Keep { left_out: false },
                Err(error) => {
                    self.log(&format!("left_out reason=refused error={error:#}"));
                    return Decision::Keep { left_out: true };
                }
            }
        };
        // A difference in transient markers alone is the write's own rendering.
        Decision::Record(match visible {
            Some(visible)
                if normalize_transient_agent_doc_markers(&visible)
                    == normalize_transient_agent_doc_markers(&baseline) =>
            {
                visible
            }
            _ => baseline,
        })
    }

    fn log(&self, outcome: &str) {
        agent_doc_ops_log_io::log_op(
            &self.file,
            &format!(
                "rewrite_newer_baseline file={} operation={} outcome={} (#q-e6af1a5b0ab5)",
                self.file.display(),
                self.operation,
                outcome.replace('\n', " | "),
            ),
        );
    }
}

enum Decision {
    Record(String),
    /// Leave the newer baseline as it is.
    Keep {
        left_out: bool,
    },
}

/// The lines a write added or removed, each with how often the text held it
/// before and after the write.
///
/// A command that read the document after the write can record a baseline that
/// already holds the change. Deriving over that would add it twice.
struct ChangedLines(Vec<(String, usize, usize)>);

impl ChangedLines {
    fn between(before: &str, after: &str) -> Self {
        let (before, after) = (count_lines(before), count_lines(after));
        let lines: HashSet<&String> = before.keys().chain(after.keys()).collect();
        let count = |lines: &HashMap<String, usize>, line| lines.get(line).copied().unwrap_or(0);
        Self(
            lines
                .into_iter()
                .map(|line| (line.clone(), count(&before, line), count(&after, line)))
                .filter(|(_, before, after)| before != after)
                .collect(),
        )
    }

    /// Whether `text` holds the change. `None` for a write that only reordered
    /// lines: that cannot be told, and it is the same when derived again.
    fn held_by(&self, text: &str) -> Option<bool> {
        let present = count_lines(text);
        (!self.0.is_empty()).then(|| {
            self.0.iter().all(|(line, before, after)| {
                let found = present.get(line).copied().unwrap_or(0);
                if after > before {
                    found >= *after
                } else {
                    found <= *after
                }
            })
        })
    }
}

fn count_lines(text: &str) -> HashMap<String, usize> {
    let mut lines = HashMap::new();
    for line in normalize_transient_agent_doc_markers(text).lines() {
        let line = line.trim();
        if !line.is_empty() {
            *lines.entry(line.to_string()).or_default() += 1;
        }
    }
    lines
}
