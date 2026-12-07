//! File half of the launched-worker progress journal (`#agentownagent`).
//!
//! The record types and the bound are `agent_doc_queue::launch_journal`.
//! Journals live beside the launch's report and log, in
//! `.agent-doc/queue-launch/` under the document's project root. The launcher
//! is the only writer; each record rewrites the bounded journal through a
//! temp file and a rename, so a reader never sees a torn file.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use parking_lot::Mutex;

use agent_doc_queue::launch_journal::{
    JOURNAL_SUFFIX, JournalKind, LaunchExitClass, LaunchHeader, LaunchJournal,
};
use agent_doc_queue::queue_claim::QueueClaim;
use agent_doc_queue::subagent_pool::LaunchedWorker;

/// `.agent-doc/queue-launch/` under `file`'s project root (or, outside a
/// project, beside the document).
pub fn launch_dir(file: &Path) -> PathBuf {
    agent_doc_fs::find_project_root_canonical(file)
        .or_else(|| {
            std::fs::canonicalize(file)
                .ok()
                .and_then(|canonical| canonical.parent().map(Path::to_path_buf))
        })
        .unwrap_or_else(|| file.parent().map(Path::to_path_buf).unwrap_or_default())
        .join(".agent-doc")
        .join("queue-launch")
}

pub fn hub_dir(file: &Path) -> PathBuf {
    launch_dir(file)
        .join("hubs")
        .join(agent_doc_hash::document_id_for_path(file))
}

pub fn hub_attempt_id(item: &str, owner: &str, generation: u64) -> String {
    agent_doc_hash::content_hash(&format!("{item}\0{owner}\0{generation}"))
}

pub fn hub_report_path(file: &Path, header: &LaunchHeader) -> PathBuf {
    hub_attempt_dir(file, &header.item, &header.owner, header.generation).join("report.md")
}

fn hub_attempt_dir(file: &Path, item: &str, owner: &str, generation: u64) -> PathBuf {
    hub_dir(file).join(hub_attempt_id(item, owner, generation))
}

fn hub_journal_path(file: &Path, item: &str, owner: &str, generation: u64) -> PathBuf {
    hub_attempt_dir(file, item, owner, generation).join("launch.journal.jsonl")
}

/// The journal path of the attempt `handle` / `generation` of `file`.
pub fn journal_path(file: &Path, handle: &str, generation: u64) -> PathBuf {
    launch_dir(file).join(agent_doc_queue::launch_journal::journal_file_name(
        handle, generation,
    ))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// The launcher's handle on its attempt's journal. Cloned into the heartbeat
/// thread; every record rewrites the file under one lock.
#[derive(Clone)]
pub struct JournalWriter {
    path: PathBuf,
    journal: Arc<Mutex<LaunchJournal>>,
}

impl JournalWriter {
    /// Start the journal of `header`'s attempt with its `start` record.
    pub fn create(file: &Path, header: LaunchHeader, text: &str) -> Result<Self> {
        let path = if agent_doc_queue::stage_launch::hub_native_worker(&header.worker_id).is_some()
        {
            hub_journal_path(file, &header.item, &header.owner, header.generation)
        } else {
            journal_path(file, &header.handle, header.generation)
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("launch journal: cannot create {}", dir.display()))?;
        }
        let writer = Self {
            path,
            journal: Arc::new(Mutex::new(LaunchJournal::start(header, now_secs(), text))),
        };
        writer.flush(&writer.journal.lock())?;
        Ok(writer)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one record. A write failure is logged, never fatal: the journal
    /// is a view of the worker, not part of its result.
    pub fn record(&self, kind: JournalKind, text: &str, class: Option<LaunchExitClass>) {
        let mut journal = self.journal.lock();
        journal.push(now_secs(), kind, text, class);
        if let Err(err) = self.flush(&journal) {
            eprintln!("[queue] launch journal: {err:#}");
        }
    }

    fn flush(&self, journal: &LaunchJournal) -> Result<()> {
        let dir = self
            .path
            .parent()
            .context("launch journal: the journal path has no directory")?;
        let name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .context("launch journal: the journal path has no file name")?;
        let temp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
        std::fs::write(&temp, journal.render())
            .with_context(|| format!("launch journal: cannot write {}", temp.display()))?;
        std::fs::rename(&temp, &self.path)
            .with_context(|| format!("launch journal: cannot replace {}", self.path.display()))?;
        Ok(())
    }
}

/// Read one journal file.
pub fn read_journal(path: &Path) -> Result<LaunchJournal> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("launch journal: cannot read {}", path.display()))?;
    Ok(LaunchJournal::parse(&text))
}

/// Every launch journal of `file`'s document, `(path, journal)`, oldest
/// first. A journal of another document in the same project is skipped.
pub fn journals_for_document(file: &Path) -> Vec<(PathBuf, LaunchJournal)> {
    let canonical = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let dir = launch_dir(file);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let hub_journals = std::fs::read_dir(hub_dir(file))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path().join("launch.journal.jsonl"))
        .filter(|path| path.is_file());
    let mut journals = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(JOURNAL_SUFFIX))
        })
        .chain(hub_journals)
        .filter_map(|path| {
            let journal = match read_journal(&path) {
                Ok(journal) => journal,
                Err(err) => {
                    eprintln!("[queue] {err:#}");
                    return None;
                }
            };
            let same_document = journal
                .header()
                .is_some_and(|header| Path::new(&header.file) == canonical);
            same_document.then_some((path, journal))
        })
        .collect::<Vec<_>>();
    journals.sort_by_key(|(_, journal)| {
        journal
            .records()
            .first()
            .map(|record| record.at)
            .unwrap_or_default()
    });
    journals
}

