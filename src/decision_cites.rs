//! `agent-doc decision cites <URL>` (`#mergedpromptlookup`).
//!
//! Lists the session items that cite one GitHub pull request or issue. The
//! GitHub state cache does not. Read-only.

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
    let scan = crate::skill::session_documents_under(&root);
    let items =
        agent_doc_preflight_io::upstream_cites::citing_items(&root, &scan.documents, &upstream);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "url": upstream.url(),
                "exhausted": scan.exhausted,
                "items": items,
            }))?
        );
        return Ok(());
    }
    println!("{}", upstream.url());
    if items.is_empty() {
        println!("no session item cites this artifact");
    }
    for item in &items {
        println!("{}:{}: {}: {}", item.file, item.line, item.role, item.text);
    }
    if scan.exhausted {
        println!("scan exhausted; the list may be incomplete");
    }
    Ok(())
}
