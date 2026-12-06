//! `#untilcondition` SimWorld: a queue row gated by a typed condition stays
//! quiescent `⛔` with no model turn, and returns to `📥` with the observation
//! recorded once the controller's background maintenance sees it true.
//!
//! The coarse re-wake it replaces (agent-doc-bugs.md, 2026-12-06): rows parked
//! with `blocked_until_evidence_hash_changes` were re-selected on any evidence
//! change and spent a turn re-deferring themselves. A typed condition is
//! evaluated by the scheduled upstream refresh from the clock and the
//! observation cache, so a false condition costs nothing.
//!
//! The scenario drives the PRODUCTION pieces: the scheduled refresh
//! (`agent_doc_preflight_io::upstream_state::refresh_project_upstreams`), its
//! settlement step (`settle_observed_blockers_at`) and re-arm
//! (`earliest_until_due`), the queue's blocker derivation
//! (`agent_doc_queue::queue_blocked`), and the controller idle wake's cheap
//! evidence and wake projection (`agent_doc_queue_io::subagent_pool`). Only
//! GitHub and the clock are simulated.
//!
//! Invariants:
//! - the pull request a `pr:merged` condition names joins the existing watch
//!   set, so no new poller is needed;
//! - while false, both rows are blocked as clause blockers (deferred) and a
//!   pass writes nothing and wakes nothing;
//! - the timer re-arms for the pending `time:` instant;
//! - each condition that turns true writes exactly one marker with its
//!   observation, releases only its own row, and records the wake;
//! - a later pass writes nothing again.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use agent_doc_answer_ledger::graph::{GithubUpstream, UpstreamState};
use agent_doc_preflight_io::upstream_state;
use agent_doc_queue::queue_blocked::QueueBlockers;
use agent_doc_queue::until_condition::parse_instant;
use agent_doc_queue_io::subagent_pool::{dispatch_settle_pending, pool_heartbeat_wake_for_content};

const PROMOTE: &str = "do [#promote]";
const WAKE: &str = "do [#wake]";
const DOC: &str = concat!(
    "---\nsession: sid\nagent_doc_format: template\n---\n\n",
    "## Queue\n\n",
    "<!-- agent:queue subagents=2 go -->\n",
    "- do [#promote]\n",
    "- do [#wake]\n",
    "<!-- /agent:queue -->\n\n",
    "## Backlog\n\n",
    "<!-- agent:backlog -->\n",
    "- [ ] [#promote] Promote dev to main. ",
    "(stays open: until pr:merged https://github.com/o/r/pull/461)\n",
    "- [ ] [#wake] Re-check the release. until=time:2026-12-07T15:00Z\n",
    "<!-- /agent:backlog -->\n",
);

fn project() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
    let file = root.join("agent-doc-bugs.md");
    std::fs::write(&file, DOC).unwrap();
    (dir, root, file)
}

/// One scheduled refresh at `now` with GitHub reporting `state`. Returns the
/// ids the pass settled, the artifacts it looked up, and the re-arm instant
/// the `time:` conditions ask for.
fn scheduled_pass(
    root: &Path,
    file: &Path,
    now: u64,
    state: UpstreamState,
) -> (Vec<String>, Vec<GithubUpstream>, Option<u64>) {
    let documents = vec![(file.to_path_buf(), std::fs::read_to_string(file).unwrap())];
    let looked_up = RefCell::new(Vec::new());
    let lookup = |batch: &[GithubUpstream]| {
        looked_up.borrow_mut().extend(batch.iter().cloned());
        vec![Some(state); batch.len()]
    };
    upstream_state::refresh_project_upstreams(root, &documents, now, &lookup).unwrap();
    let settled = upstream_state::settle_observed_blockers_at(&documents, now)
        .into_iter()
        .flat_map(|(settled, ids)| {
            assert_eq!(settled, file);
            ids
        })
        .collect();
    let after = vec![(file.to_path_buf(), std::fs::read_to_string(file).unwrap())];
    (
        settled,
        looked_up.into_inner(),
        upstream_state::earliest_until_due(&after),
    )
}

