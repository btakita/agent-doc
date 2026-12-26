//! `#q-a1916b38ef89`: a standalone `backlog done` against a concurrent writer
//! of the same detached document.
//!
//! CI run 50561112368 (2026-12-20) lost this race in
//! `realtime_completion_keeps_cycle_open_and_salient_checkpoint_reaches_editor_gate`.
//! The logged `current_hash` is the document after background maintenance
//! qualified the todo with `(source: agent:backlog [#preh])`; the logged
//! `expected_hash` is the same document before it. These tests land a write at
//! exactly that point, between the command's read and its compare-and-swap,
//! and run the real completion through the real runtime write path.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use agent_doc_element_backlog_io::BacklogCommandEffects;
use agent_doc_element_backlog_runtime_io::RUNTIME_BACKLOG_COMMAND_EFFECTS;

pub(super) type ConcurrentWrite = fn(usize, &str) -> Option<String>;

thread_local! {
    static CONCURRENT_WRITE: Cell<Option<ConcurrentWrite>> = const { Cell::new(None) };
    static WRITES_RACED: Cell<usize> = const { Cell::new(0) };
}

/// The runtime effects, with a concurrent writer that runs after each attempt
/// has derived its target and before the runtime compares and swaps.
struct RacingEffects;

static RACING_EFFECTS: RacingEffects = RacingEffects;

impl BacklogCommandEffects for RacingEffects {
    fn current_document_content(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        RUNTIME_BACKLOG_COMMAND_EFFECTS.current_document_content(file, source)
    }

    fn force_disk_document_content(&self, file: &Path, source: &str) -> anyhow::Result<String> {
        RUNTIME_BACKLOG_COMMAND_EFFECTS.force_disk_document_content(file, source)
    }

    fn converge_or_disk_write(
        &self,
        file: &Path,
        current_content: &str,
        target_content: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        let attempt = WRITES_RACED.with(|attempts| {
            attempts.set(attempts.get() + 1);
            attempts.get()
        });
        let write = CONCURRENT_WRITE
            .with(Cell::get)
            .expect("concurrent writer installed");
        if let Some(concurrent) = write(attempt, &std::fs::read_to_string(file)?) {
            std::fs::write(file, concurrent)?;
        }
        RUNTIME_BACKLOG_COMMAND_EFFECTS.converge_or_disk_write(
            file,
            current_content,
            target_content,
            reason,
        )
    }

    fn record_document_write_provenance(&self, file: &Path, content: &str) {
        RUNTIME_BACKLOG_COMMAND_EFFECTS.record_document_write_provenance(file, content);
    }
}

const DOCUMENT: &str = "\
---
agent_doc_session: backlog-done-race
agent_doc_format: template
agent: codex
---

<!-- agent:exchange -->
❯ Please reply
<!-- /agent:exchange -->

