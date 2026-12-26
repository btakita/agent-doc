//! `#q-05743df60840`: `convert`, `dogfood set`, `exchange`, `mode --set`,
//! `patch`, an `orchestrate` prompt and an auto-DAG node state against a writer that lands between the
//! command's read and its write.
//!
//! The commands run over the real authority write path, on closed documents and
//! on a document held by an embedded live editor replica.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{AgentDocMode, PatchMode, auto_dag, convert, dogfood_cmd, exchange, mode, patch};

pub(crate) mod newer_baseline;
mod notify_history;
mod orchestrate_prompt;

type ConcurrentWriter = Box<dyn FnMut(usize, &Path)>;

thread_local! {
    static CONCURRENT_WRITER: RefCell<Option<(usize, ConcurrentWriter)>> =
        const { RefCell::new(None) };
}

/// Called by `compared_rewrite::rewrite` and `auto_dag::update_node_state`
/// after each derivation, before its write.
pub(crate) fn run_concurrent_writer(file: &Path) {
    CONCURRENT_WRITER.with(|slot| {
        if let Some((attempts, writer)) = slot.borrow_mut().as_mut() {
            *attempts += 1;
            writer(*attempts, file);
        }
    });
}

/// Run `command` with `writer` racing each write. Returns the result and the
/// number of write attempts.
fn racing(
    writer: impl FnMut(usize, &Path) + 'static,
    command: impl FnOnce() -> anyhow::Result<()>,
) -> (anyhow::Result<()>, usize) {
    CONCURRENT_WRITER.with(|slot| *slot.borrow_mut() = Some((0, Box::new(writer))));
    let result = command();
    let (attempts, _) = CONCURRENT_WRITER
        .with(|slot| slot.borrow_mut().take())
        .unwrap();
    (result, attempts)
}

/// A writer that changes the file once, during the first attempt.
fn once(edit: impl Fn(String) -> String + 'static) -> impl FnMut(usize, &Path) + 'static {
    move |attempt, file| {
        if attempt == 1 {
            let current = std::fs::read_to_string(file).unwrap();
            std::fs::write(file, edit(current)).unwrap();
        }
    }
}

const TEMPLATE: &str = "\
---
agent_doc_session: single-document-race
agent_doc_format: template
agent_doc_write: crdt
---

<!-- agent:status -->
one
two
<!-- /agent:status -->

<!-- agent:exchange patch=append -->
### Re: first

First answer.

### Re: second

Second answer.
<!-- /agent:exchange -->
";

const INLINE: &str = "\
---
agent_doc_session: single-document-race
agent_doc_format: inline
---

# Notes

## User

Hello
";

const NOTE: &str = "\nconcurrent note\n";

struct Fixture {
    dir: tempfile::TempDir,
    file: PathBuf,
}

impl Fixture {
    /// A closed document whose baseline is its current text.
    fn new(document: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, document).unwrap();
        let file = file.canonicalize().unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            document,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        Self { dir, file }
    }

    fn config(self, status: &str) -> Self {
        std::fs::write(
            self.dir.path().join(".agent-doc/config.toml"),
            format!("[components.status]\n{status}\n"),
        )
        .unwrap();
        self
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.file).unwrap()
    }

    fn baseline(&self) -> String {
        agent_doc_snapshot_io::load_document_baseline(&self.file)
            .unwrap()
            .unwrap()
    }

    /// `command` loses its first write, lands on the second, and keeps the
    /// other writer's note.
    fn keeps_the_note(&self, command: impl FnOnce(&Path) -> anyhow::Result<()>) -> String {
        let (result, attempts) = racing(once(|text| text + NOTE), || command(&self.file));
        let text = self.text();
        result.unwrap_or_else(|error| panic!("{error:#}\n{text}"));
        assert_eq!(text.matches("concurrent note\n").count(), 1, "{text}");
        assert_eq!(attempts, 2, "{text}");
        text
    }

    /// The baseline took the command's change and not the other writer's.
    fn assert_note_is_still_a_diff(&self, text: &str) {
        assert_eq!(self.baseline(), text.replace(NOTE, ""));
    }

    /// `command` stops, and neither the document nor its baseline moves.
    fn stops_after(
        &self,
        edit: impl Fn(String) -> String + 'static,
        command: impl FnOnce(&Path) -> anyhow::Result<()>,
    ) {
        let (before, baseline) = (self.text(), self.baseline());
        let expected = edit(before);
        let (result, _) = racing(once(edit), || command(&self.file));
        let error = format!("{:#}", result.expect_err("the command must stop"));
        assert!(error.contains("text it had not read"), "{error}");
        assert_eq!(self.text(), expected);
        assert_eq!(
            self.baseline(),
            baseline,
            "a refused write moved the baseline"
        );
    }
}

