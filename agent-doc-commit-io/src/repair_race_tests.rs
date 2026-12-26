//! `#q-e6af1a5b0ab5`: the worktree repairs of a commit against a writer that
//! lands between a repair's read and its write, on closed documents and on a
//! document held by an embedded live editor replica.

use super::*;
use std::cell::RefCell;

type ConcurrentWriter = Box<dyn FnMut(usize, &str, &Path)>;

#[derive(Default)]
struct Race {
    writer: Option<ConcurrentWriter>,
    points: Vec<String>,
}

thread_local! {
    static RACE: RefCell<Option<Race>> = const { RefCell::new(None) };
}

/// Called before every worktree repair write, with the repair's name, and
/// after the commit of a queue response-projection repair.
pub(super) fn run_concurrent_writer(point: &str, file: &Path) {
    let taken = RACE.with(|slot| {
        slot.borrow_mut().as_mut().and_then(|race| {
            race.points.push(point.to_string());
            race.writer.take().map(|writer| (writer, race.points.len()))
        })
    });
    if let Some((mut writer, attempt)) = taken {
        writer(attempt, point, file);
        RACE.with(|slot| slot.borrow_mut().as_mut().unwrap().writer = Some(writer));
    }
}

/// Run `commit` with `writer` at each point; also returns the points reached.
fn racing<T>(
    writer: impl FnMut(usize, &str, &Path) + 'static,
    commit: impl FnOnce() -> T,
) -> (T, Vec<String>) {
    RACE.with(|slot| {
        *slot.borrow_mut() = Some(Race {
            writer: Some(Box::new(writer)),
            points: Vec::new(),
        });
    });
    let result = commit();
    let race = RACE.with(|slot| slot.borrow_mut().take()).unwrap();
    (result, race.points)
}

const PROMPT: &str = "❯ Typed during the commit\n";
const EXCHANGE_END: &str = "<!-- /agent:exchange -->\n";

fn type_prompt(text: &str) -> String {
    assert_eq!(text.matches(EXCHANGE_END).count(), 1, "{text}");
    text.replace(EXCHANGE_END, &format!("{PROMPT}{EXCHANGE_END}"))
}

/// Type a prompt into the file on disk the first time `point` is reached.
fn type_once_at(point: &'static str) -> impl FnMut(usize, &str, &Path) + 'static {
    let mut typed = false;
    move |_, reached, file| {
        if reached == point && !std::mem::replace(&mut typed, true) {
            let text = std::fs::read_to_string(file).unwrap();
            std::fs::write(file, type_prompt(&text)).unwrap();
        }
    }
}

fn add_queue_row(file: &Path, row: &str) {
    let text = std::fs::read_to_string(file).unwrap();
    let end = "<!-- /agent:queue -->";
    std::fs::write(file, text.replace(end, &format!("- {row}\n{end}"))).unwrap();
}

fn document(exchange: &str) -> String {
    format!(
        "---\nagent_doc_session: commit-race\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n\
         <!-- agent:exchange patch=append -->\n{exchange}{EXCHANGE_END}\n\
         <!-- agent:queue -->\n- 📥 open item\n<!-- /agent:queue -->\n"
    )
}

const QUESTION: &str = "❯ First question\n";
const BOUNDARY: &str = "<!-- agent:boundary:b1 -->\n";
const ANSWER: &str = "### Re: first question — gpt-5\n\nFirst answer.\n";

struct Fixture {
    dir: tempfile::TempDir,
    file: PathBuf,
}

impl Fixture {
    fn new(head: &str, baseline: &str, current: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, head).unwrap();
        let file = file.canonicalize().unwrap();
        let fixture = Self { dir, file };
        for args in [
            &["init", "-q"][..],
            &["config", "user.email", "test@test.com"],
            &["config", "user.name", "Test"],
            &["add", "--", "session.md"],
            &["commit", "-q", "-m", "base", "--no-verify"],
        ] {
            fixture.git(args);
        }
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &fixture.file,
            baseline,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        std::fs::write(&fixture.file, current).unwrap();
        fixture
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(self.dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn head(&self) -> String {
        self.git(&["show", "HEAD:session.md"])
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.file).unwrap()
    }

    fn baseline(&self) -> String {
        agent_doc_snapshot_io::load_document_baseline(&self.file)
            .unwrap()
            .unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join(".agent-doc/logs/ops.log")).unwrap()
    }

    /// The typed prompt is in the document only: still a diff to answer.
    fn assert_prompt_is_still_unanswered(&self) {
        let (text, head, baseline) = (self.text(), self.head(), self.baseline());
        assert_eq!(text.matches(PROMPT).count(), 1, "document: {text}");
        assert!(!head.contains(PROMPT), "HEAD: {head}");
        assert!(!baseline.contains(PROMPT), "baseline: {baseline}");
        assert_eq!(
            normalize_transient_agent_doc_markers(&head),
            normalize_transient_agent_doc_markers(&baseline),
        );
    }
}

