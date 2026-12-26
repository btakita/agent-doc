//! `#q-6d8e84ff9cf4`: the document writes of `sync` against a writer that lands
//! between a read and its write, on closed documents and on a document held by an
//! embedded live editor replica.

use crate::compared_write::{record_missing_session, scaffold_if_empty};
use agent_doc_frontmatter::frontmatter::{session_id_from_content, set_session_id};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

type ConcurrentWriter = Box<dyn FnMut(usize, &Path)>;

thread_local! {
    static CONCURRENT_WRITER: std::cell::RefCell<Option<(usize, ConcurrentWriter)>> =
        const { std::cell::RefCell::new(None) };
}

/// Called by `compared_write::rewrite` between a derivation and its write.
pub(crate) fn run_concurrent_writer(file: &Path) {
    CONCURRENT_WRITER.with(|slot| {
        if let Some((attempts, writer)) = slot.borrow_mut().as_mut() {
            *attempts += 1;
            writer(*attempts, file);
        }
    });
}

type BaselineWriter = Box<dyn FnOnce(&Path)>;

thread_local! {
    static BASELINE_WRITER: std::cell::RefCell<Option<BaselineWriter>> =
        const { std::cell::RefCell::new(None) };
}

/// Called by `add_status_to_baseline` after it chose a baseline and before the
/// ledger compares it.
pub(crate) fn run_baseline_writer(file: &Path) {
    if let Some(writer) = BASELINE_WRITER.with(|slot| slot.borrow_mut().take()) {
        writer(file);
    }
}

/// Run `sync` with `writer` racing each write; also returns the attempts.
fn racing<T>(writer: impl FnMut(usize, &Path) + 'static, sync: impl FnOnce() -> T) -> (T, usize) {
    CONCURRENT_WRITER.with(|slot| *slot.borrow_mut() = Some((0, Box::new(writer))));
    let result = sync();
    let (attempts, _) = CONCURRENT_WRITER
        .with(|slot| slot.borrow_mut().take())
        .unwrap();
    (result, attempts)
}