fn node_id(document: &str, label: &str) -> String {
    let inner = document
        .split_once("<!-- agent:exchange patch=append -->\n")
        .and_then(|(_, rest)| rest.split_once("<!-- /agent:exchange -->"))
        .unwrap()
        .0;
    agent_doc_markdown_ast::exchange_tree::parse_exchange_nodes(inner)
        .iter()
        .find(|node| node.render().contains(label))
        .unwrap()
        .node_id()
}

#[test]
fn convert_to_template_keeps_a_concurrent_change() {
    let fixture = Fixture::new(INLINE);
    let text = fixture
        .keeps_the_note(|file| convert::run(file, Some(&AgentDocMode::Template), None, None));
    assert!(text.contains("agent_doc_format: template"), "{text}");
    assert!(
        text.contains("<!-- agent:exchange -->\n## User\n"),
        "{text}"
    );
    fixture.assert_note_is_still_a_diff(&text);
}

#[test]
fn convert_to_append_keeps_a_concurrent_change() {
    let fixture = Fixture::new(TEMPLATE);
    let text =
        fixture.keeps_the_note(|file| convert::run(file, Some(&AgentDocMode::Append), None, None));
    assert!(text.contains("agent_doc_format: inline"), "{text}");
    assert!(!text.contains("<!-- agent:"), "{text}");
    fixture.assert_note_is_still_a_diff(&text);
}

#[test]
fn convert_write_strategy_keeps_a_concurrent_change() {
    let fixture =
        Fixture::new(&TEMPLATE.replace("agent_doc_write: crdt", "agent_doc_write: merge"));
    let text = fixture.keeps_the_note(|file| convert::run(file, None, None, None));
    assert!(text.contains("agent_doc_write: crdt"), "{text}");
    fixture.assert_note_is_still_a_diff(&text);
}

#[test]
fn convert_keeps_a_frontmatter_comment_written_after_its_read() {
    let fixture = Fixture::new(INLINE);
    let (result, _) = racing(
        once(|text| text.replacen("---\n", "---\n# concurrent comment\n", 1)),
        || convert::run(&fixture.file, Some(&AgentDocMode::Template), None, None),
    );
    result.unwrap();
    let text = fixture.text();
    assert!(text.contains("# concurrent comment\n"), "{text}");
    assert!(text.contains("agent_doc_format: template"), "{text}");
}

#[test]
fn mode_set_keeps_a_concurrent_change() {
    let text = Fixture::new(TEMPLATE).keeps_the_note(|file| mode::run(file, Some("append")));
    assert!(text.contains("agent_doc_format: inline"), "{text}");
}

#[test]
fn exchange_add_prompt_keeps_a_concurrent_change() {
    let fixture = Fixture::new(TEMPLATE);
    let text = fixture.keeps_the_note(|file| exchange::add_prompt_content(file, "Next question"));
    assert_eq!(text.matches("❯ Next question\n").count(), 1, "{text}");
    fixture.assert_note_is_still_a_diff(&text);
}

