//! Extracted from `write.rs` (large-module split). See parent module for context.

use super::*;
#[cfg(test)]
use agent_doc_supervisor::ipc_protocol::{IpcMethod, IpcResponse};

pub(crate) fn prune_dead_entries_for_target_in_registry<F>(
    registry: &mut tmux_router::Registry,
    target: &Path,
    base_dir: &Path,
    mut pane_alive: F,
) -> Vec<(String, tmux_router::RegistryEntry)>
where
    F: FnMut(&str) -> bool,
{
    let matcher = ResyncTargetMatcher::new(target, base_dir);
    let removed: Vec<(String, tmux_router::RegistryEntry)> = registry
        .iter()
        .filter(|(key, entry)| {
            (matcher.same_document_path(&entry.file) || matcher.same_document_path(key))
                && !pane_alive(&entry.pane)
        })
        .map(|(key, entry)| (key.clone(), entry.clone()))
        .collect();

    for (key, _) in &removed {
        registry.remove(key);
    }

    removed
}

pub(crate) fn prune_targeted_in(
    tmux: &Tmux,
    target: &Path,
    base_dir: &Path,
) -> Result<Vec<(String, tmux_router::RegistryEntry)>> {
    // A store that does not exist yet has nothing to prune and is not created
    // by pruning it (`#rootlessstorecreate`).
    if !store_registry_exists(base_dir) {
        return Ok(Vec::new());
    }
    let registry_path = agent_doc_session_registry_io::registry_path_in(base_dir);
    let _lock = agent_doc_session_registry_io::registry_lock::acquire(
        &registry_path,
        "prune registry rows",
    )?;
    let mut registry = agent_doc_session_registry_io::load_in(base_dir)?;
    // `#adsessreap1`: prune an entry whose pane degraded `claude → zsh`. The
    // pane is still alive to tmux but owns no agent, so the stale registry entry
    // must be removed like a dead-pane entry.
    let removed =
        prune_dead_entries_for_target_in_registry(&mut registry, target, base_dir, |pane| {
            agent_doc_supervisor_process::session_liveness::pane_owns_live_agent(tmux, pane)
        });
    if !removed.is_empty() {
        agent_doc_session_registry_io::save_in(base_dir, &registry)?;
    }
    Ok(removed)
}

pub fn apply_targeted_fix_for_route(
    tmux: &Tmux,
    target_file: &Path,
) -> Result<TargetDocumentFixOutcome> {
    let target = resolve_target_file(target_file)?;
    let base_dir = resolve_registry_root(&target)?;
    if !store_registry_exists(&base_dir) {
        // `#cwdfallbackrest`: no store yet means no binding to prune or repair;
        // only a live owner pane may be re-registered (fenced, creating the
        // store as `start` would).
        let recovered = recover_target_document_pane_in(tmux, &target, &base_dir)?;
        return Ok(TargetDocumentFixOutcome {
            reregistered_owner: recovered.reregistered_owner,
            killed_redundant_stash_panes: recovered.killed_redundant_stash_panes,
            ..TargetDocumentFixOutcome::default()
        });
    }
    let main_layout_eligibility =
        agent_doc_controller_io::project_controller::main_layout_eligibility(&base_dir)?;
    if !resync_document_is_main_eligible(
        &base_dir,
        &main_layout_eligibility,
        &target.to_string_lossy(),
    ) {
        return Ok(TargetDocumentFixOutcome::default());
    }
    let removed = prune_targeted_in(tmux, &target, &base_dir)?;
    let mut outcome = TargetDocumentFixOutcome {
        pruned_dead_entries: removed.len(),
        ..TargetDocumentFixOutcome::default()
    };
    let recovered = recover_target_document_pane_in(tmux, &target, &base_dir)?;
    outcome.reregistered_owner = recovered.reregistered_owner;
    outcome.killed_redundant_stash_panes = recovered.killed_redundant_stash_panes;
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
        outcome.fixed_issues = apply_fixes_with_base_and_main_layout_eligibility(
            tmux,
            &issues,
            None,
            Some(&base_dir),
            Some(&target),
            &main_layout_eligibility,
        )?;
    }
    Ok(outcome)
}

