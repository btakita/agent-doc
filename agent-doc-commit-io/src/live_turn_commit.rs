//! Scheduled commit of a clean session document while its turn is still open.
//!
//! The commit runs on its own worker, after a short debounce, and does not take
//! the queue-maintenance lease. Text after `agent:boundary` stays in the
//! working tree. A real boundary or HEAD conflict fails closed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use agent_doc_document::compact_projection::{
    boundary_marker_line, split_component_content_at_boundary,
};
use agent_doc_element::element::{self, Component};
use agent_doc_git::doc_stem_or;
use agent_doc_git_io::transaction::{
    CommitFencePhase, CommitTransactionError, CommitTransactionFence,
    stage_and_commit_operator_cut_once,
};
use anyhow::{Context, Result};

#[cfg(not(test))]
const PRODUCTION_DEBOUNCE: Duration = Duration::from_millis(150);
#[cfg(not(test))]
const PRODUCTION_MAX_DELAY: Duration = Duration::from_secs(1);
#[cfg(not(test))]
const PRODUCTION_IDLE: Duration = Duration::from_secs(60);
const INDEX_LOCK_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveTurnCleanCommitPlan {
    NothingToCommit,
    Commit(String),
    Conflict(&'static str),
}

/// Bytes that can be committed during an open turn.
///
/// The exchange prefix must extend the committed prefix. The committed
/// candidate keeps that extended prefix, the same boundary line, and the
/// committed post-boundary suffix. Every other cell, including `agent:run`,
/// comes from `current`.
pub fn live_turn_clean_commit_document(head: &str, current: &str) -> LiveTurnCleanCommitPlan {
    if head == current {
        return LiveTurnCleanCommitPlan::NothingToCommit;
    }
    let Ok(head_components) = element::parse(head) else {
        return LiveTurnCleanCommitPlan::Conflict("document parse failed");
    };
    let Ok(current_components) = element::parse(current) else {
        return LiveTurnCleanCommitPlan::Conflict("document parse failed");
    };
    let head_exchange = exchange_components(&head_components);
    let current_exchange = exchange_components(&current_components);
    if head_exchange.len() != current_exchange.len() || head_exchange.len() > 1 {
        return LiveTurnCleanCommitPlan::Conflict("exchange structure differs");
    }
    let Some(current_exchange) = current_exchange.first().copied() else {
        return LiveTurnCleanCommitPlan::Commit(current.to_string());
    };
    let head_exchange = head_exchange[0];
    let head_body = head_exchange.content(head);
    let current_body = current_exchange.content(current);
    let boundary = match (
        boundary_marker_line(head_body),
        boundary_marker_line(current_body),
    ) {
        (None, None) => return LiveTurnCleanCommitPlan::Commit(current.to_string()),
        (Some(head_boundary), Some(current_boundary)) if head_boundary == current_boundary => {
            current_boundary
        }
        _ => return LiveTurnCleanCommitPlan::Conflict("boundary marker differs"),
    };
    let (head_prefix, head_suffix) = split_component_content_at_boundary(head_body);
    let (current_prefix, _) = split_component_content_at_boundary(current_body);
    if !current_prefix
        .trim_end()
        .starts_with(head_prefix.trim_end())
    {
        return LiveTurnCleanCommitPlan::Conflict("exchange prefix was rewritten");
    }
    let mut committed_body = current_prefix;
    if !committed_body.is_empty() && !committed_body.ends_with('\n') {
        committed_body.push('\n');
    }
    committed_body.push_str(&boundary);
    committed_body.push('\n');
    committed_body.push_str(&head_suffix);
    let candidate = current_exchange.replace_content(current, &committed_body);
    if candidate == head {
        LiveTurnCleanCommitPlan::NothingToCommit
    } else {
        LiveTurnCleanCommitPlan::Commit(candidate)
    }
}

/// Commit the clean document when a cycle is open.
///
/// Returns `Ok(false)` when there is nothing to commit or no open cycle.
/// Does not rewrite the working tree, move the boundary, or close the cycle.
/// A snapshot that no longer matches the parent HEAD is left alone.
/// One exact-byte commit. A moved HEAD fails closed instead of being retried
/// onto the new parent.
pub fn commit_clean_document_during_live_turn(file: &Path) -> Result<bool> {
    let open = agent_doc_cycle_state_io::load_with_closeout_projection(file)?
        .is_some_and(|state| state.is_open());
    if !open {
        return Ok(false);
    }
    let (git_root, resolved) = agent_doc_git_io::dirs::resolve_to_git_root(file)
        .with_context(|| format!("live turn clean commit git root for {}", file.display()))?;
    let Some(expected_oid) = head_oid(&git_root)? else {
        return Ok(false);
    };
    let Some(head) = agent_doc_git_io::revision::show_head(file)? else {
        return Ok(false);
    };
    let current = super::commit_current_document_content(file, "live_turn_clean_commit")?;
    let candidate = match live_turn_clean_commit_document(&head, &current) {
        LiveTurnCleanCommitPlan::NothingToCommit => return Ok(false),
        LiveTurnCleanCommitPlan::Conflict(reason) => {
            anyhow::bail!(
                "live turn clean commit conflict: {reason} file={}",
                file.display()
            );
        }
        LiveTurnCleanCommitPlan::Commit(candidate) => candidate,
    };
    let message = format!(
        "agent-doc({}): commit clean document during live turn",
        doc_stem_or(file, "unknown")
    );
    let fence = HeadOidFence {
        git_root: git_root.clone(),
        expected: expected_oid,
    };
    // Re-read at the stage boundary. A closeout write that landed while this
    // plan was built owns the commit; committing the stale bytes would move
    // HEAD without the response.
    let current_now = super::commit_current_document_content(file, "live_turn_clean_commit")?;
    if current_now != current {
        return Ok(false);
    }
    let baseline_before = agent_doc_snapshot_io::load_document_baseline(file)?;
    commit_exact_bytes(&git_root, &resolved, &candidate, &message, &fence, &head)?;
    // Advance the baseline only when it still names the parent HEAD. A closeout
    // write stores the response snapshot before it commits; replacing that
    // snapshot makes the following commit see "already committed" while the
    // response is only in the working tree.
    let baseline_after = agent_doc_snapshot_io::load_document_baseline(file)?;
    if baseline_after.as_deref() == baseline_before.as_deref()
        && baseline_matches_parent(baseline_before.as_deref(), &head)
        && let Some(committed) = agent_doc_git_io::revision::show_head(file)?
        && let Err(error) = agent_doc_snapshot_io::checkpoint_document_baseline(
            file,
            &committed,
            agent_doc_ops_log_io::log_op,
        )
    {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "live_turn_clean_commit_baseline_failed file={} error={}",
                file.display(),
                format!("{error:#}").replace(['\n', '\r'], " | ")
            ),
        );
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "live_turn_clean_commit file={} committed=true",
            file.display()
        ),
    );
    Ok(true)
}

