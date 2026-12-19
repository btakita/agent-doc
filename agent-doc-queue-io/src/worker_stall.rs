//! Probe for the running-worker liveness watch (`#subagentstallwatch`).
//! Policy lives in `agent_doc_queue::worker_stall`.
//!
//! Everything here reads evidence agent-doc or the harness already wrote, with
//! no model call and no write:
//!
//! * Claude Code: `~/.claude/projects/<project>/<session>/subagents/agent-<id>.jsonl`
//!   (the `/tmp/claude-<uid>/.../tasks/<id>.output` link points at it), and
//!   its `agent-<id>.meta.json` siblings, whose `parentAgentId` names nested
//!   reviewer agents the worker is waiting on;
//! * Codex: `~/.codex/sessions/YYYY/MM/DD/rollout-*-<thread>.jsonl` for the
//!   most recent days;
//! * Grok Build: `~/.grok/sessions/<workspace>/<worker-id>/updates.jsonl`, the
//!   child session the spawn id names. Tool-call writes move that file.
//!   OpenCode still exposes no per-worker transcript, so the watch degrades
//!   to the claim's heartbeat and its owner's liveness;
//! * an in-process Grok spawn is not a child of the coordinator pid, so
//!   `process_busy` does not see it. A `running` `meta.json` is what keeps a
//!   replaced coordinator session from counting as worker death;
//! * live processes: build-slot holders (`agent-doc build-slot` records `pid N
//!   in <cwd>`) and, on Linux, descendants of the coordinator harness process
//!   whose working directory is inside the worker's worktree;
//! * the worker's worktree (from the queue lineage, else the paths its recent
//!   tool calls touched) and its commits that no remote-tracking ref has.
//!
//! The expensive half (processes, worktree, `git`) runs only for an attempt
//! the cheap half (transcript + claim) already finds silent past its threshold.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

use agent_doc_queue::queue_claim::{ClaimOwnerLiveness, QueueClaim};
use agent_doc_queue::worker_stall::{
    StallThresholds, StalledWorker, WorkerActivity, WorkerProgress, WorkerTranscript,
    WorkerWorktree, classify_worker, watch_applies,
};

/// Bytes of a transcript's tail the probe parses.
const TRANSCRIPT_TAIL_BYTES: u64 = 512 * 1024;
/// Most unpushed commits listed for one worktree.
const MAX_UNPUSHED_COMMITS: usize = 20;
/// Most recent Codex day directories searched for a rollout.
const CODEX_RECENT_DAYS: usize = 3;

/// The effective thresholds: environment over the global config's
/// `[subagent_stall]` over the defaults.
pub fn stall_thresholds() -> StallThresholds {
    let config = agent_doc_config::load().unwrap_or_default().subagent_stall;
    StallThresholds::resolve(config.idle_secs, config.tool_secs, |name| {
        std::env::var(name).ok()
    })
}

/// Where the probe looks. Production uses the real home and slot directory;
/// tests point it at a fixture.
#[derive(Debug, Clone)]
pub struct ProbeRoots {
    pub home: Option<PathBuf>,
    pub build_slot_dir: Option<PathBuf>,
    /// Scan `/proc` for harness children in the worker's worktree.
    pub scan_processes: bool,
    /// Thresholds that replace the configured ones (tests).
    pub thresholds: Option<StallThresholds>,
    /// Claude Code's per-user temp root (`/tmp/claude-<uid>`).
    pub claude_tmp: Option<PathBuf>,
}

impl ProbeRoots {
    pub fn host() -> Self {
        #[cfg(test)]
        if let Some(roots) = TEST_ROOTS.with(|roots| roots.borrow().clone()) {
            return roots;
        }
        Self {
            home: std::env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .map(PathBuf::from),
            build_slot_dir: Some(crate::build_slot::default_slot_dir()),
            scan_processes: cfg!(target_os = "linux"),
            thresholds: None,
            claude_tmp: claude_tmp_root(),
        }
    }
}

fn claude_tmp_root() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let root = std::env::temp_dir().join(format!("claude-{uid}"));
        root.is_dir().then_some(root)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(test)]
thread_local! {
    static TEST_ROOTS: std::cell::RefCell<Option<ProbeRoots>> = const { std::cell::RefCell::new(None) };
}

/// Point this thread's probes at `roots` until the guard drops.
#[cfg(test)]
pub(crate) fn with_test_roots(roots: ProbeRoots) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_ROOTS.with(|slot| slot.borrow_mut().take());
        }
    }
    TEST_ROOTS.with(|slot| *slot.borrow_mut() = Some(roots));
    Reset
}

/// Stalled or dead workers among `claims`, each with its next step.
/// `document` is the session document path the commands name.
pub fn stalled_workers(
    file: &Path,
    document: &str,
    claims: &[QueueClaim],
    now_secs: u64,
) -> Vec<StalledWorker> {
    let roots = ProbeRoots::host();
    let thresholds = roots.thresholds.unwrap_or_else(stall_thresholds);
    stalled_workers_with(file, document, claims, now_secs, thresholds, &roots)
}

