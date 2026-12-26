//! `#q-bac3b852093b`: the prompt `orchestrate` adds before each worker, against
//! a writer that lands between its read and its write.

use super::*;
use crate::orchestrate::{
    self, OrchestrateConfig, OrchestrateMode, inject_prompt,
    th::{FakeAgentRunner, FakeLifecycleOps, FakeParallelRunner},
};

/// A task expanded with a macro block, so its prompt has several lines.
const MACRO_TASK: &str = "Macro symbols: #1\n\nMacro lookup table:\n  \"#1\": |-\n    Keep the tree clean.\n\nTask:\ndo #next";
const TASKS: [&str; 2] = ["do #next", MACRO_TASK];

fn count(text: &str, task: &str) -> usize {
    text.matches(&format!("❯ {task}\n")).count()
}

/// Run one sequential task. Returns the result and how many workers started.
fn run_one_task(file: &Path, task: &str) -> (anyhow::Result<()>, usize) {
    let lifecycle = FakeLifecycleOps {
        admit_calls: RefCell::new(0),
        preflight_calls: RefCell::new(0),
        finalize_calls: RefCell::new(Vec::new()),
    };
    let agent = FakeAgentRunner {
        prompts: RefCell::new(Vec::new()),
        envs: RefCell::new(Vec::new()),
        fresh_calls: RefCell::new(0),
        streaming_calls: RefCell::new(0),
        response: String::new(),
        streaming_chunks: None,
    };
    let result = orchestrate::run_with_dependencies(
        file,
        OrchestrateConfig {
            mode: OrchestrateMode::Sequential,
            tasks_explicit: vec![task.to_string()],
            from_file: None,
            from_exchange: false,
            from_queue: false,
            resume_schedule: None,
            agent: None,
            model: None,
            no_git: false,
            no_worktree: false,
            timeout_secs: 30,
            dry_run: false,
            plan: false,
        },
        &agent_doc_config::Config::default(),
        &lifecycle,
        &agent,
        &FakeParallelRunner::default(),
        false,
    );
    let started = *agent.fresh_calls.borrow() + *agent.streaming_calls.borrow();
    (result, started)
}

#[test]
fn the_prompt_keeps_a_concurrent_change() {
    for task in TASKS {
        let fixture = Fixture::new(TEMPLATE);
        let text = fixture.keeps_the_note(|file| inject_prompt(file, task));
        assert_eq!(count(&text, task), 1, "{text}");
        assert_eq!(fixture.baseline(), TEMPLATE, "the prompt must stay a diff");
    }
}

#[test]
fn a_prompt_that_landed_is_not_added_twice() {
    for task in TASKS {
        let fixture = Fixture::new(TEMPLATE);
        let landed = format!("Second answer.\n\n❯ {task}\n\nunread\n");
        // The prompt is in the document, yet the write reports a lost race.
        let (result, attempts) = racing(
            once(move |text| text.replace("Second answer.\n", &landed)),
            || inject_prompt(&fixture.file, task),
        );
        result.unwrap();
        assert_eq!(attempts, 1, "the second derivation has nothing to write");
        let text = fixture.text();
        assert!(text.contains("\nunread\n"), "{text}");
        assert_eq!(count(&text, task), 1, "{text}");

        // The stopped run is started again.
        inject_prompt(&fixture.file, task).unwrap();
        assert_eq!(fixture.text(), text);
    }
}

#[test]
fn an_answered_macro_prompt_can_be_asked_again() {
    let fixture = Fixture::new(TEMPLATE);
    inject_prompt(&fixture.file, MACRO_TASK).unwrap();
    let prompt = format!("❯ {MACRO_TASK}\n");
    let answered = fixture
        .text()
        .replace(&prompt, &format!("{prompt}\n### Re: next\n\nDone.\n"));
    std::fs::write(&fixture.file, answered).unwrap();
    inject_prompt(&fixture.file, MACRO_TASK).unwrap();
    let text = fixture.text();
    assert_eq!(count(&text, MACRO_TASK), 2, "{text}");
}

#[test]
fn no_worker_starts_for_a_prompt_that_was_not_written() {
    let fixture = Fixture::new(TEMPLATE);
    let mut started = 0;
    let (result, attempts) = racing(
        |attempt, file| {
            let text = std::fs::read_to_string(file).unwrap();
            std::fs::write(file, format!("{text}note {attempt}\n")).unwrap();
        },
        || {
            let (result, workers) = run_one_task(&fixture.file, "say hello");
            started = workers;
            result
        },
    );
    let error = format!("{:#}", result.expect_err("the run must stop"));
    assert!(error.contains("no worker was started"), "{error}");
    assert!(error.contains("Nothing was written"), "{error}");
    assert_eq!(started, 0);
    let notes: String = (1..=attempts).map(|n| format!("note {n}\n")).collect();
    assert_eq!(fixture.text(), format!("{TEMPLATE}{notes}"));
}

#[test]
fn text_typed_in_a_live_editor_survives_the_prompt() {
    let fixture = Fixture::new(TEMPLATE);
    let (result, text) = racing_an_editor(
        &fixture,
        "Second answer.\n",
        "Second answer.\n\n❯ Typed\n",
        |file| inject_prompt(file, "do #next"),
    );
    result.unwrap_or_else(|error| panic!("{error:#}\n{text}"));
    assert_eq!(count(&text, "Typed"), 1, "{text}");
    assert_eq!(count(&text, "do #next"), 1, "{text}");
    assert_eq!(fixture.text(), text);
}

#[test]
fn a_prompt_another_writer_removed_is_an_error() {
    let prompt = format!("❯ {MACRO_TASK}");
    let held = TEMPLATE.replace("Second answer.\n", &format!("Second answer.\n\n{prompt}\n"));
    orchestrate::ensure_document_holds_prompt(&held, &prompt).unwrap();
    for changed in [
        TEMPLATE.to_string(),
        held.replace("do #next", "do #next now"),
    ] {
        let error = orchestrate::ensure_document_holds_prompt(&changed, &prompt).unwrap_err();
        assert!(
            error.to_string().contains("no longer in the document"),
            "{error}"
        );
    }
}

/// The editor accepts the prompt but never shows it, so the write lands in the
/// document and still reports an error.
#[test]
fn a_prompt_that_landed_with_an_error_is_not_added_again() {
    use agent_doc_reliable_sync_io::liveness::LivenessOp;
    for task in TASKS {
        let fixture = Fixture::new(TEMPLATE);
        let file = &fixture.file;
        agent_doc_crdt_relay_io::register_embedded_relay_route_for_file(file).unwrap();
        agent_doc_reliable_sync_io::global_liveness_plane()
            .lock()
            .restore_liveness(&[LivenessOp::Open {
                document_hash: agent_doc_hash::document_id_for_path(file),
                pid: std::process::id().into(),
                tag: EDITOR.to_string(),
            }]);
        agent_doc_crdt_relay_io::register_replica_for_file(file, EDITOR)
            .unwrap()
            .expect("editor replica attaches");

        let (result, started) = run_one_task(file, task);
        let error = format!(
            "{:#}",
            result.expect_err("the editor never showed the prompt")
        );
        assert!(error.contains("no worker was started"), "{error}");
        assert_eq!(started, 0);
        let landed = authority_text(file);
        assert_eq!(count(&landed, task), 1, "{landed}");

        // The run is started again.
        let again = inject_prompt(file, task);
        let text = authority_text(file);
        agent_doc_crdt_relay_io::deregister_replica_for_file(file, EDITOR).unwrap();
        assert_eq!(count(&text, task), 1, "{again:?}\n{text}");
    }
}
