//! `#binaryownedcli`: binary-owned CLI writes against a REAL editor replica
//! whose delivery projection converges only after the post-write barrier
//! refused.
//!
//! Observed 2026-10-11 on agent-doc-bugs.md: `backlog add`, `backlog remove
//! --contains`, `queue sync`, and `queue consume --id` each exited non-zero
//! with `retained=delivery_projection_pending` plus a dogfood
//! `projection_failure` prompt, although the write converged seconds later.
//! Each test drives the real command function through the real runtime
//! effects, embedded relay, and a registered replica; the simulated editor
//! acknowledges only once the command has entered its convergence await (an
//! event edge, never a wall-clock sleep).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_doc_write_converge_io::retained_cli_write::{
    RETAINED_CLI_WRITE_DEFERRED_TOKEN, retained_cli_write_deferral, with_binary_owned_cli_write,
};

struct TestQueueCommandEffects;

impl agent_doc_queue_io::queue_cmd::QueueCommandEffects for TestQueueCommandEffects {
    fn current_document_content(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        agent_doc_document_realtime_io::try_resolve_current_document_content(file, source)
    }

    fn converge_document_or_disk(
        &self,
        file: &Path,
        target_content: &str,
        source_content: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        agent_doc_write_converge_io::converge_document_or_disk(
            &agent_doc_document_realtime_io::RUNTIME_WRITE_CONVERGENCE_EFFECTS,
            file,
            target_content,
            source_content,
            reason,
        )
    }

    fn consume_free_text_queue_prompts_force_disk(
        &self,
        _file: &Path,
        _count: usize,
        _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        unreachable!("not exercised")
    }

    fn consume_free_text_queue_prompts_with_outcome(
        &self,
        _file: &Path,
        _count: usize,
        _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        unreachable!("not exercised")
    }

