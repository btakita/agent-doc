//! `#q-6d8e84ff9cf4`: a claim against a writer that lands between its read and
//! its write, on closed documents and on a document held by an embedded live
//! editor replica. Each claim provisions a new pane through a recording effect,
//! so no test reaches a tmux server.

use super::*;
use agent_doc_document::claim_scaffold::render_empty_template_scaffold;
use agent_doc_frontmatter::frontmatter::{session_id_from_content, set_session_id};
use agent_doc_frontmatter::workspace_access::{Principal, SessionOwnerUpdate};
use agent_doc_project_config_io::workspace_access;
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

type ConcurrentWriter = Box<dyn FnMut(usize, &Path)>;

thread_local! {
    static CONCURRENT_WRITER: RefCell<Option<(usize, ConcurrentWriter)>> =
        const { RefCell::new(None) };
}

/// Called between the read a claim derives its write from and that write.
pub(super) fn run_concurrent_writer(file: &Path) {
    CONCURRENT_WRITER.with(|slot| {
        if let Some((attempts, writer)) = slot.borrow_mut().as_mut() {
            *attempts += 1;
            writer(*attempts, file);
        }
    });
}

/// Records the session UUID each new pane is started under.
#[derive(Default)]
struct RecordingPanes {
    sessions: RefCell<Vec<String>>,
}

impl ClaimRuntimeEffects for RecordingPanes {
    fn ensure_session_uuid(&self, _file: &Path) -> Result<EnsureFormattedSessionResult> {
        unreachable!("a claim that provisions a pane leaves this to its start")
    }

    fn commit(&self, _file: &Path) -> Result<bool> {
        Ok(false)
    }

    fn provision_pane(
        &self,
        _tmux: &tmux_router::Tmux,
        _file: &Path,
        session_id: &str,
        _file_path: &str,
        _context_session: Option<&str>,
        _col_args: &[String],
    ) -> Result<String> {
        self.sessions.borrow_mut().push(session_id.to_string());
        Ok("%new".to_string())
    }
}

struct Claimed {
    result: Result<()>,
    /// How many times the claim got as far as its write.
    writes: usize,
    /// The session UUIDs panes were started under.
    panes: Vec<String>,
}

/// Claim `file` for a new pane with `writer` racing each write.
fn claim_racing(file: &Path, writer: impl FnMut(usize, &Path) + 'static) -> Claimed {
    CONCURRENT_WRITER.with(|slot| *slot.borrow_mut() = Some((0, Box::new(writer))));
    let effects = RecordingPanes::default();
    let options = ClaimOptions {
        new_pane: true,
        ..ClaimOptions::default()
    };
    let result = run(file, options, &effects);
    let (writes, _) = CONCURRENT_WRITER
        .with(|slot| slot.borrow_mut().take())
        .unwrap();
    Claimed {
        result,
        writes,
        panes: effects.sessions.into_inner(),
    }
}

