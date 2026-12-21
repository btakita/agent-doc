//! `agent-doc decision cites <URL>` (`#lookupinfer`).
//!
//! Lists the session items that cite one GitHub pull request or issue. The
//! GitHub state cache does not. Read-only.
//!
//! `#mergereport`: the scan follows nested agent-doc projects (a submodule
//! with its own `.agent-doc/`), and for a pull request it also lists the
//! `related` live tracked rows: those under its `### <url>` heading and those
//! whose own id a citing row carries.

use anyhow::{Context, Result};
use std::path::PathBuf;

use agent_doc_answer_ledger::graph::GithubUpstream;

pub fn run_cites(url: &str, project_root: Option<PathBuf>, json: bool) -> Result<()> {
    let upstream = GithubUpstream::parse_url(url).with_context(|| {
        format!("decision cites needs one GitHub pull request or issue URL, not {url:?}")
    })?;
    let root = match project_root {
        Some(root) => root,
        None => agent_doc_project_root_io::project_root_from_cwd()
            .context("decision cites searches the current project")?,
    };
    let scan = crate::skill::session_documents_with_nested_projects(&root);
    let items =
        agent_doc_preflight_io::upstream_cites::citing_items(&root, &scan.documents, &upstream);
    let related =
        agent_doc_preflight_io::upstream_cites::related_items(&root, &scan.documents, &upstream);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "url": upstream.url(),
                "exhausted": scan.exhausted,
                "items": items,
                "related": related,
            }))?
        );
        return Ok(());
    }
    println!("{}", upstream.url());
    if items.is_empty() && related.is_empty() {
        println!("no session item cites this artifact");
    }
    for item in &items {
        println!("{}:{}: {}: {}", item.file, item.line, item.role, item.text);
    }
    for item in &related {
        println!(
            "{}:{}: related({}): {}",
            item.file, item.line, item.role, item.text
        );
    }
    if scan.exhausted {
        println!("scan exhausted; the list may be incomplete");
    }
    Ok(())
}