/// [`stalled_workers`] with explicit thresholds and roots.
pub fn stalled_workers_with(
    file: &Path,
    document: &str,
    claims: &[QueueClaim],
    now_secs: u64,
    thresholds: StallThresholds,
    roots: &ProbeRoots,
) -> Vec<StalledWorker> {
    let watched = claims
        .iter()
        .filter(|claim| watch_applies(claim))
        .collect::<Vec<_>>();
    if watched.is_empty() {
        return Vec::new();
    }
    let mut lineage = None;
    let mut stalled = Vec::new();
    let grace = agent_doc_queue::worker_stall::OWNER_ENDED_GRACE_SECS
        .min(thresholds.idle_secs)
        .min(thresholds.tool_secs);
    for claim in watched {
        // Cheapest first: a recent heartbeat or transcript write is progress
        // before any transcript is parsed or the owner is probed. Mid-turn
        // steering reaches this on every tool call.
        let claimed_activity = agent_doc_queue::worker_stall::claim_activity_secs(claim)
            .unwrap_or(claim.claimed_at_secs);
        if now_secs.saturating_sub(claimed_activity) < grace {
            continue;
        }
        let transcript_path = locate_transcript(claim, roots);
        let transcript_mtime = transcript_path.as_deref().and_then(modified_secs);
        let last = transcript_mtime.unwrap_or(0).max(claimed_activity);
        if now_secs.saturating_sub(last) < grace {
            continue;
        }
        let owner_end = owner_end_reason(file, claim);
        // Without a transcript only an ended owner session is evidence.
        if owner_end.is_none()
            && (transcript_mtime.is_none()
                || now_secs.saturating_sub(last) < thresholds.idle_secs.min(thresholds.tool_secs))
        {
            continue;
        }
        let transcript = transcript_path.as_deref().and_then(read_transcript);
        let mut activity = WorkerActivity {
            transcript: transcript.as_ref().map(|t| t.summary.clone()),
            owner_ended: owner_end,
            ..WorkerActivity::default()
        };
        let Some(first) = classify_worker(claim, &activity, now_secs, thresholds) else {
            continue;
        };
        if !matches!(
            first.progress,
            WorkerProgress::Stalled | WorkerProgress::Dead
        ) {
            continue;
        }
        // The expensive half, only for an attempt already silent.
        let lineage =
            lineage.get_or_insert_with(|| crate::queue_lineage::load_read_only(file).ok());
        let worktree_path = lineage
            .as_ref()
            .and_then(|ledger| lineage_worktree(ledger, claim))
            .or_else(|| {
                transcript
                    .as_ref()
                    .and_then(|t| worktree_from_paths(&t.touched_paths, file))
            });
        activity.busy = transcript
            .as_ref()
            .and_then(|t| nested_agent_busy(&t.summary.path, claim, now_secs, thresholds))
            .or_else(|| {
                worktree_path
                    .as_deref()
                    .and_then(|wt| process_busy(wt, claim, roots))
            });
        activity.worktree = worktree_path.as_deref().map(inspect_worktree);
        let Some(liveness) = classify_worker(claim, &activity, now_secs, thresholds) else {
            continue;
        };
        let Some(entry) = StalledWorker::of(claim, &activity, &liveness, document) else {
            continue;
        };
        stalled.push(entry);
    }
    stalled
}

/// Why the coordinator session that spawned the worker ended, or `None`
/// while nothing shows it ended.
fn owner_end_reason(file: &Path, claim: &QueueClaim) -> Option<String> {
    match agent_doc_turn_status_io::claim_owner_liveness(file, claim) {
        ClaimOwnerLiveness::Ended(reason) => Some(format!("{reason:?}")),
        _ => None,
    }
}

fn worker_id(claim: &QueueClaim) -> Option<&str> {
    let id = claim.worker.as_ref()?.worker_id.as_str();
    let id = id.strip_prefix("agent-").unwrap_or(id);
    (!id.is_empty()
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
    .then_some(id)
}

/// The worker's transcript file, by its harness.
fn locate_transcript(claim: &QueueClaim, roots: &ProbeRoots) -> Option<PathBuf> {
    let home = roots.home.as_deref()?;
    let id = worker_id(claim)?;
    let owner = claim.owner_session.as_ref();
    let harness = owner.and_then(|owner| owner.harness.as_deref());
    if matches!(harness, Some("grok") | Some("grok-build")) {
        return grok_worker_transcript(home, id);
    }
    if matches!(harness, None | Some("claude")) {
        if let Some(session) = owner.and_then(|owner| owner.session_id.as_deref())
            && let Some(path) = claude_transcript(home, session, id)
        {
            return Some(path);
        }
        // The claim was adopted by a later coordinator session: the live
        // task link under `/tmp/claude-<uid>` still points at the transcript.
        if let Some(path) = claude_task_output_link(roots, id) {
            return Some(path);
        }
    }
    if matches!(harness, None | Some("codex")) {
        return codex_transcript(home, id);
    }
    None
}

/// The child session named by the spawn id. The newest copy wins when more
/// than one workspace has that id.
fn grok_worker_transcript(home: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty()
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return None;
    }
    let mut newest: Option<(u64, PathBuf)> = None;
    let workspaces = std::fs::read_dir(home.join(".grok/sessions")).ok()?;
    for workspace in workspaces.flatten() {
        let path = workspace.path().join(id).join("updates.jsonl");
        let Some(modified) = modified_secs(&path) else {
            continue;
        };
        if newest.as_ref().is_none_or(|(at, _)| modified >= *at) {
            newest = Some((modified, path));
        }
    }
    newest.map(|(_, path)| path)
}

