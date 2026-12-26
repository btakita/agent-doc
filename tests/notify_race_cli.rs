//! `#q-05743df60840`: several `agent-doc notify` processes writing to one
//! document at once, each committing it. Drives the real binary on temp
//! documents in temp repositories.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};

const CONTROLLER_LAUNCH_REASON: &str =
    "notify race CLI fixture writes closed documents in a temp project";

const DOCUMENT: &str = "---\nagent_doc_session: notify-race\nagent_doc_format: template\n---\n\n<!-- agent:exchange patch=append -->\nFirst answer.\n<!-- /agent:exchange -->\n";

const NOTIFIERS: usize = 5;

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn notify(file: &Path, sender: usize) -> Child {
    let root = file.parent().unwrap();
    Command::new(env!("CARGO_BIN_EXE_agent-doc"))
        .env(
            agent_doc_controller_io::project_controller::TEST_CONTROLLER_LAUNCH_REASON_ENV,
            CONTROLLER_LAUNCH_REASON,
        )
        .env("AGENT_DOC_ROOT_CEILING_DIRECTORIES", root.parent().unwrap())
        .current_dir(root)
        .arg("notify")
        .arg(file)
        .arg(format!("Message from {sender}."))
        .args(["--source", "race"])
        .args(["--backlog-add", "shared item"])
        .args(["--backlog-add", &format!("item from {sender}")])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn notifiers_running_at_once_lose_nothing_and_add_nothing_twice() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
    let file = dir.path().join("session.md");
    fs::write(&file, DOCUMENT).unwrap();
    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["config", "user.name", "Notify Race"]);
    git(
        dir.path(),
        &["config", "user.email", "race@example.invalid"],
    );
    git(dir.path(), &["add", "session.md"]);
    git(dir.path(), &["commit", "-q", "-m", "initial"]);

    let children: Vec<Child> = (0..NOTIFIERS).map(|n| notify(&file, n)).collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stderr}");
    }

    let committed = git(dir.path(), &["show", "HEAD:session.md"]);
    for document in [fs::read_to_string(&file).unwrap(), committed] {
        let count = |text: &str| document.matches(text).count();
        assert_eq!(count("<!-- agent:backlog"), 1, "{document}");
        assert_eq!(count("shared item"), 1, "{document}");
        assert_eq!(count("First answer.\n"), 1, "{document}");
        for n in 0..NOTIFIERS {
            assert_eq!(count(&format!("> Message from {n}.\n")), 1, "{document}");
            assert_eq!(count(&format!("item from {n}\n")), 1, "{document}");
        }
    }
}
