//! `#prstatusmarker` SimWorld: the pull-request and merge-request queue trees
//! of a session document carry a `%% open %%` / `%% closed %%` /
//! `%% merged %%` comment that follows the observed state, with no model
//! turn.
//!
//! The scenario drives the PRODUCTION pieces: the scheduled refresh's GitHub
//! step (`agent_doc_preflight_io::upstream_state::refresh_project_upstreams`)
//! and GitLab step (`change_status::refresh_gitlab_status`), then its
//! settlement writer (`settle_observed_blockers_at`), which writes through
//! the same authority as blocker settlement. Only GitHub and GitLab are
//! simulated.
//!
//! Invariants:
//! - a failed lookup writes nothing;
//! - an observed state adds exactly one marker per tree, after its notes and
//!   before its prompts; a childless URL row gets none;
//! - an unchanged state rewrites nothing, and a changed one replaces the
//!   marker in place;
//! - the operator's text around the marker is byte-for-byte unchanged.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use agent_doc_answer_ledger::graph::{GithubUpstream, GitlabMergeRequest, UpstreamState};
use agent_doc_preflight_io::{change_status, upstream_state};

const PR: &str = "https://github.com/o/r/pull/12";
const MR: &str = "https://gitlab.example.com/g/p/-/merge_requests/3";
const LONE: &str = "https://github.com/o/r/pull/99";

fn doc(pr_marker: Option<&str>, mr_marker: Option<&str>) -> String {
    let pr = pr_marker.map_or(String::new(), |state| format!("  - %% {state} %%\n"));
    let mr = mr_marker.map_or(String::new(), |state| format!("  - %% {state} %%\n"));
    format!(
        "---\nsession: sid\nagent_doc_format: template\n---\n\n## Queue\n\n<!-- agent:queue id=prs -->\n- ### {PR}\n  - %% feat: widgets %%\n{pr}  - #review\n- {MR}\n  - %% fix: thing %%\n{mr}- {LONE}\n<!-- /agent:queue -->\n"
    )
}

fn project() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
    let file = root.join("prs.md");
    std::fs::write(&file, doc(None, None)).unwrap();
    (dir, root, file)
}

/// One scheduled pass: GitHub and GitLab lookups, then the writer.
fn scheduled_pass(
    root: &Path,
    file: &Path,
    now: u64,
    github: Option<UpstreamState>,
    gitlab: Option<UpstreamState>,
) {
    let documents = vec![(file.to_path_buf(), std::fs::read_to_string(file).unwrap())];
    let lookup = |batch: &[GithubUpstream]| vec![github; batch.len()];
    upstream_state::refresh_project_upstreams(root, &documents, now, &lookup).unwrap();
    let wanted: BTreeSet<GitlabMergeRequest> = change_status::gitlab_wanted(&documents);
    change_status::refresh_gitlab_status(
        root,
        &wanted,
        now,
        change_status::GITLAB_CALLS_PER_PASS,
        upstream_state::PASS_BUDGET,
        &|_: &GitlabMergeRequest| gitlab,
    )
    .unwrap();
    upstream_state::settle_observed_blockers_at(&documents, now);
}

#[test]
fn prstatusmarker_follows_the_observed_state_without_a_turn() {
    let (_dir, root, file) = project();
    let read = || std::fs::read_to_string(&file).unwrap();

    // Offline: nothing observed, nothing written.
    scheduled_pass(&root, &file, 1_000, None, None);
    assert_eq!(read(), doc(None, None));

    // Both observed open: one marker each, the lone URL untouched.
    let open_at = 1_000 + upstream_state::FAILED_LOOKUP_TTL_SECS;
    scheduled_pass(
        &root,
        &file,
        open_at,
        Some(UpstreamState::Open),
        Some(UpstreamState::Open),
    );
    assert_eq!(read(), doc(Some("open"), Some("open")));

    // A pass that observes the same states rewrites nothing.
    scheduled_pass(
        &root,
        &file,
        open_at + 1,
        Some(UpstreamState::Open),
        Some(UpstreamState::Open),
    );
    assert_eq!(read(), doc(Some("open"), Some("open")));

    // The pull request merges and the merge request closes: replaced in
    // place, never appended.
    let later = open_at + upstream_state::OPEN_TTL_SECS;
    scheduled_pass(
        &root,
        &file,
        later,
        Some(UpstreamState::Merged),
        Some(UpstreamState::Closed),
    );
    assert_eq!(read(), doc(Some("merged"), Some("closed")));
    assert_eq!(read().matches("%% merged %%").count(), 1);
}
