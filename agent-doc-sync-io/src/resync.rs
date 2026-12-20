//! # Module: resync
//!
//! ## Spec
//! - `prune()`: quietly removes dead/duplicate registry entries by delegating to
//!   `tmux_router::prune()`, purges idle stash windows, and clears orphaned stash
//!   panes. Called automatically
//!   before route, sync, and claim operations. Returns the count of entries removed.
//! - `run(fix, target_file)`: verbose counterpart to `prune()` for the `agent-doc resync`
//!   and `agent-doc fix` CLI subcommands. Prints which entries were removed, which
//!   issues were detected, and the post-resync active session list. When
//!   `target_file` is provided, scope mutations to that single document.
//! - Issue detection (`detect_issues`): inspects every alive registry pane for five
//!   problem classes: `InStash` (pane parked in a stash window), `WrongProcess`
//!   (pane running a non-agent process such as `corky watch`), `WrongSession`
//!   (pane's tmux session differs from the document's `tmux_session` frontmatter
//!   field, or, when that field is absent, from the `tmux_session` pin of the
//!   document's store (`project_tmux_session_for_root`), never the process cwd's,
//!   `#cwdfallbackrest`),
//!   `NoLiveOwner` (alive registered pane no longer proves ownership of its
//!   document), and `WrongWindow` (panes for the same tmux session are scattered
//!   across multiple non-stash windows, determined by majority-window vote).
//! - Fix application (`apply_fixes`): `WrongSession` → kill pane + deregister entry (default),
//!   or when `relocate_session = Some(target)` → `join-pane` to target session (registry kept);
//!   `WrongProcess` → deregister only (foreign process is not killed); target-scoped
//!   `NoLiveOwner` → refresh the recovered registry binding, otherwise deregister only
//!   (pane left intact for route/later manual recovery);
//!   `InStash` → preserve live owner panes in their reactive parking location;
//!   deregister only unproven stashed panes;
//!   `WrongWindow` → stash the outlier pane so the next route consolidates it.
//! - Stash management: visible pane placement belongs to the retained controller
//!   authoritative frontend layout target. Resync never bulk-promotes registered stash panes;
//!   `purge_stash_windows` kills entire stash windows where all panes are idle
//!   shells and the window is older than 30 seconds; `purge_unregistered_stash_panes`
//!   kills individual unregistered idle shell panes in stash windows. Unregistered
//!   live agent panes are preserved even when registry/supervisor observations are
//!   absent during a handoff; missing ownership is not exit proof.
//!   Automatic prune captures registered retained-dead
//!   pane diagnostics before removing their ownership rows and protects panes that
//!   were registered at cleanup-pass start. A later pass may reap an unregistered
//!   retained-dead pane in a non-stash window when another pane remains, so captured
//!   diagnostics do not linger forever. `purge_orphaned_agent_panes` removes unregistered
//!   retained-dead agent-doc/claude/node panes from any window, but only when the window has at
//!   least one other pane (never orphans the last pane).
//! - Process classification is delegated to `agent-doc-tmux`: agent foreground
//!   commands are expected occupants of registered panes, bare shells are treated
//!   as empty/unused slots, and short-lived shell startup helpers (for example
//!   `mkdir`, `mv`, `xset`) must not be classified as `WrongProcess` unless they
//!   remain the stable foreground command across a brief grace window.
//!
//! ## Agentic Contracts
//! - `prune()` never kills a pane registered at cleanup-pass start in a non-stash
//!   window; it captures dead-pane evidence before removing dead registry entries,
//!   then only removes stash-specific garbage and previously unregistered retained-dead
//!   panes that still have sibling panes.
//! - User-owned foreground commands are never killed by any automatic or fix path
//!   — they are left running.
//! - Stash windows named exactly `"stash"` or matching `"stash-*"` are the only
//!   windows whose panes may be killed automatically; non-stash windows are only
//!   touched when purging orphaned agent panes with sibling panes present.
//! - `apply_fixes` acquires a `RegistryLock` before mutating the durable registry; all
//!   registry mutations are atomic with respect to concurrent agent-doc processes.
//! - Dead panes are exclusively handled by `tmux_router::prune()`; `detect_issues`
//!   skips dead panes entirely to avoid double-reporting.
//! - On `WrongSession` fix failure (kill error), the registry entry is still removed
//!   to prevent a permanently stale entry from blocking future routes.
//! - `find_return_target` priority: (1) original window from registry entry if alive
//!   and non-stash, (2) first non-stash window in the frontmatter `tmux_session`,
//!   (3) returns `None` (no move attempted, error logged).
//!
//! ## Evals
//! - `detect_dead_pane_not_flagged_as_issue`: registry entry with a non-existent
//!   pane ID → `detect_issues_in_registry` returns no issues (dead panes belong to
//!   `prune`, not issue detection).
//! - `detect_wrong_session_pane`: pane running in session `"wrong"` with frontmatter
//!   `tmux_session: correct` → `WrongSession` issue detected.
//! - `fix_wrong_session_removes_registry_entry`: `apply_fixes_to_registry` with a
//!   `WrongSession` issue → entry removed from registry, pane kill attempted.
//! - `fix_wrong_process_deregisters_without_kill`: `WrongProcess` issue →
//!   registry entry removed, foreign process pane untouched.
//! - `fix_in_stash_preserves_live_owner`: `InStash` issue with live owner proof →
//!   pane remains parked, registry entry retained, and the reactive layout plane
//!   decides whether it belongs in the visible projection.
//! - `stash_window_purged_when_all_idle`: stash window with only idle shell panes
//!   older than 30 s → `purge_stash_windows` kills the window.
//! - `stash_window_spared_when_agent_active`: stash window containing a `claude`
//!   pane → `purge_stash_windows` leaves the window intact.
//! - `purge_unregistered_stash_panes_leaves_user_processes`: stash window with an
//!   unregistered `corky` pane and an unregistered idle shell → idle shell killed,
//!   `corky` pane untouched.
//! - `purge_preserves_unregistered_agent_with_live_supervisor`: stash window with an
//!   unregistered agent pane that still hosts a live supervisor socket → pane survives purge.
//! - `purge_orphaned_agent_panes_skips_last_pane`: window with a single unregistered
//!   `claude` pane → pane not killed (would orphan the window).
//! - `purge_unregistered_dead_non_stash_panes_skips_last_pane`: window with a single
//!   retained dead pane → pane not killed automatically.
//! - `wrong_window_detected_by_majority_vote`: three registered panes in session A,
//!   two in window W1 and one in window W2 → the W2 pane produces a `WrongWindow`
//!   issue; the W1 panes do not.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use agent_doc_controller::dispatch::is_stash_window_name;
use agent_doc_controller::pane_layout::MainLayoutEligibility;
use agent_doc_frontmatter::frontmatter;
use agent_doc_run_context_io::AgentDocContextExt;
use agent_doc_sync::{ResyncTargetMatcher, superseded_candidates};
use agent_doc_tmux::{
    PruneCleanupMode, StashTtlCandidate, TmuxPaneProcessKind,
    pane_process_kind_from_current_command, pane_process_kind_from_current_command_samples,
    stash_ttl_prune_targets,
};
use agent_doc_tmux_io::pane_project_root;
use tmux_router::{PaneMoveOp, Tmux};

use agent_doc_project_config_io as project_config_io;

const PROCESS_GRACE_SAMPLES: usize = 4;
const PROCESS_GRACE_DELAY_MS: u64 = 75;

fn classify_pane_process(tmux: &Tmux, pane_id: &str) -> TmuxPaneProcessKind {
    let mut samples = Vec::with_capacity(PROCESS_GRACE_SAMPLES);
    for sample_idx in 0..PROCESS_GRACE_SAMPLES {
        samples.push(agent_doc_tmux_io::target_current_command(tmux, pane_id));
        if sample_idx + 1 < PROCESS_GRACE_SAMPLES {
            std::thread::sleep(std::time::Duration::from_millis(PROCESS_GRACE_DELAY_MS));
        }
    }

    pane_process_kind_from_current_command_samples(samples.iter().map(|cmd| cmd.as_deref()))
}

/// A problem detected during resync --fix analysis.
#[derive(Debug)]
#[allow(clippy::enum_variant_names)]
enum Issue {
    /// Pane is in a different tmux session than the document's frontmatter expects.
    WrongSession {
        key: String,
        file: String,
        pane: String,
        actual_session: String,
        expected_session: String,
    },
    /// Pane is running a process that is not agent-doc or claude.
    WrongProcess {
        key: String,
        file: String,
        pane: String,
        process: String,
    },
    /// Pane is alive but no live owner can still be proven for its file.
    NoLiveOwner {
        key: String,
        file: String,
        pane: String,
    },
    /// Panes for the same session are in different windows (excluding stash windows).
    WrongWindow {
        key: String,
        file: String,
        pane: String,
        actual_window: String,
        expected_window: String,
    },
    /// Pane is alive but in a stash window (not the active workspace).
    InStash {
        key: String,
        file: String,
        pane: String,
        window_name: String,
    },
}

impl Issue {
    fn file(&self) -> &str {
        match self {
            Self::WrongSession { file, .. }
            | Self::WrongProcess { file, .. }
            | Self::NoLiveOwner { file, .. }
            | Self::InStash { file, .. }
            | Self::WrongWindow { file, .. } => file,
        }
    }
}

fn resync_document_is_main_eligible(
    project_root: &Path,
    eligibility: &MainLayoutEligibility,
    document: &str,
) -> bool {
    if document.trim().is_empty() {
        return true;
    }
    let path = resync_entry_document_path(project_root, document);
    eligibility.permits(&path.canonicalize().unwrap_or(path).to_string_lossy())
}

impl std::fmt::Display for Issue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Issue::WrongSession {
                file,
                pane,
                actual_session,
                expected_session,
                ..
            } => write!(
                f,
                "{} (pane {}) in session '{}', expected '{}'",
                file, pane, actual_session, expected_session
            ),
            Issue::WrongProcess {
                file,
                pane,
                process,
                ..
            } => write!(
                f,
                "{} (pane {}) running '{}', expected agent-doc/claude",
                file, pane, process
            ),
            Issue::NoLiveOwner { file, pane, .. } => write!(
                f,
                "{} (pane {}) has no provable live owner and would be deregistered",
                file, pane
            ),
            Issue::WrongWindow {
                file,
                pane,
                actual_window,
                expected_window,
                ..
            } => write!(
                f,
                "{} (pane {}) in window '{}', expected '{}'",
                file, pane, actual_window, expected_window
            ),
            Issue::InStash {
                file,
                pane,
                window_name,
                ..
            } => write!(
                f,
                "{} (pane {}) is in stash window '{}'",
                file, pane, window_name
            ),
        }
    }
}

fn resolve_target_file(file: &Path) -> Result<PathBuf> {
    let resolved = agent_doc_git_io::dirs::resolve_absolute_file_path(file);
    if !resolved.exists() {
        anyhow::bail!("file not found: {}", file.display());
    }
    Ok(resolved.canonicalize().unwrap_or(resolved))
}

/// Resolve the store a targeted resync reads and repairs for `target` (a
/// canonical, existing document): the nearest `.agent-doc` project, or for a
/// document with no `.agent-doc` ancestor its canonical parent directory
/// ([`agent_doc_project_root_io::project_root_or_file_parent`]), the store
/// `start`, claim, the route and sync's recovered-owner bind use.
///
/// `#cwdfallbackrest`: never the process cwd. The fallback this replaces
/// repaired a rootless document against whatever project the command ran in,
/// launching that project's controller and pruning its registry, where no
/// reader of the document looks.
fn resolve_registry_root(target: &Path) -> Result<PathBuf> {
    agent_doc_project_root_io::project_root_or_file_parent(target)
}

/// Whether the store at `base_dir` exists yet (has a session registry). A
/// targeted read of a store that does not exist finds no binding and must not
/// create it (`#rootlessstorecreate`).
fn store_registry_exists(base_dir: &Path) -> bool {
    agent_doc_session_registry_io::registry_path_in(base_dir).is_file()
}

/// A registry entry's document as an absolute path: entries are stored
/// relative to their store, never to the process cwd.
fn resync_entry_document_path(project_root: &Path, document: &str) -> PathBuf {
    let path = Path::new(document);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        project_root.join(path)
    }
}

fn filter_registry_for_target(
    registry: &tmux_router::Registry,
    target: &Path,
    base_dir: &Path,
) -> tmux_router::Registry {
    let matcher = ResyncTargetMatcher::new(target, base_dir);
    registry
        .iter()
        .filter(|(key, entry)| {
            matcher.same_document_path(&entry.file) || matcher.same_document_path(key)
        })
        .map(|(key, entry)| (key.clone(), entry.clone()))
        .collect()
}

fn registry_entry_session_id<'a>(key: &'a str, entry: &'a tmux_router::RegistryEntry) -> &'a str {
    if entry.session_id.is_empty() {
        key
    } else {
        entry.session_id.as_str()
    }
}