/// An answered cycle whose boundary still sits before the answer.
fn boundary_fixture() -> Fixture {
    let answered = document(&format!("{QUESTION}{BOUNDARY}{ANSWER}"));
    Fixture::new(
        &document(&format!("{QUESTION}{BOUNDARY}")),
        &answered,
        &answered,
    )
}

/// The document repeats the answer; the baseline does not.
fn duplicate_answer_fixture() -> Fixture {
    Fixture::new(
        &document(&format!("{QUESTION}{BOUNDARY}")),
        &document(&format!("{QUESTION}{ANSWER}{BOUNDARY}")),
        &document(&format!("{QUESTION}{ANSWER}\n{ANSWER}{BOUNDARY}")),
    )
}

/// The document repeats the prompt with and without its prefix.
fn duplicate_prompt_fixture() -> Fixture {
    Fixture::new(
        &document(BOUNDARY),
        &document(&format!("{QUESTION}{ANSWER}{BOUNDARY}")),
        &document(&format!("First question\n{QUESTION}{ANSWER}{BOUNDARY}")),
    )
}

/// The document marks the newest answer; HEAD never records that marker.
fn marked(head: &str) -> Fixture {
    let answered = document(&format!("{QUESTION}{ANSWER}{BOUNDARY}"));
    let current = answered.replace("gpt-5\n", "gpt-5 (HEAD)\n");
    assert_ne!(current, answered);
    Fixture::new(head, &answered, &current)
}

fn commits(fixture: &Fixture, point: &'static str) -> Vec<String> {
    let (outcome, points) = racing(type_once_at(point), || commit(&fixture.file));
    outcome.unwrap_or_else(|error| panic!("{error:#}\n{}", fixture.text()));
    assert!(points.iter().any(|reached| reached == point), "{points:?}");
    points
}

#[test]
fn typing_during_the_boundary_reposition_survives() {
    let fixture = boundary_fixture();
    commits(&fixture, "commit_boundary_reposition");
    fixture.assert_prompt_is_still_unanswered();
    assert!(fixture.head().contains("First answer."));
    let text = fixture.text();
    assert!(
        text.find(BOUNDARY) > text.find("First answer."),
        "the repair still lands: {text}"
    );
}

#[test]
fn typing_during_the_duplicate_answer_repair_survives() {
    let fixture = duplicate_answer_fixture();
    commits(&fixture, "commit_pre_stage_dedupe");
    fixture.assert_prompt_is_still_unanswered();
}

#[test]
fn the_duplicate_answer_repair_also_lands_over_a_concurrent_queue_row() {
    let fixture = duplicate_answer_fixture();
    let (outcome, points) = racing(
        |attempt, _, file| {
            if attempt == 1 {
                add_queue_row(file, "new row");
            }
        },
        || commit(&fixture.file),
    );
    outcome.unwrap();
    assert_eq!(points[..2], ["commit_pre_stage_dedupe"; 2]);
    let text = fixture.text();
    assert_eq!(text.matches("First answer.").count(), 1, "{text}");
    assert!(text.contains("- 📥 open item\n- new row\n"), "{text}");
    assert!(!fixture.head().contains("new row"));
    assert!(!fixture.baseline().contains("new row"));
}

