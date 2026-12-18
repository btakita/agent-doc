//! `#prstatusmarker` SimWorld: the pull-request and merge-request queue trees
//! of a session document carry one `%% <status> %%` comment (`draft`,
//! `review required`, `changes requested`, `review requested`,
//! `unresolved threads`,
//! `approved`, `open`, `merged`, `closed`) that follows the observed
//! workflow status, with no model turn.
//!
//! The scenario drives the PRODUCTION pieces: the scheduled refresh's
//! lifecycle step (`agent_doc_preflight_io::upstream_state::refresh_project_upstreams`)
//! and status step (`change_status::refresh_change_status`), then its
//! settlement writer (`settle_observed_blockers_at`), which writes through
//! the same authority as blocker settlement. Only GitHub and GitLab are
//! simulated.
//!
//! Invariants:
//! - a failed lookup writes nothing;
//! - an observed status adds exactly one marker per tree, after its notes and
//!   before its prompts; a childless URL row gets none;
//! - an unchanged status rewrites nothing, and a changed one replaces the
//!   marker in place;
//! - a pull request the lifecycle observer saw merge shows `merged` without
//!   another status lookup;
//! - the operator's text around the marker is byte-for-byte unchanged.

use std::path::{Path, PathBuf};

use agent_doc_answer_ledger::graph::{
    ChangeLifecycle, ChangeObservation, GithubUpstream, GitlabMergeRequest, ReviewDecision,
    UpstreamState,
};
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

/// One scheduled pass: the lifecycle lookup, the status lookup, then the
/// writer. `None` is a failed lookup.
fn scheduled_pass(
    root: &Path,
    file: &Path,
    now: u64,
    lifecycle: Option<UpstreamState>,
    github: Option<ChangeObservation>,
    gitlab: Option<ChangeObservation>,
) {
    let documents = vec![(file.to_path_buf(), std::fs::read_to_string(file).unwrap())];
    let lookup = |batch: &[GithubUpstream]| vec![lifecycle; batch.len()];
    upstream_state::refresh_project_upstreams(root, &documents, now, &lookup).unwrap();
    let wanted = change_status::change_status_wanted(&documents);
    change_status::refresh_change_status(
        root,
        &wanted,
        now,
        change_status::ChangeStatusLimits::default(),
        true,
        &|batch: &[GithubUpstream]| vec![github.clone(); batch.len()],
        &|_: &GitlabMergeRequest| gitlab.clone(),
    )
    .unwrap();
    upstream_state::settle_observed_blockers_at(&documents, now);
}

fn open(decision: Option<ReviewDecision>) -> ChangeObservation {
    ChangeObservation {
        decision,
        ..ChangeObservation::lifecycle_only(ChangeLifecycle::Open)
    }
}

#[test]
fn prstatusmarker_follows_the_observed_status_without_a_turn() {
    let (_dir, root, file) = project();
    let read = || std::fs::read_to_string(&file).unwrap();

    // Offline: nothing observed, nothing written.
    scheduled_pass(&root, &file, 1_000, None, None, None);
    assert_eq!(read(), doc(None, None));

    // The pull request needs a review; the merge request is a draft.
    let first = 1_000 + upstream_state::FAILED_LOOKUP_TTL_SECS;
    let draft = ChangeObservation {
        draft: true,
        ..open(None)
    };
    let required = open(Some(ReviewDecision::ReviewRequired));
    scheduled_pass(
        &root,
        &file,
        first,
        Some(UpstreamState::Open),
        Some(required.clone()),
        Some(draft.clone()),
    );
    assert_eq!(read(), doc(Some("review required"), Some("draft")));

    // A pass that observes the same statuses rewrites nothing.
    scheduled_pass(
        &root,
        &file,
        first + 1,
        Some(UpstreamState::Open),
        Some(required),
        Some(draft),
    );
    assert_eq!(read(), doc(Some("review required"), Some("draft")));

    // Approved with a thread still open; the merge request is approved.
    let second = first + upstream_state::OPEN_TTL_SECS;
    let approved_with_threads = ChangeObservation {
        unresolved_threads: true,
        ..open(Some(ReviewDecision::Approved))
    };
    scheduled_pass(
        &root,
        &file,
        second,
        Some(UpstreamState::Open),
        Some(approved_with_threads),
        Some(open(Some(ReviewDecision::Approved))),
    );
    assert_eq!(read(), doc(Some("unresolved threads"), Some("approved")));

    // The pull request merges (seen by the lifecycle observer, the status
    // lookup failing) and the merge request closes: replaced in place.
    let third = second + upstream_state::OPEN_TTL_SECS;
    scheduled_pass(
        &root,
        &file,
        third,
        Some(UpstreamState::Merged),
        None,
        Some(ChangeObservation::lifecycle_only(ChangeLifecycle::Closed)),
    );
    assert_eq!(read(), doc(Some("merged"), Some("closed")));
    assert_eq!(read().matches("%% merged %%").count(), 1);
}
