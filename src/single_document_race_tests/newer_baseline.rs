//! `#q-e6af1a5b0ab5`: a single-document command against another command that
//! checkpoints a baseline while it runs.
//!
//! The baseline is what the agent has already seen. Text that is put back to an
//! older baseline shows up as new again, and a prompt that is folded into one is
//! never answered.

use super::*;
use crate::{history, notify};

const ANSWER: &str = "\n### Re: other\n\nOther answer.\n";
const PROMPT: &str = "\n❯ Typed prompt\n";
const EXCHANGE_END: &str = "<!-- /agent:exchange -->\n";

type CheckpointWriter = Box<dyn FnMut(usize, &Path)>;

thread_local! {
    static CHECKPOINT_WRITER: RefCell<Option<(usize, CheckpointWriter)>> =
        const { RefCell::new(None) };
}

/// Called by `compared_rewrite::Landed::checkpoint` after it chose a baseline
/// and before the ledger compares it.
pub(crate) fn run_checkpoint_writer(file: &Path) {
    CHECKPOINT_WRITER.with(|slot| {
        if let Some((attempts, writer)) = slot.borrow_mut().as_mut() {
            *attempts += 1;
            writer(*attempts, file);
        }
    });
}

/// Run `command` with `writer` racing each checkpoint. Returns the result and
/// the number of checkpoint attempts.
fn racing_the_checkpoint(
    writer: impl FnMut(usize, &Path) + 'static,
    command: impl FnOnce() -> anyhow::Result<()>,
) -> (anyhow::Result<()>, usize) {
    CHECKPOINT_WRITER.with(|slot| *slot.borrow_mut() = Some((0, Box::new(writer))));
    let result = command();
    let (attempts, _) = CHECKPOINT_WRITER
        .with(|slot| slot.borrow_mut().take())
        .unwrap();
    (result, attempts)
}

type Command = Box<dyn FnOnce(&Path) -> anyhow::Result<()>>;

fn checkpoint(file: &Path, text: &str) {
    agent_doc_snapshot_io::checkpoint_document_baseline(file, text, agent_doc_ops_log_io::log_op)
        .unwrap();
}

/// `text` with `entry` at the end of its exchange.
fn with_entry(text: &str, entry: &str) -> String {
    assert!(text.contains(EXCHANGE_END), "{text}");
    text.replace(EXCHANGE_END, &format!("{entry}{EXCHANGE_END}"))
}

fn patch_status(mode: PatchMode) -> Command {
    Box::new(move |file| patch::run(file, "status", mode, Some("three\n")))
}

/// Every command that checkpoints a baseline, on a [`TEMPLATE`] document in git
/// whose first commit holds an older exchange.
fn checkpointing_commands() -> Vec<(&'static str, Command)> {
    let (first, second) = (node_id(TEMPLATE, "First"), node_id(TEMPLATE, "Second"));
    let moved = second.clone();
    let anchor = first.clone();
    vec![
        (
            "convert",
            Box::new(|file| convert::run(file, Some(&AgentDocMode::Append), None, None)),
        ),
        (
            "exchange add-prompt",
            Box::new(|file| exchange::add_prompt_content(file, "Next question")),
        ),
        (
            "exchange add-response",
            Box::new(|file| {
                exchange::append_response_once(file, "third", "Third answer.").map(drop)
            }),
        ),
        (
            "exchange move",
            Box::new(move |file| exchange::move_node(file, &moved, &anchor, true)),
        ),
        (
            "exchange remove",
            Box::new(move |file| exchange::remove(file, &first)),
        ),
        (
            "history --restore",
            Box::new(|file| {
                let commit = notify_history::git(file.parent().unwrap(), &["rev-parse", "HEAD"]);
                history::restore(file, &commit)
            }),
        ),
        (
            "notify",
            Box::new(|file| {
                let items = ["[#sent] Sent item".to_string()];
                notify::run(
                    file,
                    Some("Rebuilt."),
                    None,
                    None,
                    false,
                    &items,
                    &[],
                    false,
                )
            }),
        ),
        ("patch replace", patch_status(PatchMode::Replace)),
        ("patch append", patch_status(PatchMode::Append)),
        ("patch prepend", patch_status(PatchMode::Prepend)),
    ]
}