    fn strike_orphan_id_backed_queue_head(
        &self,
        file: &Path,
        id: &str,
        apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<bool> {
        agent_doc_queue_io::queue_consume::strike_orphan_id_backed_queue_head_under_apply_guard(
            file,
            id,
            &agent_doc_document_realtime_io::RUNTIME_QUEUE_CONSUME_WRITEBACK_EFFECTS,
            apply_guard,
        )
    }

    fn acknowledge_open_id_backed_queue_head(
        &self,
        _file: &Path,
        _id: &str,
        _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<bool> {
        unreachable!("not exercised")
    }

    fn acknowledge_paused_free_text_queue_head(
        &self,
        _file: &Path,
        _expected_head: &str,
        _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<Option<agent_doc_queue_io::queue_cmd::QueueCommandConsumeOutcome>> {
        unreachable!("not exercised")
    }

    fn prune_noise_queue_heads(
        &self,
        _file: &Path,
        _apply_guard: &agent_doc_queue_io::queue_edit_owner::QueueEditGuard,
    ) -> anyhow::Result<usize> {
        unreachable!("not exercised")
    }
}

fn seed_reliable_sync_open(file: &Path, tag: &str) {
    let document_hash = agent_doc_hash::document_id_for_path(file);
    agent_doc_reliable_sync_io::global_liveness_plane()
        .lock()
        .restore_liveness(&[agent_doc_reliable_sync_io::liveness::LivenessOp::Open {
            document_hash,
            pid: std::process::id().into(),
            tag: tag.to_string(),
        }]);
}

/// A document held by a live editor replica that has not acknowledged
/// anything yet.
fn attached_document(content: &str, identity: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
    let file = dir.path().join("session.md");
    std::fs::write(&file, content).unwrap();
    agent_doc_crdt_relay_io::register_embedded_relay_route_for_file(&file).unwrap();
    let file = file.canonicalize().unwrap();
    seed_reliable_sync_open(&file, identity);
    agent_doc_crdt_relay_io::register_replica_for_file(&file, identity)
        .unwrap()
        .expect("editor replica should attach");
    (dir, file)
}

/// Project every queued delivery into the simulated editor and acknowledge it.
fn project_pending_deliveries(file: &Path, identity: &str) {
    let pull = agent_doc_crdt_relay_io::pull_replica_updates_for_file(file, identity)
        .expect("pull CRDT delivery")
        .expect("test editor remains attached");
    if let Some(update) = pull.updates.last() {
        assert_eq!(
            agent_doc_crdt_relay_io::observe_replica_projection_for_file(
                file,
                identity,
                &update.expected_content_hash,
            )
            .expect("project CRDT delivery"),
            Some(true),
        );
    }
}

/// Run `command` as a binary-owned CLI write while a simulated editor
/// acknowledges each delivery only AFTER the command entered its retained
/// convergence await. Returns the command result and how many awaits ran.
fn run_against_late_converging_editor(
    file: &Path,
    identity: &'static str,
    wait: Duration,
    command: impl FnOnce(&Path) -> anyhow::Result<()> + Send + 'static,
) -> (anyhow::Result<()>, usize) {
    let done = Arc::new(AtomicBool::new(false));
    let cli_file = file.to_path_buf();
    let cli_done = done.clone();
    let cli = std::thread::spawn(move || {
        let result = agent_doc_element_backlog_io::with_backlog_command_effects(
            &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
            || with_binary_owned_cli_write(wait, || command(&cli_file)),
        );
        cli_done.store(true, Ordering::SeqCst);
        agent_doc_document_realtime_io::test_support_wake_retained_cli_write_waiters();
        result
    });
    let mut seen = 0usize;
    while let Some(entered) =
        agent_doc_document_realtime_io::test_support_await_retained_cli_write_await_entered(
            file, seen, &done,
        )
    {
        seen = entered;
        project_pending_deliveries(file, identity);
    }
    (cli.join().expect("cli thread"), seen)
}

fn authority_text(file: &Path) -> String {
    match agent_doc_crdt_relay_io::current_text_for_file(file).unwrap() {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => text,
        other => panic!("expected attached authority text, got {other:?}"),
    }
}

fn ops_log(file: &Path) -> String {
    std::fs::read_to_string(file.parent().unwrap().join(".agent-doc/logs/ops.log"))
        .unwrap_or_default()
}

fn assert_retained_then_converged(file: &Path, awaits: usize, result: anyhow::Result<()>) {
    if let Err(err) = &result {
        panic!("a retained write that converges must succeed: {err:#}");
    }
    assert!(
        awaits >= 1,
        "test setup: the barrier must have retained the write before the editor converged"
    );
    let log = ops_log(file);
    assert!(
        log.contains("visible_write_delivery_projection_deferred"),
        "the write was retained first:\n{log}"
    );
    assert!(
        log.contains("binary_owned_cli_write_retained_settled")
            && log.contains("outcome=converged"),
        "the retained write settled through the convergence edge:\n{log}"
    );
    assert!(!log.contains("outcome=deferred"), "{log}");
}

const BACKLOG_DOC: &str = "---\nagent_doc_session: binaryownedcli\nagent_doc_format: template\n---\n\n<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n<!-- agent:backlog -->\n- [ ] [#keepme] Keep this open item\n- [ ] [#dropme] Remove this stale item\n<!-- /agent:backlog -->\n";

#[test]
fn backlog_add_converges_after_retention_and_succeeds() {
    let identity = "binaryownedcli-backlog-add";
    let (_dir, file) = attached_document(BACKLOG_DOC, identity);
    let (result, awaits) =
        run_against_late_converging_editor(&file, identity, Duration::from_secs(30), |file| {
            // `add_verified` re-reads the document after the write
            // (`#addreadback`); it only passes if convergence was awaited.
            agent_doc_element_backlog_io::backlog_cmd::add_verified(
                file,
                "Track the late converging write",
                false,
            )
        });
    assert_retained_then_converged(&file, awaits, result);
    let text = authority_text(&file);
    assert!(text.contains("Track the late converging write"), "{text}");
    assert!(text.contains("[#keepme]"), "{text}");
}

/// `#backlogiceboxreview`: on the live-editor path the attribution runs only
/// once the retained write has converged, and replays the write's own delta
/// onto the baseline: the item is carried, a concurrent operator edit in
/// another component is not.
#[test]
fn backlog_add_attributes_the_converged_write_to_the_baseline() {
    let identity = "binaryownedcli-backlog-add-attribution";
    let (_dir, file) = attached_document(BACKLOG_DOC, identity);
    let stale_baseline = BACKLOG_DOC.replace("Done.\n", "Done earlier.\n");
    agent_doc_snapshot_io::checkpoint_document_baseline(
        &file,
        &stale_baseline,
        agent_doc_ops_log_io::log_op,
    )
    .unwrap();
    let (result, awaits) =
        run_against_late_converging_editor(&file, identity, Duration::from_secs(30), |file| {
            agent_doc_element_backlog_io::with_agent_write_baseline_attribution(|| {
                agent_doc_element_backlog_io::backlog_cmd::add_verified(
                    file,
                    "Track the attributed live write",
                    false,
                )
            })
        });
    assert_retained_then_converged(&file, awaits, result);
    let baseline = agent_doc_snapshot_io::load_document_baseline(&file)
        .unwrap()
        .expect("baseline");
    assert!(
        baseline.contains("Track the attributed live write"),
        "the converged CLI write is an agent edit:\n{baseline}"
    );
    assert!(
        baseline.contains("Done earlier.\n") && !baseline.contains("\nDone.\n"),
        "the exchange difference the baseline has not absorbed stays visible:\n{baseline}"
    );
    assert!(ops_log(&file).contains("document_baseline_agent_write_attribution"));
}

#[test]
fn backlog_remove_contains_converges_after_retention_and_succeeds() {
    let identity = "binaryownedcli-backlog-remove";
    let (_dir, file) = attached_document(BACKLOG_DOC, identity);
    let (result, awaits) =
        run_against_late_converging_editor(&file, identity, Duration::from_secs(30), |file| {
            agent_doc_element_backlog_io::backlog_cmd::remove(file, "stale item", true)
        });
    assert_retained_then_converged(&file, awaits, result);
    let text = authority_text(&file);
    assert!(!text.contains("[#dropme]"), "{text}");
    assert!(text.contains("[#keepme]"), "{text}");
}

/// `#q-7c5335b746df`: the project-wide scan writes an open document through
/// its editor. It used to write the file under the editor instead.
#[test]
fn project_gate_scan_resolves_an_open_document_through_its_editor() {
    let identity = "binaryownedcli-gate-scan";
    let content = BACKLOG_DOC.replace("- [ ] [#dropme]", "- [/release] [#dropme]");
    let (_dir, file) = attached_document(&content, identity);
    let (result, awaits) =
        run_against_late_converging_editor(&file, identity, Duration::from_secs(30), |file| {
            let report = agent_doc_element_backlog_io::backlog_cmd::resolve_gate_scan(
                "release",
                file.parent().unwrap(),
            );
            report.ensure_complete("release")?;
            anyhow::ensure!(report.resolved == 1, "{report:?}");
            Ok(())
        });
    assert_retained_then_converged(&file, awaits, result);
    let text = authority_text(&file);
    assert!(text.contains("- [x] [#dropme]"), "{text}");
}

#[test]
fn queue_sync_converges_after_retention_and_succeeds() {
    let identity = "binaryownedcli-queue-sync";
    let content = concat!(
        "---\nagent_doc_session: binaryownedcli\nagent_doc_format: template\nqueue_active: false\n---\n\n",
        "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
        "<!-- agent:queue -->\n",
        "<!-- /agent:queue -->\n\n",
        "<!-- agent:backlog -->\n",
        "- [ ] [#alpha] :inbox_tray: add me\n",
        "<!-- /agent:backlog -->\n",
    );
    let (_dir, file) = attached_document(content, identity);
    let (result, awaits) =
        run_against_late_converging_editor(&file, identity, Duration::from_secs(30), |file| {
            agent_doc_queue_io::queue_cmd::sync_with_effects(&TestQueueCommandEffects, file)
        });
    assert_retained_then_converged(&file, awaits, result);
    let text = authority_text(&file);
    let queue =
        &text[text.find("<!-- agent:queue").unwrap()..text.find("<!-- /agent:queue").unwrap()];
    assert!(queue.contains("[#alpha]"), "{text}");
    // A retained `queue sync` used to exit before its own snapshot checkpoint,
    // so the next preflight diffed the binary's write as operator input
    // (`[user+]`). Settling at the write boundary lets that checkpoint run.
    let baseline = agent_doc_snapshot_io::load_document_baseline(&file)
        .unwrap()
        .expect("queue sync checkpoints the baseline after a converged write");
    let baseline_queue = &baseline
        [baseline.find("<!-- agent:queue").unwrap()..baseline.find("<!-- /agent:queue").unwrap()];
    assert!(baseline_queue.contains("[#alpha]"), "{baseline}");
}

const ORPHAN_DOC: &str = concat!(
    "---\nagent_doc_session: binaryownedcli\nagent_doc_format: template\nqueue_active: true\n---\n\n",
    "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
    "<!-- agent:queue auto -->\n",
    "- 📥 do [#orphangone]\n",
    "- 📥 do [#liveone]\n",
    "<!-- /agent:queue -->\n\n",
    "<!-- agent:backlog -->\n",
    "- [ ] [#liveone] still open and drainable\n",
    "<!-- /agent:backlog -->\n",
);

#[test]
fn queue_consume_id_converges_after_retention_and_succeeds() {
    let identity = "binaryownedcli-queue-consume-id";
    let (_dir, file) = attached_document(ORPHAN_DOC, identity);
    agent_doc_snapshot_io::checkpoint_document_baseline(
        &file,
        ORPHAN_DOC,
        agent_doc_ops_log_io::log_op,
    )
    .unwrap();
    let (result, awaits) =
        run_against_late_converging_editor(&file, identity, Duration::from_secs(30), |file| {
            agent_doc_queue_io::queue_cmd::consume_orphan_id(
                &TestQueueCommandEffects,
                file,
                "orphangone",
            )
        });
    assert_retained_then_converged(&file, awaits, result);
    let text = authority_text(&file);
    assert!(text.contains("~~do [#orphangone]~~"), "{text}");
    assert!(text.contains("- 📥 do [#liveone]\n"), "{text}");
    // The strike's snapshot sync runs after the converged write, so the next
    // preflight does not read the binary's strike as operator input.
    let baseline = agent_doc_snapshot_io::load_document_baseline(&file)
        .unwrap()
        .expect("baseline");
    assert!(baseline.contains("~~do [#orphangone]~~"), "{baseline}");
}

/// The bound expired while the write was still retained: a typed deferral
/// (exit 75 in `main`, no dogfood prompt) that keeps the write durable in the
/// authority and touches no disk.
#[test]
fn a_still_retained_write_after_the_bound_is_a_deferral_not_a_failure() {
    let identity = "binaryownedcli-deferred";
    let (_dir, file) = attached_document(BACKLOG_DOC, identity);
    let cli_file = file.clone();
    let result = std::thread::spawn(move || {
        agent_doc_element_backlog_io::with_backlog_command_effects(
            &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
            || {
                with_binary_owned_cli_write(Duration::ZERO, || {
                    agent_doc_element_backlog_io::backlog_cmd::remove(&cli_file, "stale item", true)
                })
            },
        )
    })
    .join()
    .unwrap();
    let err = result.expect_err("an unacknowledged write cannot converge in a zero bound");
    let deferral = retained_cli_write_deferral(&err).unwrap_or_else(|| {
        panic!("the expired bound must be the typed deferral, not a failure: {err:#}")
    });
    assert_eq!(deferral.source, "pending_write");
    let rendered = format!("{err:#}");
    assert!(
        rendered.contains(RETAINED_CLI_WRITE_DEFERRED_TOKEN),
        "{rendered}"
    );
    assert!(
        !authority_text(&file).contains("[#dropme]"),
        "the write is durable"
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        BACKLOG_DOC,
        "no disk write is attempted while the editor holds the document"
    );
    assert!(ops_log(&file).contains("outcome=deferred"));
}

/// Without the binary-owned CLI policy (the response/closeout path), the
/// barrier refusal is unchanged: same message, no wait, no deferral type.
#[test]
fn the_retained_refusal_is_unchanged_outside_the_cli_policy() {
    let identity = "binaryownedcli-no-policy";
    let (_dir, file) = attached_document(BACKLOG_DOC, identity);
    let cli_file = file.clone();
    let result = std::thread::spawn(move || {
        agent_doc_element_backlog_io::with_backlog_command_effects(
            &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
            || agent_doc_element_backlog_io::backlog_cmd::remove(&cli_file, "stale item", true),
        )
    })
    .join()
    .unwrap();
    let err = result.expect_err("the unacknowledged write is retained");
    assert!(retained_cli_write_deferral(&err).is_none());
    let rendered = format!("{err:#}");
    assert!(
        agent_doc_turn::write_ownership::is_retained_delivery_projection_pending(&rendered),
        "{rendered}"
    );
    assert!(!ops_log(&file).contains("binary_owned_cli_write_retained_settled"));
}

/// A genuine refusal — the attached editor's replica is gone, so no live
/// replica will ever converge the write — still fails under the CLI policy.
#[test]
fn a_refused_write_without_a_live_replica_still_fails() {
    let identity = "binaryownedcli-refused";
    let (_dir, file) = attached_document(BACKLOG_DOC, identity);
    agent_doc_crdt_relay_io::deregister_replica_for_file(&file, identity).unwrap();
    let cli_file = file.clone();
    let result = std::thread::spawn(move || {
        agent_doc_element_backlog_io::with_backlog_command_effects(
            &agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS,
            || {
                with_binary_owned_cli_write(Duration::from_secs(30), || {
                    agent_doc_element_backlog_io::backlog_cmd::remove(&cli_file, "stale item", true)
                })
            },
        )
    })
    .join()
    .unwrap();
    let err = result.expect_err("a write with no live replica to converge it must fail");
    assert!(
        retained_cli_write_deferral(&err).is_none(),
        "a refusal with no live replica is not a converging deferral: {err:#}"
    );
    assert!(
        !agent_doc_turn::write_ownership::is_retained_delivery_projection_pending(&format!(
            "{err:#}"
        )),
        "{err:#}"
    );
    assert!(!ops_log(&file).contains("binary_owned_cli_write_retained_settled"));
}

const SELF_STEER_DOC: &str = concat!(
    "---\nagent_doc_session: binaryownedcli\nagent_doc_format: template\n",
    "agent_doc_steering_debounce_ms: 0\n---\n\n",
    "<!-- agent:exchange -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n",
    "<!-- agent:queue subagents -->\n",
    "- fix the alpha parser\n",
    "- update the beta table\n",
    "<!-- /agent:queue -->\n",
);

/// `#queueeditselfsteer`: the coordinator's `agent-doc queue edit` of the row
/// its own turn is executing, landed through a live editor's CRDT path, is an
/// agent write. Mid-turn steering must not hand it back to the same turn as
/// "the operator removed the queue item this turn is executing" plus a new
/// operator item.
#[test]
fn queue_edit_through_a_live_editor_is_an_agent_write_not_operator_steering() {
    let identity = "binaryownedcli-queue-edit-selfsteer";
    let (_dir, file) = attached_document(SELF_STEER_DOC, identity);
    let cycle = agent_doc_cycle_state_io::start_preflight(
        &file,
        Some(SELF_STEER_DOC),
        Some(SELF_STEER_DOC),
    )
    .unwrap();
    agent_doc_session_check_io::midturn_steering::seed_for_cycle(
        &file,
        &cycle.cycle_id,
        SELF_STEER_DOC,
        Some("fix the alpha parser"),
        Vec::new(),
    )
    .unwrap();
    let (result, _awaits) =
        run_against_late_converging_editor(&file, identity, Duration::from_secs(30), |file| {
            agent_doc_queue_io::queue_row_edit::edit_with_effects(
                &TestQueueCommandEffects,
                file,
                None,
                // The preflight projection painted the pending marker.
                &agent_doc_queue::row_edit::RowEditSelector::Find {
                    text: "📥 fix the alpha parser".to_string(),
                    under: None,
                },
                None,
                &agent_doc_queue::row_edit::RowEditOp::Replace(
                    "📥 fix the alpha parser and add the gamma test".to_string(),
                ),
                false,
            )
            .map(|_| ())
        });
    if let Err(err) = result {
        panic!("queue edit must land: {err:#}");
    }
    let text = authority_text(&file);
    assert!(
        text.contains("fix the alpha parser and add the gamma test\n"),
        "{text}"
    );
    assert_eq!(
        agent_doc_snapshot_io::agent_queue_writes_head(&file).unwrap(),
        1,
        "the landed CLI queue write is recorded as the agent's:\n{}",
        ops_log(&file)
    );
    let report = agent_doc_session_check_io::midturn_steering::observe(
        &file,
        agent_doc_session_check_io::midturn_steering::CONSUMER_HOOK,
        true,
    )
    .unwrap();
    assert!(
        report.as_ref().is_none_or(|report| report.items.is_empty()),
        "the agent's own queue edit is not operator steering: {report:?}"
    );
}