fn commit_exact_bytes(
    git_root: &Path,
    resolved: &Path,
    candidate: &str,
    message: &str,
    fence: &HeadOidFence,
    planned_head: &str,
) -> Result<()> {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match stage_and_commit_operator_cut_once(git_root, resolved, candidate, message, fence) {
            Ok(_) => return Ok(()),
            Err(CommitTransactionError::RetryableIndexLock { phase, detail }) => {
                if attempt >= INDEX_LOCK_ATTEMPTS {
                    anyhow::bail!(
                        "live turn clean commit index lock during {phase}: {detail} file={}",
                        resolved.display()
                    );
                }
                let unchanged = agent_doc_git_io::revision::show_head(resolved)?.as_deref()
                    == Some(planned_head);
                if !unchanged {
                    anyhow::bail!(
                        "live turn clean commit conflict: HEAD changed during index lock file={}",
                        resolved.display()
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(CommitTransactionError::RetryableHeadMoved { detail }) => {
                anyhow::bail!(
                    "live turn clean commit conflict: HEAD moved: {detail} file={}",
                    resolved.display()
                );
            }
            Err(CommitTransactionError::IgnoredPath { path }) => {
                anyhow::bail!("live turn clean commit skipped ignored path {path}");
            }
            Err(CommitTransactionError::Fatal(error)) => {
                return Err(error);
            }
        }
    }
}

fn exchange_components(components: &[Component]) -> Vec<&Component> {
    components
        .iter()
        .filter(|component| component.name == "exchange")
        .collect()
}

fn baseline_matches_parent(snapshot: Option<&str>, head: &str) -> bool {
    match snapshot {
        None => true,
        Some(snapshot) => {
            snapshot == head
                || agent_doc_document::transient_markers::strip_head_markers(snapshot) == head
        }
    }
}

fn head_oid(git_root: &Path) -> Result<Option<String>> {
    let output = Command::new("git")
        .current_dir(git_root)
        .args(["rev-parse", "HEAD"])
        .output()
        .with_context(|| format!("rev-parse HEAD in {}", git_root.display()))?;
    if !output.status.success() {
        return Ok(None);
    }
    let oid = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if oid.is_empty() {
        Ok(None)
    } else {
        Ok(Some(oid))
    }
}

struct HeadOidFence {
    git_root: PathBuf,
    expected: String,
}

impl CommitTransactionFence for HeadOidFence {
    fn ensure(&self, _target: &Path, phase: CommitFencePhase) -> anyhow::Result<()> {
        if !matches!(
            phase,
            CommitFencePhase::BeforeStage | CommitFencePhase::BeforeRefUpdate
        ) {
            return Ok(());
        }
        let current = head_oid(&self.git_root)?.unwrap_or_default();
        if current != self.expected {
            anyhow::bail!("live turn clean commit conflict: HEAD changed");
        }
        Ok(())
    }

    fn ref_updated(&self, _target: &Path) {}
}

/// Schedule a clean-document commit and return without waiting for it.
pub fn notify_live_turn_clean_commit(file: &Path) -> Result<()> {
    let file = schedule_key(file);
    let slot = {
        let mut slots = slots().lock().unwrap_or_else(|poison| poison.into_inner());
        Arc::clone(slots.entry(file.clone()).or_insert_with(|| {
            Arc::new(Slot {
                file,
                state: Mutex::new(SlotState::default()),
                wake: Condvar::new(),
            })
        }))
    };
    let spawn = {
        let mut state = slot
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let now = Instant::now();
        if !state.pending {
            state.first_pending = Some(now);
        }
        state.pending = true;
        state.last_notify = Some(now);
        let spawn = !state.worker_alive;
        state.worker_alive = true;
        slot.wake.notify_one();
        spawn
    };
    if spawn {
        let worker_slot = Arc::clone(&slot);
        if let Err(error) = std::thread::Builder::new()
            .name("ad-live-commit".to_string())
            .spawn(move || worker_loop(worker_slot))
        {
            let mut state = slot
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            state.worker_alive = false;
            return Err(error).context("spawn live turn clean commit");
        }
    }
    Ok(())
}

fn schedule_key(file: &Path) -> PathBuf {
    file.canonicalize().unwrap_or_else(|_| {
        if file.is_absolute() {
            file.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(file)
        }
    })
}

fn timing() -> (Duration, Duration, Duration) {
    #[cfg(test)]
    {
        if let Some((debounce, max_delay)) = *test_timing()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
        {
            return (debounce, max_delay, Duration::from_millis(500));
        }
        (
            Duration::from_millis(20),
            Duration::from_millis(80),
            Duration::from_millis(500),
        )
    }
    #[cfg(not(test))]
    {
        (PRODUCTION_DEBOUNCE, PRODUCTION_MAX_DELAY, PRODUCTION_IDLE)
    }
}

#[cfg(test)]
fn test_timing() -> &'static Mutex<Option<(Duration, Duration)>> {
    static TEST_TIMING: OnceLock<Mutex<Option<(Duration, Duration)>>> = OnceLock::new();
    TEST_TIMING.get_or_init(|| Mutex::new(None))
}

#[cfg(test)]
pub struct LiveTurnCommitDelayGuard {
    previous: Option<(Duration, Duration)>,
}

#[cfg(test)]
impl Drop for LiveTurnCommitDelayGuard {
    fn drop(&mut self) {
        *test_timing()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = self.previous;
    }
}

#[cfg(test)]
pub fn set_live_turn_commit_delay_for_test(
    debounce: Duration,
    max_delay: Duration,
) -> LiveTurnCommitDelayGuard {
    let mut slot = test_timing()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let previous = slot.replace((debounce, max_delay));
    LiveTurnCommitDelayGuard { previous }
}

#[derive(Default)]
struct SlotState {
    pending: bool,
    first_pending: Option<Instant>,
    last_notify: Option<Instant>,
    worker_alive: bool,
}

struct Slot {
    file: PathBuf,
    state: Mutex<SlotState>,
    wake: Condvar,
}

fn slots() -> &'static Mutex<HashMap<PathBuf, Arc<Slot>>> {
    static SLOTS: OnceLock<Mutex<HashMap<PathBuf, Arc<Slot>>>> = OnceLock::new();
    SLOTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn worker_loop(slot: Arc<Slot>) {
    let mut last_error = None;
    loop {
        let file = {
            let mut state = slot
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            loop {
                let (debounce, max_delay, idle) = timing();
                if state.pending {
                    let first = state.first_pending.unwrap_or_else(Instant::now);
                    let last = state.last_notify.unwrap_or(first);
                    let due = (last + debounce).min(first + max_delay);
                    let now = Instant::now();
                    if now >= due {
                        state.pending = false;
                        state.first_pending = None;
                        state.last_notify = None;
                        break slot.file.clone();
                    }
                    let wait = due.saturating_duration_since(now);
                    let (guard, _) = slot
                        .wake
                        .wait_timeout(state, wait)
                        .unwrap_or_else(|poison| poison.into_inner());
                    state = guard;
                    continue;
                }
                let (guard, timeout) = slot
                    .wake
                    .wait_timeout(state, idle)
                    .unwrap_or_else(|poison| poison.into_inner());
                state = guard;
                if timeout.timed_out() && !state.pending {
                    state.worker_alive = false;
                    return;
                }
            }
        };
        match commit_clean_document_during_live_turn(&file) {
            Ok(_) => last_error = None,
            Err(error) => {
                let detail = format!("{error:#}").replace(['\n', '\r'], " | ");
                if last_error.as_deref() != Some(detail.as_str()) {
                    eprintln!(
                        "[commit] live turn clean commit failed for {}: {detail}",
                        file.display()
                    );
                    agent_doc_ops_log_io::log_op(
                        &file,
                        &format!(
                            "live_turn_clean_commit_failed file={} error={detail}",
                            file.display()
                        ),
                    );
                    last_error = Some(detail);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    const HEAD_DOC: &str = "\
<!-- agent:exchange -->
Earlier turn.

<!-- agent:boundary:live1 -->
<!-- /agent:exchange -->

<!-- agent:run id=\"main\" -->
- existing item
<!-- /agent:run -->
";

    const LIVE_DOC: &str = "\
<!-- agent:exchange -->
Earlier turn.

### Re: status

The response landed.

<!-- agent:boundary:live1 -->
half written prompt
<!-- /agent:exchange -->

<!-- agent:run id=\"main\" -->
- existing item
- typing now
<!-- /agent:run -->
";

    #[test]
    fn response_and_run_are_committed_and_post_boundary_prompt_stays_out() {
        let LiveTurnCleanCommitPlan::Commit(candidate) =
            live_turn_clean_commit_document(HEAD_DOC, LIVE_DOC)
        else {
            panic!("expected a commit");
        };
        assert!(candidate.contains("The response landed."));
        assert!(candidate.contains("- typing now"));
        assert!(!candidate.contains("half written prompt"));
        assert!(candidate.contains("<!-- agent:boundary:live1 -->"));
    }

    #[test]
    fn post_boundary_typing_alone_is_not_a_commit() {
        let live = HEAD_DOC.replace(
            "<!-- agent:boundary:live1 -->\n",
            "<!-- agent:boundary:live1 -->\nhalf written prompt\n",
        );
        assert_eq!(
            live_turn_clean_commit_document(HEAD_DOC, &live),
            LiveTurnCleanCommitPlan::NothingToCommit
        );
    }

    #[test]
    fn a_different_boundary_fails_closed() {
        let live = LIVE_DOC.replace("agent:boundary:live1", "agent:boundary:live2");
        assert_eq!(
            live_turn_clean_commit_document(HEAD_DOC, &live),
            LiveTurnCleanCommitPlan::Conflict("boundary marker differs")
        );
    }

    #[test]
    fn a_rewritten_exchange_prefix_fails_closed() {
        let live = LIVE_DOC.replace("Earlier turn.", "Rewritten turn.");
        assert_eq!(
            live_turn_clean_commit_document(HEAD_DOC, &live),
            LiveTurnCleanCommitPlan::Conflict("exchange prefix was rewritten")
        );
    }

    #[test]
    fn no_boundary_commits_the_current_document() {
        let head = "<!-- agent:exchange -->\nEarlier.\n<!-- /agent:exchange -->\n";
        let current = "<!-- agent:exchange -->\nEarlier.\n\n### Re: status\n\nDone.\n<!-- /agent:exchange -->\n";
        assert_eq!(
            live_turn_clean_commit_document(head, current),
            LiveTurnCleanCommitPlan::Commit(current.to_string())
        );
    }

    #[test]
    fn a_response_written_during_a_live_turn_commits_without_waiting_for_the_turn() {
        let _delay = set_live_turn_commit_delay_for_test(
            Duration::from_millis(400),
            Duration::from_millis(400),
        );
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        let doc = repo.path().join("session.md");
        commit_file(repo.path(), &doc, HEAD_DOC, "initial");
        fs::create_dir_all(repo.path().join(".agent-doc")).unwrap();
        let opened =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(HEAD_DOC), Some(HEAD_DOC))
                .unwrap();
        assert!(opened.is_open());
        fs::write(&doc, LIVE_DOC).unwrap();

        let started = Instant::now();
        notify_live_turn_clean_commit(&doc).unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "notify waited for the commit: {:?}",
            started.elapsed()
        );
        let head_before = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(
            !head_before.contains("The response landed."),
            "commit ran inside notify"
        );
        let guard =
            agent_doc_queue_io::queue_edit_owner::QueueEditGuard::try_acquire(&doc).unwrap();
        assert!(
            guard.is_some(),
            "live-turn commit held the maintenance lease"
        );
        drop(guard);

        let head = wait_for_head(&doc, "The response landed.", Duration::from_secs(15));
        assert!(head.contains("- typing now"));
        assert!(!head.contains("half written prompt"));
        let disk = fs::read_to_string(&doc).unwrap();
        assert!(disk.contains("half written prompt"));
        assert!(disk.contains("The response landed."));
        let state = agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
            .unwrap()
            .unwrap();
        assert!(state.is_open());
        assert_eq!(state.cycle_id, opened.cycle_id);
    }

    #[test]
    fn a_boundary_mismatch_during_a_live_turn_does_not_commit() {
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        let doc = repo.path().join("session.md");
        commit_file(repo.path(), &doc, HEAD_DOC, "initial");
        fs::create_dir_all(repo.path().join(".agent-doc")).unwrap();
        let opened =
            agent_doc_cycle_state_io::start_preflight(&doc, Some(HEAD_DOC), Some(HEAD_DOC))
                .unwrap();
        let live = LIVE_DOC.replace("agent:boundary:live1", "agent:boundary:live2");
        fs::write(&doc, &live).unwrap();
        let error = commit_clean_document_during_live_turn(&doc)
            .expect_err("boundary mismatch must fail closed");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("boundary marker differs"), "{rendered}");
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(!head.contains("The response landed."));
        assert!(!head.contains("agent:boundary:live2"));
        let state = agent_doc_cycle_state_io::load_with_closeout_projection(&doc)
            .unwrap()
            .unwrap();
        assert!(state.is_open());
        assert_eq!(state.cycle_id, opened.cycle_id);
        assert_eq!(fs::read_to_string(&doc).unwrap(), live);
    }

    #[test]
    fn a_parent_baseline_advances_to_the_clean_commit() {
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        let doc = repo.path().join("session.md");
        commit_file(repo.path(), &doc, HEAD_DOC, "initial");
        fs::create_dir_all(repo.path().join(".agent-doc")).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(HEAD_DOC), Some(HEAD_DOC)).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, HEAD_DOC, |_, _| {}).unwrap();
        fs::write(&doc, LIVE_DOC).unwrap();
        assert!(commit_clean_document_during_live_turn(&doc).unwrap());
        let baseline = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(baseline.contains("The response landed."));
        assert!(!baseline.contains("half written prompt"));
    }

    #[test]
    fn a_newer_response_snapshot_is_not_replaced() {
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        let doc = repo.path().join("session.md");
        commit_file(repo.path(), &doc, HEAD_DOC, "initial");
        fs::create_dir_all(repo.path().join(".agent-doc")).unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(HEAD_DOC), Some(HEAD_DOC)).unwrap();
        fs::write(&doc, LIVE_DOC).unwrap();
        let closeout_snapshot = LIVE_DOC.replace(
            "The response landed.",
            "The response landed.\n\nCloseout owns this response.",
        );
        agent_doc_snapshot_io::checkpoint_document_baseline(&doc, &closeout_snapshot, |_, _| {})
            .unwrap();
        assert!(commit_clean_document_during_live_turn(&doc).unwrap());
        let baseline = agent_doc_snapshot_io::load_document_baseline(&doc)
            .unwrap()
            .unwrap();
        assert!(
            baseline.contains("Closeout owns this response."),
            "{baseline}"
        );
        let head = agent_doc_git_io::revision::show_head(&doc)
            .unwrap()
            .unwrap();
        assert!(head.contains("The response landed."));
        assert!(!head.contains("half written prompt"));
    }

    fn wait_for_head(doc: &Path, needle: &str, budget: Duration) -> String {
        let started = Instant::now();
        loop {
            let head = agent_doc_git_io::revision::show_head(doc)
                .unwrap()
                .unwrap_or_default();
            if head.contains(needle) {
                return head;
            }
            if started.elapsed() >= budget {
                panic!("HEAD did not contain {needle} within {budget:?}: {head}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn init_repo(repo: &Path) {
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?} {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@test.com"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "commit.gpgsign", "false"]);
    }

    fn commit_file(repo: &Path, path: &Path, content: &str, message: &str) {
        fs::write(path, content).unwrap();
        let rel = path.file_name().unwrap().to_str().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?} {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["add", "--", rel]);
        git(&["commit", "-q", "-m", message, "--no-verify"]);
    }
}
