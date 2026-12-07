//! Cross-vendor launch of an `agent=` stage through the real CLI
//! (`#stageagentharness`): a Claude Code coordinator launches a Codex worker
//! and a Codex coordinator launches a Claude worker with `queue launch`, which
//! binds the worker and reports its final message through
//! `queue report-complete`.
//!
//! The harness programs are fake scripts on `PATH`: no real `codex` or
//! `claude` ever runs, and the agent-doc config is an empty temp directory so
//! an operator's `[agents.*]` command cannot be picked up.

#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// `#integrationtesttargets`: this target drives the real `agent-doc` CLI.
const CONTROLLER_LAUNCH_REASON: &str = "queue claim/launch/report CLI commands reach the project controller, which they launch as production does";

const ITEM: &str = "finish sdk";

/// Every harness identity key a test process might inherit.
const HARNESS_KEYS: &[&str] = &[
    "GROK_SESSION_ID",
    "CLAUDE_CODE_SESSION",
    "CLAUDE_CODE",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SSE_PORT",
    "CODEX_SESSION",
    "CODEX_THREAD_ID",
    "CODEX_CLI",
    "CODEX",
    "OPENCODE_CLIENT",
    "OPENCODE",
];

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    bin: PathBuf,
    logs: PathBuf,
    doc: String,
    /// The coordinator's harness identity, e.g. `("CLAUDECODE", "1")`.
    coordinator: (&'static str, &'static str),
}

const FAKE_CODEX: &str = r#"#!/bin/sh
printf '%s\n' "$@" > "$FAKE_LOGS/codex.args"
cat > "$FAKE_LOGS/codex.prompt"
env > "$FAKE_LOGS/codex.env"
pwd > "$FAKE_LOGS/codex.cwd"
if [ -n "$FAKE_FAIL" ]; then
  echo "fake codex failed: boom" >&2
  exit 3
fi
printf '%s\n' '{"type":"thread.started","thread_id":"thread-1"}'
printf '%s\n' '{"type":"item.started","item":{"type":"command_execution","command":"cargo test -p sdk","status":"in_progress"}}'
printf '%s\n' '{"type":"item.completed","item":{"type":"file_change","changes":[{"path":"src/sdk.rs","kind":"update"}]}}'
if [ -n "$FAKE_NO_CLASS" ]; then
  printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"**Summary** fake codex worker report without a class"}}'
else
  printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"**Summary** fake codex worker report\n\nagent-doc-result: prose-only"}}'
fi
printf '%s\n' '{"type":"turn.completed"}'
"#;

const FAKE_CLAUDE: &str = r#"#!/bin/sh
printf '%s\n' "$@" > "$FAKE_LOGS/claude.args"
cat > "$FAKE_LOGS/claude.prompt"
env > "$FAKE_LOGS/claude.env"
printf '%s\n' '{"type":"result","is_error":false,"result":"**Summary** fake claude worker report\n\nagent-doc-result: prose-only","session_id":"session-1"}'
"#;

const FAKE_GROK: &str = r#"#!/bin/sh
printf '%s\n' "$@" > "$FAKE_LOGS/grok.args"
env > "$FAKE_LOGS/grok.env"
while [ "$#" -gt 0 ]; do
  if [ "$1" = "--prompt-file" ]; then
    cp "$2" "$FAKE_LOGS/grok.prompt"
    break
  fi
  shift
done
printf '%s\n' '{"text":"**Summary** fake grok worker report\n\nagent-doc-result: prose-only","sessionId":"grok-1","stopReason":"end_turn"}'
"#;

const FAKE_OPENCODE: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "opencode v2.2.5"
  exit 0
fi
printf '%s\n' "$@" > "$FAKE_LOGS/opencode.args"
env > "$FAKE_LOGS/opencode.env"
cat > "$FAKE_LOGS/opencode.prompt"
printf '%s\n' '{"type":"tool_use","sessionID":"ses_1","part":{"tool":"read"}}'
printf '%s\n' '{"type":"text","sessionID":"ses_1","part":{"type":"text","messageID":"msg_1","text":"**Summary** fake opencode worker report\n\nagent-doc-result: prose-only"}}'
"#;

impl Fixture {
    fn new(queue_agent: &str, coordinator: (&'static str, &'static str)) -> Self {
        Self::with_queue(&format!("agent={queue_agent}"), ITEM, coordinator)
    }

