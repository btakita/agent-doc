//! `agent-doc queue launch` in its own agent (`#agentownagent`): the worker
//! runs as a normal interactive `codex` / `claude` TUI in its own DETACHED
//! tmux session on the operator's tmux server.
//!
//! The launcher never steals focus and never touches a session or pane it
//! did not create: it creates `adw-<item>-g<N>` with `new-session -d`, waits
//! for the TUI's composer, submits the brief as the first prompt with a
//! bracketed paste, and then supervises the pane. The worker's hand-back is
//! the per-attempt report file named in the brief. When that file exists and
//! the composer is idle, the launcher returns the report and the caller feeds
//! it to `queue report-complete`, then removes the session by its exact name.
//! A dead pane, or an idle composer with no report for `idle_owed_secs`, ends
//! the attempt as stopped and keeps the session for inspection.
//!
//! Each state change (busy / idle, the latest visible activity line, report
//! written) is one journal record, so `queue watch` streams it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use agent_doc_harness::{HarnessConfig, PaneComposerProjection};
use agent_doc_queue::launch_journal::JournalKind;
use agent_doc_queue::stage_launch;
use agent_doc_queue_io::launch_journal_io::JournalWriter;

/// How often the launcher reads the pane.
const POLL: Duration = Duration::from_millis(1500);

/// Everything one interactive launch needs.
pub struct TmuxWorker<'a> {
    pub tmux: &'a tmux_router::Tmux,
    pub content: &'a str,
    pub agent: &'a str,
    pub session: &'a str,
    pub prompt: &'a str,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub cwd: Option<&'a Path>,
    pub add_dirs: &'a [PathBuf],
    pub report_path: &'a Path,
    pub idle_owed_secs: u64,
    pub ready_timeout_secs: u64,
    pub journal: &'a JournalWriter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaneState {
    Starting,
    Busy,
    Idle,
    Draft,
    /// A permission / approval prompt waits for a person.
    Blocked,
}

impl PaneState {
    fn label(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Busy => "busy",
            Self::Idle => "idle",
            Self::Draft => "composer holds unsubmitted text",
            Self::Blocked => "waiting on a prompt in the pane (attach to answer it)",
        }
    }
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Write the launcher's environment (minus every harness identity key and
/// the pane-owned tmux keys) as an owner-only shell file the pane sources and
/// deletes before it execs the TUI. The operator's tmux server may have been
/// started long ago with another environment; the worker gets the launcher's,
/// like a headless child does, and no value ever appears on a command line.
#[cfg(unix)]
pub(super) fn write_env_file(path: &Path) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut body = String::new();
    for (key, value) in std::env::vars_os() {
        let (Some(key), Some(value)) = (key.to_str(), value.to_str()) else {
            continue;
        };
        let identifier = !key.is_empty()
            && !key.starts_with(|c: char| c.is_ascii_digit())
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !identifier
            || stage_launch::CHILD_ENV_REMOVALS.contains(&key)
            || matches!(key, "TMUX" | "TMUX_PANE")
            // Read-only in `sh` / bash: assigning one aborts the source.
            || matches!(
                key,
                "BASHOPTS" | "SHELLOPTS" | "BASH_VERSINFO" | "EUID" | "PPID" | "UID"
            )
        {
            continue;
        }
        body.push_str(&format!("export {key}={}\n", shell_quote(value)));
    }
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err)
                .with_context(|| format!("queue launch: cannot remove {}", path.display()));
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("queue launch: cannot create {}", path.display()))?;
    file.write_all(body.as_bytes())
        .with_context(|| format!("queue launch: cannot write {}", path.display()))?;
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn write_env_file(_path: &Path) -> Result<()> {
    bail!("interactive queue launch needs Unix file permissions; use --headless");
}