#[test]
fn exchange_add_response_keeps_a_concurrent_change() {
    let text = Fixture::new(TEMPLATE).keeps_the_note(|file| {
        exchange::append_response_once(file, "third", "Third answer.").map(drop)
    });
    assert_eq!(text.matches("Third answer.\n").count(), 1, "{text}");
}

#[test]
fn an_exchange_packet_another_writer_added_is_not_added_twice() {
    let fixture = Fixture::new(TEMPLATE);
    let mut appended = None;
    let (result, _) = racing(
        once(|text| {
            text.replace(
                "Second answer.\n",
                "Second answer.\n\n### Re: third\n\nPacket.\n",
            )
        }),
        || {
            appended = Some(exchange::append_response_once(
                &fixture.file,
                "third",
                "Packet.",
            )?);
            Ok(())
        },
    );
    result.unwrap();
    assert_eq!(appended, Some(false));
    assert_eq!(fixture.text().matches("Packet.").count(), 1);
}

#[test]
fn exchange_move_and_remove_keep_a_concurrent_change() {
    let (first, second) = (node_id(TEMPLATE, "First"), node_id(TEMPLATE, "Second"));
    let text = Fixture::new(TEMPLATE)
        .keeps_the_note(|file| exchange::move_node(file, &second, &first, true));
    assert!(
        text.find("Second answer.").unwrap() < text.find("First answer.").unwrap(),
        "{text}"
    );

    let text = Fixture::new(TEMPLATE).keeps_the_note(|file| exchange::remove(file, &first));
    assert!(!text.contains("First answer."), "{text}");
    assert!(text.contains("Second answer."), "{text}");
}

#[test]
fn exchange_remove_stops_when_a_progress_node_was_rewritten() {
    let salient = |body: &str| {
        agent_doc_markdown_ast::exchange_tree::render_salient_response("cycle-1", body)
    };
    let document = TEMPLATE.replace(
        "Second answer.\n",
        &format!("Second answer.\n\n{}", salient("Read progress.")),
    );
    let fixture = Fixture::new(&document);
    let id = node_id(&document, "Read progress.");
    assert_eq!(id, "s:cycle-1");
    fixture.stops_after(
        |text| text.replace("Read progress.", "Unread progress."),
        |file| exchange::remove(file, &id),
    );
}

#[test]
fn patch_keeps_a_concurrent_change_outside_the_component() {
    for mode in [PatchMode::Replace, PatchMode::Append, PatchMode::Prepend] {
        let fixture = Fixture::new(TEMPLATE);
        let text = fixture
            .keeps_the_note(|file| patch::run(file, "status", mode.clone(), Some("three\n")));
        assert_eq!(text.matches("three\n").count(), 1, "{text}");
        assert_eq!(text.contains("one\n"), !matches!(mode, PatchMode::Replace));
        fixture.assert_note_is_still_a_diff(&text);
    }
}

#[test]
fn patch_replace_stops_when_the_component_changed() {
    Fixture::new(TEMPLATE).stops_after(
        |text| text.replace("two\n", "two\nunread\n"),
        |file| patch::run(file, "status", PatchMode::Replace, Some("three\n")),
    );
}

#[test]
fn patch_append_keeps_a_concurrent_entry() {
    let fixture = Fixture::new(TEMPLATE).config("max_entries = 3");
    let (result, attempts) = racing(once(|text| text.replace("two\n", "two\nunread\n")), || {
        patch::run(&fixture.file, "status", PatchMode::Append, Some("three\n"))
    });
    result.unwrap();
    assert_eq!(attempts, 2);
    let text = fixture.text();
    // The trim drops `one`, which the command had read.
    assert!(
        text.contains("<!-- agent:status -->\ntwo\nunread\nthree\n<!-- /agent:status -->"),
        "{text}"
    );
}

#[test]
fn patch_append_stops_when_the_trim_would_drop_an_unread_entry() {
    Fixture::new(TEMPLATE)
        .config("max_entries = 1")
        .stops_after(
            |text| text.replace("two\n", "two\nunread\n"),
            |file| patch::run(file, "status", PatchMode::Append, Some("three\n")),
        );
}

