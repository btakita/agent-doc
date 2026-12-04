//! `#unsavedcanonicalcarry`: the canonical text a controller holds ahead of disk.
//!
//! The in-memory retained projection dies with the process. A replacement that
//! registers with no editor frontier used to seed [`RelayHub::from_text`] from
//! disk and then re-project queue attempts, which drops that cut. On 2026-11-05
//! the predecessor's canonical was 383 bytes ahead of disk, no native save
//! receipt had landed, and the successor's 12-byte state vector was a fresh
//! single-peer rebuild of the disk text. Those 383 bytes are not in any
//! surviving artifact, so this record exists so the next replacement can carry
//! the cut instead of reconstructing it.
//!
//! The record is the text and the hash of the disk baseline it diverged from,
//! not a CRDT history. It answers only while disk is still that baseline. A
//! moved disk is left alone, and the record stays for inspection. A failure to
//! read or write one never fails the document edit it describes.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use agent_doc_document_realtime::crdt_relay::TextSnapshot;

/// Project-relative directory of unsaved-canonical records.
const UNSAVED_CANONICAL_DIR: &str = ".agent-doc/state/unsaved-canonical";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Record {
    content_hash: String,
    /// Hash of the committed disk baseline this cut diverged from.
    disk_hash: String,
    #[serde(default)]
    component_structure_fenced: bool,
    content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Remembered {
    Absent,
    /// `content_hash` and `disk_hash` last written, plus the fence flag.
    Persisted(String),
    /// The file holds a different cut than the durable canonical. Leave it.
    Foreign,
}

/// What a cold seed with no editor frontier should start from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ColdSeed {
    Disk,
    Carried {
        content: String,
        component_structure_fenced: bool,
    },
}

fn cache() -> &'static parking_lot::Mutex<std::collections::HashMap<String, Remembered>> {
    static CACHE: std::sync::OnceLock<
        parking_lot::Mutex<std::collections::HashMap<String, Remembered>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::new()))
}

fn remembered_key(content_hash: &str, disk_hash: &str, fenced: bool) -> String {
    format!("{content_hash}\n{disk_hash}\n{fenced}")
}

fn record_path(file: &Path) -> Option<PathBuf> {
    let project_root = agent_doc_project_root_io::project_root_containing(file)?;
    let hash = agent_doc_fs::document_state_hash(file).ok()?;
    Some(
        project_root
            .join(UNSAVED_CANONICAL_DIR)
            .join(format!("{hash}.json")),
    )
}

fn document_key(file: &Path) -> Option<String> {
    agent_doc_fs::document_state_hash(file).ok()
}

fn read_record(path: &Path) -> Result<Option<Record>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to read unsaved canonical {}", path.display()));
        }
    };
    let record: Record = serde_json::from_slice(&bytes)
        .with_context(|| format!("malformed unsaved canonical {}", path.display()))?;
    anyhow::ensure!(
        agent_doc_hash::content_hash(&record.content) == record.content_hash,
        "unsaved canonical hash mismatch {}",
        path.display()
    );
    Ok(Some(record))
}

fn write_record(path: &Path, record: &Record) -> Result<()> {
    let payload = serde_json::to_vec(record).context("failed to encode unsaved canonical")?;
    agent_doc_fs::write_atomic(path, &payload)
        .with_context(|| format!("failed to record unsaved canonical {}", path.display()))
}

fn log_failure(file: &Path, action: &str, err: &anyhow::Error) {
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_unsaved_canonical_record_failed file={} action={action} error={err:#} (#unsavedcanonicalcarry)",
            file.display(),
        ),
    );
}

/// The hub facts one unsaved-canonical decision reads, captured after a hub
/// operation. `current` shares the hub's materialized text instead of copying it.
pub(crate) struct UnsavedCanonicalInput<'a> {
    pub(crate) reseed_pending: bool,
    pub(crate) current: TextSnapshot,
    pub(crate) committed: Option<&'a str>,
    pub(crate) fenced: bool,
}

/// What the last [`sync`] for one document was asked to record.
struct SyncedInput {
    revision: u64,
    reseed_pending: bool,
    fenced: bool,
    committed: Option<Arc<str>>,
}