/// Run every checkpointing command on `document` against `writer`, then `check`.
fn for_each_command(
    document: &str,
    writer: impl Fn(&Path) + Clone + 'static,
    check: impl Fn(&str, &Fixture),
) {
    let mut failures = Vec::new();
    for (name, command) in checkpointing_commands() {
        let (fixture, _) = notify_history::with_history(document);
        checkpoint(&fixture.file, TEMPLATE);
        let writer = writer.clone();
        let (result, _) = racing(
            move |attempt, file| {
                if attempt == 1 {
                    writer(file);
                }
            },
            || command(&fixture.file),
        );
        result.unwrap_or_else(|error| panic!("{name}: {error:#}\n{}", fixture.text()));
        let checked =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(name, &fixture)));
        if checked.is_err() {
            failures.push(name);
        }
    }
    assert!(failures.is_empty(), "failed for {failures:?}");
}

/// A response cycle answers and checkpoints while the command runs.
#[test]
fn an_answer_checkpointed_meanwhile_is_not_new_text_again() {
    for_each_command(
        TEMPLATE,
        |file| {
            let answered = with_entry(&std::fs::read_to_string(file).unwrap(), ANSWER);
            std::fs::write(file, &answered).unwrap();
            checkpoint(file, &answered);
        },
        |name, fixture| {
            assert!(fixture.text().contains("Other answer."), "{name}");
            assert_eq!(fixture.baseline(), fixture.text(), "{name}");
        },
    );
}

/// The other command checkpoints its answer without a prompt that was typed
/// while it ran.
#[test]
fn a_prompt_outside_the_newer_baseline_stays_unanswered() {
    for_each_command(
        TEMPLATE,
        |file| {
            let answered = with_entry(&std::fs::read_to_string(file).unwrap(), ANSWER);
            std::fs::write(file, with_entry(&answered, PROMPT)).unwrap();
            checkpoint(file, &answered);
        },
        |name, fixture| {
            let text = fixture.text();
            assert_eq!(text.matches("Typed prompt").count(), 1, "{name}\n{text}");
            assert_eq!(fixture.baseline(), text.replace(PROMPT, ""), "{name}");
        },
    );
}

/// The prompt was already in the document when the command read it, and the
/// checkpoint that lands meanwhile leaves it out.
#[test]
fn a_prompt_the_newer_baseline_left_out_is_not_folded_in() {
    let answered = with_entry(TEMPLATE, ANSWER);
    for_each_command(
        &with_entry(&answered, PROMPT),
        move |file| checkpoint(file, &answered),
        |name, fixture| {
            let text = fixture.text();
            assert_eq!(text.matches("Typed prompt").count(), 1, "{name}\n{text}");
            assert_eq!(fixture.baseline(), text.replace(PROMPT, ""), "{name}");
        },
    );
}

/// `mode --set` and `dogfood set` checkpoint nothing.
#[test]
fn a_frontmatter_command_leaves_the_newer_baseline_alone() {
    let commands: [fn(&Path) -> anyhow::Result<()>; 2] = [
        |file| mode::run(file, Some("append")),
        |file| dogfood_cmd::set(file, None, None, None),
    ];
    for command in commands {
        let fixture = Fixture::new(TEMPLATE);
        let (result, _) = racing(
            |attempt, file| {
                if attempt == 1 {
                    checkpoint(file, &with_entry(TEMPLATE, ANSWER));
                }
            },
            || command(&fixture.file),
        );
        result.unwrap();
        assert_eq!(fixture.baseline(), with_entry(TEMPLATE, ANSWER));
    }
}

