//! The document writes of `sync`: the scaffold of an empty document, a missing
//! session UUID, and the frontmatter warning in `agent:status`
//! (`#q-6d8e84ff9cf4`).
//!
//! An editor triggers `sync`, so the operator may be typing while it runs, and
//! background queue maintenance, `claim`, `start` or a sync of another project
//! can write the same document. Each write here lands only over the text it was
//! derived from, and is derived again when another writer changed that text.
//! Nothing here runs for a document that needs no write.

use anyhow::{Context, Result};
use std::path::Path;

use crate::{SyncRuntimeEffects, WriteGuard};

/// Write what `derive` makes of the document's text. `read` is the text the
/// caller already resolved; later attempts resolve it again. `Ok(None)` from
/// `derive` leaves the document alone.
///
/// Returns what `derive` made of the first text it changed, or `None` when
/// nothing was written. `derive` can run more than once.
pub(crate) fn rewrite(
    effects: &dyn SyncRuntimeEffects,
    file: &Path,
    source: &str,
    guard: WriteGuard,
    read: &str,
    mut derive: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<Option<String>> {
    // The replacement renames over its path, which must not be a symlink.
    let file = &file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let mut read = Some(read.to_string());
    let mut first = None;
    let mut written = false;
    effects.rederive_on_lost_write(file, source, &mut || {
        let current = match read.take() {
            Some(read) => read,
            None => effects
                .resolve_current_document(file, source)
                .with_context(|| format!("failed to resolve {}", file.display()))?,
        };
        let Some(updated) = derive(&current)? else {
            return Ok(());
        };
        first.get_or_insert_with(|| updated.clone());
        #[cfg(test)]
        crate::document_race_tests::run_concurrent_writer(file);
        effects
            .write_current_document(file, &current, &updated, guard, source)
            .with_context(|| format!("failed to write {}", file.display()))?;
        written = true;
        Ok(())
    })?;
    Ok(first.filter(|_| written))
}

/// The text the document holds after `derive` was applied to `content`.
///
/// An attached editor merges the write with what was typed meanwhile, and the
/// write may have been unnecessary by the time it ran, so the text is read again
/// instead of assumed. A pane must never be bound to a session UUID the document
/// does not hold.
fn apply(
    effects: &dyn SyncRuntimeEffects,
    file: &Path,
    source: &str,
    guard: WriteGuard,
    content: String,
    mut derive: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<String> {
    if derive(&content)?.is_none() {
        return Ok(content);
    }
    rewrite(effects, file, source, guard, &content, derive)?;
    effects
        .resolve_current_document(file, source)
        .with_context(|| format!("failed to resolve {} after its write", file.display()))
}

/// Give an empty `.md` document the template scaffold. A document that got
/// content before the write keeps it and gets no scaffold.
///
/// It is an error when the editor reported typing that has not arrived yet: the
/// write would wait for it, and merging a scaffold with text typed into an empty
/// document drops that text. The next sync sees the text.
pub(crate) fn scaffold_if_empty(
    effects: &dyn SyncRuntimeEffects,
    file: &Path,
    content: String,
) -> Result<String> {
    use agent_doc_document::claim_scaffold;
    let extension = file.extension().and_then(|extension| extension.to_str());
    apply(
        effects,
        file,
        "sync_scaffold",
        WriteGuard::WholeDocument,
        content,
        |current| {
            if !claim_scaffold::should_scaffold_empty_markdown(current, extension) {
                return Ok(None);
            }
            anyhow::ensure!(
                agent_doc_op_capture_io::editor_ops_in_flight_over(file, current)?.is_none(),
                "the document is empty, but the editor is still sending text typed into it"
            );
            Ok(Some(
                claim_scaffold::render_empty_template_scaffold_for_path(
                    &uuid::Uuid::new_v4().to_string(),
                    file,
                ),
            ))
        },
    )
}

/// Record a session UUID in a document that has `agent_doc_format` but none. A
/// UUID that another writer recorded first is adopted.
pub(crate) fn record_missing_session(
    effects: &dyn SyncRuntimeEffects,
    file: &Path,
    content: String,
) -> Result<String> {
    use agent_doc_frontmatter::frontmatter;
    apply(
        effects,
        file,
        "sync_session_identity",
        // Typing below the frontmatter is merged, so it never refuses the UUID.
        WriteGuard::Frontmatter,
        content,
        |current| {
            let (fm, _) = frontmatter::parse(current)?;
            if fm.format.is_none() || fm.session.is_some() {
                return Ok(None);
            }
            Ok(Some(frontmatter::ensure_session(current)?.0))
        },
    )
}