<!-- agent:queue -->
- do [#preh]
<!-- /agent:queue -->

<!-- agent:todo -->
- [ ] [#preh] Operator-visible completion
<!-- /agent:todo -->

<!-- agent:backlog -->
- [ ] [#preh] Finish the tracked item
- [ ] [#next] Keep this open
<!-- /agent:backlog -->
";

fn detached_document() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
    let file = dir.path().join("session.md");
    std::fs::write(&file, DOCUMENT).unwrap();
    let file = file.canonicalize().unwrap();
    (dir, file)
}

/// Run `command` while `concurrent` races every write attempt. Returns the
/// result, the number of write attempts, and the final document.
pub(super) fn run_racing(
    file: &Path,
    concurrent: ConcurrentWrite,
    command: impl FnOnce() -> anyhow::Result<()>,
) -> (anyhow::Result<()>, usize, String) {
    CONCURRENT_WRITE.with(|slot| slot.set(Some(concurrent)));
    WRITES_RACED.with(|attempts| attempts.set(0));
    let result =
        agent_doc_element_backlog_io::with_backlog_command_effects(&RACING_EFFECTS, command);
    (
        result,
        WRITES_RACED.with(Cell::get),
        std::fs::read_to_string(file).unwrap(),
    )
}

fn complete_racing(
    file: &Path,
    concurrent: ConcurrentWrite,
) -> (anyhow::Result<()>, usize, String) {
    run_racing(file, concurrent, || {
        super::complete_tracked_work_realtime(file, "preh")
    })
}

fn assert_completed_once(document: &str) {
    assert_eq!(
        document
            .matches("- [x] [#preh] Finish the tracked item")
            .count(),
        1,
        "{document}"
    );
    assert_eq!(
        document.matches("[#preh] Finish the tracked item").count(),
        1,
        "{document}"
    );
    assert_eq!(
        document
            .matches("- [x] [#preh] Operator-visible completion")
            .count(),
        1,
        "{document}"
    );
    assert_eq!(document.matches("~~do [#preh]~~").count(), 1, "{document}");
    assert!(
        document.contains("- [ ] [#next] Keep this open"),
        "{document}"
    );
}

/// The write that won in CI.
fn maintenance_qualifies_todo_source(attempt: usize, current: &str) -> Option<String> {
    (attempt == 1).then(|| {
        current.replace(
            "Operator-visible completion\n",
            "Operator-visible completion (source: agent:backlog [#preh])\n",
        )
    })
}

#[test]
fn done_recomputes_over_the_maintenance_write_that_won_in_ci() {
    let (_dir, file) = detached_document();
    let (result, attempts, document) = complete_racing(&file, maintenance_qualifies_todo_source);
    result.expect("a lost detached write race is derived again");
    assert_eq!(attempts, 2);
    assert_completed_once(&document);
    assert!(
        document.contains("Operator-visible completion (source: agent:backlog [#preh])"),
        "the concurrent write survives:\n{document}"
    );
    let ops = std::fs::read_to_string(file.parent().unwrap().join(".agent-doc/logs/ops.log"))
        .unwrap_or_default();
    assert_eq!(
        ops.matches("tracked_work_lost_write_retry").count(),
        1,
        "{ops}"
    );
    assert!(
        ops.contains("operation=backlog_done attempt=1 max=8"),
        "{ops}"
    );
}

#[test]
fn done_survives_a_whole_pass_of_consecutive_concurrent_writes() {
    fn four_writes(attempt: usize, current: &str) -> Option<String> {
        (attempt <= 4).then(|| format!("{current}concurrent line {attempt}\n"))
    }
    let (_dir, file) = detached_document();
    let (result, attempts, document) = complete_racing(&file, four_writes);
    result.expect("each lost race is derived again");
    assert_eq!(attempts, 5);
    assert_completed_once(&document);
    for line in 1..=4 {
        assert_eq!(
            document
                .matches(&format!("concurrent line {line}\n"))
                .count(),
            1,
            "{document}"
        );
    }
}

#[test]
fn done_is_not_applied_twice_when_the_concurrent_writer_completed_it() {
    fn completes_the_same_item(attempt: usize, current: &str) -> Option<String> {
        (attempt == 1).then(|| {
            current
                .replace("- do [#preh]", "- ~~do [#preh]~~")
                .replace("- [ ] [#preh]", "- [x] [#preh]")
        })
    }
    let (_dir, file) = detached_document();
    let (result, attempts, document) = complete_racing(&file, completes_the_same_item);
    result.expect("an already completed item is a success");
    assert_eq!(attempts, 1, "nothing was left to write");
    assert_completed_once(&document);
}

#[test]
fn done_reports_the_new_state_when_the_concurrent_writer_removed_the_item() {
    fn removes_the_item(attempt: usize, current: &str) -> Option<String> {
        (attempt == 1).then(|| {
            current
                .replace("- [ ] [#preh] Finish the tracked item\n", "")
                .replace("- [ ] [#preh] Operator-visible completion\n", "")
        })
    }
    let (_dir, file) = detached_document();
    let (result, attempts, document) = complete_racing(&file, removes_the_item);
    let error = result.expect_err("the item no longer exists");
    assert!(format!("{error:#}").contains("preh"), "{error:#}");
    assert_eq!(attempts, 1);
    assert!(
        !document.contains("Finish the tracked item"),
        "a retry must not resurrect a deleted item:\n{document}"
    );
}

#[test]
fn done_fails_clearly_when_every_attempt_loses() {
    fn always_writes(attempt: usize, current: &str) -> Option<String> {
        Some(format!("{current}concurrent line {attempt}\n"))
    }
    let (_dir, file) = detached_document();
    let (result, attempts, document) = complete_racing(&file, always_writes);
    let error = format!("{:#}", result.expect_err("the attempts are bounded"));
    assert_eq!(attempts, 8);
    assert!(
        error.contains("backlog_done was not applied")
            && error.contains("during all 8 attempts")
            && error.contains("Nothing was written"),
        "{error}"
    );
    let mut expected = DOCUMENT.to_string();
    for line in 1..=8 {
        expected.push_str(&format!("concurrent line {line}\n"));
    }
    assert_eq!(document, expected, "only the concurrent writes landed");
}
