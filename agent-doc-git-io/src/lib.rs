//! Git command I/O adapters for agent-doc.

pub mod boundary_invariant;
pub mod boundary_reposition;
pub mod branch;
pub mod capture_materialization_guard;
pub mod checkpoint;
pub mod commit;
pub mod commit_result_reporting;
pub mod dirs;
pub mod guard_marker_cleanup;
pub mod index;
pub mod live_buffer_guard;
pub mod partial_staging;
pub mod post_closeout_push;
pub mod post_commit_cleanup;
pub mod pre_stage_repair;
pub mod ref_cas;
pub mod revision;
pub mod sibling;
pub mod squash;
pub mod status;
pub mod submodule;
pub mod transaction;
pub mod transient_cleanup;
pub mod worktree_repair;
