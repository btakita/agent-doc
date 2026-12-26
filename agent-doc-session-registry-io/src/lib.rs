//! Session registry filesystem adapters.
//!
//! Owns the canonical SQLite-backed session registry location, point-in-time
//! lookup helpers, and tmux-router registry normalization for loaded snapshots.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tmux_router::registry::canonical_registry_key_in;
use tmux_router::registry::normalize_registry;
use tmux_router::{Registry, RegistryEntry};

pub use agent_doc_session_registry::{
    SessionIdentityClaim, SessionIdentityConflict, SessionIdentityObservation, SessionIdentityOwner,
};

pub mod dispatch_registry;
pub mod pane_document;
pub mod registration;
pub mod registry_lock;
pub mod tmux_server;

pub const SESSIONS_FILE: &str = ".agent-doc/state.db";

/// Return the path to the sessions registry file relative to CWD.
pub fn registry_path() -> PathBuf {
    PathBuf::from(SESSIONS_FILE)
}

/// Return the path to the sessions registry file under `base_dir`.
pub fn registry_path_in(base_dir: &Path) -> PathBuf {
    base_dir.join(SESSIONS_FILE)
}

/// Load the session registry from durable controller state.
///
/// This is not locked internally. Callers performing read-modify-write must
/// take the registry lock first (`registry_lock::acquire`, `#registrylockbound`).
pub fn load() -> Result<Registry> {
    if !cwd_registry_in_test_scope() {
        return Ok(Registry::default());
    }
    load_in(&std::env::current_dir()?)
}

/// Whether this process may use the CWD registry ([`registry_path`]).
///
/// `#testisolationleaks`: the working directory is ambient. In production it
/// is the project the operator runs in, and this is always true. In a test it
/// is the crate checkout. The CWD registry paths used to open and create that
/// checkout's `.agent-doc/state.db` and `state.db.lock`, and in the main
/// checkout that is a live project's ledger. A test process whose CWD is
/// outside its runtime scope therefore has no CWD registry: [`load`] answers
/// empty, and CWD-registry maintenance (prune, claim validation) is skipped.
/// An explicit [`load_in`]/[`save_in`] outside the scope still fails the test.
pub fn cwd_registry_in_test_scope() -> bool {
    std::env::current_dir()
        .map(|cwd| agent_doc_fs::path_in_test_runtime_scope(&cwd))
        .unwrap_or(true)
}

/// Load the session registry from `base_dir/.agent-doc/state.db`.
pub fn load_in(base_dir: &Path) -> Result<Registry> {
    agent_doc_sqlite::state_store::ensure_state_db_connections_allowed()?;
    let path = registry_path_in(base_dir);
    // `#testisolationleaks`: the registry opens (and creates) `state.db`
    // directly, and the CWD-relative entry points resolve it from the working
    // directory, which for a test is its checkout, not its temp root.
    agent_doc_fs::guard_test_runtime_target(&path, "a session registry state.db open");
    tmux_router::registry::load_registry(&path)
        .with_context(|| format!("failed to load registry from {}", path.display()))
}

/// The session registry of the store at `base_dir`, or an empty one when that
/// store has no registry yet.
///
/// A document-scoped *read* (claim's occupancy and `--window` fallback,
/// resync's targeted repair, `terminal`'s session scan) resolves the
/// document's store (`project_root_or_file_parent`) and reads it here: a
/// store that does not exist holds no binding, and reading it must never
/// create it (`#rootlessstorecreate`, `#cwdfallbackrest`). [`load_in`] opens,
/// and so creates, `state.db`.
pub fn load_existing_in(base_dir: &Path) -> Result<Registry> {
    if !registry_path_in(base_dir).is_file() {
        return Ok(Registry::default());
    }
    load_in(base_dir)
}

/// Save the session registry to durable controller state.
///
/// This is not locked internally. Callers must hold `tmux_router::RegistryLock`
/// before saving a read-modify-write update.
pub fn save(registry: &Registry) -> Result<()> {
    save_in(&std::env::current_dir()?, registry)
}

/// Save the session registry to `base_dir/.agent-doc/state.db`.
pub fn save_in(base_dir: &Path, registry: &Registry) -> Result<()> {
    agent_doc_sqlite::state_store::ensure_state_db_connections_allowed()?;
    let path = registry_path_in(base_dir);
    agent_doc_fs::guard_test_runtime_target(&path, "a session registry state.db write");
    let registry = normalize_registry(base_dir, registry.clone());
    tmux_router::registry::save_registry(&path, &registry)
        .with_context(|| format!("failed to save registry to {}", path.display()))
}

