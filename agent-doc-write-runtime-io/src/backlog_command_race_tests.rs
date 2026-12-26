//! `#q-0a15e6278919`: every standalone tracked-work command against a
//! concurrent writer that lands between the command's read and its write.
//!
//! The commands run through [`run_standalone`], the call the CLI makes, over
//! the real runtime write path.

use std::path::PathBuf;

use agent_doc_element_backlog::backlog::TrackedWorkList::{self, Backlog, Icebox, Review};
use agent_doc_element_backlog_io::backlog_cmd::{
    GateScanReport, TrackedWorkCommand as Command, add_ungate_tasks_for_review, resolve_gate_scan,
    run_standalone,
};

use super::backlog_done_race_tests::{ConcurrentWrite, run_racing};

const DOCUMENT: &str = "\
---
agent_doc_session: backlog-command-race
agent_doc_format: template
agent: codex
---

<!-- agent:exchange -->
❯ Please reply
<!-- /agent:exchange -->

<!-- agent:queue -->
- do [#aaa]
- do [#ccc]
<!-- /agent:queue -->

<!-- agent:backlog -->
- [ ] [#aaa] Alpha
- [ ] [#bbb] Beta
- [/release] [#ccc] Gamma
- [x] [#ddd] Delta
<!-- /agent:backlog -->

<!-- agent:icebox -->
- [ ] [#ice] Parked
<!-- /agent:icebox -->

<!-- agent:review -->
- [/] [#rev] Waiting
<!-- /agent:review -->

<!-- agent:done archive=session.done.md -->
<!-- /agent:done -->
";

const ARCHIVE: &str = "# Agent Doc Completed Work\n\n- 2026-12-01 [#old] Old work\n";

struct Fixture {
    _dir: tempfile::TempDir,
    file: PathBuf,
}

impl Fixture {
    fn new(document: &str) -> Self {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/logs")).unwrap();
        std::fs::write(dir.path().join("session.done.md"), ARCHIVE).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, document).unwrap();
        let file = file.canonicalize().unwrap();
        Self { _dir: dir, file }
    }

    fn archive_path(&self) -> PathBuf {
        self.file.with_file_name("session.done.md")
    }

    fn archive(&self) -> String {
        std::fs::read_to_string(self.archive_path()).unwrap()
    }

    fn race(
        &self,
        list: TrackedWorkList,
        command: Command,
        concurrent: ConcurrentWrite,
    ) -> (anyhow::Result<()>, usize, String) {
        run_racing(&self.file, concurrent, || {
            run_standalone(&self.file, list, &command)
        })
    }
}

fn appends_a_line_once(attempt: usize, current: &str) -> Option<String> {
    (attempt == 1).then(|| format!("{current}concurrent line\n"))
}

fn text(value: &str) -> String {
    value.to_string()
}

/// The command loses its first write, lands on the second, and keeps the
/// other writer's line.
fn lands_on_the_second_write(fixture: &Fixture, list: TrackedWorkList, command: Command) -> String {
    let (result, attempts, document) = fixture.race(list, command, appends_a_line_once);
    result.expect("a lost write race is derived again");
    assert_eq!(attempts, 2, "{document}");
    assert_eq!(document.matches("concurrent line\n").count(), 1);
    document
}

macro_rules! survives_a_concurrent_write {
    ($($name:ident: $list:expr, $command:expr, has [$($has:expr),*], lacks [$($lacks:expr),*];)*) => {$(
        #[test]
        fn $name() {
            let document =
                lands_on_the_second_write(&Fixture::new(DOCUMENT), $list, $command);
            $(assert_eq!(document.matches($has).count(), 1, "{}\n{document}", $has);)*
            $(assert!(!document.contains($lacks), "{}\n{document}", $lacks);)*
        }
    )*};
}

survives_a_concurrent_write! {
    add: Backlog, Command::Add { item: text("New work"), gated: false },
        has ["] New work\n"], lacks [];
    add_gated: Backlog, Command::Add { item: text("[#gat] Gated work"), gated: true },
        has ["- [/] [#gat] Gated work\n"], lacks [];
    icebox_add: Icebox, Command::Add { item: text("[#prk] Parked work"), gated: false },
        has ["- [ ] [#prk] Parked work\n"], lacks [];
    upsert_inserts: Backlog, Command::Upsert { key: text("[JIRA:1]"), text: text("Synced") },
        has ["[JIRA:1] Synced\n"], lacks [];
    upsert_updates: Backlog, Command::Upsert { key: text("Beta"), text: text("Beta synced") },
        has ["- [ ] [#bbb] Beta synced\n"], lacks ["] Beta\n"];
    remove: Backlog, Command::Remove { target: text("bbb"), contains: false },
        has ["[#aaa] Alpha"], lacks ["Beta"];
    icebox_remove: Icebox, Command::Remove { target: text("Park"), contains: true },
        has [], lacks ["Parked"];
    edit: Backlog, Command::Edit { id: text("bbb"), text: text("Beta two") },
        has ["- [ ] [#bbb] Beta two\n"], lacks ["] Beta\n"];
    icebox_edit: Icebox, Command::Edit { id: text("ice"), text: text("Parked two") },
        has ["- [ ] [#ice] Parked two\n"], lacks ["] Parked\n"];
    clear: Backlog, Command::Clear,
        has ["[#ice] Parked"], lacks ["Alpha", "Beta", "Gamma", "Delta"];
    icebox_clear: Icebox, Command::Clear,
        has ["[#aaa] Alpha"], lacks ["Parked"];
    resolve_gate: Backlog, Command::ResolveGate { gate_type: text("release") },
        has ["- [x] [#ccc] Gamma\n"], lacks ["[/release]"];
    set_gate_type: Backlog, Command::SetGateType { id: text("ccc"), gate_type: text("deploy") },
        has ["- [/deploy] [#ccc] Gamma\n"], lacks ["[/release]"];
    set_attr: Backlog, Command::SetAttr { attr: text("queue"), value: Some(text("sync")) },
        has ["<!-- agent:backlog queue=sync -->"], lacks [];
    review_set_attr: Review, Command::SetAttr { attr: text("priority"), value: None },
        has ["<!-- agent:review priority -->"], lacks [];
    requeue: Backlog, Command::Requeue { ids: vec![text("bbb")] },
        has ["do [#bbb]"], lacks [];
}

#[test]
fn unset_attr() {
    let fixture =
        Fixture::new(&DOCUMENT.replace("agent:backlog -->\n- ", "agent:backlog priority -->\n- "));
    let document = lands_on_the_second_write(
        &fixture,
        Backlog,
        Command::UnsetAttr {
            attr: text("priority"),
        },
    );
    assert!(document.contains("<!-- agent:backlog -->"), "{document}");
}

#[test]
fn backfill() {
    let fixture = Fixture::new(&DOCUMENT.replace("- [ ] [#bbb] Beta", "- Beta"));
    let document = lands_on_the_second_write(&fixture, Backlog, Command::Backfill);
    let beta = document.lines().find(|line| line.ends_with(" Beta"));
    assert!(beta.unwrap().starts_with("- [ ] [#"), "{document}");
}

#[test]
fn reorder_moves_the_backlog_and_its_queue_mirror_in_one_write() {
    let document = lands_on_the_second_write(
        &Fixture::new(DOCUMENT),
        Backlog,
        Command::Reorder {
            ids: vec![text("ccc"), text("aaa")],
        },
    );
    for (first, second) in [("[#ccc] Gamma", "[#aaa] Alpha"), ("do [#ccc]", "do [#aaa]")] {
        assert!(document.find(first) < document.find(second), "{document}");
    }
}

#[test]
fn review_ungate_tasks() {
    let fixture = Fixture::new(DOCUMENT);
    let mut added = Vec::new();
    let (result, attempts, document) = run_racing(&fixture.file, appends_a_line_once, || {
        added = add_ungate_tasks_for_review(&fixture.file)?.added;
        Ok(())
    });
    result.expect("a lost write race is derived again");
    assert_eq!((attempts, added.len()), (2, 1), "{document}");
    assert!(document.contains("concurrent line\n"), "{document}");
}

#[test]
fn set_verify_keeps_the_time_the_command_started() {
    fn slow_writer(attempt: usize, current: &str) -> Option<String> {
        (attempt == 1).then(|| {
            std::thread::sleep(std::time::Duration::from_millis(2100));
            format!("{current}concurrent line\n")
        })
    }
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let fixture = Fixture::new(DOCUMENT);
    let started = now();
    let (result, attempts, document) = fixture.race(
        Backlog,
        Command::SetVerify {
            id: text("ccc"),
            spec: text("verify=ops_log:shipped"),
        },
        slow_writer,
    );
    result.expect("a lost write race is derived again");
    assert_eq!(attempts, 2);
    assert!(document.contains("concurrent line\n"));
    let stamped = (started..=started + 1).any(|at| document.contains(&at.to_string()));
    assert!(
        stamped,
        "a marker logged between the attempts must count:\n{document}"
    );
}

#[test]
fn reap_archives_the_item_once() {
    let fixture = Fixture::new(DOCUMENT);
    let document = lands_on_the_second_write(&fixture, Backlog, Command::Reap);
    assert!(!document.contains("Delta"), "{document}");
    let archive = fixture.archive();
    assert_eq!(archive.matches("[#ddd] Delta").count(), 1, "{archive}");
    assert!(archive.contains("[#old] Old work"), "{archive}");
}

#[test]
fn reap_leaves_no_archive_entry_for_an_item_reopened_meanwhile() {
    fn unchecks_the_item(attempt: usize, current: &str) -> Option<String> {
        (attempt == 1).then(|| current.replace("- [x] [#ddd]", "- [ ] [#ddd]"))
    }
    let fixture = Fixture::new(DOCUMENT);
    let (result, attempts, document) = fixture.race(Backlog, Command::Reap, unchecks_the_item);
    result.expect("nothing is left to reap");
    assert_eq!(attempts, 1);
    assert!(document.contains("- [ ] [#ddd] Delta"), "{document}");
    assert_eq!(
        fixture.archive(),
        ARCHIVE,
        "the first attempt's entry is undone"
    );
}

#[test]
fn reopen_does_not_lose_the_item_it_took_from_the_archive() {
    let fixture = Fixture::new(DOCUMENT);
    let command = Command::Reopen {
        id: text("old"),
        queue: true,
    };
    let document = lands_on_the_second_write(&fixture, Backlog, command);
    assert_eq!(
        document.matches("- [ ] [#old] Old work").count(),
        1,
        "{document}"
    );
    assert_eq!(document.matches("do [#old]").count(), 1, "{document}");
    assert!(
        !fixture.archive().contains("Old work"),
        "{}",
        fixture.archive()
    );
}

#[test]
fn reopen_that_never_lands_leaves_the_archive_as_it_was() {
    fn always_writes(_: usize, current: &str) -> Option<String> {
        Some(format!("{current}concurrent line\n"))
    }
    let fixture = Fixture::new(DOCUMENT);
    let command = Command::Reopen {
        id: text("old"),
        queue: false,
    };
    let (result, attempts, document) = fixture.race(Backlog, command, always_writes);
    let error = format!("{:#}", result.expect_err("the attempts are bounded"));
    assert_eq!(attempts, 8);
    assert!(error.contains("backlog_reopen was not applied"), "{error}");
    assert!(!document.contains("Old work"), "{document}");
    assert_eq!(fixture.archive(), ARCHIVE);
}

/// The other writer changed the very item (or list) this command discards.
/// The command stops, and the other writer's text is still there.
fn refuses_to_discard(
    list: TrackedWorkList,
    command: Command,
    winner: ConcurrentWrite,
    kept: &str,
) {
    let fixture = Fixture::new(DOCUMENT);
    let (result, attempts, document) = fixture.race(list, command, winner);
    let error = format!(
        "{:#}",
        result.expect_err("unread text must not be discarded")
    );
    assert_eq!(attempts, 1, "{error}");
    assert!(
        error.contains("would discard text it had not read")
            && error.contains(kept)
            && error.contains("Nothing was written"),
        "{error}"
    );
    assert_eq!(
        document,
        winner(1, DOCUMENT).unwrap(),
        "only the other write landed"
    );
}

fn rewords_beta(attempt: usize, current: &str) -> Option<String> {
    (attempt == 1).then(|| current.replace("] Beta\n", "] Beta reworded elsewhere\n"))
}

fn adds_a_beta_item(attempt: usize, current: &str) -> Option<String> {
    (attempt == 1)
        .then(|| current.replace("- [ ] [#bbb]", "- [ ] [#new] Beta newcomer\n- [ ] [#bbb]"))
}

#[test]
fn edit_refuses_when_the_same_item_was_reworded() {
    let command = Command::Edit {
        id: text("bbb"),
        text: text("Beta two"),
    };
    refuses_to_discard(Backlog, command, rewords_beta, "Beta reworded elsewhere");
}

#[test]
fn upsert_refuses_when_the_same_item_was_reworded() {
    let command = Command::Upsert {
        key: text("Beta"),
        text: text("Beta synced"),
    };
    refuses_to_discard(Backlog, command, rewords_beta, "Beta reworded elsewhere");
}

#[test]
fn upsert_refuses_when_its_key_appeared_with_other_text() {
    fn adds_the_key(attempt: usize, current: &str) -> Option<String> {
        (attempt == 1)
            .then(|| current.replace("- [ ] [#bbb]", "- [ ] [#new] [JIRA:1] Theirs\n- [ ] [#bbb]"))
    }
    let command = Command::Upsert {
        key: text("[JIRA:1]"),
        text: text("Ours"),
    };
    refuses_to_discard(Backlog, command, adds_the_key, "[JIRA:1] Theirs");
}

#[test]
fn remove_refuses_when_the_same_item_was_reworded() {
    let command = Command::Remove {
        target: text("bbb"),
        contains: false,
    };
    refuses_to_discard(Backlog, command, rewords_beta, "Beta reworded elsewhere");
}

#[test]
fn remove_contains_refuses_a_match_added_meanwhile() {
    let command = Command::Remove {
        target: text("Beta"),
        contains: true,
    };
    refuses_to_discard(Backlog, command, adds_a_beta_item, "Beta newcomer");
}

#[test]
fn clear_refuses_when_an_item_was_added_meanwhile() {
    refuses_to_discard(Backlog, Command::Clear, adds_a_beta_item, "Beta newcomer");
}

#[test]
fn edit_keeps_a_completion_that_landed_meanwhile() {
    fn completes_beta(attempt: usize, current: &str) -> Option<String> {
        (attempt == 1).then(|| current.replace("- [ ] [#bbb]", "- [x] [#bbb]"))
    }
    let command = Command::Edit {
        id: text("bbb"),
        text: text("Beta two"),
    };
    let (result, attempts, document) =
        Fixture::new(DOCUMENT).race(Backlog, command, completes_beta);
    result.expect("only the text is replaced");
    assert_eq!(attempts, 2);
    assert!(document.contains("- [x] [#bbb] Beta two\n"), "{document}");
}

#[test]
fn remove_succeeds_when_the_same_item_is_already_gone() {
    fn removes_beta(attempt: usize, current: &str) -> Option<String> {
        (attempt == 1).then(|| current.replace("- [ ] [#bbb] Beta\n", ""))
    }
    let command = Command::Remove {
        target: text("bbb"),
        contains: false,
    };
    let (result, attempts, document) = Fixture::new(DOCUMENT).race(Backlog, command, removes_beta);
    result.expect("the item is gone, as asked");
    assert_eq!(attempts, 1);
    assert_eq!(document, removes_beta(1, DOCUMENT).unwrap());
}

#[test]
fn add_is_not_applied_twice_when_the_same_item_was_added_meanwhile() {
    fn adds_the_same_item(attempt: usize, current: &str) -> Option<String> {
        (attempt == 1)
            .then(|| current.replace("- [ ] [#aaa]", "- [ ] [#mine] New work\n- [ ] [#aaa]"))
    }
    let command = Command::Add {
        item: text("[#mine] New work"),
        gated: false,
    };
    let (result, attempts, document) =
        Fixture::new(DOCUMENT).race(Backlog, command, adds_the_same_item);
    result.expect("the item is tracked, as asked");
    assert_eq!(attempts, 1);
    assert_eq!(document.matches("New work").count(), 1, "{document}");
}

#[test]
fn add_refuses_an_id_another_writer_took_meanwhile() {
    fn takes_the_id(attempt: usize, current: &str) -> Option<String> {
        (attempt == 1)
            .then(|| current.replace("- [ ] [#aaa]", "- [ ] [#mine] Theirs\n- [ ] [#aaa]"))
    }
    let command = Command::Add {
        item: text("[#mine] Ours"),
        gated: false,
    };
    let (result, _, document) = Fixture::new(DOCUMENT).race(Backlog, command, takes_the_id);
    let error = format!(
        "{:#}",
        result.expect_err("the id belongs to another item now")
    );
    assert!(
        error.contains("mine") && !error.contains("changed after"),
        "{error}"
    );
    assert_eq!(document, takes_the_id(1, DOCUMENT).unwrap());
}

#[test]
fn add_does_not_blame_itself_for_an_item_removed_meanwhile() {
    fn removes_beta(attempt: usize, current: &str) -> Option<String> {
        (attempt == 1).then(|| current.replace("- [ ] [#bbb] Beta\n", ""))
    }
    let command = Command::Add {
        item: text("New work"),
        gated: false,
    };
    let (result, attempts, document) = Fixture::new(DOCUMENT).race(Backlog, command, removes_beta);
    result.expect("the read-back compares with the document the add landed on");
    assert_eq!(attempts, 2);
    assert!(
        document.contains("] New work\n") && !document.contains("Beta"),
        "{document}"
    );
}

#[test]
fn a_command_the_list_does_not_support_writes_nothing() {
    let command = Command::Requeue {
        ids: vec![text("ice")],
    };
    let (result, attempts, document) =
        Fixture::new(DOCUMENT).race(Icebox, command, appends_a_line_once);
    let error = format!("{:#}", result.expect_err("parked work has no queue head"));
    assert!(
        error.contains("agent:icebox does not support `requeue`"),
        "{error}"
    );
    assert_eq!((attempts, document.as_str()), (0, DOCUMENT));
}

/// The closeout's automatic `gate`, then `done`: the gate loses its write.
#[test]
fn automatic_gate_and_done() {
    let fixture = Fixture::new(DOCUMENT);
    let (result, attempts, document) = run_racing(&fixture.file, appends_a_line_once, || {
        agent_doc_session_check_io::auto_apply_pending_done_id(&fixture.file, "bbb")
    });
    result.expect("a lost write race is derived again");
    assert_eq!(attempts, 3, "gate twice, done once:\n{document}");
    assert!(document.contains("- [x] [#bbb] Beta\n"), "{document}");
    assert!(document.contains("concurrent line\n"), "{document}");
}

/// Run the project-wide scan over the fixture while `concurrent` races it.
fn scan_racing(fixture: &Fixture, concurrent: ConcurrentWrite) -> (GateScanReport, usize, String) {
    let mut report = None;
    let (_, attempts, document) = run_racing(&fixture.file, concurrent, || {
        report = Some(resolve_gate_scan("release", fixture._dir.path()));
        Ok(())
    });
    (report.unwrap(), attempts, document)
}

/// `#q-7c5335b746df`: the scan used to write the text it derived from its own
/// read over whatever the document held by then.
#[test]
fn project_scan_keeps_a_concurrent_write() {
    let (report, attempts, document) = scan_racing(&Fixture::new(DOCUMENT), appends_a_line_once);
    report.ensure_complete("release").unwrap();
    assert_eq!((report.resolved, attempts), (1, 2), "{document}");
    assert!(document.contains("- [x] [#ccc] Gamma\n"), "{document}");
    assert_eq!(document.matches("concurrent line\n").count(), 1);
}

#[test]
fn project_scan_does_not_claim_a_gate_another_writer_resolved() {
    fn resolves_the_gate(attempt: usize, current: &str) -> Option<String> {
        (attempt == 1).then(|| current.replace("- [/release] [#ccc]", "- [x] [#ccc]"))
    }
    let (report, attempts, document) = scan_racing(&Fixture::new(DOCUMENT), resolves_the_gate);
    report.ensure_complete("release").unwrap();
    assert_eq!((report.resolved, attempts), (0, 1), "{document}");
    assert_eq!(document, resolves_the_gate(1, DOCUMENT).unwrap());
}

#[test]
fn project_scan_names_a_document_it_cannot_write_and_resolves_the_others() {
    fn never_lets_the_busy_document_settle(attempt: usize, current: &str) -> Option<String> {
        current
            .contains("] Busy\n")
            .then(|| format!("{current}concurrent line {attempt}\n"))
    }
    let fixture = Fixture::new(DOCUMENT);
    let busy = fixture.file.with_file_name("busy.md");
    let last = fixture.file.with_file_name("zlast.md");
    std::fs::write(&busy, DOCUMENT.replace("] Gamma\n", "] Busy\n")).unwrap();
    std::fs::write(&last, DOCUMENT).unwrap();

    let (report, _, document) = scan_racing(&fixture, never_lets_the_busy_document_settle);

    assert_eq!(report.resolved, 2, "{:?}", report.failed);
    for other in [document, std::fs::read_to_string(&last).unwrap()] {
        assert!(other.contains("- [x] [#ccc] Gamma\n"), "{other}");
    }
    let busy = std::fs::read_to_string(&busy).unwrap();
    assert!(busy.contains("- [/release] [#ccc] Busy\n"), "{busy}");
    let error = format!("{:#}", report.ensure_complete("release").unwrap_err());
    assert!(error.contains("busy.md"), "{error}");
    assert!(!error.contains("session.md"), "{error}");
    assert!(!error.contains("zlast.md"), "{error}");
}
