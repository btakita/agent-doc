//! `#q-05743df60840`: `notify` and `history --restore` against a writer that
//! lands between the command's read and its write.

use super::*;
use crate::{history, notify};

const BACKLOG: &str =
    "\n<!-- agent:backlog -->\n- [ ] [#kept] Kept item\n<!-- /agent:backlog -->\n";

fn with_backlog() -> String {
    format!("{TEMPLATE}{BACKLOG}")
}

fn send(file: &Path, message: Option<&str>, items: &[&str]) -> anyhow::Result<()> {
    send_with(file, message, items, false)
}

fn send_with(
    file: &Path,
    message: Option<&str>,
    items: &[&str],
    commit: bool,
) -> anyhow::Result<()> {
    let items: Vec<String> = items.iter().map(|item| item.to_string()).collect();
    notify::run(
        file,
        message,
        Some("sender"),
        None,
        commit,
        &items,
        &[],
        false,
    )
}

#[test]
fn notify_message_keeps_a_concurrent_change() {
    let fixture = Fixture::new(TEMPLATE);
    let text = fixture.keeps_the_note(|file| send(file, Some("Rebuilt."), &[]));
    assert_eq!(text.matches("> Rebuilt.\n").count(), 1, "{text}");
    fixture.assert_note_is_still_a_diff(&text);
}

#[test]
fn notify_backlog_item_keeps_a_concurrent_change() {
    let fixture = Fixture::new(&with_backlog());
    let text = fixture.keeps_the_note(|file| send(file, None, &["[#sent] Sent item"]));
    assert_eq!(text.matches("[#sent] Sent item").count(), 1, "{text}");
    assert!(text.contains("[#kept] Kept item"), "{text}");
    fixture.assert_note_is_still_a_diff(&text);
}

#[test]
fn notify_auto_created_backlog_keeps_a_concurrent_change() {
    let fixture = Fixture::new(TEMPLATE);
    let text =
        fixture.keeps_the_note(|file| send(file, Some("Rebuilt."), &["one more", "and another"]));
    assert_eq!(text.matches("<!-- agent:backlog").count(), 1, "{text}");
    assert_eq!(text.matches("one more").count(), 1, "{text}");
    assert_eq!(text.matches("and another").count(), 1, "{text}");
    assert_eq!(text.matches("> Rebuilt.\n").count(), 1, "{text}");
    fixture.assert_note_is_still_a_diff(&text);
}

#[test]
fn notify_does_not_repeat_an_item_another_writer_added() {
    let fixture = Fixture::new(&with_backlog());
    let (result, attempts) = racing(
        once(|text| text.replace("- [ ] [#kept]", "- [ ] [#sent] Sent item\n- [ ] [#kept]")),
        || {
            send(
                &fixture.file,
                Some("Rebuilt."),
                &["[#sent] Sent item", "[#also] Also"],
            )
        },
    );
    let text = fixture.text();
    result.unwrap_or_else(|error| panic!("{error:#}\n{text}"));
    assert_eq!(attempts, 2);
    for once in ["Sent item", "[#also] Also", "> Rebuilt.\n"] {
        assert_eq!(text.matches(once).count(), 1, "{once}\n{text}");
    }
}

#[test]
fn notify_stops_when_another_writer_took_its_item_id() {
    let fixture = Fixture::new(&with_backlog());
    let (result, _) = racing(
        once(|text| text.replace("- [ ] [#kept]", "- [ ] [#sent] Theirs\n- [ ] [#kept]")),
        || send(&fixture.file, Some("Rebuilt."), &["[#sent] Ours"]),
    );
    let error = format!("{:#}", result.expect_err(&fixture.text()));
    assert!(error.contains("Nothing was written"), "{error}");
    assert_eq!(
        fixture.text(),
        with_backlog().replace("- [ ] [#kept]", "- [ ] [#sent] Theirs\n- [ ] [#kept]")
    );
    assert_eq!(fixture.baseline(), with_backlog());
}

#[test]
fn a_notify_that_always_loses_leaves_the_document_and_baseline_alone() {
    let fixture = Fixture::new(TEMPLATE);
    let (result, attempts) = racing(
        |attempt, file| {
            let text = std::fs::read_to_string(file).unwrap();
            std::fs::write(file, format!("{text}note {attempt}\n")).unwrap();
        },
        || send(&fixture.file, Some("Rebuilt."), &["sent item"]),
    );
    let error = format!("{:#}", result.expect_err(&fixture.text()));
    assert!(error.contains("Nothing was written"), "{error}");
    let notes: String = (1..=attempts).map(|n| format!("note {n}\n")).collect();
    assert_eq!(fixture.text(), format!("{TEMPLATE}{notes}"));
    assert_eq!(fixture.baseline(), TEMPLATE);
}

#[test]
fn text_typed_in_the_recipients_live_editor_survives_a_notify() {
    let fixture = Fixture::new(TEMPLATE);
    let (result, text) = racing_an_editor(
        &fixture,
        "Second answer.\n",
        "Second answer.\n\n❯ Typed\n",
        |file| send(file, Some("Rebuilt."), &["sent item"]),
    );
    result.unwrap_or_else(|error| panic!("{error:#}\n{text}"));
    for once in ["❯ Typed\n", "> Rebuilt.\n", "sent item"] {
        assert_eq!(text.matches(once).count(), 1, "{once}\n{text}");
    }
    assert_eq!(fixture.text(), text);
    // The typed prompt stays a diff, so the recipient's next cycle answers it.
    assert_eq!(fixture.baseline(), text.replace("\n❯ Typed\n", ""));
}

