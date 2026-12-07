//! Read-only result views for generation-fenced cross-harness launches.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use agent_doc_queue::launch_journal::LaunchHeader;
use agent_doc_queue::queue_claim::claim_identity;
use agent_doc_queue_io::launch_journal_io;
use anyhow::{Context, Result, bail};

const MAX_SECTION_BYTES: usize = 256 * 1024;
const RETENTION: Duration = Duration::from_secs(14 * 24 * 60 * 60);

fn archive_root(file: &Path) -> PathBuf {
    launch_journal_io::launch_dir(file)
        .join("archives")
        .join(agent_doc_hash::path_string_hash(&file.to_string_lossy()))
}

fn attempt_dir(file: &Path, item: &str, generation: u64) -> PathBuf {
    archive_root(file)
        .join(agent_doc_hash::content_hash(&format!(
            "{:?}",
            claim_identity(item)
        )))
        .join(format!("g{generation}"))
}

fn write_view(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .context("queue archive: missing result directory")?;
    std::fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut temp, bytes)?;
    temp.persist(path)
        .with_context(|| format!("queue archive: cannot publish {}", path.display()))?;
    Ok(())
}

/// Persist the bounded display copy before the launcher removes a pane. The
/// original, untruncated handback remains the queue's report-complete input.
pub fn save(file: &Path, item: &str, generation: u64, report: &str) -> Result<PathBuf> {
    let path = attempt_dir(file, item, generation).join("report.md");
    let end = report.floor_char_boundary(report.len().min(MAX_SECTION_BYTES));
    let mut view = report[..end].to_owned();
    if end < report.len() {
        view.push_str(
            "\n\n[Archived view truncated. See the queue handback for the complete report.]\n",
        );
    }
    write_view(&path, view.as_bytes())?;
    Ok(path)
}

pub fn save_screen(file: &Path, item: &str, generation: u64, capture: &[u8]) -> Result<()> {
    let path = attempt_dir(file, item, generation).join("final.txt");
    let start = capture.len().saturating_sub(MAX_SECTION_BYTES);
    write_view(&path, &capture[start..])
}

fn is_expired(path: &Path, now: SystemTime) -> bool {
    path.symlink_metadata()
        .ok()
        .filter(|meta| meta.file_type().is_file())
        .and_then(|meta| meta.modified().ok())
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|age| age > RETENTION)
}

/// Reclaim the bounded display copies. Never follow symlinks or modify the
/// worker's full report or the queue's journal/cutoff evidence.
pub fn prune(file: &Path) -> Result<()> {
    let now = SystemTime::now();
    let entries = match std::fs::read_dir(archive_root(file)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for item in entries {
        let item = item?;
        if !item.file_type()?.is_dir() {
            continue;
        }
        for generation in std::fs::read_dir(item.path())? {
            let generation = generation?;
            if !generation.file_type()?.is_dir() {
                continue;
            }
            for file in ["report.md", "final.txt"] {
                let path = generation.path().join(file);
                if is_expired(&path, now) {
                    match std::fs::remove_file(path) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => return Err(err.into()),
                    }
                }
            }
        }
    }
    Ok(())
}

fn matching_headers(file: &Path, item: &str, generation: Option<u64>) -> Vec<LaunchHeader> {
    let identity = claim_identity(item);
    let mut matching = launch_journal_io::journals_for_document(file)
        .into_iter()
        .filter_map(|(_, journal)| journal.header().cloned())
        .filter(|header| generation.is_none_or(|generation| header.generation == generation))
        .filter(|header| {
            claim_identity(&header.item) == identity || claim_identity(&header.handle) == identity
        })
        .collect::<Vec<_>>();
    matching.sort_by_key(|header| std::cmp::Reverse(header.generation));
    matching
}

pub fn show(
    file: &Path,
    item: &str,
    generation: Option<u64>,
    screen: bool,
    attach: bool,
) -> Result<()> {
    let file = file
        .canonicalize()
        .with_context(|| format!("queue show: cannot resolve {}", file.display()))?;
    let now = SystemTime::now();
    let name = if screen { "final.txt" } else { "report.md" };
    let matching = matching_headers(&file, item, generation);
    let attempt = generation.or_else(|| matching.first().map(|header| header.generation));
    let direct = attempt.map(|attempt| attempt_dir(&file, item, attempt).join(name));
    let matched = matching
        .iter()
        .map(|header| attempt_dir(&file, &header.item, header.generation).join(name));
    let path = direct
        .into_iter()
        .chain(matched)
        .find(|path| path.is_file() && !is_expired(path, now));

    let Some(path) = path else {
        if !screen
            && !attach
            && let Some(header) = matching.first()
        {
            // Releases predating archives only have the original launch
            // report. Do not open a popup on that potentially unbounded file.
            let legacy =
                if agent_doc_queue::stage_launch::hub_native_worker(&header.worker_id).is_some() {
                    launch_journal_io::hub_report_path(&file, header)
                } else {
                    super::queue_launch::report_path(&file, &header.handle, header.generation)
                };
            if legacy.is_file() && !is_expired(&legacy, now) {
                return print_view(&legacy, false);
            }
        }
        bail!("queue show: no retained {name} for {item:?} (display copies expire after 14 days)");
    };
    if attach {
        let tmux = agent_doc_tmux_io::configured_tmux();
        let path = path.to_string_lossy();
        let quoted = shell_words::quote(&path);
        let status = tmux
            .cmd()
            .args(["display-popup", "-E", "-w", "90%", "-h", "90%"])
            .arg(format!("LESSSECURE=1 exec less -- {quoted}"))
            .status()
            .context("queue show: cannot open tmux popup")?;
        anyhow::ensure!(
            status.success(),
            "queue show: tmux popup exited with {status}"
        );
        return Ok(());
    }
    print_view(&path, screen)
}

fn print_view(path: &Path, tail: bool) -> Result<()> {
    let mut file = std::fs::File::open(path)?;
    if tail {
        let start = file
            .metadata()?
            .len()
            .saturating_sub(MAX_SECTION_BYTES as u64);
        file.seek(SeekFrom::Start(start))?;
    }
    let mut bytes = Vec::new();
    file.take(MAX_SECTION_BYTES as u64)
        .read_to_end(&mut bytes)?;
    print!("{}", String::from_utf8_lossy(&bytes));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archives_isolate_documents_rows_and_generations_and_bound_each_view() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.md");
        let second = dir.path().join("second.md");
        std::fs::write(&first, "").unwrap();
        std::fs::write(&second, "").unwrap();
        let report = "é".repeat(MAX_SECTION_BYTES);
        let archive = save(&first, "do [#ticket]", 2, &report).unwrap();
        let archived = std::fs::read_to_string(&archive).unwrap();
        assert!(archived.len() < MAX_SECTION_BYTES + 128);
        assert!(archived.ends_with("complete report.]\n"));
        assert_eq!(archive, attempt_dir(&first, "#ticket", 2).join("report.md"));
        assert!(!attempt_dir(&second, "#ticket", 2).exists());
        assert!(!attempt_dir(&first, "#ticket", 1).exists());
        assert!(!attempt_dir(&first, "#other", 2).exists());
        save_screen(&first, "#ticket", 2, report.as_bytes()).unwrap();
        let capture = attempt_dir(&first, "#ticket", 2).join("final.txt");
        assert_eq!(capture.metadata().unwrap().len(), MAX_SECTION_BYTES as u64);
    }
}
