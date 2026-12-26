//! `#q-c7b00371a243`: `extract` and `transfer` against another writer, and
//! against a write that fails halfway through the move.
//!
//! [`BEFORE_WRITE`] runs after a write was derived and before it is compared,
//! which is where a concurrent writer does its damage.

use super::*;
use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;

type Hook = Box<dyn FnMut(&Path)>;

thread_local! {
    static BEFORE_WRITE: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

pub(super) fn before_write(file: &Path) {
    let hook = BEFORE_WRITE.with(|slot| slot.borrow_mut().take());
    if let Some(mut hook) = hook {
        hook(file);
        BEFORE_WRITE.with(|slot| *slot.borrow_mut() = Some(hook));
    }
}

const SOURCE: &str = "\
---
agent_doc_session: move-source
agent_doc_format: template
agent_doc_write: crdt
---

<!-- agent:status -->
Source status
<!-- /agent:status -->

<!-- agent:exchange -->
### Re: Last

Moved body.
<!-- /agent:exchange -->

<!-- agent:backlog -->
- [ ] [#one] Moved item
<!-- /agent:backlog -->

<!-- agent:icebox -->
<!-- /agent:icebox -->
";

const TARGET: &str = "\
---
agent_doc_session: move-target
agent_doc_format: template
agent_doc_write: crdt
---

<!-- agent:status -->
Target status
<!-- /agent:status -->

<!-- agent:exchange -->
### Re: Existing

Existing body.
<!-- /agent:exchange -->

<!-- agent:backlog -->
- [ ] [#two] Existing item
<!-- /agent:backlog -->

<!-- agent:icebox -->
<!-- /agent:icebox -->
";

struct Fixture {
    _dir: tempfile::TempDir,
    source: PathBuf,
    target: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in [".agent-doc/logs", "from", "to"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        let source = root.join("from/source.md");
        let target = root.join("to/target.md");
        std::fs::write(&source, SOURCE).unwrap();
        std::fs::write(&target, TARGET).unwrap();
        for (file, text) in [(&source, SOURCE), (&target, TARGET)] {
            agent_doc_snapshot_io::checkpoint_document_baseline(file, text, |_, _| {}).unwrap();
        }
        Self {
            _dir: dir,
            source,
            target,
        }
    }

    fn source(&self) -> String {
        std::fs::read_to_string(&self.source).unwrap()
    }

    fn target(&self) -> String {
        std::fs::read_to_string(&self.target).unwrap()
    }

    /// Run `command` while `hook` gets the file and the 1-based number of each
    /// write attempt on that file.
    fn racing(
        &self,
        command: &Command,
        mut hook: impl FnMut(&Path, usize) + 'static,
    ) -> Result<()> {
        let mut attempts = std::collections::HashMap::<PathBuf, usize>::new();
        BEFORE_WRITE.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |file| {
                let attempt = attempts.entry(file.to_path_buf()).or_default();
                *attempt += 1;
                hook(file, *attempt);
            }));
        });
        let result = (command.run)(&self.source, &self.target);
        BEFORE_WRITE.with(|slot| *slot.borrow_mut() = None);
        result
    }

    /// Make every write to `file` fail while `command` runs.
    fn with_unwritable(&self, file: &Path, command: &Command) -> String {
        let dir = file.parent().unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = (command.run)(&self.source, &self.target);
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        format!("{:#}", result.expect_err("the write cannot land"))
    }

    fn baseline(&self, file: &Path) -> String {
        agent_doc_snapshot_io::load_document_baseline(file)
            .unwrap()
            .unwrap()
    }
}

struct Command {
    name: &'static str,
    run: fn(&Path, &Path) -> Result<()>,
    /// Text the command moves.
    moved: &'static [&'static str],
}