/// Change the file on disk once, during the first attempt.
fn once(edit: impl Fn(String) -> String + 'static) -> impl FnMut(usize, &Path) + 'static {
    move |attempt, path| {
        if attempt == 1 {
            std::fs::write(path, edit(read(path))).unwrap();
        }
    }
}

const NO_SESSION: &str = "---\nagent_doc_format: template\n---\n\n# Session\n\nBody.\n";
const OTHER: &str = "38ba225e-ceae-4baa-aa17-8a7edec36148";

type Step = fn(&dyn crate::SyncRuntimeEffects, &Path, String) -> Result<String>;

fn document(content: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
    let file = dir.path().canonicalize().unwrap().join("session.md");
    std::fs::write(&file, content).unwrap();
    (dir, file)
}

fn read(file: &Path) -> String {
    std::fs::read_to_string(file).unwrap()
}

/// Run one step as `resolve_file` does, from the text it resolved.
fn run(step: Step, file: &Path) -> Result<String> {
    let effects = crate::runtime_effects().unwrap();
    let content = effects.resolve_current_document(file, "test").unwrap();
    step(effects, file, content)
}

fn other_scaffold() -> String {
    agent_doc_document::claim_scaffold::render_empty_template_scaffold(OTHER)
}

#[test]
fn a_document_that_got_content_meanwhile_is_not_scaffolded() {
    let (_dir, file) = document("");
    let (text, attempts) = racing(once(|_| "# My notes\n".into()), || {
        run(scaffold_if_empty, &file)
    });
    assert_eq!(text.unwrap(), "# My notes\n");
    assert_eq!(read(&file), "# My notes\n");
    assert_eq!(attempts, 1, "a document with content needs no second write");
}

#[test]
fn a_scaffold_another_writer_wrote_first_is_adopted() {
    let (_dir, file) = document("");
    let (text, _) = racing(once(|_| other_scaffold()), || run(scaffold_if_empty, &file));
    assert_eq!(text.unwrap(), other_scaffold());
    assert_eq!(read(&file), other_scaffold());
}

#[test]
fn a_change_made_while_the_uuid_is_recorded_is_kept() {
    let (_dir, file) = document(NO_SESSION);
    let (text, attempts) = racing(once(|text| text + "\nconcurrent note\n"), || {
        run(record_missing_session, &file)
    });
    let text = text.unwrap();
    assert!(text.contains("concurrent note\n"), "{text}");
    assert!(session_id_from_content(&text).is_some(), "{text}");
    assert_eq!(read(&file), text);
    assert_eq!(attempts, 2);
}

#[test]
fn a_uuid_another_writer_recorded_first_is_adopted() {
    let (_dir, file) = document(NO_SESSION);
    let (text, attempts) = racing(once(|text| set_session_id(&text, OTHER).unwrap()), || {
        run(record_missing_session, &file)
    });
    assert_eq!(
        session_id_from_content(&text.unwrap()).as_deref(),
        Some(OTHER)
    );
    assert_eq!(
        session_id_from_content(&read(&file)).as_deref(),
        Some(OTHER)
    );
    assert_eq!(attempts, 1, "the recorded session needs no second write");
}

#[test]
fn a_write_that_always_loses_stops_and_writes_nothing() {
    // Whitespace keeps the document empty, so the scaffold stays needed.
    for (step, start, added) in [
        (scaffold_if_empty as Step, "", "\n"),
        (record_missing_session as Step, NO_SESSION, "note\n"),
    ] {
        let (_dir, file) = document(start);
        let (result, attempts) = racing(
            move |_, path| std::fs::write(path, read(path) + added).unwrap(),
            || run(step, &file),
        );
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("Nothing was written"), "{error}");
        assert!(attempts > 1);
        assert_eq!(read(&file), start.to_string() + &added.repeat(attempts));
        let log = read(&file.with_file_name(".agent-doc/logs/ops.log"));
        assert!(log.contains("tracked_work_lost_write_retry"), "{log}");
    }
}

#[test]
fn a_document_that_needs_no_write_is_not_read_again() {
    let recorded = set_session_id(NO_SESSION, OTHER).unwrap();
    // Any read or write of this path fails.
    let file = Path::new("/nonexistent/session.md");
    let effects = crate::runtime_effects().unwrap();
    for (step, content) in [
        (scaffold_if_empty as Step, recorded.as_str()),
        (record_missing_session as Step, recorded.as_str()),
        (record_missing_session as Step, "# My notes\n"),
    ] {
        assert_eq!(step(effects, file, content.into()).unwrap(), content);
    }
}

#[cfg(unix)]
#[test]
fn a_symlink_to_the_document_is_kept() {
    let (dir, file) = document("");
    let link = dir.path().join("link.md");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    let text = run(scaffold_if_empty, &link).unwrap();
    assert!(link.symlink_metadata().unwrap().is_symlink());
    assert_eq!(read(&file), text);
}

const STATUS: &str = "---\nagent_doc_session: test\n---\n\n<!-- agent:status patch=replace -->\nBODY<!-- /agent:status -->\n";

fn checkpoint(file: &Path, text: &str) {
    agent_doc_snapshot_io::checkpoint_document_baseline(file, text, agent_doc_ops_log_io::log_op)
        .unwrap();
}

fn baseline(file: &Path) -> Option<String> {
    agent_doc_snapshot_io::load_document_baseline(file).unwrap()
}

fn status(body: &str) -> String {
    STATUS.replace("BODY", body)
}

/// The document text with `sync`'s warning as its status.
fn warned(file: &Path, error: &anyhow::Error) -> String {
    crate::surface_frontmatter_status_with(file, "auto-start", error, |message| {
        assert!(message.contains("surfaced"), "{message}")
    });
    status(&format!(
        "{}\n",
        agent_doc_sync::sync_frontmatter_status_message("auto-start", error)
    ))
}

