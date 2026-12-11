//! Cost probes for the state-projection activation worker.

use super::*;

/// CPU ticks (utime + stime) of every thread of this process whose `comm`
/// starts with `prefix`.
#[cfg(target_os = "linux")]
fn thread_cpu_ticks(prefix: &str) -> u64 {
    let mut total = 0;
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    for task in tasks.flatten() {
        let comm = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
        if !comm.trim_end().starts_with(prefix) {
            continue;
        }
        let stat = std::fs::read_to_string(task.path().join("stat")).unwrap_or_default();
        let Some((_, rest)) = stat.rsplit_once(") ") else {
            continue;
        };
        let fields = rest.split_whitespace().collect::<Vec<_>>();
        let utime: u64 = fields.get(11).and_then(|v| v.parse().ok()).unwrap_or(0);
        let stime: u64 = fields.get(12).and_then(|v| v.parse().ok()).unwrap_or(0);
        total += utime + stime;
    }
    total
}

/// Current and peak resident set size, from `/proc/self/status`.
fn rss_hwm() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find(|line| line.starts_with(name))
            .map(|line| line[name.len()..].trim().to_string())
            .unwrap_or_default()
    };
    format!("rss={} hwm={}", field("VmRSS:"), field("VmHWM:"))
}

/// CPU time consumed by the calling thread.
fn thread_cpu_self() -> Duration {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `getrusage` fills the provided struct.
    unsafe { libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) };
    // SAFETY: zero-initialized and filled above.
    let usage = unsafe { usage.assume_init() };
    let micros = |tv: libc::timeval| {
        Duration::from_micros(
            u64::try_from(tv.tv_sec).unwrap_or(0) * 1_000_000
                + u64::try_from(tv.tv_usec).unwrap_or(0),
        )
    };
    micros(usage.ru_utime) + micros(usage.ru_stime)
}

