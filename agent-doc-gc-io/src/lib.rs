//! # Module: gc
//!
//! ## Spec
//! - Garbage-collects orphaned files in `.agent-doc/` directories.
//! - Scans snapshots, crdt, locks, baselines, annotations, and
//!   durable response captures for hash-keyed files/directories.
//! - Cross-references hashes against existing documents in the project.
//! - Removes files whose corresponding document no longer exists.
//! - Scans `.agent-doc/supervisor/*.sock` for orphaned sockets: checks durable
//!   registry PID liveness, then tries socket connect as fallback.
//!   Removes dead sockets and prunes stale durable registry entries.
//! - Removes stale `.agent-doc/typing/` indicator files (>7 days).
//! - Removes stale `.agent-doc/status/` files (>24 hours).
//! - Removes old `.agent-doc/repair-blocked/` diagnostic files (>7 days).
//! - Removes old `.agent-doc/codex-hooks/blocked-stop/` diagnostic files (>7 days).
//! - Closes stale `starting` actor records when no fresh supervisor lease proves
//!   that the actor is still booting.
//! - Reaps detached project controllers whose temporary project root has been
//!   removed.
//! - `--dry-run` flag shows what would be deleted without deleting.
//! - `--database-only` runs existing ledger retention and space reclamation
//!   without scanning files or mutating actor/session lifecycle state.
//! - Retired stores (`.agent-doc/live-buffer/`): the CLI `gc` only reports them;
//!   `--retired-stores` lists (`--dry-run`) or removes them. See
//!   [`retired_store`]. `run_with_controller_effects` (and so preflight auto-GC)
//!   never touches them.
//!
//! ## Agentic Contracts
//! - `run(root, dry_run)` — scans `.agent-doc/` under `root`, removes orphaned files.
//!   Returns `Ok(GcResult)` with counts of deleted/skipped files.
//! - Never deletes files or capture ledgers for documents that still exist on disk.
//! - Stale lock files (>1 hour old) are always cleaned regardless of document existence.
//! - `clean_orphaned_sockets` acquires `RegistryLock` when pruning durable registry
//!   entries; read-only callers do not hold the lock.

use anyhow::Result;
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use agent_doc_supervisor_io::ipc;

pub mod retired_store;
pub use retired_store::{
    RETIRED_STORES, RetiredStore, RetiredStoreMode, RetiredStoreReport, RetiredStoresResult,
    run_retired_stores, sweep_retired_stores,
};

pub struct GcResult {
    pub deleted: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct GcControllerConfig {
    pub stale_starting_after: Duration,
    pub dead_actor_prune_after: Duration,
    pub stale_preparing_controller_after: Duration,
}

impl Default for GcControllerConfig {
    fn default() -> Self {
        Self {
            stale_starting_after: Duration::from_secs(3600),
            dead_actor_prune_after: Duration::from_secs(7 * 86400),
            stale_preparing_controller_after: Duration::from_secs(10),
        }
    }
}

pub trait GcControllerEffects {
    fn close_stale_starting_actors(
        &mut self,
        project_root: &Path,
        stale_after: Duration,
        dry_run: bool,
    ) -> Result<(usize, usize)>;

    fn close_stale_dead_pane_actors(
        &mut self,
        project_root: &Path,
        dry_run: bool,
        caller: &str,
        reason: &str,
    ) -> Result<(usize, usize)>;

    fn prune_dead_actors(
        &mut self,
        project_root: &Path,
        prune_after: Duration,
        dry_run: bool,
    ) -> Result<(usize, usize)>;

    fn terminate_stale_preparing_controllers(
        &mut self,
        project_root: &Path,
        stale_after: Duration,
        dry_run: bool,
    ) -> Result<(usize, usize)>;

    fn reap_orphaned_preparing_controllers(
        &mut self,
        project_root: &Path,
        stale_after: Duration,
        dry_run: bool,
    ) -> Result<(usize, usize)>;

    fn reap_orphaned_preparing_controllers_all_projects(
        &mut self,
        stale_after: Duration,
        dry_run: bool,
        caller: &str,
    ) -> Result<(usize, usize)>;

    fn reap_removed_project_root_controllers_all_projects(
        &mut self,
        stale_after: Duration,
        dry_run: bool,
        caller: &str,
    ) -> Result<(usize, usize)>;
}

pub struct NoopGcControllerEffects;

impl GcControllerEffects for NoopGcControllerEffects {
    fn close_stale_starting_actors(
        &mut self,
        _project_root: &Path,
        _stale_after: Duration,
        _dry_run: bool,
    ) -> Result<(usize, usize)> {
        Ok((0, 0))
    }

    fn close_stale_dead_pane_actors(
        &mut self,
        _project_root: &Path,
        _dry_run: bool,
        _caller: &str,
        _reason: &str,
    ) -> Result<(usize, usize)> {
        Ok((0, 0))
    }

    fn prune_dead_actors(
        &mut self,
        _project_root: &Path,
        _prune_after: Duration,
        _dry_run: bool,
    ) -> Result<(usize, usize)> {
        Ok((0, 0))
    }

    fn terminate_stale_preparing_controllers(
        &mut self,
        _project_root: &Path,
        _stale_after: Duration,
        _dry_run: bool,
    ) -> Result<(usize, usize)> {
        Ok((0, 0))
    }

    fn reap_orphaned_preparing_controllers(
        &mut self,
        _project_root: &Path,
        _stale_after: Duration,
        _dry_run: bool,
    ) -> Result<(usize, usize)> {
        Ok((0, 0))
    }

    fn reap_orphaned_preparing_controllers_all_projects(
        &mut self,
        _stale_after: Duration,
        _dry_run: bool,
        _caller: &str,
    ) -> Result<(usize, usize)> {
        Ok((0, 0))
    }