/// The newest journal of the attempt whose claim identity matches `item`
/// (a claim's item text or handle).
pub fn journal_for_item(file: &Path, item: &str) -> Option<(PathBuf, LaunchJournal)> {
    let identity = agent_doc_queue::queue_claim::claim_identity(item);
    journals_for_document(file)
        .into_iter()
        .filter(|(_, journal)| {
            journal.header().is_some_and(|header| {
                agent_doc_queue::queue_claim::claim_identity(&header.item) == identity
                    || agent_doc_queue::queue_claim::claim_identity(&header.handle) == identity
            })
        })
        .max_by_key(|(_, journal)| journal.header().map(|header| header.generation))
}

/// Whether process `pid` is alive (signal 0; `EPERM` means it exists).
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 delivers nothing; it only checks the pid exists.
        let rc = unsafe { libc::kill(pid, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The `queue watch` command for `item` of `document`.
pub fn watch_command(document: &str, item: &str) -> String {
    format!(
        "agent-doc queue watch {} --item {}",
        crate::queue_claim::shell_single_quote(document),
        crate::queue_claim::shell_single_quote(item),
    )
}

/// `#agentownagent`: every running claim bound to a `queue launch` worker, as
/// the pool lists it: harness, launcher pid liveness, last record age, and
/// current step from the attempt's journal.
pub fn launched_workers(file: &Path, claims: &[QueueClaim], now_secs: u64) -> Vec<LaunchedWorker> {
    let document = file.display().to_string();
    let launched = claims
        .iter()
        .filter(|claim| {
            matches!(
                claim.state,
                agent_doc_queue::queue_claim::QueueClaimState::Running
            )
        })
        .filter_map(|claim| {
            let worker_id = claim.worker.as_ref()?.worker_id.clone();
            agent_doc_queue::stage_launch::is_launch_worker_id(&worker_id)
                .then_some((claim, worker_id))
        })
        .collect::<Vec<_>>();
    if launched.is_empty() {
        return Vec::new();
    }
    launched
        .into_iter()
        .map(|(claim, worker_id)| {
            let handle = agent_doc_queue::queue_claim::claim_item_handle(&claim.item_text);
            let journal = if agent_doc_queue::stage_launch::hub_native_worker(&worker_id).is_some() {
                read_journal(&hub_journal_path(file, &claim.item_text, &claim.owner, claim.generation))
                    .ok()
                    .or_else(|| read_journal(&journal_path(file, &handle, claim.generation)).ok())
                    .filter(|journal| journal.header().is_some_and(|header| header.worker_id == worker_id))
            } else {
                read_journal(&journal_path(file, &handle, claim.generation)).ok()
            };
            let pid = journal
                .as_ref()
                .and_then(|journal| journal.header().map(|header| header.pid))
                .or_else(|| agent_doc_queue::stage_launch::launch_worker_pid(&worker_id))
                .unwrap_or_default();
            let harness = journal
                .as_ref()
                .and_then(|journal| journal.header().map(|header| header.harness.clone()))
                .or_else(|| agent_doc_queue::stage_launch::launch_worker_harness(&worker_id))
                .unwrap_or_default();
            let exit = journal
                .as_ref()
                .and_then(|journal| journal.exit())
                .and_then(|record| record.class);
            LaunchedWorker {
                item: claim.item_text.clone(),
                owner: claim.owner.clone(),
                generation: claim.generation,
                harness,
                worker_id,
                pid,
                pid_alive: pid_alive(pid),
                last_event_age_secs: journal
                    .as_ref()
                    .and_then(LaunchJournal::last_event_at)
                    .map(|at| now_secs.saturating_sub(at)),
                current_step: journal
                    .as_ref()
                    .and_then(|journal| journal.current_step().map(str::to_string)),
                exit,
                watch_command: watch_command(&document, &handle),
                freeze_command: format!(
                    "agent-doc queue freeze {} --item {} --generation {} --reason 'queue launch pid {pid} exited without a result'",
                    crate::queue_claim::shell_single_quote(&document),
                    crate::queue_claim::shell_single_quote(&handle),
                    claim.generation,
                ),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_writer_keeps_a_readable_bounded_journal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let doc = root.join("doc.md");
        std::fs::write(&doc, "x").unwrap();
        let header = LaunchHeader {
            file: doc.display().to_string(),
            item: "do [#x]".to_string(),
            handle: "do [#x]".to_string(),
            owner: "subagent:x".to_string(),
            generation: 1,
            harness: "codex".to_string(),
            worker_id: "queue-launch:codex:1".to_string(),
            pid: std::process::id(),
        };
        let writer = JournalWriter::create(&doc, header, "started").unwrap();
        writer.record(JournalKind::Step, "run: ls", None);
        writer.record(JournalKind::Heartbeat, "claim refreshed", None);
        writer.record(JournalKind::Heartbeat, "claim refreshed", None);
        let journal = read_journal(writer.path()).unwrap();
        assert_eq!(journal.current_step(), Some("run: ls"));
        assert_eq!(journal.records().len(), 3);
        let (path, found) = journal_for_item(&doc, "do [#x]").unwrap();
        assert_eq!(path, writer.path());
        assert_eq!(found, journal);
        assert!(journal_for_item(&doc, "do [#y]").is_none());
        assert!(pid_alive(std::process::id()));
    }
}