fn clear(file: &Path) {
    crate::clear_frontmatter_status_with(file, |message| {
        assert!(message.contains("cleared"), "{message}")
    });
}

const PROMPT: &str = "\nUnanswered prompt\n";

/// `#q-2c721e1fdfe0`: the prompt is in the document before `sync` reads it.
#[test]
fn a_status_warning_never_adds_an_unanswered_prompt_to_the_baseline() {
    let (_dir, file) = document(&(status("") + PROMPT));
    checkpoint(&file, &status(""));

    let warning = warned(&file, &anyhow::anyhow!("broken"));
    assert_eq!(read(&file), warning.clone() + PROMPT);
    assert_eq!(baseline(&file), Some(warning));

    clear(&file);
    assert_eq!(read(&file), status("") + PROMPT);
    assert_eq!(baseline(&file), Some(status("")));
}

#[test]
fn a_status_warning_in_a_live_editor_never_adds_a_prompt_to_the_baseline() {
    let content = status("") + PROMPT;
    let (seen, text) = while_an_editor_types(&content, "\nUnanswered", "\nTyped later\n", |file| {
        checkpoint(file, &status(""));
        let warning = warned(file, &anyhow::anyhow!("broken"));
        assert_eq!(baseline(file), Some(warning));
        clear(file);
        baseline(file)
    });
    assert_eq!(seen, Some(status("")));
    assert_eq!(text, status("") + "\nTyped later\n" + PROMPT);
}

#[test]
fn a_status_warning_keeps_a_prompt_typed_meanwhile_out_of_the_baseline() {
    let (_dir, file) = document(&status(""));
    checkpoint(&file, &status(""));
    let (changed, attempts) = racing(once(|text| text + PROMPT), || {
        crate::write_sync_status_with(&file, "warning")
    });
    assert!(changed.unwrap());
    assert_eq!(attempts, 2);
    assert_eq!(baseline(&file), Some(status("warning\n")));
    assert_eq!(read(&file), status("warning\n") + PROMPT);
}

#[test]
fn a_status_is_added_to_a_baseline_recorded_meanwhile() {
    let (_dir, file) = document(&(status("") + "\nAnswer\n" + PROMPT));
    checkpoint(&file, &status(""));
    BASELINE_WRITER.set(Some(Box::new(|file| {
        checkpoint(file, &(status("") + "\nAnswer\n"));
    })));
    assert!(crate::write_sync_status_with(&file, "warning").unwrap());
    assert_eq!(
        baseline(&file),
        Some(status("warning\n") + "\nAnswer\n"),
        "the answer stays seen and the prompt stays unseen"
    );
}

#[test]
fn a_status_another_writer_set_after_the_warning_is_not_replaced_in_the_baseline() {
    let (_dir, file) = document(&status(""));
    checkpoint(&file, &status(""));
    BASELINE_WRITER.set(Some(Box::new(|file| {
        std::fs::write(file, status("running\n")).unwrap();
        checkpoint(file, &status("running\n"));
    })));
    assert!(crate::write_sync_status_with(&file, "warning").unwrap());
    assert_eq!(baseline(&file), Some(status("running\n")));
}

#[test]
fn a_document_without_a_baseline_gets_none_from_its_status() {
    let (_dir, file) = document(&(status("") + PROMPT));
    assert!(crate::write_sync_status_with(&file, "warning").unwrap());
    assert_eq!(baseline(&file), None);
}

#[test]
fn clearing_the_warning_keeps_a_status_another_writer_set() {
    let warning = format!("{}\n", agent_doc_sync::SYNC_FRONTMATTER_STATUS_PREFIX);
    let (_dir, file) = document(&status(&warning));
    checkpoint(&file, &status(&warning));
    let theirs = status("running\n");
    let written = theirs.clone();
    let ((), attempts) = racing(once(move |_| written.clone()), || {
        crate::clear_frontmatter_status_with(&file, |message| panic!("{message}"))
    });
    assert_eq!(attempts, 1);
    assert_eq!(read(&file), theirs);
    assert_eq!(baseline(&file), Some(status(&warning)));
}

