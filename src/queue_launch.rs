//! `agent-doc queue launch`: run an `agent=` row's or stage's worker on
//! another vendor's harness, in that harness's own agent
//! (`#stageagentharness`, `#agentownagent`).
//!
//! By default the worker is an interactive TUI in its own detached tmux
//! session (`crate::queue_launch_tmux`); `--headless` uses the worker
//! harness's noninteractive backend. Either way each attempt keeps a bounded
//! progress journal that `agent-doc queue watch` streams.
//!
//! A Claude Code coordinator cannot spawn a Codex worker with its native
//! `Agent` tool, and a Codex coordinator cannot spawn a Claude worker with
//! `spawn_agent`. This command is that launch path. After the coordinator's
//! `queue claim` succeeded it:
//!
//! 1. resolves the dispatch authorization and refuses a refused harness, a
//!    stale generation, or an owner that does not hold the claim;
//! 2. reserves the one outward spawn (`queue brief --reserve-spawn`);
//! 3. binds the worker with `queue start` (the worker id names this launcher
//!    process, which supervises the headless child for its whole life);
//! 4. runs the harness's headless program (`codex exec`, `claude -p`) with
//!    agent-doc's existing headless arguments and the verbatim preamble plus
//!    the headless addendum on stdin, refreshing the claim's heartbeat while
//!    it runs;
//! 5. feeds the child's final message to `queue report-complete` for that
//!    exact generation, or records `queue freeze` when it ended without one.
//!
//! The lifecycle steps re-run this same binary's `queue` subcommands, so the
//! launch reuses their projection, refill and closeout paths exactly.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use agent_doc_queue::launch_journal::{JournalKind, LaunchExitClass, LaunchHeader};
use agent_doc_queue::stage_launch;
use agent_doc_queue::worker_quota::quota_harness_key;
use agent_doc_queue_io::launch_journal_io::JournalWriter;

/// Parsed `queue launch` arguments.
#[derive(Debug, Clone)]
pub struct LaunchArgs {
    pub file: PathBuf,
    pub item: String,
    pub owner: String,
    pub generation: u64,
    pub cwd: Option<PathBuf>,
    pub add_dirs: Vec<PathBuf>,
    pub context: Option<String>,
    pub detach: bool,
    pub log: Option<PathBuf>,
    pub ttl_secs: u64,
    /// Run the worker headless instead of an interactive TUI in its own
    /// tmux session.
    pub headless: bool,
    pub keep_open: bool,
    pub isolated: bool,
    /// Interactive: an idle composer with no report for this long stops it.
    pub idle_owed_secs: u64,
    /// Interactive: how long the new TUI may take to show its composer.
    pub ready_timeout_secs: u64,
}