    fn reap_removed_project_root_controllers_all_projects(
        &mut self,
        _stale_after: Duration,
        _dry_run: bool,
        _caller: &str,
    ) -> Result<(usize, usize)> {
        Ok((0, 0))
    }
}

/// Run garbage collection on `.agent-doc/` directories.
///
/// `root` is the project root containing `.agent-doc/`.
/// If `None`, walks up from CWD to find it.
pub fn run(root: Option<&Path>, dry_run: bool) -> Result<GcResult> {
    let mut effects = NoopGcControllerEffects;
    run_with_controller_effects(root, dry_run, &mut effects, GcControllerConfig::default())
}

/// Explicit, bounded database maintenance using the storage owner's existing
/// superseded-fact retention rules. No controller or session-file effects.
pub fn run_database_only(root: Option<&Path>, dry_run: bool) -> Result<()> {
    let project_root = match root {
        Some(root) => root.to_path_buf(),
        None => agent_doc_project_root_io::project_root_from_cwd()?,
    };
    let before = agent_doc_sqlite::state_store::inspect_state_db_usage(&project_root)?;
    eprintln!(
        "[gc] database {}: allocated_bytes={} free_bytes={} state_events={} recovery_markers={}",
        project_root.join(".agent-doc/state.db").display(),
        before.allocated_bytes,
        before.free_bytes,
        before.state_events,
        before.recovery_markers,
    );
    if dry_run {
        eprintln!(
            "[gc] Dry run: no database changes. Cleanup retains current recovery state, prunes superseded history, and reclaims space when fragmentation reaches the existing vacuum threshold."
        );
        return Ok(());
    }
    let reclaimed = agent_doc_sqlite::state_store::reclaim_state_db_free_space(&project_root)?;
    let after = agent_doc_sqlite::state_store::inspect_state_db_usage(&project_root)?;
    eprintln!(
        "[gc] database cleanup: state_events={} -> {} recovery_markers={} -> {} reclaimed_bytes={} free_bytes={}",
        before.state_events,
        after.state_events,
        before.recovery_markers,
        after.recovery_markers,
        reclaimed,
        after.free_bytes,
    );
    Ok(())
}

/// Sweep expired `turn_active` coordination leases (GH #135). Best-effort: a
/// state.db error is reported and never fails the rest of GC.
fn sweep_expired_turn_active_leases(project_root: &Path, dry_run: bool) -> (usize, usize) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let result = if dry_run {
        agent_doc_turn_status_io::count_expired_turn_active_markers_at(project_root, now)
    } else {
        agent_doc_turn_status_io::sweep_expired_turn_active_markers_at(project_root, now)
    };
    match result {
        Ok(deleted) => (deleted, 0),
        Err(error) => {
            eprintln!("[gc] turn_active lease sweep warning: {error:#}");
            (0, 0)
        }
    }
}

