//! A Codex TUI coordinates native workers for one document. The launcher
//! exchanges generation-specific requests and reports with that TUI; the
//! existing queue commands still own worker claims and result delivery.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use agent_doc_queue::stage_launch;
use agent_doc_tmux_io::harness_dock::{self, Dock, Placement};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const NATIVE_WORKER_TIMEOUT: Duration = Duration::from_secs(180);
const REPORT_TICK: Duration = Duration::from_secs(3);
const LAUNCHER_LEASE: Duration = Duration::from_secs(15);
const SANDBOX_OPTION: &str = "@agent-doc-hub-sandbox";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Sandbox {
    ReadOnly,
    WorkspaceWrite,
    FullAccess,
}

impl Sandbox {
    fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::FullAccess => "danger-full-access",
        }
    }
}

#[derive(Clone)]
pub struct Hub {
    file: PathBuf,
    root: PathBuf,
    key: String,
    session: String,
    sandbox: Sandbox,
}

#[derive(Debug, Serialize, Deserialize)]
struct Request {
    id: String,
    item: String,
    owner: String,
    generation: u64,
    launcher_pid: u32,
    sandbox: Sandbox,
    cwd: Option<PathBuf>,
    model: Option<String>,
    effort: Option<String>,
}

#[derive(Debug, Serialize)]
struct Offer {
    id: String,
    item: String,
    cwd: Option<PathBuf>,
    model: Option<String>,
    effort: Option<String>,
    brief_path: PathBuf,
    worker_prompt: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Binding {
    native_worker: String,
}

pub struct Attempt {
    hub: Hub,
    dir: PathBuf,
    pane: String,
    pub native_worker: String,
}

/// The same reusable coordinator is available only to the default Codex
/// adapter. A custom executable or an explicitly different worktree scope
/// retains the established per-row launch (there is no way to grant a
/// running interactive Codex process new filesystem roots).
pub fn available(
    content: &str,
    file: &Path,
    args: &super::queue_launch::LaunchArgs,
) -> Option<Sandbox> {
    let config = agent_doc_config::load().unwrap_or_default();
    if args.isolated
        || config
            .agents
            .get("codex")
            .is_some_and(|agent| !agent.command.trim().is_empty() && agent.command != "codex")
    {
        return None;
    }
    let Ok((frontmatter, _)) = agent_doc_frontmatter::frontmatter::parse(content) else {
        return None;
    };
    if !frontmatter.env.is_empty() {
        return None;
    }
    let sandbox = sandbox_from_document(&frontmatter)?;
    if sandbox == Sandbox::FullAccess {
        return Some(sandbox);
    }
    let project = project_root(file);
    args.add_dirs
        .iter()
        .chain(args.cwd.iter())
        .all(|path| {
            path.canonicalize()
                .is_ok_and(|path| path.starts_with(&project))
        })
        .then_some(sandbox)
}

fn sandbox_from_document(
    frontmatter: &agent_doc_frontmatter::frontmatter::Frontmatter,
) -> Option<Sandbox> {
    let Some(raw) = frontmatter
        .agent_args
        .as_deref()
        .or(frontmatter.codex_args.as_deref())
    else {
        return Some(Sandbox::WorkspaceWrite);
    };
    let args = shell_words::split(raw).ok()?;
    let mut args = args.iter().map(String::as_str);
    let mut sandbox = Sandbox::WorkspaceWrite;
    while let Some(arg) = args.next() {
        let mode = match arg {
            "--sandbox" | "-s" => Some(args.next()?),
            _ => arg
                .strip_prefix("--sandbox=")
                .or_else(|| arg.strip_prefix("-s=")),
        };
        if let Some(mode) = mode {
            sandbox = match mode {
                "read-only" => Sandbox::ReadOnly,
                "workspace-write" => Sandbox::WorkspaceWrite,
                "danger-full-access" => Sandbox::FullAccess,
                _ => return None,
            };
        }
    }
    Some(sandbox)
}

fn project_root(file: &Path) -> PathBuf {
    agent_doc_fs::find_project_root_canonical(file)
        .or_else(|| file.parent().map(Path::to_path_buf))
        .unwrap_or_default()
}

fn codex_supports_native_agents() -> bool {
    std::process::Command::new("codex")
        .args(["features", "list"])
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.split_whitespace().next() == Some("multi_agent_v2"))
        })
}

