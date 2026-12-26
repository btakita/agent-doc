use anyhow::{Context, Result};
use std::path::Path;

use agent_doc_element_boundary::boundary::{count_markers, insert};

/// CLI entry point: insert a boundary marker and print the UUID.
pub fn run(file: &Path, component: Option<&str>) -> Result<()> {
    let component_name = component.unwrap_or("exchange");

    // `#q-05743df60840`: written only over the text that was read. Only markers
    // are removed, so a lost write is safe to derive again.
    let (id, stale_count) = agent_doc_element_backlog_io::backlog_cmd::rederive_on_lost_write(
        file,
        "boundary",
        || {
            let content = agent_doc_document_realtime_io::try_resolve_current_document_content(
                file,
                "boundary_insert",
            )?;
            // Count only real markers — `insert` collapses via `remove_all`, which
            // preserves marker text quoted in code spans (`#boundaryprosecount`).
            let stale_count = count_markers(&content);
            let (id, updated) = insert(&content, component_name)?;
            #[cfg(test)]
            tests::run_concurrent_writer(file);
            agent_doc_document_realtime_io::atomic_write_if_current_through_authority(
                file,
                &updated,
                &content,
                "boundary_insert",
            )
            .with_context(|| format!("failed to write {}", file.display()))?;
            Ok((id, stale_count))
        },
    )?;

    if stale_count > 0 {
        eprintln!(
            "[boundary] removed {} stale boundary marker(s) before inserting new one",
            stale_count
        );
    }

    signal_editor_refresh(file);

    println!("{}", id);
    Ok(())
}

/// Signal every registered Lazily editor replica to refresh VCS state.
fn signal_editor_refresh(file: &Path) {
    let canonical = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    if let Some(root) = agent_doc_fs::find_project_root(&canonical) {
        for registration in
            agent_doc_crdt_relay_io::reliable_sync_editor_registrations_for_file(&canonical)
        {
            let _ = agent_doc_ipc_io::send_vcs_refresh_to_editor(
                &root,
                registration.pid,
                &registration.editor_id,
                &canonical.to_string_lossy(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use agent_doc_element_boundary::boundary::BOUNDARY_PREFIX;

    use super::*;
    use std::cell::RefCell;

    type ConcurrentWriter = Box<dyn FnMut(&Path)>;

    thread_local! {
        static CONCURRENT_WRITER: RefCell<Option<ConcurrentWriter>> = const { RefCell::new(None) };
    }

    /// Called by `run` between its read and each write.
    pub(super) fn run_concurrent_writer(file: &Path) {
        CONCURRENT_WRITER.with(|slot| {
            if let Some(writer) = slot.borrow_mut().as_mut() {
                writer(file);
            }
        });
    }

    fn racing(mut writer: impl FnMut(usize, &Path) + 'static, file: &Path) -> Result<()> {
        let mut attempt = 0;
        CONCURRENT_WRITER.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |file: &Path| {
                attempt += 1;
                writer(attempt, file);
            }));
        });
        let result = run(file, None);
        CONCURRENT_WRITER.with(|slot| slot.borrow_mut().take());
        result
    }

    const DOCUMENT: &str = "<!-- agent:exchange -->\ncontent\n<!-- /agent:exchange -->\n";

    /// `#q-05743df60840`: a prompt that lands between the read and the write.
    #[test]
    fn run_keeps_a_concurrent_change() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("doc.md");
        std::fs::write(&file, DOCUMENT).unwrap();

        let result = racing(
            |attempt, file| {
                if attempt == 1 {
                    let text = DOCUMENT.replace("content\n", "content\n\n❯ typed\n");
                    std::fs::write(file, text).unwrap();
                }
            },
            &file,
        );

        let text = std::fs::read_to_string(&file).unwrap();
        result.unwrap_or_else(|error| panic!("{error:#}\n{text}"));
        assert_eq!(text.matches("❯ typed\n").count(), 1, "{text}");
        assert_eq!(count_markers(&text), 1, "{text}");
        let marker = text.find(BOUNDARY_PREFIX).unwrap();
        assert!(text.find("❯ typed").unwrap() < marker, "{text}");
    }

    #[test]
    fn run_that_always_loses_writes_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("doc.md");
        std::fs::write(&file, DOCUMENT).unwrap();

        let result = racing(
            |attempt, file| {
                std::fs::write(file, format!("{DOCUMENT}note {attempt}\n")).unwrap();
            },
            &file,
        );

        let text = std::fs::read_to_string(&file).unwrap();
        let error = format!("{:#}", result.expect_err(&text));
        assert!(error.contains("Nothing was written"), "{error}");
        assert_eq!(count_markers(&text), 0, "{text}");
    }

    #[test]
    fn run_writes_marker_without_rewriting_non_boundary_content() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("doc.md");
        let original = "<!-- agent:exchange -->\ncontent\n<!-- /agent:exchange -->\n";
        std::fs::write(&file, original).unwrap();

        run(&file, Some("exchange")).unwrap();

        let current = std::fs::read_to_string(&file).unwrap();
        assert!(
            current.contains(BOUNDARY_PREFIX),
            "boundary command should still prepare the working document"
        );
        let marker_line = current
            .lines()
            .find(|line| line.contains(BOUNDARY_PREFIX))
            .expect("boundary marker line");
        let without_marker = current
            .replace(marker_line, "")
            .replace("\n\n<!-- /agent:exchange -->", "\n<!-- /agent:exchange -->");
        assert_eq!(
            without_marker, original,
            "marker-only boundary setup must not rewrite non-boundary content"
        );
    }
}
