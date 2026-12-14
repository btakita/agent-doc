//! `agent-doc queue view` (`#queueviewpane`).
//!
//! The terminal view prints the condensed queue view of `queue tree
//! --compact` for the same lens flags, as one plain-text frame unless
//! `--watch` is given, and never writes the document.
use std::fs;
use std::process::Command;

const DOC: &str = concat!(
    "# Plan\n",
    "\n",
    "<!-- agent:queue id=\"main\" -->\n",
    "- ### ~~Ship the alpha build [#q-aaaaaaaaaaa1]~~\n",
    "- ### https://github.com/example/widgets/pull/42\n",
    "  - %% Add a retry to the fetch client %%\n",
    "  - 🙋 [#q-0000000000f0] follow-up: operator: decide whether to keep the legacy flag [operator-verify] [#q-aaaaaaaaaaa2]\n",
    "- ### 🚧 [#subagent:docs#1] Build the documentation site [#q-aaaaaaaaaaa6]\n",
    "- ### 📥 Refresh the changelog [#q-aaaaaaaaaaa7]\n",
    "<!-- /agent:queue -->\n",
);

fn run(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_agent-doc"))
        .env(
            agent_doc_controller_io::project_controller::TEST_CONTROLLER_LAUNCH_REASON_ENV,
            "queue view CLI fixture reads a temp document and starts no controller",
        )
        .env("AGENT_DOC_ROOT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn stdout(output: &std::process::Output, what: &str) -> String {
    assert!(
        output.status.success(),
        "{what} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn one_frame_is_the_compact_tree_as_plain_text_and_leaves_the_document_alone() {
    let dir = tempfile::tempdir().unwrap();
    let doc = dir.path().join("plan.md");
    fs::write(&doc, DOC).unwrap();

    let view = stdout(
        &run(dir.path(), &["queue", "view", "plan.md", "--width", "60"]),
        "queue view",
    );
    let once = stdout(
        &run(
            dir.path(),
            &["queue", "view", "plan.md", "--once", "--width", "60"],
        ),
        "queue view --once",
    );
    let tree = stdout(
        &run(
            dir.path(),
            &["queue", "tree", "plan.md", "--compact", "--width", "60"],
        ),
        "queue tree --compact",
    );
    assert_eq!(view, tree, "the pane and the one-shot tree never disagree");
    assert_eq!(view, once);
    assert!(
        view.starts_with("4 rows: 1 decide · 1 running · 2 open\n"),
        "{view}"
    );
    assert!(
        !view.contains('\u{1b}'),
        "one frame carries no control codes: {view:?}"
    );
    assert!(
        view.contains("decide whether to keep the legacy flag"),
        "{view}"
    );
    assert!(!view.contains("follow-up:"), "{view}");

    let mine = stdout(
        &run(
            dir.path(),
            &["queue", "view", "plan.md", "--mine", "--width", "60"],
        ),
        "queue view --mine",
    );
    assert!(mine.starts_with("1 row: 1 decide\n"), "{mine}");
    assert!(!mine.contains("Build the documentation site"), "{mine}");

    // Piped output reports no terminal size, so the default width is 80.
    let default_width = stdout(
        &run(dir.path(), &["queue", "view", "plan.md"]),
        "queue view",
    );
    let eighty = stdout(
        &run(dir.path(), &["queue", "view", "plan.md", "--width", "80"]),
        "queue view --width 80",
    );
    assert_eq!(default_width, eighty);

    assert_eq!(fs::read_to_string(&doc).unwrap(), DOC);
}

#[test]
fn an_unknown_lens_or_a_missing_file_is_refused_before_any_frame() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("plan.md"), DOC).unwrap();

    for args in [
        vec!["queue", "view", "plan.md", "--state", "sideways"],
        vec!["queue", "view", "plan.md", "--watch", "--state", "sideways"],
        vec!["queue", "view", "plan.md", "--group-by", "colour"],
    ] {
        let output = run(dir.path(), &args);
        assert!(!output.status.success(), "{args:?} must fail");
        assert!(output.stdout.is_empty(), "{args:?} printed a frame");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("unknown --"), "{args:?}: {stderr}");
    }

    let missing = run(dir.path(), &["queue", "view", "absent.md"]);
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("failed to read absent.md"),
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );
}