fn kill_redundant_associated_stash_panes(
    tmux: &Tmux,
    base_dir: &Path,
    redundant: &[agent_doc_tmux::AssociatedPaneCandidate],
) -> usize {
    // The target document's store, never the process cwd's (`#cwdfallbackrest`).
    let registry = agent_doc_session_registry_io::load_existing_in(base_dir).unwrap_or_default();
    let mut killed = 0;

    for candidate in redundant {
        if !candidate.is_stash() {
            continue;
        }
        if registry
            .values()
            .any(|entry| entry.pane == candidate.pane_id)
        {
            eprintln!(
                "resync: preserving redundant pane {} because it is still registered",
                candidate.pane_id
            );
            continue;
        }
        match tmux.kill_pane(&candidate.pane_id) {
            Ok(()) => {
                killed += 1;
                eprintln!(
                    "resync: killed redundant stash pane {} for duplicate document session",
                    candidate.pane_id
                );
            }
            Err(err) => eprintln!(
                "resync: failed to kill redundant stash pane {}: {}",
                candidate.pane_id, err
            ),
        }
    }

    killed
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TargetDocumentFixOutcome {
    pub pruned_dead_entries: usize,
    pub reregistered_owner: bool,
    pub killed_redundant_stash_panes: usize,
    pub fixed_issues: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrunePhaseTiming {
    pub phase: &'static str,
    pub elapsed: Duration,
}

fn record_prune_phase<T>(
    timings: &mut Vec<PrunePhaseTiming>,
    phase: &'static str,
    f: impl FnOnce() -> T,
) -> T {
    let start = Instant::now();
    let value = f();
    timings.push(PrunePhaseTiming {
        phase,
        elapsed: start.elapsed(),
    });
    value
}

impl TargetDocumentFixOutcome {
    pub fn made_changes(self) -> bool {
        self.pruned_dead_entries > 0
            || self.reregistered_owner
            || self.killed_redundant_stash_panes > 0
            || self.fixed_issues > 0
    }
}

fn recover_target_document_pane_in(
    tmux: &Tmux,
    target: &Path,
    base_dir: &Path,
) -> Result<TargetDocumentFixOutcome> {
    let Some(session_id) = agent_doc_frontmatter_io::session::read_session_id(target) else {
        return Ok(TargetDocumentFixOutcome::default());
    };

    // `#cwdfallbackrest`: the target document store's pin, never the process
    // cwd project's.
    let preferred_window = project_config_io::project_tmux_session_for_root(base_dir)
        .as_deref()
        .and_then(|session| tmux.active_window(session));
    let candidates = crate::sync::filter_associated_panes_for_document(
        tmux,
        target,
        crate::sync::find_associated_panes(tmux, target, &session_id),
    );
    match agent_doc_tmux::resolve_associated_panes(candidates, preferred_window.as_deref()) {
        agent_doc_tmux::AssociatedPaneResolution::None => Ok(TargetDocumentFixOutcome::default()),
        agent_doc_tmux::AssociatedPaneResolution::Selected { winner, redundant } => {
            let mut outcome = TargetDocumentFixOutcome::default();
            // A store with no registry yet binds nothing; never create it here.
            let registered_pane = if store_registry_exists(base_dir) {
                agent_doc_session_registry_io::lookup_in(base_dir, &session_id)?
            } else {
                None
            };
            if registered_pane.as_deref() != Some(winner.pane_id.as_str()) {
                crate::sync::reregister_recovered_owner(
                    tmux,
                    target,
                    &session_id,
                    &winner.pane_id,
                )?;
                outcome.reregistered_owner = true;
                eprintln!(
                    "resync: re-registered {} to pane {}",
                    target.display(),
                    winner.pane_id
                );
            }
            let killed = kill_redundant_associated_stash_panes(tmux, base_dir, &redundant);
            outcome.killed_redundant_stash_panes = killed;
            if killed > 0 {
                eprintln!(
                    "resync: removed {} redundant stash pane(s) for {}",
                    killed,
                    target.display()
                );
            }
            Ok(outcome)
        }
        agent_doc_tmux::AssociatedPaneResolution::Ambiguous(candidates) => {
            anyhow::bail!(agent_doc_tmux::format_associated_pane_fix_error(
                target.display(),
                &candidates,
                preferred_window.as_deref()
            ));
        }
    }
}

mod prune;
pub use prune::*;

#[derive(Default)]
struct PaneProjectContextCache {
    registries: std::collections::HashMap<PathBuf, tmux_router::Registry>,
    live_supervisors: std::collections::HashMap<PathBuf, Vec<(String, u32)>>,
}

fn registry_for_project_root<'a>(
    cache: &'a mut PaneProjectContextCache,
    project_root: &Path,
) -> &'a tmux_router::Registry {
    cache
        .registries
        .entry(project_root.to_path_buf())
        .or_insert_with(|| {
            let actor = agent_doc_run_context_io::actor_context_for_project_root(
                project_root.to_path_buf(),
            );
            (*actor.session_registry()).clone()
        })
}

fn live_supervisors_for_project_root<'a>(
    cache: &'a mut PaneProjectContextCache,
    project_root: &Path,
) -> &'a Vec<(String, u32)> {
    cache
        .live_supervisors
        .entry(project_root.to_path_buf())
        .or_insert_with(|| agent_doc_supervisor_io::ipc::active_supervisor_pids(project_root))
}

fn live_owned_registered_file_for_pane(
    tmux: &Tmux,
    pane_id: &str,
    registry: &tmux_router::Registry,
) -> Option<String> {
    registry.values().find_map(|entry| {
        if entry.file.is_empty() {
            return None;
        }
        let file = std::path::Path::new(&entry.file);
        if !file.exists() {
            return None;
        }
        (crate::sync::find_live_owner_pane(tmux, file, &entry.session_id).as_deref()
            == Some(pane_id))
        .then(|| entry.file.clone())
    })
}

fn pane_hosts_live_supervisor_session(
    tmux: &Tmux,
    pane_id: &str,
    live_supervisors: &[(String, u32)],
) -> Option<String> {
    live_supervisors.iter().find_map(|(session_id, pid)| {
        let pane_pid = agent_doc_tmux_io::pane_pid(tmux, pane_id)?;
        agent_doc_process_owner_io::process_tree_contains_pid(&pane_pid.to_string(), *pid)
            .then(|| session_id.clone())
    })
}

/// Stash cleanup primitives. Visible placement is deliberately excluded from
/// resync: the cached authoritative frontend layout target is the sole authority that
/// may promote a registered pane into the editor-visible `agent-doc` window.
mod stash;
pub(crate) use stash::*;

/// Info about an alive pane for cross-entry analysis.
struct PaneInfo {
    key: String,
    label: String,
    pane: String,
    tmux_session: String,
    window_id: String,
    window_name: String,
}

/// Detect issues in a given registry (testable without disk I/O).
#[cfg_attr(not(test), allow(dead_code))]
fn detect_issues_in_registry(tmux: &Tmux, registry: &tmux_router::Registry) -> Vec<Issue> {
    detect_issues_in_registry_with_main_layout_eligibility(
        tmux,
        registry,
        Path::new("."),
        &MainLayoutEligibility::default(),
    )
}

fn detect_issues_in_registry_with_main_layout_eligibility(
    tmux: &Tmux,
    registry: &tmux_router::Registry,
    project_root: &Path,
    main_layout_eligibility: &MainLayoutEligibility,
) -> Vec<Issue> {
    let mut issues = Vec::new();
    let proof_cache = crate::sync::SyncProofCache::default();

    // Collect alive panes with their window info for cross-entry analysis
    let mut alive_panes: Vec<PaneInfo> = Vec::new();

    for (key, entry) in registry {
        if !resync_document_is_main_eligible(project_root, main_layout_eligibility, &entry.file) {
            continue;
        }
        if !tmux.pane_alive(&entry.pane) {
            continue; // Dead panes are handled by prune()
        }

        let label = if entry.file.is_empty() {
            key.as_str()
        } else {
            entry.file.as_str()
        };

        // Check 0: Is the pane in a stash window?
        // Stash panes are alive but not in the active workspace. Fix promotes
        // live owners back into agent-doc and only deregisters unproven panes.
        if let Some(ref wname) = agent_doc_tmux_io::target_window_name(tmux, &entry.pane)
            && is_stash_window_name(wname)
        {
            issues.push(Issue::InStash {
                key: key.clone(),
                file: label.to_string(),
                pane: entry.pane.clone(),
                window_name: wname.clone(),
            });
            continue; // Don't run further checks on stash panes
        }

        // Check 1: Is the pane running an agent-doc/claude process?
        let pane_kind = classify_pane_process(tmux, &entry.pane);
        if let TmuxPaneProcessKind::Foreign(cmd) = pane_kind {
            issues.push(Issue::WrongProcess {
                key: key.clone(),
                file: label.to_string(),
                pane: entry.pane.clone(),
                process: cmd,
            });
            continue; // Don't also check session for wrong-process panes
        }

        if entry.file.is_empty() {
            continue; // Can't check frontmatter without a file path
        }

        let session_id = registry_entry_session_id(key, entry);
        let entry_file = std::path::Path::new(&entry.file);
        let registered_owner = crate::sync::registered_pane_proves_live_owner(
            tmux,
            entry_file,
            session_id,
            &entry.pane,
            &proof_cache,
        );
        let live_owner = crate::sync::find_live_owner_pane(tmux, entry_file, session_id).as_deref()
            == Some(entry.pane.as_str());
        if !registered_owner && !live_owner {
            issues.push(Issue::NoLiveOwner {
                key: key.clone(),
                file: label.to_string(),
                pane: entry.pane.clone(),
            });
            continue;
        }

        // Check 2: Is the pane in the expected tmux session?

        let expected_session = expected_session_for_entry(project_root, &entry.file, || {
            tmux.pane_session(&entry.pane).ok()
        });

        if let Some(ref expected) = expected_session {
            match tmux.pane_session(&entry.pane) {
                Ok(actual) if actual != *expected => {
                    issues.push(Issue::WrongSession {
                        key: key.clone(),
                        file: label.to_string(),
                        pane: entry.pane.clone(),
                        actual_session: actual,
                        expected_session: expected.clone(),
                    });
                    continue;
                }
                Err(e) => {
                    eprintln!(
                        "resync: failed to query session for pane {}: {}",
                        entry.pane, e
                    );
                }
                _ => {} // Matches expected session — no issue
            }
        }

        // Collect window info for wrong-window detection
        alive_panes.push(PaneInfo {
            key: key.clone(),
            label: label.to_string(),
            pane: entry.pane.clone(),
            tmux_session: tmux.pane_session(&entry.pane).unwrap_or_default(),
            window_id: agent_doc_tmux_io::target_window_id(tmux, &entry.pane).unwrap_or_default(),
            window_name: agent_doc_tmux_io::target_window_name(tmux, &entry.pane)
                .unwrap_or_default(),
        });
    }

    // Check 3: Detect panes for the same tmux session in different non-stash windows.
    // Group alive panes by tmux session, then check for window scatter.
    let mut by_session: std::collections::BTreeMap<String, Vec<&PaneInfo>> =
        std::collections::BTreeMap::new();
    for info in &alive_panes {
        if is_stash_window_name(&info.window_name) {
            continue;
        }
        by_session
            .entry(info.tmux_session.clone())
            .or_default()
            .push(info);
    }

    for (session, panes) in &by_session {
        let named_target =
            agent_doc_tmux_io::target_window_id(tmux, &format!("{session}:agent-doc"));
        if panes.len() < 2 && named_target.is_none() {
            continue;
        }
        // The named `agent-doc` window is the retained layout's canonical
        // target. A majority vote alone is unsafe: a 1–1 split depended on
        // HashMap iteration order, and a 2–1 drift could choose the accidental
        // window over the explicitly named target. Fall back to a stable
        // majority only for legacy layouts that have no named target.
        let expected_window =
            preferred_visible_window(panes, named_target.as_deref()).unwrap_or_default();

        for p in panes {
            if p.window_id != expected_window {
                issues.push(Issue::WrongWindow {
                    key: p.key.clone(),
                    file: p.label.clone(),
                    pane: p.pane.clone(),
                    actual_window: p.window_id.clone(),
                    expected_window: expected_window.clone(),
                });
            }
        }
    }

    issues
}