/// Remove registry-only bindings that still match the caller's observed owners.
/// The caller holds the registry lock. The SQL comparison also protects against
/// intervening metadata writers that don't use that advisory lock.
pub fn remove_legacy_bindings_in(
    base_dir: &Path,
    bindings: &[(&str, &RegistryEntry)],
) -> Result<()> {
    if bindings.is_empty() {
        return Ok(());
    }
    let path = registry_path_in(base_dir);
    agent_doc_fs::guard_test_runtime_target(&path, "a session registry state.db write");
    let mut conn = agent_doc_sqlite::write_lock::open_state_db_file(&path)?;
    remove_legacy_bindings(&mut conn, bindings)
        .with_context(|| format!("failed to remove registry bindings from {}", path.display()))
}

fn remove_legacy_bindings(
    conn: &mut agent_doc_sqlite::state_store::Connection,
    bindings: &[(&str, &RegistryEntry)],
) -> Result<()> {
    let transaction = agent_doc_sqlite::immediate_transaction(conn)?;
    // Use the same defaults as the registry-only rows in tmux-router's
    // projection, where metadata written by older versions can contain NULLs.
    let mut delete = transaction.prepare(
        "DELETE FROM registry_entries AS binding
         WHERE document_id = ?1 AND pane = ?2
           AND COALESCE(session_id, '') = ?3
           AND COALESCE(pid, 0) = ?4 AND COALESCE(started, '0') = ?5
           AND COALESCE(supervisor_instance_id, '') = ?6
           AND COALESCE(file, document_id) = ?7
           AND NOT EXISTS (SELECT 1 FROM documents WHERE document_id = binding.document_id)",
    )?;
    for (key, owner) in bindings {
        delete.execute((
            key,
            &owner.pane,
            &owner.session_id,
            owner.pid,
            &owner.started,
            &owner.supervisor_instance_id,
            &owner.file,
        ))?;
    }
    drop(delete);
    transaction.commit()?;
    Ok(())
}

/// Look up the pane ID for a session in CWD's registry.
pub fn lookup(session_id: &str) -> Result<Option<String>> {
    let registry = load()?;
    Ok(agent_doc_session_registry::session_pane(
        &registry, session_id,
    ))
}

/// Look up the pane ID for a session in a specific base directory's registry.
pub fn lookup_in(base_dir: &Path, session_id: &str) -> Result<Option<String>> {
    let registry = load_in(base_dir)?;
    Ok(agent_doc_session_registry::session_pane(
        &registry, session_id,
    ))
}

/// Look up a full registry entry in CWD's registry.
pub fn lookup_entry(session_id: &str) -> Result<Option<RegistryEntry>> {
    let registry = load()?;
    Ok(agent_doc_session_registry::session_entry(
        &registry, session_id,
    ))
}

/// Look up a full registry entry in a specific base directory.
pub fn lookup_entry_in(base_dir: &Path, session_id: &str) -> Result<Option<RegistryEntry>> {
    let registry = load_in(base_dir)?;
    Ok(agent_doc_session_registry::session_entry(
        &registry, session_id,
    ))
}

/// Look up the registry entry bound to `file` under `base_dir`.
pub fn lookup_file_entry_in(base_dir: &Path, file: &Path) -> Result<Option<RegistryEntry>> {
    let registry = load_in(base_dir)?;
    let registry_key = canonical_registry_key_in(base_dir, &file.display().to_string());
    Ok(registry.get(&registry_key).cloned())
}

/// Project the durable ownership claim for a document-carried session identity.
///
/// A copied markdown document can carry another document's session UUID. The
/// first durable registration owns that identity; later documents must receive
/// a fresh identity before any pane, actor, or supervisor lookup is attempted.
pub fn session_identity_claim_in(
    base_dir: &Path,
    session_id: &str,
    file: &Path,
) -> Result<agent_doc_session_registry::SessionIdentityClaim> {
    if let Some(claim) = durable_session_identity_claim_in(base_dir, session_id, file)? {
        return Ok(claim);
    }
    let registry = load_in(base_dir)?;
    Ok(agent_doc_session_registry::session_identity_claim(
        base_dir,
        &registry,
        session_id,
        &file.display().to_string(),
    ))
}