    /// `queue_attrs` follow `subagents` on the queue marker; `row` is the
    /// queue row's text.
    fn with_queue(queue_attrs: &str, row: &str, coordinator: (&'static str, &'static str)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join(".agent-doc/locks")).unwrap();
        let bin = root.join("fake-bin");
        let logs = root.join("fake-logs");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(root.join("xdg")).unwrap();
        for (name, body) in [
            ("codex", FAKE_CODEX),
            ("claude", FAKE_CLAUDE),
            ("grok", FAKE_GROK),
            ("opencode", FAKE_OPENCODE),
        ] {
            let path = bin.join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let doc = root.join("session.md");
        fs::write(
            &doc,
            format!(
                "---\nagent_doc_session: queue-launch\nagent_doc_format: template\n---\n\n\
                 <!-- agent:exchange patch=append subagents -->\n\
                 ### Re: prior\n\nDone.\n\
                 <!-- agent:boundary:keep -->\n\
                 <!-- /agent:exchange -->\n\n\
                 <!-- agent:queue subagents {queue_attrs} -->\n\
                 - {row}\n\
                 <!-- /agent:queue -->\n"
            ),
        )
        .unwrap();
        Self {
            doc: doc.to_str().unwrap().to_string(),
            _dir: dir,
            root,
            bin,
            logs,
            coordinator,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-doc"));
        for key in HARNESS_KEYS {
            command.env_remove(key);
        }
        let path = format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        command
            .env(
                agent_doc_controller_io::project_controller::TEST_CONTROLLER_LAUNCH_REASON_ENV,
                CONTROLLER_LAUNCH_REASON,
            )
            .env(
                "AGENT_DOC_ROOT_CEILING_DIRECTORIES",
                self.root.parent().unwrap(),
            )
            .env("XDG_CONFIG_HOME", self.root.join("xdg"))
            .env("PATH", path)
            .env("FAKE_LOGS", &self.logs)
            .env("TMUX_PANE", "%999")
            .env(self.coordinator.0, self.coordinator.1)
            .env_remove("TMUX")
            .current_dir(&self.root)
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> Output {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn mcp_queue(&self, args: serde_json::Value) -> serde_json::Value {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "agent_doc_queue_action", "arguments": args },
        });
        let mut child = self
            .command(&["mcp", "serve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "{request}").unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["result"]["isError"], false, "{response:#}");
        response["result"]["structuredContent"].clone()
    }

    fn claim(&self) -> String {
        let output = self.ok(&[
            "queue",
            "claim",
            &self.doc,
            "--item",
            ITEM,
            "--owner",
            "subagent:sdk",
        ]);
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    fn launch_args(&self) -> Vec<String> {
        [
            "queue",
            "launch",
            &self.doc,
            "--item",
            ITEM,
            "--owner",
            "subagent:sdk",
            "--generation",
            "1",
            "--cwd",
            self.root.to_str().unwrap(),
            "--headless",
        ]
        .iter()
        .map(|arg| arg.to_string())
        .collect()
    }

    fn claim_report(&self) -> serde_json::Value {
        let output = self.ok(&["queue", "claims", &self.doc]);
        let claims: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        claims
            .as_array()
            .or_else(|| claims.get("claims").and_then(|claims| claims.as_array()))
            .expect("claims array")
            .iter()
            .find(|report| {
                let claim = report.get("claim").unwrap_or(report);
                claim["item_text"]
                    .as_str()
                    .is_some_and(|text| text.contains(ITEM))
            })
            .expect("claim for item")
            .clone()
    }

    /// The launch reported the worker's final message through
    /// `queue report-complete`, whose mechanical prose-only closeout rendered
    /// it into the document and closed the row.
    fn assert_reported_and_closed(&self, launch: &Output, harness: &str, report: &str) {
        let stderr = String::from_utf8_lossy(&launch.stderr);
        assert!(
            stderr.contains(&format!("launch: reported queue-launch:{harness}:")),
            "{stderr}"
        );
        assert!(
            stderr.contains("recorded subagent completion feedback"),
            "{stderr}"
        );
        let doc = fs::read_to_string(&self.doc).unwrap();
        assert!(doc.contains(report), "{doc}");
        assert!(
            !doc.contains(&format!("\n- {ITEM}\n")),
            "row still open:\n{doc}"
        );
    }

    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.logs.join(name)).unwrap_or_default()
    }
}

fn claim_field<'a>(report: &'a serde_json::Value, field: &str) -> &'a serde_json::Value {
    &report.get("claim").unwrap_or(report)[field]
}

/// Claude Code coordinator, `agent=codex` stage: the claim says to launch,
/// the launch runs `codex exec` headless with the existing sandboxed
/// arguments, binds the worker, and reports the Codex report.
#[test]
fn a_claude_coordinator_launches_a_codex_worker_and_reports_it() {
    let fixture = Fixture::new("codex", ("CLAUDECODE", "1"));
    let claimed = fixture.claim();
    assert!(
        claimed.contains("agent-doc queue launch") && claimed.contains("--generation 1"),
        "{claimed}"
    );
    assert!(
        !claimed.contains("reserve the exact native spawn"),
        "{claimed}"
    );

    let args = fixture.launch_args();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let output = fixture.ok(&args);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("fake codex worker report"), "{stdout}");

    let codex_args = fixture.log("codex.args");
    for expected in ["exec", "--json", "-s", "workspace-write"] {
        assert!(
            codex_args.lines().any(|line| line == expected),
            "{expected}: {codex_args}"
        );
    }
    assert!(!codex_args.contains("dangerously"), "{codex_args}");
    assert!(!codex_args.contains("bypass"), "{codex_args}");
    let prompt = fixture.log("codex.prompt");
    assert!(prompt.contains("operator authorization"), "{prompt}");
    assert!(prompt.contains(ITEM), "{prompt}");
    assert!(prompt.contains("Headless cross-vendor launch"), "{prompt}");
    assert!(prompt.contains("headless `codex exec` worker"), "{prompt}");
    let env = fixture.log("codex.env");
    assert!(
        !env.lines().any(|line| line.starts_with("CLAUDECODE=")),
        "{env}"
    );
    assert!(
        !env.lines().any(|line| line.starts_with("TMUX_PANE=")),
        "{env}"
    );
    assert_eq!(
        fixture.log("codex.cwd").trim(),
        fixture.root.to_str().unwrap()
    );

    fixture.assert_reported_and_closed(&output, "codex", "fake codex worker report");
    let kept = fixture
        .root
        .join(".agent-doc/queue-launch/finish-sdk-g1.report.md");
    assert!(
        fs::read_to_string(&kept)
            .unwrap()
            .contains("fake codex worker report")
    );
}