fn claude_transcript(home: &Path, session: &str, id: &str) -> Option<PathBuf> {
    if session.contains('/') || session.contains("..") {
        return None;
    }
    let file = format!("agent-{id}.jsonl");
    std::fs::read_dir(home.join(".claude/projects"))
        .ok()?
        .flatten()
        .map(|entry| entry.path().join(session).join("subagents").join(&file))
        .find(|path| path.is_file())
}

/// `/tmp/claude-<uid>/<project>/<session>/tasks/<id>.output`, resolved to
/// the transcript it links to.
fn claude_task_output_link(roots: &ProbeRoots, id: &str) -> Option<PathBuf> {
    let base = roots.claude_tmp.as_deref()?;
    let file = format!("{id}.output");
    for project in std::fs::read_dir(base).ok()?.flatten() {
        let Ok(sessions) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for session in sessions.flatten() {
            let link = session.path().join("tasks").join(&file);
            if let Ok(target) = std::fs::canonicalize(&link)
                && target.is_file()
            {
                return Some(target);
            }
        }
    }
    None
}

fn codex_transcript(home: &Path, id: &str) -> Option<PathBuf> {
    let suffix = format!("-{id}.jsonl");
    let mut days = Vec::new();
    let sorted_dirs = |dir: &Path| -> Vec<PathBuf> {
        let mut dirs = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        dirs.sort();
        dirs.reverse();
        dirs
    };
    'years: for year in sorted_dirs(&home.join(".codex/sessions")) {
        for month in sorted_dirs(&year) {
            for day in sorted_dirs(&month) {
                days.push(day);
                if days.len() >= CODEX_RECENT_DAYS {
                    break 'years;
                }
            }
        }
    }
    days.into_iter().find_map(|day| {
        std::fs::read_dir(day).ok()?.flatten().find_map(|entry| {
            let path = entry.path();
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(&suffix))
                .then_some(path)
        })
    })
}

/// A parsed transcript tail.
#[derive(Debug, Clone)]
struct TranscriptTail {
    summary: WorkerTranscript,
    /// Absolute paths the worker's recent tool calls named, oldest first.
    touched_paths: Vec<String>,
}

fn modified_secs(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_secs())
}

fn read_transcript(path: &Path) -> Option<TranscriptTail> {
    let modified = modified_secs(path)?;
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(TRANSCRIPT_TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw).ok()?;
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.lines();
    if start > 0 {
        lines.next(); // a partial first line
    }
    let mut tail = parse_transcript_lines(lines);
    tail.summary.path = path.display().to_string();
    tail.summary.modified_secs = modified;
    Some(tail)
}

/// Parse Claude Code and Codex transcript records. Unknown records are
/// skipped, so a format change degrades to "no tool evidence", never an error.
fn parse_transcript_lines<'a>(lines: impl Iterator<Item = &'a str>) -> TranscriptTail {
    let mut calls: BTreeMap<String, String> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut last_tool = None;
    let mut turn_ended = false;
    let mut touched = Vec::new();
    for line in lines {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        // Claude Code: {"type":"assistant"|"user","message":{"content":[...]}}
        if let Some(message) = value.get("message") {
            let role = message.get("role").and_then(serde_json::Value::as_str);
            let blocks = message
                .get("content")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            match role {
                Some("assistant") => {
                    let mut called = false;
                    for block in &blocks {
                        if block.get("type").and_then(serde_json::Value::as_str) == Some("tool_use")
                        {
                            called = true;
                            let name = block
                                .get("name")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("tool")
                                .to_string();
                            if let Some(input) = block.get("input") {
                                collect_paths(input, &mut touched);
                            }
                            if let Some(id) = block.get("id").and_then(serde_json::Value::as_str) {
                                calls.insert(id.to_string(), name.clone());
                                order.push(id.to_string());
                            }
                            last_tool = Some(name);
                        }
                    }
                    turn_ended = !called
                        && message
                            .get("stop_reason")
                            .and_then(serde_json::Value::as_str)
                            == Some("end_turn");
                }
                Some("user") => {
                    for block in &blocks {
                        if let Some(id) =
                            block.get("tool_use_id").and_then(serde_json::Value::as_str)
                        {
                            calls.remove(id);
                        }
                    }
                    if !blocks.is_empty() {
                        turn_ended = false;
                    }
                }
                _ => {}
            }
            continue;
        }
        // Codex: {"type":"response_item","payload":{"type":"function_call",...}}
        let Some(payload) = value.get("payload") else {
            continue;
        };
        match payload.get("type").and_then(serde_json::Value::as_str) {
            Some("function_call") | Some("custom_tool_call") | Some("local_shell_call") => {
                let name = payload
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("shell")
                    .to_string();
                if let Some(arguments) = payload.get("arguments") {
                    match arguments.as_str() {
                        Some(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
                            Ok(parsed) => collect_paths(&parsed, &mut touched),
                            Err(_) => collect_paths(arguments, &mut touched),
                        },
                        None => collect_paths(arguments, &mut touched),
                    }
                }
                if let Some(id) = payload.get("call_id").and_then(serde_json::Value::as_str) {
                    calls.insert(id.to_string(), name.clone());
                    order.push(id.to_string());
                }
                last_tool = Some(name);
                turn_ended = false;
            }
            Some("function_call_output")
            | Some("custom_tool_call_output")
            | Some("local_shell_call_output") => {
                if let Some(id) = payload.get("call_id").and_then(serde_json::Value::as_str) {
                    calls.remove(id);
                }
            }
            Some("task_complete") | Some("turn_aborted") => turn_ended = true,
            Some("task_started") | Some("user_message") => turn_ended = false,
            _ => {}
        }
    }
    let pending_tool = order.iter().rev().find_map(|id| calls.get(id).cloned());
    TranscriptTail {
        summary: WorkerTranscript {
            path: String::new(),
            modified_secs: 0,
            last_tool,
            pending_tool,
            turn_ended,
        },
        touched_paths: touched,
    }
}