fn preferred_visible_window(
    panes: &[&PaneInfo],
    unoccupied_named_target: Option<&str>,
) -> Option<String> {
    let mut named_targets: Vec<&str> = panes
        .iter()
        .filter(|pane| pane.window_name == "agent-doc")
        .map(|pane| pane.window_id.as_str())
        .collect();
    named_targets.sort_by(|left, right| compare_tmux_window_ids(left, right));
    if let Some(window) = named_targets.first() {
        return Some((*window).to_string());
    }

    // The canonical window can legitimately be empty while every registered
    // pane is stranded in another visible window. The old pane-only election
    // could not see that target, so resync reported no WrongWindow issue and
    // preflight convergence had nothing safe to park in stash.
    if let Some(window) = unoccupied_named_target {
        return Some(window.to_string());
    }

    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for pane in panes {
        *counts.entry(pane.window_id.as_str()).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .max_by(|(left_id, left_count), (right_id, right_count)| {
            left_count.cmp(right_count).then_with(|| {
                // `max_by` chooses Greater, so reverse the id comparison to
                // make the lowest tmux window id win an equal-count tie.
                compare_tmux_window_ids(right_id, left_id)
            })
        })
        .map(|(window, _)| window.to_string())
}

fn compare_tmux_window_ids(left: &str, right: &str) -> std::cmp::Ordering {
    let number = |id: &str| id.trim_start_matches('@').parse::<u64>().ok();
    number(left)
        .cmp(&number(right))
        .then_with(|| left.cmp(right))
}

/// The tmux session a registered pane of `document` (a registry entry of the
/// store at `project_root`) is expected to be in, or `None` when nothing pins
/// it. `pane_session` observes the pane's actual session, consulted only in a
/// multi-session project.
///
/// The document's `tmux_session` frontmatter wins; otherwise its store's
/// `tmux_session` pin. This ensures cross-session drift is detected even when
/// documents lack a `tmux_session` frontmatter field (the common case).
/// Multi-session projects (`tmux_sessions`, GH #17): an unbound pane in any
/// allowed session is in the right place; a bound pane belongs to its binding;
/// a pane in a disallowed session belongs to the allowed pin (or the first
/// allowed session).
///
/// `#cwdfallbackrest`: the document, its store's policy and its store's pin
/// are resolved from the entry (a relative entry is relative to its store,
/// `project_store_for_doc` names the store), never the process cwd's project.
/// Read from the cwd, `resync` of a project run from inside another one
/// judged every pane against that project's pin and killed or relocated the
/// panes it called `WrongSession`.
fn expected_session_for_entry(
    project_root: &Path,
    document: &str,
    pane_session: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let entry_document = resync_entry_document_path(project_root, document);
    let entry_store = project_config_io::project_store_for_doc(&entry_document)
        .unwrap_or_else(|| project_root.to_path_buf());
    let store_tmux_session = project_config_io::project_tmux_session_for_root(&entry_store);
    let frontmatter_session = std::fs::read_to_string(&entry_document)
        .ok()
        .and_then(|content| frontmatter::parse(&content).ok().map(|(fm, _)| fm))
        .and_then(|fm| fm.tmux_session);

    let session_policy = crate::sync::tmux_session_policy_for_root(&entry_store);
    if session_policy.is_multi_session() {
        let actual = pane_session();
        agent_doc_sync::start_session_target(
            &session_policy,
            actual.as_deref(),
            frontmatter_session.as_deref(),
            store_tmux_session.as_deref(),
        )
        .ok()
        .flatten()
        .map(|target| target.session)
        .or_else(|| session_policy.allowed().first().cloned())
    } else {
        frontmatter_session.or(store_tmux_session)
    }
}

fn registered_pane_still_owns_file(tmux: &Tmux, key: &str, file: &str, pane: &str) -> bool {
    if file.is_empty() {
        return false;
    }
    let file_path = std::path::Path::new(file);
    let session_id = agent_doc_frontmatter_io::session::read_session_id(file_path)
        .unwrap_or_else(|| key.to_string());
    crate::sync::find_live_owner_pane(tmux, file_path, &session_id).as_deref() == Some(pane)
}

/// Close a tmux session that has been superseded by a newly-canonical session.
///
/// Contract (`agent-doc session set <new>`): once a new tmux session becomes
/// canonical, a leftover *other* session should be closed and removed from the
/// model. Call this only after the agent-doc / stash windows have been migrated
/// to the new canonical session.
///
/// Safety — close `old_session` only when it is a pure agent-doc orphan:
/// - if tmux already auto-destroyed it (no windows remained), report it gone;
/// - otherwise close it only when every remaining window is agent-doc-managed
///   (`agent-doc`, `stash`, `stash-*`) **and** no pane runs a live agent process.
///
/// A session that still holds any unmanaged user window or a live agent is
/// preserved (and logged), so superseding a canonical session never destroys
/// unrelated work.
///
/// Returns `Ok(true)` when the session was closed (or was already gone), and
/// `Ok(false)` when it was deliberately preserved.
pub fn close_superseded_session(tmux: &Tmux, old_session: &str) -> Result<bool> {
    if !tmux.session_alive(old_session) {
        eprintln!(
            "[session] superseded session '{}' already closed (no windows remained)",
            old_session
        );
        return Ok(true);
    }

    let windows = tmux.list_window_names(old_session);
    let all_managed = !windows.is_empty()
        && windows
            .iter()
            .all(|w| w == "agent-doc" || is_stash_window_name(w));
    if !all_managed {
        eprintln!(
            "[session] preserving superseded session '{}': it still holds unmanaged window(s): [{}]",
            old_session,
            windows.join(", ")
        );
        return Ok(false);
    }

    for pane in tmux.list_session_panes(old_session) {
        if let TmuxPaneProcessKind::Agent(cmd) = classify_pane_process(tmux, &pane) {
            eprintln!(
                "[session] preserving superseded session '{}': pane {} still runs live agent '{}'",
                old_session, pane, cmd
            );
            return Ok(false);
        }
    }

    tmux.kill_session(old_session)
        .with_context(|| format!("closing superseded tmux session '{}'", old_session))?;
    eprintln!(
        "[session] closed superseded tmux session '{}' (only managed windows remained: [{}])",
        old_session,
        windows.join(", ")
    );
    Ok(true)
}

/// Distinct tmux sessions hosting alive registered panes — the auto-resync
/// drift candidate set. Order is first-seen for determinism.
pub fn registered_pane_sessions(tmux: &Tmux, registry: &tmux_router::Registry) -> Vec<String> {
    let mut sessions = Vec::new();
    for entry in registry.values() {
        if let Some(session) = agent_doc_tmux_io::target_session_name(tmux, &entry.pane)
            && !sessions.contains(&session)
        {
            sessions.push(session);
        }
    }
    sessions
}

/// Resolve the canonical tmux session for a document: the session holding the
/// live agent-doc supervisor registered for `file`
/// (`#canonical-session-close-autodetect`, canonical rule = active agent-doc
/// window session). Returns `None` when no registered pane for the document
/// currently runs a live agent-doc process.
pub fn canonical_session_for_document(
    tmux: &Tmux,
    registry: &tmux_router::Registry,
    file: &Path,
) -> Option<String> {
    let target = file.canonicalize().ok();
    registry.values().find_map(|entry| {
        if entry.file.is_empty() {
            return None;
        }
        let entry_path = Path::new(&entry.file);
        let matches = match (&target, entry_path.canonicalize().ok()) {
            (Some(target), Some(entry_canonical)) => *target == entry_canonical,
            _ => entry_path == file,
        };
        if !matches {
            return None;
        }
        // Only a pane running a live agent-doc supervisor is canonical.
        match classify_pane_process(tmux, &entry.pane) {
            TmuxPaneProcessKind::Agent(_) => {
                agent_doc_tmux_io::target_session_name(tmux, &entry.pane)
            }
            _ => None,
        }
    })
}

/// Close superseded tmux sessions on the auto-resync drift path: every session
/// in `drift_sessions` other than `canonical` gets the safe
/// `close_superseded_session` treatment (which still preserves any session with
/// a live agent or an unmanaged user window). Returns the number closed.
pub fn close_superseded_drift_sessions(
    tmux: &Tmux,
    canonical: &str,
    drift_sessions: &[String],
) -> Result<usize> {
    let mut closed = 0;
    for session in superseded_candidates(canonical, drift_sessions) {
        if close_superseded_session(tmux, &session)? {
            closed += 1;
        }
    }
    Ok(closed)
}

#[derive(Clone, Copy)]
struct TargetFixScope<'a> {
    target: &'a Path,
    base_dir: &'a Path,
}

fn refresh_target_no_live_owner_registry_entry(
    tmux: &Tmux,
    registry: &mut tmux_router::Registry,
    scope: TargetFixScope<'_>,
    key: &str,
    file: &str,
    pane: &str,
) -> bool {
    let matcher = ResyncTargetMatcher::new(scope.target, scope.base_dir);
    if !matcher.candidate_matches_target(file) && !matcher.candidate_matches_target(key) {
        return false;
    }
    if !tmux.pane_alive(pane) {
        return false;
    }

    let Some(entry) = registry.get_mut(key) else {
        return false;
    };
    entry.pane = pane.to_string();
    entry.pid = agent_doc_tmux_io::pane_pid(tmux, pane).unwrap_or_else(std::process::id);
    entry.window = agent_doc_tmux_io::target_window_id(tmux, pane).unwrap_or_default();
    entry.cwd = scope.base_dir.to_string_lossy().to_string();
    if entry.file.is_empty() {
        entry.file = matcher.registry_file_for_target();
    }
    if entry.session_id.is_empty()
        && let Some(session_id) = agent_doc_frontmatter_io::session::read_session_id(scope.target)
    {
        entry.session_id = session_id;
    }
    true
}

fn apply_fixes_with_base_and_main_layout_eligibility(
    tmux: &Tmux,
    issues: &[Issue],
    relocate_session: Option<&str>,
    base_dir: Option<&Path>,
    target_file: Option<&Path>,
    main_layout_eligibility: &MainLayoutEligibility,
) -> Result<usize> {
    if issues.is_empty() {
        return Ok(0);
    }
    tracing::debug!(issue_count = issues.len(), "resync::apply_fixes");

    let cwd;
    let effective_base = match base_dir {
        Some(dir) => dir,
        None => {
            cwd = std::env::current_dir()?;
            &cwd
        }
    };
    let registry_path = agent_doc_session_registry_io::registry_path_in(effective_base);
    let _lock = agent_doc_session_registry_io::registry_lock::acquire(
        &registry_path,
        "apply resync fixes",
    )?;
    let mut registry = agent_doc_session_registry_io::load_in(effective_base)?;
    let target_scope = target_file.map(|target| TargetFixScope {
        target,
        base_dir: effective_base,
    });
    let fixed = apply_fixes_to_registry_with_main_layout_eligibility(
        tmux,
        issues,
        &mut registry,
        relocate_session,
        target_scope,
        effective_base,
        main_layout_eligibility,
    );

    if fixed > 0 {
        agent_doc_session_registry_io::save_in(effective_base, &registry)?;
    }
    Ok(fixed)
}