/// One pending record decision for the writer thread.
struct SyncJob {
    file: PathBuf,
    reseed_pending: bool,
    current: TextSnapshot,
    committed: Option<Arc<str>>,
    fenced: bool,
}

#[derive(Default)]
struct WriterState {
    /// Newest job per document; a later job replaces an unwritten older one.
    pending: std::collections::HashMap<String, SyncJob>,
    /// Jobs taken by the writer and not yet finished.
    running: usize,
}

struct Writer {
    state: parking_lot::Mutex<WriterState>,
    wake: parking_lot::Condvar,
    idle: parking_lot::Condvar,
}

fn synced_inputs() -> &'static parking_lot::Mutex<std::collections::HashMap<String, SyncedInput>> {
    static SYNCED: OnceLock<parking_lot::Mutex<std::collections::HashMap<String, SyncedInput>>> =
        OnceLock::new();
    SYNCED.get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::new()))
}

thread_local! {
    /// Record decisions [`sync`] made (queued or inline) on this thread: one
    /// per change of its inputs, none for an unchanged operation.
    static RECORD_DECISIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn record_decisions_on_this_thread() -> u64 {
    RECORD_DECISIONS.with(std::cell::Cell::get)
}

static WRITER: OnceLock<Writer> = OnceLock::new();

fn writer() -> &'static Writer {
    static STARTED: std::sync::Once = std::sync::Once::new();
    let shared: &'static Writer = WRITER.get_or_init(|| Writer {
        state: parking_lot::Mutex::new(WriterState::default()),
        wake: parking_lot::Condvar::new(),
        idle: parking_lot::Condvar::new(),
    });
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("agent-doc-unsaved-canonical".to_string())
            .spawn(move || writer_loop(shared));
        if let Err(err) = spawned {
            eprintln!("[crdt-relay] unsaved canonical writer unavailable: {err}");
        }
    });
    shared
}

fn writer_loop(writer: &'static Writer) {
    loop {
        let job = {
            let mut state = writer.state.lock();
            loop {
                let key = state.pending.keys().next().cloned();
                if let Some(key) = key {
                    let job = state.pending.remove(&key).expect("key was just listed");
                    state.running += 1;
                    break job;
                }
                writer.wake.wait(&mut state);
            }
        };
        record_decision(&job);
        let mut state = writer.state.lock();
        state.running -= 1;
        if state.pending.is_empty() && state.running == 0 {
            writer.idle.notify_all();
        }
    }
}