pub fn run(mut args: LaunchArgs) -> Result<()> {
    // The tmux launcher stages the worker's environment in an owner-only
    // Unix file. Headless workers inherit it without writing it to disk.
    args.headless |= cfg!(not(unix));
    let file = std::fs::canonicalize(&args.file)
        .with_context(|| format!("queue launch: cannot resolve {}", args.file.display()))?;
    if args.detach {
        return detach(&file, &args);
    }
    let authorization =
        agent_doc_queue_io::subagent_dispatch::subagent_authorization_for_item(&file, &args.item)?;
    if let Some(refusal) = &authorization.agent_refusal {
        bail!("queue launch refused: {:?}: {refusal}", authorization.item);
    }
    let ledger = agent_doc_queue_io::queue_claim::load_ledger(&file)?;
    let claim = ledger
        .resolve_selector(&authorization.item)?
        .filter(|claim| claim.generation == args.generation)
        .cloned()
        .with_context(|| {
            format!(
                "queue launch needs the current claimed generation: no claim on {:?} at generation {}. Run its `queue claim` first and pass the printed generation",
                authorization.item, args.generation
            )
        })?;
    anyhow::ensure!(
        claim.owner == args.owner,
        "queue launch: generation {} of {:?} is claimed by {}, not {}",
        claim.generation,
        claim.item_text,
        claim.owner,
        args.owner
    );
    let agent = launch_harness(
        authorization.agent.as_deref(),
        claim
            .dispatch_policy
            .as_ref()
            .and_then(|policy| policy.harness.as_deref()),
    )?;
    anyhow::ensure!(
        args.add_dirs.is_empty() || stage_launch::supports_add_dirs(agent),
        "queue launch: {agent} does not accept --add-dir; use --cwd for the workspace and configure permission for external directories in {agent}"
    );
    let handle = agent_doc_queue::queue_claim::claim_item_handle(&claim.item_text);
    let session = stage_launch::launch_session_name(&handle, args.generation);
    let tmux = agent_doc_tmux_io::configured_tmux();
    // `#agentownagent`: never touch a session this launch did not create.
    if !args.headless && crate::queue_launch_tmux::session_exists_exact(&tmux, &session) {
        bail!(
            "queue launch refused: a tmux session named `{session}` already exists; this launch never reuses or touches an existing session. Remove it by its exact name (`tmux kill-session -t ={session}`) if it is a stale launch, then launch again"
        );
    }
    let content =
        agent_doc_document_realtime_io::peek_current_document_content(&file, "queue_launch")
            .with_context(|| {
                format!(
                    "queue launch: cannot read the current authority for {}",
                    file.display()
                )
            })?;
    anyhow::ensure!(
        agent_doc_queue_io::queue_claim::reserve_native_spawn(&file, &claim)?,
        "queue launch: the spawn for generation {} was already reserved; bind its exact worker with queue start or record a confirmed no-launch receipt with queue release --requeue --spawn-failed",
        args.generation
    );

    let keep_open = args.keep_open
        || agent_doc_queue::hand_off::dispatch_settings_for_item(&content, &claim.item_text)
            .and_then(|(settings, _)| settings.keep)
            .map_or_else(
                || agent_doc_config::load().unwrap_or_default().hub_keep_panes,
                |keep| keep == "1",
            );
    let item = args.item.clone();
    let generation = args.generation.to_string();
    let file_arg = file.display().to_string();
    std::fs::create_dir_all(launch_dir(&file))
        .context("queue launch: cannot create report directory")?;
    let hub_sandbox = (agent == "codex" && !args.headless)
        .then(|| crate::queue_hub::available(&content, &file, &args))
        .flatten();
    let hub_attempt = if let Some(sandbox) = hub_sandbox {
        let hub = crate::queue_hub::Hub::for_launch(&file, sandbox);
        match hub.prepare(&tmux) {
            Ok(()) => Some(hub.submit(
                &tmux,
                &args,
                &claim.item_text,
                stage_launch::native_hub_prompt(
                    &authorization.subagent_prompt_preamble,
                    args.context.as_deref(),
                ),
                authorization.model.as_deref(),
                authorization.effort.as_deref(),
            )?),
            Err(err) => {
                eprintln!("[queue] hub unavailable before dispatch: {err:#}; using a per-row pane");
                None
            }
        }
    } else {
        None
    };
    let worker_id = if let Some(attempt) = &hub_attempt {
        stage_launch::hub_worker_id(std::process::id(), &attempt.native_worker)
    } else {
        stage_launch::launch_worker_id(agent, std::process::id())
    };
    let report_path = hub_attempt.as_ref().map_or_else(
        || report_path(&file, &handle, args.generation),
        crate::queue_hub::Attempt::report_path,
    );
    // A report file from an earlier run of this generation is not this
    // worker's hand-back.
    if hub_attempt.is_none() && report_path.exists() {
        std::fs::remove_file(&report_path)
            .with_context(|| format!("queue launch: cannot clear {}", report_path.display()))?;
    }
    lifecycle(&[
        "queue",
        "start",
        &file_arg,
        "--item",
        &item,
        "--owner",
        &args.owner,
        "--generation",
        &generation,
        "--worker-id",
        &worker_id,
        "--ttl-secs",
        &args.ttl_secs.to_string(),
    ])
    .with_context(|| {
        if let Some(attempt) = &hub_attempt {
            format!("queue launch: queue start refused native worker {}; reconcile its retained binding", attempt.native_worker)
        } else {
            "queue launch: binding the worker with queue start failed; nothing was launched".to_owned()
        }
    })?;
    let journal = JournalWriter::create(
        &file,
        LaunchHeader {
            file: file_arg.clone(),
            item: claim.item_text.clone(),
            handle: handle.clone(),
            owner: args.owner.clone(),
            generation: args.generation,
            harness: agent.to_string(),
            worker_id: worker_id.clone(),
            pid: std::process::id(),
        },
        &if hub_attempt.is_some() {
            format!("`{agent}` hub native worker {worker_id} started")
        } else if args.headless {
            format!(
                "headless `{}` worker {worker_id} started",
                stage_launch::headless_program_label(agent)
            )
        } else {
            format!("`{agent}` worker {worker_id} starting in tmux session {session}")
        },
    )?;
    eprintln!(
        "[queue] launch: starting `{agent}` worker {worker_id} for {:?} generation {} (#agentownagent); journal {}; watch it with `{}`",
        claim.item_text,
        args.generation,
        journal.path().display(),
        agent_doc_queue_io::launch_journal_io::watch_command(&file_arg, &handle),
    );

    let heartbeat = Heartbeat::start(
        file_arg.clone(),
        item.clone(),
        args.owner.clone(),
        args.generation,
        args.ttl_secs,
        journal.clone(),
    );
    let outcome = if let Some(attempt) = &hub_attempt {
        attempt.await_report(&tmux, &journal)
    } else if args.headless {
        let prompt = stage_launch::headless_prompt(
            &authorization.subagent_prompt_preamble,
            agent,
            args.context.as_deref(),
        );
        run_headless(
            &file,
            &content,
            agent,
            &prompt,
            authorization.model.as_deref(),
            authorization.effort.as_deref(),
            args.cwd.as_deref(),
            &args.add_dirs,
            &journal,
        )
        .and_then(|report| {
            std::fs::write(&report_path, &report)
                .with_context(|| format!("queue launch: cannot write {}", report_path.display()))?;
            Ok(report)
        })
    } else {
        let prompt = stage_launch::interactive_prompt(
            &authorization.subagent_prompt_preamble,
            agent,
            args.context.as_deref(),
            &session,
            &report_path.display().to_string(),
        );
        crate::queue_launch_tmux::run(crate::queue_launch_tmux::TmuxWorker {
            tmux: &tmux,
            content: &content,
            agent,
            session: &session,
            prompt: &prompt,
            model: authorization.model.as_deref(),
            effort: authorization.effort.as_deref(),
            cwd: args.cwd.as_deref(),
            add_dirs: &args.add_dirs,
            report_path: &report_path,
            idle_owed_secs: args.idle_owed_secs,
            ready_timeout_secs: args.ready_timeout_secs,
            journal: &journal,
        })
    };
    heartbeat.stop();

    let close_session = |why: &str| {
        if let Some(attempt) = &hub_attempt {
            if let Err(err) = attempt.finish(&tmux, keep_open) {
                eprintln!("[queue] launch: cannot close the hub's result view: {err:#}");
            }
            return;
        }
        if args.headless || keep_open {
            return;
        }
        match crate::queue_launch_tmux::kill_session_exact(&tmux, &session) {
            Ok(()) => journal.record(
                JournalKind::Step,
                &format!("tmux session {session} removed ({why})"),
                None,
            ),
            Err(err) => eprintln!(
                "[queue] launch: could not remove tmux session {session}: {err:#}; remove it by its exact name with `tmux kill-session -t ={session}`"
            ),
        }
    };
    match outcome {
        Ok(report) if !report.trim().is_empty() => {
            println!("{report}");
            if let Err(err) = crate::queue_launch_archive::prune(&file) {
                eprintln!("[queue] launch: cannot prune archived result views: {err:#}");
            }
            let archive = crate::queue_launch_archive::save(
                &file,
                &claim.item_text,
                args.generation,
                &report,
            )
            .and_then(|path| {
                if !args.headless && hub_attempt.is_none() {
                    let capture = crate::queue_launch_tmux::capture_final_screen(&tmux, &session)?;
                    crate::queue_launch_archive::save_screen(
                        &file,
                        &claim.item_text,
                        args.generation,
                        &capture,
                    )?;
                }
                Ok(path)
            });
            if let Err(err) = &archive {
                eprintln!(
                    "[queue] launch: cannot archive the result view: {err:#}; keeping the pane"
                );
            }
            let report_file = report_path.display().to_string();
            let reported = stage_launch::result_class_args(&report).and_then(|class| {
                let mut command = vec![
                    "queue",
                    "report-complete",
                    &file_arg,
                    "--item",
                    &item,
                    "--generation",
                    &generation,
                    "--response-file",
                    &report_file,
                ];
                command.extend(class.iter().map(String::as_str));
                lifecycle(&command).map_err(|err| format!("{err:#}"))
            });
            match reported {
                Ok(()) => {
                    eprintln!(
                        "[queue] launch: reported {worker_id}'s result for {:?} generation {} through queue report-complete (report kept in {})",
                        claim.item_text, args.generation, report_file,
                    );
                    journal.record(
                        JournalKind::Exit,
                        "report fed to queue report-complete",
                        Some(LaunchExitClass::Reported),
                    );
                    if archive.is_ok() {
                        close_session("reported");
                    }
                }
                Err(why) => {
                    // The worker finished: keep its hand-back owed to the
                    // coordinator (`#finishedheadrefill`) instead of retrying it.
                    lifecycle(&[
                        "queue",
                        "freeze",
                        &file_arg,
                        "--item",
                        &item,
                        "--generation",
                        &generation,
                        "--reason",
                        &agent_doc_queue::queue_claim::subagent_end_freeze_reason(Some(&report)),
                    ])
                    .context("queue launch: recording the finished worker's owed report failed")?;
                    journal.record(
                        JournalKind::Exit,
                        &format!("report owed to the coordinator: {why}"),
                        Some(LaunchExitClass::ReportOwed),
                    );
                    if archive.is_ok() {
                        close_session("report owed");
                    }
                    eprintln!(
                        "[queue] launch: {worker_id} finished, but its report could not be reported automatically: {why}. The report is owed to the coordinator: read {report_file} and run `agent-doc queue report-complete {file_arg:?} --item {item:?} --generation {generation} --response-file {report_file:?}` with `--prose-only` or the repository provenance flags (#stageagentharness)",
                    );
                }
            }
            Ok(())
        }
        outcome => {
            let detail = match outcome {
                Ok(_) => "empty final message".to_string(),
                Err(err) => format!("{err:#}"),
            };
            let reason = if hub_attempt.is_some() {
                format!("Codex hub worker {worker_id} stopped without a report: {detail}")
            } else if args.headless {
                stage_launch::no_result_freeze_reason(agent, &detail)
            } else {
                format!(
                    "`{agent}` worker in tmux session {session} stopped without a report (#agentownagent): {detail}. The session is kept for inspection: `tmux attach -t ={session}`; remove it with `tmux kill-session -t ={session}`"
                )
            };
            lifecycle(&[
                "queue",
                "freeze",
                &file_arg,
                "--item",
                &item,
                "--generation",
                &generation,
                "--reason",
                &reason,
            ])
            .context("queue launch: recording the stopped worker with queue freeze failed")?;
            journal.record(JournalKind::Exit, &detail, Some(LaunchExitClass::Stopped));
            bail!("{reason}");
        }
    }
}