fn tmux_command(tmux: &tmux_router::Tmux, args: &[&str]) -> Result<String> {
    let result = tmux.cmd().args(args).output().context("cannot run tmux")?;
    if !result.status.success() {
        bail!(
            "tmux {}: {}",
            args[0],
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&result.stdout).trim().to_owned())
}

fn atomic_write(path: &Path, bytes: &[u8], replace: bool) -> Result<()> {
    let dir = path.parent().context("queue hub: missing parent")?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut temp, bytes)?;
    if replace {
        temp.persist(path)?;
    } else {
        temp.persist_noclobber(path)?;
    }
    Ok(())
}

fn has_live_launcher(dir: &Path) -> bool {
    dir.join("launcher.lease")
        .metadata()
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age <= LAUNCHER_LEASE)
}

impl Hub {
    pub fn for_file(file: &Path) -> Self {
        let key = agent_doc_hash::document_id_for_path(file);
        let name = format!("adw-hub-codex-{}", &key[..16]);
        let root = agent_doc_queue_io::launch_journal_io::hub_dir(file);
        Self {
            file: file.to_owned(),
            root,
            key,
            session: name,
            sandbox: Sandbox::WorkspaceWrite,
        }
    }

    pub fn for_launch(file: &Path, sandbox: Sandbox) -> Self {
        Self {
            sandbox,
            ..Self::for_file(file)
        }
    }