/// Quietly prune dead panes and deduplicate entries for the provided tmux server.
/// Returns the number of registry entries removed.
pub fn prune_with_tmux(tmux: &Tmux) -> Result<usize> {
    prune_with_tmux_timed(tmux).map(|(removed, _)| removed)
}

pub fn prune_with_tmux_timed(tmux: &Tmux) -> Result<(usize, Vec<PrunePhaseTiming>)> {
    prune_with_tmux_timed_in_mode(tmux, PruneCleanupMode::Full)
}

pub fn prune_with_tmux_timed_in_mode(
    tmux: &Tmux,
    cleanup_mode: PruneCleanupMode,
) -> Result<(usize, Vec<PrunePhaseTiming>)> {
    tracing::debug!("resync::prune start");
    let mut timings = Vec::new();
    // `#testisolationleaks`: a test whose CWD is its checkout has no CWD
    // registry to prune, and must not sweep the configured tmux server for it.
    if !agent_doc_session_registry_io::cwd_registry_in_test_scope() {
        return Ok((0, timings));
    }
    let registry_path = agent_doc_session_registry_io::registry_path();
    // Keep one coherent ownership snapshot for the whole cleanup pass. A dead
    // registered pane must be diagnosed before tmux-router forgets its document
    // and session identity, and it must not become eligible for retained-dead
    // pane deletion merely because the preceding phase removed its row.
    let registry_before_prune = agent_doc_session_registry_io::load()?;
    capture_registered_dead_pane_diagnostics(tmux, &registry_before_prune);
    let removed = record_prune_phase(&mut timings, "prune_registry", || {
        tmux_router::prune(&registry_path, tmux)
    })?;
    if removed > 0 {
        tracing::debug!(removed, "resync: pruned stale sessions");
        eprintln!("resync: pruned {} stale session(s)", removed);
    }
    let skip_expensive_stash_cleanup = cleanup_mode == PruneCleanupMode::SkipExpensiveStashCleanup;
    let preserve_live_agent_stash_panes =
        cleanup_mode == PruneCleanupMode::PreserveLiveAgentStashPanes && removed == 0;

    // Fetch metadata once. Repeated safe-passive no-op syncs can skip window
    // metadata, stash cleanup, and process-classifying retained dead panes while
    // still pruning the registry.
    let windows = if skip_expensive_stash_cleanup {
        record_prune_phase(&mut timings, "prune_fetch_windows", WindowMeta::new)
    } else {
        record_prune_phase(&mut timings, "prune_fetch_windows", || {
            fetch_all_window_metadata(tmux)
        })
    };
    let panes = record_prune_phase(&mut timings, "prune_fetch_panes", || {
        fetch_all_pane_metadata(tmux)
    });

    // Purge idle stash panes (but do NOT return active panes from stash).
    // return_stashed_panes_bulk was removed from the automatic prune path because
    // it caused a stash-bounce loop: sync stashes unwanted panes → prune returns them
    // → next sync stashes them again. Active panes should stay in stash until the
    // reconciler explicitly needs them. Use `agent-doc resync --fix` for manual recovery.
    if skip_expensive_stash_cleanup {
        record_prune_phase(&mut timings, "prune_stash_windows", || {});
        record_prune_phase(&mut timings, "prune_stash_panes", || {});
    } else {
        record_prune_phase(&mut timings, "prune_stash_windows", || {
            purge_stash_windows_bulk(tmux, &windows, &panes)
        });
        record_prune_phase(&mut timings, "prune_stash_panes", || {
            if preserve_live_agent_stash_panes {
                purge_unregistered_stash_panes_bulk_in_mode(tmux, &windows, &panes, true)
            } else {
                purge_unregistered_stash_panes_bulk(tmux, &windows, &panes)
            }
        });
    }
    if should_prune_dead_non_stash(cleanup_mode) {
        record_prune_phase(&mut timings, "prune_dead_non_stash", || {
            purge_unregistered_dead_non_stash_panes_bulk_with_registry(
                tmux,
                &panes,
                &registry_before_prune,
            )
        });
    } else {
        record_prune_phase(&mut timings, "prune_dead_non_stash", || {});
    }
    Ok((removed, timings))
}