/// The harness this launch runs: the claim's recorded worker harness, which
/// must agree with the dispatch authorization's `agent` when both are known.
fn launch_harness(agent: Option<&str>, claimed: Option<&str>) -> Result<&'static str> {
    let named = match (agent, claimed) {
        (Some(agent), Some(claimed))
            if agent_doc_queue::worker_quota::quota_harness_key(agent)
                != agent_doc_queue::worker_quota::quota_harness_key(claimed) =>
        {
            bail!(
                "queue launch refused: the stage runs on `agent={agent}`, but the claim records harness `{claimed}`; release and claim it again (#stageagentharness)"
            )
        }
        (Some(agent), _) => agent,
        (None, Some(claimed)) => claimed,
        (None, None) => bail!(
            "queue launch refused: this dispatch names no harness (`agent=` or `queue claim --harness`); spawn it natively (#stageagentharness)"
        ),
    };
    agent_doc_queue::stage_harness::resolve_stage_agent(named)
        .map_err(|refusal| anyhow::anyhow!("queue launch refused: {refusal}"))
}

/// Run the headless child and return its final message.
#[allow(clippy::too_many_arguments)]
fn run_headless(
    file: &Path,
    content: &str,
    agent: &str,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    cwd: Option<&Path>,
    add_dirs: &[PathBuf],
    journal: &JournalWriter,
) -> Result<String> {
    let (frontmatter, _) = agent_doc_frontmatter::frontmatter::parse(content)?;
    let config = agent_doc_config::load().unwrap_or_default();
    let mut agent_config =
        config
            .agents
            .get(agent)
            .cloned()
            .unwrap_or_else(|| agent_doc_config::AgentConfig {
                command: agent.to_string(),
                args: match agent {
                    "codex" => agent_doc_turn_executor::codex_launch::default_base_args(),
                    "claude" => agent_doc_turn_executor::claude_launch::default_base_args(),
                    "opencode" => agent_doc_turn_executor::opencode_launch::default_base_args(),
                    _ => Vec::new(),
                },
                result_path: None,
                session_path: None,
            });
    agent_config
        .args
        .extend(stage_launch::effort_args(agent, effort));
    if stage_launch::supports_add_dirs(agent) {
        for dir in add_dirs {
            agent_config.args.push("--add-dir".to_string());
            agent_config.args.push(dir.display().to_string());
        }
    }
    let mut env = if frontmatter.env.is_empty() {
        Vec::new()
    } else {
        agent_doc_config::env::expand_values(&frontmatter.env).unwrap_or_default()
    };
    env.extend(
        stage_launch::CHILD_ENV_REMOVALS
            .iter()
            .map(|key| (key.to_string(), None)),
    );
    if let Some(cwd) = cwd {
        std::env::set_current_dir(cwd)
            .with_context(|| format!("queue launch: cannot enter --cwd {}", cwd.display()))?;
    }
    // `#agentownagent`: structured output, each event journaled as it arrives.
    let backend = agent_doc_agent_io::agent::resolve_observed_for_file(
        agent,
        Some(&agent_config),
        env,
        file,
        &frontmatter,
    )?;
    let mut on_event = |line: &str| {
        for (kind, text) in agent_doc_queue::launch_journal::summarize_event(agent, line) {
            journal.record(kind, &text, None);
        }
    };
    Ok(backend.send_observed(prompt, model, &mut on_event)?.text)
}

