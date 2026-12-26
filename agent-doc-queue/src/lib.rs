//! Pure queue scheduling, syntax, and drain policy for agent-doc.
//!
//! This crate owns queue-specific decisions and queue-body transforms shared by
//! supervisors, turn executors, and orchestration. It does not inspect panes,
//! read documents, submit commands, or mutate files.

pub mod ack_stays_open;
pub mod address_completion_proof;
pub mod address_fix_on_head;
pub mod answer_ack;
pub mod answered_question;
pub mod ask_consolidation;
pub mod attempt_lineage_effect;
pub mod backlog_sync;
pub mod blocker_citation;
pub mod blocker_disregard;
pub mod build_slot;
pub mod capture_scope;
pub mod claim_release_receipt;
pub mod coined_answer_fold;
pub mod completion_cell_restore;
pub mod component_attr_fix;
pub mod component_attrs;
pub mod composite_preset;
pub mod control_binding;
pub mod coordinator_drain;
pub mod cross_harness_handoff;
pub mod deleted_tree_affects;
pub mod derived_memo;
pub mod dispatch_item;
pub mod document_queue;
pub mod duplicate_head_report;
pub mod duplicate_id_reconcile;
pub(crate) mod exchange_index;
pub mod exchange_response_link;
pub mod external_blocker_handback;
pub mod free_text_admission;
pub mod goal_preset_terminal;
pub mod idle_drain;
pub mod inline_discussion;
pub mod lost_running_recovery;
pub mod moot_decision;
pub mod nested_claim_steer;
pub mod no_changes_explanation;
pub mod operator_request_packet;
pub mod preset_order;
pub mod prompt_component_attrs;
pub mod prompt_event_listener;
pub mod prompt_identity;
pub mod prompt_lookup;
pub mod prompt_pressure;
pub mod prose_split;
pub mod prune_duplicates;
pub mod queue;
pub mod queue_auto_clear;
pub mod queue_blocked;
pub mod queue_claim;
pub use agent_doc_element_queue::QueueReportState;
#[cfg(test)]
mod action_item_identity_tests;
pub mod child_row_renest;
#[cfg(test)]
mod codespan_tag_tests;
pub mod finished_duplicate;
pub mod finished_tree;
pub mod follow_up_chain;
pub mod followup_group;
pub mod followup_lift;
pub mod followup_moved_state;
pub mod followup_owner;
pub mod followup_provenance;
pub mod gate_reply;
pub mod hand_off;
pub mod handback_followups;
pub mod hourglass_lifetime;
#[cfg(test)]
mod incremental_corpus;
pub mod inline_pipe;
pub mod launch_journal;
#[cfg(test)]
mod lineage_ack_tests;
pub mod linked_todo_queue;
pub mod loose_ends;
pub mod marker_attr_reconcile;
#[cfg(test)]
mod nest_leaf_select_tests;
pub mod nested_reply_followup;
pub mod open_count;
pub mod ordered_step_repair;
#[cfg(test)]
mod parent_scoped_answer_rows_tests;
pub mod queue_closeout_guard;
pub mod queue_command;
pub mod queue_consume;
pub mod queue_continuation;
pub mod queue_convergence;
pub mod queue_directive;
pub mod queue_graph;
pub mod queue_head_alignment;
pub mod queue_head_annotation;
pub mod queue_head_entry;
pub mod queue_heads;
pub mod queue_inbound;
pub mod queue_mirror_projection;
pub mod queue_preemption;
pub mod queue_projection;
pub mod queue_prompt_drift;
pub mod queue_recency;
pub mod queue_repair_generation;
pub mod queue_replay;
pub mod queue_response;
pub mod queue_schedule;
pub mod queue_schedule_runtime;
pub mod queue_set;
pub mod queue_sync_payload;
pub mod queue_tree;
pub mod queue_tree_compact;
pub mod queue_view;
pub mod reconcile_incremental;
#[cfg(test)]
mod remaining_strike_tests;
pub mod reported_closeout;
pub mod rereview_addressed;
pub mod response_remaining;
pub mod response_tree_rehome;
pub mod response_tree_slot;
pub mod response_tree_sync;
pub mod response_work_refs;
pub mod restart_recovery;
pub mod route_dispatch;
pub mod row_edit;
pub mod row_hold;
#[cfg(test)]
mod self_contained_response_tests;
pub mod self_repair;
pub mod session_trigger;
pub mod stage_harness;
pub mod stage_launch;
pub mod stale_completion_evidence;
pub mod stale_typing_copies;
#[cfg(test)]
mod stray_close_text_tests;
pub mod struck_prompt_response;
pub mod subagent_brief;
pub mod subagent_intent;
pub mod subagent_pool;
pub mod third_party_wait;
pub mod torn_response_tail;
pub mod transient_closeout;
pub mod tree_indicator;
pub mod tree_status;
pub mod until_condition;
pub mod waiting_archive;
#[cfg(test)]
mod waiting_done_tests;
#[cfg(test)]
mod waiting_fixture_tests;
pub mod waiting_packet;
pub mod waiting_status;
pub mod waiting_subtree;
#[cfg(test)]
mod waiting_url_fragment_tests;
pub mod worker_quota;
pub mod worker_stall;
pub mod worktree_layout;