pub(super) fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

/// A document with an older exchange in git. Returns that commit.
pub(super) fn with_history(current: &str) -> (Fixture, String) {
    let fixture = Fixture::new(current);
    let root = fixture.dir.path();
    git(root, &["init", "-q"]);
    std::fs::write(
        &fixture.file,
        "<!-- agent:exchange -->\nOld exchange.\n<!-- /agent:exchange -->\n",
    )
    .unwrap();
    git(root, &["add", "session.md"]);
    git(root, &["commit", "-q", "-m", "old"]);
    std::fs::write(&fixture.file, current).unwrap();
    let commit = git(root, &["rev-parse", "HEAD"]);
    (fixture, commit)
}

#[test]
fn history_restore_keeps_a_concurrent_change() {
    let (fixture, commit) = with_history(TEMPLATE);
    let text = fixture.keeps_the_note(|file| history::restore(file, &commit));
    assert!(
        text.contains("Old exchange.\n---\n\n### Re: first\n"),
        "{text}"
    );
    fixture.assert_note_is_still_a_diff(&text);
}

#[test]
fn history_restore_keeps_an_exchange_entry_it_had_not_read() {
    // The exchange was empty when the command read it, so the restore was going
    // to replace the whole component.
    let (head, rest) = TEMPLATE.split_once("### Re: first").unwrap();
    let empty = format!(
        "{head}{}",
        &rest[rest.find("<!-- /agent:exchange").unwrap()..]
    );
    let (fixture, commit) = with_history(&empty);
    let (result, attempts) = racing(
        once(|text| text.replace("<!-- /agent:exchange", "❯ Unread\n<!-- /agent:exchange")),
        || history::restore(&fixture.file, &commit),
    );
    result.unwrap();
    let text = fixture.text();
    assert!(text.contains("Old exchange.\n---\n\n❯ Unread\n"), "{text}");
    assert_eq!(attempts, 2);
    // The unread prompt is not in the baseline.
    assert!(fixture.baseline().contains("Old exchange.\n"));
    assert!(!fixture.baseline().contains("Unread"));
}

#[test]
fn text_typed_in_a_live_editor_survives_a_history_restore() {
    let (fixture, commit) = with_history(TEMPLATE);
    let (result, text) = racing_an_editor(
        &fixture,
        "Second answer.\n",
        "Second answer.\n\n❯ Typed\n",
        |file| history::restore(file, &commit),
    );
    result.unwrap_or_else(|error| panic!("{error:#}\n{text}"));
    for once in ["❯ Typed\n", "Old exchange.\n", "Second answer.\n"] {
        assert_eq!(text.matches(once).count(), 1, "{once}\n{text}");
    }
    assert_eq!(fixture.text(), text);
    assert_eq!(fixture.baseline(), text.replace("\n❯ Typed\n", ""));
}

/// `agent-doc commit` drops blockquotes that are not in the baseline, so a text
/// that another command checkpointed must reach the baseline of this one.
#[test]
fn a_committing_notifier_keeps_what_another_command_checkpointed() {
    let (fixture, _) = with_history(TEMPLATE);
    git(fixture.dir.path(), &["commit", "-q", "-am", "current"]);
    let (result, _) = racing(
        |attempt, file| {
            if attempt == 1 {
                let text = std::fs::read_to_string(file).unwrap().replace(
                    "Second answer.\n",
                    "Second answer.\n\n> **[NOTIFY]** (earlier)\n> Second.\n",
                );
                std::fs::write(file, &text).unwrap();
                agent_doc_snapshot_io::checkpoint_document_baseline(
                    file,
                    &text,
                    agent_doc_ops_log_io::log_op,
                )
                .unwrap();
            }
        },
        || send_with(&fixture.file, Some("First."), &[], true),
    );
    let text = fixture.text();
    result.unwrap_or_else(|error| panic!("{error:#}\n{text}"));
    let head = git(fixture.dir.path(), &["show", "HEAD:session.md"]);
    for once in ["> First.\n", "> Second.\n"] {
        assert_eq!(text.matches(once).count(), 1, "{once}\n{text}");
        assert_eq!(head.matches(once).count(), 1, "{once}\n{head}");
    }
}

#[test]
fn a_committing_notifier_keeps_a_prompt_typed_while_it_ran() {
    let (fixture, _) = with_history(TEMPLATE);
    git(fixture.dir.path(), &["commit", "-q", "-am", "current"]);
    let (result, _) = racing(
        once(|text| text.replace("Second answer.\n", "Second answer.\n\n❯ Typed\n")),
        || send_with(&fixture.file, Some("First."), &[], true),
    );
    let text = fixture.text();
    result.unwrap_or_else(|error| panic!("{error:#}\n{text}"));
    for once in ["> First.\n", "❯ Typed\n"] {
        assert_eq!(text.matches(once).count(), 1, "{once}\n{text}");
    }
    assert!(!fixture.baseline().contains("Typed"));
}
