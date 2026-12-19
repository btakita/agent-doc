//! # Module: repair
//!
//! ## Spec
//! - Guards against response loss caused by context compaction interrupting the write-back phase (between agent respond and `agent-doc write`).
//! - Pending responses and streamed checkpoints are retained as typed facts in `state.db`.
//! - `run(file)` — canonicalizes the path, checks for a recoverable durable capture,
//!   and applies it if found. Terminal captures (`committed`, `discarded`) are ignored for
//!   replay so later preflights do not repeatedly enter the dedup path after a successful closeout.
//!   Before applying, reads the current document and checks if the response is already present
//!   (dedup guard). If already present, template docs still run binary-owned transcript/tail
//!   normalization before intent cleanup, then `run(file)` returns `RepairOutcome::AlreadyApplied`.
//!   When replaying from a durable capture, requires the current document and snapshot hashes to
//!   still match the captured baseline; otherwise fails closed.
//!   Template/CRDT patchback responses replay through the normal strict stream
//!   write path so recovery reuses the same response capture, materialization,
//!   queue-consumption, snapshot, and commit closeout as `finalize`.
//!   Other template documents replay through the template repair write path
//!   (`write::apply_template_from_string`) even when the captured response is raw text
//!   without `<!-- patch:... -->` fences (for example `compact exchange` closeouts).
//!   Template replay first passes through `replay_guard`; blocked transcript/full-document
//!   payloads are captured under `.agent-doc/repair-blocked`, and sanitized replayable
//!   payloads such as patch bodies extracted from leading commentary are what get written.
//!   Non-template documents use plain append (`write::apply_append_from_string`).
//!   Clears the retained response intent on successful write.
//! - `repair(file)` — runs the same recovery logic as `run(file)` and, when recovery work happened
//!   inside a git repo, immediately attempts `git::commit(file)` so the repaired response crosses
//!   the normal commit boundary instead of waiting for a later `preflight`.
//! - When there is no pending response/capture to replay and a stale open
//!   `preflight_started` cycle contains unresolved prompt-bearing drift, `run(file)` abandons
//!   that empty cycle without committing a placeholder response so the next preflight can start
//!   a fresh cycle for the still-visible prompt. Recent empty cycles still fail closed so a
//!   concurrent live preflight is not stolen.
//! - When there is no pending response/capture to replay, `run(file)` also reaps stale completed
//!   backlog items (`- [x] ...`) that should already have been removed, synchronizing the reap
//!   into the snapshot and `agent:done` archive when present.
//! - When there is no pending response/capture to replay, `run(file)` also normalizes safe
//!   template drift such as a stale `agent:boundary` marker left before an already-answered
//!   exchange turn; the repair repositions the boundary to the true end of the completed turn
//!   and advances the snapshot through the same binary-owned path.
//! - Retained response intent is owned by the state backbone and consumed by
//!   `agent-doc-repair-io` when replaying or cleaning up interrupted writes.
//! - Response replay/application matching is owned by `agent-doc-turn::response_replay`; this module supplies file-backed repair adapters.
//!
//! ## Agentic Contracts
//! - `run(file)` — returns a `RepairOutcome` describing whether nothing happened, the response was replayed, the response was already present, manual tail cleanup was respected, or a stale `preflight_started` lock was repaired. Returns `Err` on I/O failure or if the write-back itself fails.
//! - `repair(file)` — preserves `run(file)` behavior and additionally attempts `git::commit(file)` when the document lives in git and the outcome was not `Noop`.
//! - Retained intent is cleared only after a fully successful write (or dedup detection);
//!   a failed write leaves it available for retry.
//! - Callers (e.g., `preflight`) invoke `run` at session start to surface any orphaned responses before proceeding.
//!
//! ## Evals
//! - no_pending_returns_false: document with no retained capture → run returns Ok(false)
//! - save_and_clear_pending: save then clear → retained intent advances monotonically
//! - recover_append_response: retained plain text response → applied as Assistant section and committed
//! - recover_skips_duplicate_apply: retained response already present → no duplicate write
//! - recover_already_applied_template_canonicalizes_prompt_prefixes: template dedup still restores missing `❯ ` transcript prefixes before cleanup
//! - repair_repositions_stale_boundary_after_answered_turn: no pending response, stale boundary left before an answered turn → boundary moved to tail, snapshot advanced
//! - recover_replays_capture: durable capture → run returns Ok(true)
//! - recover_fails_closed_on_capture_hash_mismatch: durable capture baseline mismatch → run returns Err

use agent_doc_turn::repair::RepairOutcome;
use anyhow::Result;
use std::path::Path;

#[cfg(test)]
fn run(file: &Path) -> Result<RepairOutcome> {
    let guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let effects = agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &guard)?;
    agent_doc_repair_io::run(
        agent_doc_repair_runtime_io::repair_coordinator_effects(
            &effects,
            &agent_doc_write_runtime_io::REPAIR_REPLAY_WRITE_EFFECTS,
        ),
        file,
    )
}