pub fn run_with_controller_effects(
    root: Option<&Path>,
    dry_run: bool,
    controller: &mut impl GcControllerEffects,
    controller_config: GcControllerConfig,
) -> Result<GcResult> {
    let project_root = match root {
        Some(r) => r.to_path_buf(),
        None => agent_doc_project_root_io::project_root_from_cwd()?,
    };

    let agent_doc_dir = project_root.join(".agent-doc");
    if !agent_doc_dir.is_dir() {
        anyhow::bail!(
            ".agent-doc/ directory not found in {}",
            project_root.display()
        );
    }

    // Collect hashes of all existing documents
    let known_hashes = collect_document_hashes(&project_root)?;
    eprintln!("[gc] Found {} tracked documents", known_hashes.len());

    let mut total_deleted = 0;
    let mut total_skipped = 0;

    // Clean each hash-keyed directory
    for (dir_name, extensions) in &[
        ("snapshots", vec!["md"]),
        ("crdt", vec!["yrs"]),
        ("baselines", vec!["md"]),
        ("annotations", vec!["json"]),
    ] {
        let dir = agent_doc_dir.join(dir_name);
        if !dir.is_dir() {
            continue;
        }
        let (deleted, skipped) = clean_orphaned_files(&dir, extensions, &known_hashes, dry_run)?;
        if deleted > 0 || skipped > 0 {
            eprintln!("[gc] {}: {} deleted, {} kept", dir_name, deleted, skipped);
        }
        total_deleted += deleted;
        total_skipped += skipped;
    }

    let captures_dir = agent_doc_dir.join("captures");
    if captures_dir.is_dir() {
        let (deleted, skipped) =
            clean_orphaned_capture_dirs(&captures_dir, &known_hashes, dry_run)?;
        if deleted > 0 || skipped > 0 {
            eprintln!("[gc] captures: {} deleted, {} kept", deleted, skipped);
        }
        total_deleted += deleted;
        total_skipped += skipped;
    }

    // Clean stale lock files (locks/ and crdt/*.lock)
    let (lock_deleted, lock_kept) = clean_stale_locks(&agent_doc_dir, dry_run)?;
    if lock_deleted > 0 {
        eprintln!(
            "[gc] locks: {} stale deleted, {} kept",
            lock_deleted, lock_kept
        );
    }
    total_deleted += lock_deleted;
    total_skipped += lock_kept;

    // Clean hook event files (hooks/post_write/, hooks/post_commit/)
    let (hook_deleted, hook_kept) = clean_old_hooks(&agent_doc_dir, dry_run)?;
    if hook_deleted > 0 {
        eprintln!(
            "[gc] hooks: {} old events deleted, {} kept",
            hook_deleted, hook_kept
        );
    }
    total_deleted += hook_deleted;
    total_skipped += hook_kept;

    // Clean stale typing indicators (>7 days)
    let (typing_deleted, typing_kept) = clean_stale_ephemeral_files(
        &agent_doc_dir.join("typing"),
        Duration::from_secs(7 * 86400),
        dry_run,
    )?;
    if typing_deleted > 0 {
        eprintln!(
            "[gc] typing: {} stale deleted, {} kept",
            typing_deleted, typing_kept
        );
    }
    total_deleted += typing_deleted;
    total_skipped += typing_kept;

    // Sweep expired turn-active leases (GH #135). Age-keyed, not pane-keyed:
    // a pane that died before its idle hook can never clear its own row.
    let (turn_deleted, turn_kept) = sweep_expired_turn_active_leases(&project_root, dry_run);
    if turn_deleted > 0 {
        eprintln!(
            "[gc] turn_active leases: {} expired {}",
            turn_deleted,
            if dry_run {
                "would be deleted"
            } else {
                "deleted"
            }
        );
    }
    total_deleted += turn_deleted;
    total_skipped += turn_kept;

    // Clean stale status files (>24 hours)
    let (status_deleted, status_kept) = clean_stale_ephemeral_files(
        &agent_doc_dir.join("status"),
        Duration::from_secs(86400),
        dry_run,
    )?;
    if status_deleted > 0 {
        eprintln!(
            "[gc] status: {} stale deleted, {} kept",
            status_deleted, status_kept
        );
    }
    total_deleted += status_deleted;
    total_skipped += status_kept;

    // Clean old repair-blocked diagnostics (>7 days)
    let (repair_deleted, repair_kept) = clean_stale_ephemeral_files(
        &agent_doc_dir.join("repair-blocked"),
        Duration::from_secs(7 * 86400),
        dry_run,
    )?;
    if repair_deleted > 0 {
        eprintln!(
            "[gc] repair-blocked: {} old diagnostics deleted, {} kept",
            repair_deleted, repair_kept
        );
    }
    total_deleted += repair_deleted;
    total_skipped += repair_kept;

    // Clean old Codex blocked-stop diagnostics (>7 days)
    let (blocked_stop_deleted, blocked_stop_kept) = clean_stale_ephemeral_files(
        &agent_doc_dir.join("codex-hooks/blocked-stop"),
        Duration::from_secs(7 * 86400),
        dry_run,
    )?;
    if blocked_stop_deleted > 0 {
        eprintln!(
            "[gc] codex blocked-stop: {} old diagnostics deleted, {} kept",
            blocked_stop_deleted, blocked_stop_kept
        );
    }
    total_deleted += blocked_stop_deleted;
    total_skipped += blocked_stop_kept;

    // Close stale starting actor projections (>1 hour, no fresh supervisor lease)
    let (actors_closed, actors_kept) = controller.close_stale_starting_actors(
        &project_root,
        controller_config.stale_starting_after,
        dry_run,
    )?;
    if actors_closed > 0 {
        eprintln!(
            "[gc] actors: {} stale starting closed, {} still active",
            actors_closed, actors_kept
        );
    }
    total_deleted += actors_closed;
    total_skipped += actors_kept;

    // Close stale actor bindings whose tmux pane is already gone. These are the
    // `admin detect` `stale_dead_pane` rows; leaving them open keeps routing
    // pointed at a dead pane until an operator reaps them manually.
    let (dead_pane_closed, dead_pane_kept) = controller.close_stale_dead_pane_actors(
        &project_root,
        dry_run,
        "gc",
        "stale_dead_pane_actor",
    )?;
    if dead_pane_closed > 0 {
        eprintln!(
            "[gc] actors: {} stale dead-pane closed, {} still active",
            dead_pane_closed, dead_pane_kept
        );
    }
    total_deleted += dead_pane_closed;
    total_skipped += dead_pane_kept;

    // Prune long-dead `Closed` actor records (#actorprune). `close_stale_starting`
    // only TRANSITIONS `Starting`→`Closed`; nothing removes `Closed` rows, so the
    // actor store / `admin list` grows without bound (operator observed 251). Remove
    // `Closed` records older than the prune window with no fresh/alive lease.
    let (actors_pruned, actors_prune_kept) = controller.prune_dead_actors(
        &project_root,
        controller_config.dead_actor_prune_after,
        dry_run,
    )?;
    if actors_pruned > 0 {
        eprintln!(
            "[gc] actors: {} dead records pruned, {} kept",
            actors_pruned, actors_prune_kept
        );
    }
    total_deleted += actors_pruned;

    // Terminate any controller wedged in `Preparing`/`Promoted` past the
    // seconds-scale stuck-handoff threshold (#kqr6 / #sjwm / #stuckhandoff). This
    // kills the live wedged process (not just a projection record) so it stops
    // racing the IDE listener on `ipc.sock`.
    let (preparing_reaped, preparing_kept) = controller.terminate_stale_preparing_controllers(
        &project_root,
        controller_config.stale_preparing_controller_after,
        dry_run,
    )?;
    if preparing_reaped > 0 {
        eprintln!(
            "[gc] controllers: {} stale preparing reaped, {} kept",
            preparing_reaped, preparing_kept
        );
    }
    total_deleted += preparing_reaped;
    total_skipped += preparing_kept;

    // M3 (#stuckhandoff2): process-scan for orphaned `--handoff-state preparing`
    // controllers whose pid is no longer the bootstrap record (the record-scoped
    // reaper above misses them; the operator previously had to `pkill` them by hand).
    let (orphan_reaped, orphan_kept) = controller.reap_orphaned_preparing_controllers(
        &project_root,
        controller_config.stale_preparing_controller_after,
        dry_run,
    )?;
    if orphan_reaped > 0 {
        eprintln!(
            "[gc] controllers: {} orphaned preparing reaped, {} kept",
            orphan_reaped, orphan_kept
        );
    }
    total_deleted += orphan_reaped;
    total_skipped += orphan_kept;

    // M5 (#stuckhandoff2): cross-project sweep. The two reapers above are scoped to
    // the triggering `project_root`; a controller wedged in ANOTHER project root is
    // invisible to them until agent-doc is invoked there. This walks `/proc` for any
    // `controller serve --handoff-state preparing` process across all project roots
    // and reaps each keyed to its own root, so a gc tick in one project also clears
    // wedged controllers everywhere (`/proc` is the index; no global registry).
    let (xproj_reaped, xproj_kept) = controller.reap_orphaned_preparing_controllers_all_projects(
        controller_config.stale_preparing_controller_after,
        dry_run,
        "gc",
    )?;
    if xproj_reaped > 0 {
        eprintln!(
            "[gc] controllers: {} cross-project orphaned preparing reaped, {} kept",
            xproj_reaped, xproj_kept
        );
    }
    total_deleted += xproj_reaped;
    total_skipped += xproj_kept;

    let (removed_root_reaped, removed_root_kept) = controller
        .reap_removed_project_root_controllers_all_projects(
            controller_config.stale_preparing_controller_after,
            dry_run,
            "gc",
        )?;
    if removed_root_reaped > 0 {
        eprintln!(
            "[gc] controllers: {} removed-root orphaned reaped, {} kept",
            removed_root_reaped, removed_root_kept
        );
    }
    total_deleted += removed_root_reaped;
    total_skipped += removed_root_kept;

    // Clean orphaned supervisor sockets + stale durable registry entries
    let (sock_deleted, sock_kept) = clean_orphaned_sockets(&project_root, dry_run)?;
    if sock_deleted > 0 {
        eprintln!(
            "[gc] sockets: {} dead removed, {} alive kept",
            sock_deleted, sock_kept
        );
    }
    total_deleted += sock_deleted;
    total_skipped += sock_kept;

    // Reap leaked controller-handoff temp sockets (#stuckhandoff2 followup). A
    // handoff creates `.agent-doc/controller-handoff-<pid>-<seq>.sock` and its
    // drop-guard unlinks it on clean rollback/promotion — but a crash or `execve`
    // recycle before the guard runs leaks the file. They accumulate across days
    // (a wedged-editor-IPC smell) and are never covered by the supervisor-socket
    // sweep above (different dir, PID-keyed name, no registry entry). Prune any
    // whose embedded `<pid>` is dead.
    let (handoff_deleted, handoff_kept) = clean_orphaned_handoff_sockets(&agent_doc_dir, dry_run)?;
    if handoff_deleted > 0 {
        eprintln!(
            "[gc] handoff sockets: {} dead removed, {} alive kept",
            handoff_deleted, handoff_kept
        );
    }
    total_deleted += handoff_deleted;
    total_skipped += handoff_kept;

    // Prune accumulated recovery checkpoint tags (pre-auto-run / pre-compact)
    let (tag_deleted, tag_kept) =
        agent_doc_git_io::checkpoint::prune_old_recovery_tags(&project_root, dry_run)?;
    if tag_deleted > 0 {
        eprintln!(
            "[gc] recovery tags: {} old deleted, {} kept",
            tag_deleted, tag_kept
        );
    }
    total_deleted += tag_deleted;
    total_skipped += tag_kept;

    // `#statedbvacuum`: retention pruning frees SQLite pages but never returns
    // them to the filesystem. `gc` is the explicit maintenance step, so this is
    // where the full-file rewrite belongs — never `open_state_db`, which routine
    // RPCs call.
    if !dry_run {
        match agent_doc_sqlite::state_store::reclaim_state_db_free_space(&project_root) {
            Ok(0) => {}
            Ok(reclaimed) => eprintln!(
                "[gc] state.db: reclaimed {:.0} MB of free space",
                reclaimed as f64 / (1024.0 * 1024.0)
            ),
            Err(err) => eprintln!("[gc] warning: state.db reclaim skipped: {err:#}"),
        }
    }

    eprintln!(
        "[gc] Total: {} deleted, {} kept",
        total_deleted, total_skipped
    );

    Ok(GcResult {
        deleted: total_deleted,
        skipped: total_skipped,
    })
}