/// Where the worker's report is kept for audit and handed to
/// `queue report-complete --response-file`.
pub(crate) fn report_path(file: &Path, item: &str, generation: u64) -> PathBuf {
    launch_dir(file).join(format!("{}-g{generation}.report.md", slug(item)))
}

fn launch_dir(file: &Path) -> PathBuf {
    agent_doc_queue_io::launch_journal_io::launch_dir(file)
}

fn slug(item: &str) -> String {
    agent_doc_queue::launch_journal::attempt_slug(item)
}

/// Run one `agent-doc queue ...` lifecycle step with this same binary.
fn lifecycle(args: &[&str]) -> Result<()> {
    use std::io::Write;
    let exe = std::env::current_exe().context("queue launch: cannot locate agent-doc")?;
    let deadline = std::time::Instant::now() + Duration::from_secs(7);
    let mut delay = Duration::from_millis(40);
    loop {
        let output = Command::new(&exe)
            .args(args)
            .output()
            .with_context(|| format!("queue launch: cannot run agent-doc {}", args.join(" ")))?;
        // This specific refusal occurs before the mutation applies. Leave
        // every captured, ambiguous or terminal result to its normal owner.
        let deferred = String::from_utf8_lossy(&output.stderr)
            .contains("queue mutation deferred: another owner is applying maintenance");
        if !output.status.success() && deferred && std::time::Instant::now() < deadline {
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_millis(500));
            continue;
        }
        std::io::stdout().write_all(&output.stdout)?;
        std::io::stderr().write_all(&output.stderr)?;
        anyhow::ensure!(
            output.status.success(),
            "agent-doc {} {} exited with {}",
            args.first().unwrap_or(&""),
            args.get(1).unwrap_or(&""),
            output.status
        );
        return Ok(());
    }
}

