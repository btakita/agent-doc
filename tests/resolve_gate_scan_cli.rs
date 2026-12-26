//! `#q-7c5335b746df`: `agent-doc resolve-gate` over a project where one
//! document cannot be written. Drives the real binary on temp documents.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const CONTROLLER_LAUNCH_REASON: &str =
    "resolve-gate CLI fixture scans a temp project of closed documents";

fn document(root: &Path, dir: &str) -> PathBuf {
    let dir = root.join(dir);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("session.md");
    fs::write(
        &file,
        "---\nagent_doc_session: gate-scan\n---\n\n<!-- agent:backlog -->\n- [/release] [#rel] Ship\n- [/deploy] [#dep] Deploy\n<!-- /agent:backlog -->\n",
    )
    .unwrap();
    file
}

fn resolve_gate(root: &Path, gate_type: &str) -> (Output, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-doc"))
        .env(
            agent_doc_controller_io::project_controller::TEST_CONTROLLER_LAUNCH_REASON_ENV,
            CONTROLLER_LAUNCH_REASON,
        )
        .env("AGENT_DOC_ROOT_CEILING_DIRECTORIES", root.parent().unwrap())
        .current_dir(root)
        .args(["resolve-gate", gate_type, "--scope", "."])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output, stderr)
}

#[test]
fn an_unwritable_document_fails_the_command_but_not_the_other_documents() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".agent-doc")).unwrap();
    let writable = [document(root, "first"), document(root, "third")];
    let locked = document(root, "second");
    let locked_dir = locked.parent().unwrap();
    fs::set_permissions(locked_dir, fs::Permissions::from_mode(0o555)).unwrap();

    let (failed, stderr) = resolve_gate(root, "release");
    fs::set_permissions(locked_dir, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(!failed.status.success(), "{stderr}");
    assert!(stderr.contains("\n- ./second/session.md: "), "{stderr}");
    assert!(
        !stderr.contains("./second/session.md: resolved"),
        "{stderr}"
    );
    assert!(stderr.contains("resolved 2 total [/release]"), "{stderr}");
    for file in &writable {
        let text = fs::read_to_string(file).unwrap();
        assert!(text.contains("- [x] [#rel] Ship"), "{text}");
        assert!(text.contains("- [/deploy] [#dep] Deploy"), "{text}");
    }
    assert!(
        fs::read_to_string(&locked)
            .unwrap()
            .contains("- [/release] [#rel] Ship")
    );

    let (retried, stderr) = resolve_gate(root, "release");
    assert!(retried.status.success(), "{stderr}");
    assert!(stderr.contains("resolved 1 total [/release]"), "{stderr}");
    let (again, stderr) = resolve_gate(root, "release");
    assert!(again.status.success(), "{stderr}");
    assert!(stderr.contains("no [/release] items found"), "{stderr}");
}
