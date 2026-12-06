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
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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

impl Fixture {
    fn new(queue_agent: &str, coordinator: (&'static str, &'static str)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join(".agent-doc/locks")).unwrap();
        let bin = root.join("fake-bin");
        let logs = root.join("fake-logs");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(root.join("xdg")).unwrap();
        for (name, body) in [("codex", FAKE_CODEX), ("claude", FAKE_CLAUDE)] {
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
                 <!-- agent:queue subagents agent={queue_agent} -->\n\
                 - {ITEM}\n\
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
