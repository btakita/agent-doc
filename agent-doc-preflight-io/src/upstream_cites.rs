//! Session items that cite one GitHub pull request or issue
//! (`#mergedpromptlookup`).
//!
//! Read-only. The caller names the session documents; this walks their lines
//! and keeps work items, not prose mentions.

use std::path::{Path, PathBuf};

use agent_doc_answer_ledger::graph::{GithubUpstream, citation_role};
use serde::Serialize;

/// One work line that cites the artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CitingItem {
    /// Path relative to the project root when it sits under that root.
    pub file: String,
    /// 1-based line number.
    pub line: usize,
    /// [`CitationRole::as_str`].
    pub role: String,
    /// The trimmed line, clipped so a huge row cannot flood the report.
    pub text: String,
}

/// Work lines in `documents` that cite `upstream`, in path then line order.
pub fn citing_items(
    root: &Path,
    documents: &[PathBuf],
    upstream: &GithubUpstream,
) -> Vec<CitingItem> {
    let mut items = Vec::new();
    for path in documents {
        items.extend(items_in_document(root, path, upstream));
    }
    items.sort_by(|left, right| {
        left.file
            .cmp(&right.file)
            .then(left.line.cmp(&right.line))
            .then(left.role.cmp(&right.role))
    });
    items
}

fn items_in_document(root: &Path, path: &Path, upstream: &GithubUpstream) -> Vec<CitingItem> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let file = path
        .strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string();
    let mut items = Vec::new();
    let mut fenced = false;
    for (index, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let Some(role) = citation_role(line, upstream) else {
            continue;
        };
        items.push(CitingItem {
            file: file.clone(),
            line: index + 1,
            role: role.as_str().to_string(),
            text: clip(line),
        });
    }
    items
}

fn clip(line: &str) -> String {
    let trimmed = line.trim();
    let mut chars = trimmed.chars();
    let clipped: String = chars.by_ref().take(239).collect();
    if chars.next().is_some() {
        format!("{clipped}…")
    } else {
        clipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn citing_items_lists_work_lines_and_skips_prose_and_fences() {
        let root = tempfile::tempdir().unwrap();
        let pull = GithubUpstream::pull_request("haiven-dev", "haiven-api", 1051);
        let url = pull.url();
        let session = root.path().join("tasks/sdk.md");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(
            &session,
            format!(
                "A paragraph mentions {url} and is not an item.\n\
                 - [ ] [#wait] advance until=pr:merged:{url}\n\
                 ### {url}\n\
                 - haiven-dev/haiven-api#1051 shorthand row\n\
                 ```\n\
                 - [ ] fence {url}\n\
                 ```\n"
            ),
        )
        .unwrap();
        let items = citing_items(root.path(), &[session], &pull);
        assert_eq!(items.len(), 3, "{items:?}");
        assert_eq!(items[0].role, "until");
        assert_eq!(items[0].line, 2);
        assert_eq!(items[1].role, "cites");
        assert_eq!(items[1].file, "tasks/sdk.md");
        assert_eq!(items[2].role, "shorthand");
    }
}