#[test]
fn typing_during_the_duplicate_prompt_repair_survives() {
    let fixture = duplicate_prompt_fixture();
    commits(&fixture, "commit_pre_stage_prompt_duplicate");
    fixture.assert_prompt_is_still_unanswered();
    assert_eq!(fixture.text().matches("First question").count(), 1);
}

#[test]
fn typing_during_the_post_commit_cleanup_survives() {
    let fixture = marked(&document(&format!("{QUESTION}{BOUNDARY}")));
    commits(&fixture, "commit_transient_cleanup");
    fixture.assert_prompt_is_still_unanswered();
    assert!(fixture.head().contains("First answer."));
}

#[test]
fn typing_during_the_already_committed_cleanup_survives() {
    let fixture = marked(&document(&format!("{QUESTION}{ANSWER}{BOUNDARY}")));
    commits(&fixture, "commit_transient_cleanup");
    fixture.assert_prompt_is_still_unanswered();
}

#[test]
fn typing_while_the_recap_settles_survives() {
    let recap = "<!-- agent:recap -->\n**Recap:** previous turn.\n<!-- /agent:recap -->\n\n";
    let head = document(&format!("{QUESTION}{BOUNDARY}")).replace(
        "<!-- agent:exchange patch",
        &format!("{recap}<!-- agent:exchange patch"),
    );
    let answered = agent_doc_element::recap::replace_recap_in_document(
        &head.replace(BOUNDARY, &format!("{ANSWER}{BOUNDARY}")),
        "**Recap:** this turn.",
    )
    .unwrap();
    assert!(answered.contains("previous turn"), "{answered}");
    let fixture = Fixture::new(&head, &answered, &answered);
    commits(&fixture, "commit_settle_recap");
    fixture.assert_prompt_is_still_unanswered();
    assert!(!fixture.text().contains("previous turn"));
}

type BuildFixture = fn() -> Fixture;

const REPAIRS: [(&str, BuildFixture); 5] = [
    ("commit_boundary_reposition", boundary_fixture),
    ("commit_pre_stage_dedupe", duplicate_answer_fixture),
    (
        "commit_pre_stage_prompt_duplicate",
        duplicate_prompt_fixture,
    ),
    ("commit_transient_cleanup", || {
        marked(&document(&format!("{QUESTION}{BOUNDARY}")))
    }),
    ("commit_transient_cleanup", || {
        marked(&document(&format!("{QUESTION}{ANSWER}{BOUNDARY}")))
    }),
];

#[test]
fn a_repair_that_always_loses_is_skipped_and_the_commit_stands() {
    for (point, fixture) in REPAIRS {
        let fixture = fixture();
        let cleanup = point == "commit_transient_cleanup";
        let (outcome, points) = racing(
            move |attempt, reached, file| {
                if reached != point {
                } else if cleanup {
                    // Still drift the cleanup may repair, unlike a new row.
                    let text = std::fs::read_to_string(file).unwrap();
                    let (before, rest) = text.split_once("<!-- agent:boundary:").unwrap();
                    let (_, after) = rest.split_once(" -->").unwrap();
                    let moved = format!("{before}<!-- agent:boundary:row{attempt} -->{after}");
                    std::fs::write(file, moved).unwrap();
                } else {
                    add_queue_row(file, &format!("row {attempt}"));
                }
            },
            || commit(&fixture.file),
        );
        outcome.unwrap_or_else(|error| panic!("{point}: {error:#}"));
        let (text, head) = (fixture.text(), fixture.head());
        let lost = points.iter().filter(|reached| *reached == point).count();
        // The commit removes duplicates at two places, each with its budget.
        let runs = if point.starts_with("commit_pre_stage") {
            2
        } else {
            1
        };
        assert_eq!(lost, 8 * runs, "{point}: {points:?}");
        if cleanup {
            assert!(
                text.contains(&format!("boundary:row{} ", points.len())),
                "{text}"
            );
        } else {
            assert_eq!(text.matches("- row ").count(), lost, "{point}: {text}");
        }
        assert_eq!(head.matches("First answer.").count(), 1, "{point}: {head}");
        assert!(!head.contains("row "), "{point}: {head}");
        assert_eq!(
            normalize_transient_agent_doc_markers(&head),
            normalize_transient_agent_doc_markers(&fixture.baseline()),
            "{point}"
        );
        assert!(
            fixture.log().contains(&format!(
                "commit_worktree_repair_skipped file={} operation={point} ",
                fixture.file.display()
            )),
            "{point}"
        );
    }
}