/// Replay a production state.db snapshot and report the activation worker's
/// cost per applied event. Opt-in: set `AGENT_DOC_CTRLSTATE_REPRO_DB` to a
/// copy of `.agent-doc/state.db` (the copy is copied again; never the live db).
#[test]
#[ignore = "manual reproduction against a production state.db snapshot"]
fn repro_state_projection_activation_cost_from_snapshot() {
    let Ok(db) = std::env::var("AGENT_DOC_CTRLSTATE_REPRO_DB") else {
        return;
    };
    let replay: usize = std::env::var("AGENT_DOC_CTRLSTATE_REPRO_EVENTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
    std::fs::copy(&db, dir.path().join(".agent-doc/state.db")).unwrap();
    let started = Instant::now();
    let runtime = ControllerRuntime::new_arc(test_bootstrap(&dir)).unwrap();
    let constructed = started.elapsed();
    let deadline = Instant::now() + Duration::from_secs(600);
    while runtime.state_projection_activation_queue.counts() != (0, 0) {
        assert!(Instant::now() < deadline, "seed activation did not drain");
        std::thread::sleep(Duration::from_millis(5));
    }
    eprintln!(
        "repro: construct={constructed:?} seed_drained={:?} worker_ticks={} {}",
        started.elapsed(),
        thread_cpu_ticks("agent-doc-state"),
        rss_hwm()
    );
    let hot = std::env::var("AGENT_DOC_CTRLSTATE_REPRO_DOC")
        .ok()
        .unwrap_or_else(|| {
            let memory = runtime.memory.lock();
            memory
                .state_projection
                .documents
                .iter()
                .max_by_key(|(_, document)| {
                    serde_json::to_vec(document).map(|v| v.len()).unwrap_or(0)
                })
                .map(|(hash, _)| hash.clone())
                .unwrap()
        });
    let conn = open_state_db(dir.path()).unwrap();
    let rows = state_store::load_state_events_from_db(&conn, None).unwrap();
    let mut tail = rows
        .into_iter()
        .filter(|row| row.document_hash == hot)
        .collect::<Vec<_>>();
    let keep = tail.len().saturating_sub(replay);
    let tail = tail.split_off(keep);
    if let Ok(content_path) = std::env::var("AGENT_DOC_CTRLSTATE_REPRO_CONTENT") {
        let content = std::fs::read_to_string(&content_path).unwrap();
        let file = dir.path().join("tasks/sdk/sdk-dev.md");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, &content).unwrap();
        let observed = Instant::now();
        let result = runtime.document_queue_authority_observe(&hot, &file, content);
        eprintln!(
            "repro: queue_authority_observe={:?} result={:?}",
            observed.elapsed(),
            result.map_err(|error| error.to_string())
        );
    }
    let refreshes: usize = std::env::var("AGENT_DOC_CTRLSTATE_REPRO_REFRESHES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let measure_refreshes = |label: &str| {
        for _ in 0..refreshes {
            let ticks_before = thread_cpu_ticks("agent-doc-state");
            let cpu_before = thread_cpu_self();
            let refreshed = Instant::now();
            runtime.refresh_memory().unwrap();
            let refresh_wall = refreshed.elapsed();
            let refresh_cpu = thread_cpu_self() - cpu_before;
            while runtime.state_projection_activation_queue.counts() != (0, 0) {
                std::thread::sleep(Duration::from_millis(1));
            }
            eprintln!(
                "repro: refresh_memory[{label}] wall={refresh_wall:?} caller_cpu_ms={} worker_ticks={} {}",
                refresh_cpu.as_millis(),
                thread_cpu_ticks("agent-doc-state") - ticks_before,
                rss_hwm()
            );
        }
    };
    measure_refreshes("idle");
    let ticks_before = thread_cpu_ticks("agent-doc-state");
    let replay_started = Instant::now();
    let mut applied = 0;
    for (index, row) in tail.iter().enumerate() {
        let mut event: agent_doc_state_backbone::StateEvent =
            serde_json::from_str(&row.payload_json).unwrap();
        event.event_id = format!("repro-{index}-{}", event.event_id);
        if runtime
            .append_apply_state_event_serialized(dir.path(), &event)
            .unwrap_or(false)
        {
            applied += 1;
        }
        while runtime.state_projection_activation_queue.counts() != (0, 0) {
            std::thread::sleep(Duration::from_millis(1));
        }
        if (index + 1) % 100 == 0 {
            eprintln!(
                "repro: chunk_end={} worker_ticks_total={} fact={} {}",
                index + 1,
                thread_cpu_ticks("agent-doc-state") - ticks_before,
                row.fact_type,
                rss_hwm()
            );
        }
    }
    let ticks = thread_cpu_ticks("agent-doc-state") - ticks_before;
    eprintln!(
        "repro: doc={hot} replayed={} applied={applied} wall={:?} worker_ticks={ticks} ({} ms/event) {}",
        tail.len(),
        replay_started.elapsed(),
        (ticks * 10) / u64::try_from(tail.len().max(1)).unwrap(),
        rss_hwm()
    );
    measure_refreshes("after_replay");
}

fn route_submit_started(
    document_hash: &str,
    submit_epoch: u64,
) -> agent_doc_state_backbone::StateEvent {
    agent_doc_state_backbone::StateEvent::new(
        format!("ctrlstatecpu-route-submit-started-{document_hash}-{submit_epoch}"),
        agent_doc_state_backbone::StateFact::RouteSubmitStarted {
            document_hash: document_hash.to_string(),
            pane_id: "%1".to_string(),
            harness: "claude".to_string(),
            reason: "dispatch_submit".to_string(),
            submit_epoch,
            marked_secs: submit_epoch,
        },
    )
}

fn queue_projection_recomputes(kind: &'static str, document_hash: &str) -> usize {
    queue_projection_recompute_counts()
        .lock()
        .get(&(kind, document_hash.to_string()))
        .copied()
        .unwrap_or(0)
}