/// Wait until every queued record decision is on disk (bounded). Readers of a
/// record in this process call it first, so they observe the newest decision.
pub(crate) fn flush() {
    let Some(writer) = WRITER.get() else {
        return;
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut state = writer.state.lock();
    while !(state.pending.is_empty() && state.running == 0) {
        if writer.idle.wait_until(&mut state, deadline).timed_out() {
            eprintln!("[crdt-relay] unsaved canonical writer did not drain within 10s");
            return;
        }
    }
}

/// Remember or drop the record after a hub operation.
///
/// A canonical that still matches its committed baseline is durable: a record of
/// that same text is removed. A canonical that has moved past the baseline is
/// written. Empty text is not a record (an empty cut is not authority); an
/// older record is removed so it cannot resurrect over the clear.
///
/// The decision used to hash the whole document twice and
/// rewrite the whole-text record inside the document lock on every hub
/// operation, so each keystroke on a large session document paid a full-text
/// persist and every read-only RPC paid two hashes. Now an operation that left
/// the inputs unchanged (same text revision, baseline, and flags) does nothing,
/// and a changed one hands the shared text to a writer thread that coalesces a
/// burst into its newest cut.
pub(crate) fn sync(file: &Path, input: UnsavedCanonicalInput<'_>) {
    let Some(key) = document_key(file) else {
        return;
    };
    let revision = input.current.revision();
    let committed = {
        let mut synced = synced_inputs().lock();
        if let Some(previous) = synced.get(&key)
            && previous.revision == revision
            && previous.reseed_pending == input.reseed_pending
            && previous.fenced == input.fenced
            && previous.committed.as_deref() == input.committed
        {
            return;
        }
        let committed = match (synced.get(&key), input.committed) {
            (Some(previous), Some(committed))
                if previous.committed.as_deref() == Some(committed) =>
            {
                previous.committed.clone()
            }
            (_, committed) => committed.map(Arc::<str>::from),
        };
        synced.insert(
            key.clone(),
            SyncedInput {
                revision,
                reseed_pending: input.reseed_pending,
                fenced: input.fenced,
                committed: committed.clone(),
            },
        );
        committed
    };
    RECORD_DECISIONS.with(|decisions| decisions.set(decisions.get() + 1));
    let job = SyncJob {
        file: file.to_path_buf(),
        reseed_pending: input.reseed_pending,
        current: input.current,
        committed,
        fenced: input.fenced,
    };
    // Only the long-lived hub owner (the controller) runs the writer thread. A
    // process that may be a reloadable native library or a short-lived CLI must
    // not leave a thread behind, so it decides inline as before.
    if !crate::process_serves_relay_hub() {
        record_decision(&job);
        return;
    }
    let writer = writer();
    writer.state.lock().pending.insert(key, job);
    writer.wake.notify_one();
}

fn record_decision(job: &SyncJob) {
    if job.reseed_pending {
        return;
    }
    let Some(committed) = job.committed.as_deref() else {
        return;
    };
    let current = job.current.as_str();
    if current == committed {
        note_durable(&job.file, current);
        return;
    }
    if current.is_empty() {
        forget(&job.file);
        return;
    }
    let disk_hash = agent_doc_hash::content_hash(committed);
    persist(
        &job.file,
        current,
        job.current.content_hash(),
        &disk_hash,
        job.fenced,
    );
}

fn persist(file: &Path, content: &str, content_hash: &str, disk_hash: &str, fenced: bool) {
    let Some(key) = document_key(file) else {
        return;
    };
    let token = remembered_key(content_hash, disk_hash, fenced);
    let already_persisted = matches!(
        cache().lock().get(&key),
        Some(Remembered::Persisted(existing)) if existing == &token
    );
    if already_persisted {
        return;
    }
    let Some(path) = record_path(file) else {
        return;
    };
    let record = Record {
        content_hash: content_hash.to_string(),
        disk_hash: disk_hash.to_string(),
        component_structure_fenced: fenced,
        content: content.to_string(),
    };
    match write_record(&path, &record) {
        Ok(()) => {
            cache().lock().insert(key, Remembered::Persisted(token));
        }
        Err(err) => log_failure(file, "persist", &err),
    }
}

fn note_durable(file: &Path, current: &str) {
    let Some(key) = document_key(file) else {
        return;
    };
    let known = cache().lock().get(&key).cloned();
    match known {
        Some(Remembered::Absent | Remembered::Foreign) => {}
        Some(Remembered::Persisted(token)) => {
            let current_hash = agent_doc_hash::content_hash(current);
            let persisted_hash = token.split('\n').next().unwrap_or("");
            if persisted_hash == current_hash {
                delete_record(file, &key);
            } else {
                cache().lock().insert(key, Remembered::Foreign);
            }
        }
        None => match load_for_sync(file) {
            Ok(None) => {
                cache().lock().insert(key, Remembered::Absent);
            }
            Ok(Some(record)) if record.content == current => delete_record(file, &key),
            Ok(Some(_)) => {
                cache().lock().insert(key, Remembered::Foreign);
            }
            Err(err) => log_failure(file, "read", &err),
        },
    }
}

fn load_for_sync(file: &Path) -> Result<Option<Record>> {
    let Some(path) = record_path(file) else {
        return Ok(None);
    };
    read_record(&path)
}

fn delete_record(file: &Path, key: &str) {
    let Some(path) = record_path(file) else {
        return;
    };
    match std::fs::remove_file(&path) {
        Ok(()) => {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "crdt_unsaved_canonical_durable file={} action=clear (#unsavedcanonicalcarry)",
                    file.display(),
                ),
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            log_failure(
                file,
                "clear",
                &anyhow::Error::from(err).context(format!("failed to clear {}", path.display())),
            );
            return;
        }
    }
    cache().lock().insert(key.to_string(), Remembered::Absent);
}

fn forget(file: &Path) {
    let Some(key) = document_key(file) else {
        return;
    };
    if cache().lock().get(&key) == Some(&Remembered::Absent) {
        return;
    }
    delete_record(file, &key);
}

