//! A queue write whose row text ends in another live row's
//! generated `[#q-…]` must not make two rows share that id.
//!
//! Measured 2026-12-19: a coordinator pasted an existing row's trailing
//! `[#q-5d62ae9c26ec]` into new row text. Two live rows then read as one id,
//! each was claimed by a different worker, and `queue claim --refresh` failed
//! on the second copy (preflight's duplicate-id repair leaves copies held by
//! different claims alone). These drive the real binary on a temp document
//! through every command that writes row text: `queue follow-up`, `queue add`
//! and `queue edit --text`. Each new row keeps the cited id as a reference
//! and gets its own trailing id, so `--item #q-5d62ae9c26ec` still names
//! exactly one row and claim + refresh succeed.
use std::fs;
use std::process::Command;

const CONTROLLER_LAUNCH_REASON: &str =
    "borrowed queue id CLI fixture drives queue follow-up/add/edit/claim against a temp document";

const OWNER: &str = "fix the alpha parser [#q-5d62ae9c26ec]";
const BORROWED: &str = "[#q-5d62ae9c26ec]";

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

fn session(dir: &std::path::Path) -> std::path::PathBuf {
    fs::create_dir_all(dir.join(".agent-doc/locks")).unwrap();
    let doc = dir.join("session.md");
    let content = format!(
        concat!(
            "---\nagent_doc_session: borrowed-queue-id\nagent_doc_format: template\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "### Re: setup — gpt-5 · 2026-12-19T08:00-04:00\n\nReady.\n",
            "<!-- agent:boundary:keep -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Run <!-- agent:run id=\"main\" subagents go -->\n",
            "- {owner}\n",
            "- port the beta fix [#q-00000000beef]\n",
            "<!-- /agent:run -->\n",
        ),
        owner = OWNER,
    );
    fs::write(&doc, &content).unwrap();
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test User"]);
    git(dir, &["add", "session.md"]);
    git(dir, &["commit", "-q", "--no-verify", "-m", "initial"]);
    doc
}

/// The queue row lines of the document's `agent:run` body.
fn run_rows(doc: &std::path::Path) -> Vec<String> {
    let content = fs::read_to_string(doc).unwrap();
    let start = content.find("<!-- agent:run").unwrap();
    let body_start = start + content[start..].find('\n').unwrap() + 1;
    let end = content.find("<!-- /agent:run -->").unwrap();
    content[body_start..end]
        .lines()
        .map(str::to_string)
        .collect()
}

/// The trailing `[#q-…]` a row line ends with, if any.
fn trailing_id(row: &str) -> Option<&str> {
    let (_, tail) = row.trim_end().rsplit_once(" [#")?;
    let id = tail.strip_suffix(']')?;
    id.starts_with("q-").then_some(id)
}

#[test]
fn queue_writes_never_hand_a_new_row_another_live_row_s_trailing_id() {
    let dir = tempfile::tempdir().unwrap();
    let doc = session(dir.path());
    let path = doc.to_str().unwrap();

    assert_ok(
        &run_agent_doc(
            dir.path(),
            &[
                "queue",
                "follow-up",
                path,
                "--id",
                "main",
                "--after",
                OWNER,
                "--item",
                &format!("re-run the parser fuzz job for {BORROWED}"),
            ],
        ),
        "queue follow-up",
    );
    assert_ok(
        &run_agent_doc(
            dir.path(),
            &[
                "queue",
                "add",
                path,
                "--source",
                "ci",
                &format!("verify the alpha parser on main {BORROWED}"),
            ],
        ),
        "queue add",
    );
    assert_ok(
        &run_agent_doc(
            dir.path(),
            &[
                "queue",
                "edit",
                path,
                "--row",
                "q-00000000beef",
                "--text",
                &format!("port the beta fix after {BORROWED}"),
            ],
        ),
        "queue edit --text",
    );

    let rows = run_rows(&doc);
    let owners = rows
        .iter()
        .filter(|row| trailing_id(row) == Some("q-5d62ae9c26ec"))
        .collect::<Vec<_>>();
    assert_eq!(
        owners,
        vec![&format!("- {OWNER}")],
        "only the original row may end in the id:\n{}",
        rows.join("\n")
    );
    for needle in [
        "re-run the parser fuzz job for [#q-5d62ae9c26ec] [#q-",
        "verify the alpha parser on main [#q-5d62ae9c26ec] [#q-",
    ] {
        assert!(
            rows.iter().any(|row| row.contains(needle)),
            "each new row keeps the cited id as a reference and gets its own:\n{}",
            rows.join("\n")
        );
    }
    assert!(
        rows.iter()
            .any(|row| row == "- port the beta fix after [#q-5d62ae9c26ec] [#q-00000000beef]"),
        "the edited row keeps its own id:\n{}",
        rows.join("\n")
    );
    let mut ids = rows
        .iter()
        .filter_map(|row| trailing_id(row))
        .collect::<Vec<_>>();
    let total = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(
        ids.len(),
        total,
        "every row id is unique:\n{}",
        rows.join("\n")
    );

    // The cited id still names exactly one row: claim and refresh resolve it.
    assert_ok(
        &run_agent_doc(
            dir.path(),
            &[
                "queue",
                "claim",
                path,
                "--item",
                "#q-5d62ae9c26ec",
                "--owner",
                "subagent:first",
            ],
        ),
        "queue claim #q-5d62ae9c26ec",
    );
    // A second worker claims a row that cites the id; it never shares it.
    assert_ok(
        &run_agent_doc(
            dir.path(),
            &[
                "queue",
                "claim",
                path,
                "--item",
                "#q-00000000beef",
                "--owner",
                "subagent:second",
            ],
        ),
        "queue claim #q-00000000beef",
    );
    assert_ok(
        &run_agent_doc(
            dir.path(),
            &[
                "queue",
                "start",
                path,
                "--item",
                "#q-5d62ae9c26ec",
                "--owner",
                "subagent:first",
                "--worker-id",
                "worker-first",
                "--generation",
                "1",
            ],
        ),
        "queue start #q-5d62ae9c26ec",
    );
    assert_ok(
        &run_agent_doc(
            dir.path(),
            &[
                "queue",
                "claim",
                path,
                "--item",
                "#q-5d62ae9c26ec",
                "--owner",
                "subagent:first",
                "--refresh",
                "--generation",
                "1",
            ],
        ),
        "queue claim --refresh #q-5d62ae9c26ec",
    );
}
