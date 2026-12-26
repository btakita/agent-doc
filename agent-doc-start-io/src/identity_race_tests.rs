//! `#q-05743df60840`: a start that records a session UUID against a writer that
//! lands between its read and its write, on closed documents and on a document
//! held by an embedded live editor replica.

use super::*;

type ConcurrentWriter = Box<dyn FnMut(usize, &Path)>;

thread_local! {
    static CONCURRENT_WRITER: std::cell::RefCell<Option<(usize, ConcurrentWriter)>> =
        const { std::cell::RefCell::new(None) };
}

/// Called by `admit_start_document` between its read and its write.
pub(super) fn run_concurrent_writer(file: &Path) {
    CONCURRENT_WRITER.with(|slot| {
        if let Some((attempts, writer)) = slot.borrow_mut().as_mut() {
            *attempts += 1;
            writer(*attempts, file);
        }
    });
}

/// Run `start` with `writer` racing each write; also returns the attempts.
fn racing<T>(writer: impl FnMut(usize, &Path) + 'static, start: impl FnOnce() -> T) -> (T, usize) {
    CONCURRENT_WRITER.with(|slot| *slot.borrow_mut() = Some((0, Box::new(writer))));
    let result = start();
    let (attempts, _) = CONCURRENT_WRITER
        .with(|slot| slot.borrow_mut().take())
        .unwrap();
    (result, attempts)
}

/// Change the file on disk once, during the first attempt.
fn once(edit: impl Fn(String) -> String + 'static) -> impl FnMut(usize, &Path) + 'static {
    move |attempt, path| {
        if attempt == 1 {
            let text = std::fs::read_to_string(path).unwrap();
            std::fs::write(path, edit(text)).unwrap();
        }
    }
}

const NO_SESSION: &str = "---\nagent_doc_format: template\n---\n\n# Session\n\nBody.\n";

fn unidentified_document(content: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
    let file = dir.path().join("session.md");
    std::fs::write(&file, content).unwrap();
    let file = file.canonicalize().unwrap();
    (dir, file)
}

fn admit_new_session(root: &Path, file: &Path) -> Result<AdmittedStartDocument> {
    admit_start_document(
        file,
        StartRuntimeAdmission::NewSession,
        |content, session_id| {
            resolve_start_session_identity_with_publisher(
                root,
                file,
                content,
                session_id,
                agent_doc_controller_io::project_controller::append_state_event_for_test,
            )
        },
    )
}

#[test]
fn tmux_start_keeps_a_change_made_while_it_records_the_session() {
    let (_dir, file) = unidentified_document(NO_SESSION);
    let (result, attempts) = racing(once(|text| text + "\nconcurrent note\n"), || {
        prepare_start_document_for_tmux_bootstrap(&file)
    });
    result.unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("concurrent note\n"), "{text}");
    assert!(frontmatter::session_id_from_content(&text).is_some());
    assert_eq!(attempts, 2);
}

#[test]
fn start_admission_keeps_a_change_made_while_it_records_the_session() {
    let (dir, file) = unidentified_document(NO_SESSION);
    let (admitted, attempts) = racing(once(|text| text + "\nconcurrent note\n"), || {
        admit_new_session(dir.path(), &file)
    });
    let admitted = admitted.unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("concurrent note\n"), "{text}");
    assert_eq!(admitted.identity.content, text);
    assert!(admitted.assigned_missing_session_uuid);
    assert_eq!(
        frontmatter::session_id_from_content(&text),
        Some(admitted.identity.session_id)
    );
    assert_eq!(attempts, 2);
}

#[test]
fn start_admission_adopts_the_session_another_start_recorded() {
    const OTHER: &str = "38ba225e-ceae-4baa-aa17-8a7edec36148";
    let (dir, file) = unidentified_document(NO_SESSION);
    let (admitted, attempts) = racing(
        once(|text| frontmatter::set_session_id(&text, OTHER).unwrap()),
        || admit_new_session(dir.path(), &file),
    );
    let admitted = admitted.unwrap();
    assert_eq!(admitted.identity.session_id, OTHER);
    assert!(admitted.identity.rekey.is_none());
    assert!(!admitted.assigned_missing_session_uuid);
    assert_eq!(
        frontmatter::session_id_from_content(&std::fs::read_to_string(&file).unwrap()).as_deref(),
        Some(OTHER)
    );
    assert_eq!(attempts, 1, "the recorded session needs no second write");
}