#[test]
fn a_repaired_opener_is_compared_with_the_text_that_was_read() {
    let fixture = Fixture::new(&TEMPLATE.replace("<!-- agent:status", "<-- agent:status"));
    let text = fixture
        .keeps_the_note(|file| patch::run(file, "status", PatchMode::Replace, Some("three\n")));
    assert!(text.contains("<!-- agent:status -->\nthree\n"), "{text}");
}

#[test]
fn a_command_that_always_loses_writes_nothing() {
    let fixture = Fixture::new(TEMPLATE);
    let (result, attempts) = racing(
        |attempt, file| {
            let text = std::fs::read_to_string(file).unwrap();
            std::fs::write(file, format!("{text}note {attempt}\n")).unwrap();
        },
        || patch::run(&fixture.file, "status", PatchMode::Replace, Some("three\n")),
    );
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("Nothing was written"), "{error}");
    let notes: String = (1..=attempts).map(|n| format!("note {n}\n")).collect();
    assert_eq!(fixture.text(), format!("{TEMPLATE}{notes}"));
    assert_eq!(fixture.baseline(), TEMPLATE);
}

#[test]
fn dogfood_set_keeps_a_concurrent_change() {
    let fixture = Fixture::new(TEMPLATE);
    let text = fixture.keeps_the_note(|file| dogfood_cmd::set(file, None, None, None));
    assert!(text.contains("dogfood: true\n"), "{text}");
    assert_eq!(fixture.baseline(), TEMPLATE);
}

#[test]
fn dogfood_set_stops_when_the_policy_changed() {
    Fixture::new(TEMPLATE).stops_after(
        |text| {
            text.replacen(
                "---\n",
                "---\ndogfood:\n  auto: true\n  prompt: Unread prompt.\n",
                1,
            )
        },
        |file| dogfood_cmd::set(file, None, None, None),
    );
}

#[test]
fn dogfood_set_accepts_the_same_policy_from_another_writer() {
    let fixture = Fixture::new(TEMPLATE);
    let (result, attempts) = racing(
        once(|text| text.replacen("---\n", "---\ndogfood: true\n", 1)),
        || dogfood_cmd::set(&fixture.file, None, None, None),
    );
    result.unwrap();
    assert_eq!(attempts, 1, "the second derivation has nothing to write");
    assert_eq!(fixture.text().matches("dogfood: true\n").count(), 1);
}

#[test]
fn two_runs_of_one_auto_dag_schedule_keep_both_node_states() {
    use agent_doc_work_graph::schedule::{AutoDagNodeState, classify_session_review_log};
    let fixture = Fixture::new(TEMPLATE);
    let schedule = auto_dag::build_schedule(
        &fixture.file,
        &["do #a".to_string(), "do #b".to_string()],
        None,
        classify_session_review_log(""),
        "queue",
    )
    .unwrap();
    auto_dag::write_schedule(&fixture.file, &schedule).unwrap();
    let id = schedule.schedule_id.clone();

    let (result, attempts) = racing(
        {
            let id = id.clone();
            move |attempt, path| {
                if attempt == 1 {
                    let mut other: agent_doc_work_graph::schedule::AutoDagSchedule =
                        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
                    assert_eq!(other.schedule_id, id);
                    agent_doc_work_graph::schedule::update_schedule_node_state(
                        &mut other,
                        "#a",
                        AutoDagNodeState::Complete,
                    )
                    .unwrap();
                    std::fs::write(path, serde_json::to_string_pretty(&other).unwrap()).unwrap();
                }
            }
        },
        || auto_dag::update_node_state(&fixture.file, &id, "#b", AutoDagNodeState::Running),
    );
    result.unwrap();
    let states: Vec<_> = auto_dag::load_schedule(&fixture.file, &id)
        .unwrap()
        .nodes
        .into_iter()
        .map(|node| (node.id, node.state))
        .collect();
    assert_eq!(
        states,
        [
            ("#a".to_string(), AutoDagNodeState::Complete),
            ("#b".to_string(), AutoDagNodeState::Running),
        ]
    );
    assert_eq!(attempts, 2);
}

