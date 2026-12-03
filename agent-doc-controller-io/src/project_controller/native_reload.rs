//! `#installstrandsreplica` — native cdylib reload admission and the deferred
//! intent that re-arms it.
//!
//! `#deploy-just-do-it` mandates a `make install` after every fix, and install
//! fans a typed `reload_library` intent out to every hot-reload-capable editor
//! process. Retiring a native generation discards the Lazily replicas it owns;
//! the JetBrains handoff re-registers them, but that re-registration does not
//! converge for a document that is attached and mid-cycle. The binary then sees
//! `editor_attached_model_missing`, `missing_replica` recovery exhausts, and the
//! disk descent is correctly refused — so the session that ordered the install
//! cannot close itself out.
//!
//! The gate is [`agent_doc_supervisor::lifecycle::native_reload_admission`], the
//! same open-cycle fact the recycle and restart paths read. A deferred reload is
//! recorded here and published by the owning supervisor's idle watch once the
//! cycle closes, so the editor reaches the current generation without an
//! operator step.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Marker file, under a project's `.agent-doc/`, naming the cdylib version whose
/// reload was deferred because an attached document was mid-cycle.
pub const PENDING_NATIVE_RELOAD_FILE: &str = "pending-lib-reload";

/// Path of the deferred-reload marker for `project_root`.
pub fn pending_native_reload_path(project_root: &Path) -> PathBuf {
    project_root
        .join(".agent-doc")
        .join(PENDING_NATIVE_RELOAD_FILE)
}

/// An open cycle blocks a native handoff until closeout or recovery settles
/// it. An unreadable projection also keeps the editor on its current build.
pub fn document_cycle_blocks_native_reload(file: &Path) -> bool {
    match agent_doc_cycle_state_io::load_with_closeout_projection(file) {
        Ok(Some(state)) => state.is_open(),
        Ok(None) => false,
        Err(_) => true,
    }
}

/// Documents a native generation handoff on `project_root` could strand.
///
/// `#editorendpointzero-reloadgate`: the first cut of this gate read the attached
/// set from `reliable_sync_status.registrations` alone, and that record **can be
/// empty while the editor is alive and listening on its PID-scoped socket** — the
/// same hole the fan-out's own socket-discovery fallback exists for. With no
/// candidates there is nothing to find an open cycle on, so the gate published
/// silently. Measured 2026-09-12 18:25 on this project: `agent-doc-bugs.md` held
/// open `cycle-1789236397866` in `state.db`, its replica was registered in the ops
/// log, and `lib-install` still reported `0 deferred mid-cycle`.
///
/// `open_supervisor_documents` is the independent source: it walks live
/// `agent-doc start --route-owned` processes, so it does not consult the editor
/// record at all, and a document with an open cycle is exactly a document with a
/// live supervisor. Both sources are unioned and scoped to this project.
///
/// The result is project-scoped input to the process-scoped planner below. A native
/// generation belongs to one editor process, not one project endpoint, so callers
/// must merge these candidates by editor pid before deciding whether to publish.
pub fn native_reload_candidate_documents<R, S>(
    registration_paths: R,
    supervisor_documents: S,
    project_root: &Path,
) -> Vec<PathBuf>
where
    R: IntoIterator<Item = String>,
    S: IntoIterator<Item = PathBuf>,
{
    let mut candidates: BTreeSet<PathBuf> = BTreeSet::new();
    for path in registration_paths {
        if path.is_empty() {
            continue;
        }
        candidates.insert(PathBuf::from(path));
    }
    candidates.extend(supervisor_documents);
    candidates
        .into_iter()
        .filter(|path| path.starts_with(project_root))
        .collect()
}

/// The process-scoped native generation decision (`#reloadgateperprocess`).
///
/// One editor process can expose endpoints in several projects while all of those
/// endpoints share the same loaded cdylib. The adapter therefore gathers every
/// document attributable to a pid first and asks this owner for one decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeReloadProcessAdmission {
    Publish,
    Defer { blocking_document: PathBuf },
}