fn blockers(file: &Path) -> QueueBlockers {
    QueueBlockers::from_content(&std::fs::read_to_string(file).unwrap())
}

#[test]
fn typed_conditions_hold_rows_quiescent_and_release_them_with_evidence() {
    let (_dir, root, file) = project();
    let at = parse_instant("2026-12-07T15:00Z").unwrap();

    let start = blockers(&file);
    assert_eq!(
        start.blockers_for_row(PROMOTE),
        Some(&["until-pr-merged".to_string()][..])
    );
    assert_eq!(
        start.blockers_for_row(WAKE),
        Some(&["until-time".to_string()][..])
    );
    assert!(
        start.deferred_ids().contains("promote") && start.deferred_ids().contains("wake"),
        "quiescent: no drain, no dispatch, closeout admitted"
    );

    // Both false: the pull request is watched, nothing is written or woken,
    // and the timer re-arms for the instant.
    let pr = GithubUpstream::pull_request("o", "r", 461);
    let (settled, looked_up, rearm) = scheduled_pass(&root, &file, at - 3_600, UpstreamState::Open);
    assert!(settled.is_empty());
    assert_eq!(
        looked_up,
        vec![pr.clone()],
        "the existing observer watches it"
    );
    assert_eq!(rearm, Some(at));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), DOC);
    assert!(!dispatch_settle_pending(&file));

    // The instant passes: only the time row is released, with its evidence.
    let (settled, _, rearm) = scheduled_pass(&root, &file, at + 5, UpstreamState::Open);
    assert_eq!(settled, vec!["until:wake".to_string()]);
    assert_eq!(rearm, None, "no time condition is pending");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.contains(
            "<!-- agent-doc:until-met wake time:2026-12-07T15:00:00Z time-reached@2026-12-07T15:00:05Z -->"
        ),
        "{text}"
    );
    assert!(!blockers(&file).blocks_row(WAKE), "📥 again");
    assert!(
        blockers(&file).blocks_row(PROMOTE),
        "still waiting on the merge"
    );
    assert!(dispatch_settle_pending(&file), "the wake is recorded");
    let wake = pool_heartbeat_wake_for_content(&file, &text).unwrap();
    assert!(
        wake.is_some(),
        "the released head is offered to the idle owner"
    );

    // The pull request merges: the next due refresh caches it and the pass
    // releases the promote row with the observation.
    let merged_at = at + 5 + upstream_state::OPEN_TTL_SECS;
    let (settled, _, _) = scheduled_pass(&root, &file, merged_at, UpstreamState::Merged);
    assert_eq!(settled, vec!["until:promote".to_string()]);
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.contains(&format!(
            "<!-- agent-doc:until-met promote pr:merged:https://github.com/o/r/pull/461 merged@{} -->",
            agent_doc_queue::until_condition::format_utc(merged_at)
        )),
        "{text}"
    );
    assert!(blockers(&file).is_empty(), "every row is 📥");

    // Nothing is left to settle.
    let (settled, _, _) = scheduled_pass(&root, &file, merged_at + 60, UpstreamState::Merged);
    assert!(settled.is_empty());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
}