/// Walk the project to find all markdown documents and compute their hashes.
fn collect_document_hashes(root: &Path) -> Result<HashSet<String>> {
    let mut hashes = HashSet::new();

    // Walk project for .md files (skip .agent-doc/ itself, node_modules, target, .git)
    walk_for_docs(root, &mut hashes)?;

    Ok(hashes)
}

fn walk_for_docs(dir: &Path, hashes: &mut HashSet<String>) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()), // Skip unreadable dirs
    };

    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        // Skip hidden dirs and common large dirs
        if name_str.starts_with('.')
            || name_str == "node_modules"
            || name_str == "target"
            || name_str == "bin"
        {
            continue;
        }

        if path.is_dir() {
            walk_for_docs(&path, hashes)?;
        } else if path.extension().is_some_and(|e| e == "md")
            && let Ok(hash) = agent_doc_fs::document_state_hash(&path)
        {
            hashes.insert(hash);
        }
    }

    Ok(())
}

/// Remove files from `dir` whose hash prefix doesn't match any known document.
fn clean_orphaned_files(
    dir: &Path,
    extensions: &[&str],
    known_hashes: &HashSet<String>,
    dry_run: bool,
) -> Result<(usize, usize)> {
    let mut deleted = 0;
    let mut skipped = 0;

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }

        let file_name = path.file_name().unwrap_or_default().to_string_lossy();

        // Extract hash from filename (e.g., "abc123.md" -> "abc123")
        let hash = extensions
            .iter()
            .find_map(|ext| file_name.strip_suffix(&format!(".{}", ext)))
            .unwrap_or(&file_name);

        if known_hashes.contains(hash) {
            skipped += 1;
        } else {
            if dry_run {
                eprintln!("[gc] would delete: {}", path.display());
            } else {
                let _ = std::fs::remove_file(&path);
            }
            deleted += 1;
        }
    }

    Ok((deleted, skipped))
}

fn clean_orphaned_capture_dirs(
    dir: &Path,
    known_hashes: &HashSet<String>,
    dry_run: bool,
) -> Result<(usize, usize)> {
    let mut deleted = 0;
    let mut kept = 0;

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        let hash = entry.file_name().to_string_lossy().to_string();
        if known_hashes.contains(&hash) {
            kept += 1;
            continue;
        }

        if dry_run {
            eprintln!("[gc] would delete capture ledger: {}", path.display());
        } else {
            let _ = std::fs::remove_dir_all(&path);
        }
        deleted += 1;
    }

    Ok((deleted, kept))
}

/// Clean stale lock files (>1 hour old) from locks/ and crdt/*.lock.
fn clean_stale_locks(agent_doc_dir: &Path, dry_run: bool) -> Result<(usize, usize)> {
    let stale_threshold = Duration::from_secs(3600);
    let mut deleted = 0;
    let mut kept = 0;

    for dir_name in &["locks", "crdt"] {
        let dir = agent_doc_dir.join(dir_name);
        if !dir.is_dir() {
            continue;
        }

        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }

            let is_lock = path.extension().is_some_and(|e| e == "lock");
            if !is_lock {
                continue;
            }

            let is_stale = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .map(|age| age > stale_threshold)
                .unwrap_or(false);

            if is_stale {
                if dry_run {
                    eprintln!("[gc] would delete stale lock: {}", path.display());
                } else {
                    let _ = std::fs::remove_file(&path);
                }
                deleted += 1;
            } else {
                kept += 1;
            }
        }
    }

    Ok((deleted, kept))
}

