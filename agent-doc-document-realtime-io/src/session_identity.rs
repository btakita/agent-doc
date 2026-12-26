//! Recording a session UUID in a document that other writers may change
//! meanwhile (`#q-6d8e84ff9cf4`).

use anyhow::{Context, Result};
use std::path::Path;

use agent_doc_frontmatter::frontmatter;
use agent_doc_frontmatter_io::session::{
    EnsureFormattedSessionResult, missing_session_for_formatted_document,
};

/// Refuse to record an identity over frontmatter the caller has not read.
///
/// The write merges into an attached editor's newer text, but the merge takes
/// one side's frontmatter, so it would replace a session UUID another writer
/// recorded in between.
pub fn refuse_changed_frontmatter(file: &Path, read: &str, source: &str) -> Result<()> {
    // Without a readable authority the write itself refuses or is retained.
    let Ok(current) = crate::try_resolve_current_document_content(file, source) else {
        return Ok(());
    };
    if frontmatter::raw_frontmatter_yaml(&current) == frontmatter::raw_frontmatter_yaml(read) {
        return Ok(());
    }
    Err(agent_doc_effect_cas::LostWriteRace {
        message: format!(
            "the frontmatter of {} changed while its session UUID was being recorded",
            file.display()
        ),
        current_hash: agent_doc_hash::content_hash(&current),
    }
    .into())
}

/// Record a session UUID in an `agent_doc_format` document that has none.
///
/// The UUID is written only over the text it was derived from, through the
/// document's authority, so an attached editor receives it. When another writer
/// changed the document in between, this runs again from the new text and adopts
/// a session UUID that writer recorded. The returned id is the document's.
///
/// A document whose saved copy needs no UUID, or cannot be read or parsed, is
/// left alone without consulting an editor.
pub fn ensure_session_uuid_for_formatted_document(
    file: &Path,
) -> Result<EnsureFormattedSessionResult> {
    const SOURCE: &str = "init_session_identity";
    // The replacement renames over its path, which must not be a symlink.
    let file = &file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let Ok(saved) = std::fs::read_to_string(file) else {
        return Ok(EnsureFormattedSessionResult {
            assigned: false,
            session_id: None,
        });
    };
    if missing_session_for_formatted_document(&saved, file)?.is_none() {
        return Ok(EnsureFormattedSessionResult {
            assigned: false,
            session_id: frontmatter::session_id_from_content(&saved),
        });
    }
    agent_doc_element_backlog_io::backlog_cmd::rederive_on_lost_write(file, SOURCE, || {
        let current = crate::try_resolve_current_document_content(file, SOURCE)
            .with_context(|| format!("failed to resolve {}", file.display()))?;
        let Some((updated, session_id)) = missing_session_for_formatted_document(&current, file)?
        else {
            return Ok(EnsureFormattedSessionResult {
                assigned: false,
                session_id: frontmatter::session_id_from_content(&current),
            });
        };
        #[cfg(test)]
        crate::session_identity_tests::run_concurrent_writer(file);
        refuse_changed_frontmatter(file, &current, SOURCE)?;
        crate::atomic_write_rebased_unvalidated_through_authority(file, &current, &updated, SOURCE)
            .with_context(|| format!("failed to write {}", file.display()))?;
        Ok(EnsureFormattedSessionResult {
            assigned: true,
            session_id: Some(session_id),
        })
    })
}