/// Keeps a bound worker's heartbeat fresh while its child runs: the launcher
/// observes the child directly, so it is the evidence the coordinator would
/// otherwise supply with `queue claim --refresh`.
struct Heartbeat {
    stop: mpsc::Sender<()>,
    handle: std::thread::JoinHandle<()>,
}

impl Heartbeat {
    fn start(
        file: String,
        item: String,
        owner: String,
        generation: u64,
        ttl_secs: u64,
        journal: JournalWriter,
    ) -> Self {
        let (stop, stopped) = mpsc::channel::<()>();
        let interval = Duration::from_secs((ttl_secs / 4).max(60));
        let handle = std::thread::spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(interval) {
                let generation = generation.to_string();
                let ttl = ttl_secs.to_string();
                if let Err(err) = lifecycle(&[
                    "queue",
                    "claim",
                    &file,
                    "--item",
                    &item,
                    "--owner",
                    &owner,
                    "--refresh",
                    "--generation",
                    &generation,
                    "--ttl-secs",
                    &ttl,
                ]) {
                    eprintln!("[queue] launch: heartbeat refresh failed: {err:#}");
                } else {
                    journal.record(JournalKind::Heartbeat, "claim heartbeat renewed", None);
                }
            }
        });
        Self { stop, handle }
    }

    fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.handle.join();
    }
}