/// `#ctrlstatecpu`: the answered-free-text strike and queue-completion
/// Computeds parse the whole authoritative markdown. They used to observe the
/// aggregate durable projection, so every unrelated fact re-parsed the
/// document: ~430 ms of `agent-doc-state` worker CPU per event on the 2 MB
/// haiven-dev `sdk-dev.md`. Unrelated facts must not rerun them.
#[test]
fn unrelated_state_facts_do_not_rerun_queue_markdown_projections() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
    let file = dir.path().join("ctrlstatecpu-session.md");
    let response = "### Re: work — opus\n\nDone with the ready work.\n".to_string();
    let content = format!(
        concat!(
            "<!-- agent:exchange patch=append -->\n",
            "{}",
            "<!-- /agent:exchange -->\n\n",
            "<!-- agent:queue -->\n",
            "- ~~do [#completed-work]~~\n",
            "- do [#ready-work]\n",
            "<!-- /agent:queue -->\n",
        ),
        response
    );
    std::fs::write(&file, &content).unwrap();
    let canonical = file.canonicalize().unwrap();
    let document_hash = agent_doc_hash::document_id_for_path(&canonical);
    let runtime = Arc::new(ControllerRuntime::new(test_bootstrap(&dir)).unwrap());
    runtime
        .document_graphs
        .install_settle_sink(dir.path().to_path_buf(), &runtime);
    let apply = |event: &agent_doc_state_backbone::StateEvent| {
        append_state_event(dir.path(), event).unwrap();
        runtime.apply_state_event(event).unwrap();
    };
    apply(&agent_doc_state_backbone::StateEvent::new(
        format!("ctrlstatecpu-preflight-{document_hash}"),
        agent_doc_state_backbone::StateFact::PreflightStarted {
            document_hash: document_hash.clone(),
            cycle_id: "cycle-1".to_string(),
            session_id: None,
            tracked_work_maintenance_required: None,
        },
    ));
    apply(&agent_doc_state_backbone::StateEvent::new(
        format!("ctrlstatecpu-captured-{document_hash}"),
        agent_doc_state_backbone::StateFact::ResponseCaptured {
            document_hash: document_hash.clone(),
            cycle_id: "cycle-1".to_string(),
            capture_id: "capture-1".to_string(),
            response_sha256: agent_doc_hash::content_hash(&response),
            response_body: Some(response.clone()),
            intent_body: None,
            mutation_plan_json: None,
            file_hash: None,
            snapshot_hash: None,
            baseline_content: Some(content.clone()),
        },
    ));
    runtime
        .document_queue_authority_observe(&document_hash, &canonical, content.clone())
        .unwrap();
    let _ = runtime
        .document_graphs
        .current_answered_free_text_strike(&document_hash);
    let _ = runtime
        .document_graphs
        .current_queue_completion(&document_hash);
    assert!(
        queue_projection_recomputes("answered_free_text_strike", &document_hash) > 0
            && queue_projection_recomputes("queue_completion", &document_hash) > 0,
        "both markdown projections are live for this document"
    );
    // Let the first observation's asynchronous queue-completion receipt land,
    // so the window below measures only the unrelated facts.
    let deadline = Instant::now() + blocking_effect_gate::HANG_CEILING;
    let mut previous = None;
    loop {
        let current = (
            queue_projection_recomputes("answered_free_text_strike", &document_hash),
            queue_projection_recomputes("queue_completion", &document_hash),
            runtime
                .document_state_projection(&document_hash)
                .unwrap()
                .map(|state| state.queue.completed_heads.len()),
        );
        if previous.as_ref() == Some(&current) && current.2 == Some(1) {
            break;
        }
        assert!(Instant::now() < deadline, "queue completion did not settle");
        previous = Some(current);
        std::thread::sleep(Duration::from_millis(50));
    }

    const UNRELATED_FACTS: u64 = 20;
    let strike_before = queue_projection_recomputes("answered_free_text_strike", &document_hash);
    let completion_before = queue_projection_recomputes("queue_completion", &document_hash);
    for epoch in 1..=UNRELATED_FACTS {
        apply(&route_submit_started(&document_hash, epoch));
    }
    let route = runtime
        .document_state_projection(&document_hash)
        .unwrap()
        .unwrap()
        .route;
    assert!(
        format!("{route:?}").contains(&UNRELATED_FACTS.to_string()),
        "the unrelated facts did change the durable projection: {route:?}"
    );
    let strike_reruns =
        queue_projection_recomputes("answered_free_text_strike", &document_hash) - strike_before;
    let completion_reruns =
        queue_projection_recomputes("queue_completion", &document_hash) - completion_before;
    assert!(
        strike_reruns == 0 && completion_reruns == 0,
        "{UNRELATED_FACTS} unrelated facts re-parsed the document: strike reran \
         {strike_reruns}x, queue completion {completion_reruns}x"
    );
}

fn durable_base_folded_rows() -> u64 {
    DURABLE_BASE_FOLDED_ROWS.with(std::cell::Cell::get)
}