#[test]
fn a_start_that_always_loses_stops_trying_and_writes_nothing() {
    let always = |attempt: usize, path: &Path| {
        let text = std::fs::read_to_string(path).unwrap();
        std::fs::write(path, format!("{text}note {attempt}\n")).unwrap();
    };
    let expected = |attempts: usize| {
        (1..=attempts).fold(NO_SESSION.to_string(), |text, n| {
            format!("{text}note {n}\n")
        })
    };

    // The pass outside tmux leaves the identity to the start in the pane.
    let (_dir, file) = unidentified_document(NO_SESSION);
    let (result, attempts) = racing(always, || prepare_start_document_for_tmux_bootstrap(&file));
    result.unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected(attempts));

    // The start in the pane has no identity to run under, so it stops.
    let (dir, file) = unidentified_document(NO_SESSION);
    let (result, attempts) = racing(always, || admit_new_session(dir.path(), &file));
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("Nothing was written"), "{error}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected(attempts));
}

#[test]
fn structural_damage_does_not_stop_a_start_from_recording_its_session() {
    let damaged = format!("{NO_SESSION}\n<!-- agent:exchange -->\nunclosed\n");
    assert!(
        agent_doc_document_realtime_io::atomic_write_rebased_through_authority(
            Path::new("/nonexistent/session.md"),
            &damaged,
            &damaged,
            "test",
        )
        .is_err(),
        "the fixture must be damaged"
    );
    let (_dir, file) = unidentified_document(&damaged);
    prepare_start_document_for_tmux_bootstrap(&file).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(frontmatter::session_id_from_content(&text).is_some());
}

/// `#q-bac3b852093b`: both start passes ignore a failed frontmatter repair, so
/// the repair has to land on a damaged document before the identity does.
#[test]
fn damaged_frontmatter_does_not_stop_a_start_from_recording_its_session() {
    let damaged = "---\nagent_doc_format: template\nagent_doc_stream:\n\tinterval: 200\n---\n\n\
                   Body.\n\n<!-- agent:exchange -->\nunclosed\n";
    let (_dir, file) = unidentified_document(damaged);
    prepare_start_document_for_tmux_bootstrap(&file).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(frontmatter::parse(&text).is_ok(), "{text}");
    assert!(frontmatter::session_id_from_content(&text).is_some());
    assert!(
        text.contains("<!-- agent:exchange -->\nunclosed\n"),
        "{text}"
    );
}

fn editor_text(file: &Path) -> String {
    match agent_doc_crdt_relay_io::current_text_for_file(file).unwrap() {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => text,
        other => panic!("expected the attached editor's text, got {other:?}"),
    }
}

/// Admit a start while a live editor holds the document and types `typed`
/// before `anchor` between the first read and write.
fn admit_while_an_editor_types(
    anchor: &'static str,
    typed: &'static str,
) -> (Result<AdmittedStartDocument>, String) {
    use std::sync::atomic::{AtomicBool, Ordering};
    const EDITOR: &str = "start-race-editor";
    let (dir, file) = unidentified_document(NO_SESSION);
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
    let done = std::sync::Arc::new(AtomicBool::new(false));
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
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    let (result, _) = racing(
        move |attempt, file| {
            if attempt == 1 {
                let text = editor_text(file);
                let at = text[..text.find(anchor).unwrap()].chars().count() as u32;
                agent_doc_crdt_relay_io::with_hub(file, |hub| {
                    hub.apply_local(client_id, at, 0, typed).unwrap();
                })
                .unwrap();
            }
        },
        || admit_new_session(dir.path(), &file),
    );
    done.store(true, Ordering::SeqCst);
    projector.join().unwrap();
    let text = editor_text(&file);
    agent_doc_crdt_relay_io::deregister_replica_for_file(&file, EDITOR).unwrap();
    (result, text)
}

#[test]
fn typing_in_a_live_editor_neither_stops_a_start_nor_is_lost() {
    let (admitted, text) = admit_while_an_editor_types("Body.\n", "Typed. ");
    let admitted = admitted.unwrap_or_else(|error| panic!("{error:#}\n{text}"));
    assert!(text.contains("Typed. Body.\n"), "{text}");
    assert_eq!(
        frontmatter::session_id_from_content(&text),
        Some(admitted.identity.session_id)
    );
}

#[test]
fn start_adopts_a_session_that_reached_a_live_editor_first() {
    let (admitted, text) = admit_while_an_editor_types(
        "agent_doc_format:",
        "agent: codex\nagent_doc_session: 38ba225e-ceae-4baa-aa17-8a7edec36148\n",
    );
    let admitted = admitted.unwrap_or_else(|error| panic!("{error:#}\n{text}"));
    assert_eq!(text.matches("agent_doc_session:").count(), 1, "{text}");
    assert!(text.contains("agent: codex\n"), "{text}");
    assert_eq!(
        admitted.identity.session_id, "38ba225e-ceae-4baa-aa17-8a7edec36148",
        "{text}"
    );
    assert_eq!(
        frontmatter::session_id_from_content(&text),
        Some(admitted.identity.session_id)
    );
}