/// Absolute paths named in a tool input: `file_path`/`path` values and
/// absolute-path tokens in shell commands.
fn collect_paths(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => {
            for token in text.split(|ch: char| {
                ch.is_whitespace()
                    || matches!(
                        ch,
                        '\'' | '"' | '`' | ';' | '|' | '&' | '(' | ')' | '=' | '>' | '<' | ','
                    )
            }) {
                if token.starts_with('/') && token.len() > 1 && !token.starts_with("/dev/") {
                    out.push(token.trim_end_matches(':').to_string());
                }
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|item| collect_paths(item, out)),
        serde_json::Value::Object(map) => map.values().for_each(|item| collect_paths(item, out)),
        _ => {}
    }
}

/// The worktree the lineage recorded for this exact generation.
fn lineage_worktree(
    ledger: &crate::queue_lineage::QueueLineageLedger,
    claim: &QueueClaim,
) -> Option<String> {
    let identity = agent_doc_queue::queue_claim::claim_identity(&claim.item_text);
    ledger
        .attempts
        .iter()
        .filter(|attempt| attempt.generation == claim.generation)
        .filter(|attempt| attempt.identity == identity || attempt.identity == claim.identity)
        .flat_map(|attempt| attempt.events.iter().rev())
        .find_map(|event| event.worktree_path.clone())
        .filter(|path| Path::new(path).is_dir())
}

/// The git worktree root most of the worker's recent tool calls touched,
/// excluding the coordinator's own checkout (the one holding `file`).
fn worktree_from_paths(paths: &[String], file: &Path) -> Option<String> {
    let coordinator = git_root_of(file.parent().unwrap_or(file));
    let mut cache: BTreeMap<PathBuf, Option<PathBuf>> = BTreeMap::new();
    let mut counts: BTreeMap<PathBuf, (usize, usize)> = BTreeMap::new();
    // Newest paths count most: a worker that moved worktrees is in the last one.
    for (index, raw) in paths.iter().enumerate().rev().take(200) {
        let path = PathBuf::from(raw);
        let dir = if path.is_dir() {
            path
        } else {
            match path.parent() {
                Some(parent) => parent.to_path_buf(),
                None => continue,
            }
        };
        let root = cache
            .entry(dir.clone())
            .or_insert_with(|| git_root_of(&dir))
            .clone();
        let Some(root) = root else { continue };
        if coordinator.as_ref() == Some(&root) {
            continue;
        }
        let entry = counts.entry(root).or_insert((0, index));
        entry.0 += 1;
        entry.1 = entry.1.max(index);
    }
    counts
        .into_iter()
        .max_by_key(|(_, (count, newest))| (*count, *newest))
        .map(|(root, _)| root.display().to_string())
}

/// The nearest ancestor of `dir` holding a `.git` file or directory.
fn git_root_of(dir: &Path) -> Option<PathBuf> {
    let mut current = Some(dir);
    while let Some(path) = current {
        if path.join(".git").exists() {
            return Some(path.to_path_buf());
        }
        current = path.parent();
    }
    None
}

/// Branch, head, and the commits on HEAD no remote-tracking ref contains.
fn inspect_worktree(path: &str) -> WorkerWorktree {
    let git = |args: &[&str]| -> Option<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let branch = git(&["symbolic-ref", "--quiet", "--short", "HEAD"]).filter(|b| !b.is_empty());
    let head = git(&["rev-parse", "--short", "HEAD"]).filter(|h| !h.is_empty());
    let max = format!("--max-count={MAX_UNPUSHED_COMMITS}");
    let unpushed = git(&[
        "rev-list",
        "--abbrev-commit",
        &max,
        "HEAD",
        "--not",
        "--remotes",
    ])
    .map(|out| {
        out.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default();
    WorkerWorktree {
        path: path.to_string(),
        branch,
        head,
        unpushed,
    }
}

/// A nested agent the worker spawned (Claude Code `meta.json`
/// `parentAgentId`, any depth) whose transcript moved inside the idle window.
fn nested_agent_busy(
    transcript: &str,
    claim: &QueueClaim,
    now_secs: u64,
    thresholds: StallThresholds,
) -> Option<String> {
    let id = worker_id(claim)?;
    let dir = Path::new(transcript).parent()?;
    if dir.file_name().and_then(|name| name.to_str()) != Some("subagents") {
        return None;
    }
    let mut parents: BTreeMap<String, (String, u64)> = BTreeMap::new();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(child) = name
            .strip_prefix("agent-")
            .and_then(|rest| rest.strip_suffix(".jsonl"))
        else {
            continue;
        };
        let Some(modified) = modified_secs(&path) else {
            continue;
        };
        if now_secs.saturating_sub(modified) >= thresholds.idle_secs || child == id {
            continue;
        }
        let meta = dir.join(format!("agent-{child}.meta.json"));
        let parent = std::fs::read_to_string(meta)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|value| {
                value
                    .get("parentAgentId")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            });
        if let Some(parent) = parent {
            parents.insert(child.to_string(), (parent, modified));
        }
    }
    let mut descendants: HashSet<String> = HashSet::from([id.to_string()]);
    loop {
        let before = descendants.len();
        for (child, (parent, _)) in &parents {
            if descendants.contains(parent) {
                descendants.insert(child.clone());
            }
        }
        if descendants.len() == before {
            break;
        }
    }
    parents
        .iter()
        .filter(|(child, _)| descendants.contains(*child))
        .max_by_key(|(_, (_, modified))| *modified)
        .map(|(child, (_, modified))| {
            format!(
                "nested agent {child} wrote its transcript {}s ago",
                now_secs.saturating_sub(*modified)
            )
        })
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only checks for existence and permission.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn within(dir: &Path, root: &Path) -> bool {
    dir == root || dir.starts_with(root)
}

/// Live process evidence inside the worker's worktree: a build-slot holder,
/// or (Linux) a descendant of the coordinator harness process.
fn process_busy(worktree: &str, claim: &QueueClaim, roots: &ProbeRoots) -> Option<String> {
    let root = Path::new(worktree);
    if let Some(dir) = roots.build_slot_dir.as_deref()
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            // `pid <N> in <cwd>: <command>`
            let Some(rest) = text.trim().strip_prefix("pid ") else {
                continue;
            };
            let Some((pid, rest)) = rest.split_once(" in ") else {
                continue;
            };
            let Some((cwd, _)) = rest.split_once(": ") else {
                continue;
            };
            if let Ok(pid) = pid.trim().parse::<u32>()
                && within(Path::new(cwd), root)
                && pid_alive(pid)
            {
                return Some(format!("build-slot holder pid {pid} in {cwd}"));
            }
        }
    }
    if roots.scan_processes
        && let Some(owner_pid) = claim.owner_session.as_ref().and_then(|owner| owner.pid)
    {
        return harness_child_in(owner_pid, root);
    }
    None
}

