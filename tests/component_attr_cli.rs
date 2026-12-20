//! `agent-doc component attr` edits any component's opening marker
//! (`#componentattr`, agent-doc-bugs.md 2026-12-20).
//!
//! haiven-dev `tasks/sdk/sdk-dev.md` carried
//! `## Active <!-- agent:active priority preset=#sdk-release-goal go -->`; the
//! attributes do nothing on `agent:active`, the document has two queues so
//! maintenance could not move them, and no command edited a non-queue marker,
//! so the session told the operator to hand-edit the live document. These
//! drive the real binary on a temp document.
use std::fs;
use std::process::Command;

const CONTROLLER_LAUNCH_REASON: &str =
    "component attr CLI fixture drives component attr against a temp document";

fn git(root: &std::path::Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_agent_doc(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_agent-doc"))
        .env(
            agent_doc_controller_io::project_controller::TEST_CONTROLLER_LAUNCH_REASON_ENV,
            CONTROLLER_LAUNCH_REASON,
        )
        .env("AGENT_DOC_ROOT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn assert_ok(output: &std::process::Output, what: &str) -> String {
    assert!(
        output.status.success(),
        "{what} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn assert_refused(output: &std::process::Output, needle: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains(needle),
        "expected a refusal containing {needle:?}\nstderr:\n{stderr}"
    );
}

const ACTIVE_BEFORE: &str = "## Active <!-- agent:active priority preset=#sdk-release-goal go -->";
const ACTIVE_AFTER: &str = "## Active <!-- agent:active priority -->";

fn session(dir: &std::path::Path) -> std::path::PathBuf {
    fs::create_dir_all(dir.join(".agent-doc/locks")).unwrap();
    let doc = dir.join("session.md");
    let content = format!(
        concat!(
            "---\nagent_doc_session: component-attr\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: setup — gpt-5 · 2026-12-20T08:00-04:00\n\nReady.\n",
            "<!-- agent:boundary:keep -->\n",
            "<!-- /agent:exchange -->\n\n",
            "{active}\n",
            "- [#alpha] fix the alpha defect\n",
            "<!-- /agent:active -->\n\n",
            "## scratch <!-- agent:run id=\"scratch\" subagents -->\n",
            "- do [#alpha]\n",
            "<!-- /agent:run -->\n\n",
            "## main <!-- agent:run id=\"main\" subagents -->\n",
            "<!-- /agent:run -->\n\n",
            "## Backlog <!-- agent:backlog -->\n",
            "- [ ] [#alpha] fix the alpha defect\n",
            "<!-- /agent:backlog -->\n",
        ),
        active = ACTIVE_BEFORE,
    );
    fs::write(&doc, &content).unwrap();
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test User"]);
    git(dir, &["add", "session.md"]);
    git(dir, &["commit", "-q", "--no-verify", "-m", "initial"]);
    doc
}

#[test]
fn removes_misplaced_preset_and_go_from_active_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let doc = session(dir.path());
    let path = doc.to_str().unwrap();
    let before = fs::read_to_string(&doc).unwrap();
    let args = [
        "component",
        "attr",
        path,
        "--component",
        "active",
        "--remove",
        "preset",
        "--remove",
        "go",
    ];

    let mut dry = args.to_vec();
    dry.push("--dry-run");
    let stdout = assert_ok(&run_agent_doc(dir.path(), &dry), "component attr --dry-run");
    assert!(
        stdout.contains("would change (dry run, not written)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("+ <!-- agent:active priority -->"),
        "{stdout}"
    );
    assert_eq!(
        fs::read_to_string(&doc).unwrap(),
        before,
        "dry run writes nothing"
    );

    let stdout = assert_ok(&run_agent_doc(dir.path(), &args), "component attr");
    assert!(
        stdout.contains(":15: `agent:active` attributes updated"),
        "{stdout}"
    );
    assert_eq!(
        fs::read_to_string(&doc).unwrap(),
        before.replace(ACTIVE_BEFORE, ACTIVE_AFTER),
        "only the agent:active opening marker changes"
    );

    let stdout = assert_ok(&run_agent_doc(dir.path(), &args), "component attr (again)");
    assert!(stdout.contains("already satisfied"), "{stdout}");
}

#[test]
fn refuses_ignored_sets_and_ambiguous_queue_targets_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let doc = session(dir.path());
    let path = doc.to_str().unwrap();
    let before = fs::read_to_string(&doc).unwrap();

    assert_refused(
        &run_agent_doc(
            dir.path(),
            &[
                "component",
                "attr",
                path,
                "--component",
                "backlog",
                "--set",
                "auto",
            ],
        ),
        "would be ignored or invalid",
    );
    assert_refused(
        &run_agent_doc(
            dir.path(),
            &[
                "component",
                "attr",
                path,
                "--component",
                "run",
                "--set",
                "go",
            ],
        ),
        "--id `scratch` / `main`",
    );
    assert_refused(
        &run_agent_doc(
            dir.path(),
            &[
                "component",
                "attr",
                path,
                "--component",
                "icebox",
                "--remove",
                "go",
            ],
        ),
        "no `agent:icebox` component",
    );
    assert_eq!(fs::read_to_string(&doc).unwrap(), before);

    // A queue component selected by id delegates to the queue planner.
    assert_ok(
        &run_agent_doc(
            dir.path(),
            &[
                "component",
                "attr",
                path,
                "--component",
                "agent:run",
                "--id",
                "main",
                "--set",
                "preset=#sdk-release-goal",
            ],
        ),
        "component attr on a queue by id",
    );
    let after = fs::read_to_string(&doc).unwrap();
    assert!(
        after.contains("## main <!-- agent:run id=main subagents preset=#sdk-release-goal -->\n"),
        "{after}"
    );
    assert!(after.contains("## scratch <!-- agent:run id=\"scratch\" subagents -->\n"));
}