fn editor_text(file: &Path) -> String {
    match agent_doc_crdt_relay_io::current_text_for_file(file).unwrap() {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => text,
        other => panic!("expected the attached editor's text, got {other:?}"),
    }
}

/// Run `step` as [`while_an_editor_types`]. Returns the text `sync` continues
/// with and the editor's text.
fn run_while_an_editor_types(
    step: Step,
    content: &str,
    anchor: &'static str,
    typed: &'static str,
) -> (String, String) {
    while_an_editor_types(content, anchor, typed, |file| run(step, file).unwrap())
}

/// Run `sync` while a live editor holds the document. The editor types `typed`
/// before `anchor` between the first read and write. Returns the result and the
/// editor's text.
fn while_an_editor_types<T>(
    content: &str,
    anchor: &'static str,
    typed: &'static str,
    sync: impl FnOnce(&Path) -> T,
) -> (T, String) {
    const EDITOR: &str = "sync-race-editor";
    let (_dir, file) = document(content);
    agent_doc_crdt_relay_io::register_embedded_relay_route_for_file(&file).unwrap();
    agent_doc_reliable_sync_io::global_liveness_plane()
        .lock()
        .restore_liveness(&[agent_doc_reliable_sync_io::liveness::LivenessOp::Open {
            document_hash: agent_doc_hash::document_id_for_path(&file),
            pid: std::process::id().into(),
            tag: EDITOR.to_string(),
        }]);
    let (client_id, _) = agent_doc_crdt_relay_io::register_replica_for_file(&file, EDITOR)
        .unwrap()
        .expect("editor replica attaches");
    let done = Arc::new(AtomicBool::new(false));
    // The editor shows and saves each update it receives.
    let projector = std::thread::spawn({
        let (file, done) = (file.clone(), done.clone());
        move || {
            while !done.load(Ordering::SeqCst) {
                if let Ok(Some(pull)) =
                    agent_doc_crdt_relay_io::pull_replica_updates_for_file(&file, EDITOR)
                    && let Some(update) = pull.updates.last()
                {
                    agent_doc_crdt_relay_io::observe_replica_projection_for_file(
                        &file,
                        EDITOR,
                        &update.expected_content_hash,
                    )
                    .unwrap();
                    std::fs::write(&file, editor_text(&file)).unwrap();
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    });
    let (result, _) = racing(
        move |attempt, file| {
            if attempt == 1 && !typed.is_empty() {
                let text = editor_text(file);
                let at = text[..text.find(anchor).unwrap()].chars().count() as u32;
                agent_doc_crdt_relay_io::with_hub(file, |hub| {
                    hub.apply_local(client_id, at, 0, typed).unwrap();
                })
                .unwrap();
            }
        },
        || sync(&file),
    );
    done.store(true, Ordering::SeqCst);
    projector.join().unwrap();
    let text = editor_text(&file);
    agent_doc_crdt_relay_io::deregister_replica_for_file(&file, EDITOR).unwrap();
    (result, text)
}

#[test]
fn a_live_editor_receives_the_scaffold_of_its_empty_document() {
    let (synced, text) = run_while_an_editor_types(scaffold_if_empty, "", "", "");
    assert!(text.contains("<!-- agent:exchange"), "{text}");
    assert_eq!(synced, text);
}

#[test]
fn text_typed_into_an_empty_live_editor_gets_no_scaffold() {
    let (synced, text) = run_while_an_editor_types(scaffold_if_empty, "", "", "My notes");
    assert_eq!(text, "My notes");
    assert_eq!(synced, text);
}

#[test]
fn a_live_editor_receives_the_uuid_and_keeps_what_was_typed() {
    let (synced, text) =
        run_while_an_editor_types(record_missing_session, NO_SESSION, "Body.\n", "Typed. ");
    assert!(text.contains("Typed. Body.\n"), "{text}");
    assert!(session_id_from_content(&text).is_some(), "{text}");
    assert_eq!(synced, text);
}

#[test]
fn a_uuid_that_reached_a_live_editor_first_is_adopted() {
    let (synced, text) = run_while_an_editor_types(
        record_missing_session,
        NO_SESSION,
        "agent_doc_format:",
        "agent_doc_session: 38ba225e-ceae-4baa-aa17-8a7edec36148\n",
    );
    assert_eq!(text.matches("agent_doc_session:").count(), 1, "{text}");
    assert_eq!(session_id_from_content(&text).as_deref(), Some(OTHER));
    assert_eq!(synced, text);
}

#[test]
fn an_empty_document_with_typing_in_flight_gets_no_scaffold() {
    let (_dir, file) = document("");
    agent_doc_op_capture_io::record_editor_ops_retaining_with_lineage(
        &file,
        &agent_doc_hash::content_hash(""),
        vec![agent_doc_merge::crdt::EditorOp::Insert {
            offset: 0,
            text: "My notes".into(),
        }],
        Some(agent_doc_state_backbone::EditorOpBurstLineage {
            pre_hash: agent_doc_hash::content_hash(""),
            post_hash: agent_doc_hash::content_hash("My notes"),
        }),
    )
    .unwrap();
    let error = format!("{:#}", run(scaffold_if_empty, &file).unwrap_err());
    assert!(error.contains("still sending text"), "{error}");
    assert_eq!(read(&file), "");
}

/// One layout sync of three documents. A start scaffolds `adopted` first and
/// owns a pane under its UUID, and `contended` changes on every write attempt.
#[test]
#[ignore = "live tmux integration test; run `make tmux-ci`"]
fn a_layout_sync_binds_panes_only_under_the_uuid_the_document_holds() {
    use crate::sync::{ScopedCurrentDir, respawn_pane_as_document_owner};
    use agent_doc_session_registry_io::registration as sessions;

    let iso = agent_doc_tmux_io::isolated_test_tmux("sync-race");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let _cwd = ScopedCurrentDir::set(&root);
    std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
    std::fs::write(
        root.join(".agent-doc/config.toml"),
        "tmux_session = \"test\"\n",
    )
    .unwrap();
    let [healthy, adopted, contended] = ["healthy", "adopted", "contended"].map(|name| {
        let file = root.join(format!("{name}.md"));
        std::fs::write(&file, "").unwrap();
        file
    });
    const HEALTHY: &str = "8f0d8f5c-0f0e-4d53-9d55-4b1f0e6f3a11";
    std::fs::write(&healthy, set_session_id(NO_SESSION, HEALTHY).unwrap()).unwrap();
    std::fs::write(&contended, NO_SESSION).unwrap();

    let healthy_pane = iso.new_session("test", &root).unwrap();
    iso.raw_cmd(&["rename-window", "-t", "test:0", "agent-doc"])
        .unwrap();
    let adopted_pane = iso.split_window(&healthy_pane, &root, "-dh").unwrap();
    let window = iso.pane_window(&healthy_pane).unwrap();
    respawn_pane_as_document_owner(&iso, &healthy_pane, &root, &healthy);
    respawn_pane_as_document_owner(&iso, &adopted_pane, &root, &adopted);
    let register = {
        let (root, window) = (root.to_string_lossy().to_string(), window.clone());
        move |session: &str, pane: &str, pid: u32, file: &Path| {
            let file = file.to_string_lossy();
            sessions::register_full_with_cwd(session, pane, &file, pid, &window, &root).unwrap();
        }
    };
    let pid = |pane: &str| agent_doc_tmux_io::pane_pid(&iso, pane).unwrap();
    register(HEALTHY, &healthy_pane, pid(&healthy_pane), &healthy);

    let columns = [&healthy, &adopted, &contended].map(|file| file.to_string_lossy().to_string());
    let (result, attempts) = racing(
        {
            let (adopted, pane, pid) = (adopted.clone(), adopted_pane.clone(), pid(&adopted_pane));
            move |_, path| {
                if path == adopted {
                    std::fs::write(path, other_scaffold()).unwrap();
                    register(OTHER, &pane, pid, path);
                } else {
                    std::fs::write(path, read(path) + "note\n").unwrap();
                }
            }
        },
        || crate::sync::run_with_tmux(&columns, Some("test:agent-doc"), None, &iso),
    );
    result.unwrap();

    assert_eq!(read(&adopted), other_scaffold());
    let contended_text = read(&contended);
    assert_eq!(session_id_from_content(&contended_text), None);
    assert!(contended_text.starts_with(NO_SESSION), "{contended_text}");

    let visible = iso.list_window_panes("test:agent-doc").unwrap();
    assert!(visible.contains(&healthy_pane), "{visible:?}");
    assert!(visible.contains(&adopted_pane), "{visible:?}");
    let registry = agent_doc_session_registry_io::load_in(&root).unwrap();
    let mut bound: Vec<_> = registry
        .values()
        .map(|entry| (entry.session_id.as_str(), entry.pane.as_str()))
        .collect();
    bound.sort();
    let mut expected = vec![
        (HEALTHY, healthy_pane.as_str()),
        (OTHER, adopted_pane.as_str()),
    ];
    expected.sort();
    assert_eq!(bound, expected);
    assert!(attempts > 2, "both documents were contended: {attempts}");
}

/// The operator breaks the frontmatter, repairs it, and syncs each time.
#[test]
#[ignore = "live tmux integration test; run `make tmux-ci`"]
fn layout_syncs_over_broken_frontmatter_keep_an_unanswered_prompt() {
    let iso = agent_doc_tmux_io::isolated_test_tmux("sync-status");
    let (dir, file) = document(&(status("") + PROMPT));
    let root = dir.path().canonicalize().unwrap();
    let _cwd = crate::sync::ScopedCurrentDir::set(&root);
    std::fs::write(
        root.join(".agent-doc/config.toml"),
        "tmux_session = \"test\"\n",
    )
    .unwrap();
    checkpoint(&file, &status(""));
    // A full sync reads a document only when no live pane is bound to it yet.
    iso.new_session("test", &root).unwrap();
    iso.raw_cmd(&["rename-window", "-t", "test:0", "agent-doc"])
        .unwrap();

    let columns = [file.to_string_lossy().to_string()];
    let window = Some("test:agent-doc");
    let passive = || {
        crate::sync::run_layout_only_exact_visible_with_tmux_in_project_root(
            &root, &columns, window, None, &iso,
        )
        .unwrap();
    };
    // Starting the missing session fails here, after the document writes.
    let full = || drop(crate::sync::run_with_tmux(&columns, window, None, &iso));
    let edit = |from: &str, to: &str| {
        std::fs::write(&file, read(&file).replace(from, to)).unwrap();
    };
    const BROKEN: &str = "agent_doc_session: [test";

    edit("agent_doc_session: test", BROKEN);
    passive();
    assert_eq!(
        baseline(&file),
        Some(status("")),
        "a passive sync writes nothing"
    );
    full();
    assert!(read(&file).contains(agent_doc_sync::SYNC_FRONTMATTER_STATUS_PREFIX));
    let seen = baseline(&file).unwrap();
    assert!(seen.contains(agent_doc_sync::SYNC_FRONTMATTER_STATUS_PREFIX));
    assert!(!seen.contains(PROMPT), "{seen}");
    assert!(
        seen.starts_with("---\nagent_doc_session: test\n---\n"),
        "{seen}"
    );

    edit(BROKEN, "agent_doc_session: test");
    full();
    assert_eq!(read(&file), status("") + PROMPT);
    assert_eq!(baseline(&file), Some(status("")));
}