#[cfg(target_os = "linux")]
fn harness_child_in(owner_pid: u32, root: &Path) -> Option<String> {
    let mut parent_of: BTreeMap<u32, u32> = BTreeMap::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // `pid (comm) state ppid ...`; comm may contain spaces.
        let Some(after) = stat.rfind(')').map(|index| &stat[index + 1..]) else {
            continue;
        };
        if let Some(ppid) = after
            .split_whitespace()
            .nth(1)
            .and_then(|field| field.parse::<u32>().ok())
        {
            parent_of.insert(pid, ppid);
        }
    }
    let descends = |mut pid: u32| {
        for _ in 0..64 {
            match parent_of.get(&pid) {
                Some(&parent) if parent == owner_pid => return true,
                Some(&parent) if parent > 1 => pid = parent,
                _ => return false,
            }
        }
        false
    };
    parent_of.keys().copied().find_map(|pid| {
        if pid == owner_pid || !descends(pid) {
            return None;
        }
        let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
        within(&cwd, root).then(|| format!("harness child pid {pid} in {}", cwd.display()))
    })
}

#[cfg(not(target_os = "linux"))]
fn harness_child_in(_owner_pid: u32, _root: &Path) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(value: serde_json::Value) -> String {
        value.to_string()
    }

    const START: u64 = 1_800_000_000;
    const WORKER: &str = "a0silentfixture1";
    const SESSION: &str = "sess-stallwatch";

    fn th() -> StallThresholds {
        StallThresholds {
            idle_secs: 900,
            tool_secs: 2_700,
        }
    }

    /// A project with a `subagents` queue whose head `do [#quiet]` a fixture
    /// worker claimed and started at [`START`], bound to a coordinator session
    /// whose process is `owner_pid`.
    struct SilentWorkerFixture {
        _dir: tempfile::TempDir,
        file: PathBuf,
        home: PathBuf,
        transcript: PathBuf,
        content: String,
    }

    impl SilentWorkerFixture {
        fn new(owner_pid: u32) -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
            let file = dir.path().join("task.md");
            let queue = |row: &str| {
                format!(
                    "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n<!-- agent:queue subagents=2 go -->\n- {row}\n<!-- /agent:queue -->\n"
                )
            };
            std::fs::write(&file, queue("do [#quiet]")).unwrap();
            let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(START);
            let (_, claim) =
                crate::queue_claim::claim(&file, "do [#quiet]", "subagent:quiet", 7200).unwrap();
            crate::queue_claim::start_attempt(
                &file,
                "do [#quiet]",
                "subagent:quiet",
                WORKER,
                7200,
                claim.generation,
            )
            .unwrap();
            crate::queue_claim::mutate_ledger(&file, |ledger| {
                ledger.claims[0].owner_session =
                    Some(agent_doc_queue::queue_claim::ClaimOwnerSession {
                        harness: Some("claude".to_string()),
                        session_id: Some(SESSION.to_string()),
                        pane: None,
                        pid: Some(owner_pid),
                    });
                Ok(())
            })
            .unwrap();
            let content = queue(&format!(
                "🚧 [#subagent:quiet#{}] do [#quiet]",
                claim.generation
            ));
            std::fs::write(&file, &content).unwrap();
            let home = dir.path().join("home");
            let transcript = home
                .join(".claude/projects/-p")
                .join(SESSION)
                .join("subagents")
                .join(format!("agent-{WORKER}.jsonl"));
            std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            Self {
                _dir: dir,
                file,
                home,
                transcript,
                content,
            }
        }

        /// The fixture worker writes `lines`, then goes silent at `at`.
        fn worker_writes(&self, lines: &[serde_json::Value], at: u64) {
            let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
            std::fs::write(&self.transcript, text).unwrap();
            let file = std::fs::File::options()
                .write(true)
                .open(&self.transcript)
                .unwrap();
            file.set_modified(UNIX_EPOCH + std::time::Duration::from_secs(at))
                .unwrap();
        }

        fn roots(&self) -> impl Drop {
            with_test_roots(ProbeRoots {
                home: Some(self.home.clone()),
                build_slot_dir: None,
                scan_processes: false,
                thresholds: Some(th()),
                claude_tmp: None,
            })
        }

        fn refill(&self, now: u64) -> agent_doc_queue::subagent_pool::PoolRefill {
            let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(now);
            crate::subagent_pool::pool_refill_for_content_at(
                &self.file,
                &self.content,
                agent_doc_queue::subagent_pool::PoolRefillTrigger::Plan,
                now,
            )
            .unwrap()
        }

        fn closeout(
            &self,
            now: u64,
        ) -> agent_doc_queue::transient_closeout::TransientCloseoutAssessment {
            let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(now);
            let evidence =
                crate::transient_closeout::closeout_evidence_at(&self.file, &self.content, now);
            agent_doc_queue::transient_closeout::assess_transient_closeout(&self.content, &evidence)
                .unwrap()
        }
    }

    fn worked(tool: &str, path: &str) -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"t1","name":tool,"input":{"command":format!("cd {path} && git commit -m wip")}}]}}),
            serde_json::json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1"}]}}),
        ]
    }

    /// `#subagentstallwatch` regression (haiven-dev `sdk-dev.md`, haiven-sdk
    /// #424): a worker wrote its transcript, then went silent with its claim
    /// still `🚧`. Nothing surfaced it until the operator asked. The work-pool
    /// refill (preflight, `queue pool`) and the Stop hook's closeout gate must
    /// both name the stalled worker with the continue of that exact worker,
    /// and the coordinator's refresh after that continue clears it.
    #[test]
    fn a_fixture_worker_that_goes_silent_is_surfaced_by_the_pool_and_the_stop_hook() {
        let fixture = SilentWorkerFixture::new(std::process::id());
        let _roots = fixture.roots();
        fixture.worker_writes(&worked("Bash", "/nonexistent/wt"), START + 60);

        // Still inside the idle window: progressing, nothing surfaced.
        let refill = fixture.refill(START + 600);
        assert!(refill.stalled.is_empty(), "{refill:#?}");
        let assessment = fixture.closeout(START + 600);
        assert!(assessment.debts.is_empty(), "{assessment:#?}");

        // Silent past the idle threshold: stalled.
        let now = START + 60 + 900;
        let refill = fixture.refill(now);
        assert_eq!(refill.stalled.len(), 1, "{refill:#?}");
        let stalled = &refill.stalled[0];
        assert_eq!(stalled.progress, WorkerProgress::Stalled);
        assert_eq!(stalled.worker_id, WORKER);
        assert!(
            refill
                .refresh_due
                .iter()
                .all(|due| due.item != stalled.item),
            "the stall step supersedes the heartbeat reminder: {refill:#?}"
        );
        assert!(refill.is_actionable());
        let rendered = refill.render().unwrap();
        assert!(rendered.contains("stalled 1"), "{rendered}");
        assert!(
            rendered.contains("STALLED worker (#subagentstallwatch)"),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!("`SendMessage` to `{WORKER}`")),
            "{rendered}"
        );
        assert!(
            rendered.contains("without asking the operator"),
            "{rendered}"
        );
        let wake = agent_doc_queue::subagent_pool::pool_liveness_wake(
            &refill.refresh_due,
            &refill.stalled,
        )
        .expect("an idle coordinator is woken for the stall");
        assert_eq!(wake.stalled, 1);

        let assessment = fixture.closeout(now);
        assert_eq!(assessment.debts.len(), 1, "{assessment:#?}");
        let debt = &assessment.debts[0];
        assert!(debt.holds_turn_through_recursive_stop(), "{debt:#?}");
        let failure =
            agent_doc_queue::transient_closeout::normal_closeout_failure_for(&assessment).unwrap();
        assert!(failure.contains("#subagentstallwatch"), "{failure}");
        assert!(
            failure.contains(&format!("`SendMessage` to `{WORKER}`")),
            "{failure}"
        );

        // The coordinator continued the worker and refreshed its generation.
        {
            let _pin = crate::queue_claim::pin_claim_clock_for_current_thread(now);
            crate::queue_claim::refresh_attempt(
                &fixture.file,
                "do [#quiet]",
                "subagent:quiet",
                7200,
                Some(1),
            )
            .unwrap();
        }
        assert!(fixture.refill(now + 10).stalled.is_empty());
        assert!(fixture.closeout(now + 10).debts.is_empty());
    }

    /// `#subagentstallwatch` regression (haiven-dev `sdk-dev.md`, frontend
    /// #908): the coordinator process restarted and killed the worker, which
    /// left commits no remote has. The worker is dead and cannot be
    /// continued: the step releases and re-dispatches, and names the
    /// unpushed commits so the fresh generation continues from them.
    #[test]
    fn a_killed_fixture_worker_is_dead_and_its_unpushed_commits_are_named() {
        let mut child = Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        let fixture = SilentWorkerFixture::new(dead_pid);
        let _roots = fixture.roots();

        let worktree = fixture.home.join("wt/studio-sdk-onboarding");
        std::fs::create_dir_all(&worktree).unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&worktree)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(status.status.success(), "{status:?}");
            String::from_utf8_lossy(&status.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "feat/studio-sdk-onboarding"]);
        git(&["commit", "-q", "--allow-empty", "-m", "unpushed work"]);
        let head = git(&["rev-parse", "--short", "HEAD"]);
        fixture.worker_writes(&worked("Bash", &worktree.display().to_string()), START + 60);

        let now = START + 60 + 300;
        let refill = fixture.refill(now);
        assert_eq!(refill.stalled.len(), 1, "{refill:#?}");
        let dead = &refill.stalled[0];
        assert_eq!(dead.progress, WorkerProgress::Dead, "{dead:#?}");
        assert_eq!(
            dead.next_step(),
            agent_doc_queue::worker_stall::StallNextStep::ReleaseAndRedispatch
        );
        assert_eq!(dead.unpushed_commits(), std::slice::from_ref(&head));
        let step = dead.render_step();
        assert!(step.contains("--generation 1 --requeue"), "{step}");
        assert!(step.contains(&format!("`{head}`")), "{step}");
        assert!(step.contains("feat/studio-sdk-onboarding"), "{step}");
        assert!(!step.contains("SendMessage"), "{step}");

        let assessment = fixture.closeout(now);
        assert_eq!(assessment.debts.len(), 1, "{assessment:#?}");
        assert!(assessment.debts[0].render().contains("DEAD worker"));
    }

    /// `#claimownerliveness` live repro (agent-loop `agent-doc-bugs.md`,
    /// 2026-12-19, about ten times): a live Claude worker sat in one 160 s
    /// foreground `gh run view` poll. Its coordinator kept the same session,
    /// pane, and pid, but the supervisor wrote a `prompt_ready` actor row
    /// (`claude-code`, the document's `agent_doc_session`) after the claim's
    /// heartbeat. The watch reported "DEAD worker ... the coordinator session
    /// that spawned it ended (SessionReplaced) and it has been silent for
    /// ~150s ... It cannot be continued", and the Stop hook held the turn on
    /// it. A worker inside one tool call with a live owner is progressing.
    #[test]
    fn a_worker_in_a_long_foreground_poll_under_a_live_coordinator_is_not_dead() {
        let fixture = SilentWorkerFixture::new(std::process::id());
        crate::queue_claim::mutate_ledger(&fixture.file, |ledger| {
            if let Some(owner) = ledger.claims[0].owner_session.as_mut() {
                owner.pane = Some("%66".to_string());
            }
            Ok(())
        })
        .unwrap();
        // The fixture's project root holds `.agent-doc`; the controller keys a
        // document by its canonical path.
        let root = fixture.file.parent().unwrap().to_path_buf();
        let document_id = std::fs::canonicalize(&fixture.file)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let poll_started = START + 600;
        {
            let conn = agent_doc_sqlite::state_store::open_state_db(&root).unwrap();
            conn.execute(
                "INSERT INTO actor_transitions \
                 (document_id, prior_generation, new_generation, caller, reason, new_pane, new_window, timestamp) \
                 VALUES (?1, 216, 216, 'supervisor', 'prompt_ready', '%66', '@1', ?2)",
                (document_id.as_str(), (poll_started + 10) as i64),
            )
            .unwrap();
            let transition = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO documents \
                 (document_id, canonical_path, session_id, generation, pane_id, window_id, harness_id, actor_state, last_transition_id) \
                 VALUES (?1, ?1, '3f069c68-7119-4c7b-84a9-4baeb84be35c', 216, '%66', '@1', 'claude-code', 'ready', ?2)",
                (document_id.as_str(), transition),
            )
            .unwrap();
        }
        let _roots = fixture.roots();
        let mut lines = worked("Bash", "/nonexistent/wt");
        lines.push(serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"for i in $(seq 1 16); do gh run view 1 --json status; sleep 10; done"}}]}}));
        fixture.worker_writes(&lines, poll_started);

        let now = poll_started + 160;
        let refill = fixture.refill(now);
        assert!(refill.stalled.is_empty(), "{refill:#?}");
        let assessment = fixture.closeout(now);
        assert!(assessment.debts.is_empty(), "{assessment:#?}");
    }

    /// A long verification with no transcript writes is not a stall while a
    /// build-slot holder runs in the worker's worktree.
    #[test]
    fn a_live_build_slot_holder_in_the_worktree_keeps_a_silent_worker_progressing() {
        let fixture = SilentWorkerFixture::new(std::process::id());
        let worktree = fixture.home.join("wt/agent-doc");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: x\n").unwrap();
        let slots = fixture.home.join("slots");
        std::fs::create_dir_all(&slots).unwrap();
        std::fs::write(
            slots.join("slot1"),
            format!(
                "pid {} in {}: cargo nextest run",
                std::process::id(),
                worktree.display()
            ),
        )
        .unwrap();
        let _roots = with_test_roots(ProbeRoots {
            home: Some(fixture.home.clone()),
            build_slot_dir: Some(slots),
            scan_processes: false,
            thresholds: Some(th()),
            claude_tmp: None,
        });
        let mut lines = worked("Bash", &worktree.display().to_string());
        lines.push(serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":format!("cd {} && agent-doc build-slot -- cargo nextest run", worktree.display())}}]}}));
        fixture.worker_writes(&lines, START + 60);
        let refill = fixture.refill(START + 60 + 10_000);
        assert!(refill.stalled.is_empty(), "{refill:#?}");
    }

    #[test]
    fn a_claude_tail_with_an_unanswered_tool_call_is_pending() {
        let lines = [
            line(
                serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/w/wt/agent-doc/src/lib.rs"}}]}}),
            ),
            line(
                serde_json::json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1"}]}}),
            ),
            line(
                serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"tool_use","content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"cd /w/wt/agent-doc && agent-doc build-slot -- cargo nextest run"}}]}}),
            ),
            line(serde_json::json!({"type":"api-request"})),
        ];
        let tail = parse_transcript_lines(lines.iter().map(String::as_str));
        assert_eq!(tail.summary.pending_tool.as_deref(), Some("Bash"));
        assert_eq!(tail.summary.last_tool.as_deref(), Some("Bash"));
        assert!(!tail.summary.turn_ended);
        assert!(
            tail.touched_paths
                .contains(&"/w/wt/agent-doc/src/lib.rs".to_string())
        );
        assert!(tail.touched_paths.contains(&"/w/wt/agent-doc".to_string()));
    }

    #[test]
    fn a_claude_tail_ending_on_a_final_message_ended_its_turn() {
        let lines = [
            line(
                serde_json::json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"git push"}}]}}),
            ),
            line(
                serde_json::json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1"}]}}),
            ),
            line(
                serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Now waiting for CI."}]}}),
            ),
        ];
        let tail = parse_transcript_lines(lines.iter().map(String::as_str));
        assert!(tail.summary.turn_ended);
        assert_eq!(tail.summary.pending_tool, None);
    }

    #[test]
    fn a_codex_rollout_tail_reports_its_pending_call() {
        let lines = [
            line(
                serde_json::json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"c1","arguments":"{\"cmd\":\"make check\",\"workdir\":\"/w/wt/x\"}"}}),
            ),
            line(
                serde_json::json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c1"}}),
            ),
            line(
                serde_json::json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"c2","arguments":"{\"cmd\":\"cargo test\"}"}}),
            ),
        ];
        let tail = parse_transcript_lines(lines.iter().map(String::as_str));
        assert_eq!(tail.summary.pending_tool.as_deref(), Some("exec_command"));
        assert!(tail.touched_paths.contains(&"/w/wt/x".to_string()));
    }

    #[test]
    fn the_worktree_is_the_repo_most_tool_calls_touched_outside_the_coordinator() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = dir.path().join("project");
        let worker = dir.path().join("wt/agent-doc");
        for repo in [&coordinator, &worker] {
            std::fs::create_dir_all(repo.join("src")).unwrap();
            std::fs::write(repo.join(".git"), "gitdir: x\n").unwrap();
        }
        let doc = coordinator.join("tasks/doc.md");
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        let paths = vec![
            coordinator.join("src/a.rs").display().to_string(),
            worker.join("src/lib.rs").display().to_string(),
            worker.display().to_string(),
            "/nonexistent/x".to_string(),
        ];
        assert_eq!(
            worktree_from_paths(&paths, &doc),
            Some(worker.display().to_string())
        );
    }

    /// Grok tool calls append `updates.jsonl` under the spawn id. A recent
    /// write is activity. Silence past the idle threshold is a stall, not a
    /// death: the coordinator session is still the owner.
    #[test]
    fn a_grok_worker_transcript_counts_as_activity() {
        use agent_doc_queue::queue_claim::{
            ClaimOwnerSession, QueueClaimLedger, QueueWorkerBinding,
        };

        const GROK_WORKER: &str = "01a27725worker";
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("sdk-dev.md");
        std::fs::write(&file, "queue\n").unwrap();
        let mut ledger = QueueClaimLedger::default();
        ledger.claim_in_session(
            "record global chats",
            "subagent:p137global",
            START,
            7_200,
            Some(ClaimOwnerSession {
                harness: Some("grok".into()),
                session_id: Some("32a2e65f-parent".into()),
                pane: None,
                pid: None,
            }),
        );
        let claim = &mut ledger.claims[0];
        claim.state = agent_doc_queue::queue_claim::QueueClaimState::Running;
        claim.worker = Some(QueueWorkerBinding {
            worker_id: GROK_WORKER.into(),
            started_at_secs: START,
        });
        let home = dir.path().join("home");
        let transcript = home
            .join(".grok/sessions/workspace")
            .join(GROK_WORKER)
            .join("updates.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "{}\n").unwrap();
        let stamp = |at: u64| {
            std::fs::File::options()
                .write(true)
                .open(&transcript)
                .unwrap()
                .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(at))
                .unwrap();
        };
        let roots = ProbeRoots {
            home: Some(home),
            build_slot_dir: None,
            scan_processes: false,
            thresholds: Some(th()),
            claude_tmp: None,
        };
        let document = file.display().to_string();
        // Older than the owner-ended grace, so only the transcript mtime can
        // keep the attempt off the stalled list.
        stamp(START + 200);
        let fresh =
            stalled_workers_with(&file, &document, &ledger.claims, START + 230, th(), &roots);
        assert!(
            fresh.is_empty(),
            "a tool-call write inside the window is activity: {fresh:#?}"
        );
        let silent = stalled_workers_with(
            &file,
            &document,
            &ledger.claims,
            START + 200 + 900,
            th(),
            &roots,
        );
        assert_eq!(silent.len(), 1, "{silent:#?}");
        assert_eq!(silent[0].progress, WorkerProgress::Stalled);
        assert_eq!(silent[0].worker_id, GROK_WORKER);
    }
}