const EDITOR: &str = "single-document-race-editor";

fn authority_text(file: &Path) -> String {
    match agent_doc_crdt_relay_io::current_text_for_file(file).unwrap() {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => text,
        other => panic!("expected the attached editor's text, got {other:?}"),
    }
}

/// Run `command` while a live editor holds the document and types `typed` in
/// place of `replaced` during the first attempt. The editor shows and saves
/// every delivery. Returns the result and the editor's final text.
fn racing_an_editor(
    fixture: &Fixture,
    replaced: &'static str,
    typed: &'static str,
    command: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> (anyhow::Result<()>, String) {
    use agent_doc_reliable_sync_io::liveness::LivenessOp;
    let file = fixture.file.clone();
    agent_doc_crdt_relay_io::register_embedded_relay_route_for_file(&file).unwrap();
    agent_doc_reliable_sync_io::global_liveness_plane()
        .lock()
        .restore_liveness(&[LivenessOp::Open {
            document_hash: agent_doc_hash::document_id_for_path(&file),
            pid: std::process::id().into(),
            tag: EDITOR.to_string(),
        }]);
    let (client_id, _) = agent_doc_crdt_relay_io::register_replica_for_file(&file, EDITOR)
        .unwrap()
        .expect("editor replica attaches");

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
                    // The editor saves what it shows.
                    std::fs::write(&file, authority_text(&file)).unwrap();
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    });
    let (result, _) = racing(
        move |attempt, file| {
            if attempt == 1 {
                let text = authority_text(file);
                let at = text[..text.find(replaced).unwrap()].chars().count() as u32;
                let deleted = replaced.chars().count() as u32;
                agent_doc_crdt_relay_io::with_hub(file, |hub| {
                    hub.apply_local(client_id, at, deleted, typed).unwrap();
                })
                .unwrap();
            }
        },
        || command(&file),
    );
    done.store(true, Ordering::SeqCst);
    projector.join().unwrap();
    let text = authority_text(&file);
    agent_doc_crdt_relay_io::deregister_replica_for_file(&file, EDITOR).unwrap();
    (result, text)
}

#[test]
fn text_typed_in_a_live_editor_survives_a_patch() {
    let fixture = Fixture::new(TEMPLATE);
    let (result, text) = racing_an_editor(
        &fixture,
        "Second answer.\n",
        "Second answer.\n\n❯ Typed\n",
        |file| patch::run(file, "status", PatchMode::Replace, Some("three\n")),
    );
    result.unwrap_or_else(|error| panic!("{error:#}\n{text}"));
    assert_eq!(text.matches("❯ Typed\n").count(), 1, "{text}");
    assert_eq!(text.matches("three\n").count(), 1, "{text}");
    assert!(!text.contains("one\n"), "{text}");
    assert_eq!(fixture.text(), text);
    // The typed prompt stays a diff, so a cycle still answers it.
    assert_eq!(fixture.baseline(), text.replace("\n❯ Typed\n", ""));
}

#[test]
fn a_patch_never_replaces_text_typed_in_a_live_editor() {
    let fixture = Fixture::new(TEMPLATE);
    let (result, text) = racing_an_editor(&fixture, "two\n", "two\ntyped\n", |file| {
        patch::run(file, "status", PatchMode::Replace, Some("three\n"))
    });
    let error = format!("{:#}", result.expect_err(&text));
    assert!(error.contains("text it had not read"), "{error}\n{text}");
    assert_eq!(text, TEMPLATE.replace("two\n", "two\ntyped\n"));
    assert_eq!(fixture.baseline(), TEMPLATE);
}