/// Attribute one project's documents to its editor processes.
///
/// Registration paths carry exact `(pid, document)` ownership. A supervisor path
/// absent from that projection is deliberately attached to every listening pid for
/// the project: this is the fail-closed bridge for the observed empty-registration
/// state. Known documents remain pid-specific, so an unrelated editor process is
/// not pinned merely because another process has an open cycle.
pub fn native_reload_process_documents<R, S, P>(
    registration_documents: R,
    supervisor_documents: S,
    endpoint_pids: P,
    project_root: &Path,
) -> BTreeMap<u64, BTreeSet<PathBuf>>
where
    R: IntoIterator<Item = (u64, String)>,
    S: IntoIterator<Item = PathBuf>,
    P: IntoIterator<Item = u64>,
{
    let mut documents = BTreeMap::<u64, BTreeSet<PathBuf>>::new();
    for pid in endpoint_pids {
        documents.entry(pid).or_default();
    }

    let mut attributed = BTreeSet::new();
    for (pid, path) in registration_documents {
        if path.is_empty() {
            continue;
        }
        let path = PathBuf::from(path);
        if !path.starts_with(project_root) {
            continue;
        }
        attributed.insert(path.clone());
        documents.entry(pid).or_default().insert(path);
    }

    for path in supervisor_documents {
        if !path.starts_with(project_root) || attributed.contains(&path) {
            continue;
        }
        for process_documents in documents.values_mut() {
            process_documents.insert(path.clone());
        }
    }
    documents
}

/// Decide whether one editor process may retire its current native generation.
pub fn native_reload_process_admission<I>(documents: I) -> NativeReloadProcessAdmission
where
    I: IntoIterator<Item = PathBuf>,
{
    native_reload_process_admission_with(
        documents,
        document_cycle_blocks_native_reload,
        open_cycle_replica_already_stranded,
    )
}

/// `replicastrandreload`: [`native_reload_process_admission`] with its two
/// facts injected.
///
/// The open-cycle gate exists so a handoff cannot discard the Lazily replica of
/// a document that is mid-cycle. A document whose editor authority is attached
/// but whose replica is ALREADY missing has nothing left to strand: the handoff
/// cannot make it worse, and the next generation's re-registration is exactly
/// its recovery. Deferring for it is circular — the cycle cannot close while
/// the replica is missing, and the replica cannot return while the reload waits
/// for the cycle to close. Measured 2026-12-03 on `agent-doc-bugs.md` and
/// `sdk-dev.md`: `admin reload-lib` reported `deferred mid-cycle` because of
/// the failed closeout's own open cycle, while respond, session-check and the
/// Stop hook all failed closed on the missing replica.
///
/// `replica_already_stranded` must answer `true` only on positive evidence
/// (the controller reports the attached editor's model missing); an unreadable
/// probe keeps the deferral, so a live replica is never retired on a guess.
pub fn native_reload_process_admission_with<I>(
    documents: I,
    cycle_blocks: impl Fn(&Path) -> bool,
    replica_already_stranded: impl Fn(&Path) -> bool,
) -> NativeReloadProcessAdmission
where
    I: IntoIterator<Item = PathBuf>,
{
    for file in documents.into_iter().collect::<BTreeSet<_>>() {
        if cycle_blocks(&file) && !replica_already_stranded(&file) {
            return NativeReloadProcessAdmission::Defer {
                blocking_document: file,
            };
        }
    }
    NativeReloadProcessAdmission::Publish
}

/// Positive evidence that an open cycle's document has already lost its
/// replica: the running controller reports the attached editor's model missing.
///
/// Any other answer — a live replica, a detached document, no controller, or a
/// failed read — is not evidence, and the open cycle keeps deferring the reload.
pub fn open_cycle_replica_already_stranded(file: &Path) -> bool {
    let stranded = matches!(
        crate::project_controller::revision_via_controller_model_read_for_doc(
            file,
            "native_reload_gate",
        ),
        Ok(Some(
            agent_doc_crdt_relay_io::CurrentRevision::EditorAttachedMissingReplica
        ))
    );
    if stranded {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "reload_library_admitted_stranded_cycle file={} \
                 reason=open_cycle_replica_already_missing \
                 effect=new_generation_reregisters_replica (replicastrandreload)",
                file.display(),
            ),
        );
    }
    stranded
}

/// Record that `lib_version`'s reload was deferred for `project_root`.
///
/// Best-effort: the marker only re-arms a fan-out that install already reported,
/// so a project with no writable `.agent-doc/` loses the re-arm, never the
/// deferral that protects the open cycle.
pub fn record_pending_native_reload(project_root: &Path, lib_version: &str) {
    let path = pending_native_reload_path(project_root);
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    let _ = std::fs::write(&path, lib_version);
}

/// The cdylib version whose reload is pending for `project_root`, if any.
pub fn read_pending_native_reload(project_root: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(pending_native_reload_path(project_root)).ok()?;
    let version = raw.trim();
    if version.is_empty() {
        return None;
    }
    Some(version.to_string())
}