/// Clean old hook event files (>24 hours old) from hooks/post_write/ and hooks/post_commit/.
fn clean_old_hooks(agent_doc_dir: &Path, dry_run: bool) -> Result<(usize, usize)> {
    let max_age = Duration::from_secs(86400); // 24 hours
    let mut deleted = 0;
    let mut kept = 0;

    for sub in &["hooks/post_write", "hooks/post_commit"] {
        let dir = agent_doc_dir.join(sub);
        if !dir.is_dir() {
            continue;
        }

        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }

            let is_old = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .map(|age| age > max_age)
                .unwrap_or(false);

            if is_old {
                if dry_run {
                    eprintln!("[gc] would delete old hook: {}", path.display());
                } else {
                    let _ = std::fs::remove_file(&path);
                }
                deleted += 1;
            } else {
                kept += 1;
            }
        }
    }

    Ok((deleted, kept))
}

/// Clean stale files from a flat directory based on mtime age.
/// Used for typing indicators, status files, and repair-blocked diagnostics.
fn clean_stale_ephemeral_files(
    dir: &Path,
    max_age: Duration,
    dry_run: bool,
) -> Result<(usize, usize)> {
    if !dir.is_dir() {
        return Ok((0, 0));
    }

    let mut deleted = 0;
    let mut kept = 0;

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }

        let is_stale = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .map(|age| age > max_age)
            .unwrap_or(false);

        if is_stale {
            if dry_run {
                eprintln!("[gc] would delete: {}", path.display());
            } else {
                let _ = std::fs::remove_file(&path);
            }
            deleted += 1;
        } else {
            kept += 1;
        }
    }

    Ok((deleted, kept))
}

/// Check if a process with the given PID is alive.
fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Clean orphaned supervisor sockets and stale durable registry entries.
///
/// For each `.sock` file in `.agent-doc/supervisor/`:
/// 1. Extract session UUID from filename
/// 2. Look up PID in the durable registry — if PID is alive, keep socket
/// 3. If PID is dead or no durable registry entry, try connecting to socket
/// 4. If connect fails: remove socket file + prune durable registry entry
///
/// Also prunes durable registry entries whose PID is dead and socket is gone.
fn clean_orphaned_sockets(project_root: &Path, dry_run: bool) -> Result<(usize, usize)> {
    let supervisor_dir = project_root.join(".agent-doc/supervisor");
    if !supervisor_dir.is_dir() {
        return Ok((0, 0));
    }

    let registry = agent_doc_session_registry_io::load_in(project_root)?;
    let mut deleted = 0;
    let mut kept = 0;
    let mut keys_to_prune: Vec<String> = Vec::new();

    // Phase 1: scan socket files
    for entry in std::fs::read_dir(&supervisor_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "sock") {
            continue;
        }
        let file_name = path.file_name().unwrap_or_default().to_string_lossy();
        let uuid = match file_name.strip_suffix(".sock") {
            Some(u) => u.to_string(),
            None => continue,
        };

        // Check if the session has a live PID in the registry
        let registry_key = registry
            .iter()
            .find_map(|(key, entry)| (entry.session_id == uuid).then(|| key.clone()));
        let pid_is_alive = registry_key
            .as_deref()
            .and_then(|key| registry.get(key))
            .map(|entry| pid_alive(entry.pid))
            .unwrap_or(false);

        if pid_is_alive {
            kept += 1;
            continue;
        }

        // PID is dead or not in registry — try connecting as fallback
        let socket_responds = ipc::is_active(project_root, &uuid);
        if socket_responds {
            kept += 1;
            continue;
        }

        // Socket is dead — remove it
        if dry_run {
            eprintln!("[gc] would delete orphaned socket: {}", path.display());
        } else {
            let _ = std::fs::remove_file(&path);
        }
        deleted += 1;

        // Mark for durable registry pruning if entry exists
        if let Some(key) = registry_key {
            keys_to_prune.push(key);
        }
    }

    // Phase 2: prune durable registry entries for dead sockets
    // Also find entries whose PID is dead and socket doesn't exist
    for (registry_key, entry) in registry.iter() {
        if keys_to_prune.contains(registry_key) {
            continue; // already marked
        }
        let sock_path = ipc::socket_path(project_root, &entry.session_id);
        if !sock_path.exists() && !pid_alive(entry.pid) {
            keys_to_prune.push(registry_key.clone());
            deleted += 1;
            if dry_run {
                eprintln!(
                    "[gc] would prune stale session entry: {} (pid {} dead, no socket)",
                    entry.session_id, entry.pid
                );
            }
        }
    }

    // Apply registry pruning
    if !keys_to_prune.is_empty() && !dry_run {
        let registry_path = agent_doc_session_registry_io::registry_path_in(project_root);
        let lock = agent_doc_session_registry_io::registry_lock::acquire(
            &registry_path,
            "prune stale sessions",
        );
        if let Err(error) = &lock {
            eprintln!("[gc] warning: skipped pruning stale sessions: {error:#}");
        }
        if let Ok(_lock) = lock {
            // Reload under lock to avoid stale reads
            if let Ok(mut reg) = agent_doc_session_registry_io::load_in(project_root) {
                for key in &keys_to_prune {
                    if let Some(entry) = reg.get(key) {
                        eprintln!("[gc] pruning stale session: {}", entry.session_id);
                    }
                    reg.remove(key);
                }
                let _ = agent_doc_session_registry_io::save_in(project_root, &reg);
            }
        }
    }

    Ok((deleted, kept))
}

