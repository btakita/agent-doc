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
//!
//! - It returns the baseline to checkpoint: the change over the text the command
//!   first read. Text that arrived later is in the document but not in the
//!   baseline, so it stays a diff. A prompt folded into a baseline is never
//!   answered.
//!
//! ## Agentic Contracts
//! - `derive` can run more than once. It must have no side effects, and it must
//!   refuse to discard text that the first run did not read.
//! - Baselines, receipts and hooks belong after `rewrite` returns, so none of
//!   them can describe a write that was refused.
//!
//! ## Evals
//! - see `single_document_race_tests`, `tests/patch_race_cli.rs` and
//!   `tests/notify_race_cli.rs`

use anyhow::{Context, Result};
use std::path::Path;

/// Rewrite `file` with what `derive` makes of its current text. `Ok(None)`
/// from `derive` leaves the document alone. Returns the baseline to checkpoint
/// once the write landed.
pub(crate) fn rewrite(
    file: &Path,
    operation: &str,
    source: &str,
    mut derive: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<Option<String>> {
    let mut baseline = None;
    let written =
        agent_doc_element_backlog_io::backlog_cmd::rederive_on_lost_write(file, operation, || {
            let current =
                agent_doc_document_realtime_io::try_resolve_current_document_content(file, source)
                    .with_context(|| format!("failed to resolve {}", file.display()))?;
            let Some(target) = derive(&current)? else {
                return Ok(false);
            };
            baseline.get_or_insert_with(|| target.clone());
            #[cfg(test)]
            crate::single_document_race_tests::run_concurrent_writer(file);
            agent_doc_document_realtime_io::atomic_write_if_current_through_authority(
                file, &target, &current, source,
            )
            .with_context(|| format!("failed to write {}", file.display()))?;
            Ok(true)
        })?;
    Ok(baseline.filter(|_| written))
}