pub fn repair(file: &Path) -> Result<RepairOutcome> {
    let guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(file)?;
    let effects = agent_doc_closeout_runtime_io::RuntimeRepairIoEffects::new(file, &guard)?;
    agent_doc_repair_io::repair(
        agent_doc_repair_runtime_io::repair_coordinator_effects(
            &effects,
            &agent_doc_write_runtime_io::REPAIR_REPLAY_WRITE_EFFECTS,
        ),
        file,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_doc_turn::repair::{
        AMBIGUOUS_PREFLIGHT_STARTED_PATCHBACK_ERROR, CancelOutcome,
        EMPTY_PREFLIGHT_STARTED_NO_CAPTURE_ERROR, STALE_EMPTY_PREFLIGHT_TTL_SECS,
    };
    use std::path::Path;
    use std::process::Command as ProcessCommand;
    use std::time::Duration;
    use tempfile::TempDir;

    fn setup_project() -> TempDir {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/snapshots")).unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/locks")).unwrap();
        dir
    }

    fn wait_for_resume_owner_claim_barrier(marker: &Path) {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for captured-finalize resume owner-claim barrier"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_resume_commit_barrier(marker: &Path) {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !marker.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for captured-finalize resume commit barrier"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn ordinary_repair_refuses_apply_contention_before_any_repair_effect() {
        let dir = setup_project();
        let doc = dir.path().join("repair-contention.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_repair_io::pending::save_pending_with_current_content(
            &doc,
            "Recovered answer.",
            content,
        )
        .unwrap();
        let before_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc).unwrap();
        let before_capture = agent_doc_capture_io::load_active(&doc).unwrap();
        let _incumbent =
            agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();

        let error = agent_doc_repair_command_io::repair(&doc).unwrap_err();
        assert!(error.to_string().contains("queue mutation deferred"));
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc).unwrap(),
            before_snapshot
        );
        assert_eq!(
            agent_doc_capture_io::load_active(&doc).unwrap(),
            before_capture
        );
    }

    #[test]
    fn empty_cycle_cancel_refuses_apply_contention_before_baseline_or_cycle_effects() {
        let dir = setup_project();
        let doc = dir.path().join("cancel-contention.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        let before_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc).unwrap();
        let before_cycle = agent_doc_cycle_state_io::load(&doc).unwrap();
        let _incumbent =
            agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();

        let error =
            agent_doc_repair_command_io::cancel_preflight_cycle_after_run_cancel(&doc).unwrap_err();
        assert!(error.to_string().contains("queue mutation deferred"));
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc).unwrap(),
            before_snapshot
        );
        assert_eq!(agent_doc_cycle_state_io::load(&doc).unwrap(), before_cycle);
    }

    #[test]
    fn session_check_heal_refuses_apply_contention_before_any_heal_effect() {
        let dir = setup_project();
        let doc = dir.path().join("heal-contention.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        let before_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc).unwrap();
        let before_cycle = agent_doc_cycle_state_io::load(&doc).unwrap();
        let _incumbent =
            agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();

        // The heal waits (bounded) for the live owner, then defers without any
        // heal effect; a short bound keeps the incumbent-held case fast.
        let error = agent_doc_repair_command_io::run_session_check_heal_waiting_for_owner(
            &doc,
            std::time::Duration::from_millis(200),
        )
        .unwrap_err();
        let error = error.to_string();
        assert!(error.contains("queue mutation deferred"), "{error}");
        assert!(
            error.contains("a foreground queue apply"),
            "the deferral names the holder kind: {error}"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc).unwrap(),
            before_snapshot
        );
        assert_eq!(agent_doc_cycle_state_io::load(&doc).unwrap(), before_cycle);
    }

    fn init_git_repo(root: &Path, tracked: &Path) {
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["init"])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test User"])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["add", tracked.file_name().unwrap().to_str().unwrap()])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["commit", "-m", "initial", "--no-verify"])
            .status()
            .unwrap();
    }

    fn record_fixture_turn_end(file: &Path) {
        let state = agent_doc_cycle_state_io::load(file).unwrap().unwrap();
        agent_doc_test_support::record_fixture_harness_turn_end(file, state.updated_at + 1);
    }

    fn age_cycle_state(file: &Path, age_secs: u64) {
        agent_doc_cycle_state_io::age_current_cycle_for_tests(file, age_secs).unwrap();
    }

    /// `#resumereplaynotidempotent`: one gated review item, one TYPED gated
    /// review item, one item gated in the backlog, one open backlog item.
    fn tracked_work_doc() -> &'static str {
        concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#openwork] open backlog work\n",
            "- [/] [#gatedbacklog] gated in the backlog, not in review\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:review -->\n",
            "- [/] [#untypedgate] untyped gate\n",
            "- [/release] [#typedgate] typed gate\n",
            "<!-- /agent:review -->\n",
        )
    }

    fn replay_options() -> agent_doc_write_command_io::CommandOptions {
        agent_doc_write_command_io::CommandOptions::recovery_from_captured_closeout_mutation_plan(
            Path::new("/tmp/session.md"),
            agent_doc_write_command_io::CapturedCloseoutMutationPlan::default(),
        )
    }

    #[test]
    fn resume_keeps_mutations_the_document_has_not_received() {
        let mut options = replay_options();
        options.review_resolve = vec!["untypedgate".to_string()];
        options.review_remove = vec!["typedgate".to_string()];
        options.pending_ungate = vec!["gatedbacklog".to_string()];

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc(),
        );

        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(options.review_resolve, vec!["untypedgate".to_string()]);
        assert_eq!(options.review_remove, vec!["typedgate".to_string()]);
        assert_eq!(options.pending_ungate, vec!["gatedbacklog".to_string()]);
        assert!(options.has_pending_mutation());
    }

    #[test]
    fn resume_drops_mutations_the_document_already_shows() {
        // The applied shape: both review ids are gone from `agent:review`, and
        // the ungated id is no longer gated anywhere.
        let applied = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#openwork] open backlog work\n",
            "- [ ] [#gatedbacklog] ungated into the backlog\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:review -->\n",
            "<!-- /agent:review -->\n",
        );
        let mut options = replay_options();
        options.review_resolve = vec!["untypedgate".to_string()];
        options.review_remove = vec!["typedgate".to_string()];
        options.pending_ungate = vec!["gatedbacklog".to_string()];

        let dropped =
            agent_doc_repair_command_io::drop_already_applied_mutations(&mut options, applied);

        assert_eq!(
            dropped,
            vec![
                "review-resolve:#untypedgate".to_string(),
                "review-remove:#typedgate".to_string(),
                "backlog-ungate:#gatedbacklog".to_string(),
            ]
        );
        assert!(options.review_resolve.is_empty());
        assert!(options.review_remove.is_empty());
        assert!(options.pending_ungate.is_empty());
        // Nothing left to replay, so the resume continues to commit instead of
        // latching at `write_applied` on a retry that can never succeed.
        assert!(!options.has_pending_mutation());
    }

    #[test]
    fn resume_drops_a_todo_remove_whose_item_is_already_gone() {
        // `#tododone`: `--todo-remove` errors once its item is gone, so a resume
        // after the removal landed must drop it; one still present is kept, and
        // the idempotent todo flags always stay in the replay.
        let applied = concat!(
            "<!-- agent:todo -->\n",
            "- [x] [#k3vd] Rotate the deploy key\n",
            "- [ ] Keep me\n",
            "<!-- /agent:todo -->\n",
        );
        let mut options = replay_options();
        options.todo_remove = vec!["gone1".to_string(), "Keep me".to_string()];
        options.todo_done = vec!["k3vd".to_string()];

        let dropped =
            agent_doc_repair_command_io::drop_already_applied_mutations(&mut options, applied);

        assert_eq!(dropped, vec!["todo-remove:#gone1".to_string()]);
        assert_eq!(options.todo_remove, vec!["Keep me".to_string()]);
        assert_eq!(options.todo_done, vec!["k3vd".to_string()]);
    }

    #[test]
    fn resume_keeps_a_typed_gate_replay_the_gated_id_set_cannot_see() {
        // `collect_gated_review_ids` matches only `- [/]`, so witnessing from it
        // would classify this unlanded typed-gate replay as already applied.
        assert!(
            !agent_doc_element_review::collect_gated_review_ids(tracked_work_doc())
                .contains("typedgate")
        );
        let mut options = replay_options();
        options.review_resolve = vec!["#typedgate".to_string()];

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc(),
        );

        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(options.review_resolve, vec!["#typedgate".to_string()]);
    }

    #[test]
    fn resume_keeps_an_ungate_replay_for_an_item_gated_only_in_the_backlog() {
        // "absent from review" is the wrong witness for ungate: `#gatedbacklog`
        // is not in `agent:review` at all, but its ungate has not landed.
        assert!(!agent_doc_element_review::review_component_contains_id(
            tracked_work_doc(),
            "gatedbacklog"
        ));
        let mut options = replay_options();
        options.pending_ungate = vec!["gatedbacklog".to_string()];

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc(),
        );

        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(options.pending_ungate, vec!["gatedbacklog".to_string()]);
    }

    #[test]
    fn resume_drops_a_backlog_edit_whose_item_this_cycle_gated_into_review() {
        // `#resumereplaynotidempotent`, observed live on cycle-1789921516976:
        // the closeout gated `#ads-delivery-blackout` out of `agent:backlog`
        // into `agent:review` AND carried a `--backlog-edit` for it. The move
        // landed, the write was retained, and every resume then refused with
        // `pending edit: no item with id [#ads-delivery-blackout]` — forever,
        // because `--backlog-edit` searches only the backlog component and the
        // id will never return to it.
        let gated_into_review = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#openwork] open backlog work\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:review -->\n",
            "- [/] [#ads-delivery-blackout] gated for operator proof\n",
            "<!-- /agent:review -->\n",
        );
        let mut options = replay_options();
        options.pending_edit = vec!["ads-delivery-blackout=narrowed next action".to_string()];

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            gated_into_review,
        );

        assert_eq!(
            dropped,
            vec!["backlog-edit:#ads-delivery-blackout".to_string()],
            "the descriptor must name the id, not the whole id=text pair"
        );
        assert!(options.pending_edit.is_empty());
        assert!(!options.has_pending_mutation());
    }

    #[test]
    fn resume_keeps_an_edit_whose_item_is_still_in_its_own_component() {
        // Re-applying an edit whose target is still there is idempotent, so
        // "present" must keep the replay — this is the direction that loses
        // tracked work if the witness is too eager.
        let mut options = replay_options();
        options.pending_edit = vec!["openwork=narrowed next action".to_string()];
        options.review_edit = vec!["untypedgate=still gated, retitled".to_string()];

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc(),
        );

        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(options.pending_edit.len(), 1);
        assert_eq!(options.review_edit.len(), 1);
    }

    #[test]
    fn resume_scopes_each_edit_shape_to_its_own_component() {
        // Every edit flag searches exactly ONE component, so an id present in a
        // DIFFERENT component must not keep the replay alive.
        // `#gatedbacklog` is in the backlog, `#untypedgate` is in review.
        let mut options = replay_options();
        options.pending_edit = vec!["untypedgate=not in the backlog".to_string()];
        options.review_edit = vec!["gatedbacklog=not in review".to_string()];
        options.icebox_edit = vec!["openwork=not in the icebox".to_string()];

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc(),
        );

        assert_eq!(
            dropped,
            vec![
                "backlog-edit:#untypedgate".to_string(),
                "icebox-edit:#openwork".to_string(),
                "review-edit:#gatedbacklog".to_string(),
            ]
        );
    }

    #[test]
    fn resume_leaves_a_malformed_edit_pair_for_the_write_path_to_reject() {
        // No `=` is a malformed flag, not an already-applied mutation. Dropping
        // it here would swallow the operator-visible error.
        let mut options = replay_options();
        options.pending_edit = vec!["no-equals-sign-at-all".to_string()];

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc(),
        );

        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(options.pending_edit.len(), 1);
    }

    /// `#resumereplayauditrest`: the backlog with one completed-but-unreaped
    /// item, so the reorder witness can prove it accepts `[x]` while the
    /// gate/set-gate-type/set-verify witness rejects it.
    fn tracked_work_doc_with_done() -> &'static str {
        concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#openwork] open backlog work\n",
            "- [x] [#doneunreaped] finished but not reaped yet\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:review -->\n",
            "- [/] [#untypedgate] untyped gate\n",
            "<!-- /agent:review -->\n",
        )
    }

    #[test]
    fn resume_keeps_a_gate_replay_while_its_target_is_open_anywhere() {
        // `--backlog-gate` refuses only when the id is open NOWHERE: an open
        // backlog item gates normally, and an id already gated into
        // `agent:review` is a `validate_transition` NoOp, so replaying either
        // is safe. This is the direction that loses tracked work if the
        // witness is too eager.
        let mut options = replay_options();
        options.pending_gate = vec!["openwork".to_string(), "#untypedgate".to_string()];

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc(),
        );

        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(options.pending_gate.len(), 2);
        assert!(options.has_pending_mutation());
    }

    #[test]
    fn resume_drops_a_gate_replay_whose_target_is_no_longer_open() {
        // The latching shape: the id is reaped (gone entirely) or completed.
        // `op_gate` fails with `pending gate: no item with id` on the first and
        // `validate_transition` refuses the second, and neither can ever
        // succeed again, so the cycle would sit at `write_applied` forever.
        let mut options = replay_options();
        options.pending_gate = vec!["reapedaway".to_string(), "doneunreaped".to_string()];

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc_with_done(),
        );

        assert_eq!(
            dropped,
            vec![
                "backlog-gate:#reapedaway".to_string(),
                "backlog-gate:#doneunreaped".to_string(),
            ]
        );
        assert!(options.pending_gate.is_empty());
        assert!(!options.has_pending_mutation());
    }

    #[test]
    fn resume_keeps_gate_type_and_verify_replays_for_an_id_open_in_review() {
        // These two resolve through `find_open_tracked_work_component_in_content`,
        // which searches EVERY tracked component — unlike `--backlog-edit`. An
        // id this cycle gated into `agent:review` is still perfectly reachable,
        // so the backlog-only edit witness would be wrong here.
        let mut options = replay_options();
        options.pending_set_gate_type = vec!["untypedgate=release".to_string()];
        options.pending_set_verify = vec!["untypedgate=ops-log:released".to_string()];

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc(),
        );

        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(options.pending_set_gate_type.len(), 1);
        assert_eq!(options.pending_set_verify.len(), 1);
    }

    #[test]
    fn resume_drops_gate_type_and_verify_replays_once_the_id_is_gone() {
        let mut options = replay_options();
        options.pending_set_gate_type = vec!["reapedaway=release".to_string()];
        options.pending_set_verify = vec!["doneunreaped=ops-log:released".to_string()];

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc_with_done(),
        );

        assert_eq!(
            dropped,
            vec![
                "backlog-set-gate-type:#reapedaway".to_string(),
                "backlog-set-verify:#doneunreaped".to_string(),
            ],
            "the descriptor must name the id, not the whole id=value pair"
        );
        assert!(options.pending_set_gate_type.is_empty());
        assert!(options.pending_set_verify.is_empty());
        assert!(!options.has_pending_mutation());
    }

    #[test]
    fn resume_keeps_a_reorder_replay_for_ids_the_backlog_still_lists() {
        // `op_reorder` reads the parsed item list, which still holds `[x]`
        // items until they are reaped — so a done-but-unreaped id reorders
        // fine and "open" would be the wrong witness.
        let mut options = replay_options();
        options.pending_reorder = Some("doneunreaped,openwork".to_string());

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc_with_done(),
        );

        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(
            options.pending_reorder.as_deref(),
            Some("doneunreaped,openwork")
        );
    }

    #[test]
    fn resume_drops_only_the_vanished_ids_from_a_reorder_replay() {
        // `op_reorder` validates EVERY id up front and bails on the first
        // missing one, so one reaped id kills the whole reorder forever. The
        // witness is per id: the survivors still reorder. A review-only id
        // counts as vanished, because the reorder searches the backlog
        // component alone.
        let mut options = replay_options();
        options.pending_reorder = Some("openwork, #reapedaway ,untypedgate".to_string());

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc_with_done(),
        );

        assert_eq!(
            dropped,
            vec![
                "backlog-reorder:#reapedaway".to_string(),
                "backlog-reorder:#untypedgate".to_string(),
            ]
        );
        assert_eq!(options.pending_reorder.as_deref(), Some("openwork"));
        assert!(options.has_pending_mutation());
    }

    #[test]
    fn resume_drops_a_reorder_replay_whose_ids_are_all_gone() {
        let mut options = replay_options();
        options.pending_reorder = Some("reapedaway,alsogone".to_string());

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc_with_done(),
        );

        assert_eq!(
            dropped,
            vec![
                "backlog-reorder:#reapedaway".to_string(),
                "backlog-reorder:#alsogone".to_string(),
            ]
        );
        assert!(options.pending_reorder.is_none());
        assert!(!options.has_pending_mutation());
    }

    #[test]
    fn resume_drops_only_the_applied_half_of_a_mixed_plan() {
        let mut options = replay_options();
        options.review_resolve = vec!["untypedgate".to_string(), "alreadygone".to_string()];
        options.pending_add = vec!["a brand new follow-up".to_string()];

        let dropped = agent_doc_repair_command_io::drop_already_applied_mutations(
            &mut options,
            tracked_work_doc(),
        );

        assert_eq!(dropped, vec!["review-resolve:#alreadygone".to_string()]);
        assert_eq!(options.review_resolve, vec!["untypedgate".to_string()]);
        assert_eq!(options.pending_add.len(), 1);
        assert!(options.has_pending_mutation());
    }

    #[test]
    fn no_pending_returns_false() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        std::fs::write(&doc, "# Doc\n\n## User\n\nHello\n").unwrap();
        assert_eq!(run(&doc).unwrap(), RepairOutcome::Noop);
    }

    #[test]
    fn repair_heals_duplicated_component_tail_before_component_parsing() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let sound = concat!(
            "---\nagent_doc_session: structural-repair\n---\n\n",
            "<!-- agent:queue -->\n",
            "- do [#preserved] preserve this partial operator prompt\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:icebox -->\n",
            "- [ ] Source-backed work is explicit and audited.\n",
            "<!-- /agent:icebox -->\n\n",
            "## Done\n\n",
            "<!-- agent:done archive=done.md -->\n\n",
            "<!-- completed work archived in done.md -->\n",
            "<!-- /agent:done -->",
        );
        let duplicated_tail = sound
            .find(" audited.")
            .map(|start| &sound[start..])
            .expect("fixture contains the mid-line duplicated suffix");
        std::fs::write(&doc, format!("{sound}{duplicated_tail}--\n>")).unwrap();

        assert_eq!(run(&doc).unwrap(), RepairOutcome::TemplateNormalized);
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), sound);
    }

    #[test]
    fn repair_materialization_requires_captured_response_block() {
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: build and install status — gpt-5\n\n",
            "- Reinstalled the CLI from this checkout.\n",
            "<!-- /patch:exchange -->\n",
        );
        let malformed = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Verification:\n",
            "- Reinstalled the CLI from this checkout.\n",
            "<!-- /agent:exchange -->\n",
        );

        let err = agent_doc_repair_io::ensure_repair_materialized_response(
            std::path::Path::new("session.md"),
            malformed,
            response,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("orphaned response replay did not materialize captured response"),
            "malformed body-only materialization must fail closed: {err}"
        );
    }

    #[test]
    fn cancel_preflight_cycle_protects_empty_preflight_without_run_cancel_proof() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        assert_eq!(
            agent_doc_repair_command_io::cancel_preflight_cycle(&doc).unwrap(),
            CancelOutcome::Protected
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
    }

    #[test]
    fn cancel_preflight_cycle_after_run_cancel_abandons_empty_preflight_immediately() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        assert_eq!(
            agent_doc_repair_command_io::cancel_preflight_cycle_after_run_cancel(&doc).unwrap(),
            CancelOutcome::Abandoned
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Abandoned);
    }

    /// Owner release cannot retire a quiet cycle. The harness's terminal
    /// event can authorize that exact recovery.
    #[test]
    fn cancel_preflight_cycle_after_owner_release_requires_a_harness_receipt() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        age_cycle_state(
            &doc,
            agent_doc_cycle_state_io::STALLED_CYCLE_RESOLVE_SECS + 1,
        );

        // The same cycle, asked without proof, is still protected.
        assert_eq!(
            agent_doc_repair_command_io::cancel_preflight_cycle(&doc).unwrap(),
            CancelOutcome::Protected
        );

        assert_eq!(
            agent_doc_repair_command_io::cancel_preflight_cycle_after_owner_release(&doc).unwrap(),
            CancelOutcome::Protected
        );
        record_fixture_turn_end(&doc);
        assert_eq!(
            agent_doc_repair_command_io::cancel_preflight_cycle_after_owner_release(&doc).unwrap(),
            CancelOutcome::Abandoned
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Abandoned);
    }

    /// `#suprecyclespin-staleopencycle`: `repair --apply-recovery` must be able to
    /// clear an ORPHANED empty preflight.
    ///
    /// `apply_closeout_recovery` asked only `cancel_preflight_cycle`, which carries
    /// `Unproven` authority and therefore refused an orphan exactly as it refuses a
    /// live cycle — reporting "cancellation was not proven" and recommending the
    /// operator cancel the harness run. On the pane that OWNS the document that
    /// remedy interrupts the very turn asking for it, so a stale supervisor blocked
    /// by this cycle had no non-destructive exit. Observed 2026-09-28 on
    /// `tasks/agent-doc/agent-doc-bugs.md`.
    #[test]
    fn apply_closeout_recovery_abandons_a_stalled_orphan_empty_preflight() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        age_cycle_state(
            &doc,
            agent_doc_cycle_state_io::STALLED_CYCLE_RESOLVE_SECS + 1,
        );

        record_fixture_turn_end(&doc);

        let applied = agent_doc_closeout_runtime_io::apply_closeout_recovery(&doc).unwrap();
        assert!(
            matches!(
                applied,
                agent_doc_flow_io::closeout::RecoveryApplication::Applied { .. }
            ),
            "a stalled orphan empty preflight must be reclaimable without \
             interrupting the owning pane, got {applied:?}"
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Abandoned);
    }

    /// The same escalation must NOT overtake a live first response: a fresh empty
    /// preflight is the normal state while a model is still generating, so
    /// `repair --apply-recovery` keeps refusing it (`#suprecyclespin-falseabandon`).
    #[test]
    fn apply_closeout_recovery_protects_a_fresh_empty_preflight() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        let applied = agent_doc_closeout_runtime_io::apply_closeout_recovery(&doc).unwrap();
        assert!(
            matches!(
                applied,
                agent_doc_flow_io::closeout::RecoveryApplication::NotApplied { .. }
            ),
            "a fresh empty preflight may still be generating its first response, \
             got {applied:?}"
        );
        assert_ne!(
            agent_doc_cycle_state_io::load(&doc).unwrap().unwrap().phase,
            agent_doc_turn::CyclePhase::Abandoned,
        );
    }

    /// Release alone must NOT reclaim: the route drain's projection await also
    /// reports `OwnerReleased` when there was no owner to release, and that is
    /// indistinguishable from a fresh cycle whose model has not answered yet.
    /// Reclaiming on release alone abandoned a brand-new preflight.
    #[test]
    fn cancel_preflight_cycle_after_owner_release_protects_a_fresh_empty_preflight() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        assert_eq!(
            agent_doc_repair_command_io::cancel_preflight_cycle_after_owner_release(&doc).unwrap(),
            CancelOutcome::Protected,
            "a fresh cycle may still be generating its first response"
        );
        assert!(
            agent_doc_cycle_state_io::load(&doc)
                .unwrap()
                .unwrap()
                .is_open(),
        );
    }

    /// An explicit run cancel needs no deadline: the caller stopped the run
    /// itself, so there is nothing left to wait for.
    #[test]
    fn cancel_preflight_cycle_after_run_cancel_needs_no_stall_deadline() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        assert_eq!(
            agent_doc_repair_command_io::cancel_preflight_cycle_after_run_cancel(&doc).unwrap(),
            CancelOutcome::Abandoned
        );
    }

    /// The new proof widens WHO may reclaim, never WHAT may be reclaimed: a
    /// cycle that owns a response capture still survives.
    #[test]
    fn cancel_preflight_cycle_after_owner_release_still_protects_a_capture() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        agent_doc_capture_io::capture_response(&doc, "### Re: do — opus-4-8\n\nDone.\n").unwrap();
        age_cycle_state(
            &doc,
            agent_doc_cycle_state_io::STALLED_CYCLE_RESOLVE_SECS + 1,
        );

        assert_eq!(
            agent_doc_repair_command_io::cancel_preflight_cycle_after_owner_release(&doc).unwrap(),
            CancelOutcome::Protected
        );
        assert!(
            agent_doc_cycle_state_io::load(&doc)
                .unwrap()
                .unwrap()
                .is_open(),
            "a released owner does not license discarding a captured response"
        );
    }

    #[test]
    fn cancel_preflight_cycle_protects_cycle_with_capture() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        // A response capture exists for this cycle → cancel must not discard it.
        agent_doc_capture_io::capture_response(&doc, "### Re: do — opus-4-8\n\nDone.\n").unwrap();

        assert_eq!(
            agent_doc_repair_command_io::cancel_preflight_cycle(&doc).unwrap(),
            CancelOutcome::Protected
        );
        assert!(
            agent_doc_cycle_state_io::load(&doc)
                .unwrap()
                .unwrap()
                .is_open(),
            "a cycle that owns a capture must stay open after cancel"
        );
    }

    #[test]
    fn cancel_preflight_cycle_protects_advanced_cycle() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "# Doc\n\n## User\n\nDo the thing\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_applied",
            Some(content),
            Some(content),
        )
        .unwrap();

        assert_eq!(
            agent_doc_repair_command_io::cancel_preflight_cycle(&doc).unwrap(),
            CancelOutcome::Protected
        );
    }

    #[test]
    fn cancel_preflight_cycle_noop_without_open_cycle() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        std::fs::write(&doc, "# Doc\n\nNothing\n").unwrap();
        assert_eq!(
            agent_doc_repair_command_io::cancel_preflight_cycle(&doc).unwrap(),
            CancelOutcome::NoOpenCycle
        );
    }

    #[test]
    fn repair_repositions_stale_boundary_after_answered_turn() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let snapshot_content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:keep-this-id -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let current_content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:keep-this-id -->\n",
            "Can we run specific rubrics for fine tuning?\n",
            "### Re: specific rubrics — gpt-5\n\n",
            "Yes.\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, current_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = run(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::TemplateNormalized);

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(repaired.contains("Can we run specific rubrics for fine tuning?"));
        assert!(repaired.contains("### Re: specific rubrics — gpt-5"));
        assert!(
            repaired
                .contains("Yes.\n<!-- agent:boundary:keep-this-id -->\n<!-- /agent:exchange -->"),
            "boundary should move to the true end of the answered turn:\n{repaired}"
        );

        let repaired_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(repaired_snapshot, repaired);
    }

    #[test]
    fn repair_normalizes_fragmented_inline_boundary_exchange() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let snapshot_content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: design review — model\n\nOriginal response.\n",
            "I don't see the diagrams.\n",
            "<!-- agent:boundary:turn -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let current_content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: design review — model\n\nOriginal response.\n",
            "I don't see the diagrams.\n\n",
            "How would CAS work?<!-- agent:boundary:turn --><!-- agent:boundary:turn -->\n",
            "- duplicated partial response line\n\n",
            "### Re: diagrams — model\n\nUse an explicit dark theme.\n",
            "How would CAS wo?\n",
            "### Re: CAS — model\n\nUse a lock around compare-and-delete.\n",
            "<!-- agent:boundary:turn -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, current_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = run(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::TemplateNormalized);

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(
            repaired.matches("<!-- agent:boundary:").count(),
            1,
            "{repaired}"
        );
        let diagrams_response = repaired.find("### Re: diagrams — model").unwrap();
        let complete_cas_prompt = repaired.find("How would CAS work?").unwrap();
        let cas_response = repaired.find("### Re: CAS — model").unwrap();
        assert!(
            diagrams_response < complete_cas_prompt && complete_cas_prompt < cas_response,
            "the complete prompt must follow the response that was in flight and precede its own response:\n{repaired}"
        );
        assert!(!repaired.contains("How would CAS wo?"), "{repaired}");
        assert!(
            !repaired.contains("duplicated partial response line"),
            "{repaired}"
        );
        assert!(
        repaired.contains(
            "Use a lock around compare-and-delete.\n<!-- agent:boundary:turn -->\n<!-- /agent:exchange -->"
        ),
        "{repaired}"
    );
    }

    #[test]
    fn repair_fragmented_exchange_retains_crdt_target_with_zero_editor_replicas() {
        let dir = setup_project();
        let doc = dir.path().join("session-live-authority.md");
        let snapshot_content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test-live\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: design review — model\n\nOriginal response.\n",
            "I don't see the diagrams.\n",
            "<!-- agent:boundary:turn -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let live_content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test-live\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: design review — model\n\nOriginal response.\n",
            "I don't see the diagrams.\n\n",
            "How would CAS work?<!-- agent:boundary:turn --><!-- agent:boundary:turn -->\n",
            "- duplicated partial response line\n\n",
            "### Re: diagrams — model\n\nUse an explicit dark theme.\n",
            "How would CAS wo?\n",
            "### Re: CAS — model\n\nUse a lock around compare-and-delete.\n",
            "<!-- agent:boundary:turn -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let stale_disk_projection =
            live_content.replacen("How would CAS wo?", "How would CAS w?", 1);
        std::fs::write(&doc, &stale_disk_projection).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let editor_identity = "intellij:repair-live-authority";
        agent_doc_test_support::publish_editor_text_via_crdt_relay(
            &doc,
            editor_identity,
            live_content,
        );
        let relay_identity = format!(
            "{editor_identity}:{}",
            doc.canonicalize().unwrap().display()
        );
        assert!(
            agent_doc_crdt_relay_io::deregister_replica_for_file(&doc, &relay_identity).unwrap(),
            "the test editor replica must be removed while editor authority remains"
        );

        let err = run(&doc).unwrap_err();
        assert!(
            err.downcast_ref::<agent_doc_document_realtime_io::AwaitEditorReplicaNoDiskWrite>()
                .is_some(),
            "repair must return the typed retained projection when no editor replica can receive it: {err:#}",
        );
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            stale_disk_projection,
            "repair must not force-project behind editor authority",
        );
        let authoritative = agent_doc_document_realtime_io::try_resolve_current_document_content(
            &doc,
            "repair_live_authority_test",
        )
        .unwrap();
        assert_eq!(authoritative, live_content);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .unwrap(),
            snapshot_content,
            "a deferred repair must not checkpoint an unacknowledged projection",
        );
        let pending = agent_doc_document_realtime_io::pending_document_write(&doc)
            .expect("the exact normalized target must remain retained");
        assert_eq!(
            pending
                .target_content
                .matches("<!-- agent:boundary:")
                .count(),
            1,
            "{}",
            pending.target_content,
        );
        assert!(
            !pending.target_content.contains("How would CAS wo?")
                && !pending.target_content.contains("How would CAS w?")
                && !pending
                    .target_content
                    .contains("duplicated partial response line"),
            "{}",
            pending.target_content,
        );
        assert!(
            pending.target_content.contains(
                "Use a lock around compare-and-delete.\n<!-- agent:boundary:turn -->\n<!-- /agent:exchange -->"
            ),
            "{}",
            pending.target_content,
        );
    }

    /// `#repairftstrike`: a retained write deferred on an unregistered editor
    /// replica, then converged. `write --commit` (empty stdin) found the response
    /// already present and committed it, but kept the answered free-text queue
    /// head: the queue pass only matches a `> **Queue prompt:**` echo against
    /// the stdin body, and there was none.
    #[test]
    fn repair_already_applied_strikes_the_free_text_head_its_response_quotes() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let head = "The lazily.md session crashed. Fix agent-doc causes.";
        let response = format!(
            "### Re: lazily.md session crash — opus-5-5\n\n> **Queue prompt:** {head}\n\nFixed.\n"
        );
        let baseline = format!(
            "---\nagent_doc_format: template\nagent_doc_session: test\nqueue_active: true\n---\n\n\
             ## Exchange\n\n<!-- agent:exchange patch=append -->\n\
             <!-- agent:boundary:old -->\n<!-- /agent:exchange -->\n\n\
             <!-- agent:queue -->\n- {head}\n- do [#other]\n<!-- /agent:queue -->\n"
        );
        let current = format!(
            "---\nagent_doc_format: template\nagent_doc_session: test\nqueue_active: true\n---\n\n\
             ## Exchange\n\n<!-- agent:exchange patch=append -->\n\
             {response}<!-- agent:boundary:new -->\n<!-- /agent:exchange -->\n\n\
             <!-- agent:queue -->\n- {head}\n- do [#other]\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_repair_io::pending::save_pending(&doc, &response).unwrap();

        let outcome = run(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::AlreadyApplied);

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(
            repaired.contains(&format!("~~{head}~~")),
            "the answered free-text head must be struck by the repair:\n{repaired}"
        );
        assert!(
            repaired.contains("- do [#other]") && !repaired.contains("~~do [#other]~~"),
            "an unanswered id-backed head must stay live:\n{repaired}"
        );
    }

    /// The committed session document a `#qresiduewedge` fixture starts from:
    /// an answer titled with the free-text head's exact text, committed without
    /// a `> **Queue prompt:**` echo, so the head stayed live in the queue.
    fn committed_heading_replay_doc(head: &str, extra_heads: &str, answered: bool) -> String {
        let answer = if answered {
            format!("### Re: {head}\nReviewed against the full PR. Verdict: request changes.\n")
        } else {
            String::new()
        };
        format!(
            "---\nagent_doc_format: template\nagent_doc_session: test\nqueue_active: true\n---\n\n\
             ## Exchange\n\n<!-- agent:exchange patch=append -->\n\
             {answer}<!-- agent:boundary:old -->\n<!-- /agent:exchange -->\n\n\
             <!-- agent:queue -->\n- do [#other]\n- {head}\n{extra_heads}<!-- /agent:queue -->\n"
        )
    }

    /// Run one cycle that answers `head` without an echo and commits it, the
    /// way cycle-1792108344702 did: the cycle is `committed`, its capture is
    /// terminal, and the head is still live in the committed queue.
    fn commit_unechoed_answer_cycle(
        dir: &Path,
        doc: &Path,
        head: &str,
        extra_heads: &str,
    ) -> String {
        let baseline = committed_heading_replay_doc(head, extra_heads, false);
        std::fs::write(doc, &baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            doc,
            &baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir, doc);
        agent_doc_cycle_state_io::start_preflight(doc, Some(&baseline), Some(&baseline)).unwrap();
        let answer = format!(
            "<!-- patch:exchange -->\n### Re: {head}\nReviewed against the full PR. Verdict: request changes.\n<!-- /patch:exchange -->\n"
        );
        agent_doc_capture_io::capture_response(doc, &answer).unwrap();
        agent_doc_capture_io::mark_committed(doc).unwrap();
        let committed = committed_heading_replay_doc(head, extra_heads, true);
        std::fs::write(doc, &committed).unwrap();
        agent_doc_cycle_state_io::mark_committed(
            doc,
            "commit_success",
            Some(&committed),
            Some(&committed),
        )
        .unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            doc,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        for args in [
            vec!["add", "session.md"],
            vec!["commit", "-m", "committed answer", "--no-verify"],
        ] {
            ProcessCommand::new("git")
                .current_dir(dir)
                .args(args)
                .status()
                .unwrap();
        }
        committed
    }

    /// The payload the Codex Stop hook saves for a repeated queue head
    /// (`wrap_repeated_queue_response_patch`): the chat summary under a
    /// `### Re: <head>` heading, with the head echoed as its queue prompt.
    fn repeated_head_stop_payload(head: &str) -> String {
        format!(
            "<!-- patch:exchange -->\n### Re: {head} — gpt-5\n\n\
             > **Queue prompt:**\n>\n> {head}\n\n\
             The assessment was refreshed; the PR is unchanged.\n<!-- /patch:exchange -->\n"
        )
    }

    /// `#qresiduewedge` (haiven-dev docs.md, 2026-10-16): a cycle committed an
    /// answer titled with the free-text head but without an echo, so the head
    /// stayed live. The Codex Stop hook then saved the closing chat summary as
    /// a second answer to that head. Its `### Re:` heading is already
    /// committed, so the replay guard refuses it by construction, and repair
    /// used to fail closed on it: every later preflight replayed the same
    /// capture and refused admission, and nothing could strike the head. The
    /// capture is now parked like any other unreplayable capture, and the head
    /// it proves answered is struck in the same repair.
    #[test]
    fn committed_heading_replay_capture_is_quarantined_and_strikes_answered_head() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let head =
            "See https://example.com/pull/48/changes#r1 https://example.com/pull/48/changes#r2";
        let unrelated = "Does the page status enum have an archived value?";
        let committed =
            commit_unechoed_answer_cycle(dir.path(), &doc, head, &format!("- {unrelated}\n"));
        // The operator queues more work after the commit (live-only edit).
        let live = committed.replace(
            "<!-- /agent:queue -->",
            "- audit the follow-up PR\n<!-- /agent:queue -->",
        );
        std::fs::write(&doc, &live).unwrap();
        let payload = repeated_head_stop_payload(head);
        agent_doc_repair_io::pending::save_pending(&doc, &payload).unwrap();

        let outcome = run(&doc).expect("a committed-heading replay must not fail closed");
        assert_eq!(outcome, RepairOutcome::BlockedCaptureQuarantined);

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(
            repaired.contains(&format!("~~{head}")),
            "the head the committed answer and the capture's echo both answer must be struck:\n{repaired}"
        );
        assert!(
            repaired.contains(&format!("- {unrelated}\n"))
                && repaired.contains("- audit the follow-up PR\n")
                && repaired.contains("- do [#other]\n"),
            "unanswered heads and the operator's new edit must stay live:\n{repaired}"
        );
        assert_eq!(
            repaired.matches("### Re: ").count(),
            1,
            "the duplicate answer must not be written:\n{repaired}"
        );
        assert!(!repaired.contains("The assessment was refreshed"));
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        assert!(
            agent_doc_repair_io::pending::load_active_pending_response(&doc)
                .unwrap()
                .is_none(),
            "the quarantined capture must never be replayed again"
        );
        let blocked_dir = dir.path().join(".agent-doc/repair-blocked");
        let parked = std::fs::read_dir(&blocked_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(parked.len(), 1, "the payload is preserved for forensics");
        assert!(parked[0].contains("The assessment was refreshed"));

        // The next admission's repair finds nothing left to replay.
        assert_eq!(run(&doc).unwrap(), RepairOutcome::Noop);
    }

    /// `#qresiduewedge` safety: the capture's echo alone is never enough. A head
    /// is struck only when the committed exchange already holds an answer
    /// titled with that head; a head echoed only by the parked (never written)
    /// capture stays live.
    #[test]
    fn committed_heading_replay_never_strikes_a_head_only_the_capture_answers() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let head =
            "See https://example.com/pull/48/changes#r1 https://example.com/pull/48/changes#r2";
        let other = "Audit the archived Confluence pages for drifted status values";
        commit_unechoed_answer_cycle(dir.path(), &doc, head, &format!("- {other}\n"));
        // The replay is titled with the committed head, but echoes a DIFFERENT
        // live head that no committed answer is titled with.
        let payload = format!(
            "<!-- patch:exchange -->\n### Re: {head} — gpt-5\n\n\
             > **Queue prompt:**\n>\n> {other}\n\nDone.\n<!-- /patch:exchange -->\n"
        );
        agent_doc_repair_io::pending::save_pending(&doc, &payload).unwrap();

        let outcome = run(&doc).expect("a committed-heading replay must not fail closed");
        assert_eq!(outcome, RepairOutcome::BlockedCaptureQuarantined);
        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(
            repaired.contains(&format!("- {other}\n")) && !repaired.contains(&format!("~~{other}")),
            "a head answered only by the parked capture must stay live:\n{repaired}"
        );
        assert!(
            repaired.contains(&format!("- {head}\n")),
            "the committed head was not echoed by this capture, so it stays live:\n{repaired}"
        );
    }

    #[test]
    fn repair_reorders_response_before_prompt_tail_when_pending_response_is_visible() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let response = "### Re: timeout fallback — gpt-5\n\nDone.\n";
        let snapshot_content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please handle the timeout fallback.\n",
            "<!-- agent:boundary:old -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let current_content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please handle the timeout fallback.\n",
            "### Re: timeout fallback — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:new -->\n",
            "Can you preserve the second paragraph too?\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, current_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_repair_io::pending::save_pending(&doc, response).unwrap();

        let outcome = run(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::AlreadyApplied);

        let repaired = std::fs::read_to_string(&doc).unwrap();
        let prompt_tail = repaired
            .find("Can you preserve the second paragraph too?")
            .unwrap();
        let response_heading = repaired.find("### Re: timeout fallback").unwrap();
        let boundary = repaired.find("<!-- agent:boundary:").unwrap();
        let close = repaired.find("<!-- /agent:exchange -->").unwrap();
        assert!(
            prompt_tail < response_heading,
            "repair should move prompt tail before response:\n{repaired}"
        );
        assert!(
            response_heading < boundary && boundary < close,
            "boundary should close the repaired response turn:\n{repaired}"
        );
    }

    #[test]
    fn repair_does_not_move_boundary_past_unanswered_prompt() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: older — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:keep-this-id -->\n",
            "❯ Can we run specific rubrics for fine tuning?\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = run(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::Noop);
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
    }

    #[test]
    fn save_and_clear_pending() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        std::fs::write(&doc, "content").unwrap();

        agent_doc_repair_io::pending::save_pending(&doc, "response text").unwrap();
        assert!(
            agent_doc_repair_io::load_active_pending_response(&doc)
                .unwrap()
                .is_some()
        );

        agent_doc_repair_io::pending::clear_pending(&doc).unwrap();
        assert!(
            agent_doc_repair_io::load_active_pending_response(&doc)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn repair_reaps_completed_backlog_without_pending_response() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "- [ ] [#aaaa] keep\n",
            "- [x] [#bbbb] drop\n",
            "<!-- /agent:pending -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = run(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::CompletedBacklogReaped);

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(repaired.contains("- [ ] [#aaaa] keep"));
        assert!(!repaired.contains("- [x] [#bbbb] drop"));
        assert!(repaired.contains("[#bbbb] drop"));

        let repaired_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(repaired_snapshot.contains("- [ ] [#aaaa] keep"));
        assert!(!repaired_snapshot.contains("- [x] [#bbbb] drop"));
        assert!(repaired_snapshot.contains("[#bbbb] drop"));
    }

    #[test]
    fn repair_backfills_legacy_done_ids_before_reaping_completed_backlog() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "- [ ] keep\n",
            "- [x] legacy drop\n",
            "<!-- /agent:pending -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = run(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::CompletedBacklogReaped);

        let repaired = std::fs::read_to_string(&doc).unwrap();
        let pending_body = repaired
            .split("<!-- agent:pending -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:pending -->").next())
            .expect("pending component");
        assert!(
            repaired.contains("- [ ] [#"),
            "open legacy item should be backfilled: {repaired}"
        );
        assert!(repaired.contains("keep"));
        assert!(!pending_body.contains("legacy drop"));
        assert!(repaired.contains("legacy drop"));

        let repaired_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        let snapshot_pending_body = repaired_snapshot
            .split("<!-- agent:pending -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:pending -->").next())
            .expect("snapshot pending component");
        assert!(repaired_snapshot.contains("- [ ] [#"));
        assert!(!snapshot_pending_body.contains("legacy drop"));
        assert!(repaired_snapshot.contains("legacy drop"));
        assert!(repaired_snapshot.contains("agent:done"));
    }

    #[test]
    fn repair_commits_reaped_completed_backlog_in_git_repo() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "- [ ] [#aaaa] keep\n",
            "- [x] [#bbbb] drop\n",
            "<!-- /agent:pending -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);

        let outcome = repair(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::CompletedBacklogReaped);

        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Ok(_) => {}
            other => panic!("expected clean closeout after repair, got {other:?}"),
        }

        let head = ProcessCommand::new("git")
            .current_dir(dir.path())
            .args(["show", "HEAD:test.md"])
            .output()
            .unwrap();
        let head_text = String::from_utf8_lossy(&head.stdout);
        assert!(head_text.contains("- [ ] [#aaaa] keep"));
        assert!(!head_text.contains("- [x] [#bbbb] drop"));
        assert!(head_text.contains("[#bbbb] drop"));
    }

    #[test]
    fn repair_completed_backlog_reap_preserves_live_prompt_outside_snapshot() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let snapshot_content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: earlier — gpt-5\n",
            "done\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "- [x] [#bbbb] drop\n",
            "<!-- /agent:pending -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n"
        );
        let live_content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange -->\n",
            "### Re: earlier — gpt-5\n",
            "done\n",
            "do #statusws. spec-test-build-install-commit-push\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "- [x] [#bbbb] drop\n",
            "<!-- /agent:pending -->\n\n",
            "<!-- agent:done -->\n",
            "<!-- /agent:done -->\n"
        );
        std::fs::write(&doc, live_content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot_content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = run(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::CompletedBacklogReaped);

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(repaired.contains("do #statusws. spec-test-build-install-commit-push"));
        assert!(!repaired.contains("- [x] [#bbbb] drop"));

        let repaired_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !repaired_snapshot.contains("do #statusws. spec-test-build-install-commit-push"),
            "snapshot must not absorb the live prompt"
        );
        assert!(!repaired_snapshot.contains("- [x] [#bbbb] drop"));

        let diff = agent_doc_diff_io::compute(
            &agent_doc_snapshot_io::DiffBaselineStore::new(agent_doc_ops_log_io::log_op),
            &doc,
        )
        .unwrap()
        .unwrap();
        assert!(diff.contains("do #statusws. spec-test-build-install-commit-push"));
    }

    #[test]
    fn recover_append_response() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "---\nsession: test\nagent_doc_format: append\nagent_doc_write: merge\n---\n\n## User\n\nHello\n";
        std::fs::write(&doc, content).unwrap();

        // Save a pending response
        agent_doc_repair_io::pending::save_pending(&doc, "This is the recovered response.")
            .unwrap();

        // Recover it
        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::ReplayedResponse);

        // Verify the response was written
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("This is the recovered response."));
        assert!(result.contains("## Assistant"));

        assert!(
            agent_doc_repair_io::load_active_pending_response(&doc)
                .unwrap()
                .is_none()
        );
    }

    /// `#fpecapturedresponse`: a retained editor-owned write that already carries
    /// the captured response owns its delivery. Repair must wait for it instead
    /// of replaying a second copy whose fresh queue step would consume whatever
    /// operator heads are current by then.
    #[test]
    fn repair_defers_to_a_retained_write_that_already_carries_the_response() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto -->\n",
            "- improve the docs please\n",
            "- a later operator item\n",
            "<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let response = "### Re: improve the docs — gpt-5\n\nDone.\n";
        agent_doc_repair_io::pending::save_pending(
            &doc,
            &format!("<!-- patch:exchange -->\n{response}<!-- /patch:exchange -->\n"),
        )
        .unwrap();
        let retained_target = content.replace(
            "<!-- agent:boundary:abc123 -->\n",
            &format!("{response}<!-- agent:boundary:abc123 -->\n"),
        );
        agent_doc_document_realtime_io::retain_deferred_document_write_target(
            &doc,
            content,
            &retained_target,
            "test_retained_response",
            agent_doc_document_realtime_io::DocumentWriteDeferredReason::EditorOwnerWithoutRegisteredReplica,
        )
        .unwrap();

        let err = run(&doc).expect_err("repair must wait for the retained write");
        assert!(
            format!("{err:#}").contains(
                agent_doc_turn::write_ownership::AWAIT_EDITOR_REPLICA_NO_DISK_WRITE_TOKEN
            ),
            "{err:#}"
        );
        // `#controllerrecyclelost`: the wait is derived from the shared
        // ownership predicate, never promised in repair's own words.
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("deferral, not a lost response"),
            "an owned retained write renders the predicate's deferral: {rendered}"
        );
        assert!(!rendered.contains("delivers it once"), "{rendered}");
        let after = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(after, content, "no second copy and no queue consumption");
        assert!(after.contains("- a later operator item"));
    }

    /// `#controllerrecyclelost`: a paused-attach record from a live editor
    /// process describes the document only while that editor still has it
    /// open. Once the tab is closed (the first step of the operator action, and
    /// the shape of this headless fixture), repair's retained-replay refusal
    /// drops the record instead of naming an operator action that already
    /// happened, and keeps the deferral to the retained write.
    #[test]
    fn repair_drops_a_paused_attach_hold_once_the_document_is_closed() {
        let dir = setup_project();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let response = "### Re: hydrate — gpt-5\n\nDone.\n";
        agent_doc_repair_io::pending::save_pending(
            &doc,
            &format!("<!-- patch:exchange -->\n{response}<!-- /patch:exchange -->\n"),
        )
        .unwrap();
        let retained_target = content.replace(
            "<!-- agent:boundary:abc123 -->\n",
            &format!("{response}<!-- agent:boundary:abc123 -->\n"),
        );
        agent_doc_document_realtime_io::retain_deferred_document_write_target(
            &doc,
            content,
            &retained_target,
            "test_retained_response",
            agent_doc_document_realtime_io::DocumentWriteDeferredReason::EditorOwnerWithoutRegisteredReplica,
        )
        .unwrap();
        agent_doc_crdt_relay_io::editor_attach_hold::record(
            dir.path(),
            &doc,
            &agent_doc_crdt_relay_io::editor_attach_hold::EditorAttachHold {
                status_token: "ambiguous-retained-projection".to_string(),
                editor_source: "jetbrains".to_string(),
                editor_pid: std::process::id(),
                canonical_path: doc.display().to_string(),
                recorded_at_ms: 1,
            },
        )
        .unwrap();

        let err = run(&doc).expect_err("repair must still defer to the retained write");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains(
                agent_doc_turn::write_ownership::AWAIT_EDITOR_REPLICA_NO_DISK_WRITE_TOKEN
            ),
            "{rendered}"
        );
        assert!(
            !rendered
                .contains(agent_doc_turn::write_ownership::EDITOR_ATTACH_AWAITS_OPERATOR_STATE),
            "a closed document holds no paused attach: {rendered}"
        );
        assert_eq!(
            agent_doc_crdt_relay_io::editor_attach_hold::load(dir.path(), &doc).unwrap(),
            None,
            "the detached document clears the hold"
        );
        let ops = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(ops.contains("reason=document_detached"), "{ops}");
        assert!(
            ops.contains("repair_replay_deferred_to_retained_write"),
            "{ops}"
        );
        assert!(ops.contains("verdict=deferred"), "{ops}");
    }

    #[test]
    fn repair_strikes_consumed_free_text_queue_head() {
        // #repair-strike-consumed-head: a recovered free-text-head response must
        // strike its queue head (finalize does; repair historically left it live,
        // so preflight re-presented the answered head).
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto -->\n",
            "- improve the docs please\n",
            "- a second queued item\n",
            "<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_repair_io::pending::save_pending(
            &doc,
            "<!-- patch:exchange -->\n### Re: improve the docs — gpt-5\n\nDone.\n<!-- /patch:exchange -->\n",
        )
        .unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::ReplayedResponse);

        let result = std::fs::read_to_string(&doc).unwrap();
        // The answered head is struck in place; the next item stays live.
        assert!(
            result.contains("~improve the docs please~"),
            "free-text queue head must be struck after repair replay:\n{result}"
        );
        assert!(
            result.contains("- a second queued item"),
            "the next queue item must remain live:\n{result}"
        );
    }

    /// A structural replay-debris cleanup must not stand in for replaying the
    /// retained capture. The Codex Stop hook's post-commit closeout captures
    /// into a fresh cycle, runs repair, then commits; when repair returned
    /// `TemplateNormalized` after the cleanup, the captured body never reached
    /// the document and the commit refused the closeout.
    #[test]
    fn repair_replays_retained_capture_after_structural_projection_cleanup() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let duplicated = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ operator prompt\n\n",
            "### Re: retained topic — gpt-5\n\nRetained response.\n\n",
            "### Re: intervening topic — gpt-5\n\nIntervening response.\n\n",
            "### Re: retained topic — gpt-5\n\n",
            "### Re: latest topic — gpt-5\n\nLatest response.\n",
            "<!-- agent:boundary:latest -->\n",
            "<!-- /agent:exchange -->\n",
        );
        let normalized =
            agent_doc_document_realtime_io::normalize_recoverable_response_replay_duplication(
                duplicated,
            )
            .expect("fixture must be a losslessly repairable replay");
        std::fs::write(&doc, duplicated).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            duplicated,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(duplicated), Some(duplicated))
            .unwrap();
        agent_doc_repair_io::pending::save_pending(
            &doc,
            "<!-- patch:exchange -->\n### Re: post-commit prompt — gpt-5\n\nFresh captured answer.\n<!-- /patch:exchange -->\n",
        )
        .unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(
            recovered,
            RepairOutcome::ReplayedResponse,
            "structural cleanup must continue into the retained capture replay"
        );
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("Fresh captured answer."),
            "captured response must be projected before any commit boundary:\n{result}"
        );
        assert_eq!(
            result.matches("### Re: retained topic — gpt-5").count(),
            normalized.matches("### Re: retained topic — gpt-5").count(),
            "structural replay debris must still be removed:\n{result}"
        );
        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("repair_structural_projection_continue_to_replay"));
    }

    #[test]
    fn repair_replay_preserves_response_leading_code_fence_after_prompt_fence() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ show fenced prompt\n",
            "```\n",
            "prompt body\n",
            "```\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_repair_io::pending::save_pending(
            &doc,
            "<!-- patch:exchange -->\n```\nresponse body\n```\n<!-- /patch:exchange -->\n",
        )
        .unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::ReplayedResponse);

        let result = std::fs::read_to_string(&doc).unwrap();
        let exchange = agent_doc_element::element::parse(&result)
            .unwrap()
            .into_iter()
            .find(|component| component.name == "exchange")
            .unwrap()
            .content(&result)
            .to_string();
        assert_eq!(
            exchange.matches("```").count(),
            4,
            "repair replay must preserve prompt and response fences:\n{exchange}"
        );
        assert!(
            exchange.contains("```\n```\nresponse body\n```"),
            "repair replay stripped the response opening fence:\n{exchange}"
        );
    }

    #[test]
    fn repair_leaves_do_id_queue_head_for_reap_path() {
        // do[#id] heads are struck by preflight's reap path once their backlog
        // item resolves; the repair strike must NOT touch them, or the head
        // desyncs from its still-open backlog id.
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto -->\n",
            "- do [#widget]\n",
            "<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_repair_io::pending::save_pending(
            &doc,
            "<!-- patch:exchange -->\n### Re: do [#widget] — gpt-5\n\nDone.\n<!-- /patch:exchange -->\n",
        )
        .unwrap();

        run(&doc).unwrap();

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- do [#widget]") && !result.contains("~do [#widget]~"),
            "do[#id] head must remain for the reap path:\n{result}"
        );
    }

    #[test]
    fn recover_plain_response_uses_template_path_for_template_docs() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "## User\n",
            "compact exchange\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "<!-- /agent:pending -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_repair_io::pending::save_pending(
            &doc,
            "Exchange compacted. No new work was run in this turn.",
        )
        .unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::ReplayedResponse);

        let result = std::fs::read_to_string(&doc).unwrap();
        let exchange_close = result.find("<!-- /agent:exchange -->").unwrap();
        let summary = result
            .find("Exchange compacted. No new work was run in this turn.")
            .unwrap();
        assert!(
            summary < exchange_close,
            "plain recovery for template docs should stay inside exchange:\n{result}"
        );
        assert!(
            !result[exchange_close..].contains("## Assistant"),
            "template recovery must not append inline assistant blocks after exchange:\n{result}"
        );
    }

    #[test]
    fn recover_plain_response_uses_strict_template_patch_in_git_repo() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ recover the captured response\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);

        let response = "### Re: captured response — gpt-5\n\nRecovered through strict write.\n";
        agent_doc_repair_io::pending::save_pending(&doc, response).unwrap();
        assert_eq!(run(&doc).unwrap(), RepairOutcome::ReplayedResponse);

        let result = std::fs::read_to_string(&doc).unwrap();
        let exchange_close = result.find("<!-- /agent:exchange -->").unwrap();
        let response_at = result.find("### Re: captured response — gpt-5").unwrap();
        assert!(
            response_at < exchange_close,
            "response escaped exchange:\n{result}"
        );
        assert_eq!(
            result.matches("### Re: captured response — gpt-5").count(),
            1
        );
        let head = ProcessCommand::new("git")
            .current_dir(dir.path())
            .args(["show", "HEAD:test.md"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&head.stdout).contains("Recovered through strict write."));
    }

    #[test]
    fn recover_historical_capture_uses_partial_proof_then_commits_full_response() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let baseline = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ fix partial response recovery\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(baseline), Some(baseline)).unwrap();

        let response = concat!(
            "### Re: partial response recovery — gpt-5\n\n",
            "The complete response is durable.\n\n",
            "- editor-buffer save uses the live target;\n",
            "- snapshot staging uses the committed target;\n",
            "- relay convergence stays live.\n",
        );
        agent_doc_capture_io::capture_response_with_current_content(&doc, response, baseline)
            .unwrap();
        agent_doc_capture_io::mark_committed_with_current_content(&doc, baseline).unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "incorrect_legacy_commit_boundary",
            Some(baseline),
            Some(baseline),
        )
        .unwrap();
        let partial = baseline
            .replace(
                "❯ fix partial response recovery",
                "❯ a newer unrelated prompt remains operator-owned",
            )
            .replace(
                "<!-- agent:boundary:abc123 -->",
                concat!(
                    "- relay convergence stays live.\n",
                    "- snapshot staging uses the committed target;\n",
                    "- editor-buffer save uses the live target;\n",
                    "<!-- agent:boundary:abc123 -->",
                ),
            );
        std::fs::write(&doc, &partial).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &partial,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        assert_eq!(run(&doc).unwrap(), RepairOutcome::ReplayedResponse);
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("The complete response is durable."));
        assert!(result.contains("a newer unrelated prompt remains operator-owned"));
        for line in [
            "- editor-buffer save uses the live target;",
            "- snapshot staging uses the committed target;",
            "- relay convergence stays live.",
        ] {
            assert_eq!(
                result.matches(line).count(),
                1,
                "duplicate line in:\n{result}"
            );
        }
        let head = ProcessCommand::new("git")
            .current_dir(dir.path())
            .args(["show", "HEAD:test.md"])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&head.stdout).contains("The complete response is durable.")
        );
    }

    #[test]
    fn recover_normalizes_captured_replace_pending_patch() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "- [ ] [#aaaa] existing\n",
            "<!-- /agent:pending -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: topic — gpt-5\n\n",
            "Recovered.\n",
            "<!-- /patch:exchange -->\n",
            "<!-- replace:pending -->\n",
            "- [x] [#aaaa] existing\n",
            "- [ ] [#bbbb] add regression coverage\n",
            "<!-- /replace:pending -->\n"
        );
        agent_doc_repair_io::pending::save_pending(&doc, response).unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::ReplayedResponse);

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("### Re: topic — gpt-5"));
        assert!(result.contains("- [x] [#aaaa] existing"));
        assert!(result.contains("- [ ] [#bbbb] add regression coverage"));
        assert!(!result.contains("replace:pending"));
    }

    #[test]
    fn empty_pending_cleaned_up() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        std::fs::write(&doc, "content").unwrap();

        // Model an empty artifact written by an older producer. New shared
        // pending-response capture rejects this shape before persistence.
        agent_doc_capture_io::capture_response(&doc, "").unwrap();
        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::Noop);

        assert!(
            agent_doc_repair_io::load_active_pending_response(&doc)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn recover_skips_duplicate_apply() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        // Document already contains the response content (as if IPC applied it)
        let response = "This is the response that was already applied.\nSecond line.\nThird line.";
        let content = format!(
            "---\nsession: test\n---\n\n## User\n\nHello\n\n## Assistant\n\n{}\n\n## User\n\n",
            response
        );
        std::fs::write(&doc, &content).unwrap();

        // Pending file still exists (clear_pending was never called after IPC write)
        agent_doc_repair_io::pending::save_pending(&doc, response).unwrap();

        // run should detect the content is already present and skip
        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::AlreadyApplied);

        // Document should be unchanged
        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result, content);

        assert!(
            agent_doc_repair_io::load_active_pending_response(&doc)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn recover_replays_capture_without_pending() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "---\nsession: test\nagent_doc_format: append\nagent_doc_write: merge\n---\n\n## User\n\nHello\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);

        agent_doc_repair_io::pending::save_pending(&doc, "Recovered from capture.").unwrap();
        agent_doc_repair_io::pending::clear_pending(&doc).unwrap();
        assert!(
            agent_doc_repair_io::load_active_pending_response(&doc)
                .unwrap()
                .is_none()
        );
        // Re-arm capture as if the write never happened.
        agent_doc_capture_io::capture_response(&doc, "Recovered from capture.").unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::ReplayedResponse);
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("Recovered from capture."));
    }

    #[test]
    fn binary_owned_resume_commits_one_durable_capture_exactly_once() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "---\nsession: test\nagent_doc_format: append\nagent_doc_write: merge\n---\n\n## User\n\nHello\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        agent_doc_capture_io::capture_response(&doc, "Binary-owned closeout.").unwrap();

        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("captured response should expose a durable resume key");
        let before_document = std::fs::read_to_string(&doc).unwrap();
        let before_cycle = agent_doc_cycle_state_io::load_with_closeout_projection(&doc).unwrap();
        let before_capture = agent_doc_capture_io::load_active(&doc).unwrap();
        let incumbent =
            agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        let deferred = agent_doc_repair_command_io::resume_captured_finalize(&doc, &key);
        assert!(
            !matches!(
                deferred,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "contended legacy resume must defer before effects: {deferred:?}",
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), before_document);
        assert_eq!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc).unwrap(),
            before_cycle
        );
        assert_eq!(
            agent_doc_capture_io::load_active(&doc).unwrap(),
            before_capture
        );
        drop(incumbent);
        let outcome = agent_doc_repair_command_io::resume_captured_finalize(&doc, &key);
        assert!(
            matches!(
                outcome,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "{outcome:?}"
        );
        assert!(matches!(
            agent_doc_repair_command_io::resume_captured_finalize(&doc, &key),
            agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Superseded
        ));

        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result.matches("Binary-owned closeout.").count(), 1);
        assert!(matches!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("cycle state")
                .phase,
            agent_doc_turn::CyclePhase::Committed
        ));
    }

    /// The unlocked resume observation is only an admission hint. A normal
    /// closeout that wins the controller lease while the resume is paused must
    /// land once; after the pause, the stale resume revalidates under the same
    /// lease -> apply-guard order and retires as superseded without effects.
    #[test]
    fn legacy_resume_revalidates_after_a_foreground_closeout_wins_pre_lock() {
        let _env = agent_doc_test_support::env_lock();
        let dir = setup_project();
        let doc = dir.path().join("legacy-pre-lock.md");
        let content = "---\nsession: test\nagent_doc_format: append\nagent_doc_write: merge\n---\n\n## User\n\nHello\n";
        let response = "Foreground closeout wins.";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        agent_doc_capture_io::capture_response(&doc, response).unwrap();
        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("capture key");

        let marker = dir.path().join("resume-before-owner.marker");
        let release = dir.path().join("resume-before-owner.release");
        unsafe {
            std::env::set_var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_FILE", &doc);
            std::env::set_var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_MARKER", &marker);
            std::env::set_var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_RELEASE", &release);
        }
        let resume_doc = doc.clone();
        let resume_key = key.clone();
        let resume = std::thread::spawn(move || {
            agent_doc_repair_command_io::resume_captured_finalize(&resume_doc, &resume_key)
        });
        wait_for_resume_owner_claim_barrier(&marker);

        let winner = agent_doc_write_runtime_io::run_command_with_response(
            agent_doc_write_command_io::CommandOptions::repair_replay(
                &doc,
                false,
                false,
                false,
                &[],
            ),
            agent_doc_write_command_io::CommitMode::Required,
            response.to_string(),
        );
        let after_winner_document = std::fs::read_to_string(&doc).unwrap();
        let after_winner_cycle =
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc).unwrap();
        let after_winner_capture = agent_doc_capture_io::load_active(&doc).unwrap();
        let ops_path = dir.path().join(".agent-doc/logs/ops.log");
        let after_winner_ops = std::fs::read_to_string(&ops_path).unwrap_or_default();
        std::fs::write(&release, b"release").unwrap();
        let stale_outcome = resume.join().unwrap();
        unsafe {
            std::env::remove_var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_FILE");
            std::env::remove_var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_MARKER");
            std::env::remove_var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_RELEASE");
        }

        winner.unwrap();
        assert!(
            matches!(
                stale_outcome,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Superseded
            ),
            "{stale_outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            after_winner_document
        );
        assert_eq!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc).unwrap(),
            after_winner_cycle
        );
        assert_eq!(
            agent_doc_capture_io::load_active(&doc).unwrap(),
            after_winner_capture
        );
        assert_eq!(
            std::fs::read_to_string(&ops_path).unwrap_or_default(),
            after_winner_ops,
            "the stale resume must not append an operation after the winner lands"
        );
        assert_eq!(after_winner_document.matches(response).count(), 1);
    }

    fn gh90_append_doc(dir: &TempDir) -> (std::path::PathBuf, &'static str) {
        let doc = dir.path().join("test.md");
        let content = "---\nsession: test\nagent_doc_format: append\nagent_doc_write: merge\n---\n\n## User\n\nHello\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        (doc, content)
    }

    const GH90_UNLANDABLE: &str =
        "Repaired the queue.\n<!-- agent:queue -->\n- leaked item\n<!-- /agent:queue -->\n";

    /// GH 90 ask 2: the write path classifies the response bytes BEFORE
    /// durable capture, so an unlandable response is refused up front with the
    /// structural reason and nothing is captured, retained, or written.
    #[test]
    fn gh90_unlandable_response_is_refused_before_durable_capture() {
        let dir = setup_project();
        let (doc, content) = gh90_append_doc(&dir);

        let err = agent_doc_write_runtime_io::run_command_with_response(
            agent_doc_write_command_io::CommandOptions::repair_replay(
                &doc,
                false,
                false,
                false,
                &[],
            ),
            agent_doc_write_command_io::CommitMode::Required,
            GH90_UNLANDABLE.to_string(),
        )
        .expect_err("an unlandable response must be refused");
        let message = format!("{err:#}");
        assert!(message.contains("can never land"), "{message}");
        assert!(
            message.contains("full document component dump"),
            "{message}"
        );
        assert!(message.contains("Nothing was captured"), "{message}");

        assert_eq!(
            agent_doc_repair_command_io::captured_finalize_resume_key(&doc).unwrap(),
            None,
            "a refused response must never become a durable capture"
        );
        assert!(
            agent_doc_repair_io::load_active_pending_response(&doc)
                .unwrap()
                .is_none()
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
        assert!(matches!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("cycle state")
                .phase,
            agent_doc_turn::CyclePhase::PreflightStarted
        ));
    }

    /// GH #137: the response-heading constructor in `agent-doc-turn` was never
    /// called by production. Cover the real strict-closeout path instead: an
    /// agent-authored model attribution and local timestamp must survive response
    /// canonicalization, template patching, document write, and commit.
    #[test]
    fn gh137_strict_closeout_writes_attributed_timestamped_heading_to_session_document() {
        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let content = concat!(
            "---\n",
            "session: gh137\n",
            "agent_doc_format: template\n",
            "agent_doc_write: merge\n",
            "---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Verify the response heading write path.\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        let heading = "### Re: GH #137 — gpt-5 · 2026-10-05T12:34-04:00";
        let response = format!(
            "<!-- patch:exchange -->\n{heading}\n\nProduction write-path coverage.\n<!-- /patch:exchange -->\n"
        );
        agent_doc_write_runtime_io::run_command_with_response(
            agent_doc_write_command_io::CommandOptions::repair_replay(
                &doc,
                true,
                false,
                false,
                &[],
            ),
            agent_doc_write_command_io::CommitMode::Required,
            response,
        )
        .unwrap();

        let written = std::fs::read_to_string(&doc).unwrap();
        assert!(
            written.contains(heading),
            "written session document:\n{written}"
        );
        assert_eq!(written.matches(heading).count(), 1);
        let committed = ProcessCommand::new("git")
            .current_dir(dir.path())
            .args(["show", "HEAD:session.md"])
            .output()
            .unwrap();
        assert!(committed.status.success());
        let committed = String::from_utf8(committed.stdout).unwrap();
        assert!(
            committed.contains(heading),
            "committed session document:\n{committed}"
        );
    }

    /// GH 91: ordinary `repair` (the route closeout drain's recovery step)
    /// replayed an unlandable capture into an append-format document — the
    /// template replay guard does not cover append documents. It must refuse
    /// with the structural report and leave the document and capture intact.
    #[test]
    fn gh91_plain_repair_refuses_an_unlandable_capture() {
        let dir = setup_project();
        let (doc, content) = gh90_append_doc(&dir);
        agent_doc_capture_io::capture_response(&doc, GH90_UNLANDABLE).unwrap();

        let err = agent_doc_repair_command_io::repair(&doc)
            .expect_err("repair must not replay an unlandable capture");
        let message = format!("{err:#}");
        assert!(
            message.contains("captured_response_unlandable"),
            "{message}"
        );
        assert!(
            message.contains("--requote-unlandable-capture"),
            "{message}"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
        assert!(
            agent_doc_session_check_io::current_unlandable_capture(&doc)
                .unwrap()
                .is_some(),
            "the capture is retained for the requote recovery"
        );
    }

    /// GH 90 asks 4 + 5: a capture made before the write-time gate existed
    /// (or by another path) whose bytes can never land. Every retry surface
    /// must report the structural reason and the exact recovery, stop
    /// retrying, and the recovery must land the requoted response atomically.
    #[test]
    fn gh90_unlandable_capture_stops_retrying_and_requote_recovery_lands_it() {
        let dir = setup_project();
        let (doc, content) = gh90_append_doc(&dir);
        agent_doc_capture_io::capture_response(&doc, GH90_UNLANDABLE).unwrap();
        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("captured response exposes a resume key");

        // Ask 4: the resume loop sees the structural reason, not an effect
        // failure, and is told to stop retrying with an exact command.
        for _ in 0..2 {
            match agent_doc_repair_command_io::resume_captured_finalize(&doc, &key) {
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Unlandable {
                    reason,
                    recovery,
                } => {
                    assert!(reason.contains("full document component dump"), "{reason}");
                    assert!(reason.contains("captured_response_unlandable"), "{reason}");
                    assert_eq!(
                        recovery,
                        format!(
                            "agent-doc repair {} --requote-unlandable-capture",
                            doc.display()
                        )
                    );
                }
                other => panic!("expected Unlandable, got {other:?}"),
            }
        }
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            content,
            "classifying an unlandable capture must not mutate the document"
        );
        let unlandable = agent_doc_session_check_io::current_unlandable_capture(&doc)
            .unwrap()
            .expect("session-check sees the same verdict");
        assert_eq!(unlandable.response_sha256, key.response_sha256);
        // `run_session_check` exits the process on INTERRUPTED; inspect the
        // same read-only status it prints.
        let session_check = match agent_doc_session_check_io::inspect_read_only(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::Interrupted(message) => message,
            agent_doc_session_check_io::SessionCheckStatus::Ok(message)
            | agent_doc_session_check_io::SessionCheckStatus::SteeringPending(message) => {
                panic!("session-check must report the unlandable capture, got Ok: {message}")
            }
        };
        assert!(session_check.contains("can never land"), "{session_check}");
        assert!(
            session_check.contains("full document component dump"),
            "session-check must surface the structural reason: {session_check}"
        );
        assert!(
            session_check.contains("--requote-unlandable-capture"),
            "{session_check}"
        );
        assert!(
            !session_check.contains("Retry only"),
            "a deterministic refusal must not prescribe a retry: {session_check}"
        );

        // Ask 5: the escape hatch re-captures with only marker bytes escaped
        // and lands it through the normal closeout, exactly once.
        let outcome = agent_doc_repair_command_io::requote_unlandable_capture(&doc).unwrap();
        assert!(
            matches!(
                outcome,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "{outcome:?}"
        );
        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result.matches("Repaired the queue.").count(), 1, "{result}");
        assert!(
            result
                .contains("&lt;!-- agent:queue --&gt;\n- leaked item\n&lt;!-- /agent:queue --&gt;"),
            "{result}"
        );
        assert!(
            agent_doc_element::element::structural_corruption_reason(&result).is_none(),
            "{result}"
        );
        assert!(matches!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("cycle state")
                .phase,
            agent_doc_turn::CyclePhase::Committed
        ));
        assert_eq!(
            agent_doc_session_check_io::current_unlandable_capture(&doc).unwrap(),
            None
        );
    }

    /// GH 90 ask 5: the escape hatch never rewrites a landable capture.
    #[test]
    fn gh90_requote_refuses_a_landable_capture_and_changes_nothing() {
        let dir = setup_project();
        let (doc, content) = gh90_append_doc(&dir);
        let landable = "Explained `i<!-- /agent:queue -->` in backticks.\n";
        agent_doc_capture_io::capture_response(&doc, landable).unwrap();
        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("capture");

        let err = agent_doc_repair_command_io::requote_unlandable_capture(&doc)
            .expect_err("a landable capture must not be rewritten");
        assert!(format!("{err:#}").contains("is landable"), "{err:#}");
        assert_eq!(
            agent_doc_repair_command_io::captured_finalize_resume_key(&doc).unwrap(),
            Some(key),
            "the original capture must be retained unchanged"
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
    }

    /// `#writeappliedcontinuation` — regression for the backend.md closeout
    /// captured by cycle-1787933898735. The response cell and its mutation plan
    /// were already materialized, then the supervisor replayed the whole
    /// response command after pending intent had been cleared.
    #[test]
    fn binary_owned_resume_continues_write_applied_capture_without_recapture() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\n",
            "session: test\n",
            "agent_doc_format: append\n",
            "agent_doc_write: merge\n",
            "---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#fix1] original next action\n",
            "<!-- /agent:backlog -->\n\n",
            "## User\n\n",
            "Hello\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        let response = "Recovered response with mutation intent.";
        let plan = agent_doc_write_command_io::CapturedCloseoutMutationPlan {
            pending_edit: vec!["fix1=narrowed recovery action".to_string()],
            ..Default::default()
        };
        let plan_json = serde_json::to_string(&plan).unwrap();
        agent_doc_capture_io::capture_response_with_current_content_and_intent_and_plan(
            &doc,
            response,
            content,
            Some(response),
            Some(&plan_json),
        )
        .unwrap();

        let applied = concat!(
            "---\n",
            "session: test\n",
            "agent_doc_format: append\n",
            "agent_doc_write: merge\n",
            "---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#fix1] narrowed recovery action\n",
            "<!-- /agent:backlog -->\n\n",
            "## User\n\n",
            "Hello\n\n",
            "## Assistant\n\n",
            "Recovered response with mutation intent.\n",
        );
        std::fs::write(&doc, applied).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "test_response_cell_write_applied",
            Some(applied),
            Some(applied),
        )
        .unwrap();
        agent_doc_repair_io::pending::clear_pending(&doc).unwrap();
        assert!(
            agent_doc_repair_io::load_active_pending_response(&doc)
                .unwrap()
                .is_none()
        );

        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("write-applied capture should expose a durable resume key");
        let before_document = std::fs::read_to_string(&doc).unwrap();
        let before_cycle = agent_doc_cycle_state_io::load_with_closeout_projection(&doc).unwrap();
        let before_capture = agent_doc_capture_io::load_active(&doc).unwrap();
        let incumbent =
            agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        let deferred = agent_doc_repair_command_io::resume_captured_finalize(&doc, &key);
        assert!(
            !matches!(
                deferred,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "contended materialized resume must defer before effects: {deferred:?}",
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), before_document);
        assert_eq!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc).unwrap(),
            before_cycle
        );
        assert_eq!(
            agent_doc_capture_io::load_active(&doc).unwrap(),
            before_capture
        );
        drop(incumbent);
        let outcome = agent_doc_repair_command_io::resume_captured_finalize(&doc, &key);
        assert!(
            matches!(
                outcome,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "{outcome:?}"
        );

        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result.matches(response).count(), 1);
        assert!(result.contains("[#fix1] narrowed recovery action"));
        assert!(!result.contains("[#fix1] original next action"));
        assert!(matches!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("cycle state")
                .phase,
            agent_doc_turn::CyclePhase::Committed
        ));
    }

    #[test]
    fn captured_resume_aborts_on_held_by_other_inside_git_ref_update_interval() {
        let _env = agent_doc_test_support::env_lock();
        let dir = setup_project();
        let doc = dir.path().join("resume-write-lease-loss.md");
        let content = "---\nsession: test\nagent_doc_format: append\nagent_doc_write: merge\n---\n\n## User\n\nHello\n";
        let response = "Retained across a mid-write lease loss.";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        let plan_json = serde_json::to_string(
            &agent_doc_write_command_io::CapturedCloseoutMutationPlan::default(),
        )
        .unwrap();
        agent_doc_capture_io::capture_response_with_current_content_and_intent_and_plan(
            &doc,
            response,
            content,
            Some(response),
            Some(&plan_json),
        )
        .unwrap();
        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("captured response");
        let marker = dir.path().join("resume-closeout-before-commit.marker");
        let release = dir.path().join("resume-closeout-before-commit.release");
        unsafe {
            std::env::set_var("AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_BARRIER_FILE", &doc);
            std::env::set_var(
                "AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_BARRIER_READY",
                &marker,
            );
            std::env::set_var(
                "AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_BARRIER_RELEASE",
                &release,
            );
        }
        let resume_doc = doc.clone();
        let resume_key = key.clone();
        let resume = std::thread::spawn(move || {
            agent_doc_repair_command_io::resume_captured_finalize(&resume_doc, &resume_key)
        });
        wait_for_resume_commit_barrier(&marker);
        unsafe {
            std::env::set_var(
                "AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_HELD_BY_OTHER_FILE",
                &doc,
            );
        }
        std::fs::write(&release, b"release").unwrap();
        let interrupted = resume.join().unwrap();
        assert!(
            !matches!(
                interrupted,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "lease loss must abort the terminal commit: {interrupted:?}"
        );
        let interrupted_state = agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
            .unwrap()
            .expect("retained cycle");
        assert_ne!(
            interrupted_state.phase,
            agent_doc_turn::CyclePhase::Committed
        );
        let interrupted_head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("initial HEAD");
        assert!(
            !interrupted_head.contains(response),
            "HeldByOther at the inner pre-update-ref fence must leave HEAD unchanged"
        );

        unsafe {
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_BARRIER_FILE");
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_BARRIER_READY");
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_BARRIER_RELEASE");
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_HELD_BY_OTHER_FILE");
        }
        let retry_guard =
            agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        let retry_effects = agent_doc_closeout_runtime_io::session_check_effects_under_apply_guard(
            &doc,
            &retry_guard,
        )
        .unwrap();
        use agent_doc_session_check_io::SessionCheckEffects;
        let recovered = retry_effects
            .resume_captured_finalize(&doc)
            .expect("the next guarded recovery must finish the retained closeout");
        assert!(
            matches!(
                recovered,
                agent_doc_session_check_io::CapturedFinalizeResumeOutcome::Committed
            ),
            "{recovered:?}"
        );
        assert_eq!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("recovered cycle")
                .phase,
            agent_doc_turn::CyclePhase::Committed
        );
        assert_eq!(
            std::fs::read_to_string(&doc)
                .unwrap()
                .matches(response)
                .count(),
            1
        );
    }

    #[test]
    fn foreground_finalize_aborts_on_owner_loss_inside_git_ref_update_interval() {
        let _env = agent_doc_test_support::env_lock();
        let dir = setup_project();
        let doc = dir.path().join("foreground-write-lease-loss.md");
        let content = "---\nsession: test\nagent_doc_format: append\nagent_doc_write: merge\n---\n\n## User\n\nHello\n";
        let response = "Foreground ownership is fenced through the exact Git CAS.";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        let marker = dir.path().join("foreground-inner-commit.marker");
        let release = dir.path().join("foreground-inner-commit.release");
        unsafe {
            std::env::set_var("AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_BARRIER_FILE", &doc);
            std::env::set_var(
                "AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_BARRIER_READY",
                &marker,
            );
            std::env::set_var(
                "AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_BARRIER_RELEASE",
                &release,
            );
        }
        let write_doc = doc.clone();
        let writer = std::thread::spawn(move || {
            agent_doc_write_runtime_io::run_command_with_response(
                agent_doc_write_command_io::CommandOptions::repair_replay(
                    &write_doc,
                    false,
                    false,
                    false,
                    &[],
                ),
                agent_doc_write_command_io::CommitMode::Required,
                response.to_string(),
            )
        });
        wait_for_resume_commit_barrier(&marker);
        unsafe {
            std::env::set_var(
                "AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_HELD_BY_OTHER_FILE",
                &doc,
            );
        }
        std::fs::write(&release, b"release").unwrap();
        let interrupted = writer.join().unwrap();
        assert!(
            interrupted.is_err(),
            "ordinary foreground finalize must carry its owner capability into the inner Git CAS"
        );
        assert_ne!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("retained foreground cycle")
                .phase,
            agent_doc_turn::CyclePhase::Committed
        );
        assert!(
            !agent_doc_git_io::revision::show_head(&doc)
                .unwrap()
                .expect("initial HEAD")
                .contains(response),
            "owner loss before update-ref must leave foreground response out of HEAD"
        );
        unsafe {
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_BARRIER_FILE");
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_BARRIER_READY");
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_BARRIER_RELEASE");
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_INNER_COMMIT_HELD_BY_OTHER_FILE");
        }
        let retry_guard =
            agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        let retry_effects = agent_doc_closeout_runtime_io::session_check_effects_under_apply_guard(
            &doc,
            &retry_guard,
        )
        .unwrap();
        use agent_doc_session_check_io::SessionCheckEffects;
        let recovered = retry_effects
            .resume_captured_finalize(&doc)
            .expect("guarded recovery must finish the retained foreground capture");
        assert!(
            matches!(
                recovered,
                agent_doc_session_check_io::CapturedFinalizeResumeOutcome::Committed
            ),
            "{recovered:?}"
        );
    }

    #[test]
    fn captured_resume_rejects_cycle_superseded_after_ref_before_terminal_promotion() {
        let _env = agent_doc_test_support::env_lock();
        let dir = setup_project();
        let doc = dir.path().join("resume-ref-landed-before-promotion.md");
        let content = "---\nsession: test\nagent_doc_format: append\nagent_doc_write: merge\n---\n\n## User\n\nHello\n";
        let response = "Ref landed, but terminal promotion still needs exact ownership.";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        let plan_json = serde_json::to_string(
            &agent_doc_write_command_io::CapturedCloseoutMutationPlan::default(),
        )
        .unwrap();
        agent_doc_capture_io::capture_response_with_current_content_and_intent_and_plan(
            &doc,
            response,
            content,
            Some(response),
            Some(&plan_json),
        )
        .unwrap();
        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("captured response");
        let marker = dir.path().join("ref-landed-promotion.marker");
        let release = dir.path().join("ref-landed-promotion.release");
        unsafe {
            std::env::set_var("AGENT_DOC_TEST_CLOSEOUT_REF_LANDED_BARRIER_FILE", &doc);
            std::env::set_var("AGENT_DOC_TEST_CLOSEOUT_REF_LANDED_BARRIER_READY", &marker);
            std::env::set_var(
                "AGENT_DOC_TEST_CLOSEOUT_REF_LANDED_BARRIER_RELEASE",
                &release,
            );
        }
        let resume_doc = doc.clone();
        let resume_key = key.clone();
        let resume = std::thread::spawn(move || {
            agent_doc_repair_command_io::resume_captured_finalize(&resume_doc, &resume_key)
        });
        wait_for_resume_commit_barrier(&marker);
        let ref_landed_head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("ref-landed HEAD");
        assert!(
            ref_landed_head.contains(response),
            "the barrier must be after the Git ref CAS"
        );
        assert_ne!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("pre-promotion cycle")
                .phase,
            agent_doc_turn::CyclePhase::Committed,
            "the barrier must be before terminal cycle promotion"
        );
        unsafe {
            std::env::set_var("AGENT_DOC_TEST_CLOSEOUT_FORCE_CYCLE_SUPERSEDED_FILE", &doc);
        }
        std::fs::write(&release, b"release").unwrap();
        let interrupted = resume.join().unwrap();
        assert!(
            !matches!(
                interrupted,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "a bare ref receipt must not authorize stale terminal promotion: {interrupted:?}"
        );
        assert_ne!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("retained pre-promotion cycle")
                .phase,
            agent_doc_turn::CyclePhase::Committed
        );
        unsafe {
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_REF_LANDED_BARRIER_FILE");
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_REF_LANDED_BARRIER_READY");
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_REF_LANDED_BARRIER_RELEASE");
            std::env::remove_var("AGENT_DOC_TEST_CLOSEOUT_FORCE_CYCLE_SUPERSEDED_FILE");
        }
        let retry_guard =
            agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        let retry_effects = agent_doc_closeout_runtime_io::session_check_effects_under_apply_guard(
            &doc,
            &retry_guard,
        )
        .unwrap();
        use agent_doc_session_check_io::SessionCheckEffects;
        let recovered = retry_effects
            .resume_captured_finalize(&doc)
            .expect("retry must promote the already-landed exact response");
        assert!(
            matches!(
                recovered,
                agent_doc_session_check_io::CapturedFinalizeResumeOutcome::Committed
            ),
            "{recovered:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&doc)
                .unwrap()
                .matches(response)
                .count(),
            1
        );
    }

    #[test]
    fn captured_resume_aborts_when_outer_lease_is_lost_during_session_recovery() {
        let _env = agent_doc_test_support::env_lock();
        let dir = setup_project();
        let doc = dir.path().join("resume-session-lease-loss.md");
        let content = "---\nsession: test\nagent_doc_format: append\nagent_doc_write: merge\n---\n\n## User\n\nHello\n";
        let response = "Materialized before recovery lost its lease.";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        agent_doc_capture_io::capture_response(&doc, response).unwrap();
        let applied = format!("{content}\n## Assistant\n\n{response}\n");
        std::fs::write(&doc, &applied).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "test_materialized_response_write_applied",
            Some(&applied),
            Some(&applied),
        )
        .unwrap();
        agent_doc_repair_io::pending::clear_pending(&doc).unwrap();
        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("materialized capture");
        let marker = dir.path().join("resume-session-before-commit.marker");
        let release = dir.path().join("resume-session-before-commit.release");
        unsafe {
            std::env::set_var(
                "AGENT_DOC_TEST_CAPTURED_RESUME_SESSION_BEFORE_COMMIT_FILE",
                &doc,
            );
            std::env::set_var(
                "AGENT_DOC_TEST_CAPTURED_RESUME_SESSION_BEFORE_COMMIT_MARKER",
                &marker,
            );
            std::env::set_var(
                "AGENT_DOC_TEST_CAPTURED_RESUME_SESSION_BEFORE_COMMIT_RELEASE",
                &release,
            );
        }
        let resume_doc = doc.clone();
        let resume_key = key.clone();
        let resume = std::thread::spawn(move || {
            agent_doc_repair_command_io::resume_captured_finalize(&resume_doc, &resume_key)
        });
        wait_for_resume_commit_barrier(&marker);
        unsafe {
            std::env::set_var("AGENT_DOC_TEST_CAPTURED_RESUME_FORCE_LEASE_LOST_FILE", &doc);
        }
        std::fs::write(&release, b"release").unwrap();
        let interrupted = resume.join().unwrap();
        assert!(
            !matches!(
                interrupted,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "lease loss must abort recovery commit: {interrupted:?}"
        );
        assert_ne!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("retained cycle")
                .phase,
            agent_doc_turn::CyclePhase::Committed
        );

        unsafe {
            std::env::remove_var("AGENT_DOC_TEST_CAPTURED_RESUME_SESSION_BEFORE_COMMIT_FILE");
            std::env::remove_var("AGENT_DOC_TEST_CAPTURED_RESUME_SESSION_BEFORE_COMMIT_MARKER");
            std::env::remove_var("AGENT_DOC_TEST_CAPTURED_RESUME_SESSION_BEFORE_COMMIT_RELEASE");
            std::env::remove_var("AGENT_DOC_TEST_CAPTURED_RESUME_FORCE_LEASE_LOST_FILE");
        }
        let recovered = agent_doc_repair_command_io::resume_captured_finalize(&doc, &key);
        assert!(
            matches!(
                recovered,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "retry must finish the materialized closeout: {recovered:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&doc)
                .unwrap()
                .matches(response)
                .count(),
            1
        );
    }

    /// A materialized response can be committed by the normal closeout owner
    /// after the resume's unlocked read but before its owner claim. The stale
    /// resume must classify that exact phase/generation cut as superseded and
    /// leave every durable plane at the winner's state.
    #[test]
    fn materialized_resume_revalidates_after_closeout_lands_pre_lock() {
        let _env = agent_doc_test_support::env_lock();
        let dir = setup_project();
        let doc = dir.path().join("materialized-pre-lock.md");
        let content = "---\nsession: test\nagent_doc_format: append\nagent_doc_write: merge\n---\n\n## User\n\nHello\n";
        let response = "Materialized closeout winner.";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        agent_doc_capture_io::capture_response(&doc, response).unwrap();
        let applied = format!("{content}\n## Assistant\n\n{response}\n");
        std::fs::write(&doc, &applied).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "test_materialized_response_write_applied",
            Some(&applied),
            Some(&applied),
        )
        .unwrap();
        agent_doc_repair_io::pending::clear_pending(&doc).unwrap();
        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("materialized capture key");

        let marker = dir.path().join("materialized-before-owner.marker");
        let release = dir.path().join("materialized-before-owner.release");
        unsafe {
            std::env::set_var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_FILE", &doc);
            std::env::set_var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_MARKER", &marker);
            std::env::set_var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_RELEASE", &release);
        }
        let resume_doc = doc.clone();
        let resume_key = key.clone();
        let resume = std::thread::spawn(move || {
            agent_doc_repair_command_io::resume_captured_finalize(&resume_doc, &resume_key)
        });
        wait_for_resume_owner_claim_barrier(&marker);

        let lease = match agent_doc_write_runtime_io::claim_captured_finalize_resume_closeout_lease(
            &doc,
            &cycle.cycle_id,
        )
        .unwrap()
        {
            agent_doc_write_runtime_io::CapturedFinalizeResumeLeaseClaim::Acquired(lease) => lease,
            agent_doc_write_runtime_io::CapturedFinalizeResumeLeaseClaim::CycleSuperseded => {
                panic!("the materialized cycle must still be open")
            }
        };
        let guard = agent_doc_queue_io::queue_edit_owner::QueueEditGuard::acquire(&doc).unwrap();
        let winner = agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "test_foreground_materialized_closeout_committed",
            Some(&applied),
            Some(&applied),
        );
        drop(guard);
        drop(lease);
        let after_winner_document = std::fs::read_to_string(&doc).unwrap();
        let after_winner_cycle =
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc).unwrap();
        let after_winner_capture = agent_doc_capture_io::load_active(&doc).unwrap();
        let ops_path = dir.path().join(".agent-doc/logs/ops.log");
        let after_winner_ops = std::fs::read_to_string(&ops_path).unwrap_or_default();
        std::fs::write(&release, b"release").unwrap();
        let stale_outcome = resume.join().unwrap();
        unsafe {
            std::env::remove_var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_FILE");
            std::env::remove_var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_MARKER");
            std::env::remove_var("AGENT_DOC_TEST_RESUME_BEFORE_OWNER_CLAIM_RELEASE");
        }

        winner.unwrap();
        assert!(
            matches!(
                stale_outcome,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Superseded
            ),
            "{stale_outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            after_winner_document
        );
        assert_eq!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc).unwrap(),
            after_winner_cycle
        );
        assert_eq!(
            agent_doc_capture_io::load_active(&doc).unwrap(),
            after_winner_capture
        );
        assert_eq!(
            std::fs::read_to_string(&ops_path).unwrap_or_default(),
            after_winner_ops,
            "the stale materialized resume must not append an operation"
        );
        assert_eq!(after_winner_document.matches(response).count(), 1);
    }

    /// A capture can retain a response-only proof and a larger write intent.
    /// Repair must validate the projection it just proved materialized, not
    /// switch back to the smaller proof and diagnose the applied write as
    /// hostile baseline drift.
    #[test]
    fn write_applied_materialized_intent_owns_baseline_validation() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let baseline = concat!(
            "---\n",
            "session: test\n",
            "agent_doc_format: append\n",
            "agent_doc_write: merge\n",
            "---\n\n",
            "## User\n\n",
            "Hello\n",
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(baseline), Some(baseline)).unwrap();

        let proof = "canonical response-only proof";
        let intent = "materialized complete response intent";
        agent_doc_capture_io::capture_response_with_current_content_and_intent_and_plan(
            &doc,
            proof,
            baseline,
            Some(intent),
            None,
        )
        .unwrap();
        let applied = format!("{baseline}\n## Assistant\n\n{intent}\n");
        std::fs::write(&doc, &applied).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "test_materialized_intent_write_applied",
            Some(&applied),
            Some(&applied),
        )
        .unwrap();

        let outcome = repair(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::AlreadyApplied);
        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result.matches(intent).count(), 1);
        assert!(!result.contains(proof));
        assert!(matches!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("cycle state")
                .phase,
            agent_doc_turn::CyclePhase::Committed
        ));
    }

    /// `#captureresumereplaynotidempotent` — the resume replayed a
    /// `--backlog-add` its own earlier run had already inserted, hit the
    /// `#preset-item-id-collision-enforce` guard, and reported
    /// `refusing to commit a half-applied cycle` for a FULLY-applied document.
    ///
    /// Observed live 2026-09-11 on `tasks/agent-doc/agent-doc-bugs.md`
    /// (cycle-1789141752182): response, queue strike, `--done` reap and
    /// `--backlog-add` had all landed and only the commit was outstanding, so
    /// the recovery named by the `#capturedresumeunowned` remedy could not run
    /// on exactly the document that needed it.
    /// `#closeoutleaseresume` (GH #240 follow-up): a captured-finalize resume
    /// whose capture predates the typed mutation plan falls back to the legacy
    /// repair coordinator. Its already-applied branch strikes answered
    /// free-text queue heads and commits — and it used to do both WITHOUT the
    /// closeout lease a live `respond` closeout holds, so two closeout drivers
    /// overlapped on one cycle.
    ///
    /// Reproduction: a foreground closeout holds the lease through the real
    /// controller actor while the supervisor's resume runs. The resume must
    /// defer on the lease (a bounded `RetryAt`) and mutate nothing; once the
    /// foreground releases, the same resume lands the closeout exactly once.
    #[test]
    fn legacy_captured_finalize_resume_defers_to_a_live_closeout_lease() {
        use agent_doc_controller_io::project_controller as controller;

        let dir = setup_project();
        let doc = dir.path().join("session.md");
        let head = "Fix the closeout lease race.";
        let response =
            format!("### Re: closeout lease race\n\n> **Queue prompt:** {head}\n\nFixed.\n");
        let baseline = format!(
            "---\nagent_doc_format: template\nagent_doc_session: test\nqueue_active: true\n---\n\n\
             ## Exchange\n\n<!-- agent:exchange patch=append -->\n\
             <!-- agent:boundary:old -->\n<!-- /agent:exchange -->\n\n\
             <!-- agent:queue -->\n- {head}\n- do [#other]\n<!-- /agent:queue -->\n"
        );
        let applied = format!(
            "---\nagent_doc_format: template\nagent_doc_session: test\nqueue_active: true\n---\n\n\
             ## Exchange\n\n<!-- agent:exchange patch=append -->\n\
             {response}<!-- agent:boundary:new -->\n<!-- /agent:exchange -->\n\n\
             <!-- agent:queue -->\n- {head}\n- do [#other]\n<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, &baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        let cycle =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(&baseline), Some(&baseline))
                .unwrap();
        // A capture with no typed mutation plan: the resume takes the legacy
        // repair fallback, not `run_command_with_response`.
        agent_doc_capture_io::capture_response_with_current_content_and_intent(
            &doc, &response, &baseline, None,
        )
        .unwrap();
        // The live closeout's response cell is visible; its queue strike and
        // commit are still ahead of it.
        std::fs::write(&doc, &applied).unwrap();

        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("captured response should expose a durable resume key");

        // The live `respond` closeout holds the lease through the actor.
        let respond_owner = controller::new_closeout_owner_id("test-foreground-finalize");
        let claimed = controller::claim_closeout_owner_guard_for_file(
            &doc,
            controller::CloseoutOwnerClaimRequest {
                expected_cycle_id: Some(cycle.cycle_id.clone()),
                owner_id: respond_owner.clone(),
                owner_pid: std::process::id(),
                role: controller::CLOSEOUT_OWNER_ROLE_FOREGROUND_FINALIZE.to_string(),
                now_secs: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                lease_secs: controller::CLOSEOUT_OWNER_LEASE_SECS,
                allow_dead_owner_takeover: true,
            },
        )
        .unwrap();
        assert!(
            matches!(
                &claimed,
                controller::CloseoutOwnerGuardClaimOutcome::Acquired(_)
            ),
            "{claimed:?}"
        );

        let deferred = agent_doc_repair_command_io::resume_captured_finalize(&doc, &key);
        assert!(
            matches!(
                deferred,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::RetryAt { .. }
            ),
            "a resume that cannot acquire the closeout lease must defer on its deadline: {deferred:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            applied,
            "the resume must not mutate the document while another closeout holds the lease"
        );
        assert!(
            !agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("cycle state")
                .phase
                .eq(&agent_doc_turn::CyclePhase::Committed),
            "the resume must not commit a cycle another closeout owns"
        );

        drop(claimed);

        let landed = agent_doc_repair_command_io::resume_captured_finalize(&doc, &key);
        assert!(
            matches!(
                landed,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "{landed:?}"
        );
        let result = std::fs::read_to_string(&doc).unwrap();
        // The response cell landed once. Its text also appears as the struck
        // row's generated `**Summary:**`, which is the tree staying intact
        // (`#responserowqueuehead`), not a second application of the response.
        assert_eq!(result.matches("\nFixed.\n").count(), 1, "{result}");
        assert!(result.contains("**Summary:** Fixed.\n"), "{result}");
        assert!(
            result.contains(&format!("~~{head}~~")),
            "the lease holder strikes the answered head:\n{result}"
        );
        assert!(
            result.contains("- do [#other]") && !result.contains("~~do [#other]~~"),
            "the unanswered head stays live:\n{result}"
        );
    }

    #[test]
    fn binary_owned_resume_replays_an_already_applied_backlog_add_as_a_no_op() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\n",
            "session: test\n",
            "agent_doc_format: append\n",
            "agent_doc_write: merge\n",
            "---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#fix1] original next action\n",
            "<!-- /agent:backlog -->\n\n",
            "## User\n\n",
            "Hello\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        let response = "Recovered response whose backlog add already landed.";
        let plan = agent_doc_write_command_io::CapturedCloseoutMutationPlan {
            pending_add: vec!["[#newwork] follow up on the wedge".to_string()],
            ..Default::default()
        };
        let plan_json = serde_json::to_string(&plan).unwrap();
        agent_doc_capture_io::capture_response_with_current_content_and_intent_and_plan(
            &doc,
            response,
            content,
            Some(response),
            Some(&plan_json),
        )
        .unwrap();

        // The add already applied on disk before delivery stalled. Only the
        // commit is outstanding.
        let applied = concat!(
            "---\n",
            "session: test\n",
            "agent_doc_format: append\n",
            "agent_doc_write: merge\n",
            "---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#newwork] follow up on the wedge\n",
            "- [ ] [#fix1] original next action\n",
            "<!-- /agent:backlog -->\n\n",
            "## User\n\n",
            "Hello\n",
        );
        std::fs::write(&doc, applied).unwrap();

        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("captured response should expose a durable resume key");
        let outcome = agent_doc_repair_command_io::resume_captured_finalize(&doc, &key);
        assert!(
            matches!(
                outcome,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "an already-applied add must replay as a no-op, not a collision: {outcome:?}"
        );

        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(
            result.matches("[#newwork]").count(),
            1,
            "the replay must not duplicate the item it already added: {result}"
        );
        assert_eq!(result.matches(response).count(), 1, "{result}");
        assert!(matches!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("cycle state")
                .phase,
            agent_doc_turn::CyclePhase::Committed
        ));
    }

    /// `#deferredmutdrop` — a deferred retained write used to resume with the
    /// response and DROP its tracked-work mutation plan.
    ///
    /// Observed live 2026-09-10 on `cycle-1789080212116` with no live editor
    /// registration: `respond --done ... --backlog-gate ... --backlog-add ...`
    /// failed with `recovery=await_editor_replica_no_disk_write`, the retained
    /// response converged and committed as `3e61bbb726`, and not one of the five
    /// tracked-work mutations applied — backlog, queue, and review were
    /// byte-identical to their pre-cycle state. Recovery took a separate
    /// `write --pending-only --commit` plus `commit` from the owning pane.
    /// `#respondcloseoutbacklog` — the retained-then-absorbed path applied
    /// every bare-tag `--backlog-add` twice.
    ///
    /// Observed live 2026-10-11 on `tasks/agent-doc/agent-doc-bugs.md`
    /// (`cycle-1791709177070`): `respond --backlog-add "#loadbudgettests
    /// [agent-doc] ..."` (x4) reopened a committed cycle for the pending-only
    /// update, its tracked-work half was retained by the delivery projection,
    /// and the captured-finalize resume then replayed the same plan
    /// (`captured_finalize_resume_tracked_work_replay
    /// recovery=pending_only_no_commit`) while the foreground's retained write
    /// converged and was absorbed. The witness said "unlanded" because the
    /// retained transaction never flipped `tracked_work_mutations_applied`, and
    /// the replayed add found `#loadbudgettests` taken, so it filed
    /// `[#wallclockbudget] #loadbudgettests [agent-doc] ...` beside
    /// `[#loadbudgettests] [agent-doc] ...`: 4 adds became 8 backlog items and
    /// 8 queue heads.
    ///
    /// Here the foreground's retained write has ALREADY been absorbed (backlog
    /// items and queue heads present under the given ids) when the resume
    /// replays the captured plan; the replay must apply nothing.
    #[test]
    fn resume_replay_of_an_absorbed_retained_bare_tag_add_applies_exactly_once() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\n",
            "session: test\n",
            "agent_doc_format: append\n",
            "agent_doc_write: merge\n",
            "queue: start\n",
            "---\n\n",
            "<!-- agent:queue priority go -->\n",
            "- do [#fix1]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog priority queue -->\n",
            "- [ ] [#fix1] original next action\n",
            "<!-- /agent:backlog -->\n\n",
            "## User\n\n",
            "Hello\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        let response = "Follow-ups filed for the retained closeout.";
        let adds = [
            "#loadbudgettests [agent-doc] Wall-clock budget tests fail under concurrent load",
            "#qheadresiduestrike [agent-doc] The residue strike can still strike a re-typed head",
        ];
        let plan = agent_doc_write_command_io::CapturedCloseoutMutationPlan {
            pending_add: adds.iter().map(|add| add.to_string()).collect(),
            ..Default::default()
        };
        let plan_json = serde_json::to_string(&plan).unwrap();
        agent_doc_capture_io::capture_response_with_current_content_and_intent_and_plan(
            &doc,
            response,
            content,
            Some(response),
            Some(&plan_json),
        )
        .unwrap();
        // `#mutplanwitness`: the cycle asked for tracked-work mutations, and
        // the retained transaction never recorded them as applied — exactly
        // the facts the live witness saw, so the resume DOES replay.
        agent_doc_cycle_state_io::record_requested_tracked_work_mutations(&doc).unwrap();

        // The foreground's retained write converged and was absorbed: both
        // halves are visible under the GIVEN ids.
        let absorbed = concat!(
            "---\n",
            "session: test\n",
            "agent_doc_format: append\n",
            "agent_doc_write: merge\n",
            "queue: start\n",
            "---\n\n",
            "<!-- agent:queue priority go -->\n",
            "- do [#fix1]\n",
            "- do [#loadbudgettests]\n",
            "- do [#qheadresiduestrike]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:backlog priority queue -->\n",
            "- [ ] [#loadbudgettests] [agent-doc] Wall-clock budget tests fail under concurrent load\n",
            "- [ ] [#qheadresiduestrike] [agent-doc] The residue strike can still strike a re-typed head\n",
            "- [ ] [#fix1] original next action\n",
            "<!-- /agent:backlog -->\n\n",
            "## User\n\n",
            "Hello\n\n",
            "## Assistant\n\n",
            "Follow-ups filed for the retained closeout.\n",
        );
        std::fs::write(&doc, absorbed).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "test_response_cell_write_applied",
            Some(absorbed),
            Some(absorbed),
        )
        .unwrap();
        agent_doc_repair_io::pending::clear_pending(&doc).unwrap();

        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("write-applied capture should expose a durable resume key");
        let outcome = agent_doc_repair_command_io::resume_captured_finalize(&doc, &key);
        assert!(
            matches!(
                outcome,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "{outcome:?}"
        );

        let result = std::fs::read_to_string(&doc).unwrap();
        for id in ["loadbudgettests", "qheadresiduestrike"] {
            assert_eq!(
                result
                    .matches(&format!("- [ ] [#{id}] [agent-doc]"))
                    .count(),
                1,
                "#{id} must be filed exactly once under its given id: {result}"
            );
            assert!(
                !result.contains(&format!("] #{id} ")),
                "#{id} must never be re-filed under a coined id with the given id left in the text: {result}"
            );
            assert_eq!(
                result.matches(&format!("do [#{id}]")).count(),
                1,
                "#{id} must have exactly one queue head: {result}"
            );
        }
        assert_eq!(
            result.matches("- [ ] [#").count(),
            3,
            "the backlog holds the two follow-ups and #fix1, nothing else: {result}"
        );
        assert_eq!(result.matches(response).count(), 1, "{result}");

        let ops_log =
            std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default();
        assert!(
            ops_log.contains("captured_finalize_resume_tracked_work_already_applied")
                && ops_log.contains("backlog-add:#loadbudgettests")
                && ops_log.contains("backlog-add:#qheadresiduestrike"),
            "the resume must record that it dropped the absorbed adds by id: {ops_log}"
        );
    }

    ///
    /// The response half reaches `write_applied` first, so the resume takes the
    /// materialized-continuation branch; that branch continued straight to
    /// commit and published a half-applied cycle.
    #[test]
    fn binary_owned_resume_replays_the_tracked_work_half_of_a_write_applied_capture() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\n",
            "session: test\n",
            "agent_doc_format: append\n",
            "agent_doc_write: merge\n",
            "---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#fix1] original next action\n",
            "- [ ] [#done1] completed by the retained closeout\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:review -->\n",
            "<!-- /agent:review -->\n\n",
            "## User\n\n",
            "Hello\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        let response = "Response whose tracked-work half never applied.";
        let plan = agent_doc_write_command_io::CapturedCloseoutMutationPlan {
            pending_add: vec!["[#new1] follow-up from the dropped half".to_string()],
            pending_gate: vec!["fix1".to_string()],
            pending_done: vec!["done1".to_string()],
            ..Default::default()
        };
        let plan_json = serde_json::to_string(&plan).unwrap();
        agent_doc_capture_io::capture_response_with_current_content_and_intent_and_plan(
            &doc,
            response,
            content,
            Some(response),
            Some(&plan_json),
        )
        .unwrap();
        // `#mutprovenancepreresponse`: the intent is recorded before the
        // response write, which is what proves the divergence belongs to this
        // closeout rather than to a fresh operator edit.
        agent_doc_cycle_state_io::record_requested_tracked_work(
            &doc,
            &["done1".to_string()],
            &["new1".to_string()],
        )
        .unwrap();

        // Only the response half materialized: `#fix1` is still an open backlog
        // item and `#new1` does not exist anywhere in the document.
        let response_only = concat!(
            "---\n",
            "session: test\n",
            "agent_doc_format: append\n",
            "agent_doc_write: merge\n",
            "---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#fix1] original next action\n",
            "- [ ] [#done1] completed by the retained closeout\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:review -->\n",
            "<!-- /agent:review -->\n\n",
            "## User\n\n",
            "Hello\n\n",
            "## Assistant\n\n",
            "Response whose tracked-work half never applied.\n",
        );
        std::fs::write(&doc, response_only).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "test_response_cell_write_applied",
            Some(response_only),
            Some(response_only),
        )
        .unwrap();
        agent_doc_repair_io::pending::clear_pending(&doc).unwrap();

        let key = agent_doc_repair_command_io::captured_finalize_resume_key(&doc)
            .unwrap()
            .expect("write-applied capture should expose a durable resume key");
        let outcome = agent_doc_repair_command_io::resume_captured_finalize(&doc, &key);
        assert!(
            matches!(
                outcome,
                agent_doc_repair_command_io::CapturedFinalizeResumeOutcome::Committed { .. }
            ),
            "{outcome:?}"
        );

        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result.matches(response).count(), 1);
        assert!(
            result.contains("[#new1]"),
            "the captured --backlog-add must not be dropped by the resume: {result}"
        );
        assert!(
            !result.contains("- [ ] [#fix1]"),
            "the captured --backlog-gate must not be dropped by the resume: {result}"
        );
        assert!(
            !result.contains("- [ ] [#done1]") && !result.contains("- [x] [#done1]"),
            "the captured --done must archive in the replay mutation, not leave completed residue: {result}"
        );
        assert!(
            result.contains("<!-- agent:done -->")
                && result.contains("[#done1] completed by the retained closeout"),
            "the continuation's one terminal commit must include the completed-item archive: {result}"
        );
    }

    #[test]
    fn session_check_reports_captured_mutation_plan_without_replaying_it() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\n",
            "session: test\n",
            "agent_doc_format: append\n",
            "agent_doc_write: merge\n",
            "---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#fix1] original next action\n",
            "<!-- /agent:backlog -->\n\n",
            "## User\n\n",
            "Hello\n",
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        let plan = agent_doc_write_command_io::CapturedCloseoutMutationPlan {
            pending_edit: vec!["fix1=narrowed recovery action".to_string()],
            ..Default::default()
        };
        let plan_json = serde_json::to_string(&plan).unwrap();
        agent_doc_capture_io::capture_response_with_current_content_and_intent_and_plan(
            &doc,
            "Recovered response with mutation intent.",
            content,
            Some("Recovered response with mutation intent."),
            Some(&plan_json),
        )
        .unwrap();

        let status = agent_doc_session_check_io::inspect_read_only(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .expect("status-only inspection");
        let agent_doc_session_check_io::SessionCheckStatus::Interrupted(message) = status else {
            panic!("captured write must remain interrupted, got {status:?}");
        };
        assert!(
            message.contains("response was captured but no write/commit followed"),
            "unexpected status-only diagnostic: {message}"
        );

        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result, content);
        assert!(!result.contains("Recovered response with mutation intent."));
        assert!(!result.contains("[#fix1] narrowed recovery action"));
        assert!(result.contains("[#fix1] original next action"));
        assert!(matches!(
            agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
                .unwrap()
                .expect("cycle state")
                .phase,
            agent_doc_turn::CyclePhase::ResponseCaptured
        ));
    }

    #[test]
    fn recover_already_applied_template_canonicalizes_prompt_prefixes() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let snapshot = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Prior question?\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        let response =
            "<!-- patch:exchange -->\n### Re: topic — gpt-5\n\nBody\n<!-- /patch:exchange -->";
        let current = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Prior question?\n",
            "Why was this missed?\n",
            "### Re: topic — gpt-5\n\n",
            "Body\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_repair_io::pending::save_pending(&doc, response).unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::AlreadyApplied);

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(
            repaired.contains("❯ Why was this missed?"),
            "repair should restore the missing prompt prefix:\n{repaired}"
        );
        assert!(
            !repaired.contains("\nWhy was this missed?\n"),
            "bare prompt target should not remain after repair:\n{repaired}"
        );

        let saved_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            saved_snapshot, repaired,
            "snapshot should advance to the canonicalized repaired document"
        );
    }

    #[test]
    fn recover_already_applied_template_keeps_response_body_unprefixed() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let snapshot = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Do the repair.\n",
            "### Re: repair — gpt-5\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: repair — gpt-5\n\n",
            "First response paragraph.\n\n",
            "Second response paragraph.\n",
            "- Proof line.\n",
            "<!-- /patch:exchange -->"
        );
        let current = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Do the repair.\n",
            "### Re: repair — gpt-5\n\n",
            "First response paragraph.\n\n",
            "Second response paragraph.\n",
            "- Proof line.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_repair_io::pending::save_pending(&doc, response).unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::AlreadyApplied);

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(repaired.contains("\nFirst response paragraph.\n"));
        assert!(repaired.contains("\nSecond response paragraph.\n- Proof line.\n"));
        assert!(
            !repaired.contains("❯ First response paragraph.")
                && !repaired.contains("❯ Second response paragraph.")
                && !repaired.contains("❯ - Proof line."),
            "already-applied response body lines must not be prompt-prefixed:\n{repaired}"
        );

        let saved_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(saved_snapshot, repaired);
        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("repair_response_body_prompt_prefix_stripped"));
    }

    #[test]
    fn repair_without_pending_strips_response_body_prompt_prefixes() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let snapshot = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Do the repair.\n",
            "### Re: repair — gpt-5\n\n",
            "Response intro.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        let current = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Do the repair.\n",
            "### Re: repair — gpt-5\n\n",
            "Response intro.\n\n",
            "Verification passed:\n",
            "❯ - `make check`\n",
            "❯ - `agent-doc write --commit`\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::TemplateNormalized);

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(repaired.contains("\nVerification passed:\n"));
        assert!(repaired.contains("\n- `make check`\n- `agent-doc write --commit`\n"));
        assert!(
            !repaired.contains("❯ - `make check`")
                && !repaired.contains("❯ - `agent-doc write --commit`"),
            "no-pending response tails must not remain prompt-prefixed:\n{repaired}"
        );

        let saved_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(saved_snapshot, repaired);
        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("repair_response_body_prompt_prefix_stripped"));
    }

    #[test]
    fn repair_without_pending_canonicalizes_bare_prompt_before_existing_response() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let snapshot = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        let current = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Done.\n",
            "Why was this missed?\n",
            "### Re: topic — gpt-5\n\n",
            "Body\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::TemplateNormalized);

        let repaired = std::fs::read_to_string(&doc).unwrap();
        assert!(
            repaired.contains("❯ Why was this missed?"),
            "repair should restore the missing prompt prefix even without pending replay:\n{repaired}"
        );
        assert!(
            !repaired.contains("\nWhy was this missed?\n"),
            "bare prompt target should not remain after repair:\n{repaired}"
        );

        let saved_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(
            saved_snapshot, repaired,
            "snapshot should advance to the canonicalized repaired document"
        );
    }

    #[test]
    fn recover_fails_closed_on_capture_hash_mismatch() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "---\nsession: test\n---\n\n## User\n\nHello\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_repair_io::pending::save_pending(&doc, "Recovered from capture.").unwrap();
        std::fs::write(&doc, "---\nsession: test\n---\n\n## User\n\nHello again\n").unwrap();

        let err = run(&doc).unwrap_err();
        assert!(
            err.to_string().contains("baseline no longer matches"),
            "unexpected error: {err}"
        );
    }

    // A wedged WRITE-APPLIED capture whose response vanished while the operator
    // added later steering must adopt that authoritative monotonic cut and replay
    // exactly once. Retiring it would preserve only a forensic copy while losing
    // the response from the commit surface.
    #[test]
    fn rebases_and_replays_write_applied_capture_over_monotonic_steering() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let v1 = concat!(
            "---\nagent_doc_format: template\nsession: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: prior — opus-4-8\n\n",
            "Prior answer.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Queue\n\n",
            "<!-- agent:queue -->\n",
            "- do something new\n",
            "<!-- /agent:queue -->\n",
        );
        std::fs::write(&doc, v1).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, v1, agent_doc_ops_log_io::log_op)
            .unwrap();
        init_git_repo(dir.path(), &doc);

        // A response that was captured + write-applied but never landed
        // contiguously in the document (the CRDT-intermix / concurrent-edit
        // class). It is absent from both v1 and the drifted v2.
        let lost_response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: do something new — opus-4-8\n\n",
            "The new answer that got lost.\n",
            "<!-- /patch:exchange -->",
        );
        let captured = agent_doc_capture_io::capture_response(&doc, lost_response).unwrap();
        agent_doc_capture_io::mark_write_applied(&doc).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(&doc, "write_applied", Some(v1), Some(v1))
            .unwrap();

        // Concurrent user edit drifts the live file off the captured baseline.
        let v2 = v1.replace(
            "- do something new\n",
            "- do something new\n- another unrelated edit\n",
        );
        std::fs::write(&doc, &v2).unwrap();

        let recovered = repair(&doc).unwrap();
        assert_eq!(
            recovered,
            RepairOutcome::ReplayedResponse,
            "monotonic authoritative drift must replay the retained response"
        );

        // The operator's later steering and the retained response both survive.
        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            result.contains("- another unrelated edit"),
            "authoritative steering must survive replay:\n{result}"
        );
        assert!(
            result.contains("The new answer that got lost"),
            "retained response must be replayed:\n{result}"
        );
        assert_eq!(result.matches("The new answer that got lost").count(), 1);

        // State projections follow the replayed cut and the capture remains durable.
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(snap, result, "snapshot must follow the replayed document");
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        let capture = agent_doc_capture_io::load_by_id(&doc, &captured.capture_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            capture.state,
            agent_doc_workflow::capture::CaptureState::Committed
        );
        assert_eq!(
            capture.response_body, lost_response,
            "captured body must be preserved for forensics"
        );

        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("capture_replay_baseline_rebased_authoritative_current"),
            "replay must record the authoritative baseline adoption:\n{log}"
        );
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("repair commits the replayed cut");
        assert_eq!(head, result);
    }

    // Target-scoped rebase (fpe.md 2026-12-19, `cycle-1797712206588`): a
    // plain reply was captured, then before captured-finalize ran the operator
    // deleted a done tree and added a row, agent-doc rebuilt loose-ends, and a
    // subagent hand-back was appended to the exchange tail. None of that
    // touches what the reply writes, but the deletions broke the
    // whole-document monotonic proof, so every resume failed with "captured
    // response baseline no longer matches" and named a manual
    // `reregister-editor`. Recovery must rebase, replay once, and commit.
    #[test]
    fn captured_reply_rebases_over_drift_outside_its_written_components() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let v1 = concat!(
            "---\nagent_doc_format: template\nsession: test\n---\n\n",
            "## Loose ends <!-- agent:loose-ends -->\n",
            "- **Running** (1)\n",
            "  - #audit-stale `[#audit-stale]`\n",
            "<!-- /agent:loose-ends -->\n\n",
            "## prs <!-- agent:run id=\"prs\" -->\n",
            "- ### ~~done tree~~\n",
            "  - **Guidance:** Safe to delete this tree.\n",
            "- md links are malformed.\n",
            "<!-- /agent:run -->\n\n",
            "## main <!-- agent:run id=\"main\" -->\n",
            "- Implement HAVN-1805.\n",
            "<!-- /agent:run -->\n\n",
            "## Exchange <!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Prior answer.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, v1).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, v1, agent_doc_ops_log_io::log_op)
            .unwrap();
        init_git_repo(dir.path(), &doc);

        let reply = "I can help with the malformed Markdown links in the ADR.";
        let captured = agent_doc_capture_io::capture_response(&doc, reply).unwrap();
        assert_eq!(
            captured.state,
            agent_doc_workflow::capture::CaptureState::Captured
        );

        let v2 = v1
            .replace(
                "- ### ~~done tree~~\n  - **Guidance:** Safe to delete this tree.\n",
                "",
            )
            .replace("- **Running** (1)\n  - #audit-stale `[#audit-stale]`\n", "")
            .replace(
                "- Implement HAVN-1805.\n",
                "- Implement HAVN-1805.\n- Implement HAVN-2078 in a stacked PR.\n",
            )
            .replace(
                "<!-- agent:boundary:abc123 -->",
                "### Re: Subagent completed — agent-doc\n\nHand-back.\n<!-- agent:boundary:abc123 -->",
            );
        std::fs::write(&doc, &v2).unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::ReplayedResponse);

        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(
            result.matches(reply).count(),
            1,
            "reply lands once:\n{result}"
        );
        for kept in [
            "- Implement HAVN-2078 in a stacked PR.",
            "### Re: Subagent completed — agent-doc",
            "- md links are malformed.",
        ] {
            assert!(
                result.contains(kept),
                "drift must survive replay ({kept}):\n{result}"
            );
        }
        for removed in ["~~done tree~~", "#audit-stale"] {
            assert!(
                !result.contains(removed),
                "a deletion made after capture must stay deleted ({removed}):\n{result}"
            );
        }
        assert!(
            result.find("Hand-back.").unwrap() < result.find(reply).unwrap(),
            "the reply appends after the hand-back already in the exchange:\n{result}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("capture_replay_baseline_rebased_authoritative_current")
                && log.contains("proof=target_scoped"),
            "replay must record the target-scoped baseline adoption:\n{log}"
        );
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .expect("repair commits the replayed cut");
        assert_eq!(head, result);
    }

    // The target-scoped proof still fails closed when the drift edits the
    // component the reply writes.
    #[test]
    fn captured_reply_drift_inside_its_written_component_still_fails_closed() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let v1 = concat!(
            "---\nagent_doc_format: template\nsession: test\n---\n\n",
            "## prs <!-- agent:run id=\"prs\" -->\n",
            "- ### ~~done tree~~\n",
            "<!-- /agent:run -->\n\n",
            "## Exchange <!-- agent:exchange patch=append -->\n",
            "### Re: prior — gpt-5\n\n",
            "Prior answer.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, v1).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, v1, agent_doc_ops_log_io::log_op)
            .unwrap();
        agent_doc_capture_io::capture_response(&doc, "A plain reply.").unwrap();

        let v2 = v1
            .replace("- ### ~~done tree~~\n", "")
            .replace("Prior answer.", "Prior answer, edited.");
        std::fs::write(&doc, &v2).unwrap();

        let err = run(&doc).unwrap_err();
        assert!(
            err.to_string().contains("baseline no longer matches"),
            "an edit inside the written exchange must keep failing closed: {err}"
        );
    }

    // A `Captured`-only orphan (write never attempted) must STAY on the
    // conservative fail-closed path even when the baseline drifts unless a
    // superseding visible exchange turn proves the captured response is stale.
    #[test]
    fn captured_only_orphan_on_drift_still_fails_closed() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let v1 = "---\nagent_doc_format: template\nsession: test\n---\n\n<!-- agent:exchange patch=append -->\n### Re: prior — opus-4-8\n\nPrior.\n<!-- agent:boundary:abc -->\n<!-- /agent:exchange -->\n";
        std::fs::write(&doc, v1).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, v1, agent_doc_ops_log_io::log_op)
            .unwrap();

        let lost =
            "<!-- patch:exchange -->\n### Re: new — opus-4-8\n\nLost.\n<!-- /patch:exchange -->";
        agent_doc_capture_io::capture_response(&doc, lost).unwrap();
        // NOTE: no mark_write_applied — capture stays `Captured`.

        let v2 = v1.replace("Prior.", "Prior, edited.");
        std::fs::write(&doc, &v2).unwrap();

        let err = run(&doc).unwrap_err();
        assert!(
            err.to_string().contains("baseline no longer matches"),
            "captured-only orphan must keep failing closed without superseding evidence: {err}"
        );
    }

    // `#stale-capture-captured-only-drift`: supersession proof, not baseline
    // drift, is the safety condition for a `Captured`-only orphan. This covers
    // the already-answered live-exchange wedge where replay would duplicate a
    // stale response even though the capture baseline still matches.
    #[test]
    fn retires_superseded_captured_only_orphan_without_baseline_drift() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let live = "---\nagent_doc_format: template\nsession: test\n---\n\n<!-- agent:exchange patch=append -->\n### Re: prior — opus-4-8\n\nPrior.\n### Re: new — opus-4-8\n\nThe real landed answer.\n<!-- agent:boundary:def -->\n<!-- /agent:exchange -->\n";
        std::fs::write(&doc, live).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            live,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let stale_duplicate = "<!-- patch:exchange -->\n### Re: new — opus-4-8\n\nLost duplicate.\n<!-- /patch:exchange -->";
        let capture = agent_doc_capture_io::capture_response(&doc, stale_duplicate).unwrap();
        assert_eq!(
            capture.state,
            agent_doc_workflow::capture::CaptureState::Captured
        );
        assert!(
            !agent_doc_capture_io::replay_baseline_drifted_with_current_content(
                &doc, &capture, live
            )
            .unwrap(),
            "fixture should prove supersession without relying on baseline drift"
        );

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::StaleCaptureRetired);
        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result, live, "current document must be preserved verbatim");
        assert!(
            !result.contains("Lost duplicate."),
            "stale captured body must not be replayed:\n{result}"
        );
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        let capture = agent_doc_capture_io::load_by_id(&doc, &capture.capture_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            capture.state,
            agent_doc_workflow::capture::CaptureState::Discarded
        );
        let state = agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
            .unwrap()
            .expect("cycle state should remain as terminal recovery proof");
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Abandoned);
        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("closeout_recovery_mutation")
                && log.contains("retire_superseded_captured_only_orphan"),
            "superseded captured orphan retirement must go through the shared recovery mutation primitive:\n{log}"
        );
    }

    // `#stale-capture-captured-only-drift`: a `Captured`-only orphan whose
    // baseline drifted IS retired (non-destructively) once there is positive
    // superseding-turn evidence — the captured response's `### Re:` heading is
    // already answered in the live exchange, so the never-written body is a stale
    // duplicate, not the only answer.
    #[test]
    fn retires_superseded_captured_only_orphan_on_drift() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        // State when the orphan was captured: the prompt is NOT yet answered.
        let v1 = "---\nagent_doc_format: template\nsession: test\n---\n\n<!-- agent:exchange patch=append -->\n### Re: prior — opus-4-8\n\nPrior.\n<!-- agent:boundary:abc -->\n<!-- /agent:exchange -->\n";
        std::fs::write(&doc, v1).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, v1, agent_doc_ops_log_io::log_op)
            .unwrap();

        // Capture a response (never written) answering `### Re: new`.
        let lost = "<!-- patch:exchange -->\n### Re: new — opus-4-8\n\nLost duplicate.\n<!-- /patch:exchange -->";
        let capture = agent_doc_capture_io::capture_response(&doc, lost).unwrap();
        assert_eq!(
            capture.state,
            agent_doc_workflow::capture::CaptureState::Captured
        );

        // A superseding turn answered the SAME prompt with a DIFFERENT body and
        // drifted the live document off the capture's recorded baseline.
        let v2 = "---\nagent_doc_format: template\nsession: test\n---\n\n<!-- agent:exchange patch=append -->\n### Re: prior — opus-4-8\n\nPrior.\n### Re: new — opus-4-8\n\nThe real landed answer.\n<!-- agent:boundary:def -->\n<!-- /agent:exchange -->\n";
        std::fs::write(&doc, v2).unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(
            recovered,
            RepairOutcome::StaleCaptureRetired,
            "a Captured-only orphan whose heading is already answered + drifted must be retired"
        );
        // Current document preserved verbatim; the stale body is not replayed.
        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result, v2, "current document must be preserved verbatim");
        assert!(
            !result.contains("Lost duplicate."),
            "stale captured body must not be replayed:\n{result}"
        );
        // Orphan retired (Discarded); body preserved in the state ledger for forensics.
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        let capture = agent_doc_capture_io::load_by_id(&doc, &capture.capture_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            capture.state,
            agent_doc_workflow::capture::CaptureState::Discarded
        );
        assert_eq!(
            capture.response_body, lost,
            "captured body must be preserved for forensics"
        );
        let state = agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
            .unwrap()
            .expect("cycle state should remain as terminal recovery proof");
        assert_eq!(
            state.phase,
            agent_doc_turn::CyclePhase::Abandoned,
            "retiring a stale captured-only orphan must terminalize the old cycle"
        );
        assert!(
            state
                .last_event
                .contains("repair_retire_superseded_captured_only_orphan"),
            "abandoned cycle should explain why replay was dropped: {}",
            state.last_event
        );
        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("closeout_recovery_mutation")
                && log.contains("retire_superseded_captured_only_orphan"),
            "superseded captured orphan retirement must go through the shared recovery mutation primitive:\n{log}"
        );
    }

    #[test]
    fn recover_respects_manual_removal_of_escaped_exchange_tail() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let malformed = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "- [ ] keep\n",
            "<!-- /agent:pending -->\n\n",
            "[//]: # (leave this note outside exchange)\n\n",
            "## Assistant\n\n",
            "Escaped answer.\n"
        );
        std::fs::write(&doc, malformed).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            malformed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_repair_io::pending::save_pending(&doc, "Escaped answer.").unwrap();
        let captured = agent_doc_capture_io::load_active(&doc).unwrap().unwrap();

        let repaired = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "- [ ] keep\n",
            "<!-- /agent:pending -->\n\n",
            "[//]: # (leave this note outside exchange)\n"
        );
        std::fs::write(&doc, repaired).unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(
            recovered,
            RepairOutcome::ManualTailRemovalRespected,
            "manual deletion of the escaped tail should be treated as a repair"
        );

        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result, repaired);
        assert!(
            !result.contains("## Assistant"),
            "stale assistant tail must not be re-added:\n{result}"
        );

        assert!(
            agent_doc_repair_io::load_active_pending_response(&doc)
                .unwrap()
                .is_none(),
            "pending response intent should be cleared"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert_eq!(
            state.last_event,
            "repair_respect_manual_exchange_tail_removal"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(snap, repaired, "snapshot should follow the user repair");

        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        let capture = agent_doc_capture_io::load_by_id(&doc, &captured.capture_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            capture.state,
            agent_doc_workflow::capture::CaptureState::Discarded
        );
    }

    #[test]
    fn recover_dedup_with_blank_lines_and_boundary() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        // Response has template patch with content lines
        let response = "<!-- patch:exchange -->\n### Re: topic — opus-4-6\n\n**Details:**\n- Item one\n<!-- /patch:exchange -->";
        // Document has the content with blank lines and (HEAD) boundary suffix
        let content = "---\nsession: test\n---\n\n<!-- agent:exchange -->\n### Re: topic — opus-4-6 (HEAD)\n\n**Details:**\n- Item one\n<!-- /agent:exchange -->\n";
        std::fs::write(&doc, content).unwrap();

        agent_doc_repair_io::pending::save_pending(&doc, response).unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(
            recovered,
            RepairOutcome::AlreadyApplied,
            "should detect content as already applied despite (HEAD) suffix and blank lines"
        );

        let result = std::fs::read_to_string(&doc).unwrap();
        assert_eq!(result, content);
    }

    #[test]
    fn recover_repairs_stale_preflight_started_cycle_when_hashes_match() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "---\nsession: test\n---\n\nbody\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        age_cycle_state(&doc, STALE_EMPTY_PREFLIGHT_TTL_SECS + 1);
        record_fixture_turn_end(&doc);

        let repaired = run(&doc).unwrap();
        assert_eq!(
            repaired,
            RepairOutcome::StalePreflightLockRepaired,
            "stale preflight lock should be repaired"
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert_eq!(state.last_event, "repair_preflight_stale_lock");
    }

    #[test]
    fn recover_protects_fresh_preflight_started_cycle_when_hashes_match() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "---\nsession: test\n---\n\nbody\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        assert_eq!(run(&doc).unwrap(), RepairOutcome::Noop);
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
        assert_eq!(state.last_event, "preflight_started");
    }

    #[test]
    fn recover_stale_preflight_cycle_strips_response_body_prompt_prefixes() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Do the repair.\n",
            "### Re: repair — gpt-5\n\n",
            "Verification passed:\n",
            "❯ - `make check`\n",
            "❯ - `agent-doc write --commit`\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();
        age_cycle_state(&doc, STALE_EMPTY_PREFLIGHT_TTL_SECS + 1);
        record_fixture_turn_end(&doc);

        let repaired = run(&doc).unwrap();
        assert_eq!(repaired, RepairOutcome::TemplateNormalized);

        let doc_after = std::fs::read_to_string(&doc).unwrap();
        assert!(doc_after.contains("\n- `make check`\n- `agent-doc write --commit`\n"));
        assert!(
            !doc_after.contains("❯ - `make check`")
                && !doc_after.contains("❯ - `agent-doc write --commit`"),
            "stale-preflight repair must canonicalize response-owned proof lines:\n{doc_after}"
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        let log = std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("repair_preflight_stale_lock"));
        assert!(log.contains("repair_response_body_prompt_prefix_stripped"));
    }

    #[test]
    fn recover_repairs_stale_empty_preflight_started_cycle_with_frontmatter_only_drift() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("test.md");
        let base = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n",
            "done\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(root, &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();

        let live = base.replace(
            "agent_doc_session: test",
            "agent_doc_session: test\nagent: codex",
        );
        std::fs::write(&doc, &live).unwrap();
        age_cycle_state(&doc, STALE_EMPTY_PREFLIGHT_TTL_SECS + 1);
        record_fixture_turn_end(&doc);

        let repaired = run(&doc).unwrap();
        assert_eq!(repaired, RepairOutcome::StalePreflightLockRepaired);

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert_eq!(state.last_event, "repair_preflight_stale_empty_cycle");
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(base)
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), live);
    }

    #[test]
    fn recover_abandons_stale_empty_preflight_started_cycle_with_prompt_drift() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("test.md");
        let base = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n",
            "done\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(root, &doc);
        let state =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();

        let live = base.replace(
            "<!-- agent:boundary:abc123 -->\n",
            "do [#root-empty-preflight]. spec-test-build-install-commit-push\n<!-- agent:boundary:abc123 -->\n",
        );
        std::fs::write(&doc, &live).unwrap();
        age_cycle_state(&doc, STALE_EMPTY_PREFLIGHT_TTL_SECS + 1);
        record_fixture_turn_end(&doc);

        let outcome = run(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::StalePreflightCycleAbandoned);

        let after = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(after.phase, agent_doc_turn::CyclePhase::Abandoned);
        assert_eq!(after.cycle_id, state.cycle_id);
        assert_eq!(
            after.last_event,
            "repair_preflight_stale_prompt_cycle_abandoned"
        );
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(base)
        );
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), live);

        let log = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("repair_preflight_stale_prompt_cycle_abandoned file="),
            "abandon event should be logged for diagnostics:\n{log}"
        );
    }

    #[test]
    fn stale_prompt_abandonment_restores_head_after_transient_baseline_advance() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("test.md");
        let base = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n",
            "done\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(root, &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();

        let live = base.replace(
            "<!-- agent:boundary:abc123 -->\n",
            "do [#typed-while-open] preserve this prompt\n<!-- agent:boundary:abc123 -->\n",
        );
        std::fs::write(&doc, &live).unwrap();
        // Reproduce queue maintenance checkpointing its open-cycle projection
        // before the response commit refuses.
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            &live,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        age_cycle_state(&doc, STALE_EMPTY_PREFLIGHT_TTL_SECS + 1);
        record_fixture_turn_end(&doc);

        let outcome = run(&doc).unwrap();
        assert!(matches!(
            outcome,
            RepairOutcome::StalePreflightCycleAbandoned | RepairOutcome::StalePreflightLockRepaired
        ));
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), live);
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(base),
            "empty-preflight close must not retain an uncommitted queue-maintenance baseline"
        );
        let log = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(log.contains("empty_preflight_baseline_restored_to_head"));
    }

    #[test]
    fn stale_preflight_abandonment_stops_original_partial_checkpoint_writer() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("test.md");
        let base = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n",
            "done\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(root, &doc);
        let state =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();

        let mut writer =
            agent_doc_capture_io::PartialCheckpointWriter::with_interval(&doc, Duration::ZERO);
        assert!(writer.maybe_checkpoint("first partial").unwrap().is_some());

        let live = base.replace(
            "<!-- agent:boundary:abc123 -->\n",
            "do [#staleckpt]. spec-test-build-install-commit-push\n<!-- agent:boundary:abc123 -->\n",
        );
        std::fs::write(&doc, &live).unwrap();
        age_cycle_state(&doc, STALE_EMPTY_PREFLIGHT_TTL_SECS + 1);
        record_fixture_turn_end(&doc);

        let outcome = run(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::StalePreflightCycleAbandoned);

        let after = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(after.phase, agent_doc_turn::CyclePhase::Abandoned);
        assert_eq!(after.cycle_id, state.cycle_id);
        assert!(writer.maybe_checkpoint("second partial").unwrap().is_none());

        let loaded = agent_doc_capture_io::latest_partial_checkpoint(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.response_body, "first partial");
        assert_eq!(loaded.checkpoint_count, 1);

        let log = std::fs::read_to_string(root.join(".agent-doc/logs/ops.log")).unwrap();
        assert!(
            log.contains("repair_preflight_stale_prompt_cycle_abandoned file="),
            "repair abandonment should be logged:\n{log}"
        );
        assert!(
            log.contains("partial_response_checkpoint_stopped"),
            "stale checkpoint writer should stop after repair abandonment:\n{log}"
        );
        assert!(
            log.contains("reason=cycle_closed"),
            "abandoned same-cycle checkpoint stop should be classified as a closed cycle:\n{log}"
        );
    }

    #[test]
    fn recover_fails_closed_on_recent_empty_preflight_started_cycle_with_prompt_drift() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let base = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n",
            "done\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();

        let live = base.replace(
            "<!-- agent:boundary:abc123 -->\n",
            "do [#staleflt]. spec-test-build-install-commit-push\n<!-- agent:boundary:abc123 -->\n",
        );
        std::fs::write(&doc, &live).unwrap();

        let err = run(&doc).unwrap_err();
        let message = err.to_string();
        assert!(message.contains(EMPTY_PREFLIGHT_STARTED_NO_CAPTURE_ERROR));
        assert!(message.contains("prompt_target: do [#staleflt]"));
        assert!(message.contains("no response exists to replay"));

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
        assert_eq!(state.last_event, "preflight_started");
    }

    #[test]
    fn recover_does_not_treat_orchestration_handoff_marker_as_missing_response() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let base = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();

        let live = base.replace(
            "❯ Please reply\n",
            "❯ Please reply\n\nSynchronous orchestra:\n",
        );
        std::fs::write(&doc, &live).unwrap();

        let repaired = run(&doc).unwrap();
        assert_eq!(repaired, RepairOutcome::Noop);

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
    }

    #[test]
    fn recover_repairs_preflight_started_cycle_when_committed_patchback_is_visible() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(root, &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        let updated = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "### Re: topic — gpt-5\n",
            "Recovered body.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, updated).unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["add", "test.md"])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["commit", "-m", "manual patchback", "--no-verify"])
            .status()
            .unwrap();

        let repaired = run(&doc).unwrap();
        assert_eq!(repaired, RepairOutcome::StalePreflightLockRepaired);

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert_eq!(state.last_event, "capture_committed");
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(updated)
        );
    }

    #[test]
    fn recover_repairs_stale_preflight_cycle_despite_queue_only_churn() {
        // #adoc-queue-ipc-buffer-divergence root cause #4: a committed cycle
        // whose only working-tree drift since preflight start is queue-component
        // churn (auto strip + queue_active toggle from queue maintenance) must
        // still recover via the normalized replay-hash match instead of staying
        // wedged in PreflightStarted (the recurring stuck_captured_cycle symptom).
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("test.md");
        let base = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\nqueue_active: true\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n",
            "done\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue auto -->\n",
            "preset #spec-test\n- do [#qchurn]\n",
            "<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(root, &doc);
        let state =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();
        age_cycle_state(&doc, STALE_EMPTY_PREFLIGHT_TTL_SECS + 1);
        record_fixture_turn_end(&doc);

        // Only the queue churned (halt: auto stripped + queue_active cleared +
        // body drained). The exchange/response is byte-identical. Commit it so
        // HEAD matches the working tree (the committed steady state).
        let churned = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\nqueue_active: false\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n",
            "done\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "<!-- /agent:queue -->\n"
        );
        std::fs::write(&doc, churned).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            churned,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["add", "test.md"])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["commit", "-m", "queue churn", "--no-verify"])
            .status()
            .unwrap();

        let repaired = run(&doc).unwrap();
        assert_eq!(
            repaired,
            RepairOutcome::StalePreflightLockRepaired,
            "queue-only churn must not block stale-lock recovery"
        );

        let after = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(after.phase, agent_doc_turn::CyclePhase::Committed);
        assert_eq!(after.cycle_id, state.cycle_id);
    }

    #[test]
    fn recover_closes_write_applied_cycle_when_head_already_has_exchange_patchback() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(root, &doc);

        let updated = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "### Re: topic — gpt-5\n",
            "Recovered body.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, updated).unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["add", "test.md"])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["commit", "-m", "manual patchback", "--no-verify"])
            .status()
            .unwrap();

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(updated)).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_template",
            Some(content),
            Some(updated),
        )
        .unwrap();

        let repaired = run(&doc).unwrap();
        assert_eq!(repaired, RepairOutcome::CommitBoundaryRecovered);

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert_eq!(state.last_event, "capture_committed");
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(updated)
        );
    }

    #[test]
    fn repair_already_present_response_closes_as_committed_when_head_matches() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("test.md");
        let base = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(root, &doc);

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: topic — gpt-5\n",
            "Recovered body.\n",
            "<!-- /patch:exchange -->",
        );
        agent_doc_capture_io::capture_response(&doc, response).unwrap();

        let updated = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "### Re: topic — gpt-5\n",
            "Recovered body.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, updated).unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["add", "test.md"])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["commit", "-m", "manual patchback", "--no-verify"])
            .status()
            .unwrap();

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let repaired = run(&doc).unwrap();
        assert_eq!(repaired, RepairOutcome::AlreadyApplied);

        let state = agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
            .unwrap()
            .expect("repair should keep terminal cycle proof");
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert_eq!(state.last_event, "commit_already_current");
        assert_eq!(
            agent_doc_snapshot_io::load_document_baseline(&doc)
                .unwrap()
                .as_deref(),
            Some(updated)
        );
    }

    #[test]
    fn recover_fails_closed_on_ambiguous_preflight_started_patchback_without_artifact() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(content), Some(content)).unwrap();

        let updated = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "### Re: topic — gpt-5\n",
            "Recovered body.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, updated).unwrap();

        let err = run(&doc).unwrap_err();
        let message = err.to_string();
        assert!(message.contains(AMBIGUOUS_PREFLIGHT_STARTED_PATCHBACK_ERROR));
        assert!(message.contains("### Re: topic — gpt-5"));
    }

    #[test]
    fn recover_ignores_committed_capture_without_pending() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "---\nsession: test\n---\n\nbody\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_capture_io::capture_response(&doc, "Recovered answer.").unwrap();
        agent_doc_capture_io::mark_committed(&doc).unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(
            recovered,
            RepairOutcome::Noop,
            "committed captures should not trigger replay/dedup on later preflights"
        );
    }

    #[test]
    fn recover_restores_committed_head_when_authority_replays_capture_baseline() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let baseline = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "<!-- agent:boundary:baseline -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: reply — gpt-5\n\n",
            "Committed response.\n",
            "<!-- /patch:exchange -->\n"
        );
        agent_doc_cycle_state_io::start_preflight(&doc, Some(baseline), Some(baseline)).unwrap();
        let capture = agent_doc_capture_io::capture_response(&doc, response).unwrap();
        assert_eq!(capture.baseline_content.as_deref(), Some(baseline));
        agent_doc_capture_io::mark_committed(&doc).unwrap();
        let committed = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "### Re: reply — gpt-5\n\n",
            "Committed response.\n",
            "<!-- agent:boundary:committed -->\n",
            "<!-- /agent:exchange -->\n"
        );
        assert!(
            agent_doc_turn::response_replay::response_materialized_in_content(response, committed)
        );
        std::fs::write(&doc, committed).unwrap();
        ProcessCommand::new("git")
            .current_dir(dir.path())
            .args(["add", "test.md"])
            .output()
            .unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "test_committed_response",
            Some(committed),
            Some(committed),
        )
        .unwrap();
        ProcessCommand::new("git")
            .current_dir(dir.path())
            .args(["commit", "-m", "committed response"])
            .output()
            .unwrap();
        let persisted_capture = agent_doc_capture_io::latest_committed(&doc)
            .unwrap()
            .expect("committed capture should remain available");
        assert_eq!(
            persisted_capture.baseline_content.as_deref(),
            Some(baseline)
        );
        assert!(
            agent_doc_turn::response_replay::response_materialized_in_content(
                &persisted_capture.response_body,
                &agent_doc_git_io::revision::show_head(&doc)
                    .unwrap()
                    .unwrap(),
            )
        );

        // Model the late IDE/CRDT baseline projection that previously made
        // preflight repair delete the committed response and commit the rollback.
        std::fs::write(&doc, baseline).unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::Noop);
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), committed);
        assert_eq!(
            agent_doc_git_io::revision::show_head(&doc)
                .unwrap()
                .unwrap(),
            committed
        );
        assert_eq!(
            committed.matches("<!-- agent:boundary:").count(),
            1,
            "the committed response projection must retain one terminal boundary"
        );
    }

    #[test]
    fn committed_capture_is_not_replayed_after_operator_edits_inside_its_response() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let baseline = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please handle the backlog demo\n",
            "<!-- agent:boundary:baseline -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, baseline).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: backlog demo — gpt-5\n\n",
            "**Done.** Added the first backlog item.\n\n",
            "> **Queue prompt:** Add the review transition\n\n",
            "Added the review transition.\n",
            "<!-- /patch:exchange -->\n"
        );
        agent_doc_cycle_state_io::start_preflight(&doc, Some(baseline), Some(baseline)).unwrap();
        agent_doc_capture_io::capture_response(&doc, response).unwrap();
        agent_doc_capture_io::mark_committed(&doc).unwrap();
        let committed = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please handle the backlog demo\n",
            "### Re: backlog demo — gpt-5\n\n",
            "**Done.** Added the first backlog item.\n\n",
            "> **Queue prompt:** Add the review transition\n\n",
            "Added the review transition.\n",
            "<!-- agent:boundary:committed -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, committed).unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(committed),
            Some(committed),
        )
        .unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            committed,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        ProcessCommand::new("git")
            .current_dir(dir.path())
            .args(["add", "test.md"])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(dir.path())
            .args(["commit", "-m", "committed response", "--no-verify"])
            .status()
            .unwrap();

        let operator_edited = committed
            .replace(
                "**Done.** Added the first backlog item.\n\n> **Queue prompt:**",
                "**Done.** Added the first backlog item.\nDid you pick up the inline exchange prompt? What is the context of this prompt from the position in the exchange?\n> **Queue prompt:**",
            )
            .replace(
                "<!-- agent:boundary:committed -->",
                "<!-- agent:boundary:committed -->\nDid you pick up the exchange prompt?",
            );
        std::fs::write(&doc, &operator_edited).unwrap();

        assert!(
            agent_doc_turn::response_replay::response_materialized_in_content(response, committed),
            "the capture must be durably landed in HEAD"
        );
        assert!(
            !agent_doc_turn::response_replay::response_materialized_in_content(
                response,
                &operator_edited,
            ),
            "the live operator edit must break exact response matching"
        );

        let admission = agent_doc_session_check_io::turn_admission(&doc, false).unwrap();
        assert_eq!(
            admission.admission,
            agent_doc_turn::turn_admission::TurnAdmission::ContinueWithSteering,
        );
        match agent_doc_session_check_io::inspect(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::SteeringPending(message) => {
                assert!(
                    message.contains("Did you pick up the exchange prompt?"),
                    "{message}"
                );
            }
            status => {
                panic!("session-check must preserve and admit the operator steering: {status:?}")
            }
        }

        let recovered = run(&doc).expect("a landed capture must not enter replay recovery");
        assert_eq!(recovered, RepairOutcome::Noop);
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), operator_edited);
    }

    #[test]
    fn recover_replays_latest_committed_capture_when_matching_prompt_was_left_orphaned() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\n",
            "*Compacted.*\n\n",
            "❯ #code-review\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: code review — gpt-5\n\n",
            "Recovered body.\n",
            "<!-- /patch:exchange -->\n"
        );
        agent_doc_capture_io::capture_response(&doc, response).unwrap();
        agent_doc_capture_io::mark_committed(&doc).unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::ReplayedResponse);

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("❯ #code-review"));
        assert!(result.contains("### Re: code review — gpt-5"));
        assert!(result.contains("Recovered body."));
    }

    #[test]
    fn recover_replays_projected_committed_capture_when_capture_sidecar_missing() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Session Summary\n\n",
            "*Compacted.*\n\n",
            "❯ #code-review\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: projected code review - gpt-5\n\n",
            "Recovered from projection.\n",
            "<!-- /patch:exchange -->\n"
        );
        let capture = agent_doc_capture_io::capture_response(&doc, response).unwrap();
        agent_doc_capture_io::mark_committed(&doc).unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(content),
            Some(content),
        )
        .unwrap();
        assert!(!capture.capture_id.is_empty());

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::ReplayedResponse);

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("❯ #code-review"));
        assert!(result.contains("### Re: projected code review - gpt-5"));
        assert!(result.contains("Recovered from projection."));
    }

    #[test]
    fn recover_replays_plain_projected_capture_quoted_in_unresolved_prompt() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Run Agent Doc should recover this output:\n",
            "```\n",
            "Agent-doc admission failed before a cycle contract could be created.\n\n",
            "`Codex session tracking failed.`\n\n",
            "Existing fixes remain uncommitted.\n",
            "```\n",
            "❯ Agent-doc admission failed before a cycle contract could be created.\n",
            "❯ `Codex session tracking failed.`\n",
            "❯ Existing fixes remain uncommitted.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let response = concat!(
            "Agent-doc admission failed before a cycle contract could be created.\n\n",
            "`Codex session tracking failed.`\n\n",
            "Existing fixes remain uncommitted.\n",
        );
        let capture = agent_doc_capture_io::capture_response(&doc, response).unwrap();
        agent_doc_capture_io::mark_committed(&doc).unwrap();
        agent_doc_cycle_state_io::mark_committed(
            &doc,
            "commit_success",
            Some(content),
            Some(content),
        )
        .unwrap();
        assert!(!capture.capture_id.is_empty());
        assert!(
            !agent_doc_turn::response_replay::response_materialized_in_exchange_response_cell(
                response, content
            )
        );

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::ReplayedResponse);

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(
            agent_doc_turn::response_replay::response_materialized_in_exchange_response_cell(
                response, &result
            )
        );
    }

    #[test]
    fn recover_repairs_escaped_exchange_tail_when_response_already_present() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "- [ ] keep\n",
            "<!-- /agent:pending -->\n\n",
            "## Assistant\n\n",
            "Recovered answer.\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        agent_doc_repair_io::pending::save_pending(&doc, "Recovered answer.").unwrap();
        let recovered = run(&doc).unwrap();
        assert_eq!(
            recovered,
            RepairOutcome::AlreadyApplied,
            "dedup path should skip replay"
        );

        let repaired = std::fs::read_to_string(&doc).unwrap();
        let exchange_close = repaired.find("<!-- /agent:exchange -->").unwrap();
        let assistant = repaired.find("## Assistant").unwrap();
        assert!(
            assistant < exchange_close,
            "escaped assistant block should move back inside exchange:\n{repaired}"
        );
    }

    #[test]
    fn recover_quarantines_legacy_transcript_shaped_template_capture() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Hello\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let transcript_dump = concat!(
            "<!-- agent:exchange patch=append -->\n",
            "❯ Hello\n",
            "### Re: topic — gpt-5\n",
            "Body\n",
            "<!-- agent:boundary:def456 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        agent_doc_capture_io::capture_response(&doc, transcript_dump).unwrap();

        let outcome = run(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::BlockedCaptureQuarantined);
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            content,
            "quarantine must not mutate the document"
        );
        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        assert_eq!(
            agent_doc_cycle_state_io::load(&doc).unwrap().unwrap().phase,
            agent_doc_turn::CyclePhase::Abandoned
        );

        let blocked_dir = dir.path().join(".agent-doc/repair-blocked");
        let captures: Vec<_> = std::fs::read_dir(&blocked_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert_eq!(captures.len(), 1, "expected one blocked repair capture");
        let blocked_payload = std::fs::read_to_string(captures[0].path()).unwrap();
        assert!(blocked_payload.contains("agent component markers"));
        assert!(blocked_payload.contains("response_body"));
    }

    #[test]
    fn recover_replays_guard_prefixed_template_patch() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Hello\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let response = concat!(
            "<!-- no-pending-capture -->\n",
            "<!-- patch:exchange -->\n",
            "### Re: topic — gpt-5\n",
            "Recovered body.\n",
            "<!-- /patch:exchange -->\n"
        );
        agent_doc_repair_io::pending::save_pending(&doc, response).unwrap();

        let recovered = run(&doc).unwrap();
        assert_eq!(recovered, RepairOutcome::ReplayedResponse);

        let result = std::fs::read_to_string(&doc).unwrap();
        assert!(result.contains("### Re: topic — gpt-5"));
        assert!(result.contains("Recovered body."));
        assert!(
            !dir.path().join(".agent-doc/repair-blocked").exists(),
            "guard-prefixed patch payload should not be parked as blocked"
        );
    }

    #[test]
    fn repair_crosses_commit_boundary_for_git_backed_replay() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let content = "---\nsession: test\nagent_doc_format: append\nagent_doc_write: merge\n---\n\n## User\n\nHello\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);

        agent_doc_repair_io::pending::save_pending(&doc, "This is the recovered response.")
            .unwrap();
        let captured = agent_doc_capture_io::load_active(&doc).unwrap().unwrap();

        let outcome = repair(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::ReplayedResponse);

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head.contains("This is the recovered response."),
            "HEAD should contain the recovered response:\n{head}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);

        assert!(agent_doc_capture_io::load_active(&doc).unwrap().is_none());
        let capture = agent_doc_capture_io::load_by_id(&doc, &captured.capture_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            capture.state,
            agent_doc_workflow::capture::CaptureState::Committed
        );
        assert!(
            capture.replayed_at.is_some(),
            "recovered patchback should retain replay provenance"
        );
        assert!(
            capture.committed_at.is_some(),
            "recovered patchback should record the later commit boundary"
        );
    }

    #[test]
    fn repair_crosses_commit_boundary_when_response_already_present() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let base = concat!(
            "---\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: earlier — gpt-5\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "- [ ] keep\n",
            "<!-- /agent:pending -->\n\n",
            "## Assistant\n\n",
            "Recovered answer.\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);

        agent_doc_repair_io::pending::save_pending(&doc, "Recovered answer.").unwrap();

        let outcome = repair(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::AlreadyApplied);

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head.contains("Recovered answer."),
            "HEAD should contain the deduped recovered response:\n{head}"
        );
        let exchange_close = head.find("<!-- /agent:exchange -->").unwrap();
        let assistant = head.find("## Assistant").unwrap();
        assert!(
            assistant < exchange_close,
            "HEAD should keep the repaired assistant content inside exchange:\n{head}"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap.contains("Recovered answer."),
            "snapshot should be advanced to the recovered response:\n{snap}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
    }

    #[test]
    fn repair_adopts_visible_response_without_pending_when_cycle_never_started() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let base = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ do [#8zjh]. spec-test-build-install-commit-push\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "<!-- /agent:pending -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);

        let current = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ do [#8zjh]. spec-test-build-install-commit-push\n",
            "### Re: #8zjh — gpt-5\n\n",
            "Recovered from the visible exchange tail.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "<!-- /agent:pending -->\n"
        );
        std::fs::write(&doc, current).unwrap();

        let outcome = repair(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::AlreadyApplied);

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head.contains("Recovered from the visible exchange tail."),
            "HEAD should contain the adopted response:\n{head}"
        );
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap.contains("Recovered from the visible exchange tail."),
            "snapshot should advance to the visible response:\n{snap}"
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
    }

    #[test]
    fn repair_adopts_visible_response_for_open_agent_doc_write_cycle() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("test.md");
        let base = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please recover the partial patchback\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "<!-- /agent:pending -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(root, &doc);
        agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();

        let current = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please recover the partial patchback\n",
            "### Re: partial patchback — gpt-5\n\n",
            "Recovered from an agent-doc-owned visible response.\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "<!-- /agent:pending -->\n"
        );
        std::fs::write(&doc, current).unwrap();
        agent_doc_cycle_state_io::mark_write_applied(
            &doc,
            "write_template",
            Some(base),
            Some(current),
        )
        .unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let outcome = repair(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::AlreadyApplied);

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head.contains("Recovered from an agent-doc-owned visible response."),
            "HEAD should contain the adopted partial patchback:\n{head}"
        );
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap.contains("Recovered from an agent-doc-owned visible response."),
            "snapshot should advance to the adopted response:\n{snap}"
        );
        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
    }

    #[test]
    fn repair_commits_already_present_response_when_snapshot_lags_committed_cycle() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let base = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Why did the patchback miss?\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "<!-- /agent:pending -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);

        agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(base),
            Some(base),
        )
        .unwrap();

        let direct_patch = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Why did the patchback miss?\n",
            "### Re: missed patchback — gpt-5\n\n",
            "Recovered through direct patch.\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "<!-- /agent:pending -->\n"
        );
        std::fs::write(&doc, direct_patch).unwrap();

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: missed patchback — gpt-5\n\n",
            "Recovered through direct patch.\n",
            "<!-- /patch:exchange -->\n"
        );
        agent_doc_repair_io::pending::save_pending(&doc, response).unwrap();

        let outcome = repair(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::AlreadyApplied);

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head.contains("Recovered through direct patch."),
            "HEAD should own the already-present response after repair:\n{head}"
        );

        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            snap.contains("Recovered through direct patch."),
            "snapshot should advance to the already-present response:\n{snap}"
        );

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
    }

    #[test]
    fn repair_run_does_not_rewind_committed_cycle_when_replaying_after_commit() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("test.md");
        let base = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Please reply\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(root, &doc);

        agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(base),
            Some(base),
        )
        .unwrap();

        let response = concat!(
            "<!-- patch:exchange -->\n",
            "### Re: replay after commit — gpt-5\n\n",
            "Recovered answer.\n",
            "<!-- /patch:exchange -->\n"
        );
        agent_doc_repair_io::pending::save_pending(&doc, response).unwrap();

        let outcome = run(&doc).unwrap();
        assert_eq!(outcome, RepairOutcome::ReplayedResponse);

        let state = agent_doc_cycle_state_io::load(&doc).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::Committed);
        assert_eq!(state.last_event, "commit_success");
        let doc_after = std::fs::read_to_string(&doc).unwrap();
        assert!(doc_after.contains("### Re: replay after commit — gpt-5"));
    }

    #[test]
    /// `#steerinterruptexit`: once the committed patchback is adopted, the only
    /// remaining drift is a later operator prompt. That is pending steering for
    /// the next cycle, not a repair failure: repair succeeds, never absorbs or
    /// commits the prompt, and session-check reports it as `steering pending`.
    fn repair_leaves_later_prompt_drift_as_pending_steering_after_committed_patchback() {
        let dir = setup_project();
        let root = dir.path();
        let doc = root.join("test.md");
        let base = concat!(
            "---\nagent_doc_session: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Why did repair miss the pending response?\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(root, &doc);

        let committed_patchback = concat!(
            "---\nagent_doc_session: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ Why did repair miss the pending response?\n",
            "### Re: missed patchback — gpt-5\n\n",
            "Recovered through a direct patchback.\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, committed_patchback).unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["add", "test.md"])
            .status()
            .unwrap();
        ProcessCommand::new("git")
            .current_dir(root)
            .args(["commit", "-m", "manual patchback", "--no-verify"])
            .status()
            .unwrap();

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(base),
            Some(base),
        )
        .unwrap();

        let current = committed_patchback.replace(
            "<!-- /agent:exchange -->\n",
            "do [#followup]. spec-test-build-install-commit-push\n<!-- /agent:exchange -->\n",
        );
        std::fs::write(&doc, &current).unwrap();

        repair(&doc).expect("pending operator steering is not a repair failure");
        match agent_doc_session_check_io::inspect_read_only(
            &doc,
            &agent_doc_closeout_runtime_io::session_check_effects(),
        )
        .unwrap()
        {
            agent_doc_session_check_io::SessionCheckStatus::SteeringPending(message) => {
                assert!(message.contains("unresolved prompt-bearing user changes"));
                assert!(message.contains("do [#followup]. spec-test-build-install-commit-push"));
            }
            other => panic!("expected pending steering after repair, got {other:?}"),
        }

        let repaired_snapshot = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            repaired_snapshot.contains("Recovered through a direct patchback."),
            "snapshot should advance to the committed patchback:\n{repaired_snapshot}"
        );
        assert!(
            !repaired_snapshot.contains("do [#followup]. spec-test-build-install-commit-push"),
            "snapshot must not absorb the later prompt drift:\n{repaired_snapshot}"
        );

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            head.contains("Recovered through a direct patchback."),
            "HEAD should keep the committed patchback:\n{head}"
        );
        assert!(
            !head.contains("do [#followup]. spec-test-build-install-commit-push"),
            "repair must not commit the later prompt drift:\n{head}"
        );
    }

    /// GH #274: the issue's sequence end to end at the repair boundary. A response
    /// is committed with correct UTF-8 (`commit_success`); the snapshot lags it
    /// (the #273 retained-write state); an editor whose JVM ran under an ASCII
    /// locale projected a second copy of the response through JNA, so every
    /// non-ASCII character became `?`, inserted directly above the correct copy.
    /// The later preflight repair took the `repair_adopt_existing_response
    /// reason=snapshot_missing_response` branch and committed both copies. The
    /// repair must refuse the candidate, leave `HEAD` and the snapshot untouched,
    /// and name the lossy line.
    #[test]
    fn gh274_repair_refuses_to_adopt_a_lossy_second_copy_of_a_committed_response() {
        let dir = setup_project();
        let doc = dir.path().join("test.md");
        let base = concat!(
            "---\nsession: sid\nagent_doc_format: template\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "❯ upgrade to 0.35.508\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:pending -->\n",
            "<!-- /agent:pending -->\n"
        );
        let response_body = concat!(
            "### Re: upgrade to 0.35.508 and viewpane issue dispatched — opus-5.5 · 2026-10-15T11:20-04:00\n",
            "- **Upgraded 0.35.505 → 0.35.508** (`agent-doc upgrade`, exit 0).\n",
            "  - `#upgrade`: checks gh 261–267 against 0.35.508, emoji 😀 kept.\n",
        );
        std::fs::write(&doc, base).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        init_git_repo(dir.path(), &doc);

        agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(base)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(base),
            Some(base),
        )
        .unwrap();

        // 16:17:13Z: the response is committed with one correct copy through the
        // ordinary already-present closeout (`commit_success`).
        let committed = base.replace(
            "<!-- agent:boundary:abc123 -->\n",
            &format!("{response_body}<!-- agent:boundary:abc123 -->\n"),
        );
        std::fs::write(&doc, &committed).unwrap();
        let response =
            format!("<!-- patch:exchange -->\n{response_body}<!-- /patch:exchange -->\n");
        agent_doc_repair_io::pending::save_pending(&doc, &response).unwrap();
        assert_eq!(repair(&doc).unwrap(), RepairOutcome::AlreadyApplied);
        let committed = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(committed.matches("### Re: upgrade").count(), 1);
        assert!(committed.contains("dispatched — opus-5.5 · 2026"));

        // #273: the retained closeout write leaves the recovery snapshot behind
        // the committed response (`snapshot_missing_response` at 18:21:34Z).
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            base,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // 16:53:31Z: the post-register projection adds the lossy copy above the
        // correct one. The transform is JNA's US-ASCII encode: one `?` per scalar.
        let lossy_body: String = response_body
            .chars()
            .map(|ch| if ch.is_ascii() { ch } else { '?' })
            .collect();
        assert!(lossy_body.contains("dispatched ? opus-5.5 ? 2026-10-15T11:20-04:00"));
        let projected = committed.replace(response_body, &format!("{lossy_body}{response_body}"));
        std::fs::write(&doc, &projected).unwrap();

        // The Run opens a new cycle over the projected document and retains the
        // response it believes is still owed.
        agent_doc_cycle_state_io::start_preflight(&doc, Some(base), Some(&projected)).unwrap();
        agent_doc_repair_io::pending::save_pending(&doc, &response).unwrap();

        // 18:21:34Z: the operator's Run reaches repair.
        let err = repair(&doc).expect_err("repair must refuse the lossy second copy");
        let message = format!("{err:#}");
        assert!(
            message.contains("lossy_committed_text_copy")
                && message.contains("dispatched ? opus-5.5 ?"),
            "refusal must name the lossy line: {message}"
        );

        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert_eq!(head, committed, "HEAD must keep the single correct copy");
        let snap = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !snap.contains("dispatched ? opus-5.5 ?"),
            "the snapshot must not adopt the lossy copy:\n{snap}"
        );
        assert_eq!(
            std::fs::read_to_string(&doc).unwrap(),
            projected,
            "the refusal must not rewrite the visible document"
        );
    }
}