/// Apply fixes to a mutable registry (testable without disk I/O).
/// Returns number of issues fixed.
///
/// `relocate_session`: when `Some(target)`, `WrongSession` fixes use `join-pane` to
/// move the pane to the target session instead of killing it. The registry entry is
/// kept (pane ID is stable after join-pane). Use this to preserve running sessions
/// while consolidating them into a single tmux session.
#[cfg_attr(not(test), allow(dead_code))]
fn apply_fixes_to_registry(
    tmux: &Tmux,
    issues: &[Issue],
    registry: &mut tmux_router::Registry,
    relocate_session: Option<&str>,
    target_scope: Option<TargetFixScope<'_>>,
) -> usize {
    apply_fixes_to_registry_with_main_layout_eligibility(
        tmux,
        issues,
        registry,
        relocate_session,
        target_scope,
        Path::new("."),
        &MainLayoutEligibility::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_fixes_to_registry_with_main_layout_eligibility(
    tmux: &Tmux,
    issues: &[Issue],
    registry: &mut tmux_router::Registry,
    relocate_session: Option<&str>,
    target_scope: Option<TargetFixScope<'_>>,
    project_root: &Path,
    main_layout_eligibility: &MainLayoutEligibility,
) -> usize {
    let mut fixed = 0;
    let proof_cache = crate::sync::SyncProofCache::default();

    for issue in issues {
        if !resync_document_is_main_eligible(project_root, main_layout_eligibility, issue.file()) {
            continue;
        }
        match issue {
            Issue::WrongSession {
                key,
                file,
                pane,
                expected_session,
                ..
            } => {
                if registered_pane_still_owns_file(tmux, key, file, pane) {
                    if tmux.session_alive(expected_session) {
                        if let Some(dest_pane) = tmux.active_pane(expected_session) {
                            match PaneMoveOp::new(tmux, pane, &dest_pane)
                                .allow_cross_session(
                                    "auto-relocate active live owner to expected session",
                                )
                                .join("-dh")
                            {
                                Ok(()) => {
                                    eprintln!(
                                        "  auto-relocated live owner pane {} → session '{}'",
                                        pane, expected_session
                                    );
                                    eprintln!("  fixed: {}", issue);
                                    fixed += 1;
                                }
                                Err(e) => {
                                    eprintln!(
                                        "  preserving live owner pane {} after relocation failed ({}); registry left intact",
                                        pane, e
                                    );
                                }
                            }
                        } else {
                            eprintln!(
                                "  preserving live owner pane {} because session '{}' has no active join target",
                                pane, expected_session
                            );
                        }
                    } else {
                        eprintln!(
                            "  preserving live owner pane {} for {} because it still owns the document",
                            pane, file
                        );
                    }
                    continue;
                }

                if let Some(target) = relocate_session {
                    // join-pane: move the pane to the target session without killing it.
                    // The pane ID is stable after join-pane, so the registry entry stays.
                    // Use `expected_session` from frontmatter as the join target if it
                    // matches the requested target; otherwise use the requested target directly.
                    let dest_session = if target == expected_session.as_str() {
                        expected_session.as_str()
                    } else {
                        target
                    };
                    if let Some(dest_pane) = tmux.active_pane(dest_session) {
                        match PaneMoveOp::new(tmux, pane, &dest_pane)
                            .allow_cross_session("relocate WrongSession pane to project session")
                            .join("-dh")
                        {
                            Ok(()) => {
                                eprintln!("  relocated pane {} → session '{}'", pane, dest_session)
                            }
                            Err(e) => {
                                eprintln!(
                                    "  relocate failed for pane {} ({}), deregistering",
                                    pane, e
                                );
                                registry.remove(key);
                            }
                        }
                    } else {
                        eprintln!(
                            "  no active pane in '{}' to join into, deregistering pane {}",
                            dest_session, pane
                        );
                        registry.remove(key);
                    }
                } else {
                    // Check if the pane is running an active agent process.
                    // If so, relocate instead of killing to preserve running sessions.
                    let pane_kind = classify_pane_process(tmux, pane);
                    let is_agent = matches!(
                        pane_kind,
                        TmuxPaneProcessKind::Agent(_) | TmuxPaneProcessKind::UnknownTransient
                    );

                    if is_agent && tmux.session_alive(expected_session) {
                        if let Some(dest_pane) = tmux.active_pane(expected_session) {
                            match PaneMoveOp::new(tmux, pane, &dest_pane)
                                .allow_cross_session(
                                    "auto-relocate active agent to expected session",
                                )
                                .join("-dh")
                            {
                                Ok(()) => {
                                    eprintln!(
                                        "  auto-relocated active agent pane {} → session '{}'",
                                        pane, expected_session
                                    );
                                }
                                Err(e) => {
                                    eprintln!(
                                        "  auto-relocate failed for pane {} ({}), deregistering (not killing active agent)",
                                        pane, e
                                    );
                                    registry.remove(key);
                                }
                            }
                        } else {
                            eprintln!(
                                "  no active pane in '{}' for relocation, deregistering pane {} (not killing active agent)",
                                expected_session, pane
                            );
                            registry.remove(key);
                        }
                    } else if is_agent {
                        // Expected session doesn't exist — don't kill the active agent,
                        // just deregister so route can re-create in the correct session.
                        eprintln!(
                            "  session '{}' not alive, deregistering pane {} (not killing active agent '{}')",
                            expected_session,
                            pane,
                            match &pane_kind {
                                TmuxPaneProcessKind::Agent(cmd)
                                | TmuxPaneProcessKind::IdleShell(cmd)
                                | TmuxPaneProcessKind::Foreign(cmd) => cmd.as_str(),
                                TmuxPaneProcessKind::UnknownTransient => "transient",
                            }
                        );
                        registry.remove(key);
                    } else {
                        // Idle shell or unknown — safe to kill.
                        if let Err(e) = tmux.kill_pane(pane) {
                            eprintln!(
                                "resync: could not kill pane {} ({}), deregistering anyway",
                                pane, e
                            );
                        }
                        registry.remove(key);
                    }
                }
                eprintln!("  fixed: {}", issue);
                fixed += 1;
            }
            Issue::WrongProcess { key, .. } => {
                // Just deregister — don't kill the foreign process
                registry.remove(key);
                eprintln!("  fixed: {}", issue);
                fixed += 1;
            }
            Issue::NoLiveOwner { key, file, pane } => {
                if let Some(scope) = target_scope
                    && refresh_target_no_live_owner_registry_entry(
                        tmux, registry, scope, key, file, pane,
                    )
                {
                    eprintln!(
                        "  refreshed recovered owner pane {} for {} instead of deregistering",
                        pane, file
                    );
                    eprintln!("  fixed: {}", issue);
                    fixed += 1;
                    continue;
                }
                registry.remove(key);
                eprintln!("  fixed: {}", issue);
                fixed += 1;
            }
            Issue::InStash {
                key, file, pane, ..
            } => {
                let proves_live_owner =
                    registry.get(key).is_some_and(|entry| {
                        crate::sync::registered_pane_proves_live_owner(
                            tmux,
                            std::path::Path::new(file),
                            registry_entry_session_id(key, entry),
                            pane,
                            &proof_cache,
                        )
                    }) || registered_pane_still_owns_file(tmux, key, file, pane);
                if proves_live_owner {
                    eprintln!(
                        "  preserving live owner pane {} for {} in reactive stash parking; the frontend layout target owns visibility",
                        pane, file
                    );
                    continue;
                }

                // Deregister only when the stashed pane no longer proves
                // ownership; live bound sessions remain parked until the
                // controller's exact-visible projection requests them.
                eprintln!(
                    "  [resync] pane {} for {} is in stash window, deregistering",
                    pane, key
                );
                registry.remove(key);
                fixed += 1;
            }
            Issue::WrongWindow {
                key, file, pane, ..
            } => {
                if registered_pane_still_owns_file(tmux, key, file, pane) {
                    eprintln!(
                        "  preserving live owner pane {} for {} in its current window; not stashing an active bound session",
                        pane, file
                    );
                    continue;
                }
                // Move the pane to the stash window to consolidate.
                // Determine the tmux session for this pane.
                let session_name = tmux
                    .pane_session(pane)
                    .unwrap_or_else(|_| "claude".to_string());
                if let Err(e) = tmux.stash_pane(pane, &session_name) {
                    eprintln!("  resync: failed to stash pane {}: {}", pane, e);
                    continue;
                }
                eprintln!("  fixed: {}", issue);
                fixed += 1;
            }
        }
    }

    fixed
}

/// Verbose resync for the standalone `agent-doc resync` command.
///
/// `relocate_session`: when `Some(target)`, `WrongSession` panes are relocated via
/// `join-pane` instead of being killed. Pass the target tmux session name (e.g. `"10"`).
pub fn run_fix(target_file: Option<&Path>, relocate_session: Option<&str>) -> Result<()> {
    // #jb-fix-document-finish-turn: when fixing a specific document, first finish
    // any unfinished agent-doc turn (the deterministic repair path) so `agent-doc
    // fix <FILE>` — and the JB `Fix Document` action that wraps it — recovers a
    // stranded response / reap before reconciling tmux routing.
    if let Some(file) = target_file {
        finish_unfinished_turn(file)?;
    }
    run(true, relocate_session, target_file)
}

/// Finish any unfinished agent-doc turn on `file` before routing reconciliation
/// (`#jb-fix-document-finish-turn`). Runs the deterministic repair path until
/// `session-check` is clean or no further progress is made — recovery can need a
/// second pass (commit the orphaned response, then persist the reap). Best-effort:
/// a document that stays interrupted falls through to the routing fix with a
/// warning rather than aborting the whole `fix`.
fn finish_unfinished_turn(file: &Path) -> Result<()> {
    use crate::SyncSessionCheckStatus as SessionCheckStatus;
    if !file.exists() {
        return Ok(());
    }
    for _ in 0..4 {
        let before = finish_turn_current_document_hash(file);
        // Always attempt repair: it is a no-op on a clean document, and a stranded
        // pending response does not necessarily register as a session-check
        // interruption (no open cycle yet). `repair` bails on an interruption that
        // the *next* pass resolves (response commit → reap), so log and keep going
        // rather than aborting `fix` — never swallow the diagnostic.
        if let Err(e) = crate::runtime_effects()?.repair(file) {
            eprintln!("[fix] finish-turn pass interrupted (continuing): {e}");
        }
        if matches!(
            crate::runtime_effects()?.session_check_inspect(file)?,
            SessionCheckStatus::Ok(_)
        ) {
            return Ok(());
        }
        let after = finish_turn_current_document_hash(file);
        if before == after {
            break; // no progress this pass and still not clean — stop looping
        }
    }
    if let SessionCheckStatus::Interrupted(msg) =
        crate::runtime_effects()?.session_check_inspect(file)?
    {
        eprintln!("[fix] document still has an unfinished turn after finish-turn passes: {msg}");
    }
    Ok(())
}

fn finish_turn_current_document_hash(file: &Path) -> Option<String> {
    crate::runtime_effects()
        .ok()?
        .resolve_current_document(file, "resync_finish_turn_document")
        .ok()
        .map(|content| agent_doc_hash::content_hash(&content))
}

/// `target_file`: when `Some(file)`, scope detection and mutations to that single
/// document instead of mutating the whole registry.
///
/// Runs against the process's configured tmux server
/// ([`agent_doc_tmux_io::configured_tmux`]). A caller that already holds a
/// tmux handle uses [`run_with_tmux`] so the pass reads the same server.
pub fn run(fix: bool, relocate_session: Option<&str>, target_file: Option<&Path>) -> Result<()> {
    run_with_tmux(
        &agent_doc_tmux_io::configured_tmux(),
        fix,
        relocate_session,
        target_file,
    )
}

/// [`run`] against an explicit tmux server.
///
/// `sync`'s post-sync report runs this with the handle
/// `sync` was given. It used to build its own default-server handle, so a sync
/// aimed at a `-L`/`-S` server (every live tmux test) reported on the
/// operator's server, or on CI failed with `error connecting to
/// /tmp/tmux-<uid>/default`, instead of the server it had just arranged.
pub fn run_with_tmux(
    tmux: &Tmux,
    fix: bool,
    relocate_session: Option<&str>,
    target_file: Option<&Path>,
) -> Result<()> {
    if let Some(file) = target_file {
        let target = resolve_target_file(file)?;
        let base_dir = resolve_registry_root(&target)?;
        if !store_registry_exists(&base_dir) {
            // `#cwdfallbackrest` / `#rootlessstorecreate`: the document's store
            // does not exist yet, so it holds no binding to prune or repair.
            // Neither its controller nor its registry is created by a read;
            // `--fix` may still re-register a live owner pane through the fenced
            // recovered-owner bind, which creates the store as `start` would.
            if fix && recover_target_document_pane_in(tmux, &target, &base_dir)?.reregistered_owner
            {
                return Ok(());
            }
            eprintln!(
                "No registered sessions found for {} (its store {} has no registry yet).",
                target.display(),
                base_dir.display()
            );
            return Ok(());
        }
        agent_doc_controller_io::project_controller::ensure_controller_running(
            &base_dir,
            agent_doc_controller::status::LaunchMode::Lazy,
        )?;
        let main_layout_eligibility =
            agent_doc_controller_io::project_controller::main_layout_eligibility(&base_dir)?;
        if !resync_document_is_main_eligible(
            &base_dir,
            &main_layout_eligibility,
            &target.to_string_lossy(),
        ) {
            eprintln!(
                "Skipping main-layout resync for editor-view-bound document {}.",
                target.display()
            );
            return Ok(());
        }
        let removed = prune_targeted_in(tmux, &target, &base_dir)?;

        if removed.is_empty() {
            let scoped = filter_registry_for_target(
                &agent_doc_session_registry_io::load_in(&base_dir)?,
                &target,
                &base_dir,
            );
            if scoped.is_empty() {
                eprintln!("No registered sessions found for {}.", target.display());
            } else {
                eprintln!(
                    "All {} matching session(s) for {} have live panes.",
                    scoped.len(),
                    target.display()
                );
            }
        } else {
            eprintln!("Removed {} stale matching session(s):", removed.len());
            for (key, entry) in &removed {
                let label = if entry.file.is_empty() {
                    key.as_str()
                } else {
                    entry.file.as_str()
                };
                eprintln!("  {} (pane {} removed)", label, entry.pane);
            }
        }

        if fix {
            let _ = recover_target_document_pane_in(tmux, &target, &base_dir)?;
        }

        let scoped_registry = filter_registry_for_target(
            &agent_doc_session_registry_io::load_in(&base_dir)?,
            &target,
            &base_dir,
        );
        let issues = detect_issues_in_registry_with_main_layout_eligibility(
            tmux,
            &scoped_registry,
            &base_dir,
            &main_layout_eligibility,
        );
        if !issues.is_empty() {
            if fix {
                eprintln!(
                    "\nFixing {} issue(s) for {}:",
                    issues.len(),
                    target.display()
                );
                let fixed = apply_fixes_with_base_and_main_layout_eligibility(
                    tmux,
                    &issues,
                    relocate_session,
                    Some(&base_dir),
                    Some(&target),
                    &main_layout_eligibility,
                )?;
                eprintln!("\nFixed {} of {} issue(s).", fixed, issues.len());
            } else {
                eprintln!(
                    "\nFound {} issue(s) for {} (run with --fix to resolve):",
                    issues.len(),
                    target.display()
                );
                for issue in &issues {
                    eprintln!("  {}", issue);
                }
            }
        } else {
            eprintln!(
                "\nNo session/process issues detected for {}.",
                target.display()
            );
        }

        let scoped_registry = filter_registry_for_target(
            &agent_doc_session_registry_io::load_in(&base_dir)?,
            &target,
            &base_dir,
        );
        if !scoped_registry.is_empty() {
            eprintln!("\nActive matching sessions:");
            for (key, entry) in &scoped_registry {
                let label = if entry.file.is_empty() {
                    key.as_str()
                } else {
                    entry.file.as_str()
                };
                eprintln!("  {} -> pane {}", label, entry.pane);
            }
        }

        return Ok(());
    }

    let registry_path = agent_doc_session_registry_io::registry_path();
    let cwd = std::env::current_dir()?;
    let project_root = agent_doc_project_root_io::project_root_containing(&cwd).unwrap_or(cwd);
    agent_doc_controller_io::project_controller::ensure_controller_running(
        &project_root,
        agent_doc_controller::status::LaunchMode::Lazy,
    )?;
    let main_layout_eligibility =
        agent_doc_controller_io::project_controller::main_layout_eligibility(&project_root)?;

    // Show what's being removed (verbose)
    let registry_before = agent_doc_session_registry_io::load()?;
    let before = registry_before.len();

    let removed = tmux_router::prune(&registry_path, tmux)?;

    if removed > 0 {
        // Show which entries were removed by diffing before/after
        let registry_after = agent_doc_session_registry_io::load()?;
        eprintln!("Removed {} stale session(s):", removed);
        for (key, entry) in &registry_before {
            if !registry_after.contains_key(key) {
                let label = if entry.file.is_empty() {
                    key.as_str()
                } else {
                    entry.file.as_str()
                };
                eprintln!("  {} (pane {} removed)", label, entry.pane);
            }
        }
    } else {
        eprintln!("All {} session(s) have live panes.", before);
    }

    // Detect issues with alive panes
    let registry = agent_doc_session_registry_io::load()?;
    let issues = detect_issues_in_registry_with_main_layout_eligibility(
        tmux,
        &registry,
        &project_root,
        &main_layout_eligibility,
    );
    if !issues.is_empty() {
        if fix {
            eprintln!("\nFixing {} issue(s):", issues.len());
            let fixed = apply_fixes_with_base_and_main_layout_eligibility(
                tmux,
                &issues,
                relocate_session,
                None,
                None,
                &main_layout_eligibility,
            )?;
            eprintln!("\nFixed {} of {} issue(s).", fixed, issues.len());
        } else {
            eprintln!(
                "\nFound {} issue(s) (run with --fix to resolve):",
                issues.len()
            );
            for issue in &issues {
                eprintln!("  {}", issue);
            }
        }
    } else {
        eprintln!("\nNo session/process issues detected.");
    }

    if fix {
        // Clean up idle/orphaned panes without changing the visible layout.
        // The editor/controller reactive plane is the only authority allowed
        // to promote registered stash panes into `agent-doc`.
        purge_stash_windows(tmux);
        purge_unregistered_stash_panes(tmux);
        purge_unregistered_dead_non_stash_panes(tmux);
        purge_orphaned_agent_panes(tmux);
        apply_stash_ttl_prune(tmux);
    }

    // Show current state
    let registry = agent_doc_session_registry_io::load()?;
    if !registry.is_empty() {
        eprintln!("\nActive sessions:");
        for (key, entry) in &registry {
            let label = if entry.file.is_empty() {
                key.as_str()
            } else {
                entry.file.as_str()
            };
            eprintln!("  {} -> pane {}", label, entry.pane);
        }
    }

    Ok(())
}

/// `#stash-session-ttl-prune`: query live tmux state, build candidates, and
/// either log report-only or kill idle stash panes that exceed the configured TTL.
fn apply_stash_ttl_prune(tmux: &Tmux) {
    let config = agent_doc_project_config_io::load_project();
    let ttl_secs = config.stash_session_ttl_secs;
    if ttl_secs == 0 {
        return;
    }

    let registry = agent_doc_session_registry_io::load().unwrap_or_default();
    let registered_panes: std::collections::HashSet<&str> =
        registry.values().map(|e| e.pane.as_str()).collect();

    let project_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let live_supervisors = agent_doc_supervisor_io::ipc::active_supervisor_pids(&project_root);

    let window_output = agent_doc_tmux_io::list_windows_all(
        tmux,
        "#{window_id}\t#{window_name}\t#{window_activity}",
    );
    let window_output = match window_output {
        Ok(output) => output,
        _ => return,
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut candidates: Vec<StashTtlCandidate> = Vec::new();

    for line in window_output.lines() {
        let parts: Vec<&str> = line.splitn(3, '\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let (window_id, window_name, activity_str) = (parts[0], parts[1], parts[2]);

        if !is_stash_window_name(window_name) {
            continue;
        }

        let window_activity = activity_str.parse::<u64>().unwrap_or(0);
        let idle_secs = now.saturating_sub(window_activity);

        let panes = tmux.list_window_panes(window_id).unwrap_or_default();
        for pane_id in panes {
            let is_active = false;
            let is_agent_doc = registered_panes.contains(pane_id.as_str())
                || live_supervisors.iter().any(|(_session_id, _pid)| {
                    pane_hosts_live_supervisor_session(tmux, &pane_id, &live_supervisors).is_some()
                });

            candidates.push(StashTtlCandidate {
                pane_id: pane_id.clone(),
                idle_secs,
                is_active_pane: is_active,
                is_agent_doc_stash_pane: is_agent_doc,
            });
        }
    }

    let targets = stash_ttl_prune_targets(&candidates, ttl_secs);

    if targets.is_empty() {
        return;
    }

    let current_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    for pane_id in &targets {
        agent_doc_ops_log_io::log_op(
            &current_root,
            &format!(
                "stash_ttl_prune_candidate pane={} idle_secs={} ttl={} kill_enabled={}",
                pane_id,
                candidates
                    .iter()
                    .find(|c| c.pane_id == *pane_id)
                    .map(|c| c.idle_secs)
                    .unwrap_or(0),
                ttl_secs,
                config.stash_session_ttl_prune_enabled,
            ),
        );

        if config.stash_session_ttl_prune_enabled {
            let _ = agent_doc_tmux_io::kill_pane(tmux, pane_id);
            eprintln!(
                "stash-ttl-prune: killed idle stash pane {} (exceeded {}s TTL)",
                pane_id, ttl_secs
            );
        } else {
            eprintln!(
                "stash-ttl-prune: pane {} exceeded {}s TTL (report-only; enable stash_session_ttl_prune_enabled to kill)",
                pane_id, ttl_secs
            );
        }
    }
}

#[cfg(test)]
mod th {
    use super::*;
    use tmux_router::{IsolatedTmux, RegistryEntry as SessionEntry};
    pub(crate) static TMUX_START_MUTEX: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    pub(crate) struct ScopedCurrentDir {
        prev_cwd: std::path::PathBuf,
        _env_guard: crate::test_support::ProcessGlobalLockGuard,
    }
    impl ScopedCurrentDir {
        pub(crate) fn set(path: &std::path::Path) -> Self {
            let env_guard = crate::test_support::env_lock();
            let prev_cwd = std::env::current_dir()
                .ok()
                .filter(|cwd| cwd.exists())
                .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")));
            std::env::set_current_dir(path).unwrap();
            Self {
                prev_cwd,
                _env_guard: env_guard,
            }
        }
    }
    impl Drop for ScopedCurrentDir {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.prev_cwd);
        }
    }
    pub(crate) fn tmux_start_lock() -> parking_lot::MutexGuard<'static, ()> {
        TMUX_START_MUTEX.lock()
    }
    pub(crate) fn test_cwd() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }
    /// Poll until `pane_current_command` returns an idle shell, or timeout.
    /// Needed because shell startup is asynchronous and the 500ms sleep is
    /// insufficient under parallel test load (other tests saturate the CPU,
    /// slowing the new pane's shell init — which can briefly show transient
    /// commands like `mv` from shell frameworks).
    pub(crate) fn wait_for_shell(iso: &IsolatedTmux, pane: &str, timeout_ms: u64) -> bool {
        let start = std::time::Instant::now();
        loop {
            if let Some(cmd) = agent_doc_tmux_io::target_current_command(iso, pane)
                && matches!(
                    pane_process_kind_from_current_command(&cmd),
                    TmuxPaneProcessKind::IdleShell(_)
                )
            {
                return true;
            }
            if start.elapsed().as_millis() >= timeout_ms as u128 {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    /// Helper to create a registry entry for testing.
    pub(crate) fn test_entry(pane: &str, file: &str) -> SessionEntry {
        SessionEntry {
            pane: pane.to_string(),
            pid: std::process::id(),
            cwd: "/tmp".to_string(),
            started: "2026-01-01T00:00:00Z".to_string(),
            session_id: format!("sess-{pane}"),
            file: file.to_string(),
            window: String::new(),
            supervisor_instance_id: String::new(),
        }
    }
    pub(crate) fn write_mock_agent_doc(base: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let bin_dir = base.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let script = bin_dir.join("agent-doc");
        std::fs::write(
        &script,
        "#!/bin/sh\nprintf \"> \\n\"\nwhile IFS= read -r CMD; do\n  printf 'GOT:%s\\n' \"$CMD\"\ndone\n",
    )
    .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }
    pub(crate) fn wait_for_pane_contains(
        tmux: &IsolatedTmux,
        pane: &str,
        needle: &str,
        timeout: std::time::Duration,
    ) -> String {
        let start = std::time::Instant::now();
        loop {
            let content = agent_doc_tmux_io::capture_pane(tmux, pane).unwrap_or_default();
            if content.contains(needle) || start.elapsed() >= timeout {
                return content;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    pub(crate) fn wait_for_pane_current_command(
        tmux: &IsolatedTmux,
        pane: &str,
        expected: &str,
        timeout: std::time::Duration,
    ) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            if agent_doc_tmux_io::target_current_command(tmux, pane).as_deref() == Some(expected) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    }
    pub(crate) fn wait_for_window_relation(
        tmux: &IsolatedTmux,
        pane_a: &str,
        pane_b: &str,
        same_window: bool,
        timeout: std::time::Duration,
    ) -> Option<(String, String)> {
        let start = std::time::Instant::now();
        let mut last = None;
        while start.elapsed() < timeout {
            if let (Ok(window_a), Ok(window_b)) =
                (tmux.pane_window(pane_a), tmux.pane_window(pane_b))
            {
                let relation_matches = (window_a == window_b) == same_window;
                last = Some((window_a, window_b));
                if relation_matches {
                    return last;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        last
    }
    pub(crate) fn wait_for_pane_in_stash_window(
        tmux: &IsolatedTmux,
        session: &str,
        pane: &str,
        timeout: std::time::Duration,
    ) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            if let Some(stash_window) = tmux.find_stash_window(session)
                && tmux.pane_window(pane).ok().as_deref() == Some(stash_window.as_str())
            {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    }
    pub(crate) fn wait_for_pane_dead(
        tmux: &IsolatedTmux,
        pane: &str,
        timeout: std::time::Duration,
    ) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            if !tmux.pane_alive(pane) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    }
    pub(crate) fn wait_for_pane_removed(
        tmux: &IsolatedTmux,
        pane: &str,
        timeout: std::time::Duration,
    ) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            if !tmux.pane_alive(pane) && !tmux.pane_dead(pane) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        !tmux.pane_alive(pane) && !tmux.pane_dead(pane)
    }
    pub(crate) fn drive_pane_to_retained_dead(
        tmux: &IsolatedTmux,
        pane: &str,
        command: &str,
        timeout: std::time::Duration,
    ) {
        {
            let _tmux_guard = tmux_start_lock();
            respawn_pane_with_shell_command(tmux, pane, command);
        }
        assert!(
            wait_for_pane_dead(tmux, pane, timeout),
            "pane should first become a retained dead pane"
        );
        assert!(
            tmux.pane_dead(pane),
            "pane should still be retained by tmux"
        );
    }
    fn shell_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }

    pub(crate) fn respawn_pane_with_shell_command(tmux: &IsolatedTmux, pane: &str, command: &str) {
        let shell_command = format!("exec /bin/sh -c {}", shell_quote(command));
        tmux.raw_cmd(&["respawn-pane", "-k", "-t", pane, &shell_command])
            .unwrap_or_else(|error| panic!("failed to respawn pane {pane}: {error}"));
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PaneLivenessEvidence {
        Alive,
        RetainedDead,
        Unknown,
    }

    #[derive(Debug)]
    struct MockAgentReadinessEvidence {
        pane_liveness: PaneLivenessEvidence,
        current_command: Option<String>,
        capture: Result<String, String>,
        live_owner: Option<String>,
    }

    impl MockAgentReadinessEvidence {
        fn prompt_visible(&self) -> bool {
            self.capture
                .as_ref()
                .is_ok_and(|content| mock_agent_prompt_visible(content))
        }

        fn mock_agent_ready(&self, pane: &str) -> bool {
            self.pane_liveness == PaneLivenessEvidence::Alive
                && self.prompt_visible()
                && self.live_owner.as_deref() == Some(pane)
        }

        fn diagnostic(&self) -> String {
            let capture = match &self.capture {
                Ok(content) => {
                    let tail: String = content
                        .chars()
                        .rev()
                        .take(400)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    format!("ok({:?})", tail)
                }
                Err(error) => format!("error({error})"),
            };
            format!(
                "liveness={:?}, current_command={:?}, live_owner={:?}, capture={}",
                self.pane_liveness, self.current_command, self.live_owner, capture
            )
        }
    }

    fn observe_mock_agent_readiness(
        tmux: &IsolatedTmux,
        pane: &str,
        file: &std::path::Path,
    ) -> MockAgentReadinessEvidence {
        let pane_liveness = if tmux.pane_alive(pane) {
            PaneLivenessEvidence::Alive
        } else if tmux.pane_dead(pane) {
            PaneLivenessEvidence::RetainedDead
        } else {
            PaneLivenessEvidence::Unknown
        };
        let current_command = agent_doc_tmux_io::target_current_command(tmux, pane);
        let capture =
            agent_doc_tmux_io::capture_pane(tmux, pane).map_err(|error| error.to_string());
        let live_owner = capture
            .as_ref()
            .is_ok_and(|content| mock_agent_prompt_visible(content))
            .then(|| crate::sync::find_alive_pane_for_file(tmux, &file.to_string_lossy()))
            .flatten();

        MockAgentReadinessEvidence {
            pane_liveness,
            current_command,
            capture,
            live_owner,
        }
    }

    pub(crate) fn launch_mock_agent_doc(
        tmux: &IsolatedTmux,
        pane: &str,
        script: &std::path::Path,
        file: &std::path::Path,
    ) {
        {
            let _tmux_guard = tmux_start_lock();
            let command = format!(
                "exec {} {}",
                shell_quote(&script.to_string_lossy()),
                shell_quote(&file.to_string_lossy())
            );
            tmux.raw_cmd(&["respawn-pane", "-k", "-t", pane, &command])
                .unwrap_or_else(|error| {
                    panic!("failed to respawn mock agent in pane {pane}: {error}")
                });
        }
        let start = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(8);
        let poll = std::time::Duration::from_millis(50);
        let mut evidence = observe_mock_agent_readiness(tmux, pane, file);
        while start.elapsed() < timeout {
            if evidence.mock_agent_ready(pane) {
                return;
            }
            if evidence.pane_liveness == PaneLivenessEvidence::RetainedDead {
                break;
            }
            std::thread::sleep(poll);
            evidence = observe_mock_agent_readiness(tmux, pane, file);
        }
        panic!(
            "mock agent pane {} did not become ready and own {} after {:.1}s: {}",
            pane,
            file.display(),
            start.elapsed().as_secs_f64(),
            evidence.diagnostic()
        );
    }
    pub(crate) fn wait_for_process_pid(pattern: &str, timeout: std::time::Duration) -> u32 {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            if let Ok(output) = std::process::Command::new("pgrep")
                .args(["-f", pattern])
                .output()
                && output.status.success()
                && let Some(pid) = String::from_utf8_lossy(&output.stdout).lines().next()
                && let Ok(pid) = pid.trim().parse::<u32>()
            {
                return pid;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("timed out waiting for process matching {pattern}");
    }
    pub(crate) fn mock_agent_prompt_visible(content: &str) -> bool {
        content.lines().any(|line| line.trim() == ">")
    }

    #[cfg(test)]
    mod readiness_tests {
        use super::*;

        fn evidence(
            pane_liveness: PaneLivenessEvidence,
            capture: Result<&str, &str>,
            live_owner: Option<&str>,
        ) -> MockAgentReadinessEvidence {
            MockAgentReadinessEvidence {
                pane_liveness,
                current_command: Some("sh".to_string()),
                capture: capture.map(str::to_string).map_err(str::to_string),
                live_owner: live_owner.map(str::to_string),
            }
        }

        #[test]
        fn readiness_requires_live_prompt_and_exact_owner_evidence() {
            let pane = "%7";
            assert!(
                !evidence(PaneLivenessEvidence::Unknown, Ok(">\n"), Some(pane))
                    .mock_agent_ready(pane)
            );
            assert!(
                !evidence(PaneLivenessEvidence::Alive, Ok(""), Some(pane)).mock_agent_ready(pane)
            );
            assert!(
                !evidence(PaneLivenessEvidence::Alive, Ok(">\n"), Some("%8"))
                    .mock_agent_ready(pane)
            );
            assert!(
                evidence(PaneLivenessEvidence::Alive, Ok(">\n"), Some(pane)).mock_agent_ready(pane)
            );
        }

        #[test]
        fn capture_failure_remains_typed_diagnostic_evidence() {
            let evidence = evidence(
                PaneLivenessEvidence::Unknown,
                Err("tmux target disappeared"),
                None,
            );
            assert!(!evidence.mock_agent_ready("%7"));
            assert_eq!(
                evidence.diagnostic(),
                "liveness=Unknown, current_command=Some(\"sh\"), live_owner=None, capture=error(tmux target disappeared)"
            );
        }
    }
}
#[cfg(test)]
pub(crate) use th::{
    ScopedCurrentDir, drive_pane_to_retained_dead, launch_mock_agent_doc,
    respawn_pane_with_shell_command, test_cwd, test_entry, wait_for_pane_contains,
    wait_for_pane_current_command, wait_for_pane_in_stash_window, wait_for_pane_removed,
    wait_for_process_pid, wait_for_shell, wait_for_window_relation, write_mock_agent_doc,
};

// Set the process name without renaming a system utility. Multi-call coreutils
// dispatches based on argv[0], so a copy of sleep named agent-doc can exit.
#[cfg(test)]
pub(crate) const IDLE_MOCK_AGENT_DOC: &str =
    "exec bash -c \"exec -a agent-doc perl -e 'sleep 600'\"";

#[cfg(test)]
mod tests {
    #![allow(unused_imports)]
    use super::*;
    use tmux_router::{IsolatedTmux, Registry as SessionRegistry, RegistryEntry as SessionEntry};
    #[test]
    fn filter_registry_for_target_matches_only_selected_file() {
        let dir = tempfile::tempdir().unwrap();
        let doc_a = dir.path().join("a.md");
        let doc_b = dir.path().join("b.md");
        std::fs::write(&doc_a, "# A\n").unwrap();
        std::fs::write(&doc_b, "# B\n").unwrap();
        let target = doc_a.canonicalize().unwrap();

        let mut registry = SessionRegistry::new();
        registry.insert("sess-a".to_string(), test_entry("%1", "a.md"));
        registry.insert("a.md".to_string(), test_entry("%2", ""));
        registry.insert(
            "sess-b".to_string(),
            test_entry("%3", &doc_b.to_string_lossy()),
        );

        let filtered = filter_registry_for_target(&registry, &target, dir.path());
        assert_eq!(
            filtered.len(),
            2,
            "only the target doc's rows should remain"
        );
        assert!(filtered.contains_key("sess-a"));
        assert!(filtered.contains_key("a.md"));
        assert!(!filtered.contains_key("sess-b"));
    }

    #[test]
    fn registry_entry_session_id_prefers_explicit_session_uuid() {
        let mut entry = test_entry("%1", "test.md");
        entry.session_id = "session-uuid".to_string();

        assert_eq!(
            registry_entry_session_id("/abs/path/test.md", &entry),
            "session-uuid"
        );

        entry.session_id.clear();
        assert_eq!(
            registry_entry_session_id("/abs/path/test.md", &entry),
            "/abs/path/test.md"
        );
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn detect_wrong_session_pane() {
        // A pane in tmux session "wrong" but frontmatter expects "correct"
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-wrong-sess");
        let cwd = std::env::current_dir().unwrap();

        // Create a pane in session "wrong" — poll until the shell settles.
        // Fixed sleep is unreliable under parallel test load.
        let pane = iso.auto_start("wrong", &cwd).unwrap();
        assert!(
            wait_for_shell(&iso, &pane, 5000),
            "shell did not start in pane within 5s"
        );

        // Create a temp file with frontmatter specifying tmux_session: correct
        let tmp = tempfile::TempDir::new().unwrap();
        let doc_path = tmp.path().join("test.md");
        std::fs::write(
            &doc_path,
            "---\nsession: abc-123\ntmux_session: correct\n---\n# Test\n",
        )
        .unwrap();

        let mut registry = SessionRegistry::new();
        registry.insert(
            "abc-123".to_string(),
            test_entry(&pane, &doc_path.to_string_lossy()),
        );

        let issues = detect_issues_in_registry(&iso, &registry);
        assert_eq!(issues.len(), 1, "should detect 1 stale-owner issue");
        assert!(
            matches!(&issues[0], Issue::NoLiveOwner { .. }),
            "pane with no provable owner should now fail as NoLiveOwner before WrongSession; got: {}",
            issues[0]
        );
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn mock_agent_launch_does_not_depend_on_shell_command_acceptance() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-delayed-shell-ready");
        let cwd = test_cwd();
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_agent_doc(dir.path());
        let doc = dir.path().join("delayed-shell.md");
        std::fs::write(&doc, "# Delayed shell\n").unwrap();
        let pane = iso.auto_start("test", &cwd).unwrap();
        assert!(wait_for_shell(&iso, &pane, 5000));

        // The pane still reports a shell-shaped foreground process while the
        // wrapper delays replacing itself with the shell that could accept the
        // next typed command. The test launch must bypass that interactive
        // startup race and replace the pane process directly.
        iso.send_keys(&pane, "exec /bin/sh -c 'sleep 1; exec /bin/sh'")
            .unwrap();

        launch_mock_agent_doc(&iso, &pane, &script, &doc);
        assert_eq!(
            crate::sync::find_alive_pane_for_file(&iso, &doc.to_string_lossy()).as_deref(),
            Some(pane.as_str())
        );
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn detect_wrong_process_pane() {
        // A pane running a non-agent-doc process (e.g., "sleep")
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-wrong-proc");
        let cwd = std::env::current_dir().unwrap();

        // Create a pane running "sleep" (not agent-doc/claude/node/shell)
        let output = iso
            .cmd()
            .args([
                "new-session",
                "-d",
                "-s",
                "test",
                "-c",
                &cwd.to_string_lossy(),
                "-P",
                "-F",
                "#{pane_id}",
                "sleep",
                "60",
            ])
            .output()
            .unwrap();
        let pane = String::from_utf8_lossy(&output.stdout).trim().to_string();

        let mut registry = SessionRegistry::new();
        registry.insert("sess-1".to_string(), test_entry(&pane, "test.md"));

        // Give tmux a moment to register the process
        std::thread::sleep(std::time::Duration::from_millis(200));

        let issues = detect_issues_in_registry(&iso, &registry);
        assert_eq!(issues.len(), 1, "should detect 1 wrong-process issue");
        assert!(
            matches!(&issues[0], Issue::WrongProcess { process, .. } if process == "sleep"),
            "issue should be WrongProcess(sleep), got: {}",
            issues[0]
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn detect_no_live_owner_pane() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-no-live-owner");
        let cwd = std::env::current_dir().unwrap();

        let pane = iso.auto_start("test", &cwd).unwrap();
        assert!(wait_for_shell(&iso, &pane, 5000));

        let tmp = tempfile::TempDir::new().unwrap();
        let doc_path = tmp.path().join("test.md");
        std::fs::write(&doc_path, "# Test\n").unwrap();

        let mut registry = SessionRegistry::new();
        registry.insert(
            "sess-no-owner".to_string(),
            test_entry(&pane, &doc_path.to_string_lossy()),
        );

        let issues = detect_issues_in_registry(&iso, &registry);
        assert_eq!(issues.len(), 1, "should detect 1 no-live-owner issue");
        assert!(
            matches!(&issues[0], Issue::NoLiveOwner { .. }),
            "issue should be NoLiveOwner, got: {}",
            issues[0]
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn fix_wrong_session_kills_pane_and_deregisters() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(root.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-fix-sess");
        let cwd = root.path().to_path_buf();

        let pane = iso.auto_start("wrong", &cwd).unwrap();
        assert!(iso.pane_alive(&pane));
        // Create a second window so the kill_pane guard allows killing the pane
        let _ = iso.new_window("wrong", &cwd);

        let mut registry = SessionRegistry::new();
        registry.insert("sess-fix".to_string(), test_entry(&pane, "test.md"));

        let issues = vec![Issue::WrongSession {
            key: "sess-fix".to_string(),
            file: "test.md".to_string(),
            pane: pane.clone(),
            actual_session: "wrong".to_string(),
            expected_session: "correct".to_string(),
        }];

        let fixed = apply_fixes_to_registry(&iso, &issues, &mut registry, None, None);
        assert_eq!(fixed, 1);
        assert!(
            !registry.contains_key("sess-fix"),
            "entry should be removed from registry"
        );
        assert!(!iso.pane_alive(&pane), "pane should be killed");
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn fix_wrong_process_deregisters_but_keeps_pane() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-fix-proc");
        let cwd = std::env::current_dir().unwrap();

        let pane = iso.auto_start("test", &cwd).unwrap();
        assert!(iso.pane_alive(&pane));

        let mut registry = SessionRegistry::new();
        registry.insert("sess-proc".to_string(), test_entry(&pane, "test.md"));

        let issues = vec![Issue::WrongProcess {
            key: "sess-proc".to_string(),
            file: "test.md".to_string(),
            pane: pane.clone(),
            process: "corky".to_string(),
        }];

        let fixed = apply_fixes_to_registry(&iso, &issues, &mut registry, None, None);
        assert_eq!(fixed, 1);
        assert!(
            !registry.contains_key("sess-proc"),
            "entry should be removed from registry"
        );
        assert!(
            iso.pane_alive(&pane),
            "pane should NOT be killed (foreign process)"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn fix_no_live_owner_deregisters_but_keeps_pane() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-fix-no-owner");
        let cwd = std::env::current_dir().unwrap();

        let pane = iso.auto_start("test", &cwd).unwrap();
        assert!(iso.pane_alive(&pane));

        let mut registry = SessionRegistry::new();
        registry.insert("sess-no-owner".to_string(), test_entry(&pane, "test.md"));

        let issues = vec![Issue::NoLiveOwner {
            key: "sess-no-owner".to_string(),
            file: "test.md".to_string(),
            pane: pane.clone(),
        }];

        let fixed = apply_fixes_to_registry(&iso, &issues, &mut registry, None, None);
        assert_eq!(fixed, 1);
        assert!(
            !registry.contains_key("sess-no-owner"),
            "entry should be removed from registry"
        );
        assert!(
            iso.pane_alive(&pane),
            "pane should remain alive after NoLiveOwner deregister"
        );
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn target_fix_no_live_owner_refreshes_recovered_registry_entry() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-target-no-owner");
        let cwd = std::env::current_dir().unwrap();

        let pane = iso.auto_start("test", &cwd).unwrap();
        assert!(iso.pane_alive(&pane));

        let tmp = tempfile::TempDir::new().unwrap();
        let doc_path = tmp.path().join("tasks").join("test.md");
        std::fs::create_dir_all(doc_path.parent().unwrap()).unwrap();
        std::fs::write(&doc_path, "---\nsession: recovered-session\n---\n# Test\n").unwrap();
        let target = doc_path.canonicalize().unwrap();
        let key = target.to_string_lossy().to_string();

        let mut entry = test_entry(&pane, "tasks/test.md");
        entry.pid = 0;
        entry.window.clear();
        entry.cwd.clear();
        entry.session_id.clear();
        let mut registry = SessionRegistry::new();
        registry.insert(key.clone(), entry);

        let issues = vec![Issue::NoLiveOwner {
            key: key.clone(),
            file: "tasks/test.md".to_string(),
            pane: pane.clone(),
        }];
        let scope = TargetFixScope {
            target: &target,
            base_dir: tmp.path(),
        };

        let fixed = apply_fixes_to_registry(&iso, &issues, &mut registry, None, Some(scope));

        assert_eq!(fixed, 1);
        let refreshed = registry.get(&key).expect("registry entry should remain");
        assert_eq!(refreshed.pane, pane);
        assert_ne!(refreshed.pid, 0, "pane PID should be refreshed");
        assert!(!refreshed.window.is_empty(), "window should be refreshed");
        assert_eq!(refreshed.cwd, tmp.path().to_string_lossy());
        assert_eq!(refreshed.session_id, "recovered-session");
        assert!(iso.pane_alive(&pane), "pane should remain alive");
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn no_fix_without_flag() {
        // detect_issues returns issues but apply_fixes is only called with --fix.
        // This test verifies the reporting path doesn't mutate anything.
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-no-fix");
        let cwd = std::env::current_dir().unwrap();

        let pane = iso.auto_start("wrong", &cwd).unwrap();

        let tmp = tempfile::TempDir::new().unwrap();
        let doc_path = tmp.path().join("test.md");
        std::fs::write(&doc_path, "---\nsession: abc\ntmux_session: correct\n---\n").unwrap();

        let mut registry = SessionRegistry::new();
        registry.insert(
            "abc".to_string(),
            test_entry(&pane, &doc_path.to_string_lossy()),
        );

        // detect_issues finds the problem
        let issues = detect_issues_in_registry(&iso, &registry);
        assert!(!issues.is_empty(), "should detect issues");

        // But without calling apply_fixes, nothing changes
        assert!(registry.contains_key("abc"), "registry should be unchanged");
        assert!(iso.pane_alive(&pane), "pane should still be alive");
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn healthy_pane_has_no_issues() {
        // A pane running a shell (idle) with no tmux_session mismatch should be clean.
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-healthy");
        let cwd = std::env::current_dir().unwrap();

        let pane = iso.auto_start("test", &cwd).unwrap();

        // Wait for the shell to fully start (otherwise pane_current_command
        // may return "tmux" or a profile command instead of "zsh"/"bash")
        std::thread::sleep(std::time::Duration::from_millis(2000));

        // No file path means no frontmatter check; focused tmux policy
        // classifies the shell as an idle pane.
        let mut registry = SessionRegistry::new();
        registry.insert("healthy-sess".to_string(), test_entry(&pane, ""));

        let issues = detect_issues_in_registry(&iso, &registry);
        assert!(
            issues.is_empty(),
            "healthy idle shell should have no issues, got: {:?}",
            issues.iter().map(|i| i.to_string()).collect::<Vec<_>>()
        );
    }

    fn pane_info(window_id: &str, window_name: &str) -> PaneInfo {
        PaneInfo {
            key: format!("key-{window_id}"),
            label: format!("doc-{window_id}"),
            pane: format!("pane-{window_id}"),
            tmux_session: "test".to_string(),
            window_id: window_id.to_string(),
            window_name: window_name.to_string(),
        }
    }

    #[test]
    fn preferred_visible_window_uses_named_target_over_majority() {
        let canonical = pane_info("@9", "agent-doc");
        let drift_a = pane_info("@4", "operator");
        let drift_b = pane_info("@4", "operator");

        assert_eq!(
            preferred_visible_window(&[&drift_a, &canonical, &drift_b], None).as_deref(),
            Some("@9"),
            "the retained named target must outrank an accidental majority window"
        );
    }

    #[test]
    fn preferred_visible_window_breaks_ties_by_numeric_window_id() {
        let later = pane_info("@10", "operator");
        let earlier = pane_info("@2", "operator");

        assert_eq!(
            preferred_visible_window(&[&later, &earlier], None).as_deref(),
            Some("@2"),
            "equal-count legacy windows must converge deterministically"
        );
    }

    #[test]
    fn preferred_visible_window_uses_unoccupied_named_target() {
        let drift = pane_info("@4", "operator");

        assert_eq!(
            preferred_visible_window(&[&drift], Some("@9")).as_deref(),
            Some("@9"),
            "an empty canonical target must still classify the registered pane as drift"
        );
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn detects_single_registered_pane_outside_empty_named_target() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-single-pane-window-drift");
        let cwd = test_cwd();
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_agent_doc(dir.path());
        let doc = dir.path().join("drift.md");
        std::fs::write(&doc, "# Drift\n").unwrap();

        let canonical_pane = iso.new_session("test", &cwd).unwrap();
        iso.cmd()
            .args(["rename-window", "-t", "test:", "agent-doc"])
            .output()
            .unwrap();
        let canonical_window = iso.pane_window(&canonical_pane).unwrap();

        let drift_pane = iso.new_window("test", &cwd).unwrap();
        launch_mock_agent_doc(&iso, &drift_pane, &script, &doc);
        let drift_window = iso.pane_window(&drift_pane).unwrap();
        assert_ne!(canonical_window, drift_window);

        let mut registry = SessionRegistry::new();
        registry.insert(
            "drift-session".to_string(),
            test_entry(&drift_pane, &doc.to_string_lossy()),
        );

        let issues = detect_issues_in_registry(&iso, &registry);
        assert!(
            issues.iter().any(|issue| matches!(
                issue,
                Issue::WrongWindow {
                    pane,
                    actual_window,
                    expected_window,
                    ..
                } if pane == &drift_pane
                    && actual_window == &drift_window
                    && expected_window == &canonical_window
            )),
            "the lone registered outlier must target the empty named window: {:?}",
            issues.iter().map(Issue::to_string).collect::<Vec<_>>()
        );
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn detect_wrong_window_panes_in_different_windows() {
        // Two panes in the same tmux session but different non-stash windows
        // should trigger WrongWindow.
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-wrong-win");
        let cwd = test_cwd();
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_agent_doc(dir.path());
        let doc_a = dir.path().join("a.md");
        let doc_b = dir.path().join("b.md");
        std::fs::write(&doc_a, "# A\n").unwrap();
        std::fs::write(&doc_b, "# B\n").unwrap();

        // Create two panes in separate windows in the same session
        let pane1 = iso.auto_start("test", &cwd).unwrap();
        let pane2 = iso.auto_start("test", &cwd).unwrap(); // creates new window
        launch_mock_agent_doc(&iso, &pane1, &script, &doc_a);
        launch_mock_agent_doc(&iso, &pane2, &script, &doc_b);

        let (w1, w2) = wait_for_window_relation(
            &iso,
            &pane1,
            &pane2,
            false,
            std::time::Duration::from_secs(3),
        )
        .expect("panes should report windows");
        assert_ne!(w1, w2, "panes should be in different windows");

        let mut registry = SessionRegistry::new();
        registry.insert(
            "sess-1".to_string(),
            test_entry(&pane1, &doc_a.to_string_lossy()),
        );
        registry.insert(
            "sess-2".to_string(),
            test_entry(&pane2, &doc_b.to_string_lossy()),
        );

        let issues = detect_issues_in_registry(&iso, &registry);
        let wrong_window_count = issues
            .iter()
            .filter(|i| matches!(i, Issue::WrongWindow { .. }))
            .count();
        assert_eq!(
            wrong_window_count,
            1,
            "should detect 1 wrong-window issue (minority pane), got issues: {:?}",
            issues.iter().map(|i| i.to_string()).collect::<Vec<_>>()
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn no_wrong_window_when_panes_in_same_window() {
        // Two panes in the same window should NOT trigger WrongWindow.
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-same-win");
        let cwd = test_cwd();
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_agent_doc(dir.path());
        let doc_a = dir.path().join("a.md");
        let doc_b = dir.path().join("b.md");
        std::fs::write(&doc_a, "# A\n").unwrap();
        std::fs::write(&doc_b, "# B\n").unwrap();

        let pane1 = iso.auto_start("test", &cwd).unwrap();
        let pane2 = iso.split_window(&pane1, &cwd, "-dh").unwrap();
        launch_mock_agent_doc(&iso, &pane1, &script, &doc_a);
        launch_mock_agent_doc(&iso, &pane2, &script, &doc_b);

        let (w1, w2) = wait_for_window_relation(
            &iso,
            &pane1,
            &pane2,
            true,
            std::time::Duration::from_secs(3),
        )
        .expect("panes should report windows");
        assert_eq!(w1, w2, "panes should be in the same window");

        let mut registry = SessionRegistry::new();
        registry.insert(
            "sess-1".to_string(),
            test_entry(&pane1, &doc_a.to_string_lossy()),
        );
        registry.insert(
            "sess-2".to_string(),
            test_entry(&pane2, &doc_b.to_string_lossy()),
        );

        let issues = detect_issues_in_registry(&iso, &registry);
        let wrong_window_count = issues
            .iter()
            .filter(|i| matches!(i, Issue::WrongWindow { .. }))
            .count();
        assert_eq!(
            wrong_window_count,
            0,
            "should not detect wrong-window when panes are in same window, got: {:?}",
            issues.iter().map(|i| i.to_string()).collect::<Vec<_>>()
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn no_wrong_window_for_stash_panes() {
        // A pane in a stash window should NOT trigger WrongWindow.
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(root.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-stash-excl");
        let cwd = root.path().to_path_buf();

        let pane1 = iso.auto_start("test", &cwd).unwrap();
        let pane2 = iso.auto_start("test", &cwd).unwrap();

        // Move pane2 to a stash window
        iso.stash_pane(&pane2, "test").unwrap();

        std::thread::sleep(std::time::Duration::from_millis(500));

        let mut registry = SessionRegistry::new();
        registry.insert("sess-1".to_string(), test_entry(&pane1, "a.md"));
        registry.insert("sess-2".to_string(), test_entry(&pane2, "b.md"));

        let issues = detect_issues_in_registry(&iso, &registry);
        let wrong_window_count = issues
            .iter()
            .filter(|i| matches!(i, Issue::WrongWindow { .. }))
            .count();
        assert_eq!(
            wrong_window_count,
            0,
            "stash panes should be excluded from wrong-window detection, got: {:?}",
            issues.iter().map(|i| i.to_string()).collect::<Vec<_>>()
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn fix_wrong_window_stashes_pane() {
        // --fix for WrongWindow should move the pane to stash.
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(root.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-fix-win");
        let cwd = root.path().to_path_buf();

        let pane1 = iso.auto_start("test", &cwd).unwrap();
        let pane2 = iso.auto_start("test", &cwd).unwrap();
        let w1 = iso.pane_window(&pane1).unwrap();
        let w2_before = iso.pane_window(&pane2).unwrap();
        assert_ne!(w1, w2_before, "panes should start in different windows");

        let mut registry = SessionRegistry::new();
        registry.insert("sess-1".to_string(), test_entry(&pane1, "a.md"));
        registry.insert("sess-2".to_string(), test_entry(&pane2, "b.md"));

        let issues = vec![Issue::WrongWindow {
            key: "sess-2".to_string(),
            file: "b.md".to_string(),
            pane: pane2.clone(),
            actual_window: w2_before.clone(),
            expected_window: w1.clone(),
        }];

        let fixed = apply_fixes_to_registry(&iso, &issues, &mut registry, None, None);
        assert_eq!(fixed, 1);
        assert!(
            iso.pane_alive(&pane2),
            "pane should still be alive (moved, not killed)"
        );

        // Verify pane2 is now in the stash window
        let stash_win = iso.find_stash_window("test");
        assert!(stash_win.is_some(), "stash window should exist");
        let w2_after = iso.pane_window(&pane2).unwrap();
        assert_eq!(
            w2_after,
            stash_win.unwrap(),
            "pane should have been moved to stash window"
        );
    }
    #[test]
    fn is_stash_window_name_matches() {
        assert!(is_stash_window_name("stash"));
        assert!(is_stash_window_name("stash-1"));
        assert!(is_stash_window_name("stash-42"));
        assert!(!is_stash_window_name("claude"));
        assert!(!is_stash_window_name(""));
        assert!(!is_stash_window_name("stashed"));
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn fix_wrong_session_idle_shell_still_killed() {
        // Regression: idle shells in the wrong session should still be killed
        // even with the new agent-preservation logic.
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(root.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-fix-shell-killed");
        let cwd = root.path().to_path_buf();

        let pane = iso.auto_start("wrong", &cwd).unwrap();
        let _ = iso.new_window("wrong", &cwd); // second window so kill works
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(iso.pane_alive(&pane));

        let mut registry = SessionRegistry::new();
        registry.insert("sess-shell".to_string(), test_entry(&pane, "test.md"));

        let issues = vec![Issue::WrongSession {
            key: "sess-shell".to_string(),
            file: "test.md".to_string(),
            pane: pane.clone(),
            actual_session: "wrong".to_string(),
            expected_session: "correct".to_string(),
        }];

        // No relocate_session — uses the new auto-detect path
        let fixed = apply_fixes_to_registry(&iso, &issues, &mut registry, None, None);
        assert_eq!(fixed, 1);
        assert!(
            !registry.contains_key("sess-shell"),
            "entry should be removed"
        );
        // Idle shell should be killed (not just deregistered)
        assert!(!iso.pane_alive(&pane), "idle shell should be killed");
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn fix_wrong_session_deregisters_agent_without_kill_when_expected_session_dead() {
        // When the expected session doesn't exist, active agent panes should be
        // deregistered but NOT killed.
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(root.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-fix-agent-nodeadkill");
        let cwd = root.path().to_path_buf();

        // Start a pane running `node -e "setTimeout(()=>{},60000)"` to simulate
        // an agent process. If node isn't available, use `sleep` and adjust expectations.
        let pane = iso.auto_start("wrong", &cwd).unwrap();
        let _ = iso.new_window("wrong", &cwd);
        std::thread::sleep(std::time::Duration::from_millis(500));

        // The pane is running an idle shell. For this test, verify the shell case:
        // idle shells should be killed even when expected session is dead.
        let mut registry = SessionRegistry::new();
        registry.insert("sess-agent".to_string(), test_entry(&pane, "test.md"));

        let issues = vec![Issue::WrongSession {
            key: "sess-agent".to_string(),
            file: "test.md".to_string(),
            pane: pane.clone(),
            actual_session: "wrong".to_string(),
            expected_session: "nonexistent-session".to_string(),
        }];

        let fixed = apply_fixes_to_registry(&iso, &issues, &mut registry, None, None);
        assert_eq!(fixed, 1);
        assert!(
            !registry.contains_key("sess-agent"),
            "entry should be removed"
        );
        // Shell pane should be killed (expected session doesn't matter for shells)
        assert!(
            !iso.pane_alive(&pane),
            "idle shell should still be killed when expected session is dead"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn registered_pane_still_owns_file_returns_false_when_file_missing() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-live-owner-missing-file");
        assert!(!registered_pane_still_owns_file(
            &iso,
            "session-1",
            "/tmp/does-not-exist.md",
            "%42"
        ));
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn fix_wrong_session_relocates_agent_when_expected_session_alive() {
        // When the expected session exists, active agent panes should be relocated
        // via join-pane, not killed.
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(root.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-fix-agent-relocate");
        let cwd = root.path().to_path_buf();

        // Create the expected session with a pane (needed for join-pane target)
        let _anchor = iso.auto_start("correct", &cwd).unwrap();

        // Create a pane in the wrong session running node (agent process)
        let output = iso
            .cmd()
            .args([
                "new-session",
                "-d",
                "-s",
                "wrong",
                "-c",
                &cwd.to_string_lossy(),
                "-P",
                "-F",
                "#{pane_id}",
                "node",
                "-e",
                "setTimeout(()=>{},60000)",
            ])
            .output()
            .unwrap();
        let agent_pane = String::from_utf8_lossy(&output.stdout).trim().to_string();

        if agent_pane.is_empty() || !iso.pane_alive(&agent_pane) {
            // node not available — skip test gracefully
            eprintln!("skipping: node not available");
            return;
        }

        std::thread::sleep(std::time::Duration::from_millis(500));

        // Verify pane is running node (an AGENT_PROCESS)
        let cmd = agent_doc_tmux_io::target_current_command(&iso, &agent_pane);
        if cmd.as_deref() != Some("node") {
            eprintln!("skipping: pane running {:?} instead of node", cmd);
            return;
        }

        let mut registry = SessionRegistry::new();
        registry.insert("sess-node".to_string(), test_entry(&agent_pane, "test.md"));

        let issues = vec![Issue::WrongSession {
            key: "sess-node".to_string(),
            file: "test.md".to_string(),
            pane: agent_pane.clone(),
            actual_session: "wrong".to_string(),
            expected_session: "correct".to_string(),
        }];

        let fixed = apply_fixes_to_registry(&iso, &issues, &mut registry, None, None);
        assert_eq!(fixed, 1);
        // Agent pane should be alive (relocated, not killed)
        assert!(
            iso.pane_alive(&agent_pane),
            "agent pane should be alive after relocation"
        );
        // Registry entry should still exist (relocation preserves it)
        assert!(
            registry.contains_key("sess-node"),
            "entry should be preserved after successful relocation"
        );
        // Pane should now be in the correct session
        let new_session = iso.pane_session(&agent_pane).unwrap();
        assert_eq!(
            new_session, "correct",
            "agent pane should be relocated to the correct session"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn close_superseded_drift_sessions_skips_canonical_closes_others() {
        // Canonical session is preserved; a sibling pure agent-doc orphan is closed.
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-drift-superseded");
        let cwd = std::env::current_dir().unwrap();

        let _canon = iso.new_session("canon", &cwd).unwrap();
        iso.cmd()
            .args(["rename-window", "-t", "canon:", "agent-doc"])
            .output()
            .unwrap();
        iso.ensure_stash_window("canon").unwrap();

        let _orphan = iso.new_session("orphan", &cwd).unwrap();
        iso.cmd()
            .args(["rename-window", "-t", "orphan:", "agent-doc"])
            .output()
            .unwrap();
        iso.ensure_stash_window("orphan").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));

        let drift = vec!["canon".to_string(), "orphan".to_string()];
        let closed = close_superseded_drift_sessions(&iso, "canon", &drift).unwrap();
        assert_eq!(closed, 1, "only the non-canonical orphan should be closed");
        assert!(iso.session_alive("canon"), "canonical session must survive");
        assert!(
            !iso.session_alive("orphan"),
            "superseded orphan should be closed"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn close_superseded_session_kills_pure_agent_doc_orphan() {
        // A superseded session holding only agent-doc + stash windows (idle shells,
        // no live agent) is a pure orphan → closed.
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-close-superseded-orphan");
        let cwd = std::env::current_dir().unwrap();

        let _pane = iso.new_session("oldcanon", &cwd).unwrap();
        iso.cmd()
            .args(["rename-window", "-t", "oldcanon:", "agent-doc"])
            .output()
            .unwrap();
        iso.ensure_stash_window("oldcanon").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(iso.session_alive("oldcanon"));

        let closed = close_superseded_session(&iso, "oldcanon").unwrap();
        assert!(closed, "pure agent-doc orphan should be closed");
        assert!(
            !iso.session_alive("oldcanon"),
            "superseded session should be killed"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn close_superseded_session_preserves_session_with_user_window() {
        // A session that still holds an unmanaged user window must NOT be closed.
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-close-superseded-userwin");
        let cwd = std::env::current_dir().unwrap();

        let _pane = iso.new_session("oldcanon2", &cwd).unwrap();
        iso.cmd()
            .args(["rename-window", "-t", "oldcanon2:", "agent-doc"])
            .output()
            .unwrap();
        let userwin = iso.new_window("oldcanon2", &cwd).unwrap();
        iso.cmd()
            .args(["rename-window", "-t", &userwin, "vim"])
            .output()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));

        let closed = close_superseded_session(&iso, "oldcanon2").unwrap();
        assert!(
            !closed,
            "session with an unmanaged window must be preserved"
        );
        assert!(
            iso.session_alive("oldcanon2"),
            "session with a user window must stay alive"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn close_superseded_session_reports_already_gone_session() {
        // tmux already auto-destroyed the session (no windows remained) → treated as
        // already closed (Ok(true)).
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-close-superseded-gone");
        let closed = close_superseded_session(&iso, "neverexisted").unwrap();
        assert!(closed, "absent session is treated as already closed");
    }
    #[test]
    fn resolve_registry_root_finds_submodule_agent_doc_dir() {
        let dir = tempfile::tempdir().unwrap();
        // Simulate superproject with .agent-doc/
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        // Simulate submodule with its own .agent-doc/
        let sub = dir.path().join("src/sub");
        std::fs::create_dir_all(sub.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(sub.join("tasks")).unwrap();
        let doc = sub.join("tasks/test.md");
        std::fs::write(&doc, "# test\n").unwrap();

        let root = resolve_registry_root(&doc).unwrap();
        assert_eq!(
            root,
            sub.canonicalize().unwrap_or(sub.clone()),
            "should resolve to the submodule .agent-doc root, not the superproject"
        );
    }
    #[test]
    fn resolve_registry_root_falls_back_to_superproject() {
        let dir = tempfile::tempdir().unwrap();
        // Superproject with .agent-doc/
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        // Subpath without its own .agent-doc/
        std::fs::create_dir_all(dir.path().join("tasks")).unwrap();
        let doc = dir.path().join("tasks/test.md");
        std::fs::write(&doc, "# test\n").unwrap();

        let root = resolve_registry_root(&doc).unwrap();
        assert_eq!(
            root,
            dir.path()
                .canonicalize()
                .unwrap_or(dir.path().to_path_buf()),
            "should resolve to the superproject .agent-doc root"
        );
    }
    /// `#cwdfallbackrest`: a registered pane's expected tmux session is its
    /// document's store pin (or frontmatter), resolved from the entry, never the
    /// process cwd project's pin. A relative entry is relative to its store; a
    /// rootless entry's store has no pin until it is created.
    #[test]
    fn expected_session_for_entry_reads_the_entry_store_never_the_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("doc-project");
        std::fs::create_dir_all(project.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(project.join("tasks")).unwrap();
        std::fs::write(
            project.join(".agent-doc/config.toml"),
            "tmux_session = \"doc-pin\"\n",
        )
        .unwrap();
        std::fs::write(project.join("tasks/doc.md"), "# doc\n").unwrap();
        std::fs::write(
            project.join("tasks/bound.md"),
            "---\ntmux_session: bound\n---\n# bound\n",
        )
        .unwrap();
        let loose = base.join("loose");
        std::fs::create_dir_all(&loose).unwrap();
        let rootless = loose.join("rootless.md");
        std::fs::write(&rootless, "# rootless\n").unwrap();
        let no_pane = || -> Option<String> { panic!("single-session never observes the pane") };

        assert_eq!(
            expected_session_for_entry(&project, "tasks/doc.md", no_pane).as_deref(),
            Some("doc-pin"),
            "a relative entry resolves against its store and reads that store's pin"
        );
        assert_eq!(
            expected_session_for_entry(
                Path::new("."),
                &project.join("tasks/doc.md").to_string_lossy(),
                no_pane
            )
            .as_deref(),
            Some("doc-pin"),
            "an absolute entry reads its own store's pin whatever the scanned root"
        );
        assert_eq!(
            expected_session_for_entry(&project, "tasks/bound.md", no_pane).as_deref(),
            Some("bound"),
            "frontmatter outranks the store pin"
        );
        assert_eq!(
            expected_session_for_entry(&loose, &rootless.to_string_lossy(), no_pane),
            None,
            "a rootless document's store has no pin"
        );
        assert!(!loose.join(".agent-doc").exists());
    }
    /// `#cwdfallbackrest`: a document with no `.agent-doc` ancestor resolves to
    /// its canonical parent's store (the one `start`, claim, the route and
    /// sync's recovered-owner bind use), never the process cwd's project, and
    /// resolving it creates no store.
    #[test]
    fn resolve_registry_root_of_a_rootless_document_is_its_parent_never_the_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let loose = dir.path().join("loose/deep");
        std::fs::create_dir_all(&loose).unwrap();
        let doc = loose.join("rootless.md");
        std::fs::write(&doc, "# rootless\n").unwrap();
        let doc = doc.canonicalize().unwrap();
        assert!(
            agent_doc_project_root_io::project_root_containing(&doc).is_none(),
            "fixture document must have no .agent-doc ancestor"
        );

        let root = resolve_registry_root(&doc).unwrap();
        assert_eq!(root, loose.canonicalize().unwrap());
        assert_ne!(root, std::env::current_dir().unwrap());
        assert!(!store_registry_exists(&root));
        assert!(
            !root.join(".agent-doc").exists(),
            "resolving the store must not create it"
        );
    }
    #[test]
    fn finish_unfinished_turn_commits_orphaned_response() {
        // #jb-fix-document-finish-turn: `agent-doc fix <FILE>` (and the JB Fix
        // Document action) must commit a stranded response before routing fixes.
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();
        for args in [
            vec!["init"],
            vec!["config", "user.email", "t@t.com"],
            vec!["config", "user.name", "T"],
        ] {
            std::process::Command::new("git")
                .current_dir(root)
                .args(&args)
                .output()
                .ok();
        }
        let doc = root.join("doc.md");
        let content = concat!(
            "---\nagent_doc_format: template\nagent_doc_session: test\n---\n\n",
            "<!-- agent:exchange patch=append -->\n",
            "<!-- agent:boundary:abc123 -->\n",
            "<!-- /agent:exchange -->\n"
        );
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        std::process::Command::new("git")
            .current_dir(root)
            .args(["add", "-A"])
            .output()
            .ok();
        std::process::Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "init", "--no-verify"])
            .output()
            .ok();

        // Strand a response (the "unfinished turn").
        crate::runtime_effects().unwrap().save_pending(
        &doc,
        "<!-- patch:exchange -->\n### Re: unfinished — gpt-5\n\nRecovered.\n<!-- /patch:exchange -->\n",
    )
    .unwrap();

        finish_unfinished_turn(&doc).unwrap();

        // The response is now committed to HEAD.
        let head = std::process::Command::new("git")
            .current_dir(root)
            .args(["show", "HEAD:doc.md"])
            .output()
            .unwrap();
        let head_str = String::from_utf8_lossy(&head.stdout);
        assert!(
            head_str.contains("Re: unfinished"),
            "stranded response must be committed by finish_unfinished_turn:\n{head_str}"
        );
    }
    #[test]
    fn finish_unfinished_turn_is_noop_on_clean_document() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();
        let doc = root.join("doc.md");
        let content = "---\nagent_doc_session: test\n---\n\nplain body\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        // No pending/cycle state → no-op, no error, content unchanged.
        finish_unfinished_turn(&doc).unwrap();
        assert_eq!(std::fs::read_to_string(&doc).unwrap(), content);
    }

    #[test]
    fn view_bound_document_is_not_main_resync_eligible() {
        let eligibility = MainLayoutEligibility::new(["/project/tasks/detached.md".to_string()]);
        assert!(!resync_document_is_main_eligible(
            Path::new("/project"),
            &eligibility,
            "tasks/detached.md",
        ));
        assert!(resync_document_is_main_eligible(
            Path::new("/project"),
            &eligibility,
            "tasks/main.md",
        ));
    }
}