/// `--detach`: re-run this launch in its own session, logging to a file, and
/// return at once. For a coordinator harness without a background command
/// facility; the report still arrives through `queue report-complete`.
fn detach(file: &Path, args: &LaunchArgs) -> Result<()> {
    let log = match &args.log {
        Some(log) => log.clone(),
        None => {
            let dir = launch_dir(file);
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("queue launch: cannot create {}", dir.display()))?;
            dir.join(format!(
                "{}-g{}.launch.log",
                slug(&args.item),
                args.generation
            ))
        }
    };
    let out = std::fs::File::create(&log)
        .with_context(|| format!("queue launch: cannot create {}", log.display()))?;
    let err = out.try_clone()?;
    let exe = std::env::current_exe().context("queue launch: cannot locate agent-doc")?;
    let mut command = Command::new(exe);
    command
        .args(["queue", "launch"])
        .arg(file)
        .args(["--item", &args.item, "--owner", &args.owner])
        .args(["--generation", &args.generation.to_string()])
        .args(["--ttl-secs", &args.ttl_secs.to_string()]);
    if let Some(cwd) = &args.cwd {
        command.arg("--cwd").arg(cwd);
    }
    for dir in &args.add_dirs {
        command.arg("--add-dir").arg(dir);
    }
    if let Some(context) = &args.context {
        command.arg("--context").arg(context);
    }
    if args.headless {
        command.arg("--headless");
    }
    if args.keep_open {
        command.arg("--keep-open");
    }
    if args.isolated {
        command.arg("--isolated");
    }
    command
        .args(["--idle-owed-secs", &args.idle_owed_secs.to_string()])
        .args(["--ready-timeout-secs", &args.ready_timeout_secs.to_string()]);
    command
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid` is async-signal-safe and touches no parent state.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = command.spawn().context("queue launch: cannot detach")?;
    println!(
        "[queue] launch detached: pid {} for {:?} generation {}; log {} (#stageagentharness)",
        child.id(),
        args.item,
        args.generation,
        log.display()
    );
    Ok(())
}

/// Parsed `queue watch` arguments.
#[derive(Debug, Clone)]
pub struct WatchArgs {
    pub file: PathBuf,
    pub item: Option<String>,
    pub all: bool,
    pub lane: Option<String>,
    pub interval_ms: u64,
    pub wait_start_secs: u64,
}

/// `agent-doc queue watch` (`#agentownagent`): follow launched workers'
/// journals, print one short line per step / message / exit, and return the
/// process exit status once every watched attempt is terminal: 0 when every
/// one reported, 1 otherwise. A launcher pid that is gone with no `exit`
/// record is terminal `stopped`, never alive.
pub fn watch(args: WatchArgs) -> Result<i32> {
    use std::io::Write;
    let file = std::fs::canonicalize(&args.file)
        .with_context(|| format!("queue watch: cannot resolve {}", args.file.display()))?;
    let interval = Duration::from_millis(args.interval_ms.max(100));
    let started = std::time::Instant::now();
    // Journal path -> (last printed seq, terminal class).
    let mut watched: Vec<(
        PathBuf,
        Option<u64>,
        Option<agent_doc_queue::launch_journal::LaunchExitClass>,
    )> = Vec::new();
    let item_journal = |item: &str| {
        agent_doc_queue_io::launch_journal_io::journal_for_item(&file, item).or_else(|| {
            let ledger = agent_doc_queue_io::queue_claim::load_ledger(&file).ok()?;
            let claim = ledger.resolve_selector(item).ok().flatten()?.clone();
            agent_doc_queue_io::launch_journal_io::journal_for_item(&file, &claim.item_text)
        })
    };
    let lane = args.lane.as_deref().map(quota_harness_key);
    let unfinished = || {
        agent_doc_queue_io::launch_journal_io::journals_for_document(&file)
            .into_iter()
            .filter(|(_, journal)| {
                journal.exit().is_none()
                    && lane.as_ref().is_none_or(|lane| {
                        journal
                            .header()
                            .is_some_and(|header| quota_harness_key(&header.harness) == *lane)
                    })
            })
            .map(|(path, _)| path)
    };
    if args.all {
        watched.extend(unfinished().map(|path| (path, None, None)));
        if watched.is_empty() {
            println!("[queue watch] no unfinished launch for {}", file.display());
            return Ok(0);
        }
    } else if lane.is_none() {
        let item = args
            .item
            .as_deref()
            .context("queue watch needs --item <ID_OR_TEXT> or --all")?;
        loop {
            if let Some((path, _)) = item_journal(item) {
                watched.push((path, None, None));
                break;
            }
            if started.elapsed() >= Duration::from_secs(args.wait_start_secs) {
                println!(
                    "[queue watch] no launch journal for {item:?} appeared within {}s",
                    args.wait_start_secs
                );
                return Ok(1);
            }
            std::thread::sleep(interval);
        }
    }
    let mut stdout = std::io::stdout();
    loop {
        if let Some(lane) = &lane {
            for path in unfinished() {
                if !watched.iter().any(|(known, _, _)| *known == path) {
                    watched.push((path, None, None));
                }
            }
            if watched.is_empty() {
                if started.elapsed() >= Duration::from_secs(args.wait_start_secs) {
                    println!("[queue watch] no unfinished launch for lane {lane}");
                    return Ok(0);
                }
                std::thread::sleep(interval);
                continue;
            }
        }
        for (path, last_seen, terminal) in watched.iter_mut() {
            if terminal.is_some() {
                continue;
            }
            let journal = match agent_doc_queue_io::launch_journal_io::read_journal(path) {
                Ok(journal) => journal,
                Err(err) => {
                    eprintln!("[queue watch] {err:#}");
                    continue;
                }
            };
            let Some(header) = journal.header().cloned() else {
                continue;
            };
            for record in journal.progress_after(*last_seen) {
                writeln!(
                    stdout,
                    "{}",
                    agent_doc_queue::launch_journal::watch_line(&header, record)
                )?;
            }
            stdout.flush()?;
            *last_seen = journal.last_seq().or(*last_seen);
            if let Some(exit) = journal.exit() {
                *terminal = Some(
                    exit.class
                        .unwrap_or(agent_doc_queue::launch_journal::LaunchExitClass::Stopped),
                );
                continue;
            }
            if !agent_doc_queue_io::launch_journal_io::pid_alive(header.pid) {
                // The launcher may have written its exit just before ending.
                let reread = agent_doc_queue_io::launch_journal_io::read_journal(path).ok();
                if let Some(exit) = reread.as_ref().and_then(|journal| journal.exit()) {
                    writeln!(
                        stdout,
                        "{}",
                        agent_doc_queue::launch_journal::watch_line(&header, exit)
                    )?;
                    *terminal = Some(
                        exit.class
                            .unwrap_or(agent_doc_queue::launch_journal::LaunchExitClass::Stopped),
                    );
                } else if let Some(native) = stage_launch::hub_native_worker(&header.worker_id) {
                    let report =
                        agent_doc_queue_io::launch_journal_io::hub_report_path(&file, &header);
                    if report.is_file() {
                        writeln!(
                            stdout,
                            "{} {}: report owed: the launcher exited; native worker {native} left its handback in {}",
                            header.harness,
                            header.handle,
                            report.display(),
                        )?;
                        *terminal =
                            Some(agent_doc_queue::launch_journal::LaunchExitClass::ReportOwed);
                    } else {
                        writeln!(
                            stdout,
                            "{} {}: monitor exited; check native worker {native} in its Codex hub before any retry",
                            header.harness, header.handle,
                        )?;
                        *terminal = Some(agent_doc_queue::launch_journal::LaunchExitClass::Stopped);
                    }
                } else {
                    writeln!(
                        stdout,
                        "{} {}: exit stopped: launcher pid {} exited without a result",
                        header.harness,
                        agent_doc_queue::launch_journal::one_line(&header.handle),
                        header.pid
                    )?;
                    *terminal = Some(agent_doc_queue::launch_journal::LaunchExitClass::Stopped);
                }
                stdout.flush()?;
            }
        }
        if watched.iter().all(|(_, _, terminal)| terminal.is_some()) {
            let all_reported = watched.iter().all(|(_, _, terminal)| {
                *terminal == Some(agent_doc_queue::launch_journal::LaunchExitClass::Reported)
            });
            return Ok(if all_reported { 0 } else { 1 });
        }
        std::thread::sleep(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_launch_harness_is_the_stage_harness_and_never_another() {
        assert_eq!(
            launch_harness(Some("codex"), Some("codex")).unwrap(),
            "codex"
        );
        assert_eq!(launch_harness(Some("claude"), None).unwrap(), "claude");
        assert_eq!(launch_harness(None, Some("claude-code")).unwrap(), "claude");
        let err = launch_harness(Some("codex"), Some("claude"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("claim records harness `claude`"), "{err}");
        let err = launch_harness(None, None).unwrap_err().to_string();
        assert!(err.contains("names no harness"), "{err}");
        assert_eq!(launch_harness(None, Some("grok")).unwrap(), "grok");
        assert_eq!(launch_harness(Some("opencode"), None).unwrap(), "opencode");
        let err = launch_harness(None, Some("junie")).unwrap_err().to_string();
        assert!(err.contains("names no harness"), "{err}");
    }

    #[test]
    fn report_files_are_named_by_item_and_generation() {
        assert_eq!(slug("do [#abc] fix it"), "do-abc-fix-it");
        assert_eq!(slug("!!!"), "item");
        assert!(slug(&"x".repeat(200)).len() <= 48);
    }
}