/// The pane command: source (and delete) the launcher's environment file,
/// then `env` without every harness identity key (and with the document's
/// `env:` values), then the TUI program and its interactive args.
fn pane_command(worker: &TmuxWorker<'_>, env_file: &Path, cwd: &Path) -> Result<Vec<String>> {
    let config = agent_doc_config::load().unwrap_or_default();
    let program = config
        .agents
        .get(worker.agent)
        .map(|agent| agent.command.clone())
        .filter(|command| !command.trim().is_empty())
        .unwrap_or_else(|| worker.agent.to_string());
    let (frontmatter, _) = agent_doc_frontmatter::frontmatter::parse(worker.content)?;
    let overrides = agent_doc_config::env::expand_values(&frontmatter.env)?;
    let program = agent_doc_harness::spawn_program::resolve_headless_program(
        &program,
        stage_launch::CHILD_ENV_REMOVALS,
        &overrides,
        |key| std::env::var(key).ok(),
        cwd,
    )?;
    let opencode_standalone = if worker.agent == "opencode" {
        let mut version = agent_doc_agent_io::agent::harness_command(
            &program.resolved.program,
            stage_launch::CHILD_ENV_REMOVALS,
            &overrides,
        )?;
        version.current_dir(cwd);
        if let Some(path) = &program.child_path {
            version.env("PATH", path);
        }
        agent_doc_agent_io::agent::opencode::supports_standalone(version)?
    } else {
        false
    };
    let mut command = vec![
        "sh".to_string(),
        "-c".to_string(),
        "f=$1; shift; . \"$f\"; rm -f -- \"$f\"; exec \"$@\"".to_string(),
        "agent-doc-queue-launch".to_string(),
        env_file.display().to_string(),
        "env".to_string(),
    ];
    for key in stage_launch::CHILD_ENV_REMOVALS {
        command.push("-u".to_string());
        command.push((*key).to_string());
    }
    // env(1) requires option arguments before assignments.
    for (key, value) in &overrides {
        if value.is_none() {
            command.extend(["-u".to_string(), key.clone()]);
        }
    }
    for (key, value) in overrides {
        if let Some(value) = value {
            command.push(format!("{key}={value}"));
        }
    }
    if let Some(path) = program.child_path {
        command.push(format!("PATH={path}"));
    }
    command.push(program.resolved.program);
    if opencode_standalone {
        command.extend(["mini".to_string(), "--standalone".to_string()]);
    }
    // The report file's directory must be writable from the worker's sandbox.
    let mut add_dirs = vec![
        worker
            .report_path
            .parent()
            .map(|dir| dir.display().to_string())
            .unwrap_or_default(),
    ];
    add_dirs.extend(worker.add_dirs.iter().map(|dir| dir.display().to_string()));
    add_dirs.retain(|dir| !dir.is_empty());
    command.extend(stage_launch::interactive_args(
        worker.agent,
        worker.model,
        worker.effort,
        &add_dirs,
    ));
    Ok(command)
}