/// A write that never lands leaves the newer baseline alone too.
#[test]
fn a_refused_write_leaves_the_newer_baseline_alone() {
    let fixture = Fixture::new(TEMPLATE);
    let (result, _) = racing(
        |attempt, file| {
            let text = std::fs::read_to_string(file).unwrap();
            std::fs::write(file, format!("{text}note {attempt}\n")).unwrap();
            checkpoint(file, &format!("{text}note {attempt}\n"));
        },
        || patch_status(PatchMode::Append)(&fixture.file),
    );
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("Nothing was written"), "{error}");
    assert_eq!(fixture.baseline(), fixture.text());
}

fn sorted_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
    lines.sort_unstable();
    lines
}

fn read(file: &Path) -> String {
    std::fs::read_to_string(file).unwrap()
}

/// The other command read the document before this one wrote it, and records its
/// baseline between this command's comparison and its checkpoint.
#[test]
fn a_checkpoint_between_the_comparison_and_the_write_is_kept() {
    for (name, command) in checkpointing_commands() {
        let (fixture, _) = notify_history::with_history(TEMPLATE);
        let (result, attempts) = racing_the_checkpoint(
            |attempt, file| {
                if attempt == 1 {
                    let text = read(file);
                    let end = if text.contains(EXCHANGE_END) {
                        with_entry(&text, ANSWER)
                    } else {
                        text + ANSWER
                    };
                    std::fs::write(file, end).unwrap();
                    checkpoint(file, &with_entry(TEMPLATE, ANSWER));
                }
            },
            || command(&fixture.file),
        );
        result.unwrap_or_else(|error| panic!("{name}: {error:#}"));
        assert_eq!(attempts, 2, "{name}");
        assert_eq!(
            sorted_lines(&fixture.baseline()),
            sorted_lines(&fixture.text()),
            "{name}"
        );
    }
}

/// The other command read the document after this one wrote it, so its baseline
/// already holds the change.
#[test]
fn a_change_the_newer_baseline_already_holds_is_not_added_twice() {
    for (name, command) in checkpointing_commands() {
        let (fixture, _) = notify_history::with_history(TEMPLATE);
        let (result, _) = racing_the_checkpoint(
            |attempt, file| {
                if attempt == 1 {
                    let text = read(file).replace("Second answer.", "Second answer, edited.");
                    std::fs::write(file, &text).unwrap();
                    checkpoint(file, &text);
                }
            },
            || command(&fixture.file),
        );
        result.unwrap_or_else(|error| panic!("{name}: {error:#}"));
        assert_eq!(fixture.baseline(), fixture.text(), "{name}");
    }
}

/// Another command took the change out of the document again, or put back what
/// this one removed.
#[test]
fn a_change_that_was_taken_out_again_does_not_come_back() {
    let fixture = Fixture::new(TEMPLATE);
    let (result, _) = racing_the_checkpoint(
        |attempt, file| {
            if attempt == 1 {
                std::fs::write(file, with_entry(TEMPLATE, ANSWER)).unwrap();
                checkpoint(file, &with_entry(TEMPLATE, ANSWER));
            }
        },
        || exchange::add_prompt_content(&fixture.file, "Next question"),
    );
    result.unwrap();
    assert_eq!(fixture.baseline(), with_entry(TEMPLATE, ANSWER));

    let fixture = Fixture::new(TEMPLATE);
    let first = node_id(TEMPLATE, "First");
    let (result, _) = racing_the_checkpoint(
        |attempt, file| {
            if attempt == 1 {
                std::fs::write(file, with_entry(TEMPLATE, ANSWER)).unwrap();
                checkpoint(file, &with_entry(TEMPLATE, ANSWER));
            }
        },
        || exchange::remove(&fixture.file, &first),
    );
    result.unwrap();
    assert_eq!(fixture.baseline(), with_entry(TEMPLATE, ANSWER));
}