fn capture_registered_dead_pane_diagnostics(tmux: &Tmux, registry: &tmux_router::Registry) {
    for (key, entry) in registry {
        if !tmux.pane_dead(&entry.pane) {
            continue;
        }
        let session_id = registry_entry_session_id(key, entry);
        if let Err(err) = crate::sync::pane_repair::capture_dead_pane_diagnostics(
            tmux,
            Path::new(&entry.file),
            session_id,
            &entry.pane,
            Some(&entry.window),
        ) {
            eprintln!(
                "resync: failed to capture retained-dead pane diagnostics for {}: {}",
                entry.pane, err
            );
        }
    }
}

fn should_prune_dead_non_stash(cleanup_mode: PruneCleanupMode) -> bool {
    cleanup_mode != PruneCleanupMode::SkipExpensiveStashCleanup
}

/// Quietly prune dead panes and deduplicate entries.
/// Called automatically before route, sync, and claim operations.
/// Returns the number of registry entries removed.
pub fn prune() -> Result<usize> {
    let tmux = agent_doc_tmux_io::configured_tmux();
    prune_with_tmux(&tmux)
}

/// Purge stash windows where all panes are idle shells.
///
/// Safe criteria:
/// 1. Window name is "stash" (never touch "claude" or user-named windows)
/// 2. ALL panes are running idle shells (not claude/agent-doc/etc.)
/// 3. Window was created more than 30 seconds ago (grace period for auto-start)
pub(crate) fn purge_stash_windows(tmux: &Tmux) {
    let output = agent_doc_tmux_io::list_windows_all(
        tmux,
        "#{window_id}\t#{window_name}\t#{window_activity}",
    );
    let output = match output {
        Ok(output) => output,
        _ => return,
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    for line in output.lines() {
        let parts: Vec<&str> = line.splitn(3, '\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let (window_id, window_name, activity_str) = (parts[0], parts[1], parts[2]);

        // Only target "stash" windows
        if window_name != "stash" {
            continue;
        }

        // Grace period: skip if last activity was within 30 seconds
        if let Ok(activity) = activity_str.parse::<u64>()
            && now.saturating_sub(activity) < 30
        {
            continue;
        }

        // Check that ALL panes are idle shells
        let pane_output =
            agent_doc_tmux_io::list_panes(tmux, Some(window_id), "#{pane_current_command}");
        let pane_output = match pane_output {
            Ok(output) => output,
            _ => continue,
        };

        let all_idle = pane_output.lines().all(|cmd| {
            matches!(
                pane_process_kind_from_current_command(cmd),
                TmuxPaneProcessKind::IdleShell(_)
            )
        });

        if all_idle {
            if let Err(e) = agent_doc_tmux_io::kill_window(tmux, window_id) {
                eprintln!("resync: failed to purge stash window {}: {}", window_id, e);
            } else {
                eprintln!("resync: purged stash window {} (all panes idle)", window_id);
            }
        }
    }
}

/// Purge unregistered panes in stash windows.
///
/// Kills individual panes in stash windows that are:
/// 1. Not registered in the durable registry (orphaned)
/// 2. Running idle shells OR agent-doc/claude/node processes
/// 3. Leaves other user processes (corky, vim, etc.) alive
///
/// After purging panes, kills any stash window that becomes empty.
pub(crate) fn purge_unregistered_stash_panes(tmux: &Tmux) {
    let registry = agent_doc_session_registry_io::load().unwrap_or_default();
    purge_unregistered_stash_panes_with_registry(tmux, &registry);
}

/// Testable inner function that accepts a registry parameter.
pub(crate) fn purge_unregistered_stash_panes_with_registry(
    tmux: &Tmux,
    registry: &tmux_router::Registry,
) {
    let project_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let live_supervisors = agent_doc_supervisor_io::ipc::active_supervisor_pids(&project_root);
    purge_unregistered_stash_panes_with_registry_and_supervisors(tmux, registry, &live_supervisors);
}

pub(crate) fn purge_unregistered_stash_panes_with_registry_and_supervisors(
    tmux: &Tmux,
    registry: &tmux_router::Registry,
    live_supervisors: &[(String, u32)],
) {
    let current_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut pane_context_cache = PaneProjectContextCache::default();
    let registered_panes: std::collections::HashSet<&str> =
        registry.values().map(|e| e.pane.as_str()).collect();

    let output =
        agent_doc_tmux_io::list_windows_all(tmux, "#{window_id}\t#{window_name}\t#{session_name}");
    let output = match output {
        Ok(output) => output,
        _ => return,
    };

    let mut killed_count = 0;

    for line in output.lines() {
        let parts: Vec<&str> = line.splitn(3, '\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let (window_id, window_name, session_name) = (parts[0], parts[1], parts[2]);

        if !is_stash_window_name(window_name) {
            continue;
        }

        let panes = tmux.list_window_panes(window_id).unwrap_or_default();
        if panes.is_empty() {
            continue;
        }

        // Check each pane individually.
        // Only kill idle shells — never kill agent processes (agent-doc, claude, node)
        // even if unregistered, because the registry can go stale and an active Claude
        // session should never be killed automatically.
        let mut panes_to_kill = Vec::new();
        for pane_id in &panes {
            if registered_panes.contains(pane_id.as_str()) {
                continue; // Registered — leave it
            }
            let pane_root = pane_project_root(tmux, pane_id);
            let registered_in_pane_root = pane_root
                .as_ref()
                .filter(|root| **root != current_root)
                .is_some_and(|root| {
                    registry_for_project_root(&mut pane_context_cache, root)
                        .values()
                        .any(|entry| entry.pane == *pane_id)
                });
            if registered_in_pane_root {
                // #cross-project-stash-pane-condition: this is correct cross-project
                // preservation, not an error. Route it to ops_log telemetry instead of
                // stderr so it does not pollute the IDE/route error surface (the JB
                // plugin renders resync stderr as an error). Keep the skip behavior.
                agent_doc_ops_log_io::log_op(
                    &current_root,
                    &format!(
                        "resync: stash pane {} ({}) is registered in its own project root — skipping kill",
                        pane_id, session_name
                    ),
                );
                continue;
            }
            if tmux.pane_dead(pane_id) {
                panes_to_kill.push(pane_id.clone());
                continue;
            }
            if let Some(owner_file) = live_owned_registered_file_for_pane(tmux, pane_id, registry)
                .or_else(|| {
                    pane_root
                        .as_ref()
                        .filter(|root| **root != current_root)
                        .and_then(|root| {
                            let pane_registry =
                                registry_for_project_root(&mut pane_context_cache, root);
                            live_owned_registered_file_for_pane(tmux, pane_id, pane_registry)
                        })
                })
            {
                eprintln!(
                    "resync: stash pane {} ({}) is unregistered but still owns {} — skipping kill",
                    pane_id, session_name, owner_file
                );
                continue;
            }
            if let Some(supervisor_session) =
                pane_hosts_live_supervisor_session(tmux, pane_id, live_supervisors).or_else(|| {
                    pane_root
                        .as_ref()
                        .filter(|root| **root != current_root)
                        .and_then(|root| {
                            let pane_live_supervisors =
                                live_supervisors_for_project_root(&mut pane_context_cache, root);
                            pane_hosts_live_supervisor_session(tmux, pane_id, pane_live_supervisors)
                        })
                })
            {
                eprintln!(
                    "resync: stash pane {} ({}) is unregistered but still hosts live supervisor {} — skipping kill",
                    pane_id, session_name, supervisor_session
                );
                continue;
            }
            match classify_pane_process(tmux, pane_id) {
                TmuxPaneProcessKind::IdleShell(_) => panes_to_kill.push(pane_id.clone()),
                TmuxPaneProcessKind::Agent(_) => panes_to_kill.push(pane_id.clone()),
                TmuxPaneProcessKind::Foreign(_) | TmuxPaneProcessKind::UnknownTransient => {}
            }
        }

        for pane_id in &panes_to_kill {
            if let Err(e) = tmux.kill_pane(pane_id) {
                eprintln!("resync: failed to kill stash pane {}: {}", pane_id, e);
            } else {
                killed_count += 1;
            }
        }

        // If we killed all panes in this stash window, tmux auto-removes it.
        // If some survived (user processes), log them.
        let remaining = panes.len() - panes_to_kill.len();
        if remaining > 0 && !panes_to_kill.is_empty() {
            eprintln!(
                "resync: purged {} of {} panes from stash {} in session '{}' ({} user-process panes remain)",
                panes_to_kill.len(),
                panes.len(),
                window_id,
                session_name,
                remaining
            );
        }
    }

    if killed_count > 0 {
        eprintln!("resync: purged {} orphaned stash pane(s)", killed_count);
    }
}

#[cfg(test)]
mod tests {
    #![allow(unused_imports)]
    use super::*;
    use tmux_router::{IsolatedTmux, Registry as SessionRegistry, RegistryEntry as SessionEntry};

    /// `#prunetestisolation`: the project a live-tmux purge test runs in.
    ///
    /// The stash purge resolves every unregistered stash pane's
    /// `#{pane_current_path}` to its nearest `.agent-doc` ancestor and, when
    /// that root differs from the process CWD, opens that root's session
    /// registry. A test that started its panes in its crate checkout collapsed
    /// them up to whatever ancestor holds `.agent-doc/` (the superproject, or
    /// `$HOME` when `~/.agent-doc/state.db` exists), and the stash window's
    /// placeholder pane inherits the tmux client's CWD the same way. Opening
    /// that live `state.db` trips the `#testisolationleaks` guard. So the test
    /// owns one temp project root: the panes start there, the tmux client runs
    /// there, and it is the CWD project the purge compares against.
    struct PurgeTestProject {
        // Restore the CWD before the temp root is removed.
        _cwd: ScopedCurrentDir,
        root: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl PurgeTestProject {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
            let root = dir.path().canonicalize().unwrap();
            let cwd = ScopedCurrentDir::set(&root);
            Self {
                _cwd: cwd,
                root,
                _dir: dir,
            }
        }

        /// Positive control: every live pane on the test server resolves to
        /// this project, so the purge never consults another root's registry.
        /// Without it a leaked pane only fails where some ancestor happens to
        /// hold `.agent-doc/`, and passes silently everywhere else.
        fn assert_owns_every_pane(&self, tmux: &IsolatedTmux) {
            let output = tmux
                .cmd()
                .args(["list-panes", "-a", "-F", "#{pane_id}\t#{pane_dead}"])
                .output()
                .unwrap();
            let listing = String::from_utf8_lossy(&output.stdout);
            let live_panes: Vec<&str> = listing
                .lines()
                .filter_map(|line| line.split_once('\t'))
                .filter(|(_, dead)| *dead != "1")
                .map(|(pane, _)| pane)
                .collect();
            assert!(!live_panes.is_empty(), "test server has no live panes");
            for pane in live_panes {
                assert_eq!(
                    pane_project_root(tmux, pane).as_deref(),
                    Some(self.root.as_path()),
                    "pane {pane} must resolve to the test's own project root"
                );
            }
        }
    }
    #[test]
    fn prune_dead_entries_for_target_only_removes_matching_file() {
        let dir = tempfile::tempdir().unwrap();
        let doc_a = dir.path().join("a.md");
        let doc_b = dir.path().join("b.md");
        std::fs::write(&doc_a, "# A\n").unwrap();
        std::fs::write(&doc_b, "# B\n").unwrap();
        let target = doc_a.canonicalize().unwrap();

        let mut registry = SessionRegistry::new();
        registry.insert("sess-a".to_string(), test_entry("%dead-a", "a.md"));
        registry.insert("a.md".to_string(), test_entry("%dead-key", ""));
        registry.insert("live-a".to_string(), test_entry("%live-a", "a.md"));
        registry.insert(
            "sess-b".to_string(),
            test_entry("%dead-b", &doc_b.to_string_lossy()),
        );

        let removed =
            prune_dead_entries_for_target_in_registry(&mut registry, &target, dir.path(), |pane| {
                pane == "%live-a"
            });
        assert_eq!(
            removed.len(),
            2,
            "only dead rows for the target should be pruned"
        );
        assert!(!registry.contains_key("sess-a"));
        assert!(!registry.contains_key("a.md"));
        assert!(registry.contains_key("live-a"));
        assert!(registry.contains_key("sess-b"));
    }
    #[test]
    fn safe_passive_prune_skips_dead_non_stash_scan() {
        assert!(!should_prune_dead_non_stash(
            PruneCleanupMode::SkipExpensiveStashCleanup
        ));
        assert!(should_prune_dead_non_stash(PruneCleanupMode::Full));
        assert!(should_prune_dead_non_stash(
            PruneCleanupMode::PreserveLiveAgentStashPanes
        ));
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn prune_captures_and_preserves_registered_dead_pane_for_the_cleanup_pass() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let doc = dir.path().join("crashed.md");
        std::fs::write(&doc, "# Crashed\n").unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-prune-retained-dead-evidence");
        let live_pane = iso.auto_start("test", dir.path()).unwrap();
        let dead_pane = iso.split_window(&live_pane, dir.path(), "-dh").unwrap();
        iso.enable_remain_on_exit(&dead_pane).unwrap();
        drive_pane_to_retained_dead(
            &iso,
            &dead_pane,
            "printf 'crash evidence\\n'; exit 17",
            std::time::Duration::from_secs(6),
        );

        let mut registry = SessionRegistry::new();
        registry.insert(
            "crash-session".to_string(),
            test_entry(&dead_pane, &doc.to_string_lossy()),
        );
        agent_doc_session_registry_io::save(&registry).unwrap();

        let (removed, _) = prune_with_tmux_timed(&iso).unwrap();

        assert_eq!(removed, 1, "the dead registry row should be pruned");
        assert!(
            iso.pane_dead(&dead_pane),
            "the pane registered at pass start must remain inspectable through that pass"
        );
        let capture_dir = dir.path().join(".agent-doc/logs/dead-panes");
        assert!(
            std::fs::read_dir(capture_dir)
                .unwrap()
                .any(|entry| entry.is_ok()),
            "the pane tail should be persisted before its ownership row is removed"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn detect_dead_pane_not_flagged_as_issue() {
        // Dead panes are handled by prune(), not detect_issues.
        // detect_issues should skip dead panes entirely.
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-dead");

        let mut registry = SessionRegistry::new();
        registry.insert("dead-session".to_string(), test_entry("%99999", "test.md"));

        let issues = detect_issues_in_registry(&iso, &registry);
        assert!(
            issues.is_empty(),
            "dead panes should not generate issues (handled by prune), got: {:?}",
            issues.iter().map(|i| i.to_string()).collect::<Vec<_>>()
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn purge_kills_unregistered_shell_in_stash() {
        // An unregistered idle shell in the stash should be killed.
        let project = PurgeTestProject::new();
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-purge-shell");
        let cwd = project.root.clone();

        let pane1 = iso.auto_start("test", &cwd).unwrap();
        let pane2 = iso.split_window(&pane1, &cwd, "-dh").unwrap();

        // Move pane2 to stash (it will be running a shell)
        iso.stash_pane(&pane2, "test").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));

        assert!(iso.pane_alive(&pane2), "pane2 should be alive in stash");

        // Empty registry — pane2 is not registered
        let registry = SessionRegistry::new();
        project.assert_owns_every_pane(&iso);
        purge_unregistered_stash_panes_with_registry(&iso, &registry);

        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            !iso.pane_alive(&pane2),
            "unregistered shell in stash should be killed"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn purge_preserves_registered_pane_in_stash() {
        // A registered pane in stash should NOT be killed.
        let project = PurgeTestProject::new();
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-purge-registered");
        let cwd = project.root.clone();

        let pane1 = iso.auto_start("test", &cwd).unwrap();
        let pane2 = iso.split_window(&pane1, &cwd, "-dh").unwrap();
        iso.stash_pane(&pane2, "test").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));

        // Registry with pane2 registered
        let mut registry = SessionRegistry::new();
        registry.insert("registered-sess".to_string(), test_entry(&pane2, "test.md"));

        project.assert_owns_every_pane(&iso);
        purge_unregistered_stash_panes_with_registry(&iso, &registry);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            iso.pane_alive(&pane2),
            "registered pane in stash should survive purge"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn purge_preserves_user_process_in_stash() {
        // A pane running a user process (not shell/agent) should NOT be killed.
        let project = PurgeTestProject::new();
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-purge-userproc");
        let cwd = project.root.clone();

        let pane1 = iso.auto_start("test", &cwd).unwrap();
        let output = iso
            .cmd()
            .args([
                "split-window",
                "-t",
                &pane1,
                "-d",
                "-h",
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
        let pane2 = String::from_utf8_lossy(&output.stdout).trim().to_string();

        // Move to stash
        iso.stash_pane(&pane2, "test").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));

        let registry = SessionRegistry::new();
        project.assert_owns_every_pane(&iso);
        purge_unregistered_stash_panes_with_registry(&iso, &registry);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            iso.pane_alive(&pane2),
            "user process (sleep) in stash should survive purge"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn purge_kills_unregistered_agent_in_stash_without_live_owner() {
        let project = PurgeTestProject::new();
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-purge-agent-no-owner");
        let cwd = project.root.clone();
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_agent_doc(dir.path());

        let pane1 = iso.auto_start("test", &cwd).unwrap();
        let pane2 = iso.split_window(&pane1, &cwd, "-dh").unwrap();
        respawn_pane_with_shell_command(&iso, &pane2, &format!("exec {}", script.display()));
        let _ = wait_for_pane_contains(&iso, &pane2, "\n>", std::time::Duration::from_secs(3));
        iso.stash_pane(&pane2, "test").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));

        let registry = SessionRegistry::new();
        project.assert_owns_every_pane(&iso);
        purge_unregistered_stash_panes_with_registry(&iso, &registry);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            !iso.pane_alive(&pane2),
            "unregistered agent pane with no live owner should be killed"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn purge_unregistered_stash_panes_kills_retained_dead_stash_pane() {
        let project = PurgeTestProject::new();
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-purge-dead-stash");
        let cwd = project.root.clone();
        let pane1 = iso.auto_start("test", &cwd).unwrap();
        let pane2 = iso.split_window(&pane1, &cwd, "-dh").unwrap();
        iso.enable_remain_on_exit(&pane2).unwrap();
        drive_pane_to_retained_dead(
            &iso,
            &pane2,
            "printf 'dead stash\\n'; exit 11",
            std::time::Duration::from_secs(6),
        );
        iso.stash_pane(&pane2, "test").unwrap();
        assert!(
            wait_for_pane_in_stash_window(&iso, "test", &pane2, std::time::Duration::from_secs(3)),
            "dead pane should move into stash before purge"
        );

        project.assert_owns_every_pane(&iso);
        purge_unregistered_stash_panes_with_registry(&iso, &SessionRegistry::new());
        assert!(
            wait_for_pane_removed(&iso, &pane2, std::time::Duration::from_secs(3)),
            "retained dead stash pane should be removed during purge"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn purge_preserves_unregistered_agent_in_stash_with_live_supervisor() {
        let project = PurgeTestProject::new();
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-purge-agent-live-supervisor");
        let cwd = project.root.clone();
        let dir = tempfile::tempdir().unwrap();
        let script = write_mock_agent_doc(dir.path());
        let pane1 = iso.auto_start("test", &cwd).unwrap();
        let pane2 = iso.split_window(&pane1, &cwd, "-dh").unwrap();
        respawn_pane_with_shell_command(&iso, &pane2, &format!("exec {}", script.display()));
        let _ = wait_for_pane_contains(&iso, &pane2, "\n>", std::time::Duration::from_secs(3));
        let live_pid = wait_for_process_pid(
            &script.display().to_string(),
            std::time::Duration::from_secs(3),
        );
        let mut ipc = agent_doc_supervisor_io::ipc::SupervisorIpc::start(
            dir.path(),
            "super-live",
            move |method| match method {
                IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": live_pid })),
                IpcMethod::State => IpcResponse::ok(serde_json::json!({ "running": true })),
                IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                    IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
                }
                IpcMethod::Restart { .. }
                | IpcMethod::Stop { .. }
                | IpcMethod::StopAgent { .. }
                | IpcMethod::Unclaim => IpcResponse::ok_empty(),
            },
        )
        .unwrap();
        iso.stash_pane(&pane2, "test").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));

        let live_supervisors = agent_doc_supervisor_io::ipc::active_supervisor_pids(dir.path());
        project.assert_owns_every_pane(&iso);
        purge_unregistered_stash_panes_with_registry_and_supervisors(
            &iso,
            &SessionRegistry::new(),
            &live_supervisors,
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            iso.pane_alive(&pane2),
            "unregistered stash pane with a live supervisor should survive purge"
        );
        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn purge_preserves_unregistered_agent_in_stash_with_live_owner() {
        let project = PurgeTestProject::new();
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-purge-agent-live-owner");
        let cwd = project.root.clone();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let script = write_mock_agent_doc(dir.path());
        let doc = dir.path().join("test.md");
        std::fs::write(&doc, "# Test\n").unwrap();
        let session_id = "sess-live-owner";

        let stale_pane = iso.auto_start("test", &cwd).unwrap();
        let live_pane = iso.split_window(&stale_pane, &cwd, "-dh").unwrap();
        launch_mock_agent_doc(&iso, &live_pane, &script, &doc);
        let live_pid = wait_for_process_pid(
            &script.display().to_string(),
            std::time::Duration::from_secs(3),
        );
        let mut ipc = agent_doc_supervisor_io::ipc::SupervisorIpc::start(
            dir.path(),
            session_id,
            move |method| match method {
                IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": live_pid })),
                IpcMethod::State => IpcResponse::ok(serde_json::json!({ "running": true })),
                IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                    IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
                }
                IpcMethod::Restart { .. }
                | IpcMethod::Stop { .. }
                | IpcMethod::StopAgent { .. }
                | IpcMethod::Unclaim => IpcResponse::ok_empty(),
            },
        )
        .unwrap();
        iso.stash_pane(&live_pane, "test").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));

        let mut registry = SessionRegistry::new();
        registry.insert(
            session_id.to_string(),
            test_entry(&stale_pane, &doc.to_string_lossy()),
        );

        project.assert_owns_every_pane(&iso);
        purge_unregistered_stash_panes_with_registry(&iso, &registry);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            iso.pane_alive(&live_pane),
            "unregistered agent pane that still owns a registered file should survive purge"
        );
        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn prune_targeted_in_uses_submodule_registry() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("resync-test-submod-prune");

        let dir = tempfile::tempdir().unwrap();
        // Superproject with .agent-doc/
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        // Submodule with its own .agent-doc/ and registry
        let sub = dir.path().join("src/sub");
        std::fs::create_dir_all(sub.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(sub.join("tasks")).unwrap();
        let doc = sub.join("tasks/test.md");
        std::fs::write(&doc, "# test\n").unwrap();

        // Register in the submodule's durable registry with a dead pane
        let mut registry = SessionRegistry::new();
        let canonical = doc.canonicalize().unwrap_or(doc.clone());
        registry.insert(
            canonical.to_string_lossy().to_string(),
            test_entry("%99998", &canonical.to_string_lossy()),
        );
        agent_doc_session_registry_io::save_in(&sub, &registry).unwrap();

        // Superproject registry should be empty
        agent_doc_session_registry_io::save_in(dir.path(), &SessionRegistry::new()).unwrap();

        let target = canonical;
        let removed = prune_targeted_in(&iso, &target, &sub).unwrap();
        assert_eq!(
            removed.len(),
            1,
            "should find and prune the dead entry from the submodule registry"
        );

        // Verify the submodule registry is now empty
        let after = agent_doc_session_registry_io::load_in(&sub).unwrap();
        assert!(
            after.is_empty(),
            "submodule registry should be empty after prune"
        );
    }
}