/// Create the detached session and return its pane id.
pub(super) fn create_session(worker: &TmuxWorker<'_>) -> Result<String> {
    let cwd = match worker.cwd {
        Some(cwd) => cwd.to_path_buf(),
        None => std::env::current_dir().context("queue launch: no current directory")?,
    };
    let env_file = worker.report_path.with_extension("env");
    let command = pane_command(worker, &env_file, &cwd)?;
    write_env_file(&env_file)?;
    let output = worker
        .tmux
        .cmd()
        .args([
            "new-session",
            "-d",
            "-s",
            worker.session,
            "-x",
            "220",
            "-y",
            "50",
            "-c",
            &cwd.display().to_string(),
            "-P",
            "-F",
            "#{pane_id}",
            "--",
        ])
        .args(&command)
        .env_remove("TMUX_PANE")
        .output()
        .context("queue launch: cannot run tmux new-session")?;
    if !output.status.success() {
        bail!(
            "queue launch: tmux new-session -d -s {} failed: {}",
            worker.session,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let pane = String::from_utf8_lossy(&output.stdout).trim().to_string();
    anyhow::ensure!(
        !pane.is_empty(),
        "queue launch: tmux new-session printed no pane id"
    );
    // A pane that exits stays readable, so its end is observed, not guessed.
    if let Err(err) = worker.tmux.enable_remain_on_exit(&pane) {
        eprintln!("[queue] launch: {err:#}");
    }
    Ok(pane)
}

/// Whether the session named exactly `session` exists (`=` disables tmux's
/// prefix and pattern matching, so `adw-x-g1` never matches `adw-x-g10`).
pub fn session_exists_exact(tmux: &tmux_router::Tmux, session: &str) -> bool {
    tmux.cmd()
        .args(["has-session", "-t", &format!("={session}")])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Remove the session named exactly `session`, never another.
pub fn kill_session_exact(tmux: &tmux_router::Tmux, session: &str) -> Result<()> {
    let output = tmux
        .cmd()
        .args(["kill-session", "-t", &format!("={session}")])
        .output()
        .context("failed to run tmux kill-session")?;
    if !output.status.success() {
        bail!(
            "tmux kill-session -t ={session} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// The retired launch has one pane. Keep only a bounded portion of its
/// history and leave the original handback in the claim ledger.
pub fn capture_final_screen(tmux: &tmux_router::Tmux, session: &str) -> Result<Vec<u8>> {
    let output = tmux
        .cmd()
        .args([
            "capture-pane",
            "-p",
            "-S",
            "-2000",
            "-t",
            &format!("={session}:"),
        ])
        .output()
        .context("queue archive: cannot capture tmux pane")?;
    anyhow::ensure!(
        output.status.success(),
        "queue archive: failed to capture session {session}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

fn pane_gone(worker: &TmuxWorker<'_>, pane: &str) -> bool {
    !session_exists_exact(worker.tmux, worker.session) || worker.tmux.pane_dead(pane)
}

/// The report, once it exists with content.
fn read_report(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .filter(|text| !text.trim().is_empty())
}

fn observe(worker: &TmuxWorker<'_>, pane: &str, harness: &HarnessConfig) -> (PaneState, String) {
    let capture = match agent_doc_tmux_io::capture_pane_with_ansi(worker.tmux, pane) {
        Ok(capture) => capture,
        Err(err) => {
            eprintln!("[queue] launch: cannot capture {pane}: {err}");
            return (PaneState::Starting, String::new());
        }
    };
    let blocker = harness.dispatch_blocker_reason(&capture);
    let state = match agent_doc_route_io::startup_ready::pane_composer_projection(
        worker.tmux,
        pane,
        &capture,
        harness,
    ) {
        // The routing blocker also describes ordinary active turns. Keep
        // reporting activity during those turns, and wait on permission UI.
        PaneComposerProjection::Busy if blocker.as_deref() != Some("active permission prompt") => {
            PaneState::Busy
        }
        _ if blocker.is_some() => PaneState::Blocked,
        PaneComposerProjection::ReadyEmpty { .. } => PaneState::Idle,
        PaneComposerProjection::Busy => PaneState::Busy,
        PaneComposerProjection::OperatorDraft { .. } => PaneState::Draft,
        PaneComposerProjection::AgentAddressed { .. } | PaneComposerProjection::Absent => {
            PaneState::Starting
        }
    };
    (
        state,
        agent_doc_turn_executor_tmux::prompt::strip_ansi(&capture),
    )
}

/// Start the worker, submit its brief, and supervise it until it hands back
/// a report (returned) or stops (an error saying why).
pub fn run(worker: TmuxWorker<'_>) -> Result<String> {
    let harness = HarnessConfig::from_pane_command(worker.agent)
        .with_context(|| format!("queue launch: no interactive adapter for {}", worker.agent))?;
    let pane = create_session(&worker)?;
    let attach = format!("tmux attach -t ={}", worker.session);
    eprintln!(
        "[queue] launch: `{}` worker running in detached tmux session {} (pane {pane}); attach with `{attach}` (#agentownagent)",
        worker.agent, worker.session
    );
    worker.journal.record(
        JournalKind::Step,
        &format!("tmux session {} started; attach: {attach}", worker.session),
        None,
    );

    let ready = agent_doc_route_io::startup_ready::wait_for_agent_ready_outcome(
        worker.tmux,
        &pane,
        Duration::from_secs(worker.ready_timeout_secs),
        &harness,
    );
    if !ready.is_ready() {
        if pane_gone(&worker, &pane) {
            bail!("the TUI exited before its composer was ready");
        }
        bail!(
            "the TUI showed no ready composer within {}s{}",
            worker.ready_timeout_secs,
            ready
                .blocker_reason()
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default()
        );
    }
    agent_doc_tmux_io::paste_bracketed_text_and_submit(
        worker.tmux,
        &pane,
        worker.prompt,
        Duration::from_millis(400),
    )
    .map_err(|err| anyhow::anyhow!("queue launch: could not submit the brief: {err}"))?;
    worker.journal.record(
        JournalKind::Step,
        "brief submitted as the first prompt",
        None,
    );

    let mut state = PaneState::Starting;
    let mut seen_busy = false;
    let mut last_activity: Option<String> = None;
    let mut idle_since: Option<Instant> = None;
    let mut report_seen = false;
    let submitted = Instant::now();
    loop {
        std::thread::sleep(POLL);
        if pane_gone(&worker, &pane) {
            if let Some(report) = read_report(worker.report_path) {
                worker.journal.record(
                    JournalKind::Step,
                    "pane exited after writing its report",
                    None,
                );
                return Ok(report);
            }
            bail!("the worker's pane exited without writing its report file");
        }
        let (observed, plain) = observe(&worker, &pane, &harness);
        if observed != state {
            state = observed;
            worker
                .journal
                .record(JournalKind::Step, state.label(), None);
        }
        if state == PaneState::Busy {
            seen_busy = true;
            if let Some(activity) = agent_doc_queue::launch_journal::pane_activity_line(
                &plain,
                &harness.prompt_patterns,
            ) && last_activity.as_deref() != Some(activity.as_str())
            {
                worker.journal.record(JournalKind::Step, &activity, None);
                last_activity = Some(activity);
            }
        }
        let report = read_report(worker.report_path);
        if report.is_some() && !report_seen {
            report_seen = true;
            worker.journal.record(
                JournalKind::Step,
                &format!("report written: {}", worker.report_path.display()),
                None,
            );
        }
        match state {
            PaneState::Idle | PaneState::Draft => {
                if let Some(report) = report.filter(|_| state == PaneState::Idle) {
                    return Ok(report);
                }
                let since = *idle_since.get_or_insert_with(Instant::now);
                // Before the first busy frame the brief may still be landing;
                // count idleness from the submit then.
                let idle_for = if seen_busy {
                    since.elapsed()
                } else {
                    submitted.elapsed()
                };
                if idle_for >= Duration::from_secs(worker.idle_owed_secs) {
                    bail!(
                        "the composer was {} for {}s with no report file",
                        state.label(),
                        idle_for.as_secs()
                    );
                }
            }
            PaneState::Busy | PaneState::Starting | PaneState::Blocked => idle_since = None,
        }
    }
}
