//! Session items that cite one GitHub pull request or issue
//! (`#lookupinfer`).
//!
//! Read-only. The caller names the session documents; this walks their lines
//! and keeps work items, not prose mentions.

use std::path::{Path, PathBuf};

use agent_doc_answer_ledger::graph::{GithubUpstream, RelatedRole, citation_role};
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

/// `#mergereport`: live tracked rows in `documents` that concern pull request
/// `upstream` without citing it on their own line: rows under its
/// `### <url>` heading, and rows whose own id a citing row carries. `role`
/// is `under_heading` or `shares_id`. Empty for an issue.
pub fn related_items(
    root: &Path,
    documents: &[PathBuf],
    upstream: &GithubUpstream,
) -> Vec<CitingItem> {
    if upstream.kind != agent_doc_answer_ledger::graph::GithubUpstreamKind::PullRequest {
        return Vec::new();
    }
    let mut items = Vec::new();
    for path in documents {
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let file = path
            .strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string();
        for row in agent_doc_answer_ledger::graph::related_rows(&content, upstream) {
            if matches!(row.role, RelatedRole::UnderHeading | RelatedRole::SharesId) {
                items.push(CitingItem {
                    file: file.clone(),
                    line: row.line,
                    role: row.role.as_str().to_string(),
                    text: row.text,
                });
            }
        }
    }
    items.sort_by(|left, right| left.file.cmp(&right.file).then(left.line.cmp(&right.line)));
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

    /// `#mergereport`: the children of a pull request's queue heading, and a
    /// backlog row the heading child carries by id, are related rows.
    #[test]
    fn related_items_list_heading_children_and_shared_ids() {
        let root = tempfile::tempdir().unwrap();
        let pull = GithubUpstream::pull_request("o", "r", 535);
        let url = pull.url();
        let session = root.path().join("tasks/sdk.md");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(
            &session,
            format!(
                "<!-- agent:run id=prs -->\n\
                 - ### {url}\n\
                 \x20 - %% open %%\n\
                 \x20 - [#gate-child] agent: verify the release gate\n\
                 <!-- /agent:run -->\n\
                 <!-- agent:backlog -->\n\
                 - [ ] [#gate-child] release verification\n\
                 - [ ] [#other] unrelated\n\
                 <!-- /agent:backlog -->\n"
            ),
        )
        .unwrap();
        let related = related_items(root.path(), std::slice::from_ref(&session), &pull);
        let got: Vec<(usize, &str)> = related
            .iter()
            .map(|item| (item.line, item.role.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![(4, "under_heading"), (7, "shares_id")],
            "{related:?}"
        );
        let issue = GithubUpstream::issue("o", "r", 535);
        assert!(related_items(root.path(), &[session], &issue).is_empty());
    }
}