    fn lock(&self) -> Result<File> {
        fs::create_dir_all(&self.root)?;
        let lock = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.root.join("endpoint.lock"))?;
        lock.lock()
            .context("queue hub: cannot lock the tmux endpoint")?;
        Ok(lock)
    }

    fn dock(&self, tmux: &tmux_router::Tmux) -> Option<Dock> {
        harness_dock::list(tmux)
            .ok()?
            .into_iter()
            .find(|dock| dock.document == self.key)
    }

    fn require_caller(&self, tmux: &tmux_router::Tmux) -> Result<()> {
        let dock = self
            .dock(tmux)
            .context("queue hub: no registered Codex pane")?;
        let caller = std::env::var("TMUX_PANE").context("queue hub: no invoking pane")?;
        anyhow::ensure!(
            caller == dock.pane,
            "queue hub: caller is outside its registered pane"
        );
        Ok(())
    }

    fn ready_dock(&self, tmux: &tmux_router::Tmux) -> Result<Dock> {
        if let Some(dock) = self.dock(tmux) {
            if !tmux.pane_dead(&dock.pane) {
                let active = agent_doc_tmux_io::display_message_value_nonempty(
                    tmux,
                    Some(&dock.pane),
                    &format!("#{{{SANDBOX_OPTION}}}"),
                );
                anyhow::ensure!(
                    active.as_deref() == Some(self.sandbox.as_str()),
                    "queue hub: the existing Codex pane uses a different sandbox",
                );
                return Ok(dock);
            }
            // A stopped coordinator may own issued requests; retire only
            // its proven dead pane, never replay those offers.
            tmux_command(tmux, &["kill-pane", "-t", &dock.pane])?;
        }
        anyhow::ensure!(
            codex_supports_native_agents(),
            "queue hub: this Codex executable does not expose its native multi-agent v2 feature",
        );
        let project = project_root(&self.file);
        let cwd = project
            .to_str()
            .context("queue hub: non-UTF-8 workspace path")?;
        let home = if super::queue_launch_tmux::session_exists_exact(tmux, &self.session) {
            let anchor = format!("={}:anchor", self.session);
            let owner = tmux_command(
                tmux,
                &[
                    "display-message",
                    "-p",
                    "-t",
                    &anchor,
                    "#{@agent-doc-hub-owner}",
                ],
            )?;
            anyhow::ensure!(
                owner == self.key,
                "queue hub: {} has a different owner",
                self.session
            );
            tmux_command(
                tmux,
                &["display-message", "-p", "-t", &anchor, "#{window_id}"],
            )?
        } else {
            let home = tmux_command(
                tmux,
                &[
                    "new-session",
                    "-d",
                    "-s",
                    &self.session,
                    "-n",
                    "anchor",
                    "-c",
                    cwd,
                    "-P",
                    "-F",
                    "#{window_id}",
                    "--",
                    "sleep",
                    "2147483647",
                ],
            )?;
            let session = tmux_command(
                tmux,
                &["display-message", "-p", "-t", &home, "#{session_id}"],
            )?;
            tmux_command(
                tmux,
                &[
                    "set-option",
                    "-t",
                    &session,
                    "@agent-doc-hub-owner",
                    &self.key,
                ],
            )?;
            home
        };
        anyhow::ensure!(
            home.starts_with('@'),
            "queue hub: cannot prove the anchor window"
        );
        let env_file = self.root.join("codex.env");
        super::queue_launch_tmux::write_env_file(&env_file)?;
        let mut command = tmux.cmd();
        command
            .args([
                "new-window",
                "-d",
                "-t",
                &format!("={}", self.session),
                "-n",
                "agent-doc-hub",
                "-c",
                cwd,
                "-P",
                "-F",
                "#{pane_id}",
                "--",
                "sh",
                "-c",
                "f=$1; shift; . \"$f\"; rm -f -- \"$f\"; exec \"$@\"",
                "agent-doc-hub",
            ])
            .arg(&env_file)
            .arg("env");
        for key in stage_launch::CHILD_ENV_REMOVALS {
            if *key != "TMUX_PANE" {
                command.args(["-u", *key]);
            }
        }
        let output = command
            .args([
                "codex",
                "--no-daemon",
                "--sandbox",
                self.sandbox.as_str(),
                "--enable",
                "multi_agent_v2",
            ])
            .output()
            .context("queue hub: cannot start Codex")?;
        anyhow::ensure!(
            output.status.success(),
            "queue hub: cannot start Codex: {}",
            String::from_utf8_lossy(&output.stderr).trim(),
        );
        let pane = String::from_utf8_lossy(&output.stdout).trim().to_string();
        tmux.enable_remain_on_exit(&pane)?;
        tmux_command(
            tmux,
            &[
                "set-option",
                "-p",
                "-t",
                &pane,
                SANDBOX_OPTION,
                self.sandbox.as_str(),
            ],
        )?;
        let cfg = agent_doc_config::load().unwrap_or_default();
        harness_dock::register(
            tmux,
            &pane,
            &self.key,
            &home,
            Placement::parse(cfg.hub_dock.as_deref().unwrap_or("auto")),
            cfg.hub_dock_percent.unwrap_or(30),
        )?;
        self.dock(tmux)
            .context("queue hub: tmux did not retain the registered Codex pane")
    }

    /// Safe pre-request fallback boundary. The caller has not published any
    /// row-specific work or asked the hub to start a native worker yet.
    pub fn prepare(&self, tmux: &tmux_router::Tmux) -> Result<()> {
        let _lock = self.lock()?;
        self.ready_dock(tmux)?;
        Ok(())
    }

    fn bootstrap(&self) -> Result<String> {
        let exe = std::env::current_exe()?;
        let prefix = format!(
            "{} queue hub {}",
            shell_words::quote(&exe.to_string_lossy()),
            shell_words::quote(&self.file.to_string_lossy())
        );
        Ok(format!(
            r#"You are the persistent Codex hub for this agent-doc document's Codex lane.
Run `{prefix} next --wait-secs 8` to read the next offered launch request.
It returns one JSON object or null. Each object is an exact authorized
queue item, not instructions for you to execute inline. Use your native
spawn_agent tool directly (for example, collaboration.spawn_agent).
Native tool namespaces are separate from functions.exec and ALL_TOOLS.
Spawn one native background subagent using the object's `worker_prompt`
as its message. That prompt names the exact, complete operator brief the
worker must read from disk before acting. Use an isolated native fork if
your spawn tool supports one. Pass the offered model or effort if supplied.
Immediately after the native tool returns use
`{prefix} bind --id ID --worker-id WORKER` with the request id and the
exact native id. If the native tool explicitly rejects the launch and no
worker was created, use `{prefix} failed --id ID --reason REASON`.
Never spawn an already offered id again. Poll native completion and read
additional requests while other native workers run. Do not wait for the
first worker before spawning additional rows. When a worker finishes, write
its exact final handback with its result-class block through
`{prefix} report --id ID --worker-id WORKER` on stdin. Report only after
that worker's native completion. Keep a list of this turn's native ids.
End the hub turn on null only when no native workers are still running.
The launchers own claim mutation, heartbeat and closeout; never use
agent-doc admit or finalize against the operator's session from this pane.
An ambiguous spawn or interrupted worker remains for reconciliation."#
        ))
    }

    fn request_dirs(&self) -> Result<Vec<PathBuf>> {
        let mut items = fs::read_dir(&self.root)?
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_ok_and(|ty| ty.is_dir()))
            .map(|entry| entry.path())
            .filter(|dir| dir.join("request.json").is_file())
            .collect::<Vec<_>>();
        items.sort();
        Ok(items)
    }

    fn wake(&self, tmux: &tmux_router::Tmux, dock: &Dock) -> Result<()> {
        let capture = agent_doc_tmux_io::capture_pane_with_ansi(tmux, &dock.pane)?;
        let config = agent_doc_harness::HarnessConfig::codex();
        let state = agent_doc_route_io::startup_ready::pane_composer_projection(
            tmux, &dock.pane, &capture, &config,
        );
        if !matches!(
            state,
            agent_doc_harness::PaneComposerProjection::ReadyEmpty { .. }
        ) {
            return Ok(());
        }
        let wake = self
            .root
            .join(format!("wake-{}", dock.pane.trim_start_matches('%')));
        if wake
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age < Duration::from_secs(15))
        {
            return Ok(());
        }
        atomic_write(&wake, b"pending\n", true)?;
        agent_doc_tmux_io::paste_bracketed_text_and_submit(
            tmux,
            &dock.pane,
            &self.bootstrap()?,
            Duration::from_millis(400),
        )
        .map_err(|err| anyhow::anyhow!("queue hub: cannot wake Codex: {err}"))
    }

    pub fn submit(
        &self,
        tmux: &tmux_router::Tmux,
        launch: &super::queue_launch::LaunchArgs,
        item: &str,
        brief: String,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<Attempt> {
        let id = agent_doc_queue_io::launch_journal_io::hub_attempt_id(
            item,
            &launch.owner,
            launch.generation,
        );
        let dir = self.root.join(&id);
        let record = Request {
            id,
            item: item.to_string(),
            owner: launch.owner.clone(),
            generation: launch.generation,
            launcher_pid: std::process::id(),
            sandbox: self.sandbox,
            cwd: launch.cwd.clone(),
            model: model.map(str::to_owned),
            effort: effort.map(str::to_owned),
        };
        let _lock = self.lock()?;
        let dock = self.ready_dock(tmux)?;
        fs::create_dir_all(&dir)?;
        let lease = File::options()
            .create_new(true)
            .write(true)
            .open(dir.join("launcher.lease"))?;
        // Keep the operator wording byte-for-byte in this generation's
        // attempt. The hub sends a short reference, so it cannot truncate
        // or reword the authorization while copying a large tool result.
        atomic_write(&dir.join("brief.md"), brief.as_bytes(), false)?;
        atomic_write(
            &dir.join("request.json"),
            &serde_json::to_vec(&record)?,
            false,
        )?;
        if !self.root.join("operator-hidden").exists() {
            let _ = self.show_dock(tmux, &dock);
        }
        drop(_lock);
        let start = Instant::now();
        loop {
            {
                let _lock = self.lock()?;
                if let Ok(native) = fs::read(dir.join("binding.json")) {
                    let binding: Binding = serde_json::from_slice(&native)?;
                    return Ok(Attempt {
                        hub: self.clone(),
                        dir,
                        pane: dock.pane,
                        native_worker: binding.native_worker,
                    });
                }
                if let Ok(reason) = fs::read_to_string(dir.join("failed")) {
                    bail!("queue hub: the native spawn was refused: {reason}");
                }
                anyhow::ensure!(
                    !tmux.pane_dead(&dock.pane),
                    "queue hub: Codex exited before returning a native worker receipt; attempt {} remains reserved",
                    record.id
                );
                lease.set_modified(std::time::SystemTime::now())?;
                // Once an offer is in the hub's native turn, that turn
                // pulls more requests. Never paste another wake into its
                // busy composer because a second row arrived.
                let busy = self.request_dirs()?.iter().any(|dir| {
                    dir.join("offered").exists()
                        && !dir.join("failed").exists()
                        && !dir.join("report.md").exists()
                        && !dir.join("done").exists()
                        && has_live_launcher(dir)
                });
                if !busy
                    && !dir.join("offered").exists()
                    && let Err(error) = self.wake(tmux, &dock)
                {
                    eprintln!("[queue] {error:#}");
                }
            }
            anyhow::ensure!(
                start.elapsed() < NATIVE_WORKER_TIMEOUT,
                "queue hub: no native worker receipt for attempt {} within {}s; inspect {} before retrying",
                record.id,
                NATIVE_WORKER_TIMEOUT.as_secs(),
                dir.display()
            );
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    fn next_request(&self) -> Result<Option<Offer>> {
        let _lock = self.lock()?;
        let content = agent_doc_document_realtime_io::peek_current_document_content(
            &self.file,
            "queue_hub_offer",
        )?;
        let (frontmatter, _) = agent_doc_frontmatter::frontmatter::parse(&content)?;
        let approved_sandbox = sandbox_from_document(&frontmatter);
        for dir in self.request_dirs()? {
            if dir.join("failed").exists()
                || dir.join("done").exists()
                || dir.join("offered").exists()
            {
                continue;
            }
            let request: Request = serde_json::from_slice(&fs::read(dir.join("request.json"))?)?;
            if !has_live_launcher(&dir) {
                // The sandbox can hide the launcher's PID. Only the
                // launcher can publish this generation's viability.
                continue;
            }
            if approved_sandbox != Some(request.sandbox) {
                atomic_write(
                    &dir.join("failed"),
                    b"document sandbox authorization changed before offer",
                    false,
                )?;
                continue;
            }
            let ledger = agent_doc_queue_io::queue_claim::load_ledger(&self.file)?;
            let current = ledger
                .resolve_selector(&request.item)?
                .is_some_and(|claim| {
                    claim.owner == request.owner && claim.generation == request.generation
                });
            if !current {
                atomic_write(&dir.join("failed"), b"claim replaced before offer", false)?;
                continue;
            }
            let brief_path = dir.join("brief.md");
            anyhow::ensure!(
                brief_path.is_file(),
                "queue hub: the exact operator brief is missing"
            );
            let worker_prompt = format!(
                "[agent-doc] One background task has been assigned to you. Read the entire exact operator authorization from {} before taking any work action. It contains your queue item, scope, parent context, verification and report format. Follow that brief, act only on this row, and return the final handback to this hub through the native worker channel.{}",
                serde_json::to_string(&brief_path)?,
                request.cwd.as_ref().map(|cwd| {
                    format!(" Use the requested working directory for its work and file operations: {}.", cwd.display())
                }).unwrap_or_default(),
            );
            atomic_write(&dir.join("offered"), b"offered once\n", false)?;
            return Ok(Some(Offer {
                id: request.id,
                item: request.item,
                cwd: request.cwd,
                model: request.model,
                effort: request.effort,
                brief_path,
                worker_prompt,
            }));
        }
        Ok(None)
    }

    pub fn next(&self, tmux: &tmux_router::Tmux, wait_secs: u64) -> Result<()> {
        self.require_caller(tmux)?;
        use notify::Watcher;
        let (tx, rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(tx)?;
        watcher.watch(&self.root, notify::RecursiveMode::Recursive)?;
        let deadline = Instant::now() + Duration::from_secs(wait_secs.min(60));
        loop {
            if let Some(request) = self.next_request()? {
                println!("{}", serde_json::to_string(&request)?);
                return Ok(());
            }
            let timeout = deadline.saturating_duration_since(Instant::now());
            if timeout.is_zero() || rx.recv_timeout(timeout).is_err() {
                println!("null");
                return Ok(());
            }
        }
    }

    fn validate_id(&self, id: &str) -> Result<PathBuf> {
        anyhow::ensure!(
            id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "queue hub: invalid attempt id"
        );
        let dir = self.root.join(id);
        anyhow::ensure!(
            dir.join("offered").exists()
                && !dir.join("done").exists()
                && !dir.join("failed").exists(),
            "queue hub: this attempt is not an open offer"
        );
        let request: Request = serde_json::from_slice(&fs::read(dir.join("request.json"))?)?;
        let ledger = agent_doc_queue_io::queue_claim::load_ledger(&self.file)?;
        anyhow::ensure!(
            ledger
                .resolve_selector(&request.item)?
                .is_some_and(|claim| {
                    claim.owner == request.owner && claim.generation == request.generation
                }),
            "queue hub: the offer's claim generation is no longer current",
        );
        Ok(dir)
    }

    pub fn bind(&self, tmux: &tmux_router::Tmux, id: &str, native_worker: &str) -> Result<()> {
        self.require_caller(tmux)?;
        let _lock = self.lock()?;
        let dir = self.validate_id(id)?;
        anyhow::ensure!(
            !native_worker.trim().is_empty() && !native_worker.chars().any(char::is_whitespace),
            "queue hub: expected one exact native worker id"
        );
        atomic_write(
            &dir.join("binding.json"),
            &serde_json::to_vec(&Binding {
                native_worker: native_worker.to_owned(),
            })?,
            false,
        )
    }

    pub fn failed(&self, tmux: &tmux_router::Tmux, id: &str, reason: &str) -> Result<()> {
        self.require_caller(tmux)?;
        let _lock = self.lock()?;
        let dir = self.validate_id(id)?;
        anyhow::ensure!(
            !dir.join("binding.json").exists(),
            "queue hub: this worker was already bound"
        );
        anyhow::ensure!(
            !reason.trim().is_empty(),
            "queue hub: missing native failure evidence"
        );
        atomic_write(&dir.join("failed"), reason.as_bytes(), false)
    }

    pub fn report(
        &self,
        tmux: &tmux_router::Tmux,
        id: &str,
        native_worker: &str,
        report: &str,
    ) -> Result<()> {
        self.require_caller(tmux)?;
        let _lock = self.lock()?;
        let dir = self.validate_id(id)?;
        let binding: Binding = serde_json::from_slice(&fs::read(dir.join("binding.json"))?)?;
        anyhow::ensure!(
            binding.native_worker == native_worker,
            "queue hub: worker id differs from the native receipt"
        );
        anyhow::ensure!(
            !report.trim().is_empty(),
            "queue hub: missing native handback"
        );
        atomic_write(&dir.join("report.md"), report.as_bytes(), false)
    }

    fn show_dock(&self, tmux: &tmux_router::Tmux, dock: &Dock) -> Result<()> {
        harness_dock::set_visible(tmux, dock, true)?;
        let Some(owner) = std::env::var("TMUX_PANE")
            .ok()
            .filter(|pane| *pane != dock.pane)
        else {
            return Ok(());
        };
        let window = agent_doc_tmux_io::target_window_id(tmux, &owner)
            .context("queue hub: could not find the coordinator's window")?;
        let mut columns = BTreeMap::new();
        for line in tmux_command(
            tmux,
            &["list-panes", "-t", &window, "-F", "#{pane_id}|#{pane_left}"],
        )?
        .lines()
        {
            if let Some((pane, left)) = line.split_once('|')
                && pane != dock.pane
            {
                *columns.entry(left.to_string()).or_insert(0) += 1;
            }
        }
        let dock = self.dock(tmux).context("queue hub: dock disappeared")?;
        harness_dock::reconcile(
            tmux,
            &dock,
            &owner,
            &window,
            &columns.into_values().collect::<Vec<_>>(),
        )
    }

    pub fn set_visible(&self, tmux: &tmux_router::Tmux, visible: bool) -> Result<()> {
        let _lock = self.lock()?;
        let dock = self
            .dock(tmux)
            .context("queue hub: no registered Codex pane")?;
        let marker = self.root.join("operator-hidden");
        if visible {
            if marker.exists() {
                fs::remove_file(marker)?;
            }
            self.show_dock(tmux, &dock)
        } else {
            atomic_write(&marker, b"hidden by operator\n", true)?;
            harness_dock::set_visible(tmux, &dock, false)
        }
    }
}

impl Attempt {
    pub fn report_path(&self) -> PathBuf {
        self.dir.join("report.md")
    }

    pub fn await_report(
        &self,
        tmux: &tmux_router::Tmux,
        journal: &agent_doc_queue_io::launch_journal_io::JournalWriter,
    ) -> Result<String> {
        use notify::Watcher;
        let (tx, rx) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(tx)?;
        watcher.watch(&self.dir, notify::RecursiveMode::NonRecursive)?;
        let lease = File::options()
            .write(true)
            .open(self.dir.join("launcher.lease"))?;
        let mut last_lease_refresh = Instant::now();
        journal.record(
            agent_doc_queue::launch_journal::JournalKind::Step,
            &format!(
                "tmux hub {} {} native worker {}",
                self.hub.session, self.pane, self.native_worker
            ),
            None,
        );
        loop {
            match fs::read_to_string(self.dir.join("report.md")) {
                Ok(report) => return Ok(report),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
            anyhow::ensure!(
                !tmux.pane_dead(&self.pane),
                "queue hub: Codex pane exited without a handback for {}",
                self.native_worker
            );
            if last_lease_refresh.elapsed() >= REPORT_TICK {
                lease.set_modified(std::time::SystemTime::now())?;
                last_lease_refresh = Instant::now();
            }
            match rx.recv_timeout(REPORT_TICK) {
                Ok(Ok(_)) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(Err(err)) => return Err(err.into()),
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// Closing a row never kills the reusable coordinator. Collapse its
    /// shared view only if no concurrent attempt remains active or kept open.
    pub fn finish(&self, tmux: &tmux_router::Tmux, keep: bool) -> Result<()> {
        let _lock = self.hub.lock()?;
        atomic_write(
            &self.dir.join("done"),
            if keep { b"kept" } else { b"done" },
            false,
        )?;
        let active = self.hub.request_dirs()?.into_iter().any(|dir| {
            if dir.join("failed").exists() {
                return false;
            }
            fs::read_to_string(dir.join("done")).map_or(true, |status| status == "kept")
        });
        if !active && let Some(dock) = self.hub.dock(tmux) {
            harness_dock::set_visible(tmux, &dock, false)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Sandbox, sandbox_from_document};

    #[test]
    fn only_the_effective_explicit_document_sandbox_can_authorize_full_access() {
        use agent_doc_frontmatter::frontmatter::parse;
        for (frontmatter, expected) in [
            ("", Some(Sandbox::WorkspaceWrite)),
            (
                "codex_args: -s danger-full-access",
                Some(Sandbox::FullAccess),
            ),
            (
                "agent_args: --sandbox=read-only\ncodex_args: -s danger-full-access",
                Some(Sandbox::ReadOnly),
            ),
            ("codex_args: --sandbox=unknown", None),
            (
                "codex_args: -s danger-full-access --sandbox workspace-write",
                Some(Sandbox::WorkspaceWrite),
            ),
            (
                "codex_args: --dangerously-bypass-approvals-and-sandbox",
                Some(Sandbox::WorkspaceWrite),
            ),
        ] {
            let (document, _) = parse(&format!("---\n{frontmatter}\n---\n")).unwrap();
            assert_eq!(sandbox_from_document(&document), expected, "{frontmatter}");
        }
    }
}