/// Project session identity ownership from the immutable typed event stream.
///
/// `None` is the compatibility state for identities first registered before
/// `document_session_identity_observed` existed. The adapter supplies the
/// current canonical path hash so the pure policy can recognize legacy
/// half-rekeyed rename observations without consulting the filesystem itself.
pub fn durable_session_identity_claim_in(
    base_dir: &Path,
    session_id: &str,
    file: &Path,
) -> Result<Option<SessionIdentityClaim>> {
    let resolved_file = if file.is_absolute() {
        file.to_path_buf()
    } else {
        base_dir.join(file)
    };
    let canonical_file = std::fs::canonicalize(&resolved_file).unwrap_or(resolved_file);
    let document_hash = agent_doc_hash::document_id_for_path(&canonical_file);
    let conn = agent_doc_sqlite::state_store::open_state_db_with_timeout(
        base_dir,
        Duration::from_secs(2),
    )?;
    let events = agent_doc_sqlite::state_store::load_state_events_by_fact_type_from_db(
        &conn,
        "document_session_identity_observed",
    )?;
    let mut observations = Vec::with_capacity(events.len());
    for status in events {
        let event: agent_doc_state_backbone::StateEvent =
            serde_json::from_str(&status.payload_json).with_context(|| {
                format!(
                    "invalid document-session identity event {} at sequence {}",
                    status.event_id, status.sequence
                )
            })?;
        if let agent_doc_state_backbone::StateFact::DocumentSessionIdentityObserved {
            document_hash,
            canonical_path,
            session_id,
        } = event.fact
        {
            observations.push(SessionIdentityObservation {
                sequence: status.sequence,
                document_hash,
                file: canonical_path,
                session_id,
            });
        }
    }
    Ok(agent_doc_session_registry::durable_session_identity_claim(
        base_dir,
        &observations,
        session_id,
        &file.display().to_string(),
        &document_hash,
    ))
}

/// Remove a session from CWD's registry under the registry lock.
pub fn deregister(session_id: &str) -> Result<bool> {
    deregister_in(&std::env::current_dir()?, session_id)
}

/// Remove a session from `base_dir`'s registry under the registry lock.
pub fn deregister_in(base_dir: &Path, session_id: &str) -> Result<bool> {
    let registry_path = registry_path_in(base_dir);
    let _lock = crate::registry_lock::acquire(&registry_path, "deregister a session")?;
    let mut registry = load_in(base_dir)?;
    let removed = agent_doc_session_registry::remove_session_by_id(&mut registry, session_id);
    if removed {
        save_in(base_dir, &registry)?;
    }
    Ok(removed)
}

/// Update registry entries for `session_id` after its document path changes.
///
/// Returns the number of entries rewritten. This is a focused read-modify-write
/// helper because callers must hold the same registry lock used by all other
/// registry mutations.
pub fn update_session_file_in(
    base_dir: &Path,
    session_id: &str,
    file: &Path,
    canonical_file: &Path,
) -> Result<u32> {
    let registry_path = registry_path_in(base_dir);
    if !registry_path.exists() {
        return Ok(0);
    }
    let _lock =
        crate::registry_lock::acquire(&registry_path, "move a session to a new document path")?;
    let mut registry = load_in(base_dir)?;
    let doc_path = file.to_string_lossy().to_string();
    let canonical_path = canonical_file.to_string_lossy().to_string();
    let destination_key = canonical_registry_key_in(base_dir, &canonical_path);
    let mut updated = 0u32;
    let matching_keys = registry
        .iter()
        .filter_map(|(key, entry)| (entry.session_id == session_id).then_some(key.clone()))
        .collect::<Vec<_>>();
    for key in matching_keys {
        let Some(mut entry) = registry.remove(&key) else {
            continue;
        };
        let changed =
            key != destination_key || (entry.file != doc_path && entry.file != canonical_path);
        entry.file = doc_path.clone();
        if let Some(existing) = registry.get(&destination_key) {
            anyhow::ensure!(
                existing.session_id == session_id,
                "cannot move session {session_id} registry entry to {canonical_path}: destination belongs to session {}",
                existing.session_id,
            );
        }
        registry.insert(destination_key.clone(), entry);
        if changed {
            updated += 1;
        }
    }
    if updated > 0 {
        save_in(base_dir, &registry)?;
    }
    Ok(updated)
}

