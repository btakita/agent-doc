//! Route startup harness resolution.

use agent_doc_harness::HarnessConfig;
use agent_doc_run_context_io::AgentDocContextExt;
use std::path::Path;

pub fn resolve_harness_from_authorities(
    file: &Path,
    fm: &agent_doc_frontmatter::frontmatter::Frontmatter,
    global_config: &agent_doc_config::Config,
) -> HarnessConfig {
    agent_doc_controller_io::project_controller::resolve_document_harness(
        file,
        fm.agent.as_deref(),
        global_config.default_agent.as_deref(),
    )
}

/// Resolve [`HarnessConfig`] from a file's frontmatter and global config.
pub fn resolve_harness_for_file(file: &Path) -> HarnessConfig {
    let content = agent_doc_document_realtime_io::try_resolve_current_document_content(
        file,
        "route_startup_harness",
    )
    .unwrap_or_default();
    let rc = agent_doc_run_context_io::cycle_context(file.to_path_buf());
    rc.set_doc_content(content);
    let fm = rc.frontmatter();
    let global_config = rc.global_config();
    resolve_harness_from_authorities(file, &fm, &global_config)
}
