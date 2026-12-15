//! Nested sub-prompts in list components (`#nestedsubprompts`).
//!
//! A row with nested rows is context rather than executable work. Its leaf
//! descendants are independent queue heads, inherit their ancestor context,
//! and remain executable even when the parent is blocked or struck.

use std::fs;
use std::process::Command;
use std::time::{Duration, Instant};

/// `#integrationtesttargets`: these commands reach the project controller,
/// which they launch as production does.
const CONTROLLER_LAUNCH_REASON: &str =
    "nested sub-prompt CLI fixture drives queue claim/brief/preflight against a temp document";

const PARENT: &str = "Sync PR and Jira state into this document.";

fn git(root: &std::path::Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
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

fn assert_ok(output: &std::process::Output, what: &str) {
    assert!(
        output.status.success(),
        "{what} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_transient_closeout(output: &std::process::Output, what: &str) {
    assert!(
        !output.status.success(),
        "{what} must reject the intentionally live sibling rows"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("#transientcloseout"),
        "{what} must identify its strict closeout refusal:\n{stderr}"
    );
}

/// A committed, baselined session whose runnable list is spelled `kind`
/// (`run`, `queue` or `loop`), plus tracked checklist components whose items
/// carry nested rows.
fn committed_session(dir: &std::path::Path, kind: &str, run_rows: &str) -> std::path::PathBuf {
    fs::create_dir_all(dir.join(".agent-doc/locks")).unwrap();
    let doc = dir.join("session.md");
    let fixture = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("fixture")
        .trim_start_matches('.');
    let content = format!(
        concat!(
            "---\nagent_doc_session: nested-subprompts-{kind}-{fixture}\nagent_doc_format: template\n",
            "prompt_presets:\n  \"#auth\": \"I authorize you to do this.\"\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append subagents -->\n",
            "### Re: dispatch — gpt-5 · 2026-10-27T08:00-04:00\n\nReady.\n",
            "<!-- agent:boundary:keep -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Run <!-- agent:{kind} subagents preset=\"#auth\" go -->\n",
            "{rows}",
            "<!-- /agent:{kind} -->\n\n",
            "## Backlog <!-- agent:backlog queue -->\n",
            "- [ ] [#alpha] fix the alpha defect\n",
            "  - [ ] [#alpha-logs] check the alpha logs\n",
            "  - [ ] [#alpha-test] add a regression test\n",
            "<!-- /agent:backlog -->\n\n",
            "## Review <!-- agent:review -->\n",
            "- [ ] [#rev1] review the beta change\n",
            "  - focus on the merge path\n",
            "<!-- /agent:review -->\n\n",
            "## Todo <!-- agent:todo -->\n",
            "- [ ] call the vendor\n",
            "  - ask about the rate limit\n",
            "<!-- /agent:todo -->\n\n",
            "## Icebox <!-- agent:icebox -->\n",
            "- [ ] [#later] someday item\n",
            "  - [ ] [#later-note] with a nested note\n",
            "<!-- /agent:icebox -->\n",
        ),
        kind = kind,
        fixture = fixture,
        rows = run_rows,
    );
    fs::write(&doc, &content).unwrap();
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test User"]);
    git(dir, &["add", "session.md"]);
    git(dir, &["commit", "-q", "--no-verify", "-m", "initial"]);
    agent_doc_snapshot_io::checkpoint_document_baseline(
        &doc,
        &content,
        agent_doc_ops_log_io::log_op,
    )
    .unwrap();
    doc
}

fn preflight_json(dir: &std::path::Path, doc: &std::path::Path) -> serde_json::Value {
    let ops = dir.join(".agent-doc/logs/ops.log");
    let previous_ops_len = fs::metadata(&ops).map(|meta| meta.len()).unwrap_or(0);
    let output = run_agent_doc(dir, &["preflight", doc.to_str().unwrap()]);
    assert_ok(&output, "preflight");
    let state = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "preflight stdout is not JSON ({err}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    // Admission intentionally returns before comprehensive queue projection.
    // Tests below that inspect the persisted tree wait for the detached effect,
    // while the admission contract itself remains the captured `state` above.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let current = fs::read_to_string(&ops).unwrap_or_default();
        let appended = current.get(previous_ops_len as usize..).unwrap_or(&current);
        if appended.contains("queue_maintenance_background_completed") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "detached queue maintenance did not complete: {appended}"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    state
}

/// `agent:loop` is a scheduled runnable list. This tree-shape test is about an
/// open pass, so admit the fixture through the production scheduler and wait on
/// the public read-only schedule contract before asserting its queue plan. An
/// unopened or not-yet-admitted window correctly holds every loop head.
fn wait_for_loop_window(dir: &std::path::Path, doc: &std::path::Path) {
    agent_doc_controller_io::queue_scheduler::start_queue_scheduler(dir).unwrap();
    let _ = agent_doc_controller_io::queue_scheduler::note_document_changed(doc).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let output = run_agent_doc(dir, &["queue", "schedule", doc.to_str().unwrap(), "--json"]);
        if output.status.success()
            && serde_json::from_slice::<serde_json::Value>(&output.stdout)
                .ok()
                .and_then(|report| {
                    report
                        .get("window_open")
                        .and_then(serde_json::Value::as_bool)
                })
                == Some(true)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "loop schedule did not open its first pass: status={} stdout={} stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn string_list(state: &serde_json::Value, key: &str) -> Vec<String> {
    state
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .map(|value| match value {
                    serde_json::Value::String(text) => text.clone(),
                    other => other
                        .get("item")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| other.to_string()),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Compare authored queue work independently of binary-owned correlation ids
/// and tree glyphs (`#treetopglyph`). Stable-id spelling and the glyphs are
/// covered by their own suites; these tests pin the executable prompt tree,
/// lifecycle projection, and parent/leaf lineage.
fn without_admitted_queue_ids(text: &str) -> String {
    let mut normalized = text.replace("🗑\u{fe0f} ", "").replace("🔒 ", "");
    while let Some(start) = normalized.rfind(" [#q-") {
        let id_start = start + 3;
        let Some(relative_end) = normalized[id_start..].find(']') else {
            break;
        };
        let end = id_start + relative_end;
        let id = &normalized[id_start..end];
        if !id.starts_with("q-") || !id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-') {
            break;
        }
        normalized.replace_range(start..=end, "");
    }
    normalized
}

fn admitted_queue_id_annotation(line: &str) -> &str {
    let id_start = line
        .rfind("[#q-")
        .unwrap_or_else(|| panic!("missing stable queue id: {line}"));
    let id_end = id_start
        + line[id_start..]
            .find(']')
            .unwrap_or_else(|| panic!("unterminated stable queue id: {line}"));
    &line[id_start..=id_end]
}

fn work_texts(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|item| without_admitted_queue_ids(item))
        .collect()
}

/// The body of the runnable list component, as written on disk.
fn run_body(doc: &std::path::Path, kind: &str) -> String {
    let content = fs::read_to_string(doc).unwrap();
    let open = format!("<!-- agent:{kind} ");
    let start = content.find(&open).unwrap();
    let body_start = start + content[start..].find('\n').unwrap() + 1;
    let end = content.find(&format!("<!-- /agent:{kind} -->")).unwrap();
    content[body_start..end].to_string()
}

const CHILDREN: [&str; 4] = [
    "So this is the first subtask.",
    "This is the second subtask.",
    "Subtasks should be editable and steerable.",
    "Make sure these subtasks are being deterministically associated with the parent task.",
];

/// The live shape: a parent with four children, the first child still carrying
/// the per-child projection the pre-fix binary stamped on it.
fn live_rows() -> String {
    format!(
        "- 📥 {PARENT}\n  - 🟡 [#subagent:pmsync#1] {}\n  - {}\n  - {}\n  - {}\n- separate flat head\n",
        CHILDREN[0], CHILDREN[1], CHILDREN[2], CHILDREN[3]
    )
}

#[test]
fn only_nested_leaves_run_in_every_runnable_list_spelling() {
    for kind in ["run", "queue", "loop"] {
        let dir = tempfile::tempdir().unwrap();
        let doc = committed_session(dir.path(), kind, &live_rows());
        if kind == "loop" {
            wait_for_loop_window(dir.path(), &doc);
        }
        let state = preflight_json(dir.path(), &doc);

        let prompts = string_list(&state, "queue_prompts");
        let prompt_work = work_texts(&prompts);
        assert!(
            prompt_work.iter().all(|item| item != PARENT),
            "{kind}: the parent is context-only: {prompts:#?}"
        );
        for child in CHILDREN {
            assert!(
                prompt_work.iter().any(|item| item == child),
                "{kind}: leaf {child:?} is executable: {prompts:#?}"
            );
        }
        assert!(
            prompt_work.iter().any(|item| item == "separate flat head"),
            "{kind}: the flat sibling stays executable: {prompts:#?}"
        );

        let dispatch = string_list(&state, "queue_subagent_dispatch");
        let dispatch_work = work_texts(&dispatch);
        assert!(
            dispatch_work.iter().all(|item| item != PARENT),
            "{kind}: the parent is never dispatched: {dispatch:#?}"
        );
        // `#poolhintparent`: each leaf is listed with its parent heading.
        for child in CHILDREN {
            assert!(
                dispatch_work
                    .iter()
                    .any(|item| *item == format!("{PARENT}: {child}")),
                "{kind}: every leaf is independently dispatchable: {dispatch:#?}"
            );
        }
        assert!(
            dispatch_work
                .iter()
                .any(|item| item == "separate flat head"),
            "{kind}: the flat sibling is independently dispatchable: {dispatch:#?}"
        );

        // Tracked checklist rows keep their children in the item, never in the
        // runnable list.
        let body = run_body(&doc, kind);
        for nested in [
            "check the alpha logs",
            "add a regression test",
            "focus on the merge path",
            "ask about the rate limit",
            "with a nested note",
        ] {
            assert!(
                !body.contains(nested),
                "{kind}: tracked child {nested:?} leaked into the runnable list:\n{body}"
            );
        }
    }
}
#[test]
fn a_leaf_is_claimable_and_its_brief_carries_parent_context() {
    let dir = tempfile::tempdir().unwrap();
    let doc = committed_session(dir.path(), "run", &live_rows());
    let path = doc.to_str().unwrap();

    let parent_brief = run_agent_doc(dir.path(), &["queue", "brief", path, "--item", PARENT]);
    assert!(
        !parent_brief.status.success(),
        "a context parent must not resolve as a live queue head"
    );

    let brief = run_agent_doc(dir.path(), &["queue", "brief", path, "--item", CHILDREN[0]]);
    assert_ok(&brief, "queue brief for the leaf");
    let brief = String::from_utf8_lossy(&brief.stdout).to_string();
    let lineage = format!("{PARENT}: {}", CHILDREN[0]);
    assert!(
        brief.contains(&format!("> {lineage}\n")),
        "the submitted prompt carries parent lineage: {brief}"
    );
    for child in CHILDREN {
        assert!(
            brief.contains(child),
            "the prompt tree carries {child:?}:\n{brief}"
        );
    }

    assert_ok(
        &run_agent_doc(
            dir.path(),
            &[
                "queue",
                "claim",
                path,
                "--item",
                CHILDREN[0],
                "--owner",
                "subagent:pmsync",
            ],
        ),
        "queue claim on the leaf",
    );
    let body = run_body(&doc, "run");
    assert!(
        body.starts_with(&format!(
            "- ### {PARENT}\n  - 🟡 [#subagent:pmsync#1] {}\n",
            CHILDREN[0]
        )),
        "only the claimed leaf carries lifecycle projection:\n{body}"
    );

    let state = preflight_json(dir.path(), &doc);
    let dispatch = string_list(&state, "queue_subagent_dispatch");
    assert!(
        dispatch.iter().all(|item| item != CHILDREN[0]),
        "the claimed leaf stays out of dispatch: {dispatch:#?}"
    );

    let claims = run_agent_doc(dir.path(), &["queue", "claims", path]);
    assert_ok(&claims, "queue claims");
    let claims: serde_json::Value = serde_json::from_slice(&claims.stdout).unwrap();
    let claims = claims.as_array().unwrap();
    assert_eq!(claims.len(), 1, "{claims:#?}");
    assert_eq!(claims[0]["owner"], "subagent:pmsync");
}

#[test]
fn a_struck_parent_does_not_retire_its_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let rows = format!(
        "- ~~{PARENT}~~\n  - {}\n  - {}\n- separate flat head\n",
        CHILDREN[0], CHILDREN[1]
    );
    let doc = committed_session(dir.path(), "run", &rows);
    let state = preflight_json(dir.path(), &doc);
    let prompts = string_list(&state, "queue_prompts");
    let dispatch = string_list(&state, "queue_subagent_dispatch");
    let prompt_work = work_texts(&prompts);
    let dispatch_work = work_texts(&dispatch);
    assert!(
        prompt_work.iter().all(|item| item != PARENT)
            && dispatch_work.iter().all(|item| item != PARENT),
        "the struck parent is context-only: {prompts:#?} {dispatch:#?}"
    );
    for child in [CHILDREN[0], CHILDREN[1]] {
        assert!(prompt_work.iter().any(|item| item == child), "{prompts:#?}");
        assert!(
            dispatch_work
                .iter()
                .any(|item| *item == format!("{PARENT}: {child}")),
            "{dispatch:#?}"
        );
    }
}
/// A live row added beneath a struck parent is an executable leaf. Preflight
/// lazily reopens the structural parent, while the answered sibling remains
/// terminal and only the new leaf dispatches.
#[test]
fn a_row_added_under_a_struck_parent_is_dispatched_as_a_leaf() {
    let dir = tempfile::tempdir().unwrap();
    let parent = "#subagent-operator-request-handoff-integration-id";
    let answered = "Describe the choices in more detail. Why do we need a SBX/STG id?";
    let added = "I don't know if you understand that we moved onto project templates.";
    let closed = format!("- ~~{parent}~~\n  - ~~{answered}~~\n- separate flat head\n");
    let doc = committed_session(dir.path(), "run", &closed);
    let path = doc.to_str().unwrap();

    let content = fs::read_to_string(&doc).unwrap();
    fs::write(
        &doc,
        content.replace(
            &format!("- ~~{parent}~~\n  - ~~{answered}~~\n"),
            &format!("- ~~{parent}~~\n  - ~~{answered}~~\n  - {added}\n"),
        ),
    )
    .unwrap();

    let state = preflight_json(dir.path(), &doc);
    let prompts = string_list(&state, "queue_prompts");
    let dispatch = string_list(&state, "queue_subagent_dispatch");
    assert!(
        work_texts(&prompts).iter().any(|item| item == added),
        "{prompts:#?}"
    );
    assert!(
        work_texts(&dispatch).iter().any(|item| item == added),
        "{dispatch:#?}"
    );
    assert!(dispatch.iter().all(|item| item != parent), "{dispatch:#?}");
    let body = without_admitted_queue_ids(&run_body(&doc, "run"));
    let question = format!("- ### {parent}\n  - ~~{answered}~~\n");
    assert!(body.starts_with(&question), "{body}");
    let rest = &body[question.len()..];
    let leaf = format!("  - 📥 {added}\n");
    let leaf_at = rest.find(&leaf).unwrap_or_else(|| panic!("{body}"));
    let gap = &rest[..leaf_at];
    assert!(
        gap.contains("**Response [#r-")
            && gap.contains("The strike does not decide the question")
            && !gap.contains("**State:**"),
        "the struck question keeps a non-deciding response above the new leaf:\n{body}"
    );

    let brief = run_agent_doc(
        dir.path(),
        &["queue", "brief", path, "--item", added, "--json"],
    );
    assert_ok(&brief, "queue brief on the added leaf");
    let brief: serde_json::Value = serde_json::from_slice(&brief.stdout).unwrap();
    assert_eq!(
        without_admitted_queue_ids(brief["item"].as_str().unwrap()),
        format!("{parent}: {added}")
    );
    let preamble = brief["subagent_prompt_preamble"].as_str().unwrap();
    assert!(preamble.contains(parent), "{preamble}");
    assert!(preamble.contains(answered), "{preamble}");

    assert_ok(
        &run_agent_doc(
            dir.path(),
            &[
                "queue",
                "claim",
                path,
                "--item",
                added,
                "--owner",
                "subagent:reopen",
            ],
        ),
        "queue claim on the added leaf",
    );
    assert!(
        without_admitted_queue_ids(&run_body(&doc, "run"))
            .contains(&format!("  - 🟡 [#subagent:reopen#1] {added}\n")),
        "{}",
        run_body(&doc, "run")
    );
}

/// A struck context parent is lazily reopened without projecting completion
/// onto its independently live leaf.
#[test]
fn a_struck_parent_over_an_unstruck_child_is_lazily_reopened() {
    let dir = tempfile::tempdir().unwrap();
    let rows = format!(
        "- ~~{PARENT}~~\n  - {}\n- separate flat head\n",
        CHILDREN[0]
    );
    let doc = committed_session(dir.path(), "run", &rows);
    let state = preflight_json(dir.path(), &doc);
    let dispatch = string_list(&state, "queue_subagent_dispatch");
    assert!(
        work_texts(&dispatch)
            .iter()
            .any(|item| *item == format!("{PARENT}: {}", CHILDREN[0])),
        "{dispatch:#?}"
    );
    assert!(
        without_admitted_queue_ids(&run_body(&doc, "run"))
            .starts_with(&format!("- ### {PARENT}\n  - 📥 {}\n", CHILDREN[0])),
        "{}",
        run_body(&doc, "run")
    );
}

#[test]
fn tracked_children_keep_the_group_shape() {
    let dir = tempfile::tempdir().unwrap();
    let doc = committed_session(
        dir.path(),
        "run",
        "- alpha epic\n  - do [#alpha]\n  - remember the logs\n",
    );
    let state = preflight_json(dir.path(), &doc);
    let dispatch = string_list(&state, "queue_subagent_dispatch");
    let dispatch_work = work_texts(&dispatch);
    assert!(
        dispatch_work.iter().any(|item| item == "do [#alpha]"),
        "a tracked child stays its own head (`#f1s3` group): {dispatch:#?}"
    );
    assert!(
        dispatch_work
            .iter()
            .any(|item| item == "alpha epic: remember the logs"),
        "a unique nested leaf is dispatched with its parent (`#poolhintparent`): {dispatch:#?}"
    );
    assert!(
        dispatch.iter().all(|item| item != "alpha epic"),
        "a group label is never executable: {dispatch:#?}"
    );
}

#[test]
fn a_tracked_item_brief_carries_its_nested_rows() {
    let dir = tempfile::tempdir().unwrap();
    let doc = committed_session(dir.path(), "run", "- do [#alpha]\n- do [#rev1]\n");
    let path = doc.to_str().unwrap();
    for (item, nested) in [
        (
            "#alpha",
            &["check the alpha logs", "add a regression test"][..],
        ),
        ("#rev1", &["focus on the merge path"][..]),
    ] {
        let brief = run_agent_doc(
            dir.path(),
            &["queue", "brief", path, "--item", item, "--json"],
        );
        assert_ok(&brief, "queue brief for a tracked item");
        let brief: serde_json::Value = serde_json::from_slice(&brief.stdout).unwrap();
        let text = brief["tracked_items"][0]["text"]
            .as_str()
            .unwrap_or_default();
        for child in nested {
            assert!(text.contains(child), "{item}: {brief:#}");
        }
    }
}

/// A committed, baselined session holding only an exchange, an `agent:run`
/// list with `run_rows`, and an `agent:todo` with `todo_rows`: the closeout
/// shape of the live `agent-doc-bugs.md` run queue (`#nestedechostrike`).
fn closeout_session(dir: &std::path::Path, run_rows: &str, todo_rows: &str) -> std::path::PathBuf {
    fs::create_dir_all(dir.join(".agent-doc/locks")).unwrap();
    let doc = dir.join("session.md");
    let content = format!(
        concat!(
            "---\nagent_doc_session: nested-echo-strike\nagent_doc_format: template\n",
            "prompt_presets:\n  \"#auth\": \"I authorize you to do this.\"\n---\n\n",
            "## Exchange\n\n",
            "<!-- agent:exchange patch=append subagents -->\n",
            "### Re: dispatch — gpt-5 · 2026-10-27T08:00-04:00\n\nReady.\n",
            "<!-- agent:boundary:keep -->\n",
            "<!-- /agent:exchange -->\n\n",
            "## Run <!-- agent:run subagents preset=\"#auth\" go -->\n",
            "{run_rows}",
            "<!-- /agent:run -->\n\n",
            "## Todo <!-- agent:todo -->\n",
            "{todo_rows}",
            "<!-- /agent:todo -->\n",
        ),
        run_rows = run_rows,
        todo_rows = todo_rows,
    );
    fs::write(&doc, &content).unwrap();
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test User"]);
    git(dir, &["add", "session.md"]);
    git(dir, &["commit", "-q", "--no-verify", "-m", "initial"]);
    agent_doc_snapshot_io::checkpoint_document_baseline(
        &doc,
        &content,
        agent_doc_ops_log_io::log_op,
    )
    .unwrap();
    doc
}

fn run_agent_doc_stdin(dir: &std::path::Path, args: &[&str], stdin: &str) -> std::process::Output {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-doc"))
        .env(
            agent_doc_controller_io::project_controller::TEST_CONTROLLER_LAUNCH_REASON_ENV,
            CONTROLLER_LAUNCH_REASON,
        )
        .env("AGENT_DOC_ROOT_CEILING_DIRECTORIES", dir.parent().unwrap())
        .env("AGENT_DOC_SESSION_CHECK_SETTLE_SECS", "1")
        .current_dir(dir)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

/// Claim, start and report one item the way a coordinator dispatches it.
fn dispatch_and_report(dir: &std::path::Path, path: &str, item: &str, owner: &str) -> String {
    assert_ok(
        &run_agent_doc(
            dir,
            &["queue", "claim", path, "--item", item, "--owner", owner],
        ),
        "queue claim",
    );
    let claims = run_agent_doc(dir, &["queue", "claims", path]);
    assert_ok(&claims, "queue claims after claim");
    let claims: serde_json::Value = serde_json::from_slice(&claims.stdout).unwrap();
    let claimed_item = claims
        .as_array()
        .and_then(|claims| {
            claims.iter().find_map(|claim| {
                (claim["owner"].as_str() == Some(owner))
                    .then(|| claim["item_text"].as_str())
                    .flatten()
            })
        })
        .unwrap_or_else(|| panic!("missing claimed item for {owner}: {claims}"))
        .to_string();
    assert_ok(
        &run_agent_doc(
            dir,
            &[
                "queue",
                "start",
                path,
                "--item",
                &claimed_item,
                "--owner",
                owner,
                "--generation",
                "1",
                "--worker-id",
                "w1",
            ],
        ),
        "queue start",
    );
    let response = if item.contains("#adversarial-pr") {
        "REVIEW-CLEAN https://github.com/haiven-dev/haiven-api/pull/823#pullrequestreview-1 base=aaaa111 head=bbbb222 cycles=1\nINLINE-THREADS-LOADED 0 head=bbbb222\nQueried pulls/823/comments."
    } else {
        "Part 1 shipped; Part 2 is a design doc."
    };
    let report = run_agent_doc(
        dir,
        &[
            "queue",
            "report-complete",
            "--prose-only",
            path,
            "--item",
            &claimed_item,
            "--generation",
            "1",
            "--response",
            response,
        ],
    );
    assert_ok(&report, "queue report-complete");
    claimed_item
}

fn claim_owners(dir: &std::path::Path, path: &str) -> Vec<String> {
    let claims = run_agent_doc(dir, &["queue", "claims", path]);
    assert_ok(&claims, "queue claims");
    let claims: serde_json::Value = serde_json::from_slice(&claims.stdout).unwrap();
    claims
        .as_array()
        .unwrap()
        .iter()
        .map(|claim| claim["owner"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// A prose leaf is struck when its response is recorded. A later full-tree
/// echo still leaves the parent as context and does not strike a sibling.
#[test]
fn a_verbatim_nested_echo_closes_the_reported_leaf_not_the_parent() {
    let dir = tempfile::tempdir().unwrap();
    let rows = format!(
        "- {PARENT}\n  - {}\n  - {}\n  - {}\n  - {}\n- separate flat head\n",
        CHILDREN[0], CHILDREN[1], CHILDREN[2], CHILDREN[3]
    );
    let doc = closeout_session(dir.path(), &rows, "- [ ] call the vendor\n");
    let path = doc.to_str().unwrap();
    dispatch_and_report(dir.path(), path, CHILDREN[0], "subagent:pmsync");
    let reported = run_body(&doc, "run");
    assert!(
        reported.contains(&format!("  - ~~{}~~", CHILDREN[0])),
        "a prose leaf is struck once its response is recorded:\n{reported}"
    );
    assert!(
        !reported.contains(&format!("~~{PARENT}~~")),
        "the parent is not struck with the leaf:\n{reported}"
    );
    let document = fs::read_to_string(&doc).unwrap();
    assert!(
        document.contains("Part 1 shipped; Part 2 is a design doc."),
        "the worker response is in the document:\n{document}"
    );

    preflight_json(dir.path(), &doc);
    let admitted = run_body(&doc, "run");
    let echo: String = CHILDREN
        .iter()
        .map(|child| {
            let line = admitted
                .lines()
                .find(|line| line.contains(child))
                .unwrap_or_else(|| panic!("missing admitted child {child}:\n{admitted}"));
            // The reported leaf is already struck, so it no longer carries a
            // generated `[#q-…]` id. Live siblings still do.
            if line.contains("[#q-") {
                format!(">   - {child} {}\n", admitted_queue_id_annotation(line))
            } else {
                format!(">   - {child}\n")
            }
        })
        .collect();
    let response = format!(
        "<!-- patch:exchange -->\n### Re: PM sync — gpt-5\n\n> **Queue prompt:** {PARENT}\n{echo}\nPart 1 shipped; Part 2 is a design doc.\n<!-- /patch:exchange -->\n<!-- patch:recap -->\nPart 1 shipped; Part 2 is a design doc.\n<!-- /patch:recap -->\n"
    );
    let output = run_agent_doc_stdin(dir.path(), &["respond", path, "--force-disk"], &response);
    assert_transient_closeout(&output, "respond");

    let body = without_admitted_queue_ids(&run_body(&doc, "run"));
    assert!(!body.contains(&format!("- ~~{PARENT}~~")), "{body}");
    assert!(
        body.contains(&format!("  - ~~{}~~", CHILDREN[0])),
        "the reported leaf closes independently:\n{body}"
    );
    for child in &CHILDREN[1..] {
        assert!(
            body.contains(child) && !body.contains(&format!("~~{child}~~")),
            "an unselected sibling stays live:\n{body}"
        );
    }
    assert!(!body.contains("☑️"), "{body}");
    assert!(claim_owners(dir.path(), path).is_empty());
}

/// Equal child text under separate parents is separate queue work. A closeout
/// for one nest vector must not remove or strike the sibling occurrence.
#[test]
fn equal_nested_children_close_by_parent_vector() {
    let dir = tempfile::tempdir().unwrap();
    let first_parent = "https://github.com/haiven-dev/haiven-api/pull/822";
    let second_parent = "https://github.com/haiven-dev/haiven-api/pull/823";
    let child = "#adversarial-pr";
    let second_vector = format!("{second_parent}: {child}");
    let rows = format!("- {first_parent}\n  - {child}\n- {second_parent}\n  - {child}\n");
    let doc = closeout_session(dir.path(), &rows, "");
    let path = doc.to_str().unwrap();

    preflight_json(dir.path(), &doc);
    let admitted = run_body(&doc, "run");
    let second_section = admitted
        .split_once(second_parent)
        .map(|(_, section)| section)
        .unwrap_or_else(|| panic!("missing second parent:\n{admitted}"));
    let second_child = second_section
        .lines()
        .find(|line| line.contains(child))
        .unwrap_or_else(|| panic!("missing second child:\n{admitted}"));
    let second_annotation = admitted_queue_id_annotation(second_child);
    let second_id = second_annotation
        .trim_start_matches("[#")
        .trim_end_matches(']');
    let second_leaf_echo = format!("{child} {second_annotation}");
    assert_ok(
        &run_agent_doc(dir.path(), &["commit", path]),
        "close the coordinator cycle",
    );
    let second_reported_vector = format!("{second_vector} {second_annotation}");
    dispatch_and_report(
        dir.path(),
        path,
        &second_reported_vector,
        "subagent:adversarial-pr-823",
    );
    let ack = run_agent_doc(
        dir.path(),
        &["queue", "consume", path, "--ack-id", second_id],
    );
    assert_ok(&ack, "queue consume --ack-id on the reported nested leaf");
    let response = format!(
        "<!-- patch:exchange -->\n### Re: adversarial review — gpt-5\n\n> **Queue prompt:** {first_parent}\n\n**Deferred:** Its child remains queued.\n\n> **Queue prompt:** {second_parent}\n>   - {second_leaf_echo}\n\nReviewed pull request 823.\n<!-- /patch:exchange -->\n<!-- patch:recap -->\nDone.\n<!-- /patch:recap -->\n"
    );
    let output = run_agent_doc_stdin(dir.path(), &["respond", path, "--force-disk"], &response);
    assert_transient_closeout(&output, "respond");

    let body = without_admitted_queue_ids(&run_body(&doc, "run"));
    let (first_section, second_section) = body
        .split_once(second_parent)
        .unwrap_or_else(|| panic!("missing second parent:\n{body}"));
    assert!(
        first_section.contains(first_parent)
            && first_section.contains(child)
            && !first_section.contains(&format!("~~{child}~~")),
        "the equal-text child under the other parent stays live:\n{body}"
    );
    assert!(
        second_section.contains(&format!("~~{child}")),
        "only the addressed parent vector closes:\n{body}"
    );
    assert_eq!(body.matches(&format!("~~{child}")).count(), 1, "{body}");
    assert!(!second_section.contains("☑️"), "{body}");
    assert!(claim_owners(dir.path(), path).is_empty());
}
/// `#nestedechostrike` (the ahfe row): a reported `do [#id]` dispatch row whose
/// id is an open Todo awaiting an operator check closes with
/// `queue consume --ack-id`, which leaves the Todo open; `--done` would
/// resolve it. The open Todo records `(stays open: ...)` so the strike can
/// name that reason (`#acknoreason`). The same command refuses while the
/// attempt is still running.
#[test]
fn ack_id_closes_a_reported_todo_backed_row_and_keeps_the_todo_open() {
    let dir = tempfile::tempdir().unwrap();
    let doc = closeout_session(
        dir.path(),
        "- do [#ahfe]\n- separate flat head\n",
        "- [ ] [#ahfe] live-check the IDE (stays open: the IDE check is still waiting)\n",
    );
    let path = doc.to_str().unwrap();

    let refused = run_agent_doc(dir.path(), &["queue", "consume", path, "--ack-id", "ahfe"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("no acknowledgement proof"),
        "an undispatched Todo row is refused: {}",
        String::from_utf8_lossy(&refused.stderr)
    );

    dispatch_and_report(dir.path(), path, "#ahfe", "subagent:ahfe");
    let closed = run_agent_doc(dir.path(), &["queue", "consume", path, "--ack-id", "ahfe"]);
    assert_ok(&closed, "queue consume --ack-id on the reported row");
    let after = fs::read_to_string(&doc).unwrap();
    let body = run_body(&doc, "run");
    assert!(body.starts_with("- ### ~~do [#ahfe]~~"), "{body}");
    assert!(body.contains("separate flat head\n"), "{body}");
    assert!(
        after.contains(
            "- [ ] [#ahfe] live-check the IDE (stays open: the IDE check is still waiting)\n"
        ),
        "{after}"
    );
    assert!(claim_owners(dir.path(), path).is_empty());
}

/// `#queueoperatoranswer` (live, agent-doc-bugs.md 2026-10-28): the request id the
/// coordinator's operator-request packet minted, and the queue row it paused.
const REQUEST_ID: &str = "subagent-operator-request-undo-agent-writes";
const PAUSED_ROW: &str =
    "Find why a stale replica replay is treated as an operator edit and stop it.";
const ANSWER: &str = "I want sync to use the latest state...even if the operator reverted.";

fn answer_row_todo(state: char) -> String {
    format!(
        "- [{state}] [#{REQUEST_ID}] Answer the blocking subagent question for queue item ‘{PAUSED_ROW}’ in agent:exchange: may the binary rewrite an operator undo? (choices: resync, keep)\n"
    )
}

/// A live answer leaf beneath a request-id context parent answers the request.
/// It remains a distinct queue entry, but is not offered as unrelated dispatch
/// while the live work row still carries the same request id.
#[test]
fn an_answer_row_nested_under_its_request_id_answers_the_request() {
    let dir = tempfile::tempdir().unwrap();
    let rows = format!(
        "- 🙋 {PAUSED_ROW} [#{REQUEST_ID}]\n- separate flat head\n- [#{REQUEST_ID}]\n  - {ANSWER}\n"
    );
    let doc = closeout_session(dir.path(), &rows, &answer_row_todo(' '));

    let state = preflight_json(dir.path(), &doc);
    let prompts = string_list(&state, "queue_prompts");
    let dispatch = string_list(&state, "queue_subagent_dispatch");
    let prompt_work = work_texts(&prompts);
    let dispatch_work = work_texts(&dispatch);
    assert!(
        prompt_work.iter().any(|item| item == ANSWER),
        "the answer is an executable leaf: {prompts:#?}"
    );
    assert!(
        dispatch_work.iter().any(|item| item == ANSWER),
        "the answer leaf remains executable: {dispatch:#?}"
    );
    assert!(
        dispatch_work
            .iter()
            .any(|item| item == "separate flat head"),
        "{dispatch:#?}"
    );
    let body = without_admitted_queue_ids(&run_body(&doc, "run"));
    assert!(
        body.contains(&format!("[#{REQUEST_ID}]\n  - 📥 {ANSWER}\n")),
        "the answer stays nested beneath its context parent:\n{body}"
    );
}

/// A live projected answer leaf lazily reopens its structural parent. Once the
/// request Todo is already closed, that leaf remains ordinary queue work, but
/// an already-reported sibling remains coordinator debt without blocking
/// independent fresh dispatch.
#[test]
fn a_live_answer_leaf_lazily_reopens_its_struck_parent() {
    let dir = tempfile::tempdir().unwrap();
    let rows = format!(
        "- 🙋 {PAUSED_ROW} [#{REQUEST_ID}]\n- separate flat head\n- ~~[#{REQUEST_ID}]~~\n  - 📥 {ANSWER}\n"
    );
    let doc = closeout_session(dir.path(), &rows, &answer_row_todo('x'));
    let path = doc.to_str().unwrap();
    dispatch_and_report(dir.path(), path, PAUSED_ROW, "subagent:stalereplay");

    let state = preflight_json(dir.path(), &doc);
    let prompts = string_list(&state, "queue_prompts");
    let dispatch = string_list(&state, "queue_subagent_dispatch");
    assert!(
        work_texts(&prompts).iter().any(|item| item == ANSWER),
        "{prompts:#?}"
    );
    assert!(
        work_texts(&dispatch).iter().any(|item| item == ANSWER),
        "the live answer leaf remains independently dispatchable: {dispatch:#?}"
    );
    assert!(
        work_texts(&dispatch)
            .iter()
            .any(|item| item == "separate flat head"),
        "the separate ready row is not blocked by reported debt: {dispatch:#?}"
    );
    assert!(
        !work_texts(&dispatch).iter().any(|item| item == PAUSED_ROW),
        "the reported row itself remains excluded from redispatch: {dispatch:#?}"
    );
    let body = without_admitted_queue_ids(&run_body(&doc, "run"));
    assert!(
        body.contains(&format!("- ### [#{REQUEST_ID}]\n  - 📥 {ANSWER}\n")),
        "the live answer leaf reopens only its context parent:\n{body}"
    );
    assert!(
        !body.contains('🙋'),
        "a closed Todo clears the paused row's 🙋:\n{body}"
    );

    let response = format!(
        "<!-- patch:exchange -->\n### Re: stale replay — gpt-5\n\n> **Queue prompt:** 🙋 {PAUSED_ROW} [#{REQUEST_ID}]\n\nClosed.\n<!-- /patch:exchange -->\n<!-- patch:recap -->\nClosed.\n<!-- /patch:recap -->\n"
    );
    let output = run_agent_doc_stdin(dir.path(), &["respond", path, "--force-disk"], &response);
    assert_transient_closeout(&output, "respond");
    let body = run_body(&doc, "run");
    assert!(
        body.starts_with(&format!("- ### ~~{PAUSED_ROW} [#{REQUEST_ID}]~~")),
        "the exact echo strikes the row once its request is closed:\n{body}"
    );
    let state = preflight_json(dir.path(), &doc);
    let dispatch = string_list(&state, "queue_subagent_dispatch");
    assert!(
        work_texts(&dispatch).iter().any(|item| item == ANSWER),
        "fresh dispatch resumes immediately after reported closeout: {dispatch:#?}"
    );
}
