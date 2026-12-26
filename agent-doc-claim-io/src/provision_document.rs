//! What a claim writes in the document it takes (`#q-6d8e84ff9cf4`).
//!
//! ## Spec
//! - A claim gives the document a session UUID, `agent_doc_format` and
//!   `agent_doc_write` when it has none, and the default components when it is a
//!   template without `status` or `exchange`. An empty Markdown file gets the
//!   whole scaffold.
//! - All of it is one write through document authority, made only over the text
//!   it was derived from. An attached editor receives it.
//! - When another writer changed the document in between, nothing was written and
//!   everything is derived again from the new text, within the budget of
//!   `rederive_on_lost_write`. So text another writer added is kept, a session
//!   UUID it recorded is adopted, and an "empty" scaffold is never written over
//!   content. A claim that loses every time stops with an error.
//!
//! ## Agentic Contracts
//! - Nothing here binds a pane, writes a baseline or commits. Those follow the
//!   landed write, under the session UUID it returns.
//! - The structure of the document is not checked: damage that the claim did not
//!   cause does not stop it.
//!
//! ## Evals
//! - see `provision_race_tests`

use agent_doc_document::claim_scaffold::{
    default_format_and_write_content, render_empty_template_scaffold_for_path,
    scaffold_default_template_components, should_scaffold_empty_markdown, uses_template_format,
};
use agent_doc_document_realtime_io as document_io;
use agent_doc_frontmatter::frontmatter;
use anyhow::{Context, Result};
use std::path::Path;

/// How much of the document a claim fills in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProvisionExtent {
    /// The session UUID only, or the whole scaffold of an empty file. For a
    /// document whose requested pane belongs to another document.
    Identity,
    /// Also the default format and components.
    Template,
}

/// The document a claim landed, and which parts this claim added.
#[derive(Debug)]
pub(crate) struct ProvisionedDocument {
    pub(crate) content: String,
    pub(crate) session_id: String,
    pub(crate) is_template: bool,
    pub(crate) scaffolded_empty: bool,
    pub(crate) generated_session: bool,
    pub(crate) set_format: bool,
    pub(crate) added_components: bool,
}

fn derive(file: &Path, current: &str, extent: ProvisionExtent) -> Result<ProvisionedDocument> {
    let extension = file.extension().and_then(std::ffi::OsStr::to_str);
    let scaffolded_empty = should_scaffold_empty_markdown(current, extension);
    let base = if scaffolded_empty {
        let session_id = uuid::Uuid::new_v4().to_string();
        render_empty_template_scaffold_for_path(&session_id, file)
    } else {
        current.to_string()
    };
    let (mut content, session_id) = frontmatter::ensure_session(&base)?;
    let generated_session = content != base;
    let mut set_format = false;
    let mut added_components = false;
    if extent == ProvisionExtent::Template {
        if let Some(updated) = default_format_and_write_content(&content)? {
            content = updated;
            set_format = true;
        }
        if let Some(updated) = scaffold_default_template_components(&content)? {
            content = updated;
            added_components = true;
        }
    }
    Ok(ProvisionedDocument {
        is_template: uses_template_format(&content)?,
        content,
        session_id,
        scaffolded_empty,
        generated_session,
        set_format,
        added_components,
    })
}

/// Fill in what `file` lacks to be claimed, in one compared write. A document
/// that lacks nothing is not written.
pub(crate) fn provision_document(
    file: &Path,
    extent: ProvisionExtent,
) -> Result<ProvisionedDocument> {
    const SOURCE: &str = "claim_provision_document";
    agent_doc_element_backlog_io::backlog_cmd::rederive_on_lost_write(file, "claim", || {
        let current = document_io::try_resolve_current_document_content(file, SOURCE)?;
        let provisioned = derive(file, &current, extent)?;
        if provisioned.content == current {
            return Ok(provisioned);
        }
        #[cfg(test)]
        crate::provision_race_tests::run_concurrent_writer(file);
        // The write merges into an attached editor's newer text. Everything here
        // depends on the whole text, so newer text must be derived from instead.
        document_io::guard_visible_write_expected_current_or_target(
            file,
            SOURCE,
            &current,
            Some(&provisioned.content),
        )?;
        document_io::atomic_write_rebased_unvalidated_through_authority(
            file,
            &current,
            &provisioned.content,
            SOURCE,
        )
        .with_context(|| format!("failed to write {}", file.display()))?;
        Ok(provisioned)
    })
}