#[test]
fn a_force_disk_commit_keeps_text_that_lands_during_a_repair() {
    for (point, fixture) in REPAIRS {
        let fixture = fixture();
        let (outcome, points) = racing(type_once_at(point), || {
            commit_for_authority(&fixture.file, true)
        });
        outcome.unwrap_or_else(|error| panic!("{point}: {error:#}"));
        assert!(points.iter().any(|reached| reached == point), "{points:?}");
        fixture.assert_prompt_is_still_unanswered();
    }
}

#[test]
fn a_force_disk_commit_keeps_text_that_lands_while_guard_markers_are_stripped() {
    let answered = document(&format!("{QUESTION}{ANSWER}{BOUNDARY}"));
    let current = format!("{answered}<!-- no-pending-capture -->\n");
    let head = document(&format!("{QUESTION}{BOUNDARY}"));
    let fixture = Fixture::new(&head, &answered, &current);
    let (outcome, points) = racing(type_once_at("strip_guard_markers"), || {
        commit_for_authority(&fixture.file, true)
    });
    outcome.unwrap();
    assert!(
        points.iter().any(|point| point == "strip_guard_markers"),
        "{points:?}"
    );
    fixture.assert_prompt_is_still_unanswered();
}

const SHARED: &str = "[#r-0123456789ab]";

/// HEAD holds two queue rows with one shared response projection.
fn duplicate_projection_fixture() -> Fixture {
    let row = |title: &str| {
        format!(
            "- ~~{title}~~ — auto-struck: response: {SHARED}\n  - **Response {SHARED}**\n    \
             - **Summary:** Shared result.\n"
        )
    };
    projection_fixture(&(row("canonical") + &row("duplicate")))
}

/// HEAD holds a struck row whose response no longer exists.
fn orphaned_projection_fixture() -> Fixture {
    projection_fixture(&format!(
        "- ~~answered prompt~~ — auto-struck: answered this cycle (#ftstrike); response: {SHARED}\n"
    ))
}

fn projection_fixture(rows: &str) -> Fixture {
    let text = document(BOUNDARY).replace("- 📥 open item\n", &format!("- 📥 open item\n{rows}"));
    Fixture::new(&text, &text, &text)
}

type ProjectionRepair = fn(&Path) -> Result<bool>;

/// The point before the write, the point after the commit, and the repair.
type ProjectionCase = (&'static str, &'static str, BuildFixture, ProjectionRepair);

const PROJECTION_REPAIRS: [ProjectionCase; 2] = [
    (
        "canonicalize_duplicate_queue_response_projection",
        "canonicalize_duplicate_queue_response_projection_committed",
        duplicate_projection_fixture,
        canonicalize_and_commit_duplicate_queue_response_projections,
    ),
    (
        "detach_orphaned_queue_response_projection",
        "detach_orphaned_queue_response_projection_committed",
        orphaned_projection_fixture,
        detach_and_commit_orphaned_queue_response_projections,
    ),
];

