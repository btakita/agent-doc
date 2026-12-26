//! `#q-05743df60840`: `agent-doc patch` against a writer that lands between its
//! read and its write. The `pre_patch` hook runs at exactly that point, so it
//! stands in for the other writer. Drives the real binary on temp documents.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const CONTROLLER_LAUNCH_REASON: &str =
    "patch race CLI fixture writes closed documents in a temp project";

const DOCUMENT: &str = "---\nagent_doc_session: patch-race\n---\n\n<!-- agent:status -->\nold status\n<!-- /agent:status -->\n\nNotes:\n";

/// A project whose `pre_patch` hook runs `edit` on the document once, then
/// passes the content through. Each run of the hook is recorded.
fn project(root: &Path, edit: &str) -> PathBuf {
    fs::create_dir_all(root.join(".agent-doc")).unwrap();
    fs::write(
        root.join("hook.sh"),
        format!("cat\necho run >> \"$(dirname \"$FILE\")/runs\"\n{edit}\n"),
    )
    .unwrap();
    fs::write(
        root.join(".agent-doc/config.toml"),
        "[components.status]\npre_patch = 'sh \"$(dirname \"$FILE\")/hook.sh\"'\n",
    )
    .unwrap();
    let file = root.join("session.md");
    fs::write(&file, DOCUMENT).unwrap();
    file
}

fn patch(file: &Path, content: &str) -> (Output, String) {
    let root = file.parent().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_agent-doc"))
        .env(
            agent_doc_controller_io::project_controller::TEST_CONTROLLER_LAUNCH_REASON_ENV,
            CONTROLLER_LAUNCH_REASON,
        )
        .env("AGENT_DOC_ROOT_CEILING_DIRECTORIES", root.parent().unwrap())
        .current_dir(root)
        .arg("patch")
        .arg(file)
        .args(["status", content])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output, stderr)
}

fn hook_runs(file: &Path) -> usize {
    fs::read_to_string(file.with_file_name("runs"))
        .unwrap()
        .lines()
        .count()
}

#[test]
fn a_change_elsewhere_in_the_document_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let file = project(dir.path(), "echo 'concurrent note' >> \"$FILE\"");

    let (output, stderr) = patch(&file, "new status");

    let document = fs::read_to_string(&file).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(document.contains("new status\n"), "{document}");
    assert!(!document.contains("old status"), "{document}");
    assert_eq!(
        document.matches("concurrent note\n").count(),
        1,
        "{document}"
    );
    assert_eq!(hook_runs(&file), 1, "the hook runs once per command");
    assert_eq!(stderr.matches("Patched component").count(), 1, "{stderr}");
}

#[test]
fn a_change_to_the_replaced_text_stops_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let file = project(
        dir.path(),
        "sed 's/old status/their status/' \"$FILE\" > \"$FILE.new\" && mv \"$FILE.new\" \"$FILE\"",
    );

    let (output, stderr) = patch(&file, "new status");

    let document = fs::read_to_string(&file).unwrap();
    assert!(!output.status.success(), "{document}\n{stderr}");
    assert_eq!(document, DOCUMENT.replace("old status", "their status"));
    assert!(stderr.contains("text it had not read"), "{stderr}");
    assert!(!stderr.contains("Patched component"), "{stderr}");
}
