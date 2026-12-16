//! Pure document projection rules for agent-doc realtime state.
//!
//! This crate owns rules that can be evaluated from document text and typed
//! facts without touching disk, git, editors, tmux, snapshots, or turn state.

pub mod admission_divergence;
pub mod authority_hashes;
pub mod blocked_response;
pub mod claim_scaffold;
pub mod commit_integrity;
pub mod commit_normalization;
pub mod compact_archive;
pub mod compact_projection;
pub mod component_exclusivity;
pub mod component_patches;
pub mod element_models;
pub mod markdown_highlight;
pub mod outline_projection;
pub mod place;
pub mod queue_handoff_record;
pub mod queue_projection;
pub mod queue_response_record;
pub mod singleton_repair;
pub mod status_projection;
pub mod status_sync_tree;
pub mod subagent_completion;
pub mod tracked_work_projection;
pub mod transient_markers;
pub mod watch_projection;
pub mod worker_handback;
pub mod write_normalization;