const COMMANDS: &[Command] = &[
    Command {
        name: "extract",
        run: |source, target| run(source, target, None),
        moved: &["### Re: Last\n\nMoved body.\n"],
    },
    Command {
        name: "transfer exchange",
        run: |source, target| transfer(source, target, "exchange", true, None, false),
        moved: &["### Re: Last\n\nMoved body.\n", "- [ ] [#one] Moved item\n"],
    },
    Command {
        name: "transfer backlog",
        run: |source, target| transfer(source, target, "backlog", true, None, false),
        moved: &["- [ ] [#one] Moved item\n"],
    },
    Command {
        name: "transfer --items",
        run: |source, target| {
            transfer(
                source,
                target,
                "backlog",
                true,
                Some(&["one".to_string()]),
                false,
            )
        },
        moved: &["- [ ] [#one] Moved item\n"],
    },
];

fn append_line(file: &Path, line: &str) {
    let text = std::fs::read_to_string(file).unwrap();
    std::fs::write(file, format!("{text}{line}\n")).unwrap();
}

fn assert_moved_once(command: &Command, fixture: &Fixture) {
    let (source, target) = (fixture.source(), fixture.target());
    for text in command.moved {
        assert_eq!(
            target.matches(text).count(),
            1,
            "{}: {target}",
            command.name
        );
        assert!(!source.contains(text), "{}: {source}", command.name);
    }
    assert!(
        target.contains("Existing body."),
        "{}: {target}",
        command.name
    );
    assert!(target.contains("[#two] Existing item"), "{}", command.name);
}

fn assert_source_whole(command: &Command, fixture: &Fixture) {
    let source = fixture.source();
    for text in command.moved {
        assert!(source.contains(text), "{}: {source}", command.name);
    }
}

#[test]
fn a_change_to_the_source_during_the_move_is_kept() {
    for command in COMMANDS {
        let fixture = Fixture::new();
        let source = fixture.source.clone();
        fixture
            .racing(command, move |file, attempt| {
                if file == source && attempt == 1 {
                    append_line(file, "concurrent source line");
                }
            })
            .unwrap();
        assert_moved_once(command, &fixture);
        let text = fixture.source();
        assert!(
            text.ends_with("concurrent source line\n"),
            "{}: {text}",
            command.name
        );
        // The operator's line must still reach the next preflight as a change.
        assert!(!fixture.baseline(&fixture.source).contains("concurrent"));
    }
}

#[test]
fn a_change_to_the_target_during_the_move_is_kept() {
    for command in COMMANDS {
        let fixture = Fixture::new();
        let target = fixture.target.clone();
        fixture
            .racing(command, move |file, attempt| {
                if file == target && attempt == 1 {
                    append_line(file, "concurrent target line");
                }
            })
            .unwrap();
        assert_moved_once(command, &fixture);
        let text = fixture.target();
        assert!(
            text.ends_with("concurrent target line\n"),
            "{}: {text}",
            command.name
        );
        let baseline = fixture.baseline(&fixture.target);
        assert!(!baseline.contains("concurrent"), "{}", command.name);
        assert!(
            baseline.contains(command.moved[0]),
            "{}: {baseline}",
            command.name
        );
    }
}

#[test]
fn a_target_write_that_fails_leaves_the_source_whole() {
    for command in COMMANDS {
        let fixture = Fixture::new();
        let error = fixture.with_unwritable(&fixture.target, command);
        assert_source_whole(command, &fixture);
        assert_eq!(fixture.source(), SOURCE, "{}", command.name);
        assert_eq!(fixture.target(), TARGET, "{}", command.name);
        for file in [&fixture.source, &fixture.target] {
            assert!(error.contains(&file.display().to_string()), "{error}");
        }
        (command.run)(&fixture.source, &fixture.target).unwrap();
        assert_moved_once(command, &fixture);
    }
}

#[test]
fn a_source_write_that_fails_leaves_a_copy_in_both_and_a_rerun_finishes() {
    for command in COMMANDS {
        let fixture = Fixture::new();
        let error = fixture.with_unwritable(&fixture.source, command);
        assert_source_whole(command, &fixture);
        for text in command.moved {
            assert_eq!(
                fixture.target().matches(text).count(),
                1,
                "{}",
                command.name
            );
        }
        assert!(error.contains("both documents may hold it"), "{error}");
        for file in [&fixture.source, &fixture.target] {
            assert!(error.contains(&file.display().to_string()), "{error}");
        }

        // The target moves on before the rerun.
        append_line(&fixture.target, "later target line");
        (command.run)(&fixture.source, &fixture.target).unwrap();
        assert_moved_once(command, &fixture);
        assert!(fixture.target().ends_with("later target line\n"));
        assert!(
            !fixture
                .baseline(&fixture.target)
                .contains("later target line")
        );
        assert!(!fixture.baseline(&fixture.source).contains(command.moved[0]));
    }
}

