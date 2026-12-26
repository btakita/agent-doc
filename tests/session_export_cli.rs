use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use tempfile::TempDir;

fn agent_doc() -> Command {
    Command::cargo_bin("agent-doc").unwrap()
}

#[test]
fn export_help_lists_check() {
    agent_doc()
        .arg("export")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--check"))
        .stdout(predicate::str::contains("--output"));
}

#[test]
fn export_and_check_round_trip_from_the_cli() {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join(".agent-doc")).unwrap();
    let document = dir.path().join("notes.md");
    fs::write(&document, "# Notes\n\nKeep this sentence.\n").unwrap();
    fs::write(dir.path().join("notes.done.md"), "done\n").unwrap();
    fs::write(dir.path().join("README.md"), "not the session\n").unwrap();
    fs::write(dir.path().join(".agent-doc/state.db"), "runtime\n").unwrap();
    let output = dir.path().join("handoff");

    agent_doc()
        .current_dir(dir.path())
        .arg("export")
        .arg(&document)
        .arg("--output")
        .arg(&output)
        .assert()
        .success()
        .stdout(predicate::str::contains("document: notes.md"))
        .stdout(predicate::str::contains("agent-doc init"))
        .stdout(predicate::str::contains("agent-doc run"));

    let packaged = fs::read_to_string(output.join("notes.md")).unwrap();
    assert!(packaged.contains("Keep this sentence."));
    assert!(output.join("notes.done.md").is_file());
    assert!(!output.join("README.md").exists());
    assert!(!output.join(".agent-doc").exists());

    agent_doc()
        .arg("export")
        .arg("--check")
        .arg(&output)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "session export ok: 2 files, document notes.md",
        ));
}

#[test]
fn export_accepts_a_relative_output_name() {
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join(".agent-doc")).unwrap();
    fs::write(dir.path().join("notes.md"), "# Notes\n").unwrap();

    agent_doc()
        .current_dir(dir.path())
        .arg("export")
        .arg("notes.md")
        .arg("--output")
        .arg("handoff")
        .assert()
        .success()
        .stdout(predicate::str::contains("document: notes.md"));

    let packaged = fs::read_to_string(dir.path().join("handoff/notes.md")).unwrap();
    assert!(packaged.contains("# Notes"));
    assert!(
        dir.path()
            .join("handoff/agent-doc-session-export.json")
            .is_file()
    );
}

#[test]
fn export_of_a_missing_document_fails() {
    let dir = TempDir::new().unwrap();
    agent_doc()
        .arg("export")
        .arg(dir.path().join("missing.md"))
        .arg("--output")
        .arg(dir.path().join("handoff"))
        .assert()
        .failure();
}