/// The full id-order replay a durable reload must equal.
fn full_durable_replay(
    project_root: &Path,
) -> (
    BTreeMap<String, agent_doc_state_backbone::DocumentStateProjection>,
    BTreeMap<String, u64>,
    u64,
) {
    let mut projection = agent_doc_state_backbone::StateBackboneProjection::default();
    let mut versions = BTreeMap::new();
    let mut sequence = 0;
    let conn = open_state_db(project_root).unwrap();
    for row in load_state_events_from_db(&conn, None).unwrap() {
        fold_state_event_row(&mut projection, &mut versions, &mut sequence, &row).unwrap();
    }
    (projection.documents, versions, sequence)
}

fn assert_memory_is_full_replay(runtime: &ControllerRuntime, project_root: &Path) {
    let (documents, versions, sequence) = full_durable_replay(project_root);
    let memory = runtime.memory.lock();
    assert_eq!(memory.durable_sequence, sequence);
    assert_eq!(memory.state_document_versions, versions);
    assert!(
        memory.state_projection.documents == documents,
        "durable reload diverged from the full id-order replay"
    );
}

/// `#ctrlstatecpu`: `refresh_memory` runs on editor state subscriptions,
/// retained-write settlement queries, and every request that appended state
/// locally. It replayed the whole ledger each time (~0.9 s CPU and ~200 MB
/// transient heap on haiven-dev's 291k-row `state.db`). A reload must fold only
/// the rows committed since the last load, and still equal the full replay;
/// a rewritten prefix must fall back to the full replay.
#[test]
fn durable_reload_folds_only_rows_committed_since_the_last_load() {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
    const LEDGER_ROWS: u64 = 120;
    for epoch in 1..=LEDGER_ROWS {
        let document_hash = format!("ctrlstatecpu-doc-{}", epoch % 3);
        assert!(
            append_state_event_for_test(dir.path(), &route_submit_started(&document_hash, epoch))
                .unwrap()
        );
    }
    let start = durable_base_folded_rows();
    let runtime = ControllerRuntime::new(test_bootstrap(&dir)).unwrap();
    assert_eq!(
        durable_base_folded_rows() - start,
        LEDGER_ROWS,
        "startup folds the ledger once"
    );

    let start = durable_base_folded_rows();
    runtime.refresh_memory().unwrap();
    assert_eq!(
        durable_base_folded_rows() - start,
        0,
        "a reload with nothing new must not replay the ledger"
    );
    assert_memory_is_full_replay(&runtime, dir.path());

    // A live apply and two foreign rows from another writer.
    assert!(
        runtime
            .append_apply_state_event_serialized(
                dir.path(),
                &route_submit_started("ctrlstatecpu-doc-0", LEDGER_ROWS + 1)
            )
            .unwrap()
    );
    for epoch in [LEDGER_ROWS + 2, LEDGER_ROWS + 3] {
        assert!(
            append_state_event_for_test(
                dir.path(),
                &route_submit_started("ctrlstatecpu-doc-1", epoch)
            )
            .unwrap()
        );
    }
    let start = durable_base_folded_rows();
    runtime.refresh_memory().unwrap();
    assert_eq!(
        durable_base_folded_rows() - start,
        3,
        "a reload folds exactly the rows committed since the last load"
    );
    assert_memory_is_full_replay(&runtime, dir.path());

    // A retention pass deleting an already-folded row rewrites the prefix the
    // kept fold covers: the reload must replay the whole ledger again.
    open_state_db(dir.path())
        .unwrap()
        .execute_batch("DELETE FROM state_events WHERE id = (SELECT MIN(id) FROM state_events)")
        .unwrap();
    let start = durable_base_folded_rows();
    runtime.refresh_memory().unwrap();
    assert_eq!(
        durable_base_folded_rows() - start,
        LEDGER_ROWS + 2,
        "a rewritten prefix falls back to the full replay"
    );
    assert_memory_is_full_replay(&runtime, dir.path());

    // An explicit invalidation (an in-place path-transition rekey) does too.
    runtime.invalidate_durable_projection_base();
    let start = durable_base_folded_rows();
    runtime.refresh_memory().unwrap();
    assert_eq!(durable_base_folded_rows() - start, LEDGER_ROWS + 2);
    assert_memory_is_full_replay(&runtime, dir.path());
}