#[test]
fn moved_text_that_was_edited_in_the_source_is_not_cut() {
    for command in COMMANDS {
        let fixture = Fixture::new();
        let source = fixture.source.clone();
        let error = fixture
            .racing(command, move |file, attempt| {
                if file == source && attempt == 1 {
                    let text = std::fs::read_to_string(file).unwrap();
                    let text = text
                        .replace("Moved body.", "Moved body, edited.")
                        .replace("Moved item", "Moved item, edited");
                    std::fs::write(file, text).unwrap();
                }
            })
            .unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("was not removed"), "{error}");
        let (source, target) = (fixture.source(), fixture.target());
        assert!(source.contains("Moved item, edited"), "{source}");
        assert!(source.contains("Moved body, edited."), "{source}");
        for text in command.moved {
            assert!(target.contains(text), "{}: {target}", command.name);
        }
    }
}

#[test]
fn text_added_to_the_moved_component_stays_in_the_source() {
    for command in COMMANDS {
        let fixture = Fixture::new();
        let source = fixture.source.clone();
        fixture
            .racing(command, move |file, attempt| {
                if file == source && attempt == 1 {
                    let text = std::fs::read_to_string(file).unwrap();
                    let text = text
                        .replace("Moved body.\n", "Moved body.\n\nNew prompt\n")
                        .replace("Moved item\n", "Moved item\n- [ ] [#new] New item\n");
                    std::fs::write(file, text).unwrap();
                }
            })
            .unwrap();
        assert_moved_once(command, &fixture);
        for (text, count) in [("New prompt", 1), ("[#new] New item", 1)] {
            assert_eq!(
                fixture.source().matches(text).count(),
                count,
                "{}",
                command.name
            );
            assert!(!fixture.target().contains(text), "{}", command.name);
            assert!(
                !fixture.baseline(&fixture.source).contains(text),
                "{}",
                command.name
            );
        }
    }
}

#[test]
fn a_target_that_never_settles_leaves_the_source_whole() {
    for command in COMMANDS {
        let fixture = Fixture::new();
        let target = fixture.target.clone();
        let error = fixture
            .racing(command, move |file, attempt| {
                if file == target {
                    append_line(file, &format!("busy {attempt}"));
                }
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains("all 8 attempts"), "{error:#}");
        assert_eq!(fixture.source(), SOURCE, "{}", command.name);
        assert!(fixture.target().ends_with("busy 8\n"), "{}", command.name);
        assert!(
            !fixture.target().contains(command.moved[0]),
            "{}",
            command.name
        );
    }
}

#[test]
fn a_copy_that_carries_older_annotations_is_recognized() {
    let fixture = Fixture::new();
    let nested = SOURCE.replace(
        "### Re: Last\n",
        "### Re: Old\n\n> **[TRANSFER from from/source.md]** (2026-01-01T00:00:00Z)\n>\n### Re: Last\n",
    );
    std::fs::write(&fixture.source, nested).unwrap();
    let command = &COMMANDS[1];
    fixture.with_unwritable(&fixture.source, command);
    (command.run)(&fixture.source, &fixture.target).unwrap();
    assert_moved_once(command, &fixture);
    assert_eq!(fixture.target().matches("### Re: Old").count(), 1);
}

#[test]
fn a_target_created_by_another_writer_is_not_replaced() {
    let fixture = Fixture::new();
    std::fs::remove_file(&fixture.target).unwrap();
    let target = fixture.target.clone();
    let error = fixture
        .racing(&COMMANDS[1], move |file, attempt| {
            if file == target && attempt == 1 {
                std::fs::write(file, "someone else\n").unwrap();
            }
        })
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("failed to create"),
        "{error:#}"
    );
    assert_eq!(fixture.target(), "someone else\n");
    assert_eq!(fixture.source(), SOURCE);
}