/// Codex coordinator, `agent=claude` stage: the reverse direction runs
/// `claude -p` with the existing headless permission mode.
#[test]
fn a_codex_coordinator_launches_a_claude_worker_and_reports_it() {
    let fixture = Fixture::new("claude", ("CODEX_THREAD_ID", "thread-coordinator"));
    let claimed = fixture.claim();
    assert!(claimed.contains("agent-doc queue launch"), "{claimed}");

    let args = fixture.launch_args();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let output = fixture.ok(&args);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("fake claude worker report"), "{stdout}");

    let claude_args = fixture.log("claude.args");
    for expected in ["-p", "--output-format", "--permission-mode", "acceptEdits"] {
        assert!(
            claude_args.lines().any(|line| line == expected),
            "{expected}: {claude_args}"
        );
    }
    assert!(!claude_args.contains("dangerously"), "{claude_args}");
    let prompt = fixture.log("claude.prompt");
    assert!(prompt.contains("headless `claude -p` worker"), "{prompt}");
    let env = fixture.log("claude.env");
    assert!(
        !env.lines().any(|line| line.starts_with("CODEX_THREAD_ID=")),
        "{env}"
    );

    fixture.assert_reported_and_closed(&output, "claude", "fake claude worker report");
}

/// A coordinator on the stage's own harness spawns natively: no launch.
#[test]
fn a_same_vendor_coordinator_keeps_the_native_spawn() {
    let fixture = Fixture::new("claude", ("CLAUDECODE", "1"));
    let claimed = fixture.claim();
    assert!(
        claimed.contains("reserve the exact native spawn"),
        "{claimed}"
    );
    assert!(!claimed.contains("agent-doc queue launch"), "{claimed}");
}

#[test]
fn cross_harness_launches_bind_and_report_new_receivers_and_coordinators() {
    for (coordinator, target) in [
        (("CLAUDECODE", "1"), "grok"),
        (("CODEX_THREAD_ID", "id"), "opencode"),
        (("GROK_SESSION_ID", "id"), "codex"),
        (("OPENCODE_CLIENT", "cli"), "claude"),
        (("GROK_SESSION_ID", "id"), "opencode"),
        (("OPENCODE_CLIENT", "cli"), "grok"),
    ] {
        let fixture = Fixture::new(target, coordinator);
        let claim = fixture.claim();
        assert!(claim.contains("agent-doc queue launch"), "{claim}");
        let args = fixture.launch_args();
        let output = fixture.ok(&args.iter().map(String::as_str).collect::<Vec<_>>());
        fixture.assert_reported_and_closed(
            &output,
            target,
            &format!("fake {target} worker report"),
        );
        let env = fixture.log(&format!("{target}.env"));
        assert!(!env.contains(&format!("{}=", coordinator.0)), "{target}");
        let prompt = fixture.log(&format!("{target}.prompt"));
        assert!(
            prompt.contains("your FINAL message is your complete report"),
            "{target}"
        );
        let args = fixture.log(&format!("{target}.args"));
        if target == "grok" {
            assert!(args.contains("--output-format\njson"), "{args}");
        }
        if target == "opencode" {
            assert!(
                args.starts_with("run\n--format\njson\n--standalone"),
                "{args}"
            );
            assert!(!args.contains("--add-dir"), "{args}");
        }
    }
}

