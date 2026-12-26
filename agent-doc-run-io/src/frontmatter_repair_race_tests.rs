//! `#q-bac3b852093b`: the frontmatter repair before a start or a run against a
//! writer that lands between its read and its write, on closed documents and on
//! a document held by an embedded live editor replica.

use super::*;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

type ConcurrentWriter = Box<dyn FnMut(usize, &Path)>;

thread_local! {
    static CONCURRENT_WRITER: std::cell::RefCell<Option<(usize, ConcurrentWriter)>> =
        const { std::cell::RefCell::new(None) };
}

/// Called by `repair_document_frontmatter_on_disk` between its read and its
/// write.
pub(super) fn run_concurrent_writer(file: &Path) {
    CONCURRENT_WRITER.with(|slot| {
        if let Some((attempts, writer)) = slot.borrow_mut().as_mut() {
            *attempts += 1;
            writer(*attempts, file);
        }
    });
}

/// Repair `file` with `writer` racing each write; also returns the attempts.
fn repair_racing(file: &Path, writer: impl FnMut(usize, &Path) + 'static) -> (Result<bool>, usize) {
    CONCURRENT_WRITER.with(|slot| *slot.borrow_mut() = Some((0, Box::new(writer))));
    let result = repair_document_frontmatter_on_disk(file);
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

const TAB_INDENTED: &str =
    "---\nagent_doc_session: repair-race\nagent_doc_stream:\n\tinterval: 200\n---\n\nBody.\n";
const TAB_REPAIRED: &str =
    "---\nagent_doc_session: repair-race\nagent_doc_stream:\n  interval: 200\n---\n\nBody.\n";
const PREFIXED_DELIMITER: &str =
    "---\nagent_doc_session: repair-race\nagent: codex\n9---\n\nBody.\n";
const VALID: &str = "---\nagent_doc_session: repair-race\nagent: codex\n---\n\nBody.\n";

fn document(content: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
    let file = dir.path().join("session.md");
    std::fs::write(&file, content).unwrap();
    let file = file.canonicalize().unwrap();
    (dir, file)
}

fn ops_log(dir: &tempfile::TempDir) -> String {
    std::fs::read_to_string(dir.path().join(".agent-doc/logs/ops.log")).unwrap_or_default()
}

#[test]
fn a_change_made_during_the_repair_is_kept() {
    for damaged in [TAB_INDENTED, PREFIXED_DELIMITER] {
        let (_dir, file) = document(damaged);
        let (repaired, attempts) = repair_racing(&file, once(|text| text + "\nconcurrent note\n"));
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("concurrent note\n"), "{text}");
        assert!(frontmatter::parse(&text).is_ok(), "{text}");
        assert!(repaired.unwrap());
        assert_eq!(attempts, 2);
    }
}

#[test]
fn a_repair_another_writer_already_made_is_left_alone() {
    const OTHER: &str = "---\nagent_doc_session: repair-race\nagent: claude\n---\n\nBody.\n";
    for damaged in [TAB_INDENTED, PREFIXED_DELIMITER] {
        let (_dir, file) = document(damaged);
        let (repaired, attempts) = repair_racing(&file, once(|_| OTHER.to_string()));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), OTHER);
        assert!(!repaired.unwrap(), "this repair wrote nothing");
        assert_eq!(attempts, 1);
    }
}

#[test]
fn a_repair_that_always_loses_writes_nothing_and_is_logged() {
    let (dir, file) = document(TAB_INDENTED);
    let (repaired, attempts) = repair_racing(&file, |attempt, path| {
        let text = std::fs::read_to_string(path).unwrap();
        std::fs::write(path, format!("{text}note {attempt}\n")).unwrap();
    });
    let expected = (1..=attempts).fold(TAB_INDENTED.to_string(), |text, n| {
        format!("{text}note {n}\n")
    });
    assert_eq!(std::fs::read_to_string(&file).unwrap(), expected);
    let error = format!("{:#}", repaired.unwrap_err());
    assert!(error.contains("Nothing was written"), "{error}");
    let log = ops_log(&dir);
    assert!(log.contains("frontmatter_repair_failed "), "{log}");
}

