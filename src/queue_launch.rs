//! `agent-doc queue launch`: run an `agent=` stage's worker on another
//! vendor's harness (`#stageagentharness`).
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

use agent_doc_queue::stage_launch;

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
}

pub fn run(args: LaunchArgs) -> Result<()> {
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
        agent_doc_queue_io::queue_claim::reserve_native_spawn(&file, &claim)?,
        "queue launch: the spawn for generation {} was already reserved; bind its exact worker with queue start or record a confirmed no-launch receipt with queue release --requeue --spawn-failed",
        args.generation
    );

    let content = std::fs::read_to_string(&file)
        .with_context(|| format!("queue launch: cannot read {}", file.display()))?;
    let prompt = stage_launch::headless_prompt(
        &authorization.subagent_prompt_preamble,
        agent,
        args.context.as_deref(),
    );
    let item = args.item.clone();
    let generation = args.generation.to_string();
    let worker_id = stage_launch::launch_worker_id(agent, std::process::id());
    let file_arg = file.display().to_string();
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
    .context("queue launch: binding the worker with queue start failed; nothing was launched")?;
    eprintln!(
        "[queue] launch: starting headless `{}` worker {worker_id} for {:?} generation {} (#stageagentharness)",
        stage_launch::headless_program_label(agent),
        claim.item_text,
        args.generation,
    );

    let heartbeat = Heartbeat::start(
        file_arg.clone(),
        item.clone(),
        args.owner.clone(),
        args.generation,
        args.ttl_secs,
    );
    let outcome = run_headless(
        &file,
        &content,
        agent,
        &prompt,
        authorization.model.as_deref(),
        authorization.effort.as_deref(),
        args.cwd.as_deref(),
        &args.add_dirs,
    );
    heartbeat.stop();

    match outcome {
        Ok(report) if !report.trim().is_empty() => {
            let report_path = report_path(&file, &item, args.generation)?;
            std::fs::write(&report_path, &report)
                .with_context(|| format!("queue launch: cannot write {}", report_path.display()))?;
            println!("{report}");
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
                Ok(()) => eprintln!(
                    "[queue] launch: reported {worker_id}'s result for {:?} generation {} through queue report-complete (report kept in {})",
                    claim.item_text, args.generation, report_file,
                ),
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
            let reason = stage_launch::no_result_freeze_reason(agent, &detail);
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
                    _ => agent_doc_turn_executor::claude_launch::default_base_args(),
                },
                result_path: None,
                session_path: None,
            });
    agent_config
        .args
        .extend(stage_launch::effort_args(agent, effort));
    for dir in add_dirs {
        agent_config.args.push("--add-dir".to_string());
        agent_config.args.push(dir.display().to_string());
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
    let backend = agent_doc_agent_io::agent::resolve_for_file(
        agent,
        Some(&agent_config),
        env,
        file,
        &frontmatter,
    )?;
    Ok(backend.send(prompt, None, false, model)?.text)
}

/// Where the worker's report is kept for audit and handed to
/// `queue report-complete --response-file`.
fn report_path(file: &Path, item: &str, generation: u64) -> Result<PathBuf> {
    let dir = launch_dir(file);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("queue launch: cannot create {}", dir.display()))?;
    Ok(dir.join(format!("{}-g{generation}.report.md", slug(item))))
}

fn launch_dir(file: &Path) -> PathBuf {
    agent_doc_project_root_io::project_root_or_file_parent(file)
        .unwrap_or_else(|_| file.parent().map(Path::to_path_buf).unwrap_or_default())
        .join(".agent-doc")
        .join("queue-launch")
}

fn slug(item: &str) -> String {
    let mut out = String::new();
    for ch in item.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "item".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Run one `agent-doc queue ...` lifecycle step with this same binary.
fn lifecycle(args: &[&str]) -> Result<()> {
    let exe = std::env::current_exe().context("queue launch: cannot locate agent-doc")?;
    let status = Command::new(&exe)
        .args(args)
        .status()
        .with_context(|| format!("queue launch: cannot run agent-doc {}", args.join(" ")))?;
    anyhow::ensure!(
        status.success(),
        "agent-doc {} {} exited with {status}",
        args.first().unwrap_or(&""),
        args.get(1).unwrap_or(&"")
    );
    Ok(())
}

/// Keeps a bound worker's heartbeat fresh while its child runs: the launcher
/// observes the child directly, so it is the evidence the coordinator would
/// otherwise supply with `queue claim --refresh`.
struct Heartbeat {
    stop: mpsc::Sender<()>,
    handle: std::thread::JoinHandle<()>,
}

impl Heartbeat {
    fn start(file: String, item: String, owner: String, generation: u64, ttl_secs: u64) -> Self {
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
        let err = launch_harness(None, Some("grok")).unwrap_err().to_string();
        assert!(err.contains("not supported for a stage yet"), "{err}");
    }

    #[test]
    fn report_files_are_named_by_item_and_generation() {
        assert_eq!(slug("do [#abc] fix it"), "do-abc-fix-it");
        assert_eq!(slug("!!!"), "item");
        assert!(slug(&"x".repeat(200)).len() <= 48);
    }
}