/// Choose the cold-seed text. Disk that still matches the recorded baseline
/// yields the carried cut. Disk that already equals it, or that has moved, does
/// not.
pub(crate) fn cold_seed(file: &Path, disk: &str) -> ColdSeed {
    flush();
    let Some(path) = record_path(file) else {
        return ColdSeed::Disk;
    };
    let record = match read_record(&path) {
        Ok(Some(record)) => record,
        Ok(None) => return ColdSeed::Disk,
        Err(err) => {
            log_failure(file, "seed_read", &err);
            return ColdSeed::Disk;
        }
    };
    let disk_hash = agent_doc_hash::content_hash(disk);
    if record.content == disk {
        if let Some(key) = document_key(file) {
            delete_record(file, &key);
        }
        return ColdSeed::Disk;
    }
    if record.disk_hash == disk_hash {
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "crdt_unsaved_canonical_carried file={} content_hash={} content_len={} disk_hash={} component_structure_fenced={} action=seed_carried_canonical (#unsavedcanonicalcarry)",
                file.display(),
                agent_doc_hash::short_content_hash(&record.content),
                record.content.len(),
                agent_doc_hash::short_content_hash(disk),
                record.component_structure_fenced,
            ),
        );
        return ColdSeed::Carried {
            content: record.content,
            component_structure_fenced: record.component_structure_fenced,
        };
    }
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "crdt_unsaved_canonical_disk_moved file={} content_hash={} content_len={} recorded_disk_hash={} observed_disk_hash={} action=seed_disk reason=disk_baseline_changed (#unsavedcanonicalcarry)",
            file.display(),
            agent_doc_hash::short_content_hash(&record.content),
            record.content.len(),
            &record.disk_hash[..record.disk_hash.len().min(12)],
            agent_doc_hash::short_content_hash(disk),
        ),
    );
    ColdSeed::Disk
}

#[cfg(test)]
pub(crate) fn record_exists_for_test(file: &Path) -> bool {
    flush();
    record_path(file).is_some_and(|path| path.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("plan.md");
        std::fs::write(&file, "disk\n").unwrap();
        (dir, file)
    }

    #[test]
    fn a_record_round_trips_and_carries_only_while_disk_is_the_baseline() {
        let (_dir, file) = project();
        let disk = std::fs::read_to_string(&file).unwrap();
        assert!(matches!(super::cold_seed(&file, &disk), ColdSeed::Disk));
        super::persist(
            &file,
            "disk\nunsaved\n",
            &agent_doc_hash::content_hash("disk\nunsaved\n"),
            &agent_doc_hash::content_hash(&disk),
            false,
        );
        match super::cold_seed(&file, &disk) {
            ColdSeed::Carried {
                content,
                component_structure_fenced,
            } => {
                assert_eq!(content, "disk\nunsaved\n");
                assert!(!component_structure_fenced);
            }
            ColdSeed::Disk => panic!("the unsaved cut must seed ahead of unchanged disk"),
        }
        assert!(matches!(
            super::cold_seed(&file, "disk\nunsaved\n"),
            ColdSeed::Disk
        ));
        assert!(!super::record_exists_for_test(&file));
    }

    #[test]
    fn a_moved_disk_is_not_replaced_and_the_record_stays() {
        let (_dir, file) = project();
        let disk = std::fs::read_to_string(&file).unwrap();
        super::persist(
            &file,
            "disk\nunsaved\n",
            &agent_doc_hash::content_hash("disk\nunsaved\n"),
            &agent_doc_hash::content_hash(&disk),
            false,
        );
        assert!(matches!(
            super::cold_seed(&file, "other disk\n"),
            ColdSeed::Disk
        ));
        assert!(super::record_exists_for_test(&file));
    }

    #[test]
    fn a_hash_mismatch_does_not_seed_the_cut() {
        let (_dir, file) = project();
        let path = super::record_path(&file).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            br#"{"content_hash":"nope","disk_hash":"x","component_structure_fenced":false,"content":"disk\nunsaved\n"}"#,
        )
        .unwrap();
        assert!(matches!(super::cold_seed(&file, "disk\n"), ColdSeed::Disk));
        assert!(path.exists(), "a corrupt record is left in place");
    }
}