/// Rewrite only the physical pane/window placement for one existing document.
///
/// Detached editor-view lifecycle effects preserve the logical session id,
/// supervisor identity, process, and document. They may therefore update the
/// registry only after the tmux receipt proves that the same pane moved. A
/// mismatched or absent pane fails closed instead of manufacturing ownership.
pub fn update_file_pane_placement_in(
    base_dir: &Path,
    file: &Path,
    expected_pane: &str,
    window_id: &str,
) -> Result<bool> {
    let registry_path = registry_path_in(base_dir);
    if !registry_path.exists() {
        return Ok(false);
    }
    let _lock = crate::registry_lock::acquire(&registry_path, "update a pane placement")?;
    let mut registry = load_in(base_dir)?;
    let key = canonical_registry_key_in(base_dir, &file.to_string_lossy());
    let Some(entry) = registry.get_mut(&key) else {
        return Ok(false);
    };
    anyhow::ensure!(
        entry.pane == expected_pane,
        "refusing registry placement update for {}: pane {} owns it, expected {}",
        file.display(),
        entry.pane,
        expected_pane,
    );
    if entry.window == window_id {
        return Ok(true);
    }
    entry.window = window_id.to_string();
    save_in(base_dir, &registry)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tmux_router::registry::canonical_registry_key_in;

    /// `#testisolationleaks`: a lib test's working directory is its crate
    /// checkout. The CWD registry used to open (and create) that checkout's
    /// `.agent-doc/state.db`. In the main checkout that ledger is a live
    /// project's, and the leak left `.agent-doc/` directories in crate dirs.
    #[test]
    fn the_cwd_registry_of_a_test_process_never_touches_the_checkout() {
        let cwd = std::env::current_dir().unwrap();
        assert!(
            !agent_doc_fs::path_in_test_runtime_scope(&cwd),
            "a lib test runs from its crate checkout, outside the temp-root scope"
        );
        assert!(!cwd_registry_in_test_scope());
        let db = registry_path_in(&cwd);
        let existed = db.exists();
        assert!(load().unwrap().is_empty());
        assert_eq!(lookup("any-session").unwrap(), None);
        assert_eq!(
            db.exists(),
            existed,
            "the CWD registry was opened or created"
        );
    }

    #[test]
    fn an_explicit_registry_outside_the_test_scope_fails_the_test() {
        let refused = std::panic::catch_unwind(|| {
            let _ = load_in(Path::new("/agent-doc-testisolationleaks/live-project"));
        })
        .expect_err("a test opened a registry outside its runtime scope");
        let message = refused
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(message.contains("#testisolationleaks"), "{message}");
    }

    fn entry(session_id: &str, pane: &str, file: &str) -> RegistryEntry {
        RegistryEntry {
            pane: pane.to_string(),
            pid: 12345,
            cwd: "/tmp".to_string(),
            started: "2026-01-01T00:00:00Z".to_string(),
            session_id: session_id.to_string(),
            file: file.to_string(),
            window: String::new(),
            supervisor_instance_id: String::new(),
        }
    }

    #[test]
    fn load_empty_returns_empty_registry() {
        let dir = TempDir::new().unwrap();
        let registry = load_in(dir.path()).unwrap();
        assert!(registry.is_empty());
    }

    #[test]
    fn save_load_roundtrip_normalizes_file_key() {
        let dir = TempDir::new().unwrap();
        let mut registry = Registry::new();
        registry.insert(
            "test-session".to_string(),
            entry("test-session", "%42", "test.md"),
        );

        save_in(dir.path(), &registry).unwrap();

        let loaded = load_in(dir.path()).unwrap();
        let key = canonical_registry_key_in(dir.path(), "test.md");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[&key].pane, "%42");
    }

    #[test]
    fn remove_legacy_bindings_waits_for_a_writer_and_preserves_a_replaced_owner() {
        let dir = TempDir::new().unwrap();
        let old_path = canonical_registry_key_in(dir.path(), "old.md");
        let new_path = canonical_registry_key_in(dir.path(), "new.md");
        let old_owner = entry("old-session", "%42", "old.md");
        let stale_owner = entry("new-session", "%43", "new.md");
        let current_owner = entry("new-session", "%44", "new.md");
        save_in(
            dir.path(),
            &Registry::from([
                (old_path.clone(), old_owner.clone()),
                (new_path.clone(), current_owner),
            ]),
        )
        .unwrap();

        let db = registry_path_in(dir.path());
        let worker = agent_doc_sqlite::write_lock::open_state_db_file(&db).unwrap();
        agent_doc_sqlite::write_lock::run_while_write_lock_held(&db, worker, move |conn| {
            remove_legacy_bindings(conn, &[(&old_path, &old_owner), (&new_path, &stale_owner)])
        })
        .unwrap();

        let registry = load_in(dir.path()).unwrap();
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.values().next().unwrap().pane, "%44");
    }

    #[test]
    fn lookup_finds_pane_by_session_id_after_normalization() {
        let dir = TempDir::new().unwrap();
        let mut registry = Registry::new();
        registry.insert(
            "legacy-key".to_string(),
            entry("lookup-session", "%77", "lookup.md"),
        );
        save_in(dir.path(), &registry).unwrap();

        assert_eq!(
            lookup_in(dir.path(), "lookup-session").unwrap().as_deref(),
            Some("%77")
        );
    }

    #[test]
    fn lookup_entry_in_returns_the_registered_document_path() {
        let dir = TempDir::new().unwrap();
        let mut registry = Registry::new();
        registry.insert(
            "legacy-key".to_string(),
            entry("lookup-entry-session", "%78", "old-name.md"),
        );
        save_in(dir.path(), &registry).unwrap();

        let entry = lookup_entry_in(dir.path(), "lookup-entry-session")
            .unwrap()
            .expect("registered session entry");

        assert_eq!(entry.file, "old-name.md");
        assert_eq!(entry.pane, "%78");
    }

    #[test]
    fn lookup_file_entry_finds_canonical_file_owner() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("owned.md");
        std::fs::write(&file, "body").unwrap();
        let mut registry = Registry::new();
        registry.insert(
            file.display().to_string(),
            entry("owner-session", "%79", &file.display().to_string()),
        );
        save_in(dir.path(), &registry).unwrap();

        let entry = lookup_file_entry_in(dir.path(), &file)
            .unwrap()
            .expect("registered owner");
        assert_eq!(entry.session_id, "owner-session");
        assert_eq!(entry.pane, "%79");
    }

    #[test]
    fn update_session_file_rewrites_matching_session_entries() {
        let dir = TempDir::new().unwrap();
        let old_file = dir.path().join("old.md");
        let new_file = dir.path().join("new.md");
        std::fs::write(&old_file, "body").unwrap();
        std::fs::write(&new_file, "body").unwrap();
        let mut registry = Registry::new();
        registry.insert(old_file.display().to_string(), {
            let mut entry = entry("rename-session", "%80", &old_file.display().to_string());
            entry.window = "@12".to_string();
            entry
        });
        save_in(dir.path(), &registry).unwrap();

        let updated =
            update_session_file_in(dir.path(), "rename-session", &new_file, &new_file).unwrap();

        assert_eq!(updated, 1);
        let loaded = load_in(dir.path()).unwrap();
        let destination_key =
            canonical_registry_key_in(dir.path(), &new_file.display().to_string());
        let entry = loaded
            .get(&destination_key)
            .expect("destination registry key");
        assert_eq!(entry.file, new_file.display().to_string());
        assert_eq!(entry.pane, "%80");
        assert_eq!(entry.window, "@12");
        assert_eq!(loaded.len(), 1);
    }

    #[test]
    fn placement_update_preserves_logical_registry_identity() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("placed.md");
        std::fs::write(&file, "body").unwrap();
        let mut registry = Registry::new();
        registry.insert(
            file.display().to_string(),
            entry("placed-session", "%81", &file.display().to_string()),
        );
        save_in(dir.path(), &registry).unwrap();
        let before = lookup_file_entry_in(dir.path(), &file).unwrap().unwrap();

        assert!(update_file_pane_placement_in(dir.path(), &file, "%81", "@14").unwrap());
        let after = lookup_file_entry_in(dir.path(), &file).unwrap().unwrap();
        assert_eq!(after.window, "@14");
        assert_eq!(after.pane, before.pane);
        assert_eq!(after.session_id, before.session_id);
        assert_eq!(after.supervisor_instance_id, before.supervisor_instance_id);
        assert!(update_file_pane_placement_in(dir.path(), &file, "%99", "@15").is_err());
    }

    #[test]
    fn deregister_removes_session_by_id_under_lock() {
        let dir = TempDir::new().unwrap();
        let mut registry = Registry::new();
        registry.insert(
            "legacy-key".to_string(),
            entry("remove-session", "%88", "remove.md"),
        );
        save_in(dir.path(), &registry).unwrap();

        assert!(deregister_in(dir.path(), "remove-session").unwrap());
        assert!(!deregister_in(dir.path(), "remove-session").unwrap());
        assert!(load_in(dir.path()).unwrap().is_empty());
    }
}