#[test]
fn a_queue_response_repair_that_loses_leaves_everything_for_the_next_run() {
    for (point, _, fixture, repair) in PROJECTION_REPAIRS {
        let fixture = fixture();
        let (head, baseline) = (fixture.head(), fixture.baseline());
        let typed = type_prompt(&head);
        let (repaired, points) = racing(type_once_at(point), || repair(&fixture.file));
        assert_eq!(points, [point]);
        assert_eq!(fixture.text(), typed, "{point}");
        assert!(!repaired.unwrap(), "{point}");
        assert_eq!((fixture.head(), fixture.baseline()), (head, baseline));
        assert!(
            repair(&fixture.file).unwrap(),
            "{point}: the next run repairs"
        );
        assert_eq!(fixture.text().matches(PROMPT).count(), 1, "{point}");
    }
}

#[test]
fn a_landed_queue_response_repair_is_not_failed_by_later_typing() {
    for (_, committed, fixture, repair) in PROJECTION_REPAIRS {
        let fixture = fixture();
        let before = fixture.head();
        let (repaired, _) = racing(type_once_at(committed), || repair(&fixture.file));
        assert!(repaired.unwrap(), "{committed}");
        assert_ne!(fixture.head(), before, "{committed}");
        fixture.assert_prompt_is_still_unanswered();
    }
}

fn editor_text(file: &Path) -> String {
    match agent_doc_crdt_relay_io::current_text_for_file(file).unwrap() {
        agent_doc_crdt_relay_io::CurrentText::Current { text, .. } => text,
        other => panic!("expected the attached editor's text, got {other:?}"),
    }
}

/// Commit in the controller while a live editor holds the document and types
/// [`PROMPT`] the first time `point` is reached.
fn commit_while_an_editor_types(fixture: &Fixture, point: &'static str) {
    use std::sync::atomic::{AtomicBool, Ordering};
    const EDITOR: &str = "commit-race-editor";
    let file = fixture.file.clone();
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
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    });
    let mut typed = false;
    let (outcome, points) = racing(
        move |_, reached, file| {
            if reached == point && !std::mem::replace(&mut typed, true) {
                let text = editor_text(file);
                let at = text[..text.find(EXCHANGE_END).unwrap()].chars().count() as u32;
                agent_doc_crdt_relay_io::with_hub(file, |hub| {
                    hub.apply_local(client_id, at, 0, PROMPT).unwrap();
                })
                .unwrap();
            }
        },
        || commit_document_in_controller(&file, false),
    );
    done.store(true, Ordering::SeqCst);
    projector.join().unwrap();
    let text = editor_text(&file);
    agent_doc_crdt_relay_io::deregister_replica_for_file(&file, EDITOR).unwrap();
    outcome.unwrap_or_else(|error| panic!("{point}: {error:#}\n{points:?}\n{text}"));
    assert!(points.iter().any(|reached| reached == point), "{points:?}");
    std::fs::write(&file, text).unwrap();
    fixture.assert_prompt_is_still_unanswered();
    assert!(fixture.head().contains("First answer."), "{point}");
}

#[test]
fn typing_in_a_live_editor_survives_the_boundary_reposition() {
    let fixture = boundary_fixture();
    commit_while_an_editor_types(&fixture, "commit_boundary_reposition");
}

#[test]
fn typing_in_a_live_editor_survives_the_duplicate_answer_repair() {
    let fixture = duplicate_answer_fixture();
    commit_while_an_editor_types(&fixture, "commit_pre_stage_dedupe");
}

#[test]
fn typing_in_a_live_editor_survives_the_duplicate_prompt_repair() {
    let fixture = duplicate_prompt_fixture();
    commit_while_an_editor_types(&fixture, "commit_pre_stage_prompt_duplicate");
}

#[test]
fn typing_in_a_live_editor_survives_the_post_commit_cleanup() {
    // The editor's boundary has another id than the one HEAD holds.
    let head = document(&format!("{QUESTION}{ANSWER}{BOUNDARY}"));
    let fixture = Fixture::new(&head, &head, &head.replace("boundary:b1", "boundary:b2"));
    commit_while_an_editor_types(&fixture, "commit_transient_cleanup");
}