/// Drop the deferred-reload marker for `project_root`.
pub fn clear_pending_native_reload(project_root: &Path) {
    let _ = std::fs::remove_file(pending_native_reload_path(project_root));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_project() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::create_dir_all(dir.path().join(".agent-doc/snapshots")).expect("state dir");
        dir
    }

    /// `#installstrandsreplica`: the fact the gate reads, measured against real
    /// cycle state on both sides of closeout. An open cycle is exactly the
    /// window in which retiring the native generation strands the document's
    /// replica; once the cycle commits, holding the editor back would freeze it
    /// on a stale build for nothing.
    #[test]
    fn open_cycle_blocks_the_reload_and_a_committed_one_releases_it() {
        let dir = setup_project();
        let doc = dir.path().join("doc.md");
        std::fs::write(&doc, "body").expect("write doc");

        agent_doc_cycle_state_io::start_preflight(&doc, Some("snap"), Some("body"))
            .expect("open cycle");
        assert!(
            document_cycle_blocks_native_reload(&doc),
            "an attached document mid-cycle must defer the native generation handoff"
        );

        agent_doc_cycle_state_io::mark_committed(&doc, "evt", Some("snap"), Some("body"))
            .expect("commit cycle");
        assert!(
            !document_cycle_blocks_native_reload(&doc),
            "a committed cycle must publish the reload instead of pinning the old generation"
        );
    }

    /// `#editorendpointzero-reloadgate`: the registration record can be empty while
    /// the editor is alive, and reading the attached set from it alone published the
    /// reload with nothing to check. The supervisor walk does not consult that record.
    #[test]
    fn an_empty_registration_record_still_yields_the_live_supervisor_documents() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let doc = root.join("tasks/agent-doc/agent-doc-bugs.md");

        let candidates = native_reload_candidate_documents(Vec::new(), vec![doc.clone()], root);
        assert_eq!(
            candidates,
            vec![doc],
            "a live supervisor's document must reach the gate even with no editor registration"
        );
    }

    /// The two sources overlap in the healthy case and must not double-count, and a
    /// document served by a different project is not this fan-out's to defer on.
    #[test]
    fn candidates_are_deduplicated_and_scoped_to_the_project() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let doc = root.join("plan.md");
        let foreign = PathBuf::from("/elsewhere/other.md");

        let candidates = native_reload_candidate_documents(
            vec![
                doc.to_string_lossy().to_string(),
                String::new(),
                foreign.to_string_lossy().to_string(),
            ],
            vec![doc.clone(), foreign],
            root,
        );
        assert_eq!(candidates, vec![doc]);
    }

    /// `#reloadgateperprocess`: two project endpoints for the same editor pid
    /// share one native generation. An open cycle reached through either project
    /// must defer that process's single reload decision.
    #[test]
    fn same_editor_process_sees_documents_from_every_project_endpoint() {
        let dir = setup_project();
        let project_a = dir.path().join("a");
        let project_b = dir.path().join("b");
        std::fs::create_dir_all(project_a.join(".agent-doc/snapshots")).expect("project a");
        std::fs::create_dir_all(project_b.join(".agent-doc/snapshots")).expect("project b");
        let doc_a = project_a.join("a.md");
        let doc_b = project_b.join("b.md");
        std::fs::write(&doc_a, "a").expect("doc a");
        std::fs::write(&doc_b, "b").expect("doc b");
        agent_doc_cycle_state_io::start_preflight(&doc_b, Some("snap"), Some("b"))
            .expect("open project-b cycle");

        let mut by_process = native_reload_process_documents(
            vec![(41, doc_a.to_string_lossy().to_string())],
            vec![doc_a.clone()],
            vec![41],
            &project_a,
        );
        for (pid, documents) in native_reload_process_documents(
            vec![(41, doc_b.to_string_lossy().to_string())],
            vec![doc_b.clone()],
            vec![41],
            &project_b,
        ) {
            by_process.entry(pid).or_default().extend(documents);
        }

        assert_eq!(
            native_reload_process_admission(by_process.remove(&41).expect("pid 41")),
            NativeReloadProcessAdmission::Defer {
                blocking_document: doc_b,
            }
        );
    }

    /// Exact registrations keep unrelated editor processes independent: the
    /// process whose document is quiet can publish while the other one defers.
    #[test]
    fn registered_documents_remain_attributed_to_their_editor_process() {
        let dir = setup_project();
        let root = dir.path();
        let quiet = root.join("quiet.md");
        let blocking = root.join("blocking.md");
        std::fs::write(&quiet, "quiet").expect("quiet doc");
        std::fs::write(&blocking, "blocking").expect("blocking doc");
        agent_doc_cycle_state_io::start_preflight(&blocking, Some("snap"), Some("blocking"))
            .expect("open blocking cycle");

        let mut by_process = native_reload_process_documents(
            vec![
                (41, quiet.to_string_lossy().to_string()),
                (42, blocking.to_string_lossy().to_string()),
            ],
            vec![quiet, blocking.clone()],
            vec![41, 42],
            root,
        );
        assert_eq!(
            native_reload_process_admission(by_process.remove(&41).expect("pid 41")),
            NativeReloadProcessAdmission::Publish
        );
        assert_eq!(
            native_reload_process_admission(by_process.remove(&42).expect("pid 42")),
            NativeReloadProcessAdmission::Defer {
                blocking_document: blocking,
            }
        );
    }

    /// When reliable-sync registrations are empty, the live socket pid still
    /// inherits supervised documents and therefore cannot bypass an open cycle.
    #[test]
    fn socket_only_process_inherits_unattributed_supervisor_documents() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let doc = root.join("tasks/plan.md");

        let by_process =
            native_reload_process_documents(Vec::new(), vec![doc.clone()], vec![41], root);
        assert_eq!(by_process.get(&41).cloned(), Some(BTreeSet::from([doc])));
    }

    #[test]
    fn pending_marker_round_trips_and_clears() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        assert_eq!(read_pending_native_reload(root), None);
        record_pending_native_reload(root, "0.35.370");
        assert_eq!(
            read_pending_native_reload(root),
            Some("0.35.370".to_string()),
        );
        clear_pending_native_reload(root);
        assert_eq!(read_pending_native_reload(root), None);
    }

    /// A blank marker is not a version. Treating it as one would fan a
    /// `reload_library` intent out announcing an empty `lib_version`.
    #[test]
    fn blank_marker_reads_as_no_pending_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).expect("state dir");
        std::fs::write(pending_native_reload_path(root), "  \n").expect("write marker");
        assert_eq!(read_pending_native_reload(root), None);
    }

    /// A document with no cycle state at all is not mid-cycle, so an ordinary
    /// install into a quiet project must still publish immediately.
    #[test]
    fn document_without_cycle_state_does_not_block_the_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("plan.md");
        std::fs::write(&file, "# plan\n").expect("write doc");
        assert!(!document_cycle_blocks_native_reload(&file));
    }

    /// `replicastrandreload`: an open cycle whose replica is already missing
    /// cannot be stranded further, so it must not defer the one generation
    /// handoff that re-registers it. Every other open cycle still defers.
    #[test]
    fn an_open_cycle_already_missing_its_replica_does_not_defer_the_reload() {
        let stranded = PathBuf::from("/p/tasks/agent-doc/agent-doc-bugs.md");
        let healthy = PathBuf::from("/p/tasks/plan.md");
        let quiet = PathBuf::from("/p/tasks/quiet.md");

        let open = |file: &Path| file != quiet.as_path();
        let missing = |file: &Path| file == stranded.as_path();

        assert_eq!(
            native_reload_process_admission_with(vec![stranded.clone()], open, missing),
            NativeReloadProcessAdmission::Publish,
            "the stranded cycle's own document must not pin the generation that would rebuild it"
        );
        assert_eq!(
            native_reload_process_admission_with(
                vec![stranded.clone(), healthy.clone(), quiet.clone()],
                open,
                missing,
            ),
            NativeReloadProcessAdmission::Defer {
                blocking_document: healthy,
            },
            "a sibling open cycle with a live replica still defers the process-wide handoff"
        );
        assert_eq!(
            native_reload_process_admission_with(vec![stranded.clone()], open, |_| false),
            NativeReloadProcessAdmission::Defer {
                blocking_document: stranded,
            },
            "without positive missing-replica evidence the open cycle keeps deferring"
        );
    }

    /// No controller answers in a fixture, so the production probe has no
    /// positive evidence and an open cycle keeps deferring (fail closed).
    #[test]
    fn the_production_stranded_probe_fails_closed_without_controller_evidence() {
        let dir = setup_project();
        let doc = dir.path().join("doc.md");
        std::fs::write(&doc, "body").expect("write doc");
        agent_doc_cycle_state_io::start_preflight(&doc, Some("snap"), Some("body"))
            .expect("open cycle");

        assert!(!open_cycle_replica_already_stranded(&doc));
        assert_eq!(
            native_reload_process_admission(vec![doc.clone()]),
            NativeReloadProcessAdmission::Defer {
                blocking_document: doc,
            }
        );
    }
}