#[test]
fn connected_foreign_launch_is_reserved_once_without_native_spawn() {
    let fixture = Fixture::new("opencode", ("GROK_SESSION_ID", "id"));
    fixture.claim();
    let list = fixture.mcp_queue(serde_json::json!({"file": fixture.doc}));
    let action = list["queue_actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["kind"] == "launch")
        .unwrap_or_else(|| panic!("expected foreign launch: {list:#}"));
    assert_eq!(action["next_action_argv"][2], "launch");
    assert_eq!(action["next_action_argv"][10], "--detach");
    assert_eq!(action["handoff"]["watch_argv"][2], "watch");
    assert!(
        list["queue_actions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["kind"] != "start"),
        "{list:#}"
    );
    let request = serde_json::json!({
        "file": fixture.doc,
        "next_action_id": action["next_action_id"],
    });
    let reserved = fixture.mcp_queue(request.clone());
    assert_eq!(
        reserved["receipt"]["state"], "external_reserved",
        "{reserved:#}"
    );
    assert_eq!(reserved["execute_argv"], action["next_action_argv"]);
    assert!(reserved.get("spawn").is_none(), "{reserved:#}");
    let replay = fixture.mcp_queue(request);
    assert!(replay.get("execute_argv").is_none(), "{replay:#}");
    assert!(replay.get("spawn").is_none(), "{replay:#}");
}

/// A headless worker that ends without a result is recorded as stopped with
/// `queue freeze`, never reported, and the launch fails.
#[test]
fn a_worker_that_ends_without_a_result_is_frozen_not_reported() {
    let fixture = Fixture::new("codex", ("CLAUDECODE", "1"));
    fixture.claim();
    let args = fixture.launch_args();
    let output = fixture
        .command(&args.iter().map(String::as_str).collect::<Vec<_>>())
        .env("FAKE_FAIL", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("headless `codex exec` worker ended without a result"),
        "{stderr}"
    );
    let report = fixture.claim_report();
    assert_ne!(claim_field(&report, "state"), "reported", "{report:#}");
}

/// A finished worker whose report declares no result class is left owed to
/// the coordinator (`#finishedheadrefill`): not reported, not retried.
#[test]
fn a_report_without_a_result_class_stays_owed_to_the_coordinator() {
    let fixture = Fixture::new("codex", ("CLAUDECODE", "1"));
    fixture.claim();
    let args = fixture.launch_args();
    let output = fixture
        .command(&args.iter().map(String::as_str).collect::<Vec<_>>())
        .env("FAKE_NO_CLASS", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("The report is owed to the coordinator"),
        "{stderr}"
    );
    let report = fixture.claim_report();
    assert_ne!(claim_field(&report, "state"), "reported", "{report:#}");
    let pool = fixture.ok(&["queue", "pool", &fixture.doc, "--json"]);
    let pool: serde_json::Value = serde_json::from_slice(&pool.stdout).unwrap();
    let owed = pool["report_owed"].as_array().cloned().unwrap_or_default();
    assert_eq!(owed.len(), 1, "{pool:#}");
    assert!(
        pool["next_heads"]
            .as_array()
            .is_none_or(|heads| heads.is_empty()),
        "{pool:#}"
    );
}

/// A launch for a generation the claim does not hold is refused before
/// anything runs.
#[test]
fn a_launch_for_a_stale_generation_is_refused_before_any_spawn() {
    let fixture = Fixture::new("codex", ("CLAUDECODE", "1"));
    fixture.claim();
    let mut args = fixture.launch_args();
    let generation = args.iter().position(|arg| arg == "--generation").unwrap() + 1;
    args[generation] = "7".to_string();
    let output = fixture.run(&args.iter().map(String::as_str).collect::<Vec<_>>());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("current claimed generation"), "{stderr}");
    assert!(!Path::new(&fixture.logs.join("codex.args")).exists());
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// `#agentownagent`: a plain row's own `agent=codex` (the sdk-dev
/// `#review agent=codex` case) under a Claude Code coordinator yields only
/// the launch, with its watch, never a native spawn.
#[test]
fn a_row_level_agent_from_a_claude_coordinator_yields_only_the_launch() {
    let fixture = Fixture::with_queue("", &format!("{ITEM} agent=codex"), ("CLAUDECODE", "1"));
    let claimed = fixture.claim();
    assert!(
        claimed.contains("agent-doc queue launch") && claimed.contains("--generation 1"),
        "{claimed}"
    );
    assert!(claimed.contains("agent-doc queue watch"), "{claimed}");
    assert!(claimed.contains("`Monitor`"), "{claimed}");
    assert!(
        !claimed.contains("reserve the exact native spawn"),
        "{claimed}"
    );
    let report = fixture.claim_report();
    let policy = &claim_field(&report, "dispatch_policy");
    assert_eq!(policy["harness"], "codex", "{report:#}");

    // The same row under a Codex coordinator spawns natively.
    let fixture = Fixture::with_queue(
        "",
        &format!("{ITEM} agent=codex"),
        ("CODEX_THREAD_ID", "thread-coordinator"),
    );
    let claimed = fixture.claim();
    assert!(
        claimed.contains("reserve the exact native spawn"),
        "{claimed}"
    );
    assert!(!claimed.contains("agent-doc queue launch"), "{claimed}");
}

/// `#agentownagent`: a headless launch journals the child's structured
/// events, and `queue watch` replays them one line each and exits 0 on the
/// reported exit.
#[test]
fn queue_watch_streams_the_launch_journal_and_exits_on_completion() {
    let fixture = Fixture::new("codex", ("CLAUDECODE", "1"));
    fixture.claim();
    let args = fixture.launch_args();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    fixture.ok(&args);
    let journal = fs::read_to_string(
        fixture
            .root
            .join(".agent-doc/queue-launch/finish-sdk-g1.journal.jsonl"),
    )
    .unwrap();
    assert!(journal.contains("\"kind\":\"start\""), "{journal}");
    assert!(journal.contains("\"class\":\"reported\""), "{journal}");

    let watch = fixture.run(&["queue", "watch", &fixture.doc, "--item", ITEM]);
    let lines = stdout_of(&watch);
    assert!(watch.status.success(), "{lines}");
    for expected in [
        "codex finish sdk: start: headless `codex exec` worker",
        "codex finish sdk: step: run: cargo test -p sdk",
        "codex finish sdk: step: edit: src/sdk.rs",
        "codex finish sdk: message: **Summary** fake codex worker report",
        "codex finish sdk: exit reported: report fed to queue report-complete",
    ] {
        assert!(lines.contains(expected), "{expected}:\n{lines}");
    }
    assert!(!lines.contains("heartbeat"), "{lines}");
    assert!(
        lines.lines().all(|line| line.chars().count() <= 220),
        "{lines}"
    );
}

/// A pid that existed and is gone now.
fn dead_pid() -> u32 {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

/// `#agentownagent`: a launcher that died with no exit record is stopped,
/// never alive: `queue watch` reports it and exits 1, and the pool lists the
/// running claim as STOPPED with the freeze that records it.
#[test]
fn a_dead_launcher_pid_is_surfaced_as_stopped_not_alive() {
    let fixture = Fixture::new("codex", ("CLAUDECODE", "1"));
    fixture.claim();
    let pid = dead_pid();
    let worker_id = format!("queue-launch:codex:{pid}");
    fixture.ok(&[
        "queue",
        "start",
        &fixture.doc,
        "--item",
        ITEM,
        "--owner",
        "subagent:sdk",
        "--generation",
        "1",
        "--worker-id",
        &worker_id,
    ]);
    let dir = fixture.root.join(".agent-doc/queue-launch");
    fs::create_dir_all(&dir).unwrap();
    let start = serde_json::json!({
        "seq": 0,
        "at": 1,
        "kind": "start",
        "text": "worker started",
        "launch": {
            "file": fixture.doc,
            "item": ITEM,
            "handle": ITEM,
            "owner": "subagent:sdk",
            "generation": 1,
            "harness": "codex",
            "worker_id": worker_id,
            "pid": pid,
        }
    });
    let step = serde_json::json!({"seq": 1, "at": 2, "kind": "step", "text": "run: make check"});
    fs::write(
        dir.join("finish-sdk-g1.journal.jsonl"),
        format!("{start}\n{step}\n"),
    )
    .unwrap();

    let watch = fixture.run(&["queue", "watch", &fixture.doc, "--item", ITEM]);
    let lines = stdout_of(&watch);
    assert_eq!(watch.status.code(), Some(1), "{lines}");
    assert!(
        lines.contains("codex finish sdk: step: run: make check"),
        "{lines}"
    );
    assert!(
        lines.contains(&format!(
            "exit stopped: launcher pid {pid} exited without a result"
        )),
        "{lines}"
    );

    let pool = fixture.ok(&["queue", "pool", &fixture.doc]);
    let text = stdout_of(&pool);
    assert!(
        text.contains(&format!("STOPPED, launcher pid {pid} is gone")),
        "{text}"
    );
    assert!(!text.contains(&format!("pid {pid} alive")), "{text}");
    assert!(text.contains("queue freeze"), "{text}");
    let pool = fixture.ok(&["queue", "pool", &fixture.doc, "--json"]);
    let pool: serde_json::Value = serde_json::from_slice(&pool.stdout).unwrap();
    assert_eq!(pool["launched"][0]["pid_alive"], false, "{pool:#}");
    assert_eq!(
        pool["launched"][0]["current_step"], "run: make check",
        "{pool:#}"
    );
}

/// A fake interactive Claude Code TUI for the tmux launch (`#agentownagent`):
/// it renders the idle composer between rules, enables bracketed paste, and
/// on a submitted brief either works (busy frames with an activity line),
/// writes the report file the brief names and returns to idle
/// (`FAKE_MODE=report`), or goes idle without a report (`FAKE_MODE=silent`).
const FAKE_INTERACTIVE_WORKER: &str = r#"#!/usr/bin/env python3
import os, re, select, sys, termios, time
d = os.environ["FAKE_LOGS"]
mode = os.environ.get("FAKE_MODE", "report")
harness = os.path.basename(sys.argv[0])
if sys.argv[1:] == ["--version"]:
    print("opencode v2.2.5")
    sys.exit(0)
with open(os.path.join(d, "tui.args"), "w") as f:
    f.write("\n".join(sys.argv[1:]) + "\n")
with open(os.path.join(d, "tui.env"), "w") as f:
    f.write("\n".join("%s=%s" % kv for kv in os.environ.items()) + "\n")
try:
    attrs = termios.tcgetattr(0)
    # Raw input like a real TUI: Enter is CR, and a pasted newline (tmux
    # pastes LF as CR) stays inside the bracketed paste markers.
    attrs[0] &= ~termios.ICRNL
    attrs[3] &= ~(termios.ECHO | termios.ICANON)
    attrs[6][termios.VMIN] = 1
    attrs[6][termios.VTIME] = 0
    termios.tcsetattr(0, termios.TCSANOW, attrs)
except termios.error:
    pass
RULE = "─" * 40 + "\n"
FOOTER = "  Opus 4.8 ctx:40% ~/fake main\n  ⏵⏵ accept edits on (shift+tab to cycle)\n"
draft = ""
started = False
def frame(activity=None):
    lines = draft.replace("\r", "\n").count("\n")
    shown = draft if not lines else "[Pasted text +%d lines]" % lines
    top = ""
    if activity is not None:
        top = activity + "\n✶ Generating… (3s · esc to interrupt)\n"
    if harness == "opencode":
        composer = shown or ("Ask anything, / for commands, @ for context…" if not started else "")
        status = ("🯧 esc interrupt · " if activity else "") + "Build · sample-model · OpenCode · ctrl+p menu"
        body = "▪ oc mini v2.2.5 · ~/sample-app\n┃ " + composer + "\n" + status + "\n"
        cursor = "\x1b[%d;3H" % (top.count("\n") + 2)
    elif harness == "grok":
        body = ("╭" + "─" * 55 + "╮\n│ ❯ " + shown + " │\n╰" + "─" * 55 + "╯\n"
                + ("Ctrl+c:cancel\n" if activity else "Shift+Tab:mode │ Ctrl+x:shortcuts\n"))
        cursor = "\x1b[%d;5H" % (top.count("\n") + 2)
    else:
        body = RULE + "❯ " + shown + "\n" + RULE + FOOTER
        cursor = "\x1b[%d;%dH" % (top.count("\n") + 2, 3 + len(shown))
    sys.stdout.write("\x1b[2J\x1b[H\x1b[?2004h" + top + body + cursor)
    sys.stdout.flush()
def work(prompt):
    global started
    started = True
    with open(os.path.join(d, "tui.prompt"), "w") as f:
        f.write(prompt)
    report = re.search(r"report FILE `([^`]+)`", prompt)
    for step in ["• Read src/sdk.rs", "• Ran cargo test -p sdk", "• Wrote the report"]:
        frame(step)
        time.sleep(3)
    if mode == "report" and report:
        with open(report.group(1), "w") as f:
            f.write("**Summary** fake interactive %s report\n\nagent-doc-result: prose-only\n" % harness)
    frame()
frame()
pending = ""
in_paste = False
while True:
    ready, _, _ = select.select([sys.stdin], [], [], 0.5)
    if not ready:
        continue
    data = os.read(0, 65536)
    if not data:
        break
    pending += data.decode("utf-8", "replace")
    while pending:
        if in_paste:
            end = pending.find("\x1b[201~")
            if end < 0:
                break
            draft += pending[:end]
            pending = pending[end + 6:]
            in_paste = False
            frame()
            continue
        start = pending.find("\x1b[200~")
        keys, pending = (pending, "") if start < 0 else (pending[:start], pending[start + 6:])
        in_paste = start >= 0
        for ch in keys:
            if ch == "\r":
                line, draft = draft, ""
                if line.strip():
                    work(line)
                else:
                    frame()
            elif ch == "\x15":
                draft = ""
                frame()
            elif ch >= " " or ch == "\n":
                draft += ch
                frame()
"#;

/// A private tmux server for one test (`env -u TMUX tmux -L <unique>`), killed
/// by its exact socket name when the test ends, even on a panic.
struct PrivateTmux {
    socket: String,
}

impl PrivateTmux {
    fn new(label: &str) -> Self {
        Self {
            socket: format!("agent-doc-{label}-test-{}", std::process::id()),
        }
    }

    fn tmux(&self, args: &[&str]) -> Output {
        Command::new("tmux")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .args(["-L", &self.socket])
            .args(args)
            .output()
            .unwrap()
    }

    fn sessions(&self) -> Vec<String> {
        String::from_utf8_lossy(
            &self
                .tmux(&["list-sessions", "-F", "#{session_name}"])
                .stdout,
        )
        .lines()
        .map(str::to_string)
        .collect()
    }
}

impl Drop for PrivateTmux {
    fn drop(&mut self) {
        let socket_path = String::from_utf8_lossy(
            &self
                .tmux(&["display-message", "-p", "#{socket_path}"])
                .stdout,
        )
        .trim()
        .to_string();
        let _ = self.tmux(&["kill-server"]);
        if !socket_path.is_empty() {
            let _ = fs::remove_file(socket_path);
        }
    }
}

/// A protocol fixture, not a model. It imitates the Codex empty composer,
/// then delivers two native receipt ids before publishing either handback.
const FAKE_CODEX_HUB: &str = r#"#!/usr/bin/env python3
import json, os, subprocess, sys, termios, time
from pathlib import Path
if sys.argv[1:] == ["features", "list"]:
    print("multi_agent_v2 stable false")
    sys.exit(0)
exe = os.environ["FAKE_HUB_EXE"]
doc = os.environ["FAKE_HUB_DOC"]
logs = Path(os.environ["FAKE_LOGS"])
attrs = termios.tcgetattr(0)
attrs[0] &= ~termios.ICRNL
attrs[3] &= ~(termios.ECHO | termios.ICANON)
termios.tcsetattr(0, termios.TCSANOW, attrs)
def idle():
    sys.stdout.write("\x1b[2J\x1b[H\x1b[?2004h\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m\n\n  GPT-5.6-Sol high · ~/work/sample-app · ← for agents\n\x1b[1;3H")
    sys.stdout.flush()
def cli(*args, text=None):
    return subprocess.run([exe, "queue", "hub", doc, *args], text=True,
                          input=text, capture_output=True, check=True).stdout
idle()
pending = b""
for attempt in range(1):
    while b"\x1b[201~\r" not in pending:
        chunk = os.read(0, 65536)
        if not chunk:
            sys.exit(1)
        pending += chunk
    sys.stdout.write("\x1b[2J\x1b[H• Coordinating native workers\n")
    sys.stdout.flush()
    offers = []
    for number in range(2):
        request = json.loads(cli("next", "--wait-secs", "30"))
        assert len(request["worker_prompt"]) < 1500
        assert "operator authorization" in Path(request["brief_path"]).read_text()
        worker = "native-worker-%s" % number
        cli("bind", "--id", request["id"], "--worker-id", worker)
        offers.append((request, worker))
    (logs / "bound.json").write_text(json.dumps([(r["id"], w) for r, w in offers]))
    for request, worker in offers:
        text = "**Summary** hub report for %s\n\nagent-doc-result: prose-only\n" % request["item"]
        cli("report", "--id", request["id"], "--worker-id", worker, text=text)
    idle()
time.sleep(600)
"#;

#[test]
#[ignore = "live tmux: run through make tmux-ci"]
fn two_cross_harness_rows_reuse_one_hub_and_keep_distinct_native_receipts() {
    const FIRST: &str = "Run the same recurring smoke task for the sample application alpha";
    const SECOND: &str = "Run the same recurring smoke task for the sample application beta";
    let fixture = Fixture::with_queue(
        "agent=codex",
        &format!("{FIRST}\n- {SECOND}"),
        ("CLAUDECODE", "1"),
    );
    let fake = fixture.bin.join("codex");
    fs::write(&fake, FAKE_CODEX_HUB).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let server = PrivateTmux::new("codex-hub");
    let pane = server.tmux(&[
        "new-session",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-s",
        "operator",
        "sleep",
        "600",
    ]);
    assert!(pane.status.success());
    let pane = String::from_utf8(pane.stdout).unwrap().trim().to_string();
    for (item, owner) in [(FIRST, "subagent:a"), (SECOND, "subagent:b")] {
        fixture.ok(&[
            "queue",
            "claim",
            &fixture.doc,
            "--item",
            item,
            "--owner",
            owner,
        ]);
    }
    let launch = |item, owner| {
        fixture
            .command(&[
                "queue",
                "launch",
                &fixture.doc,
                "--item",
                item,
                "--owner",
                owner,
                "--generation",
                "1",
            ])
            .env("AGENT_DOC_TMUX_SOCKET", &server.socket)
            .env("TMUX_PANE", &pane)
            .env("FAKE_HUB_EXE", env!("CARGO_BIN_EXE_agent-doc"))
            .env("FAKE_HUB_DOC", &fixture.doc)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let first = launch(FIRST, "subagent:a");
    let second = launch(SECOND, "subagent:b");
    for (item, child) in [(FIRST, first), (SECOND, second)] {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let shown = fixture.ok(&["queue", "show", &fixture.doc, "--item", item]);
        assert!(String::from_utf8_lossy(&shown.stdout).contains(&format!("hub report for {item}")));
        let watched = fixture.ok(&[
            "queue",
            "watch",
            &fixture.doc,
            "--item",
            item,
            "--wait-start-secs",
            "0",
        ]);
        assert!(
            String::from_utf8_lossy(&watched.stdout)
                .contains("report fed to queue report-complete")
        );
    }
    let received = fs::read_to_string(fixture.logs.join("bound.json")).unwrap();
    let bindings: Vec<(String, String)> = serde_json::from_str(&received).unwrap();
    assert_eq!(bindings.len(), 2);
    assert_ne!(bindings[0].0, bindings[1].0);
    assert_ne!(bindings[0].1, bindings[1].1);
    let sessions = server.sessions();
    assert_eq!(
        sessions
            .iter()
            .filter(|name| name.starts_with("adw-hub-codex-"))
            .count(),
        1
    );
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    let retained = server.tmux(&[
        "list-panes",
        "-a",
        "-F",
        "#{pane_id}|#{session_name}|#{@agent-doc-hub}",
    ]);
    let retained = String::from_utf8_lossy(&retained.stdout);
    let dock = retained
        .lines()
        .find(|line| line.split('|').nth(2).is_some_and(|key| key.len() == 64))
        .expect("the same registered hub remains after the last report");
    let (hub_pane, rest) = dock.split_once('|').unwrap();
    assert!(rest.starts_with("adw-hub-codex-"), "{dock}");
    let active = server.tmux(&["display-message", "-p", "-t", "operator:", "#{pane_id}"]);
    assert_eq!(String::from_utf8_lossy(&active.stdout).trim(), pane);
    let late = fixture
        .command(&[
            "queue",
            "hub",
            &fixture.doc,
            "report",
            "--id",
            &bindings[0].0,
            "--worker-id",
            &bindings[0].1,
        ])
        .env("TMUX_PANE", hub_pane)
        .env("AGENT_DOC_TMUX_SOCKET", &server.socket)
        .output()
        .unwrap();
    assert!(!late.status.success());
    assert!(String::from_utf8_lossy(&late.stderr).contains("not an open offer"));
}

impl Fixture {
    /// Replace the selected headless fixture with the interactive TUI.
    fn interactive_worker(&self, harness: &str) {
        let path = self.bin.join(harness);
        fs::write(&path, FAKE_INTERACTIVE_WORKER).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn interactive_launch(&self, server: &PrivateTmux, mode: &str, extra: &[&str]) -> Output {
        let mut args = vec![
            "queue",
            "launch",
            &self.doc,
            "--item",
            ITEM,
            "--owner",
            "subagent:sdk",
            "--generation",
            "1",
            "--cwd",
            self.root.to_str().unwrap(),
            "--ready-timeout-secs",
            "30",
        ];
        args.extend_from_slice(extra);
        let mut command = self.command(&args);
        command
            .env("AGENT_DOC_TMUX_SOCKET", &server.socket)
            .env("FAKE_MODE", mode);
        command.output().unwrap()
    }

    fn journal(&self) -> String {
        fs::read_to_string(
            self.root
                .join(".agent-doc/queue-launch/finish-sdk-g1.journal.jsonl"),
        )
        .unwrap_or_default()
    }
}

/// `#agentownagent`: a Codex coordinator's `agent=claude` worker runs as an
/// interactive TUI in its own detached tmux session. The brief arrives as the
/// first prompt, the worker's report file plus an idle composer is reported
/// through `queue report-complete`, every state change is journaled, and the
/// session is removed by its exact name.
#[test]
#[ignore = "live tmux: run through make tmux-ci"]
fn grok_and_opencode_interactive_workers_report_through_the_detached_launcher() {
    for target in ["grok", "opencode"] {
        let fixture = Fixture::new(target, ("CODEX_THREAD_ID", "id"));
        fixture.interactive_worker(target);
        fixture.claim();
        let server = PrivateTmux::new(target);
        let launched = fixture.interactive_launch(&server, "report", &[]);
        fixture.assert_reported_and_closed(
            &launched,
            target,
            &format!("fake interactive {target} report"),
        );
        let args = fixture.log("tui.args");
        if target == "opencode" {
            assert!(args.starts_with("mini\n--standalone"), "{args}");
            assert!(!args.contains("--add-dir"), "{args}");
        } else {
            assert!(args.starts_with("--add-dir"), "{args}");
        }
    }
}

#[test]
#[ignore = "live tmux: run through make tmux-ci"]
fn an_interactive_launch_runs_in_its_own_tmux_session_and_reports_the_file() {
    let fixture = Fixture::new("claude", ("CODEX_THREAD_ID", "thread-coordinator"));
    fixture.interactive_worker("claude");
    let server = PrivateTmux::new("launch-report");
    // An operator session the launch must never touch.
    assert!(
        server
            .tmux(&["new-session", "-d", "-s", "operator", "sleep", "600"])
            .status
            .success()
    );
    fixture.claim();

    let launched = fixture.interactive_launch(&server, "report", &["--idle-owed-secs", "60"]);
    let stderr = String::from_utf8_lossy(&launched.stderr);
    assert!(launched.status.success(), "{stderr}");
    assert!(
        stderr.contains("tmux attach -t =adw-finish-sdk-g1"),
        "{stderr}"
    );

    let prompt = fs::read_to_string(fixture.logs.join("tui.prompt")).unwrap();
    assert!(
        prompt.contains("in the detached tmux session `adw-finish-sdk-g1`"),
        "{prompt}"
    );
    let env = fs::read_to_string(fixture.logs.join("tui.env")).unwrap();
    assert!(
        !env.lines().any(|line| line.starts_with("CODEX_THREAD_ID=")),
        "{env}"
    );
    assert!(
        env.lines()
            .any(|line| line.starts_with("XDG_CONFIG_HOME=") && line.ends_with("/xdg")),
        "the launcher's environment, not the older server's: {env}"
    );
    assert!(
        !fixture
            .root
            .join(".agent-doc/queue-launch/finish-sdk-g1.env")
            .exists(),
        "the pane deletes the environment file"
    );
    let args = fs::read_to_string(fixture.logs.join("tui.args")).unwrap();
    assert!(
        !args.contains("-p\n") && args.contains("--add-dir"),
        "{args}"
    );

    fixture.assert_reported_and_closed(&launched, "claude", "fake interactive claude report");
    let journal = fixture.journal();
    for expected in [
        "tmux session adw-finish-sdk-g1 started",
        "brief submitted as the first prompt",
        "\"busy\"",
        "• Ran cargo test -p sdk",
        "report written",
        "\"reported\"",
        "tmux session adw-finish-sdk-g1 removed (reported)",
    ] {
        assert!(journal.contains(expected), "{expected}:\n{journal}");
    }
    assert_eq!(server.sessions(), vec!["operator".to_string()]);

    let watch = fixture.run(&["queue", "watch", &fixture.doc, "--item", ITEM]);
    let lines = stdout_of(&watch);
    assert!(watch.status.success(), "{lines}");
    assert!(lines.contains("claude finish sdk: step: busy"), "{lines}");
    assert!(
        lines.contains("claude finish sdk: exit reported"),
        "{lines}"
    );
}

/// `#agentownagent`: an interactive worker whose composer goes idle with no
/// report file is stopped, not reported, and its session is kept for the
/// operator to inspect.
#[test]
#[ignore = "live tmux: run through make tmux-ci"]
fn an_idle_interactive_worker_without_a_report_is_stopped_and_kept() {
    let fixture = Fixture::new("claude", ("CODEX_THREAD_ID", "thread-coordinator"));
    fixture.interactive_worker("claude");
    let server = PrivateTmux::new("launch-silent");
    fixture.claim();

    let launched = fixture.interactive_launch(&server, "silent", &["--idle-owed-secs", "3"]);
    let stderr = String::from_utf8_lossy(&launched.stderr);
    assert!(!launched.status.success(), "{stderr}");
    assert!(stderr.contains("with no report file"), "{stderr}");
    let report = fixture.claim_report();
    assert_ne!(claim_field(&report, "state"), "reported", "{report:#}");
    assert!(
        fixture.journal().contains("\"stopped\""),
        "{}",
        fixture.journal()
    );
    assert_eq!(server.sessions(), vec!["adw-finish-sdk-g1".to_string()]);
}