/// Reap leaked `controller-handoff-<pid>-<seq>.sock` temp sockets whose owning
/// PID is dead (#stuckhandoff2 followup).
///
/// The controller handoff path creates a per-attempt temp socket named
/// `controller-handoff-<pid>-<seq>.sock` directly under `.agent-doc/`; its
/// drop-guard unlinks it on a clean rollback or once the handoff is promoted to
/// the public socket. A crash or `execve` recycle before that guard runs leaks
/// the file, so they pile up across sessions and are never touched by
/// `clean_orphaned_sockets` (that sweep only scans `.agent-doc/supervisor/` and
/// keys on the session registry, not the embedded PID). We only remove a socket
/// whose `<pid>` is no longer live, so a handoff in flight for a running
/// controller is always preserved.
fn clean_orphaned_handoff_sockets(agent_doc_dir: &Path, dry_run: bool) -> Result<(usize, usize)> {
    if !agent_doc_dir.is_dir() {
        return Ok((0, 0));
    }
    let mut deleted = 0;
    let mut kept = 0;
    for entry in std::fs::read_dir(agent_doc_dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_name = match path.file_name() {
            Some(n) => n.to_string_lossy(),
            None => continue,
        };
        // `controller-handoff-<pid>-<seq>.sock`, or its compact
        // `h<pid36><seq36>.sock` form under a long root (`#handoffsockcompact`).
        let Some((pid, _generation)) =
            agent_doc_controller::paths::parse_handoff_socket_file_name(&file_name)
        else {
            continue;
        };
        if pid_alive(pid) {
            kept += 1;
            continue;
        }
        if dry_run {
            eprintln!(
                "[gc] would delete leaked handoff socket: {} (pid {} dead)",
                path.display(),
                pid
            );
        } else {
            let _ = std::fs::remove_file(&path);
        }
        deleted += 1;
    }
    Ok((deleted, kept))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tmux_router::{Registry as SessionRegistry, RegistryEntry as SessionEntry};

    /// GH #135: `agent-doc gc` sweeps expired turn-active leases by age, and a
    /// dry run only counts them.
    #[test]
    fn gc_sweeps_expired_turn_active_leases_and_dry_run_only_counts() {
        use agent_doc_sqlite::state_store::{
            CoordinationLeaseRecord, load_coordination_leases_for_scope_kind_from_db,
            open_state_db, upsert_coordination_lease_in_db,
        };
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let conn = open_state_db(root).unwrap();
        for (pane, heartbeat) in [("%53", now - 292_943), ("%434", now - 144)] {
            upsert_coordination_lease_in_db(
                &conn,
                &CoordinationLeaseRecord {
                    scope_kind: "turn_active".to_string(),
                    scope_id: pane.to_string(),
                    holder: pane.to_string(),
                    holder_pid: None,
                    heartbeat_secs: heartbeat,
                },
            )
            .unwrap();
        }
        let panes = || -> Vec<String> {
            let mut ids: Vec<String> =
                load_coordination_leases_for_scope_kind_from_db(&conn, "turn_active")
                    .unwrap()
                    .into_iter()
                    .map(|lease| lease.scope_id)
                    .collect();
            ids.sort();
            ids
        };

        assert_eq!(sweep_expired_turn_active_leases(root, true), (1, 0));
        assert_eq!(panes(), vec!["%434".to_string(), "%53".to_string()]);
        assert_eq!(sweep_expired_turn_active_leases(root, false), (1, 0));
        assert_eq!(panes(), vec!["%434".to_string()]);
    }

    #[test]
    fn clean_orphaned_handoff_sockets_reaps_dead_pid_keeps_live() {
        // #stuckhandoff2 followup: a crash/execve before the handoff drop-guard
        // runs leaks `controller-handoff-<pid>-<seq>.sock`. The reaper must remove
        // sockets whose embedded PID is dead, keep one owned by a live PID (this
        // test process), and ignore unrelated files.
        let dir = TempDir::new().unwrap();
        let agent_doc_dir = dir.path().join(".agent-doc");
        std::fs::create_dir_all(&agent_doc_dir).unwrap();

        // Dead PID (1 is init, but use a very high unlikely-live pid instead).
        let dead_pid = 4_294_967_294u32; // near u32::MAX — no such process
        let dead = agent_doc_dir.join(format!("controller-handoff-{dead_pid}-9.sock"));
        std::fs::write(&dead, "").unwrap();

        // Live PID — this test process. Must be kept.
        let live_pid = std::process::id();
        let live = agent_doc_dir.join(format!("controller-handoff-{live_pid}-3.sock"));
        std::fs::write(&live, "").unwrap();

        // Unrelated file — must be ignored.
        let other = agent_doc_dir.join("sync.lock");
        std::fs::write(&other, "").unwrap();

        let (deleted, kept) = clean_orphaned_handoff_sockets(&agent_doc_dir, false).unwrap();

        assert_eq!(
            deleted, 1,
            "only the dead-PID handoff socket should be reaped"
        );
        assert_eq!(kept, 1, "the live-PID handoff socket should be kept");
        assert!(!dead.exists(), "dead-PID handoff socket must be removed");
        assert!(live.exists(), "live-PID handoff socket must be preserved");
        assert!(other.exists(), "unrelated files must be ignored");
    }

    /// `#handoffsockcompact`: under a long root the handoff socket uses the
    /// compact `h<pid36><gen36>.sock` name; the reaper must recognise it too, or
    /// a leaked compact socket would never be reclaimed.
    #[test]
    fn clean_orphaned_handoff_sockets_reaps_compact_names() {
        let dir = TempDir::new().unwrap();
        let agent_doc_dir = dir.path().join(".agent-doc");
        std::fs::create_dir_all(&agent_doc_dir).unwrap();
        let compact = |pid: u32, generation: u64| {
            let long_root = std::path::PathBuf::from(format!("/{}", "r".repeat(75)));
            agent_doc_controller::paths::handoff_socket_path(&long_root, pid, generation)
                .file_name()
                .unwrap()
                .to_owned()
        };
        // PID_MAX_LIMIT on Linux; never a live process.
        let dead = agent_doc_dir.join(compact(4_194_304, 9));
        let live = agent_doc_dir.join(compact(std::process::id(), 3));
        assert!(
            dead.file_name().unwrap().to_string_lossy().starts_with('h'),
            "the long root must select the compact form: {}",
            dead.display()
        );
        std::fs::write(&dead, "").unwrap();
        std::fs::write(&live, "").unwrap();
        let unrelated = agent_doc_dir.join("hooks");
        std::fs::create_dir_all(&unrelated).unwrap();

        let (deleted, kept) = clean_orphaned_handoff_sockets(&agent_doc_dir, false).unwrap();

        assert_eq!((deleted, kept), (1, 1));
        assert!(!dead.exists());
        assert!(live.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn gc_removes_orphaned_snapshots() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        // Create .agent-doc structure
        std::fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();
        std::fs::create_dir_all(root.join(".agent-doc/locks")).unwrap();

        // Create a document and its snapshot
        let doc = root.join("test.md");
        std::fs::write(&doc, "# Test\n").unwrap();
        let hash = agent_doc_fs::document_state_hash(&doc).unwrap();
        std::fs::write(
            root.join(format!(".agent-doc/snapshots/{}.md", hash)),
            "snapshot",
        )
        .unwrap();

        // Create an orphaned snapshot (no matching document)
        std::fs::write(
            root.join(".agent-doc/snapshots/orphaned_hash_abc123.md"),
            "orphan",
        )
        .unwrap();

        let result = run(Some(root), false).unwrap();
        assert!(result.deleted >= 1, "should delete orphaned snapshot");
        assert!(result.skipped >= 1, "should keep valid snapshot");
    }

    /// A PID `pid_alive` reports dead. `pid_max` is not a live PID on Linux;
    /// hosts without `/proc` fall back to `u32::MAX`, which also has no `/proc` entry.
    fn dead_test_pid() -> u32 {
        std::fs::read_to_string("/proc/sys/kernel/pid_max")
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            .filter(|pid| !Path::new(&format!("/proc/{pid}")).exists())
            .unwrap_or(u32::MAX)
    }

    fn make_session_entry(session_id: &str, pid: u32) -> SessionEntry {
        SessionEntry {
            pane: "%99999".to_string(),
            pid,
            cwd: "/tmp".to_string(),
            started: "2026-01-01T00:00:00Z".to_string(),
            session_id: session_id.to_string(),
            file: format!("{session_id}.md"),
            window: String::new(),
            supervisor_instance_id: String::new(),
        }
    }

    #[test]
    fn gc_removes_orphaned_socket_with_dead_pid() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let supervisor_dir = root.join(".agent-doc/supervisor");
        std::fs::create_dir_all(&supervisor_dir).unwrap();

        // Create a fake socket file for a dead session
        let uuid = "dead-session-uuid";
        std::fs::write(supervisor_dir.join(format!("{uuid}.sock")), "").unwrap();

        // Register in the durable registry with a dead PID
        let mut reg = SessionRegistry::new();
        reg.insert(uuid.to_string(), make_session_entry(uuid, dead_test_pid()));
        agent_doc_session_registry_io::save_in(root, &reg).unwrap();

        let (deleted, kept) = clean_orphaned_sockets(root, false).unwrap();
        assert_eq!(deleted, 1, "should remove orphaned socket");
        assert_eq!(kept, 0);

        // Socket file should be gone
        assert!(!supervisor_dir.join(format!("{uuid}.sock")).exists());

        // Durable registry entry should be pruned
        let loaded = agent_doc_session_registry_io::load_in(root).unwrap();
        assert!(!loaded.values().any(|entry| entry.session_id == uuid));
    }

    #[test]
    fn gc_keeps_socket_with_live_pid() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let supervisor_dir = root.join(".agent-doc/supervisor");
        std::fs::create_dir_all(&supervisor_dir).unwrap();

        let uuid = "live-session-uuid";
        std::fs::write(supervisor_dir.join(format!("{uuid}.sock")), "").unwrap();

        // Register with current PID (alive)
        let mut reg = SessionRegistry::new();
        reg.insert(
            uuid.to_string(),
            make_session_entry(uuid, std::process::id()),
        );
        agent_doc_session_registry_io::save_in(root, &reg).unwrap();

        let (deleted, kept) = clean_orphaned_sockets(root, false).unwrap();
        assert_eq!(deleted, 0);
        assert_eq!(kept, 1, "should keep socket with live PID");

        // Socket file should still exist
        assert!(supervisor_dir.join(format!("{uuid}.sock")).exists());
    }

    #[test]
    fn gc_removes_socket_without_session_entry() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let supervisor_dir = root.join(".agent-doc/supervisor");
        std::fs::create_dir_all(&supervisor_dir).unwrap();

        // Socket with no durable registry entry and no live listener
        let uuid = "leaked-socket";
        std::fs::write(supervisor_dir.join(format!("{uuid}.sock")), "").unwrap();

        let (deleted, kept) = clean_orphaned_sockets(root, false).unwrap();
        assert_eq!(deleted, 1, "should remove leaked socket");
        assert_eq!(kept, 0);
        assert!(!supervisor_dir.join(format!("{uuid}.sock")).exists());
    }

    #[test]
    fn gc_prunes_session_entry_with_dead_pid_and_no_socket() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc/supervisor")).unwrap();

        // Durable registry entry with dead PID, no socket file
        let uuid = "ghost-session";
        let mut reg = SessionRegistry::new();
        reg.insert(uuid.to_string(), make_session_entry(uuid, dead_test_pid()));
        agent_doc_session_registry_io::save_in(root, &reg).unwrap();

        let (deleted, _kept) = clean_orphaned_sockets(root, false).unwrap();
        assert_eq!(deleted, 1, "should count pruned entry");

        let loaded = agent_doc_session_registry_io::load_in(root).unwrap();
        assert!(!loaded.values().any(|entry| entry.session_id == uuid));
    }

    #[test]
    fn gc_dry_run_does_not_delete_sockets() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let supervisor_dir = root.join(".agent-doc/supervisor");
        std::fs::create_dir_all(&supervisor_dir).unwrap();

        let uuid = "dry-run-test";
        let sock_path = supervisor_dir.join(format!("{uuid}.sock"));
        std::fs::write(&sock_path, "").unwrap();

        let mut reg = SessionRegistry::new();
        reg.insert(uuid.to_string(), make_session_entry(uuid, dead_test_pid()));
        agent_doc_session_registry_io::save_in(root, &reg).unwrap();

        let (deleted, kept) = clean_orphaned_sockets(root, true).unwrap();
        assert_eq!(deleted, 1, "should report would-delete count");
        assert_eq!(kept, 0);

        // But file should still exist
        assert!(sock_path.exists());

        // And the durable registry should be unmodified
        let loaded = agent_doc_session_registry_io::load_in(root).unwrap();
        assert!(loaded.values().any(|entry| entry.session_id == uuid));
    }

    #[test]
    fn gc_removes_stale_typing_indicators() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let typing_dir = root.join(".agent-doc/typing");
        std::fs::create_dir_all(&typing_dir).unwrap();

        // Create a stale indicator (mtime 8 days ago)
        let stale = typing_dir.join("abc123");
        std::fs::write(&stale, "1000000000000").unwrap();
        let old_time = std::time::SystemTime::now() - Duration::from_secs(8 * 86400);
        let _ = filetime::set_file_mtime(&stale, filetime::FileTime::from_system_time(old_time));

        // Create a fresh indicator
        let fresh = typing_dir.join("def456");
        std::fs::write(&fresh, "9999999999999").unwrap();

        let result = run(Some(root), false).unwrap();
        assert!(result.deleted >= 1);
        assert!(!stale.exists(), "stale typing indicator should be removed");
        assert!(fresh.exists(), "fresh typing indicator should be kept");
    }

    #[test]
    fn gc_removes_old_repair_blocked() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let rb_dir = root.join(".agent-doc/repair-blocked");
        std::fs::create_dir_all(&rb_dir).unwrap();

        let stale = rb_dir.join("abc123-1000000000.json");
        std::fs::write(&stale, r#"{"reason":"test"}"#).unwrap();
        let old_time = std::time::SystemTime::now() - Duration::from_secs(8 * 86400);
        let _ = filetime::set_file_mtime(&stale, filetime::FileTime::from_system_time(old_time));

        let fresh = rb_dir.join("def456-9999999999.json");
        std::fs::write(&fresh, r#"{"reason":"recent"}"#).unwrap();

        let result = run(Some(root), false).unwrap();
        assert!(result.deleted >= 1);
        assert!(!stale.exists(), "old repair-blocked should be removed");
        assert!(fresh.exists(), "recent repair-blocked should be kept");
    }

    #[test]
    fn gc_removes_old_codex_blocked_stop_diagnostics() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let blocked_dir = root.join(".agent-doc/codex-hooks/blocked-stop");
        std::fs::create_dir_all(&blocked_dir).unwrap();

        let stale = blocked_dir.join("abc123-1000000000.json");
        std::fs::write(&stale, r#"{"kind":"blocked_replay_payload"}"#).unwrap();
        let old_time = std::time::SystemTime::now() - Duration::from_secs(8 * 86400);
        let _ = filetime::set_file_mtime(&stale, filetime::FileTime::from_system_time(old_time));

        let fresh = blocked_dir.join("def456-9999999999.json");
        std::fs::write(&fresh, r#"{"kind":"blocked_replay_payload"}"#).unwrap();

        let result = run(Some(root), false).unwrap();
        assert!(result.deleted >= 1);
        assert!(
            !stale.exists(),
            "old blocked-stop diagnostic should be removed"
        );
        assert!(
            fresh.exists(),
            "recent blocked-stop diagnostic should be kept"
        );
    }

    #[test]
    fn gc_removes_stale_status_files() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let status_dir = root.join(".agent-doc/status");
        std::fs::create_dir_all(&status_dir).unwrap();

        let stale = status_dir.join("abc123");
        std::fs::write(&stale, "generating").unwrap();
        let old_time = std::time::SystemTime::now() - Duration::from_secs(2 * 86400);
        let _ = filetime::set_file_mtime(&stale, filetime::FileTime::from_system_time(old_time));

        let fresh = status_dir.join("def456");
        std::fs::write(&fresh, "writing").unwrap();

        let result = run(Some(root), false).unwrap();
        assert!(result.deleted >= 1);
        assert!(!stale.exists(), "stale status file should be removed");
        assert!(fresh.exists(), "fresh status file should be kept");
    }

    #[test]
    fn gc_dry_run_preserves_ephemeral_files() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let typing_dir = root.join(".agent-doc/typing");
        std::fs::create_dir_all(&typing_dir).unwrap();

        let stale = typing_dir.join("abc123");
        std::fs::write(&stale, "1000000000000").unwrap();
        let old_time = std::time::SystemTime::now() - Duration::from_secs(8 * 86400);
        let _ = filetime::set_file_mtime(&stale, filetime::FileTime::from_system_time(old_time));

        let result = run(Some(root), true).unwrap();
        assert!(result.deleted >= 1, "dry run reports would-delete count");
        assert!(stale.exists(), "dry run should not actually delete");
    }

    #[test]
    fn gc_no_supervisor_dir_returns_zero() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        // No supervisor/ dir

        let (deleted, kept) = clean_orphaned_sockets(root, false).unwrap();
        assert_eq!(deleted, 0);
        assert_eq!(kept, 0);
    }

    #[test]
    fn gc_mixed_live_and_dead_sockets() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let supervisor_dir = root.join(".agent-doc/supervisor");
        std::fs::create_dir_all(&supervisor_dir).unwrap();

        let live_uuid = "live-session";
        let dead_uuid = "dead-session";

        std::fs::write(supervisor_dir.join(format!("{live_uuid}.sock")), "").unwrap();
        std::fs::write(supervisor_dir.join(format!("{dead_uuid}.sock")), "").unwrap();

        let mut reg = SessionRegistry::new();
        reg.insert(
            live_uuid.to_string(),
            make_session_entry(live_uuid, std::process::id()),
        );
        reg.insert(
            dead_uuid.to_string(),
            make_session_entry(dead_uuid, dead_test_pid()),
        );
        agent_doc_session_registry_io::save_in(root, &reg).unwrap();

        let (deleted, kept) = clean_orphaned_sockets(root, false).unwrap();
        assert_eq!(deleted, 1, "dead socket removed");
        assert_eq!(kept, 1, "live socket kept");

        assert!(supervisor_dir.join(format!("{live_uuid}.sock")).exists());
        assert!(!supervisor_dir.join(format!("{dead_uuid}.sock")).exists());

        let loaded = agent_doc_session_registry_io::load_in(root).unwrap();
        assert!(loaded.values().any(|entry| entry.session_id == live_uuid));
        assert!(!loaded.values().any(|entry| entry.session_id == dead_uuid));
    }
}
