//! # Module: worktree_repair
//!
//! ## Spec
//! - [`WorktreeRepairEffects::repair_worktree`] is the one document write of
//!   the commit's own repairs: duplicate answers and prompts before staging,
//!   the boundary reposition, and the cleanup of transient drift
//!   (`#q-e6af1a5b0ab5`).
//! - A repair changes only the text it was derived from. When another writer
//!   changes the document first, the repair is derived again from the new
//!   text, a bounded number of times, and is then skipped.
//! - A skipped repair is not an error. HEAD and the baseline never depend on
//!   it, and the next commit repeats it.
//!
//! ## Agentic Contracts
//! - `derive` can run more than once and must have no side effects besides
//!   diagnostics.
//! - A baseline that describes the repaired text is saved only after
//!   [`WorktreeRepair::Applied`].
//!
//! ## Evals
//! - see `agent-doc-commit-io/src/repair_race_tests.rs`

use anyhow::Result;
use std::path::Path;

/// What became of one worktree repair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeRepair {
    /// The repair landed; this is the text it wrote.
    Applied(String),
    /// The current document, returned here, no longer needs the repair.
    Unneeded(String),
    /// Every derivation lost to a concurrent writer. Nothing was written.
    Skipped,
}

pub trait WorktreeRepairEffects {
    /// Read the current document, derive its repair, and write that only over
    /// the text it was derived from. `Ok(None)` from `derive` writes nothing.
    fn repair_worktree(
        &self,
        file: &Path,
        operation: &str,
        derive: &mut dyn FnMut(&str) -> Result<Option<String>>,
    ) -> Result<WorktreeRepair>;
}