#[cfg(unix)]
#[test]
fn a_failed_repair_write_is_logged() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, file) = document(TAB_INDENTED);
    let set_mode =
        |mode| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    set_mode(0o555);
    let writable_anyway = std::fs::write(dir.path().join("probe"), "").is_ok();
    let repaired = repair_document_frontmatter_on_disk(&file);
    set_mode(0o755);
    if writable_anyway {
        return; // root ignores the directory mode
    }
    assert!(repaired.is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), TAB_INDENTED);
    let log = ops_log(&dir);
    assert!(log.contains("frontmatter_repair_failed "), "{log}");
}

#[test]
fn structural_damage_does_not_stop_the_repair() {
    let damaged = format!("{TAB_INDENTED}\n<!-- agent:exchange -->\nunclosed\n");
    let (_dir, file) = document(&damaged);
    assert!(repair_document_frontmatter_on_disk(&file).unwrap());
    let text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(text, damaged.replace(TAB_INDENTED, TAB_REPAIRED));
}

fn editor_text(file: &Path) -> String {
    match agent_doc_crdt_relay_io::current_text_for_file(file).unwrap() {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => text,
        other => panic!("expected the attached editor's text, got {other:?}"),
    }
}

/// Repair a document that a live editor opened as `opened` and then changed to
/// `unsaved` without saving. The editor types `typed` before `anchor` between
/// the first read and write. Returns the result and the editor's final text.
fn repair_while_an_editor_types(
    opened: &str,
    unsaved: Option<(&str, &str)>,
    typed: Option<(&'static str, &'static str)>,
) -> (Result<bool>, String) {
    const EDITOR: &str = "repair-race-editor";
    let (_dir, file) = document(opened);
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
    let insert = move |file: &Path, anchor: &str, typed: &str| {
        let text = editor_text(file);
        let at = text[..text.find(anchor).unwrap()].chars().count() as u32;
        agent_doc_crdt_relay_io::with_hub(file, |hub| {
            hub.apply_local(client_id, at, 0, typed).unwrap();
        })
        .unwrap();
    };
    if let Some((anchor, typed)) = unsaved {
        insert(&file, anchor, typed);
    }
    let done = Arc::new(AtomicBool::new(false));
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
    let (result, _) = repair_racing(&file, move |attempt, file| {
        if attempt == 1
            && let Some((anchor, typed)) = typed
        {
            insert(file, anchor, typed);
        }
    });
    done.store(true, Ordering::SeqCst);
    projector.join().unwrap();
    let text = editor_text(&file);
    agent_doc_crdt_relay_io::deregister_replica_for_file(&file, EDITOR).unwrap();
    (result, text)
}

#[test]
fn unsaved_damage_in_a_live_editor_is_repaired_over_a_valid_file() {
    let (repaired, text) = repair_while_an_editor_types(VALID, Some(("---\n\nBody", "9")), None);
    assert!(
        repaired.unwrap_or_else(|error| panic!("{error:#}\n{text}")),
        "{text}"
    );
    assert_eq!(text, VALID);
}

#[test]
fn typing_in_a_live_editor_during_the_repair_is_kept() {
    for (damaged, valid) in [(PREFIXED_DELIMITER, VALID), (TAB_INDENTED, TAB_REPAIRED)] {
        let (repaired, text) =
            repair_while_an_editor_types(damaged, None, Some(("Body.\n", "Typed. ")));
        assert!(
            repaired.unwrap_or_else(|error| panic!("{error:#}\n{text}")),
            "{text}"
        );
        assert_eq!(text, valid.replace("Body.", "Typed. Body."));
    }
}

#[test]
fn a_frontmatter_change_in_a_live_editor_during_the_repair_is_kept() {
    for (damaged, valid) in [(PREFIXED_DELIMITER, VALID), (TAB_INDENTED, TAB_REPAIRED)] {
        let (repaired, text) = repair_while_an_editor_types(
            damaged,
            None,
            Some(("agent_doc_session:", "queue: go\n")),
        );
        assert!(
            repaired.unwrap_or_else(|error| panic!("{error:#}\n{text}")),
            "{text}"
        );
        assert_eq!(text, valid.replacen("---\n", "---\nqueue: go\n", 1));
    }
}