#[test]
fn a_transfer_with_nothing_to_move_does_not_create_the_target() {
    let fixture = Fixture::new();
    std::fs::remove_file(&fixture.target).unwrap();
    transfer(
        &fixture.source,
        &fixture.target,
        "icebox",
        true,
        None,
        false,
    )
    .unwrap_err();
    assert!(!fixture.target.exists());
}

#[test]
fn moving_a_document_into_itself_is_refused() {
    for command in COMMANDS {
        let fixture = Fixture::new();
        let error = (command.run)(&fixture.source, &fixture.source).unwrap_err();
        assert!(format!("{error:#}").contains("same document"), "{error:#}");
        assert_eq!(fixture.source(), SOURCE);
    }
}

#[test]
fn a_referral_keeps_a_change_to_the_target() {
    let command = Command {
        name: "transfer --referral",
        run: |source, target| transfer(source, target, "exchange", true, None, true),
        moved: &[],
    };
    let fixture = Fixture::new();
    let target = fixture.target.clone();
    fixture
        .racing(&command, move |file, attempt| {
            if file == target && attempt == 1 {
                append_line(file, "concurrent target line");
            }
        })
        .unwrap();
    let text = fixture.target();
    assert_eq!(text.matches("<!-- agent:referral ").count(), 1, "{text}");
    assert!(text.ends_with("concurrent target line\n"), "{text}");
    assert!(!fixture.baseline(&fixture.target).contains("concurrent"));
    assert_eq!(fixture.source(), SOURCE);
}

/// Open `file` in an editor whose unsaved buffer is `buffer`. The editor never
/// acknowledges a write, as when its process hangs.
fn open_in_silent_editor(file: &Path, buffer: &str) {
    let document_hash = agent_doc_hash::document_id_for_path(file);
    agent_doc_reliable_sync_io::global_liveness_plane()
        .lock()
        .restore_liveness(&[agent_doc_reliable_sync_io::liveness::LivenessOp::Open {
            document_hash,
            pid: std::process::id().into(),
            tag: format!("extract-compare:{}", file.display()),
        }]);
    let saved = std::fs::read_to_string(file).unwrap();
    std::fs::write(file, buffer).unwrap();
    agent_doc_crdt_relay_io::register_replica_for_file(file, "editor:extract-compare")
        .unwrap()
        .expect("an open document has a replica");
    std::fs::write(file, saved).unwrap();
}

#[test]
fn the_unsaved_text_of_an_open_source_is_what_moves() {
    let fixture = Fixture::new();
    let unsaved = SOURCE.replace("Moved body.", "Moved body, unsaved.");
    open_in_silent_editor(&fixture.source, &unsaved);
    let result = run(&fixture.source, &fixture.target, None);
    let target = fixture.target();
    assert!(
        target.contains("Moved body, unsaved."),
        "{result:?}\n{target}"
    );
    // The editor owns the cut until it saves, and rerunning before that would
    // move the entry above this one.
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("both documents may hold it"), "{error}");
    assert!(
        error.contains("Do not run the command again before"),
        "{error}"
    );
    assert_eq!(fixture.source(), SOURCE);
}

#[test]
fn a_target_held_by_a_silent_editor_leaves_the_source_whole() {
    let fixture = Fixture::new();
    open_in_silent_editor(&fixture.target, TARGET);
    let error = run(&fixture.source, &fixture.target, None).unwrap_err();
    let error = format!("{error:#}");
    assert!(error.contains("nothing was removed from"), "{error}");
    assert_eq!(fixture.source(), SOURCE);
    assert_eq!(fixture.target(), TARGET);

    // The unsaved copy is recognized, and still does not count as saved.
    let error = run(&fixture.source, &fixture.target, None).unwrap_err();
    assert!(
        format!("{error:#}").contains("nothing was removed from"),
        "{error:#}"
    );
    assert_eq!(fixture.source(), SOURCE);
}