/// The newer baseline holds component text that this patch never read. The patch
/// stays a diff instead of replacing that text.
#[test]
fn a_refused_change_leaves_the_newer_baseline_alone() {
    let fixture = Fixture::new(TEMPLATE);
    let newer = TEMPLATE.replace("two\n", "two\nunread\n");
    let (result, _) = racing_the_checkpoint(
        {
            let newer = newer.clone();
            move |attempt, file| {
                if attempt == 1 {
                    checkpoint(file, &newer);
                }
            }
        },
        || patch_status(PatchMode::Replace)(&fixture.file),
    );
    result.unwrap();
    assert!(fixture.text().contains("three\n"));
    assert_eq!(fixture.baseline(), newer);
}

#[test]
fn a_baseline_cleared_meanwhile_stays_cleared() {
    for (name, command) in checkpointing_commands() {
        let (fixture, _) = notify_history::with_history(TEMPLATE);
        let (result, _) = racing(
            |attempt, file| {
                if attempt == 1 {
                    agent_doc_snapshot_io::clear_document_baseline(file).unwrap();
                }
            },
            || command(&fixture.file),
        );
        result.unwrap_or_else(|error| panic!("{name}: {error:#}"));
        let baseline = agent_doc_snapshot_io::load_document_baseline(&fixture.file).unwrap();
        assert_eq!(baseline, None, "{name}");
    }
}

#[test]
fn a_checkpoint_that_always_loses_leaves_the_newest_baseline() {
    let fixture = Fixture::new(TEMPLATE);
    let newer = |attempt: usize| with_entry(TEMPLATE, &format!("\nAnswer {attempt}.\n"));
    let (result, attempts) = racing_the_checkpoint(
        move |attempt, file| checkpoint(file, &newer(attempt)),
        || patch_status(PatchMode::Append)(&fixture.file),
    );
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("was written, but its baseline"), "{error}");
    assert!(fixture.text().contains("three\n"));
    assert_eq!(fixture.baseline(), newer(attempts));
}

/// `agent-doc commit` drops a blockquote that is not in the baseline, so a
/// message that could not reach the baseline must not be committed.
#[test]
fn a_message_left_out_of_the_newer_baseline_is_not_committed() {
    let (fixture, _) = notify_history::with_history(TEMPLATE);
    let head = notify_history::git(fixture.dir.path(), &["rev-parse", "HEAD"]);
    let (result, _) = racing_the_checkpoint(
        |attempt, file| {
            if attempt == 1 {
                checkpoint(file, "No exchange here.\n");
            }
        },
        || {
            notify::run(
                &fixture.file,
                Some("Rebuilt."),
                None,
                None,
                true,
                &[],
                &[],
                false,
            )
        },
    );
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("Do not send it again"), "{error}");
    assert_eq!(fixture.text().matches("> Rebuilt.\n").count(), 1);
    assert_eq!(
        notify_history::git(fixture.dir.path(), &["rev-parse", "HEAD"]),
        head
    );
}

fn unanswered_prompt(file: &Path) -> bool {
    agent_doc_session_check_io::turn_admission(file, false)
        .unwrap()
        .steering
        .is_some()
}

/// What the operator sees: a prompt that the newer baseline left out is still
/// found by turn admission, so it is answered.
#[test]
fn admission_still_finds_a_prompt_the_newer_baseline_left_out() {
    let answered = with_entry(TEMPLATE, ANSWER);
    for (name, command) in checkpointing_commands() {
        // A conversion drops the exchange. A response that is added after the
        // prompt counts as its answer, whatever the baseline holds.
        if matches!(name, "convert" | "exchange add-response") {
            continue;
        }
        let (fixture, _) = notify_history::with_history(&with_entry(&answered, PROMPT));
        checkpoint(&fixture.file, TEMPLATE);
        let answered = answered.clone();
        let (result, _) = racing(
            move |attempt, file| {
                if attempt == 1 {
                    checkpoint(file, &answered);
                }
            },
            || command(&fixture.file),
        );
        result.unwrap_or_else(|error| panic!("{name}: {error:#}"));
        assert!(unanswered_prompt(&fixture.file), "{name}");
    }
}