/// Change the file on disk once, during the first attempt.
fn once(edit: impl Fn(String) -> String + 'static) -> impl FnMut(usize, &Path) + 'static {
    move |attempt, path| {
        if attempt == 1 {
            std::fs::write(path, edit(read(path))).unwrap();
        }
    }
}

const OTHER: &str = "38ba225e-ceae-4baa-aa17-8a7edec36148";
const NO_COMPONENTS: &str = "---\nagent_doc_session: 38ba225e-ceae-4baa-aa17-8a7edec36148\nagent_doc_format: template\n---\n\nBody.\n";
/// One document for each thing a claim can add.
const INCOMPLETE: [&str; 4] = [
    "Body.\n",
    "---\nagent_doc_format: template\n---\n\nBody.\n",
    "---\nagent_doc_session: 38ba225e-ceae-4baa-aa17-8a7edec36148\n---\n\nBody.\n",
    NO_COMPONENTS,
];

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

fn baseline(file: &Path) -> Option<String> {
    agent_doc_snapshot_io::load_document_baseline(file).unwrap()
}

/// The document is complete once, and the pane runs under its session UUID.
fn assert_claimed(text: &str, claimed: &Claimed) {
    if let Err(error) = &claimed.result {
        panic!("{error:#}\n{text}");
    }
    let session_id = session_id_from_content(text).expect("the document has a session UUID");
    assert_eq!(claimed.panes, [session_id], "{text}");
    for once in [
        "agent_doc_session:",
        "agent_doc_format:",
        "<!-- agent:status ",
        "<!-- agent:exchange ",
    ] {
        assert_eq!(text.matches(once).count(), 1, "{once}\n{text}");
    }
}

#[test]
fn everything_a_document_lacks_is_one_write() {
    for content in INCOMPLETE.into_iter().chain([""]) {
        let (_dir, file) = document(content);
        let claimed = claim_racing(&file, |_, _| {});
        assert_claimed(&read(&file), &claimed);
        assert_eq!(claimed.writes, 1, "{content}");
    }
}

#[test]
fn a_complete_document_is_not_written() {
    let content = render_empty_template_scaffold(OTHER);
    let (_dir, file) = document(&content);
    let claimed = claim_racing(&file, |_, _| {});
    assert_claimed(&read(&file), &claimed);
    assert_eq!(claimed.writes, 0);
    assert_eq!(read(&file), content);
}

#[test]
fn text_added_while_a_claim_runs_is_kept() {
    for content in INCOMPLETE {
        let (_dir, file) = document(content);
        let claimed = claim_racing(&file, once(|text| text + "\nconcurrent note\n"));
        let text = read(&file);
        assert_claimed(&text, &claimed);
        assert!(text.contains("Body.\n\nconcurrent note\n"), "{text}");
        assert_eq!(claimed.writes, 2, "{content}");
    }
}

#[test]
fn an_empty_scaffold_is_never_written_over_new_content() {
    let (_dir, file) = document("");
    let claimed = claim_racing(&file, once(|_| "# Plan\n\nconcurrent note\n".to_string()));
    let text = read(&file);
    assert_claimed(&text, &claimed);
    assert!(text.contains("# Plan\n\nconcurrent note\n"), "{text}");
    assert!(!text.contains("# Session"), "{text}");
    assert_eq!(
        baseline(&file),
        None,
        "text that was not scaffolded is not a baseline"
    );
}

#[test]
fn an_empty_scaffold_is_the_baseline_it_landed() {
    let (_dir, file) = document("\n");
    let claimed = claim_racing(&file, |_, _| {});
    assert_claimed(&read(&file), &claimed);
    assert_eq!(baseline(&file), Some(read(&file)));
}

#[test]
fn a_session_another_writer_recorded_first_is_adopted() {
    for content in &INCOMPLETE[..2] {
        let (_dir, file) = document(content);
        let claimed = claim_racing(&file, once(|text| set_session_id(&text, OTHER).unwrap()));
        assert_claimed(&read(&file), &claimed);
        assert_eq!(claimed.panes, [OTHER]);
    }
}

#[test]
fn a_claim_that_lands_after_another_claim_adds_nothing() {
    let (_dir, file) = document("");
    let scaffold = render_empty_template_scaffold(OTHER);
    let claimed = claim_racing(&file, {
        let scaffold = scaffold.clone();
        once(move |_| scaffold.clone())
    });
    assert_eq!(read(&file), scaffold);
    assert_claimed(&scaffold, &claimed);
    assert_eq!(claimed.writes, 1, "the landed claim needs no second write");
}

#[test]
fn a_claim_that_always_loses_stops_and_leaves_nothing_behind() {
    for content in INCOMPLETE {
        let (dir, file) = document(content);
        // A member holds the session. Only a claim that lands takes it back.
        let store = file.parent().unwrap();
        let key = tmux_router::registry::canonical_registry_key_in(store, &file.to_string_lossy());
        let member = SessionOwnerUpdate::Record(Principal::os_user(4242));
        workspace_access::update_session_owner(store, &key, member).unwrap();
        let owners = read(&workspace_access::session_owners_path(store));

        let claimed = claim_racing(&file, |attempt, path| {
            std::fs::write(path, format!("{}note {attempt}\n", read(path))).unwrap();
        });

        let error = format!("{:#}", claimed.result.unwrap_err());
        assert!(error.contains("claim was not applied to"), "{error}");
        assert!(error.contains("Nothing was written"), "{error}");
        assert!(claimed.writes > 1);
        let expected =
            (1..=claimed.writes).fold(content.to_string(), |text, n| format!("{text}note {n}\n"));
        assert_eq!(read(&file), expected);
        assert!(claimed.panes.is_empty(), "no pane is started");
        assert_eq!(baseline(&file), None);
        assert!(!dir.path().join(".agent-doc/config.toml").exists());
        assert!(
            agent_doc_session_registry_io::load_existing_in(store)
                .unwrap()
                .is_empty()
        );
        assert_eq!(read(&workspace_access::session_owners_path(store)), owners);

        // The same claim succeeds once the other writer is done.
        let claimed = claim_racing(&file, |_, _| {});
        assert_claimed(&read(&file), &claimed);
        assert!(!read(&workspace_access::session_owners_path(store)).contains("session.md"));
    }
}

#[test]
fn a_document_whose_pane_is_taken_gets_its_identity_only() {
    let (_dir, file) = document("Body.\n");
    let document = provision_document(&file, ProvisionExtent::Identity).unwrap();
    let text = read(&file);
    assert_eq!(text, document.content);
    assert_eq!(session_id_from_content(&text), Some(document.session_id));
    assert!(!text.contains("agent_doc_format:"), "{text}");
    assert!(!text.contains("<!-- agent:"), "{text}");
}

#[test]
fn structural_damage_does_not_stop_a_claim() {
    let (_dir, file) = document("Body.\n\n<!-- agent:notes -->\nunclosed\n");
    let claimed = claim_racing(&file, |_, _| {});
    let text = read(&file);
    assert_claimed(&text, &claimed);
    assert!(text.contains("<!-- agent:notes -->\nunclosed\n"), "{text}");
}

fn editor_text(file: &Path) -> String {
    match agent_doc_crdt_relay_io::current_text_for_file(file).unwrap() {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => text,
        other => panic!("expected the attached editor's text, got {other:?}"),
    }
}

/// Claim a document that a live editor holds, while it types `typed` before
/// `anchor` during the attempts `types_during` names. Also returns the editor's
/// text and the baseline.
fn claim_while_an_editor_types(
    content: &str,
    anchor: &'static str,
    typed: &'static str,
    types_during: fn(usize) -> bool,
) -> (Claimed, String, Option<String>) {
    const EDITOR: &str = "claim-race-editor";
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
    let claimed = claim_racing(&file, move |attempt, file| {
        if types_during(attempt) {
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
    let baseline = baseline(&file);
    agent_doc_crdt_relay_io::deregister_replica_for_file(&file, EDITOR).unwrap();
    (claimed, text, baseline)
}

fn first(attempt: usize) -> bool {
    attempt == 1
}

#[test]
fn a_live_editor_receives_the_claim_and_keeps_what_was_typed() {
    for content in INCOMPLETE {
        let (claimed, text, _) = claim_while_an_editor_types(content, "Body.\n", "Typed. ", first);
        assert_claimed(&text, &claimed);
        assert!(text.contains("Typed. Body.\n"), "{text}");
    }
}

#[test]
fn an_empty_live_editor_receives_the_scaffold() {
    let (claimed, text, baseline) = claim_while_an_editor_types("", "", "", |_| false);
    assert_claimed(&text, &claimed);
    assert_eq!(baseline, Some(text));
}

#[test]
fn typing_in_an_empty_live_editor_stops_the_empty_scaffold() {
    let (claimed, text, baseline) =
        claim_while_an_editor_types("", "", "# Plan\n\nTyped.\n", first);
    assert_claimed(&text, &claimed);
    assert!(text.contains("# Plan\n\nTyped.\n"), "{text}");
    assert!(!text.contains("# Session"), "{text}");
    assert_eq!(baseline, None);
}

#[test]
fn a_session_that_reached_a_live_editor_first_is_adopted() {
    let (claimed, text, _) = claim_while_an_editor_types(
        INCOMPLETE[1],
        "agent_doc_format:",
        "agent_doc_session: 38ba225e-ceae-4baa-aa17-8a7edec36148\n",
        first,
    );
    assert_claimed(&text, &claimed);
    assert_eq!(claimed.panes, [OTHER]);
}

#[test]
fn a_claim_that_always_loses_to_a_live_editor_changes_nothing() {
    let (claimed, text, baseline) =
        claim_while_an_editor_types(INCOMPLETE[0], "Body.\n", "x", |_| true);
    let error = format!("{:#}", claimed.result.unwrap_err());
    assert!(error.contains("Nothing was written"), "{error}");
    assert_eq!(text, format!("{}Body.\n", "x".repeat(claimed.writes)));
    assert!(claimed.panes.is_empty());
    assert_eq!(baseline, None);
}