/// `#externalblockerhandback` + `#untilcondition`: a worker hand-back that
/// names an observable dependency writes the typed condition, so the parked
/// row is released by the same scheduled pass with no model turn, instead of
/// waiting on a free-text `blocked behind` clause.
///
/// - a `#<id>` hand-back whose reason links the pull request it names becomes
///   `until pr:merged:<url>` on the row's tracked item;
/// - an explicit `until=time:<iso>` hand-back on a free-text row creates and
///   links a `wait-<id>` item carrying `until time:<iso>`;
/// - both rows are ⛔ with their `until-<kind>` labels, and each returns to
///   `📥` once its condition is observed true.
#[test]
fn hand_back_typed_conditions_park_rows_until_observed_true() {
    use agent_doc_element_queue::QueueItemIdentity;
    use agent_doc_queue::external_blocker_handback::{
        parse_external_blocker, plan_external_blocker,
    };

    const DOC: &str = concat!(
        "---\nsession: sid\nagent_doc_format: template\n---\n\n",
        "## Queue\n\n",
        "<!-- agent:queue subagents=2 go -->\n",
        "- do [#promote]\n",
        "- re-check the vendor release\n",
        "<!-- /agent:queue -->\n\n",
        "## Backlog\n\n",
        "<!-- agent:backlog -->\n",
        "- [ ] [#promote] Promote dev to main.\n",
        "<!-- /agent:backlog -->\n",
    );
    let (_dir, root, file) = project();
    std::fs::write(&file, DOC).unwrap();
    let at = parse_instant("2026-12-07T15:00Z").unwrap();

    let promote = parse_external_blocker(
        "BLOCKED-BEHIND #461 the fix lives in https://github.com/o/r/pull/461\n\n**Summary**\n",
    )
    .unwrap()
    .unwrap();
    let plan = plan_external_blocker(
        DOC,
        &QueueItemIdentity::Id("promote".into()),
        "do [#promote]",
        &promote,
    )
    .unwrap();
    let vendor =
        parse_external_blocker("BLOCKED-BEHIND #vendor until=time:2026-12-07T15:00Z ships then")
            .unwrap()
            .unwrap();
    let row = "re-check the vendor release";
    let plan = plan_external_blocker(
        &plan.content,
        &agent_doc_queue::queue_claim::claim_identity(row),
        row,
        &vendor,
    )
    .unwrap();
    assert_eq!(plan.tracked_id, "wait-vendor");
    std::fs::write(&file, &plan.content).unwrap();
    let parked = plan.content.clone();
    assert!(
        parked.contains(
            "(stays open: until pr:merged:https://github.com/o/r/pull/461; the fix lives in \
             https://github.com/o/r/pull/461)"
        ) && parked.contains("(stays open: until time:2026-12-07T15:00:00Z; ships then)"),
        "{parked}"
    );
    const VENDOR_ROW: &str = "[#wait-vendor] re-check the vendor release";
    let start = blockers(&file);
    assert_eq!(
        start.blockers_for_row(PROMOTE),
        Some(&["until-pr-merged".to_string()][..])
    );
    assert_eq!(
        start.blockers_for_row(VENDOR_ROW),
        Some(&["until-time".to_string()][..])
    );
    assert!(
        start.deferred_ids().contains("promote") && start.deferred_ids().contains("wait-vendor"),
        "quiescent ⛔: no drain, no dispatch, closeout admitted"
    );

    // Both false: nothing is written or woken.
    let (settled, looked_up, rearm) = scheduled_pass(&root, &file, at - 60, UpstreamState::Open);
    assert!(settled.is_empty());
    assert_eq!(looked_up, vec![GithubUpstream::pull_request("o", "r", 461)]);
    assert_eq!(rearm, Some(at));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), parked);

    // The instant passes, then the pull request merges: each row returns to 📥.
    let (settled, _, _) = scheduled_pass(&root, &file, at + 1, UpstreamState::Open);
    assert_eq!(settled, vec!["until:wait-vendor".to_string()]);
    assert!(!blockers(&file).blocks_row(VENDOR_ROW));
    assert!(blockers(&file).blocks_row(PROMOTE));
    let merged_at = at + 1 + upstream_state::OPEN_TTL_SECS;
    let (settled, _, _) = scheduled_pass(&root, &file, merged_at, UpstreamState::Merged);
    assert_eq!(settled, vec!["until:promote".to_string()]);
    assert!(blockers(&file).is_empty(), "every row is 📥");
}
