//! `#q-6d8e84ff9cf4`: recording a missing session UUID against a writer that
//! lands between the read and the write, on closed documents and on a document
//! held by an embedded live editor replica.

use crate::session_identity::ensure_session_uuid_for_formatted_document;
use agent_doc_frontmatter::frontmatter::{session_id_from_content, set_session_id};
use agent_doc_frontmatter_io::session::EnsureFormattedSessionResult;
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

type ConcurrentWriter = Box<dyn FnMut(usize, &Path)>;

thread_local! {
    static CONCURRENT_WRITER: std::cell::RefCell<Option<(usize, ConcurrentWriter)>> =
        const { std::cell::RefCell::new(None) };
}

/// Called between the read a UUID is derived from and its write.
pub(super) fn run_concurrent_writer(file: &Path) {
    CONCURRENT_WRITER.with(|slot| {
        if let Some((attempts, writer)) = slot.borrow_mut().as_mut() {
            *attempts += 1;
            writer(*attempts, file);
        }
    });
}

/// Record a UUID with `writer` racing each write; also returns the attempts.
fn racing(
    file: &Path,
    writer: impl FnMut(usize, &Path) + 'static,
) -> (Result<EnsureFormattedSessionResult>, usize) {
    CONCURRENT_WRITER.with(|slot| *slot.borrow_mut() = Some((0, Box::new(writer))));
    let result = ensure_session_uuid_for_formatted_document(file);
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

#[test]
fn a_change_made_while_the_uuid_is_recorded_is_kept() {
    let (_dir, file) = document(NO_SESSION);
    let (result, attempts) = racing(&file, once(|text| text + "\nconcurrent note\n"));
    let result = result.unwrap();
    let text = read(&file);
    assert!(text.contains("concurrent note\n"), "{text}");
    assert!(result.assigned);
    assert!(result.session_id.is_some());
    assert_eq!(session_id_from_content(&text), result.session_id);
    assert_eq!(attempts, 2);
}

#[test]
fn a_uuid_another_writer_recorded_first_is_adopted() {
    let (_dir, file) = document(NO_SESSION);
    let (result, attempts) = racing(&file, once(|text| set_session_id(&text, OTHER).unwrap()));
    let result = result.unwrap();
    assert!(!result.assigned);
    assert_eq!(result.session_id.as_deref(), Some(OTHER));
    assert_eq!(
        session_id_from_content(&read(&file)).as_deref(),
        Some(OTHER)
    );
    assert_eq!(attempts, 1, "the recorded session needs no second write");
}

#[test]
fn recording_that_always_loses_stops_and_writes_nothing() {
    let (_dir, file) = document(NO_SESSION);
    let (result, attempts) = racing(&file, |attempt, path| {
        std::fs::write(path, format!("{}note {attempt}\n", read(path))).unwrap();
    });
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("Nothing was written"), "{error}");
    let expected = (1..=attempts).fold(NO_SESSION.to_string(), |text, n| {
        format!("{text}note {n}\n")
    });
    assert_eq!(read(&file), expected);
}

#[test]
fn only_a_formatted_document_without_a_session_is_written() {
    let recorded = format!("---\nagent_doc_session: {OTHER}\nagent_doc_format: template\n---\nb\n");
    for (content, session_id) in [
        (recorded.as_str(), Some(OTHER)),
        ("---\ntitle: notes\n---\nbody\n", None),
        ("---\nagent_doc_format: [broken\n---\nbody\n", None),
    ] {
        let (_dir, file) = document(content);
        let result = ensure_session_uuid_for_formatted_document(&file).unwrap();
        assert!(!result.assigned, "{content}");
        assert_eq!(result.session_id.as_deref(), session_id, "{content}");
        assert_eq!(read(&file), content);
    }
    let missing = ensure_session_uuid_for_formatted_document(Path::new("/nonexistent/a.md"));
    assert!(!missing.unwrap().assigned);
}

#[test]
fn structural_damage_does_not_stop_the_uuid() {
    let (_dir, file) = document(&format!(
        "{NO_SESSION}\n<!-- agent:exchange -->\nunclosed\n"
    ));
    let result = ensure_session_uuid_for_formatted_document(&file).unwrap();
    assert!(result.assigned);
    assert_eq!(session_id_from_content(&read(&file)), result.session_id);
}

#[cfg(unix)]
#[test]
fn the_mode_and_a_symlink_to_the_document_are_kept() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, file) = document(NO_SESSION);
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
    let link = dir.path().join("link.md");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    let result = ensure_session_uuid_for_formatted_document(&link).unwrap();
    assert!(result.assigned);
    assert!(link.symlink_metadata().unwrap().is_symlink());
    assert_eq!(session_id_from_content(&read(&file)), result.session_id);
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o640);
}

fn editor_text(file: &Path) -> String {
    match agent_doc_crdt_relay_io::current_text_for_file(file).unwrap() {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => text,
        other => panic!("expected the attached editor's text, got {other:?}"),
    }
}

/// Record a UUID while a live editor holds the document and types `typed`
/// before `anchor` between the first read and write. Also returns the editor's
/// text.
fn record_while_an_editor_types(
    anchor: &'static str,
    typed: &'static str,
) -> (EnsureFormattedSessionResult, String) {
    const EDITOR: &str = "init-race-editor";
    let (_dir, file) = document(NO_SESSION);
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
    let (result, _) = racing(&file, move |attempt, file| {
        if attempt == 1 {
            let text = editor_text(file);
            let at = text[..text.find(anchor).unwrap()].chars().count() as u32;
            agent_doc_crdt_relay_io::with_hub(file, |hub| {
                hub.apply_local(client_id, at, 0, typed).unwrap();
            })
            .unwrap();
        }
    });
    done.store(true, Ordering::SeqCst);
    projector.join().unwrap();
    let text = editor_text(&file);
    agent_doc_crdt_relay_io::deregister_replica_for_file(&file, EDITOR).unwrap();
    (
        result.unwrap_or_else(|error| panic!("{error:#}\n{text}")),
        text,
    )
}

#[test]
fn a_live_editor_receives_the_uuid_and_keeps_what_was_typed() {
    let (result, text) = record_while_an_editor_types("Body.\n", "Typed. ");
    assert!(text.contains("Typed. Body.\n"), "{text}");
    assert!(result.assigned);
    assert_eq!(session_id_from_content(&text), result.session_id);
}

#[test]
fn a_uuid_that_reached_a_live_editor_first_is_adopted() {
    let (result, text) = record_while_an_editor_types(
        "agent_doc_format:",
        "agent_doc_session: 38ba225e-ceae-4baa-aa17-8a7edec36148\n",
    );
    assert_eq!(text.matches("agent_doc_session:").count(), 1, "{text}");
    assert!(!result.assigned);
    assert_eq!(result.session_id.as_deref(), Some(OTHER));
    assert_eq!(session_id_from_content(&text).as_deref(), Some(OTHER));
}
